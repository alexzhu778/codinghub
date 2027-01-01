import { useContext, useEffect, useState } from "react";
import { Box, Cpu, History } from "lucide-react";

import { useT } from "../lib/i18n.ts";
import { SettingsBare, SettingsGroup, SettingsQuery, SettingsRow, Toggle } from "./SettingsControls.tsx";
import { useSettings } from "../lib/settings.ts";
import type { HerdrCoreFacts, HerdrRuntimeFacts } from "../../shared/machines.ts";
import { DeviceTimingRow } from "./DeviceTimingRow.tsx";

declare const __APP_VERSION__: string | undefined;

interface CodingHubCoreStatus {
  ok: boolean;
  pid?: number | null;
  version?: string | null;
  socketPath?: string | null;
  herdrConnected?: boolean | null;
  terminalCount?: number | null;
  error?: string | null;
}

interface RuntimeStatusPayload {
  codinghubCore?: CodingHubCoreStatus | null;
}

/** Real `herdr` object returned by `codinghub-ovisd` `GET /api/health` (crates/codinghub-ovisd/src/routes/system.rs). */
export interface HealthHerdrField {
  ok?: boolean;
  version?: string | null;
  core?: string | null;
  attachable?: boolean;
  error?: string | null;
  runtime?: "herdr" | "herdr-core";
  restore_screen?: boolean;
}

export interface ResolvedHerdrCoreState {
  status: "running" | "not_running" | "unavailable";
  version: string | null;
  coreName: string | null;
  session: string | null;
  error: string | null;
  onCore: boolean;
  showRestoreScreen: boolean;
}

export function resolveHerdrCoreState(params: {
  herdrHealth?: HealthHerdrField | null;
  core?: HerdrCoreFacts | null;
  runtime?: "herdr" | "herdr-core" | null;
  version?: string | null;
  facts?: HerdrRuntimeFacts | null;
  restoreScreen?: boolean;
}): ResolvedHerdrCoreState {
  const { herdrHealth = null, core = null, runtime = null, version = null, facts = null, restoreScreen = false } = params;
  const served = facts?.serving ?? herdrHealth?.runtime ?? (herdrHealth?.core === "herdr-core" ? "herdr-core" : runtime);
  const onCore = served === "herdr-core";
  if (herdrHealth !== null && typeof herdrHealth.ok === "boolean") {
    const running = herdrHealth.ok === true;
    const coreName = typeof herdrHealth.core === "string" && herdrHealth.core.trim() !== "" ? herdrHealth.core.trim() : null;
    const ver = typeof herdrHealth.version === "string" && herdrHealth.version.trim() !== "" ? herdrHealth.version.trim() : null;
    return {
      status: running ? "running" : "not_running",
      version: ver,
      coreName,
      session: core?.session ?? null,
      error: !running && typeof herdrHealth.error === "string" && herdrHealth.error.trim() !== "" ? herdrHealth.error.trim() : null,
      onCore,
      showRestoreScreen: onCore && (running || restoreScreen),
    };
  }
  if (core !== null) {
    return {
      status: core.running ? "running" : "not_running",
      version: core.version ?? (onCore ? version : null),
      coreName: null,
      session: core.session ?? null,
      error: null,
      onCore,
      showRestoreScreen: onCore && restoreScreen,
    };
  }
  return {
    status: "unavailable",
    version: onCore ? version : null,
    coreName: null,
    session: null,
    error: null,
    onCore,
    showRestoreScreen: onCore && restoreScreen,
  };
}

/**
 * Read-only runtime status panel showing both codinghub-core (from /_portal/api/runtime-status)
 * and herdr-core (from /api/health).
 */
