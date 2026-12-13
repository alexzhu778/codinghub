import { useCallback, useEffect, useState, type ReactNode } from "react";
import "../settings.css";

import { AgentMark } from "../../../components/AgentMark.tsx";
import { SettingsRow } from "../../../components/SettingsControls.tsx";
import { SettingsProvider, useSettings } from "../../../lib/settings.ts";
import { AGENT_CAPABILITIES } from "../agents/capabilities.ts";
import {
  fetchInstalledAgents,
  orderAgentIds,
  visibleAgentIds,
} from "../agents/displayOrder.ts";
import { ActionButton, SettingsSection, agentMarkId } from "../ui/index.ts";
import {
  fetchLaunchDefaults,
  saveLaunchDefaults,
  type LaunchDefaultEntry,
} from "./api.ts";
import { refreshCodingHubLaunchDefaults } from "../../session/ovisLaunchDefaults.ts";

export interface CodingHubPermissionsPageProps {
  watching?: boolean;
  fetchImpl?: typeof fetch;
}

export const PERMISSION_AGENTS: readonly string[] = orderAgentIds([
  "claude",
  "codex",
  "antigravity",
  "kimi",
  "grok",
  "opencode",
  "pi",
  "omp",
]);

const EMPTY_ENTRY: LaunchDefaultEntry = { fullAccess: false, extraArgs: "" };

function draftFrom(
  agents: Record<string, LaunchDefaultEntry> | undefined,
): Record<string, LaunchDefaultEntry> {
  const out: Record<string, LaunchDefaultEntry> = {};
  for (const agent of PERMISSION_AGENTS) {
    const entry = agents?.[agent];
    out[agent] = entry
      ? { fullAccess: entry.fullAccess === true, extraArgs: entry.extraArgs ?? "" }
      : { ...EMPTY_ENTRY };
  }
  return out;
}

function errorTextOf(body: Record<string, unknown>, status: number): string {
  if (typeof body.error === "string" && body.error !== "") return body.error;
  if (typeof body.message === "string" && body.message !== "") return body.message;
  return `HTTP ${status}`;
}

/**
 * Ovis `SettingsRow` 内部调用 `useSettings()` / `useT()`，无 Provider 时抛错。
 * 真实应用中 SettingsDialog 外层已有 `SettingsProvider`（seams 测试亦然），此时直接透传；
 * 直接渲染本页的单元测试未包 Provider，则在此补一个，避免整页崩溃。
 */
function SettingsProviderFallback({ children }: { children: ReactNode }) {
  try {
    useSettings();
  } catch {
    return <SettingsProvider>{children}</SettingsProvider>;
  }
  return <>{children}</>;
}

export function CodingHubPermissionsPage({
  watching = false,
  fetchImpl = fetch,
}: CodingHubPermissionsPageProps) {
  const [draft, setDraft] = useState<Record<string, LaunchDefaultEntry>>(() => draftFrom(undefined));
  const [loaded, setLoaded] = useState(false);
  const [busy, setBusy] = useState(false);
  const [message, setMessage] = useState<string | null>(null);
  const [errorMessage, setErrorMessage] = useState<string | null>(null);
  const [installedMap, setInstalledMap] = useState<Record<string, boolean> | null>(null);

  const load = useCallback(async () => {
    const [defaults, installed] = await Promise.all([
      fetchLaunchDefaults(fetchImpl),
      fetchInstalledAgents(fetchImpl).catch(() => null),
    ]);
    setDraft(draftFrom(defaults.agents));
    setInstalledMap(installed);
    setLoaded(true);
  }, [fetchImpl]);

  useEffect(() => {
    void load();
  }, [load]);

  const disabled = watching || busy || !loaded;

  const onSave = async () => {
    if (watching || busy) return;
    setBusy(true);
    setMessage(null);
    setErrorMessage(null);
    try {
      const payload = { agents: { ...draft } };
      const result = await saveLaunchDefaults(payload, fetchImpl);
      if (result.ok) {
        // 后端若回显 agents 则以回显为准，否则保留本次提交值
        const echoed = (result.body as { agents?: Record<string, LaunchDefaultEntry> }).agents;
        if (echoed && typeof echoed === "object") setDraft(draftFrom(echoed));
        setMessage("已保存");
        void refreshCodingHubLaunchDefaults(fetchImpl);
      } else {
        setErrorMessage(`保存失败：${errorTextOf(result.body, result.status)}`);
      }
    } catch (err) {
      setErrorMessage(`保存失败：${err instanceof Error ? err.message : String(err)}`);
    } finally {
      setBusy(false);
    }
  };

  return (
    <SettingsProviderFallback>
      <section data-ch-permissions-page="1" aria-label="权限">
        <h3>权限</h3>
        <p>启动会话时的默认权限（每个 agent 一行，可单次修改）</p>
        {message !== null && <p role="status">{message}</p>}
        {errorMessage !== null && <p role="alert">{errorMessage}</p>}
        {visibleAgentIds(PERMISSION_AGENTS, installedMap).map((agent) => {
          const entry = draft[agent] ?? EMPTY_ENTRY;
          return (
            <SettingsSection
              key={agent}
              title={AGENT_CAPABILITIES[agent]?.label ?? agent}
              icon={<AgentMark agent={agentMarkId(agent)} size={18} />}
              data-permission-agent={agent}
            >
              <SettingsRow label="默认全权限" htmlFor={`ch-perm-full-${agent}`}>
                <input
                  id={`ch-perm-full-${agent}`}
                  type="checkbox"
                  data-permission-full-access={agent}
                  checked={entry.fullAccess}
                  disabled={disabled}
                  onChange={(event) =>
                    setDraft((prev) => ({
                      ...prev,
                      [agent]: { ...entry, fullAccess: event.target.checked },
                    }))
                  }
                />
              </SettingsRow>
              <SettingsRow label="默认自定义参数" htmlFor={`ch-perm-args-${agent}`}>
                <input
                  id={`ch-perm-args-${agent}`}
                  type="text"
                  className="ch-settings-text-input"
                  data-permission-extra-args={agent}
                  value={entry.extraArgs}
                  placeholder="--verbose"
                  disabled={disabled}
                  onChange={(event) =>
                    setDraft((prev) => ({
                      ...prev,
                      [agent]: { ...entry, extraArgs: event.target.value },
                    }))
                  }
                />
              </SettingsRow>
            </SettingsSection>
          );
        })}
        <div>
          <ActionButton
            variant="primary"
            size="md"
            data-permissions-action="save"
            data-permission-save="1"
            disabled={disabled}
            onClick={() => void onSave()}
          >
            {busy ? "保存中…" : "保存"}
          </ActionButton>
        </div>
      </section>
    </SettingsProviderFallback>
  );
}
