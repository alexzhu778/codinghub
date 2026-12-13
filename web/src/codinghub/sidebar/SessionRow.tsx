import { useEffect, useRef, useState } from "react";
import { Terminal } from "lucide-react";

import type { HerdrPane } from "../../../shared/protocol.ts";
import { AgentMark } from "../../components/AgentMark.tsx";
import { copyText } from "../../lib/clipboard.ts";
import { useT } from "../../lib/i18n.ts";
import { isNativeEnvAgent } from "../session/api.ts";
import { useCodingHubStatus } from "../status/context.tsx";
import { CodingHubModal } from "../ui/index.ts";
import {
  cancelRotate,
  fetchPanelProfiles,
  fetchRotateCapabilities,
  killInstance,
  restartInstance,
  reviveSeat,
  switchInstanceProfile,
  triggerRotate,
} from "./api.ts";
import { basenameOf, computeGroupDotState, computeSessionMenuState, extractHerdrPaneId, isShellSession } from "./logic.ts";
import type {
  CodingHubWorkspace,
  PanelProfile,
  RotateCapabilityAgent,
  SpecialSeatState,
  WorkspaceMember,
} from "./types.ts";

export interface SessionRowProps {
  pane: HerdrPane;
  workspace: CodingHubWorkspace;
  member: WorkspaceMember | null;
  specialState: SpecialSeatState;
  activeProfileName?: string | null;
  accountLabel?: string | null;
  accountSource?: string | null;
  selected: boolean;
  watching?: boolean;
  onSelect: () => void;
  onChanged: () => void;
}

type PaneExtraFields = HerdrPane & {
  name?: string | null;
  address?: string | null;
  id?: string | null;
  paneId?: string | null;
  term?: string | null;
  labels?: unknown;
  fgPid?: unknown;
  fg_pid?: unknown;
  foreground_pid?: unknown;
  pid?: unknown;
  foreground?: { pid?: unknown } | null;
};

type MemberExtraFields = WorkspaceMember & {
  accountLabel?: string | null;
  accountSource?: string | null;
  seatAccount?: {
    accountHome?: string | null;
    profileName?: string | null;
    instanceDir?: string | null;
  } | null;
};

export function extractSubcliMeta(labels: unknown): { isSubcli: boolean; jobId: string } {
  if (Array.isArray(labels)) {
    let isSubcli = false;
    let jobId = "";
    for (const raw of labels) {
      const s = String(raw ?? "").trim();
      if (s === "kind=subcli") isSubcli = true;
      else if (s.startsWith("job=")) jobId = s.slice(4).trim();
    }
    return { isSubcli, jobId };
  }
  if (labels && typeof labels === "object") {
    const rec = labels as Record<string, unknown>;
    const isSubcli = String(rec.kind ?? "").trim() === "subcli";
    const jobId = typeof rec.job === "string" ? rec.job.trim() : "";
    return { isSubcli, jobId };
  }
  return { isSubcli: false, jobId: "" };
}

export function formatHerdrLabels(labels: unknown): string[] {
  if (Array.isArray(labels)) {
    return labels.map((v) => String(v ?? "").trim()).filter(Boolean);
  }
  if (labels && typeof labels === "object") {
    return Object.entries(labels as Record<string, unknown>)
      .map(([k, v]) => `${k}=${String(v ?? "")}`)
      .filter((s) => s !== "=");
  }
  return [];
}

export function truncateSessionNativeId(nativeId: string): string {
  if (!nativeId) return "";
  return nativeId.length > 16 ? `${nativeId.slice(0, 12)}…` : nativeId;
}

function extractFgPid(pane: PaneExtraFields): number | null {
  const candidates: unknown[] = [
    pane.fgPid,
    pane.fg_pid,
    pane.foreground_pid,
    pane.foreground?.pid,
    pane.pid,
  ];
  for (const c of candidates) {
    const n = typeof c === "number" ? c : typeof c === "string" && /^\d+$/.test(c.trim()) ? Number(c) : NaN;
    if (Number.isInteger(n) && n > 0) return n;
  }
  return null;
}

interface SessionInfoState {
  accountLabel: string | null;
  accountSource: string | null;
  storageLabel: string | null;
  storageBytes: number | null;
}

function pickInstanceList(payload: unknown): Array<Record<string, unknown>> {
  if (Array.isArray(payload)) return payload.filter((v) => v && typeof v === "object") as Array<Record<string, unknown>>;
  if (payload && typeof payload === "object") {
    const rec = payload as Record<string, unknown>;
    if (Array.isArray(rec.instances)) return rec.instances.filter((v) => v && typeof v === "object") as Array<Record<string, unknown>>;
    if (Array.isArray(rec.data)) return rec.data.filter((v) => v && typeof v === "object") as Array<Record<string, unknown>>;
  }
  return [];
}

