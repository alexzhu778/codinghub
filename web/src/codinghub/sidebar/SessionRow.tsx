import { useEffect, useRef, useState } from "react";
import { Terminal } from "lucide-react";

import type { HerdrPane } from "../../../shared/protocol.ts";
import { AgentMark } from "../../components/AgentMark.tsx";
import { copyText } from "../../lib/clipboard.ts";
import { useT } from "../../lib/i18n.ts";
import { showPaneStatusNotification } from "../../lib/notifications.ts";
import { fetchAgentApiEnvironment, type AgentApiEnvironment } from "../session/api.ts";
import { useCodingHubStatus } from "../status/context.tsx";
import { isHostAuthProfile, sortAuthProfiles } from "../usage/model.ts";
import { CodingHubModal } from "../ui/index.ts";
import {
  cancelRotate,
  fetchPanelProfiles,
  getSwitchOptions,
  isRetiredLiveSnapshotProfile,
  fetchRotateCapabilities,
  deleteInstance,
  killInstance,
  reviveSeat,
  switchInstanceProfile,
  triggerRotate,
} from "./api.ts";
import {
  basenameOf,
  computeSessionMenuState,
  extractHerdrLabelValue,
  extractHerdrPaneId,
  extractRotateRoleLabel,
  findActiveRotateForPane,
  isApiAccountIdentity,
  isShellSession,
  isShellSwitchEngine,
  lookupCoreSeatStateEntry,
  resolveManagedSessionDot,
  resolveRotateBlockKind,
  shouldShowSessionSubdir,
} from "./logic.ts";
import { buildSeatDecisionState, buildSharedSeatBadges, makeSeatDismissKey, postDismissDecision, useDismissedDecision, useSyncDecisionClear } from "../slots/activeSessionBadges.ts";
import { SeatBadgeGroup } from "./SeatBadgeGroup.tsx";
import type {
  CodingHubWorkspace,
  CoreSeatState,
  PanelProfile,
  RotateCapabilityAgent,
  RotateCapabilityModel,
  SpecialSeatState,
  SwitchOptionItem,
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
  accountProfileId: string | null;
  instanceDir: string | null;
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

function normalizeEffortLevels(raw: unknown): string[] {
  if (!Array.isArray(raw)) return [];
  const out: string[] = [];
  for (const value of raw) {
    if (typeof value !== "string") continue;
    const trimmed = value.trim();
    if (!trimmed || out.includes(trimmed)) continue;
    out.push(trimmed);
  }
  return out;
}

/**
 * 解析当前引擎/已选模型对应的思考等级列表（I-360 真实对象 schema）：
 * 1. 已选具体模型：取该模型非空 efforts，否则回落 agent.efforts；
 * 2. 未选模型：优先取 defaultModel 对应模型的非空 efforts；
 *    再退化为全部模型 efforts 的保序去重并集；最后回落 agent.efforts。
 */
/** Stage 165 B3: 按选中 profileId 解析该账号目录的精确模型候选列表；无匹配时回落引擎级 models。 */
export function resolveRotateModelsForProfile(
  agent: RotateCapabilityAgent | null | undefined,
  selectedProfileId?: string | null,
): RotateCapabilityModel[] {
  if (!agent) return [];
  const fallback: RotateCapabilityModel[] = Array.isArray(agent.models) ? agent.models : [];
  const profiles = Array.isArray(agent.profiles) ? agent.profiles : [];
  const pid = typeof selectedProfileId === "string" ? selectedProfileId.trim() : "";
  if (pid && profiles.length > 0) {
    const matched =
      pid === "native"
        ? profiles.find(
            (pr) =>
              pr &&
              (pr.kind === "native" ||
                pr.isHostDefault === true ||
                pr.profileId.startsWith("builtin-host-")),
          )
        : profiles.find((pr) => pr && pr.profileId === pid);
    if (matched && Array.isArray(matched.models)) {
      return matched.models;
    }
  }
  return fallback;
}

export interface RotateProfileOption {
  id: string;
  name: string;
  /** C932：claude/codex 固定「API 专用环境」项（文案由组件按挂载名本地化渲染）。 */
  apiEnvironment?: boolean;
  /** C932：API 专用环境未挂载时的禁用占位项。 */
  disabled?: boolean;
}

/** C932：未挂载占位项的哨兵值（永不作为真实 profileId 提交）。 */
export const ROTATE_API_UNMOUNTED_VALUE = "__api_env_unmounted__";

/**
 * C930 (I-375) + C932：换引擎弹窗「鉴权环境」选项来源。
 * C932：claude/codex 的第三方 API 只有一个固定环境（137 S2 挂载记录 + D-104 目录）——
 * API 部分只返回一项「API 专用环境」置于列表首位（已挂载时 value=mountedProfileId，
 * 提交 targetProfile 与模型联动均按此 id 走既有链路、name=mountedName；未挂载/未加载
 * 完成时为禁用占位项），且不再逐张列出 api_key 卡（挂载卡本身也不单列）；非 API 环境
 * （订阅副本等）维持 C930 口径继续列出（与 Launch 弹窗「副本 + 挂载 API 项」先例一致）。
 * 其余引擎维持 C930：优先以能力接口已校验的 profiles 为准（只列 authed 为真、非宿主
 * 默认、非退役 live_snapshot 的卡，API 卡不排除）；能力接口没有返回 profiles 时退回
 * 面板 profiles 列表（claude/codex 额外排除 api_key 卡，其余引擎同样不排除）。
 */
export function resolveRotateProfileOptions(
  agent: RotateCapabilityAgent | null | undefined,
  panelProfiles: readonly PanelProfile[] | null | undefined,
  apiEnvironment?: Pick<AgentApiEnvironment, "mountedProfileId" | "mountedName"> | null,
  effectiveEngine?: string | null,
): RotateProfileOption[] {
  const eng =
    (typeof agent?.engine === "string" && agent.engine.trim() !== ""
      ? agent.engine
      : typeof effectiveEngine === "string"
        ? effectiveEngine
        : ""
    )
      .trim()
      .toLowerCase();
  const isClaudeCodex = eng === "claude" || eng === "codex";
  const mountedId =
    typeof apiEnvironment?.mountedProfileId === "string" ? apiEnvironment.mountedProfileId.trim() : "";
  const isApiKeyCard = (authKind?: string | null): boolean =>
    typeof authKind === "string" && authKind.trim().toLowerCase() === "api_key";
  let base: RotateProfileOption[] = [];
  const capProfiles =
    agent && Array.isArray(agent.profiles) && agent.profiles.length > 0 ? agent.profiles : null;
  if (capProfiles) {
    const seen = new Set<string>();
    for (const p of capProfiles) {
      if (!p || typeof p.profileId !== "string" || !p.profileId.trim()) continue;
      const id = p.profileId.trim();
      if (seen.has(id)) continue;
      if (p.authed !== true) continue;
      if (p.isHostDefault === true || p.kind === "native" || id.startsWith("builtin-host-")) continue;
      // C932：claude/codex 不再逐张列出 api_key 卡（挂载卡由固定项代表）
      if (isClaudeCodex && (isApiKeyCard(p.authKind) || (mountedId !== "" && id === mountedId))) continue;
      if (isRetiredLiveSnapshotProfile({ id, name: p.name, authKind: p.authKind })) continue;
      seen.add(id);
      base.push({ id, name: typeof p.name === "string" && p.name.trim() ? p.name : id });
    }
  } else {
    const panel = Array.isArray(panelProfiles) ? panelProfiles : [];
    base = sortAuthProfiles(
      panel.filter(
        (p) =>
          p &&
          typeof p.id === "string" &&
          p.id.trim() !== "" &&
          !isHostAuthProfile(p) &&
          !(isClaudeCodex && (isApiKeyCard(p.authKind) || (mountedId !== "" && p.id === mountedId))) &&
          !isRetiredLiveSnapshotProfile(p),
      ),
    ).map((p) => ({ id: p.id, name: typeof p.name === "string" && p.name.trim() ? p.name : p.id }));
  }
  if (!isClaudeCodex) return base;
  const fixed: RotateProfileOption = mountedId
    ? {
        id: mountedId,
        name:
          typeof apiEnvironment?.mountedName === "string" && apiEnvironment.mountedName.trim() !== ""
            ? apiEnvironment.mountedName.trim()
            : mountedId,
        apiEnvironment: true,
      }
    : { id: ROTATE_API_UNMOUNTED_VALUE, name: "", apiEnvironment: true, disabled: true };
  return [fixed, ...base];
}

export function resolveRotateEfforts(
  agent: RotateCapabilityAgent | null | undefined,
  selectedModelId?: string | null,
  selectedProfileId?: string | null,
): string[] {
  if (!agent) return [];
  const models: RotateCapabilityModel[] = resolveRotateModelsForProfile(agent, selectedProfileId);
  const agentEfforts = normalizeEffortLevels(agent.efforts);
  const selected = typeof selectedModelId === "string" ? selectedModelId.trim() : "";
  if (selected) {
    const picked = models.find((m) => m && typeof m.id === "string" && m.id.trim() === selected);
    const pickedEfforts = normalizeEffortLevels(picked?.efforts);
    return pickedEfforts.length > 0 ? pickedEfforts : agentEfforts;
  }
  const defaultModelId = typeof agent.defaultModel === "string" ? agent.defaultModel.trim() : "";
  if (defaultModelId) {
    const def = models.find((m) => m && typeof m.id === "string" && m.id.trim() === defaultModelId);
    const defEfforts = normalizeEffortLevels(def?.efforts);
    if (defEfforts.length > 0) return defEfforts;
  }
  const union: string[] = [];
  for (const model of models) {
    for (const level of normalizeEffortLevels(model?.efforts)) {
      if (!union.includes(level)) union.push(level);
    }
  }
  if (union.length > 0) return union;
  return agentEfforts;
}

type RotateModalKind = "switch_agent" | "force_rotate";

interface RotateModalState {
  kind: RotateModalKind;
  agents: RotateCapabilityAgent[];
  engine: string;
  profiles: PanelProfile[];
  /** C932：claude/codex 的 API 专用环境挂载（null=未加载/未拉取，按未挂载禁用项渲染）。 */
  apiEnvironment: AgentApiEnvironment | null;
  profileId: string;
  model: string;
  effort: string;
  skipWait: boolean;
  capabilitiesError: string | null;
  profilesError: string | null;
  retrySeq: number;
}

type RowModal =
  | null
  | { kind: "info" }
  | {
      kind: "switch_profile";
      loading: boolean;
      allowed: boolean;
      reason: string | null;
      options: SwitchOptionItem[];
      selectedId: string;
    }
  | RotateModalState;

/**
 * I-398：与后端 `validate_session_id` 同款规则（trim 后非空、≤128、仅 `[A-Za-z0-9._-]`、
 * 不含 `..` 且非 `.`）。合法返回trim后的 id；非法返回 null，调用方不传该字段、由后端反查。
 */
export function validRestartSessionId(nativeId: string | null | undefined): string | null {
  if (typeof nativeId !== "string") return null;
  const trimmed = nativeId.trim();
  if (trimmed === "" || trimmed.length > 128) return null;
  if (!/^[A-Za-z0-9._-]+$/.test(trimmed)) return null;
  if (trimmed === "." || trimmed.includes("..")) return null;
  return trimmed;
}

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

export function SessionStatusDot({ color, hoverReason }: { color: string; hoverReason: string | null }) {
  return <span className={`ch-sb-dot is-${color}`} data-session-dot={color} title={hoverReason ?? undefined} aria-hidden="true" />;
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
  const { setOptimisticLock, clearOptimisticLock, refreshRotates, activeRotates, overThresholds, coreSeatStates } = useCodingHubStatus();
  const memberRuntime = typeof (member as (WorkspaceMember & { runtime?: string }) | null)?.runtime === "string"
    ? (member as (WorkspaceMember & { runtime?: string })).runtime!.trim().toLowerCase()
    : "";
  const isExternalSeat =
    (memberRuntime !== "" && memberRuntime !== "local")
    || extractHerdrLabelValue(pane, ["codinghub.seat_kind"]) === "external"
    || extractHerdrLabelValue(pane, ["codinghub.external"]) === "1"
    || Boolean((member as (WorkspaceMember & { external?: boolean }) | null)?.external);
  const paneKeysForBadge = new Set(
    [
      pane?.pane_id,
      pane?.terminal_id,
      pane?.label,
      (pane as PaneExtraFields).address,
      (pane as PaneExtraFields).id,
      (pane as PaneExtraFields).paneId,
      (pane as PaneExtraFields).name,
      (pane as PaneExtraFields).term,
      (member as (WorkspaceMember & { terminal?: string }) | null)?.terminal,
      member?.hcTerm,
    ]
      .filter((v): v is string => typeof v === "string" && v.trim() !== "" && v.trim() !== "—")
      .map((v) => v.trim()),
  );
  // entry.role 为后端 roster 的 role（= 名字列代号）；前端 WorkspaceMember 以 name 为唯一标识（无 role 字段）。
  const paneRoleLabel = extractRotateRoleLabel(pane as PaneExtraFields);
  const matchedOverThreshold =
    !isExternalSeat && Array.isArray(overThresholds)
      ? overThresholds.find((entry) => {
          if (!entry) return false;
          if (entry.address && paneKeysForBadge.has(entry.address.trim())) return true;
          if (entry.hcTerm && paneKeysForBadge.has(entry.hcTerm.trim())) return true;
          const seatRole = member?.name || paneRoleLabel;
          if (entry.dir && workspace?.dir && entry.dir === workspace.dir && entry.role && seatRole && entry.role === seatRole) {
            return true;
          }
          return false;
        }) ?? null
      : null;
  const isOverThreshold = Boolean(matchedOverThreshold);
  const overThresholdTitle =
    matchedOverThreshold && typeof matchedOverThreshold.ratio === "number" && Number.isFinite(matchedOverThreshold.ratio)
      ? `${t("session.state.contextOverThreshold")} (${Math.round(matchedOverThreshold.ratio * 100)}%)`
      : t("session.state.contextOverThreshold");
  const [menuOpen, setMenuOpen] = useState(false);
  const [modal, setModal] = useState<RowModal>(null);
  const [busy, setBusy] = useState(false);
  // I-401：关闭会话成功后乐观隐藏本行（不等快照刷新），与顶部标签 × 即时消失一致。
  const [closedSession, setClosedSession] = useState(false);
  const [notice, setNotice] = useState<string | null>(null);
  const [copiedId, setCopiedId] = useState<"idle" | "copied" | "failed">("idle");
  const [copiedTerm, setCopiedTerm] = useState<"idle" | "copied" | "failed">("idle");
  const [paneIdCopyState, setPaneIdCopyState] = useState<"idle" | "copied" | "failed">("idle");
  const paneIdCopyTimerRef = useRef<ReturnType<typeof setTimeout> | null>(null);
  const [sessionInfo, setSessionInfo] = useState<SessionInfoState | null>(null);
  const [hoverVisible, setHoverVisible] = useState(false);
  const [infoTracking, setInfoTracking] = useState(false);
  const prevOverThresholdRef = useRef(isOverThreshold);
  const sessionInfoPromiseRef = useRef<Promise<void> | null>(null);
  const hoverTimerRef = useRef<ReturnType<typeof setTimeout> | null>(null);
  const hoverVisibleRef = useRef(false);
  const ensureInfoRef = useRef<((force?: boolean) => Promise<void>) | null>(null);
  const rowRef = useRef<HTMLDivElement | null>(null);
  const wrapRef = useRef<HTMLDivElement | null>(null);
  const rotateProfileReqSeqRef = useRef(0);
  const actionInFlightRef = useRef(false);
  const prevNeedsDecisionRef = useRef(false);
  const [dismissBusy, setDismissBusy] = useState(false);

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
  const paneExtra = pane as PaneExtraFields;
  const memberExtra = member as MemberExtraFields | null;
  const activeRotateEntry = findActiveRotateForPane({
    activeRotates,
    workspaceDir: workspace.dir,
    member,
    pane: {
      pane_id: pane.pane_id,
      terminal_id: pane.terminal_id,
      label: pane.label,
      address: paneExtra.address,
      labels: paneExtra.labels,
      state_labels: (paneExtra as { state_labels?: unknown }).state_labels,
    },
  });
  const rotateState = resolveRotateBlockKind({
    specialState,
    pane: paneExtra,
    member: memberExtra,
    activeRotateLifecycle: activeRotateEntry?.lifecycle ?? null,
    hasActiveRotate: Boolean(activeRotateEntry),
  });
  const rotateBlocked = rotateState !== "none";
  const menuState = computeSessionMenuState({
    member,
    isProject,
    specialState,
    activeProfileName,
    rotateBlocked,
  });
  const targetTerm = member?.terminal || pane.pane_id;
  const shellMode = isShellSession(pane);
  const coreEntry = shellMode
    ? null
    : lookupCoreSeatStateEntry(coreSeatStates?.byTerminal, [
        pane.pane_id,
        pane.terminal_id,
        pane.label,
        paneExtra.address,
        paneExtra.id,
        paneExtra.paneId,
        paneExtra.term,
        member?.terminal,
        member?.hcTerm,
      ]);
  const dotInfo = shellMode
    ? { color: "gray" as const, hoverReason: null }
    : resolveManagedSessionDot(coreEntry);
  const coreStateNormalized = typeof coreEntry?.state === "string" ? coreEntry.state.trim().toLowerCase() : "";
  const needsPermission = !shellMode && coreStateNormalized === "blocked";
  const coreDecisionEntry = coreEntry as (CoreSeatState & { decisionCount?: unknown }) | null;
  const seatKey = makeSeatDismissKey("local", workspace.dir, member?.name || pane.pane_id);
  const dismissedDecisionKey = useDismissedDecision(seatKey);
  const rawNeedsDecision = !shellMode && coreDecisionEntry?.needsDecision === true;
  const { decisionCount, currentDecisionKey, needsDecision, decisionQuestion } = buildSeatDecisionState({
    rawNeedsDecision, decisionCount: coreDecisionEntry?.decisionCount, decisionQuestion: coreDecisionEntry?.decisionQuestion, dismissedKey: dismissedDecisionKey,
  });
  useSyncDecisionClear(seatKey, rawNeedsDecision);
  const handleDismissDecision = async () => {
    if (dismissBusy || !currentDecisionKey) return;
    setDismissBusy(true);
    try { await postDismissDecision({ seatKey, decisionKey: currentDecisionKey, projectRoot: workspace.dir, seat: member?.name || pane.title || pane.pane_id }); }
    finally { setDismissBusy(false); }
  };
  const engine = shellMode ? "shell" : (pane.display_agent || pane.agent || member?.engine || "shell");
  const nativeId = pane.agent_session?.value || member?.nativeId || "";
  const dirLabel = basenameOf(pane.foreground_cwd || pane.cwd || workspace.dir);
  const subcliMeta = extractSubcliMeta(paneExtra.labels);
  const titleLine = member
    ? `[${member.position}] ${member.name}`
    : subcliMeta.isSubcli
      ? `[subcli] ${subcliMeta.jobId || pane.label || pane.pane_id}`
      : shellMode
        ? `[${t("session.shell")}]`
        : `[${t("session.nonMember")}] ${pane.title || pane.terminal_title_stripped || pane.label || pane.pane_id}`;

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

  // D-133：需要决策首次出现（false -> true）时弹 1 次系统通知，持续为 true 期间不重复弹。
  useEffect(() => {
    const prev = prevNeedsDecisionRef.current;
    prevNeedsDecisionRef.current = needsDecision;
    if (prev === false && needsDecision) {
      const notificationTitle = decisionQuestion
        ? `${seatLabel} · ${t("sidebar.needsDecision")}: ${decisionQuestion}`
        : `${seatLabel} · ${t("sidebar.needsDecision")}`;
      void showPaneStatusNotification(targetTerm, notificationTitle, "blocked", () => onSelect());
    }
  }, [needsDecision, decisionQuestion, seatLabel, targetTerm, onSelect, t]);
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
  // D-112 M10/M16：按准确身份字段判定第三方 API 会话（不按展示名猜）。
  // 拿不到准确字段时保持 false，交给 switch-options 的 allowed 兜底决定。
  const isApiSeat = isApiAccountIdentity({
    profileIds: [
      extractHerdrLabelValue(paneExtra, ["agent_panel.profile_id", "codinghub.profile_id"]),
      sessionInfo?.accountProfileId,
    ],
    dirs: [
      extractHerdrLabelValue(paneExtra, ["agent_panel.instance_dir"]),
      extractHerdrLabelValue(paneExtra, ["agent_panel.account_home"]),
      seatAccountExtra?.instanceDir,
      seatAccountExtra?.accountHome,
      sessionInfo?.instanceDir,
    ],
    accountLabel: sessionInfo?.accountLabel,
  });

  const ensureSessionInfo = (force = false) => {
    if (!force && sessionInfoPromiseRef.current) return sessionInfoPromiseRef.current;
    if (!infoTracking) setInfoTracking(true);
    const run = (async () => {
      const paneIds = [pane.pane_id, pane.terminal_id, member?.terminal, member?.hcTerm]
        .filter((v): v is string => typeof v === "string" && v.trim() !== "")
        .map((v) => v.trim());
      const paneNames = [pane.label, paneExtra.name, member?.name, member?.hcTerm, pane.pane_id, pane.terminal_id]
        .filter((v): v is string => typeof v === "string" && v.trim() !== "")
        .map((v) => v.trim());
      const fetchAccount = async (): Promise<{
        label: string | null;
        source: string | null;
        profileId: string | null;
        instanceDir: string | null;
      }> => {
        const empty = { label: null, source: null, profileId: null, instanceDir: null };
        if (memberAccountLabel || memberAccountSource) {
          return { label: memberAccountLabel, source: memberAccountSource, profileId: null, instanceDir: null };
        }
        try {
          const res = await fetch("/_panel/api/v1/instances");
          if (!res.ok) return empty;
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
          if (!best || bestScore < 0) return empty;
          const label = strField(best, ["accountLabel"]);
          const source = strField(best, ["accountSource"]);
          const profileId = strField(best, ["accountProfileId", "account_profile_id", "profileId", "profile_id"]);
          const instanceDir = strField(best, ["instanceDir", "instance_dir", "profileDir", "profile_dir"]);
          return {
            label: label || null,
            source: source || null,
            profileId: profileId || null,
            instanceDir: instanceDir || null,
          };
        } catch {
          return empty;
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
      setSessionInfo((prev) => {
        const next: SessionInfoState = {
          accountLabel: account.label,
          accountSource: account.source,
          accountProfileId: account.profileId,
          instanceDir: account.instanceDir,
          storageLabel: storage.label,
          storageBytes: storage.bytes,
        };
        if (!prev) return next;
        return {
          accountLabel: next.accountLabel ?? prev.accountLabel,
          accountSource: next.accountSource ?? prev.accountSource,
          accountProfileId: next.accountProfileId ?? prev.accountProfileId,
          instanceDir: next.instanceDir ?? prev.instanceDir,
          storageLabel: next.storageLabel ?? prev.storageLabel,
          storageBytes: next.storageLabel ? next.storageBytes : prev.storageBytes,
        };
      });
    })();
    sessionInfoPromiseRef.current = run;
    return run;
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

  // I-595：仅在首次悬停/取过摘要后才启动 5 分钟存储大小刷新，未悬停过的卡片不启动定时器。
  useEffect(() => {
    if (!infoTracking) return;
    const timer = setInterval(() => {
      void ensureInfoRef.current?.(true);
    }, 300_000);
    return () => clearInterval(timer);
  }, [infoTracking]);

  // I-595：超限黄标由灭变亮（false -> true）且已取过摘要时重取一次。
  useEffect(() => {
    const prev = prevOverThresholdRef.current;
    prevOverThresholdRef.current = isOverThreshold;
    if (!prev && isOverThreshold && infoTracking) {
      void ensureInfoRef.current?.(true);
    }
  }, [isOverThreshold, infoTracking]);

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

  const rotateModal: RotateModalState | null =
    modal && (modal.kind === "switch_agent" || modal.kind === "force_rotate") ? modal : null;
  const rotateEffectiveEngine = rotateModal
    ? (rotateModal.kind === "switch_agent" ? rotateModal.engine : (rotateModal.engine || engine))
    : "";
  const rotateCapabilityAgent = rotateModal
    ? (rotateModal.agents.find((a) => a && typeof a.engine === "string" && a.engine === rotateEffectiveEngine) ?? null)
    : null;
  const rotateModels: RotateCapabilityModel[] = resolveRotateModelsForProfile(
    rotateCapabilityAgent,
    rotateModal?.profileId ?? "",
  );
  const rotateEfforts = resolveRotateEfforts(
    rotateCapabilityAgent,
    rotateModal?.model ?? "",
    rotateModal?.profileId ?? "",
  );
  // C930 (I-375) + C932：claude/codex 环境下拉为单一固定「API 专用环境」项
  // （value=mountedProfileId，名称随挂载变）；其余引擎以能力接口 profiles 为准
  // （authed 非宿主卡），无则退回面板列表（不排除 api_key）。
  const rotateProfiles = rotateModal
    ? resolveRotateProfileOptions(
        rotateCapabilityAgent,
        rotateModal.profiles,
        rotateModal.apiEnvironment,
        rotateEffectiveEngine,
      )
    : [];

  // C932：claude/codex 随有效引擎拉取 API 专用环境挂载（137 S2 同款接口，
  // 拉不到按未挂载降级为禁用项）；只回填当前有效引擎对应的结果（防竞态）。
  useEffect(() => {
    if (!rotateModal) return;
    const requestEngine = rotateEffectiveEngine;
    if (requestEngine !== "claude" && requestEngine !== "codex") return;
    let cancelled = false;
    void fetchAgentApiEnvironment(requestEngine).then((env) => {
      if (cancelled) return;
      setModal((cur) => {
        if (!cur || (cur.kind !== "switch_agent" && cur.kind !== "force_rotate")) return cur;
        const curEffective = cur.kind === "switch_agent" ? cur.engine : (cur.engine || engine);
        if (curEffective !== requestEngine) return cur;
        return { ...cur, apiEnvironment: env };
      });
    });
    return () => {
      cancelled = true;
    };
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [rotateModal?.kind, rotateModal?.engine, rotateModal?.retrySeq, rotateEffectiveEngine, engine]);

  // 鉴权环境随有效引擎异步拉取；失败显式记录错误供弹窗展示与重试，且只回填当前有效引擎对应的请求结果（防竞态）。
  useEffect(() => {
    if (!rotateModal) return;
    const requestEngine = rotateEffectiveEngine;
    const seq = ++rotateProfileReqSeqRef.current;
    let cancelled = false;
    void fetchPanelProfiles(requestEngine || undefined).then((res) => {
      if (cancelled || seq !== rotateProfileReqSeqRef.current) return;
      const list = res.ok && Array.isArray(res.data) ? res.data : [];
      const errMsg = res.ok ? null : (res.error || `HTTP ${res.status || "error"}`);
      setModal((cur) => {
        if (!cur || (cur.kind !== "switch_agent" && cur.kind !== "force_rotate")) return cur;
        const curEffective = cur.kind === "switch_agent" ? cur.engine : (cur.engine || engine);
        if (curEffective !== requestEngine) return cur;
        return { ...cur, profiles: list, profilesError: errMsg };
      });
    });
    return () => {
      cancelled = true;
    };
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [rotateModal?.kind, rotateModal?.engine, rotateModal?.retrySeq, rotateEffectiveEngine, engine]);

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

  /**
   * D-109：前端 human 操作前先消除该会话的新生阻塞（清锁 / 清 codinghub.lifecycle / keep --off / 审计）。
   * 仅在会话处于 rotating / rotating_blocked 或带残留 lifecycle 标签时调用；普通 idle 会话零调用。
   * 失败时写可见 notice 并返回 false，调用方不得继续原操作。
   */
  const cancelRotateForUnblock = async (): Promise<boolean> => {
    if (!rotateBlocked) return true;
    const name =
      (member?.name?.trim() || "")
      || (typeof activeRotateEntry?.role === "string" ? activeRotateEntry.role.trim() : "")
      || extractRotateRoleLabel(paneExtra)
      || extractRotateRoleLabel(memberExtra);
    if (!name) {
      setNotice(t("session.error.cancelRotateFailed"));
      return false;
    }
    const res = await cancelRotate(workspace.id, name);
    if (!res.ok) {
      setNotice(res.error || t("session.error.cancelRotateFailed"));
      return false;
    }
    void refreshRotates();
    return true;
  };

  const handleCloseSession = async () => {
    setMenuOpen(false);
    if (!menuState.canClose) {
      setNotice(t("session.close.seatActiveHint"));
      return;
    }
    if (actionInFlightRef.current) return;
    actionInFlightRef.current = true;
    setBusy(true);
    setNotice(null);
    try {
      if (!(await cancelRotateForUnblock())) return;
      const res = await killInstance(targetTerm);
      if (res.status === 409 && res.code === "seat_active") {
        setNotice(t("session.close.seatActiveHint"));
        return;
      }
      if (!res.ok) {
        setNotice(res.error || t("session.error.actionFailed"));
        return;
      }
      // I-401：kill 只结束进程，已结束终端仍滞留列表——须再 DELETE 移除终端（与顶部 × 对齐）。
      const del = await deleteInstance(targetTerm);
      if (!del.ok) {
        setNotice(del.error || t("session.error.actionFailed"));
        return;
      }
      setClosedSession(true);
      onChanged();
    } catch (e) {
      setNotice(e instanceof Error ? e.message : String(e));
    } finally {
      setBusy(false);
      actionInFlightRef.current = false;
    }
  };

  const openSwitchProfile = async () => {
    setMenuOpen(false);
    setNotice(null);
    setModal({
      kind: "switch_profile",
      loading: true,
      allowed: false,
      reason: null,
      options: [],
      selectedId: "",
    });
    const res = await getSwitchOptions(targetTerm);
    if (!res.ok || !res.data) {
      setModal({
        kind: "switch_profile",
        loading: false,
        allowed: false,
        reason: res.error || t("session.error.actionFailed"),
        options: [],
        selectedId: "",
      });
      return;
    }
    if (!res.data.allowed) {
      setModal({
        kind: "switch_profile",
        loading: false,
        allowed: false,
        reason: res.data.reason || "当前会话不支持原壳换号",
        options: [],
        selectedId: "",
      });
      return;
    }
    const options = Array.isArray(res.data.options) ? res.data.options : [];
    const currentSelectable = options.find((o) => o.isCurrent && o.selectable);
    const firstSelectable = options.find((o) => o.selectable);
    setModal({
      kind: "switch_profile",
      loading: false,
      allowed: true,
      reason: res.data.reason ?? null,
      options,
      selectedId: currentSelectable?.profileId ?? firstSelectable?.profileId ?? "",
    });
  };

  const confirmSwitchProfile = async () => {
    if (modal?.kind !== "switch_profile" || !modal.allowed || !modal.selectedId) return;
    const picked = modal.options.find((o) => o.profileId === modal.selectedId);
    if (!picked || !picked.selectable) return;
    if (actionInFlightRef.current) return;
    actionInFlightRef.current = true;
    setBusy(true);
    setNotice(null);
    try {
      if (!(await cancelRotateForUnblock())) {
        setModal(null);
        return;
      }
      const res = await switchInstanceProfile(targetTerm, {
        profileId: modal.selectedId,
        ...(nativeId ? { sessionId: nativeId } : {}),
      });
      if (!res.ok) {
        setNotice(res.error || t("session.error.actionFailed"));
        return;
      }
      setModal(null);
      onChanged();
    } catch (e) {
      setNotice(e instanceof Error ? e.message : String(e));
    } finally {
      setBusy(false);
      actionInFlightRef.current = false;
    }
  };

  const runRotate = async (
    mode: "auto" | "force",
    extra?: {
      targetEngine?: string;
      targetModel?: string;
      targetEffort?: string;
      targetProfile?: string;
      skipWait?: boolean;
    },
  ) => {
    if (!member) return;
    if (actionInFlightRef.current) return;
    actionInFlightRef.current = true;
    setMenuOpen(false);
    setModal(null);
    // 0 秒乐观上锁（契约 S2.9）
    setOptimisticLock(targetTerm);
    setBusy(true);
    setNotice(null);
    try {
      if (!(await cancelRotateForUnblock())) {
        clearOptimisticLock(targetTerm);
        return;
      }
      const res = await triggerRotate({
        dir: workspace.dir,
        role: member.name,
        mode,
        ...extra,
      });
      if (!res.ok) {
        clearOptimisticLock(targetTerm);
        setNotice(res.error || t("session.error.rotateFailed"));
      }
    } catch (e) {
      clearOptimisticLock(targetTerm);
      setNotice(e instanceof Error ? e.message : String(e));
    } finally {
      setBusy(false);
      actionInFlightRef.current = false;
      void refreshRotates();
      onChanged();
    }
  };

  const patchRotateModal = (
    patch: Partial<Pick<RotateModalState, "engine" | "profiles" | "profileId" | "model" | "effort" | "skipWait">>,
  ) => {
    setModal((cur) => {
      if (!cur || (cur.kind !== "switch_agent" && cur.kind !== "force_rotate")) return cur;
      return { ...cur, ...patch };
    });
  };

  const handleRotateEngineChange = (nextEngine: string) => {
    setModal((cur) => {
      if (!cur || (cur.kind !== "switch_agent" && cur.kind !== "force_rotate")) return cur;
      return { ...cur, engine: nextEngine, profiles: [], apiEnvironment: null, profileId: "", model: "", effort: "" };
    });
  };

  const handleRotateProfileChange = (nextProfileId: string) => {
    setModal((cur) => {
      if (!cur || (cur.kind !== "switch_agent" && cur.kind !== "force_rotate")) return cur;
      const effectiveEngine = cur.kind === "switch_agent" ? cur.engine : (cur.engine || engine);
      const agent = cur.agents.find((a) => a && typeof a.engine === "string" && a.engine === effectiveEngine) ?? null;
      const nextModels = resolveRotateModelsForProfile(agent, nextProfileId);
      const keepModel =
        cur.model && (nextModels.length === 0 || nextModels.some((m) => m.id === cur.model))
          ? cur.model
          : "";
      const nextEfforts = resolveRotateEfforts(agent, keepModel, nextProfileId);
      const nextEffort = cur.effort && nextEfforts.includes(cur.effort) ? cur.effort : "";
      return { ...cur, profileId: nextProfileId, model: keepModel, effort: nextEffort };
    });
  };

  const handleRotateModelChange = (nextModel: string) => {
    setModal((cur) => {
      if (!cur || (cur.kind !== "switch_agent" && cur.kind !== "force_rotate")) return cur;
      const effectiveEngine = cur.kind === "switch_agent" ? cur.engine : (cur.engine || engine);
      const agent = cur.agents.find((a) => a && typeof a.engine === "string" && a.engine === effectiveEngine) ?? null;
      const nextEfforts = resolveRotateEfforts(agent, nextModel, cur.profileId);
      const nextEffort = cur.effort && nextEfforts.includes(cur.effort) ? cur.effort : "";
      return { ...cur, model: nextModel, effort: nextEffort };
    });
  };

  const openSwitchAgentRotate = async () => {
    setMenuOpen(false);
    setNotice(null);
    const res = await fetchRotateCapabilities();
    const agents = res.ok && Array.isArray(res.data?.agents) ? res.data.agents : [];
    const first = agents[0];
    const capabilitiesError = res.ok ? null : (res.error || `HTTP ${res.status || "error"}`);
    setModal({
      kind: "switch_agent",
      agents,
      engine: first?.engine ?? "",
      profiles: [],
      apiEnvironment: null,
      profileId: "",
      model: "",
      effort: "",
      skipWait: false,
      capabilitiesError,
      profilesError: null,
      retrySeq: 0,
    });
  };

  const openForceRotate = async () => {
    setMenuOpen(false);
    setNotice(null);
    const res = await fetchRotateCapabilities();
    const agents = res.ok && Array.isArray(res.data?.agents) ? res.data.agents : [];
    const capabilitiesError = res.ok ? null : (res.error || `HTTP ${res.status || "error"}`);
    setModal({
      kind: "force_rotate",
      agents,
      engine: "",
      profiles: [],
      apiEnvironment: null,
      profileId: "",
      model: "",
      effort: "",
      skipWait: false,
      capabilitiesError,
      profilesError: null,
      retrySeq: 0,
    });
  };

  const retryRotateModalLoad = async () => {
    if (!rotateModal) return;
    if (rotateModal.capabilitiesError) {
      const res = await fetchRotateCapabilities();
      const agents = res.ok && Array.isArray(res.data?.agents) ? res.data.agents : [];
      const capabilitiesError = res.ok ? null : (res.error || `HTTP ${res.status || "error"}`);
      setModal((cur) => {
        if (!cur || (cur.kind !== "switch_agent" && cur.kind !== "force_rotate")) return cur;
        const nextEngine = cur.engine || (cur.kind === "switch_agent" ? (agents[0]?.engine ?? "") : "");
        return {
          ...cur,
          agents,
          engine: nextEngine,
          capabilitiesError,
          profilesError: null,
          retrySeq: cur.retrySeq + 1,
        };
      });
      return;
    }
    setModal((cur) => {
      if (!cur || (cur.kind !== "switch_agent" && cur.kind !== "force_rotate")) return cur;
      return { ...cur, profilesError: null, retrySeq: cur.retrySeq + 1 };
    });
  };

  const submitRotateModal = () => {
    if (!rotateModal || busy) return;
    if (rotateModal.kind === "switch_agent" && !rotateModal.engine) return;
    const extra: {
      targetEngine?: string;
      targetModel?: string;
      targetEffort?: string;
      targetProfile?: string;
      skipWait?: boolean;
    } = {};
    if (rotateModal.kind === "switch_agent" && rotateModal.engine) {
      extra.targetEngine = rotateModal.engine;
    } else if (rotateModal.kind === "force_rotate" && rotateModal.engine) {
      extra.targetEngine = rotateModal.engine;
    }
    if (rotateModal.model) extra.targetModel = rotateModal.model;
    if (rotateModal.effort && rotateEfforts.length > 0) extra.targetEffort = rotateModal.effort;
    if (rotateModal.profileId) extra.targetProfile = rotateModal.profileId;
    if (rotateModal.kind === "force_rotate" && rotateModal.skipWait) extra.skipWait = true;
    void runRotate(rotateModal.kind === "switch_agent" ? "auto" : "force", extra);
  };

  const handleCancelRotate = async () => {
    const cancelRole = member?.name || activeRotateEntry?.role || extractRotateRoleLabel(paneExtra);
    setMenuOpen(false);
    if (!cancelRole) {
      setNotice(t("session.error.cancelRotateFailed"));
      return;
    }
    setOptimisticLock(targetTerm);
    setBusy(true);
    setNotice(null);
    try {
      const res = await cancelRotate(workspace.id, cancelRole);
      if (!res.ok) {
        setNotice(res.error || t("session.error.cancelRotateFailed"));
      }
    } catch (e) {
      setNotice(e instanceof Error ? e.message : t("session.error.cancelRotateFailed"));
    } finally {
      setBusy(false);
      clearOptimisticLock(targetTerm);
      void refreshRotates();
      onChanged();
    }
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

  if (closedSession) return null;

  const ageText = formatCompactAge(pane.changed_at);
  const isSubcliChild = Boolean(pane.parent_pane_id);
  const showSubdir = shouldShowSessionSubdir(pane.foreground_cwd || pane.cwd, workspace.dir);
  const badgeItems = buildSharedSeatBadges({
    t, specialState, needsPermission, needsDecision, decisionCount, decisionQuestion, dismissDisabled: dismissBusy,
    onDismissDecision: () => void handleDismissDecision(), overThresholdTitle: isOverThreshold ? overThresholdTitle : null,
  });
  const hasBadges = badgeItems.length > 0;

  return (
    <div
      ref={rowRef}
      className={`ch-sb-pane-row${selected ? " is-selected" : ""}${isSubcliChild ? " is-subcli-child" : ""}${menuOpen ? " is-menu-open" : ""}`}
      data-session-row={pane.pane_id}
      data-seat-name={member?.name ?? ""}
      data-has-badges={hasBadges ? "1" : "0"}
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
          <span className="ch-sb-pane-title">
            {member ? (
              <>
                <span className="ch-sb-seat-pos">{`[${member.position}] `}</span>
                <span className="ch-sb-seat-name">{member.name}</span>
              </>
            ) : (
              titleLine
            )}
          </span>
          {showSubdir && <span className="ch-sb-pane-sub">{dirLabel}</span>}
        </span>
      </button>

      <div className="ch-sb-pane-tail">
        <span className="ch-sb-tail-default">
          {hasBadges ? (
            <SeatBadgeGroup items={badgeItems} rowRef={rowRef} />
          ) : (
            ageText && <span className="ch-sb-pane-age" data-pane-age={ageText}>{ageText}</span>
          )}
          <SessionStatusDot color={dotInfo.color} hoverReason={dotInfo.hoverReason} />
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
              if (!menuOpen) {
                setPaneIdCopyState("idle");
                void ensureSessionInfo();
              }
              setMenuOpen((v) => !v);
            }}
          >
            …
          </button>

          {menuOpen && (
            <div className="ch-sb-menu" role="menu" data-session-menu={pane.pane_id}>
              {specialState === "revive_failed" && member && (
                <button type="button" role="menuitem" className="ch-sb-menu-item" data-session-action="revive" disabled={busy || watching} onClick={() => { setMenuOpen(false); void handleRevive(); }}>
                  {t("session.action.revive")}
                </button>
              )}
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
              {(() => {
                // D-112 M19/M20：rotating 整体置灰；rotating_blocked 可点开，
                // 候选由 switch-options 限定为仅当前生效官方环境。
                const switchDisabled =
                  watching ||
                  busy ||
                  !isShellSwitchEngine(engine) ||
                  rotateState === "rotating" ||
                  isApiSeat;
                return (
                  <button
                    type="button"
                    role="menuitem"
                    className="ch-sb-menu-item"
                    disabled={switchDisabled}
                    onClick={() => void openSwitchProfile()}
                  >
                    {t("session.menu.switchProfile")}
                  </button>
                );
              })()}
              {needsDecision && (
                <button
                  type="button"
                  role="menuitem"
                  className="ch-sb-menu-item"
                  data-session-action="dismiss-decision"
                  disabled={dismissBusy}
                  onClick={() => {
                    setMenuOpen(false);
                    void handleDismissDecision();
                  }}
                >
                  {`${t("sidebar.needsDecision")} ×`}
                </button>
              )}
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
                    disabled={watching || busy}
                    onClick={() => void openSwitchAgentRotate()}
                  >
                    {t("session.menu.rotateSwitchAgent")}
                  </button>
                  <button
                    type="button"
                    role="menuitem"
                    className="ch-sb-menu-item"
                    disabled={watching || busy}
                    onClick={() => void openForceRotate()}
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
          dialogProps={rotateModal ? { "data-rotate-modal": rotateModal.kind } : undefined}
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
                {modal.loading ? (
                  <div className="ch-modal-field">{t("session.rotate.loading")}</div>
                ) : !modal.allowed ? (
                  <div className="ch-modal-warn" role="alert" data-switch-blocked="1">
                    {modal.reason || "当前会话不支持原壳换号"}
                  </div>
                ) : (
                  <select
                    className="select"
                    data-switch-profile-select="1"
                    value={modal.selectedId}
                    onChange={(e) => setModal({ ...modal, selectedId: e.target.value })}
                  >
                    {modal.options.map((opt) => {
                      const label = opt.isCurrent && opt.deleted
                        ? `${opt.name}（已删除 · 当前生效环境）`
                        : opt.isCurrent
                          ? `${opt.name}（生效环境）`
                          : opt.name;
                      return (
                        <option
                          key={opt.profileId}
                          value={opt.profileId}
                          disabled={!opt.selectable}
                          title={opt.disabledReason ?? undefined}
                        >
                          {label}
                        </option>
                      );
                    })}
                  </select>
                )}
                <div className="ch-modal-foot">
                  <button type="button" className="btn" disabled={busy} onClick={() => setModal(null)}>
                    {t("workspace.action.cancel")}
                  </button>
                  <button
                    type="button"
                    className="btn btn-primary"
                    data-switch-profile-confirm="1"
                    disabled={
                      busy ||
                      modal.loading ||
                      !modal.allowed ||
                      !modal.selectedId ||
                      !modal.options.find((o) => o.profileId === modal.selectedId)?.selectable
                    }
                    onClick={() => void confirmSwitchProfile()}
                  >
                    {t("workspace.action.save")}
                  </button>
                </div>
              </>
            )}

            {rotateModal && (
              <>
                <h3 className="ch-modal-title">
                  {rotateModal.kind === "switch_agent"
                    ? t("session.menu.rotateSwitchAgent")
                    : t("session.menu.rotateForce")}
                </h3>
                {(rotateModal.capabilitiesError || rotateModal.profilesError) && (
                  <div className="ch-modal-warn" role="alert" data-rotate-load-error="1">
                    <span>
                      {t("session.rotate.loadFailed", {
                        err: rotateModal.capabilitiesError ?? rotateModal.profilesError ?? "",
                      })}
                    </span>{" "}
                    <button
                      type="button"
                      className="btn"
                      data-rotate-retry="1"
                      onClick={() => void retryRotateModalLoad()}
                    >
                      {t("session.rotate.retry")}
                    </button>
                  </div>
                )}
                <label className="ch-modal-field">
                  <span>{t("session.info.engine")}</span>
                  <select
                    className="select"
                    data-rotate-engine="1"
                    value={rotateModal.engine}
                    onChange={(e) => handleRotateEngineChange(e.target.value)}
                  >
                    {rotateModal.kind === "force_rotate" && (
                      <option value="">{t("session.rotate.keepCurrentEngine", { engine })}</option>
                    )}
                    {rotateModal.agents.map((a, idx) => {
                      const agentEngine = typeof a?.engine === "string" ? a.engine : "";
                      if (!agentEngine) return null;
                      const agentLabel = typeof a?.label === "string" && a.label ? a.label : agentEngine;
                      return <option key={`${agentEngine}-${idx}`} value={agentEngine}>{agentLabel}</option>;
                    })}
                  </select>
                </label>
                <label className="ch-modal-field">
                  <span>{t("session.rotate.profileLabel")}</span>
                  <select
                    className="select"
                    data-rotate-profile="1"
                    value={rotateModal.profileId}
                    onChange={(e) => handleRotateProfileChange(e.target.value)}
                  >
                    <option value="">
                      {rotateModal.kind === "force_rotate"
                        ? t("session.rotate.keepCurrentProfile")
                        : t("session.rotate.defaultOption")}
                    </option>
                    <option value="native">{t("session.rotate.nativeProfile")}</option>
                    {rotateProfiles.map((p, idx) => {
                      const profileId = typeof p?.id === "string" ? p.id : "";
                      if (!profileId) return null;
                      // C932：固定项文案本地化（当前挂载名 / 未挂载禁用）
                      const profileName = p.apiEnvironment
                        ? p.disabled
                          ? t("session.rotate.apiEnvironmentUnmounted")
                          : t("session.rotate.apiEnvironmentMounted", {
                              name: typeof p.name === "string" && p.name ? p.name : profileId,
                            })
                        : typeof p.name === "string" && p.name
                          ? p.name
                          : profileId;
                      return (
                        <option key={`${profileId}-${idx}`} value={profileId} disabled={p.disabled === true}>
                          {profileName}
                        </option>
                      );
                    })}
                  </select>
                </label>
                <label className="ch-modal-field">
                  <span>{t("session.rotate.modelLabel")}</span>
                  <select
                    className="select"
                    data-rotate-model="1"
                    value={rotateModal.model}
                    onChange={(e) => handleRotateModelChange(e.target.value)}
                  >
                    <option value="">{t("session.rotate.defaultOption")}</option>
                    {rotateModels.map((m, idx) => {
                      const modelId = typeof m?.id === "string" ? m.id : "";
                      if (!modelId) return null;
                      const modelLabel = typeof m?.label === "string" && m.label ? m.label : modelId;
                      return <option key={`${modelId}-${idx}`} value={modelId}>{modelLabel}</option>;
                    })}
                  </select>
                </label>
                {rotateEfforts.length > 0 && (
                  <label className="ch-modal-field">
                    <span>{t("session.rotate.effortLabel")}</span>
                    <select
                      className="select"
                      data-rotate-effort="1"
                      value={rotateModal.effort}
                      onChange={(e) => patchRotateModal({ effort: e.target.value })}
                    >
                      <option value="">{t("session.rotate.defaultOption")}</option>
                      {rotateEfforts.map((lv, idx) => {
                        const level = typeof lv === "string" ? lv : "";
                        if (!level) return null;
                        return <option key={`${level}-${idx}`} value={level}>{level}</option>;
                      })}
                    </select>
                  </label>
                )}
                {rotateModal.kind === "force_rotate" && (
                  <label className="ch-modal-row" style={{ fontSize: "var(--fs-sm)", cursor: "pointer" }}>
                    <input
                      type="checkbox"
                      data-rotate-skip-wait="1"
                      checked={rotateModal.skipWait}
                      onChange={(e) => patchRotateModal({ skipWait: e.target.checked })}
                    />
                    <span>{t("session.rotate.skipWaitLabel")}</span>
                  </label>
                )}
                <div className="ch-modal-foot">
                  <button type="button" className="btn" disabled={busy} onClick={() => setModal(null)}>
                    {t("workspace.action.cancel")}
                  </button>
                  <button
                    type="button"
                    className="btn btn-primary"
                    data-rotate-confirm="1"
                    disabled={busy || (rotateModal.kind === "switch_agent" && !rotateModal.engine)}
                    onClick={() => submitRotateModal()}
                  >
                    {rotateModal.kind === "switch_agent"
                      ? t("session.menu.rotateSwitchAgent")
                      : t("session.menu.rotateForce")}
                  </button>
                </div>
              </>
            )}
        </CodingHubModal>
      )}
    </div>
  );
}