export function RuntimeFacts({ title, version, runtime, core, facts: healthFacts, herdrHealth = null, restoreScreen = false }: { title?: string; version: string | null; runtime: "herdr" | "herdr-core" | null; core: HerdrCoreFacts | null; facts: HerdrRuntimeFacts | null; herdrHealth?: HealthHerdrField | null; restoreScreen?: boolean }) {
  const t = useT();
  const { settings, update } = useSettings();
  const [chStatus, setChStatus] = useState<{ state: "loading" | "ready" | "error"; core: CodingHubCoreStatus | null; error: string | null }>({ state: "loading", core: null, error: null });
  useEffect(() => {
    let live = true;
    const read = async () => {
      try {
        const res = await fetch("/_portal/api/runtime-status", { cache: "no-store" });
        if (!res.ok) {
          if (live) setChStatus({ state: "error", core: null, error: `HTTP ${res.status}` });
          return;
        }
        const data = (await res.json()) as RuntimeStatusPayload;
        const parsed = data?.codinghubCore ?? null;
        if (live) {
          if (parsed && typeof parsed.ok === "boolean") setChStatus({ state: "ready", core: parsed, error: parsed.error ?? null });
          else setChStatus({ state: "error", core: null, error: t("runtime.missingCore") });
        }
      } catch (err) {
        if (live) setChStatus({ state: "error", core: null, error: err instanceof Error ? err.message : String(err) });
      }
    };
    void read();
    const timer = setInterval(() => void read(), 10_000);
    return () => { live = false; clearInterval(timer); };
  }, [t]);

  const chCore = chStatus.core;
  const chSummary = chStatus.state === "loading"
    ? t("runtime.checking")
    : chStatus.state === "error" || !chCore?.ok
      ? t("runtime.notRunningOrError")
      : [
          t("runtime.running"),
          chCore.version ? `v${chCore.version.replace(/^v/, "")}` : null,
          chCore.pid != null ? `PID ${chCore.pid}` : null,
        ].filter(Boolean).join(" · ");
  const chDetails = chCore?.ok ? [
    chCore.socketPath ? `Socket: ${chCore.socketPath}` : null,
    chCore.herdrConnected != null ? `herdr: ${chCore.herdrConnected ? t("runtime.connected") : t("runtime.disconnected")}` : null,
    chCore.terminalCount != null ? t("runtime.terminals", { count: chCore.terminalCount }) : null,
  ].filter(Boolean).join(" · ") : null;

  const herdr = resolveHerdrCoreState({ herdrHealth, core, runtime, version, facts: healthFacts, restoreScreen });
  const herdrSummary = herdr.status === "unavailable"
    ? t("runtime.unavailable")
    : herdr.status === "running"
      ? [
          t("runtime.running"),
          herdr.version ? `v${herdr.version.replace(/^v/, "")}` : null,
          herdr.session ? t("runtime.session", { session: herdr.session }) : null,
        ].filter(Boolean).join(" · ")
      : [t("runtime.notRunning"), herdr.version ? `v${herdr.version.replace(/^v/, "")}` : null].filter(Boolean).join(" · ");

  return (
    <SettingsGroup title={title ?? t("Terminal runtime")} section="runtime">
      <SettingsRow
        label="codinghub-core"
        icon={Cpu}
        description={chDetails ?? t("runtime.chDesc")}
        condition={chStatus.error ? <span className="settings-condition" role="alert">{chStatus.error}</span> : undefined}
      >
        <span className="settings-fact">{chSummary}</span>
      </SettingsRow>
      <SettingsRow
        label="herdr-core"
        icon={Box}
        description={t("runtime.herdrDesc")}
        condition={herdr.error ? <span className="settings-condition" role="alert">{herdr.error}</span> : undefined}
      >
        <span className="settings-fact">{herdrSummary}</span>
      </SettingsRow>
      {herdr.showRestoreScreen && <SettingsRow label={t("Keep the last screen")} icon={History} description={t("When a crash stops the terminals, each comes back as a shell under what it showed. The Herdr app's setting too.")} reset={["restoreLostScreen"]}>
        <Toggle label={t("Keep the last screen")} checked={settings.restoreLostScreen} onChange={(restoreLostScreen) => update({ restoreLostScreen })} />
      </SettingsRow>}
    </SettingsGroup>
  );
}

/* CODINGHUB-SEAM: CH-36 */
export function AboutPage() {
  const t = useT();
  const searching = useContext(SettingsQuery).length > 0;
  const appVersion = typeof __APP_VERSION__ === "string" && __APP_VERSION__.trim() !== "" ? __APP_VERSION__.trim() : null;
  const joined = <>
    {appVersion ? (
      <div className="settings-row" data-codinghub-version="1">
        <div className="settings-row-text">
          <span className="settings-label-line">{t("about.version", { version: appVersion })}</span>
        </div>
      </div>
    ) : null}
  </>;
  return (
    <SettingsBare.Provider value={true}>
      {/* search unwraps it so matched sections stay direct children */}
      {searching ? joined : <div className="settings-joined">{joined}</div>}
      <SettingsGroup title={t("About")} className="settings-about" section="about">
        <DeviceTimingRow />
      </SettingsGroup>
    </SettingsBare.Provider>
  );
}