function strField(rec: Record<string, unknown>, keys: string[]): string {
  for (const k of keys) {
    const v = rec[k];
    if (typeof v === "string" && v.trim() !== "") return v.trim();
  }
  return "";
}

type RowModal =
  | null
  | { kind: "info" }
  | { kind: "switch_profile"; profiles: PanelProfile[]; selectedId: string }
  | { kind: "restart_confirm"; current: string; seat: string }
  | { kind: "switch_agent"; agents: RotateCapabilityAgent[]; engine: string; model: string; effort: string };

export function formatCompactAge(changedAt?: number | null, nowMs: number = Date.now()): string {
  if (!changedAt || !Number.isFinite(changedAt)) return "";
  const diffSec = Math.max(0, Math.floor((nowMs - changedAt) / 1000));
  if (diffSec < 60) return "now";
  const mins = Math.floor(diffSec / 60);
  if (mins < 60) return `${mins}m`;
  const hrs = Math.floor(mins / 60);
  if (hrs < 24) return `${hrs}h`;
  return `${Math.floor(hrs / 24)}d`;
}

export function SessionRow({
  pane,
  workspace,
  member,
  specialState,
  activeProfileName = null,
  accountLabel: propAccountLabel = null,
  accountSource: propAccountSource = null,
  selected,
  watching = false,
  onSelect,
  onChanged,
}: SessionRowProps) {
  const t = useT();
  const { setOptimisticLock, clearOptimisticLock, refreshRotates } = useCodingHubStatus();
  const [menuOpen, setMenuOpen] = useState(false);
  const [modal, setModal] = useState<RowModal>(null);
  const [busy, setBusy] = useState(false);
  const [notice, setNotice] = useState<string | null>(null);
  const [copiedId, setCopiedId] = useState<"idle" | "copied" | "failed">("idle");
  const [copiedTerm, setCopiedTerm] = useState<"idle" | "copied" | "failed">("idle");
  const [paneIdCopyState, setPaneIdCopyState] = useState<"idle" | "copied" | "failed">("idle");
  const paneIdCopyTimerRef = useRef<ReturnType<typeof setTimeout> | null>(null);
  const [sessionInfo, setSessionInfo] = useState<SessionInfoState | null>(null);
  const [hoverVisible, setHoverVisible] = useState(false);
  const sessionInfoPromiseRef = useRef<Promise<void> | null>(null);
  const hoverTimerRef = useRef<ReturnType<typeof setTimeout> | null>(null);
  const hoverVisibleRef = useRef(false);
  const ensureInfoRef = useRef<(() => Promise<void>) | null>(null);
  const rowRef = useRef<HTMLDivElement | null>(null);
  const wrapRef = useRef<HTMLDivElement | null>(null);

  useEffect(() => () => {
    if (paneIdCopyTimerRef.current !== null) clearTimeout(paneIdCopyTimerRef.current);
  }, []);

  useEffect(() => {
    if (!menuOpen) return;
    const onDocDown = (e: MouseEvent) => {
      if (wrapRef.current && !wrapRef.current.contains(e.target as Node)) {
        setMenuOpen(false);
      }
    };
    document.addEventListener("mousedown", onDocDown);
    return () => document.removeEventListener("mousedown", onDocDown);
  }, [menuOpen]);

  const isProject = workspace.kind === "project";
  const menuState = computeSessionMenuState({
    member,
    isProject,
    specialState,
    activeProfileName,
  });
  const dotState = computeGroupDotState([
    { agentStatus: pane.agent_status, specialState },
  ]);

  const targetTerm = member?.terminal || pane.pane_id;
  const shellMode = isShellSession(pane);
  const engine = shellMode ? "shell" : (pane.display_agent || pane.agent || member?.engine || "shell");
  const nativeId = pane.agent_session?.value || member?.nativeId || "";
  const dirLabel = basenameOf(pane.foreground_cwd || pane.cwd || workspace.dir);
  const paneExtra = pane as PaneExtraFields;
  const subcliMeta = extractSubcliMeta(paneExtra.labels);
  const titleLine = member
    ? `[${member.position}] ${member.name}`
    : subcliMeta.isSubcli
      ? `[subcli] ${subcliMeta.jobId || pane.label || pane.pane_id}`
      : shellMode
        ? `[${t("session.shell")}]`
        : `[${t("session.nonMember")}] ${pane.title || pane.terminal_title_stripped || pane.label || pane.pane_id}`;

  const memberExtra = member as MemberExtraFields | null;
  const seatAccountExtra = memberExtra?.seatAccount ?? null;
  const accountHome =
    (typeof seatAccountExtra?.accountHome === "string" && seatAccountExtra.accountHome.trim() !== ""
      ? seatAccountExtra.accountHome.trim()
      : null)
    ?? (typeof seatAccountExtra?.profileName === "string" && seatAccountExtra.profileName.trim() !== ""
      ? seatAccountExtra.profileName.trim()
      : null);
  const herdrTermId = pane.pane_id || "";
  const herdrTerminalId = pane.terminal_id || "";
  // I-318 / D-064 铁律：只认 herdr t 编号，取不到显示「未知」，绝不以 name/label/title 代替。
  const paneIdId = extractHerdrPaneId({
    pane_id: pane.pane_id,
    terminal_id: pane.terminal_id,
    address: paneExtra.address,
    id: paneExtra.id,
    paneId: paneExtra.paneId,
    term: paneExtra.term,
  });
  const herdrTermName = pane.label || paneExtra.name || "";
  const herdrLabels = formatHerdrLabels(paneExtra.labels);
  const seatLabel = member ? `${member.position} · ${member.name}` : t("session.nonMember");
  const memberAccountLabel =
    typeof memberExtra?.accountLabel === "string" && memberExtra.accountLabel.trim() !== ""
      ? memberExtra.accountLabel.trim()
      : null;
  const memberAccountSource =
    typeof memberExtra?.accountSource === "string" && memberExtra.accountSource.trim() !== ""
      ? memberExtra.accountSource.trim()
      : null;
  const accountLabelDisplay =
    (typeof propAccountLabel === "string" && propAccountLabel.trim() !== "" ? propAccountLabel.trim() : null)
    ?? memberAccountLabel
    ?? sessionInfo?.accountLabel
    ?? null;
  const accountSourceDisplay =
    (typeof propAccountSource === "string" && propAccountSource.trim() !== "" ? propAccountSource.trim() : null)
    ?? memberAccountSource
    ?? sessionInfo?.accountSource
    ?? null;
  const storageLabelDisplay = sessionInfo?.storageLabel ?? null;

  const ensureSessionInfo = () => {
    if (sessionInfoPromiseRef.current) return sessionInfoPromiseRef.current;
    sessionInfoPromiseRef.current = (async () => {
      const paneIds = [pane.pane_id, pane.terminal_id, member?.terminal, member?.hcTerm]
        .filter((v): v is string => typeof v === "string" && v.trim() !== "")
        .map((v) => v.trim());
      const paneNames = [pane.label, paneExtra.name, member?.name, member?.hcTerm, pane.pane_id, pane.terminal_id]
        .filter((v): v is string => typeof v === "string" && v.trim() !== "")
        .map((v) => v.trim());
      const fetchAccount = async (): Promise<{ label: string | null; source: string | null }> => {
        if (memberAccountLabel || memberAccountSource) {
          return { label: memberAccountLabel, source: memberAccountSource };
        }
        try {
          const res = await fetch("/_panel/api/v1/instances");
          if (!res.ok) return { label: null, source: null };
          const payload: unknown = await res.json().catch(() => null);
          const list = pickInstanceList(payload);
          let best: Record<string, unknown> | null = null;
          let bestScore = -1;
          for (const rec of list) {
            const addr = strField(rec, ["address", "pane_id", "paneId", "terminal_id", "terminalId", "hcTerm", "terminal"]);
            const name = strField(rec, ["name", "label"]);
            const sess = strField(rec, ["sessionId", "session_id", "nativeId"]);
            let score = -1;
            if (addr && paneIds.includes(addr)) score = 3;
            else if (name && paneNames.includes(name)) score = 2;
            else if (sess && nativeId && sess === nativeId) score = 1;
            if (score > bestScore) {
              bestScore = score;
              best = rec;
            }
          }
          if (!best || bestScore < 0) return { label: null, source: null };
          const label = strField(best, ["accountLabel"]);
          const source = strField(best, ["accountSource"]);
          return { label: label || null, source: source || null };
        } catch {
          return { label: null, source: null };
        }
      };
      const fetchStorage = async (): Promise<{ label: string | null; bytes: number | null }> => {
        const fgPid = extractFgPid(paneExtra);
        if ((!nativeId && fgPid === null) || engine === "shell") return { label: null, bytes: null };
        try {
          const qs = new URLSearchParams({ engine, nativeId });
          if (fgPid !== null) qs.set("fgPid", String(fgPid));
          const res = await fetch(`/_portal/api/sessions/storage?${qs.toString()}`);
          if (!res.ok) return { label: null, bytes: null };
          const payload = (await res.json().catch(() => null)) as Record<string, unknown> | null;
          const label = typeof payload?.displayLabel === "string" && payload.displayLabel.trim() !== ""
            ? payload.displayLabel
            : null;
          const bytes = typeof payload?.bytes === "number" && Number.isFinite(payload.bytes) ? payload.bytes : null;
          return { label, bytes };
        } catch {
          return { label: null, bytes: null };
        }
      };
      const [account, storage] = await Promise.all([fetchAccount(), fetchStorage()]);
      setSessionInfo({
        accountLabel: account.label,
        accountSource: account.source,
        storageLabel: storage.label,
        storageBytes: storage.bytes,
      });
    })();
    return sessionInfoPromiseRef.current;
  };

  const clearHoverTimer = () => {
    if (hoverTimerRef.current !== null) {
      clearTimeout(hoverTimerRef.current);
      hoverTimerRef.current = null;
    }
  };

  const handleHoverEnter = () => {
    if (hoverTimerRef.current !== null || hoverVisibleRef.current) return;
    hoverTimerRef.current = setTimeout(() => {
      hoverTimerRef.current = null;
      hoverVisibleRef.current = true;
      setHoverVisible(true);
      void ensureSessionInfo();
    }, 500);
  };

  const handleHoverLeave = () => {
    clearHoverTimer();
    hoverVisibleRef.current = false;
    setHoverVisible(false);
  };

  useEffect(() => {
    ensureInfoRef.current = ensureSessionInfo;
  });

  // 原生 mouseenter/mouseleave 兜底：与 React 合成 onMouseEnter 共用同一计时守卫，
  // 保证直接派发 mouseenter 的环境（happy-dom / fireEvent 风格）也能在 ~500ms 后显示卡片。
  useEffect(() => {
    const el = rowRef.current;
    if (!el) return;
    const onEnter = () => {
      if (hoverTimerRef.current !== null || hoverVisibleRef.current) return;
      hoverTimerRef.current = setTimeout(() => {
        hoverTimerRef.current = null;
        hoverVisibleRef.current = true;
        setHoverVisible(true);
        void ensureInfoRef.current?.();
      }, 500);
    };
    const onLeave = () => {
      if (hoverTimerRef.current !== null) {
        clearTimeout(hoverTimerRef.current);
        hoverTimerRef.current = null;
      }
      hoverVisibleRef.current = false;
      setHoverVisible(false);
    };
    el.addEventListener("mouseenter", onEnter);
    el.addEventListener("mouseleave", onLeave);
    return () => {
      el.removeEventListener("mouseenter", onEnter);
      el.removeEventListener("mouseleave", onLeave);
      if (hoverTimerRef.current !== null) clearTimeout(hoverTimerRef.current);
    };
  }, []);

  const handleRevive = async () => {
    if (!member || busy) return;
    setBusy(true);
    setNotice(null);
    const res = await reviveSeat(workspace.id, member.name);
    setBusy(false);
    if (!res.ok) {
      setNotice(res.error || t("session.error.reviveFailed"));
      return;
    }
    onChanged();
  };

  const handleCloseSession = async () => {
    setMenuOpen(false);
    if (!menuState.canClose) {
      setNotice(t("session.close.seatActiveHint"));
      return;
    }
    setBusy(true);
    setNotice(null);
    const res = await killInstance(targetTerm);
    setBusy(false);
    if (res.status === 409 && res.code === "seat_active") {
      setNotice(t("session.close.seatActiveHint"));
      return;
    }
    if (!res.ok) {
      setNotice(res.error || t("session.error.actionFailed"));
      return;
    }
    onChanged();
  };

  const handleRestartClick = async () => {
    setMenuOpen(false);
    if (menuState.restartAccountMismatch) {
      setModal({
        kind: "restart_confirm",
        current: menuState.restartAccountMismatch.current,
        seat: menuState.restartAccountMismatch.seat,
      });
      return;
    }
    await executeRestart();
  };

  const executeRestart = async () => {
    setBusy(true);
    setNotice(null);
    const res = await restartInstance(targetTerm, nativeId ? { sessionId: nativeId } : {});
    setBusy(false);
    setModal(null);
    if (!res.ok) {
      setNotice(res.error || t("session.error.actionFailed"));
      return;
    }
    onChanged();
  };

  const openSwitchProfile = async () => {
    setMenuOpen(false);
    setNotice(null);
    const res = await fetchPanelProfiles(engine !== "shell" ? engine : undefined);
    const profiles = res.ok && Array.isArray(res.data) ? res.data : [];
    setModal({
      kind: "switch_profile",
      profiles,
      selectedId: profiles[0]?.id ?? "",
    });
  };

  const confirmSwitchProfile = async () => {
    if (modal?.kind !== "switch_profile" || !modal.selectedId) return;
    setBusy(true);
    setNotice(null);
    const res = await switchInstanceProfile(targetTerm, {
      profileId: modal.selectedId,
      ...(nativeId ? { sessionId: nativeId } : {}),
    });
    setBusy(false);
    if (!res.ok) {
      setNotice(res.error || t("session.error.actionFailed"));
      return;
    }
    setModal(null);
    onChanged();
  };

  const runRotate = async (
    mode: "auto" | "force",
    extra?: { targetEngine?: string; targetModel?: string; targetEffort?: string },
  ) => {
    if (!member) return;
    setMenuOpen(false);
    setModal(null);
    // 0 秒乐观上锁（契约 S2.9）
    setOptimisticLock(targetTerm);
    setBusy(true);
    setNotice(null);
    const res = await triggerRotate({
      dir: workspace.dir,
      role: member.name,
      mode,
      ...extra,
    });
    setBusy(false);
    if (!res.ok) {
      clearOptimisticLock(targetTerm);
      setNotice(res.error || t("session.error.rotateFailed"));
    }
    void refreshRotates();
    onChanged();
  };

  const openSwitchAgentRotate = async () => {
    setMenuOpen(false);
    const res = await fetchRotateCapabilities();
    const agents = res.ok && Array.isArray(res.data?.agents) ? res.data.agents : [];
    const first = agents[0];
    setModal({
      kind: "switch_agent",
      agents,
      engine: first?.engine ?? "",
      model: first?.models?.[0] ?? "",
      effort: first?.efforts?.[0] ?? "",
    });
  };

  const handleCancelRotate = async () => {
    if (!member) return;
    setMenuOpen(false);
    setOptimisticLock(targetTerm);
    setBusy(true);
    setNotice(null);
    const res = await cancelRotate(workspace.id, member.name);
    setBusy(false);
    if (!res.ok) {
      setNotice(res.error || t("session.error.cancelRotateFailed"));
    }
    clearOptimisticLock(targetTerm);
    void refreshRotates();
    onChanged();
  };

  const handleCopyPaneId = () => {
    if (!paneIdId) return;
    const scheduleReset = () => {
      if (paneIdCopyTimerRef.current !== null) clearTimeout(paneIdCopyTimerRef.current);
      paneIdCopyTimerRef.current = setTimeout(() => setPaneIdCopyState("idle"), 2000);
    };
    void copyText(paneIdId, null)
      .then((ok) => {
        setPaneIdCopyState(ok ? "copied" : "failed");
        scheduleReset();
      })
      .catch(() => {
        setPaneIdCopyState("failed");
        scheduleReset();
      });
  };

  const ageText = formatCompactAge(pane.changed_at);
  const isSubcliChild = Boolean(pane.parent_pane_id);

  return (
    <div
      ref={rowRef}
      className={`ch-sb-pane-row${selected ? " is-selected" : ""}${isSubcliChild ? " is-subcli-child" : ""}${menuOpen ? " is-menu-open" : ""}`}
      data-session-row={pane.pane_id}
      data-seat-name={member?.name ?? ""}
      onMouseEnter={handleHoverEnter}
      onMouseOver={handleHoverEnter}
      onMouseLeave={handleHoverLeave}
      onMouseOut={(e) => {
        const rt = e.relatedTarget as Node | null;
        if (rt && rowRef.current?.contains(rt)) return;
        handleHoverLeave();
      }}
    >
      <button type="button" className="ch-sb-pane-main" onClick={onSelect}>
        {isSubcliChild && <span className="ch-sb-subcli-arrow" data-subcli-arrow="1" aria-hidden="true">↳</span>}
        <span
          className={`ch-sb-agent-icon${shellMode ? " is-shell" : ""}`}
          data-agent-icon={engine}
          aria-hidden="true"
        >
          {shellMode ? <Terminal size={12} /> : <AgentMark agent={engine} size={15} />}
        </span>
        <span className="ch-sb-pane-text">
          <span className="ch-sb-pane-title">{titleLine}</span>
          <span className="ch-sb-pane-sub">{dirLabel}</span>
          {specialState === "rotating" && <span className="ch-sb-badge is-project" data-rotate-icon="rotating" title={t("session.state.rotating")}>⟳</span>}
          {specialState === "rotating_blocked" && <span className="ch-sb-badge is-warn" data-rotate-icon="rotating_blocked" title={t("session.state.rotatingBlocked")}>⚠</span>}
          {specialState === "reviving" && <span className="ch-sb-badge is-warn">{t("session.state.reviving")}</span>}
          {specialState === "revive_failed" && <span className="ch-sb-badge is-err">{t("session.state.reviveFailed")}</span>}
        </span>
      </button>

      {specialState === "revive_failed" && member && (
        <button
          type="button"
          className="ch-revive-btn"
          disabled={busy || watching}
          onClick={() => void handleRevive()}
        >
          {t("session.action.revive")}
        </button>
      )}

      <div className="ch-sb-pane-tail">
        <span className="ch-sb-tail-default">
          {ageText && <span className="ch-sb-pane-age" data-pane-age={ageText}>{ageText}</span>}
          <span className={`ch-sb-dot is-${dotState}`} data-session-dot={dotState} aria-hidden="true" />
        </span>
        <button
          type="button"
          className="ch-sb-badge ch-sb-pane-id-badge"
          data-session-pane-id={paneIdId ?? ""}
          disabled={!paneIdId}
          title={paneIdId ? t("session.paneIdCopyHint") : t("session.paneIdUnknown")}
          aria-label={paneIdId ? t("session.paneIdCopy") : `${t("session.paneIdLabel")}: ${t("session.paneIdUnknown")}`}
          onClick={(e) => {
            e.stopPropagation();
            handleCopyPaneId();
          }}
        >
          {paneIdCopyState === "copied" && paneIdId
            ? t("session.paneIdCopied", { id: paneIdId })
            : paneIdCopyState === "failed"
              ? t("session.info.copyFailed")
              : (paneIdId ?? t("session.paneIdUnknown"))}
        </button>
        <div className="ch-sb-menu-wrap ch-sb-tail-hover" ref={wrapRef}>
          <button
            type="button"
            className="ch-sb-icon-btn"
            aria-label={t("session.menu.label", { title: titleLine })}
            aria-expanded={menuOpen}
            onClick={(e) => {
              e.stopPropagation();
              if (!menuOpen) setPaneIdCopyState("idle");
              setMenuOpen((v) => !v);
            }}
          >
            …
          </button>

          {menuOpen && (
            <div className="ch-sb-menu" role="menu" data-session-menu={pane.pane_id}>
              <button
                type="button"
                role="menuitem"
                className="ch-sb-menu-item"
                data-session-pane-id-menu="1"
                data-session-pane-id={paneIdId ?? ""}
                disabled={!paneIdId}
                title={paneIdId ? t("session.paneIdCopyHint") : t("session.paneIdUnknown")}
                aria-label={paneIdId ? t("session.paneIdCopy") : `${t("session.paneIdLabel")}: ${t("session.paneIdUnknown")}`}
                onClick={() => handleCopyPaneId()}
              >
                {paneIdCopyState === "copied" && paneIdId
                  ? t("session.paneIdCopied", { id: paneIdId })
                  : paneIdCopyState === "failed"
                    ? `${t("session.paneIdLabel")}: ${t("session.info.copyFailed")}`
                    : `${t("session.paneIdLabel")}: ${paneIdId ?? t("session.paneIdUnknown")}`}
              </button>
              {!isNativeEnvAgent(engine) && (
                <button
                  type="button"
                  role="menuitem"
                  className="ch-sb-menu-item"
                  disabled={watching || busy}
                  onClick={() => void openSwitchProfile()}
                >
                  {t("session.menu.switchProfile")}
                </button>
              )}
              <button
                type="button"
                role="menuitem"
                className="ch-sb-menu-item"
                disabled={watching || busy}
                onClick={() => void handleRestartClick()}
              >
                {t("session.menu.restart")}
              </button>
              <button
                type="button"
                role="menuitem"
                className="ch-sb-menu-item is-danger"
                disabled={watching || busy || !menuState.canClose}
                title={!menuState.canClose ? t("session.close.seatActiveHint") : undefined}
                onClick={() => void handleCloseSession()}
              >
                {t("session.menu.close")}
              </button>

              {menuState.showRotateActions && (
                <>
                  <div className="ch-sb-menu-sep" />
                  <button
                    type="button"
                    role="menuitem"
                    className="ch-sb-menu-item"
                    disabled={watching || busy || menuState.rotateActionsDisabled}
                    onClick={() => void runRotate("auto")}
                  >
                    {t("session.menu.rotateSameAgent")}
                  </button>
                  <button
                    type="button"
                    role="menuitem"
                    className="ch-sb-menu-item"
                    disabled={watching || busy || menuState.rotateActionsDisabled}
                    onClick={() => void openSwitchAgentRotate()}
                  >
                    {t("session.menu.rotateSwitchAgent")}
                  </button>
                  <button
                    type="button"
                    role="menuitem"
                    className="ch-sb-menu-item"
                    disabled={watching || busy || menuState.rotateActionsDisabled}
                    onClick={() => void runRotate("force")}
                  >
                    {t("session.menu.rotateForce")}
                  </button>
                </>
              )}

              {menuState.showCancelRotate && (
                <button
                  type="button"
                  role="menuitem"
                  className="ch-sb-menu-item is-danger"
                  disabled={watching || busy}
                  onClick={() => void handleCancelRotate()}
                >
                  {t("session.menu.cancelRotate")}
                </button>
              )}

              <div className="ch-sb-menu-sep" />
              <button
                type="button"
                role="menuitem"
                className="ch-sb-menu-item"
                onClick={() => { setMenuOpen(false); setCopiedId("idle"); setCopiedTerm("idle"); void ensureSessionInfo(); setModal({ kind: "info" }); }}
              >
                {t("session.menu.info")}
              </button>
            </div>
          )}
        </div>
      </div>

      {notice && <span className="ch-sb-badge is-err" role="alert">{notice}</span>}

      {hoverVisible && (
        <div className="ch-sb-hover-card" role="tooltip" data-session-hover-card="1">
          <div className="ch-sb-hover-title">{t("session.info.hoverTitle")}</div>
          <span>{t("session.info.engine")}: <strong>{engine}</strong></span>
          <span>{t("session.info.account")}: <strong data-hover-account="1">{accountLabelDisplay || t("session.info.accountUnknown")}</strong></span>
          <span>{t("session.info.nativeId")}: <code data-hover-native-id="1">{truncateSessionNativeId(nativeId) || "—"}</code></span>
          <span>{t("session.info.storage")}: <strong data-hover-storage="1">{storageLabelDisplay || "—"}</strong></span>
          <span>{t("session.info.seat")}: <strong>{seatLabel}</strong></span>
          <span>{t("session.paneIdLabel")}: <code data-hover-pane-id="1">{paneIdId ?? t("session.paneIdUnknown")}</code></span>
        </div>
      )}

      {modal && (
        <CodingHubModal
          busy={busy}
          onClose={() => setModal(null)}
          className="ch-modal"
          desktopMaxWidth="560px"
        >
            {modal.kind === "info" && (
              <>
                <h3 className="ch-modal-title">{t("session.info.title")}</h3>
                <div className="ch-modal-field" data-session-info="1">
                  <span>{t("session.info.engine")}: <strong>{engine}</strong></span>
                  <div className="ch-modal-row">
                    <span>{t("session.info.nativeId")}: <code>{nativeId || "—"}</code></span>
                    {nativeId && (
                      <button
                        type="button"
                        className="btn"
                        onClick={() =>
                          void copyText(nativeId, null)
                            .then((ok) => setCopiedId(ok ? "copied" : "failed"))
                            .catch(() => setCopiedId("failed"))
                        }
                      >
                        {copiedId === "copied"
                          ? t("session.info.copied")
                          : copiedId === "failed"
                            ? t("session.info.copyFailed")
                            : t("session.info.copy")}
                      </button>
                    )}
                  </div>
                  <span>{t("session.info.cwd")}: <code>{pane.foreground_cwd || pane.cwd || workspace.dir}</code></span>
                  <span>{t("session.info.seat")}: <strong>{seatLabel}</strong></span>
                  <span data-session-account="1">
                    {t("session.info.account")}:{" "}
                    <strong data-session-account-label="1">{accountLabelDisplay || t("session.info.accountUnknown")}</strong>
                    {accountSourceDisplay && (
                      <span className="ch-sb-account-source" data-session-account-source={accountSourceDisplay} title={t("session.info.accountSource")}>
                        {" · "}{accountSourceDisplay}
                      </span>
                    )}
                  </span>
                  <span data-account-home="1">{t("session.info.accountHome")}: <code>{accountHome || "—"}</code></span>
                  <div className="ch-modal-row" data-herdr-term="1">
                    <span>
                      {t("session.info.herdrTerm")}: <code data-herdr-pane-id="1">{herdrTermId || "—"}</code>
                      {herdrTerminalId && herdrTerminalId !== herdrTermId && (
                        <> · <code data-herdr-terminal-id="1">{herdrTerminalId}</code></>
                      )}
                      {herdrTermName && <span data-herdr-term-name="1"> · {herdrTermName}</span>}
                    </span>
                    {herdrTermId && (
                      <button
                        type="button"
                        className="btn"
                        data-copy-herdr-term="1"
                        aria-label={t("session.info.herdrTerm")}
                        onClick={() =>
                          void copyText(herdrTermId, null)
                            .then((ok) => setCopiedTerm(ok ? "copied" : "failed"))
                            .catch(() => setCopiedTerm("failed"))
                        }
                      >
                        {copiedTerm === "copied"
                          ? t("session.info.copied")
                          : copiedTerm === "failed"
                            ? t("session.info.copyFailed")
                            : t("session.info.copy")}
                      </button>
                    )}
                  </div>
                  <span data-herdr-labels="1">
                    {t("session.info.herdrLabels")}: <span>{herdrLabels.length > 0 ? herdrLabels.join(", ") : "—"}</span>
                  </span>
                  <span data-session-storage="1">
                    {t("session.info.storage")}: <strong>{storageLabelDisplay || "—"}</strong>
                  </span>
                </div>
                <div className="ch-modal-foot">
                  <button type="button" className="btn btn-primary" onClick={() => setModal(null)}>
                    {t("workspace.action.close")}
                  </button>
                </div>
              </>
            )}

            {modal.kind === "switch_profile" && (
              <>
                <h3 className="ch-modal-title">{t("session.menu.switchProfile")}</h3>
                <select
                  className="select"
                  value={modal.selectedId}
                  onChange={(e) => setModal({ ...modal, selectedId: e.target.value })}
                >
                  {modal.profiles.map((p) => (
                    <option key={p.id} value={p.id}>{p.name}</option>
                  ))}
                </select>
                <div className="ch-modal-foot">
                  <button type="button" className="btn" disabled={busy} onClick={() => setModal(null)}>
                    {t("workspace.action.cancel")}
                  </button>
                  <button
                    type="button"
                    className="btn btn-primary"
                    disabled={busy || !modal.selectedId}
                    onClick={() => void confirmSwitchProfile()}
                  >
                    {t("workspace.action.save")}
                  </button>
                </div>
              </>
            )}

            {modal.kind === "restart_confirm" && (
              <>
                <h3 className="ch-modal-title">{t("session.menu.restart")}</h3>
                <div className="ch-modal-warn">
                  {t("session.restart.accountMismatch", {
                    current: modal.current,
                    seat: modal.seat,
                  })}
                </div>
                <div className="ch-modal-foot">
                  <button type="button" className="btn" disabled={busy} onClick={() => setModal(null)}>
                    {t("workspace.action.cancel")}
                  </button>
                  <button type="button" className="btn btn-primary" disabled={busy} onClick={() => void executeRestart()}>
                    {t("session.restart.confirm")}
                  </button>
                </div>
              </>
            )}

            {modal.kind === "switch_agent" && (
              <>
                <h3 className="ch-modal-title">{t("session.menu.rotateSwitchAgent")}</h3>
                <label className="ch-modal-field">
                  <span>{t("session.info.engine")}</span>
                  <select
                    className="select"
                    value={modal.engine}
                    onChange={(e) => {
                      const picked = modal.agents.find((a) => a.engine === e.target.value);
                      setModal({
                        ...modal,
                        engine: e.target.value,
                        model: picked?.models?.[0] ?? "",
                        effort: picked?.efforts?.[0] ?? "",
                      });
                    }}
                  >
                    {modal.agents.map((a) => (
                      <option key={a.engine} value={a.engine}>{a.label || a.engine}</option>
                    ))}
                  </select>
                </label>
                <div className="ch-modal-foot">
                  <button type="button" className="btn" disabled={busy} onClick={() => setModal(null)}>
                    {t("workspace.action.cancel")}
                  </button>
                  <button
                    type="button"
                    className="btn btn-primary"
                    disabled={busy || !modal.engine}
                    onClick={() => void runRotate("auto", {
                      targetEngine: modal.engine,
                      ...(modal.model ? { targetModel: modal.model } : {}),
                      ...(modal.effort ? { targetEffort: modal.effort } : {}),
                    })}
                  >
                    {t("session.menu.rotateSwitchAgent")}
                  </button>
                </div>
              </>
            )}
        </CodingHubModal>
      )}
    </div>
  );
}
