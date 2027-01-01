import type { HerdrPane } from "../../../shared/protocol.ts";
import type { ActiveRotateEntry, WatchdogAlertItem } from "../status/types.ts";
import type {
  CodingHubWorkspace,
  PanelDiscoveredSession,
  SessionGroupDotState,
  SessionMenuState,
  SpecialSeatState,
  TeamSeatDraft,
  TeamValidationResult,
  WorkspaceMember,
} from "./types.ts";

export function normalizeDirPath(raw: string | null | undefined): string {
  if (!raw) return "";
  const replaced = raw.replace(/\\/g, "/").trim();
  if (replaced === "/") return "/";
  return replaced.replace(/\/+$/, "");
}

/** 判断 targetPath 是否落在 dirPath 目录或其子目录内（严格按路径边界匹配，避免 /a/b 误命中 /a/b2）。 */
export function isPathInsideDir(targetPath: string | null | undefined, dirPath: string | null | undefined): boolean {
  const target = normalizeDirPath(targetPath);
  const dir = normalizeDirPath(dirPath);
  if (!target || !dir) return false;
  if (dir === "/") return target.startsWith("/");
  return target === dir || target.startsWith(`${dir}/`);
}

/** 上半区排序：置顶优先，其次按 order 升序，再按创建时间与名称稳定排序。 */
export function sortWorkspaces(workspaces: readonly CodingHubWorkspace[]): CodingHubWorkspace[] {
  return [...workspaces].sort((a, b) => {
    if (a.pinned !== b.pinned) return a.pinned ? -1 : 1;
    if (a.order !== b.order) return a.order - b.order;
    const at = a.createdAt ?? "";
    const bt = b.createdAt ?? "";
    if (at !== bt) return at.localeCompare(bt);
    return a.name.localeCompare(b.name);
  });
}

/**
 * 按最长路径前缀将 herdr 活会话归属到 CodingHub 工作区。
 * 契约要求：不属于任何已登记工作区的会话一律不显示。
 */
export function assignPanesToWorkspaces(
  workspaces: readonly CodingHubWorkspace[],
  panes: readonly HerdrPane[],
): Map<string, HerdrPane[]> {
  const result = new Map<string, HerdrPane[]>();
  for (const ws of workspaces) result.set(ws.id, []);

  const normalized = workspaces.map((ws) => ({
    ws,
    dir: normalizeDirPath(ws.dir),
  }));

  for (const pane of panes) {
    const candidatePath = pane.foreground_cwd || pane.cwd || "";
    if (!candidatePath) continue;
    let bestWs: CodingHubWorkspace | null = null;
    let bestLen = -1;
    for (const item of normalized) {
      if (!item.dir) continue;
      if (isPathInsideDir(candidatePath, item.dir) && item.dir.length > bestLen) {
        bestWs = item.ws;
        bestLen = item.dir.length;
      }
    }
    if (bestWs) {
      result.get(bestWs.id)!.push(pane);
    }
  }
  return result;
}

/** 将某活会话匹配到项目的在职席位（终端地址、hcTerm 或 nativeId 任一命中）。 */
export function resolveMemberForPane(
  workspace: CodingHubWorkspace,
  pane: HerdrPane,
): WorkspaceMember | null {
  if (workspace.kind !== "project" || !Array.isArray(workspace.members)) return null;
  const sessionId = pane.agent_session?.value ?? null;
  for (const member of workspace.members) {
    if (
      (member.terminal && (member.terminal === pane.pane_id || member.terminal === pane.terminal_id)) ||
      (member.hcTerm && member.hcTerm !== "—" && (
        member.hcTerm === pane.label ||
        member.hcTerm === pane.pane_id ||
        member.hcTerm === pane.terminal_id
      )) ||
      (sessionId && member.nativeId && member.nativeId === sessionId)
    ) {
      return member;
    }
  }
  return null;
}

/** 判定单个席位会话的特殊状态（重生中 / 重生阻塞 / 复活中 / 复活失败）。 */
export function resolveSpecialSeatState(opts: {
  workspace: CodingHubWorkspace;
  member: WorkspaceMember | null;
  pane?: HerdrPane;
  activeRotates: readonly ActiveRotateEntry[];
  alerts: readonly WatchdogAlertItem[];
}): SpecialSeatState {
  const { workspace, member, pane, activeRotates, alerts } = opts;
  const wsDir = normalizeDirPath(workspace.dir);
  // T855 (I-564): even when roster.md nativeId drifted and member is null,
  // still match activeRotates by paneId / terminalId / label / codinghub.role.
  const matchedRotate = findActiveRotateForPane({
    activeRotates,
    workspaceDir: workspace.dir,
    member,
    pane: pane
      ? {
          pane_id: pane.pane_id,
          terminal_id: pane.terminal_id,
          label: pane.label,
          address: (pane as { address?: unknown }).address,
          labels: (pane as { labels?: unknown }).labels,
          state_labels: (pane as { state_labels?: unknown }).state_labels,
        }
      : null,
  });
  if (matchedRotate) {
    return matchedRotate.lifecycle === "rotating_blocked" ? "rotating_blocked" : "rotating";
  }
  if (!member) return "none";

  for (const alert of alerts) {
    const alertDir = normalizeDirPath(alert.dir || alert.project);
    if (alertDir && alertDir !== wsDir) continue;
    if (alert.role && alert.role !== member.name) continue;
    const ev = (alert.event || "").toLowerCase();
    if (ev.includes("revive_fail") || ev.includes("revive-fail") || ev.includes("dead")) {
      return "revive_failed";
    }
    if (ev.includes("reviv")) {
      return "reviving";
    }
  }

  const st = (member.status || "").toLowerCase();
  if (st.includes("revive_failed")) return "revive_failed";
  if (st.includes("reviving")) return "reviving";
  return "none";
}

/**
 * 计算工作区组头的状态汇总点。
 * 优先级（契约 S2.3 / AT7）：等你回复 / 掉线 / 复活失败 / 重生阻塞 > 工作中 / 重生中 > 闲置。
 */
export function computeGroupDotState(
  items: readonly { agentStatus?: string | null; specialState?: SpecialSeatState; offline?: boolean }[],
): SessionGroupDotState {
  let hasWorking = false;
  for (const item of items) {
    const st = (item.agentStatus || "").toLowerCase();
    const sp = item.specialState || "none";
    if (
      item.offline ||
      sp === "revive_failed" ||
      sp === "reviving" ||
      sp === "rotating_blocked" ||
      st === "blocked" ||
      st === "asking" ||
      st === "permission" ||
      st === "question" ||
      st === "auth" ||
      st === "error"
    ) {
      return "attention";
    }
    if (sp === "rotating" || st === "working" || st === "busy" || st === "running") {
      hasWorking = true;
    }
  }
  return hasWorking ? "working" : "idle";
}

export type SessionDotColor = "red" | "green" | "gray" | "yellow";

export interface CoreSeatStateLike {
  state?: unknown;
  unknownReason?: string | null;
  errorDetail?: string | null;
  /** D-133 黄标：与 codinghub-core SeatStateRecord 扁平字段对齐（needsDecision/decisionQuestion）。 */
  needsDecision?: boolean;
  decisionQuestion?: string | null;
}

/**
 * I-457 四色状态点全函数（永不抛错、永不 console.error）。
 * - error -> red
 * - working | blocked -> green
 * - idle | done | offline -> gray
 * - 其余（unknown / null / undefined / 未识别字符串）-> yellow
 */
export function resolveManagedSessionDot(
  coreEntry: CoreSeatStateLike | null | undefined,
): { color: SessionDotColor; hoverReason: string | null } {
  const st = typeof coreEntry?.state === "string" ? coreEntry.state.trim().toLowerCase() : "";
  if (st === "error") {
    const detail = typeof coreEntry?.errorDetail === "string" ? coreEntry.errorDetail.trim() : "";
    return { color: "red", hoverReason: detail || "error" };
  }
  if (st === "working" || st === "blocked") {
    return { color: "green", hoverReason: null };
  }
  if (st === "idle" || st === "done" || st === "offline") {
    return { color: "gray", hoverReason: null };
  }
  const unknownReason = typeof coreEntry?.unknownReason === "string" ? coreEntry.unknownReason.trim() : "";
  return {
    color: "yellow",
    hoverReason: unknownReason || (st ? `unrecognized_state:${st}` : "core_no_response"),
  };
}

/** 按候选终端标识在 coreSeatStates.byTerminal 中查找对应条目。 */
export function lookupCoreSeatStateEntry<T extends CoreSeatStateLike>(
  byTerminal: Record<string, T> | null | undefined,
  candidates: readonly unknown[],
): T | null {
  if (!byTerminal || typeof byTerminal !== "object") return null;
  for (const raw of candidates) {
    if (typeof raw !== "string") continue;
    const key = raw.trim();
    if (!key || key === "—") continue;
    if (Object.prototype.hasOwnProperty.call(byTerminal, key)) {
      return byTerminal[key] ?? null;
    }
  }
  return null;
}

/**
 * I-457 组头四色状态聚合：strict priority red > yellow > green > gray（全灰或空为 gray，其余兜底 yellow）。
 * specialState 映射：revive_failed -> red, rotating_blocked/reviving -> yellow, rotating -> green。
 */
export function computeManagedGroupDotColor(
  items: readonly { color?: SessionDotColor | null; specialState?: SpecialSeatState }[],
): SessionDotColor {
  if (items.length === 0) return "gray";
  let hasYellow = false;
  let hasGreen = false;
  let hasOther = false;
  for (const item of items) {
    const sp = item.specialState || "none";
    const c = item.color;
    if (sp === "revive_failed" || c === "red") {
      return "red";
    }
    if (sp === "rotating_blocked" || sp === "reviving" || c === "yellow") {
      hasYellow = true;
    } else if (sp === "rotating" || c === "green") {
      hasGreen = true;
    } else if (c === "gray" || c === null || c === undefined) {
      // gray or unset
    } else {
      hasOther = true;
    }
  }
  if (hasYellow || hasOther) return "yellow";
  if (hasGreen) return "green";
  return "gray";
}

/** 从 herdr 标签/胶囊读取 codinghub.lifecycle（兼容对象/数组、state_labels/labels 与直接 lifecycle 字段）。 */
export function extractRotateLifecycleLabel(source: unknown): string {
  if (!source || typeof source !== "object") return "";
  const rec = source as Record<string, unknown>;
  const direct = typeof rec.lifecycle === "string" ? rec.lifecycle.trim().toLowerCase() : "";
  if (direct) return direct;
  for (const container of [rec.state_labels, rec.labels]) {
    if (Array.isArray(container)) {
      for (const item of container) {
        if (typeof item !== "string") continue;
        const match = /^\s*(?:codinghub\.)?lifecycle\s*=\s*(.*?)\s*$/.exec(item);
        const value = match?.[1]?.trim().toLowerCase() ?? "";
        if (value) return value;
      }
    } else if (container && typeof container === "object") {
      const map = container as Record<string, unknown>;
      const raw = map["codinghub.lifecycle"] ?? map.lifecycle;
      const value = typeof raw === "string" ? raw.trim().toLowerCase() : "";
      if (value) return value;
    }
  }
  return "";
}

/** 读取残留的席位角色名（非匹配成员时用于向 cancelRotate 提供 name；兼容标签对象/数组）。 */
export function extractRotateRoleLabel(source: unknown): string {
  if (!source || typeof source !== "object") return "";
  const rec = source as Record<string, unknown>;
  for (const container of [rec.state_labels, rec.labels]) {
    if (Array.isArray(container)) {
      for (const item of container) {
        if (typeof item !== "string") continue;
        const match = /^\s*(?:codinghub\.)?(?:role|seat)\s*=\s*(.*?)\s*$/.exec(item);
        const value = match?.[1]?.trim() ?? "";
        if (value) return value;
      }
    } else if (container && typeof container === "object") {
      const map = container as Record<string, unknown>;
      for (const key of ["codinghub.role", "codinghub.seat", "role", "seat"]) {
        const value = typeof map[key] === "string" ? (map[key] as string).trim() : "";
        if (value) return value;
      }
    }
  }
  return "";
}

export type RotateBlockKind = "none" | "rotating" | "rotating_blocked";

/**
 * D-112 M19/M20：区分「rotating（重生进行中，整体锁定）」与
 * 「rotating_blocked（重生阻塞，仅当前生效官方环境可原地拉活）」。
 * 兼容残留 lifecycle 标签与活跃重生条目；活跃条目无 lifecycle 时保守按 rotating。
 */
export function resolveRotateBlockKind(opts: {
  specialState: SpecialSeatState;
  pane?: unknown;
  member?: unknown;
  activeRotateLifecycle?: string | null;
  hasActiveRotate?: boolean;
}): RotateBlockKind {
  if (opts.specialState === "rotating") return "rotating";
  if (opts.specialState === "rotating_blocked") return "rotating_blocked";
  const labelLifecycle = extractRotateLifecycleLabel(opts.pane) || extractRotateLifecycleLabel(opts.member);
  const entryLifecycle =
    typeof opts.activeRotateLifecycle === "string" ? opts.activeRotateLifecycle.trim().toLowerCase() : "";
  const lifecycle = labelLifecycle || entryLifecycle;
  if (lifecycle === "rotating" || lifecycle === "rotating_blocked") return lifecycle;
  if (opts.hasActiveRotate) return "rotating";
  return "none";
}

/** 会话是否处于重生/重生阻塞（含残留 lifecycle 标签；D-109 前端消阻塞触发条件）。 */
export function isRotateBlocked(opts: {
  specialState: SpecialSeatState;
  pane?: unknown;
  member?: unknown;
}): boolean {
  return resolveRotateBlockKind({ ...opts, hasActiveRotate: false }) !== "none";
}

/** 从 herdr 标签（state_labels / labels，对象或数组形态）读取指定键的值。 */
export function extractHerdrLabelValue(source: unknown, keys: readonly string[]): string {
  if (!source || typeof source !== "object") return "";
  const rec = source as Record<string, unknown>;
  for (const container of [rec.state_labels, rec.labels]) {
    if (Array.isArray(container)) {
      for (const item of container) {
        if (typeof item !== "string") continue;
        const eq = item.indexOf("=");
        if (eq < 0) continue;
        const key = item.slice(0, eq).trim();
        if (!keys.includes(key)) continue;
        const value = item.slice(eq + 1).trim();
        if (value) return value;
      }
    } else if (container && typeof container === "object") {
      const map = container as Record<string, unknown>;
      for (const key of keys) {
        const raw = map[key];
        if (typeof raw === "string" && raw.trim() !== "") return raw.trim();
      }
    }
  }
  return "";
}

function isAccountApiDirPath(dir: unknown): boolean {
  if (typeof dir !== "string") return false;
  const trimmed = dir.trim().replace(/\\/g, "/").replace(/\/+$/, "");
  if (!trimmed) return false;
  const base = trimmed.split("/").filter(Boolean).pop() ?? "";
  return base.toLowerCase() === "account-api";
}

/**
 * D-112 M10/M16：按准确身份字段判定活会话是否跑在第三方 API / api_key 环境，
 * 绝不按展示名是否含 "api" 猜测（官方副本名字里带 api 不得误判）。
 * 字段来源：profile_id == "account-api"、实例/账户目录 basename == "account-api"、
 * 或后端 `/api/v1/instances` 的 accountLabel `API·<name>`（仅 AuthKind::ApiKey 生成）。
 * 拿不到准确字段时返回 false，由 `switch-options` 的 `allowed` 兜底决定。
 */
export function isApiAccountIdentity(opts: {
  profileIds?: readonly unknown[];
  dirs?: readonly unknown[];
  accountLabel?: string | null;
}): boolean {
  for (const pid of opts.profileIds ?? []) {
    if (typeof pid === "string" && pid.trim().toLowerCase() === "account-api") return true;
  }
  for (const dir of opts.dirs ?? []) {
    if (isAccountApiDirPath(dir)) return true;
  }
  const label = typeof opts.accountLabel === "string" ? opts.accountLabel.trim() : "";
  return label.startsWith("API·");
}

/** 找到与某窗格/席位匹配的活跃重生条目（含非成员窗格，供 cancel 目标与阻塞判定使用）。 */
export function findActiveRotateForPane(opts: {
  activeRotates?: readonly ActiveRotateEntry[] | null;
  workspaceDir?: string | null;
  member?: WorkspaceMember | null;
  pane?: {
    pane_id?: string | null;
    terminal_id?: string | null;
    label?: string | null;
    address?: unknown;
    labels?: unknown;
    state_labels?: unknown;
  } | null;
}): ActiveRotateEntry | null {
  const { activeRotates, workspaceDir, member, pane } = opts;
  if (!Array.isArray(activeRotates) || activeRotates.length === 0) return null;
  const terms = new Set<string>();
  const addTerm = (value: unknown) => {
    if (typeof value === "string" && value.trim() !== "") terms.add(value.trim());
  };
  addTerm(pane?.pane_id);
  addTerm(pane?.terminal_id);
  addTerm(pane?.label);
  addTerm(pane?.address);
  addTerm(member?.terminal);
  addTerm(member?.hcTerm);
  const paneRole = extractRotateRoleLabel(pane);
  const wsDir = normalizeDirPath(workspaceDir || "");
  for (const rot of activeRotates) {
    if (!rot || typeof rot !== "object") continue;
    const rotDir = normalizeDirPath(rot.dir || "");
    const rotProj = (rot.project || "").trim();
    const sameProject = rotDir
      ? Boolean(wsDir && rotDir === wsDir)
      : rotProj
        ? Boolean(wsDir && (rotProj === basenameOf(wsDir) || normalizeDirPath(rotProj) === wsDir))
        : false;
    if (!sameProject) continue;
    const rotTerms = [rot.hcTerm, rot.address]
      .filter((value): value is string => typeof value === "string" && value.trim() !== "")
      .map((value) => value.trim());
    const termHit = rotTerms.some((term) => terms.has(term));
    const roleHit = Boolean(
      (member && rot.role === member.name)
      || (paneRole && rot.role === paneRole),
    );
    if (termHit || roleHit) return rot;
  }
  return null;
}

const SHELL_SWITCH_ENGINES = new Set(["agy", "antigravity", "claude", "codex"]);

/** 判断引擎是否支持原壳换号（D-112：仅 agy/claude/codex）。 */
export function isShellSwitchEngine(engine: string | null | undefined): boolean {
  return SHELL_SWITCH_ENGINES.has((engine ?? "").trim().toLowerCase());
}

/** 计算活会话菜单中各操作按钮的显隐与禁用状态（覆盖 AT7 各项判定）。 */
export function computeSessionMenuState(opts: {
  member: WorkspaceMember | null;
  isProject: boolean;
  specialState: SpecialSeatState;
  activeProfileName?: string | null;
  /** D-109：pane/member 残留 lifecycle 阻塞标签（specialState 为 none 时也视为重生态）。 */
  rotateBlocked?: boolean;
}): SessionMenuState {
  const { member, isProject, specialState, rotateBlocked = false } = opts;
  const isActiveSeat = Boolean(isProject && member);
  const isRotating = specialState === "rotating" || specialState === "rotating_blocked" || rotateBlocked === true;

  return {
    // D-109：rotating / rotating_blocked 下解除 human 前端入口禁用（不再因新生锁/标签拦截）；
    // 非重生态的在职席位仍保留 seat_active 提示（不改变既有撤席保护）。
    canClose: !isActiveSeat || isRotating,
    closeDisabledReason: !isActiveSeat || isRotating ? null : "seat_active",
    showRotateActions: isActiveSeat,
    // 兼容既有字段：仅「原 agent 重生」沿用 rotating 禁用；强制重生/换 Agent 重生在 SessionRow 解禁。
    rotateActionsDisabled: isRotating,
    // T855 (I-564): allow cancelling rotation even when member is null due to nativeId drift.
    showCancelRotate: isProject && isRotating,
  };
}

/** 校验团队配置表单：缺 leader 不可保存；同一非空会话不可占两个席位。 */
export function validateTeamSeats(seats: readonly TeamSeatDraft[]): TeamValidationResult {
  const leader = seats.find((s) => s.position === "leader");
  if (!leader) {
    return { valid: false, error: "missing_leader" };
  }
  const seen = new Set<string>();
  for (const seat of seats) {
    const term = seat.hcTerm.trim();
    if (!term || term === "—") continue;
    if (seen.has(term)) {
      return { valid: false, error: "duplicate_session", duplicateTerm: term };
    }
    seen.add(term);
  }
  return { valid: true, error: null };
}

/** 历史会话过滤与按 agent 分组（组内按 updatedAt 倒序；剔除运行中与新生中会话）。 */
export function groupHistorySessionsByAgent(
  sessions: readonly PanelDiscoveredSession[],
  workspaceDir: string,
): Array<{ agent: string; items: PanelDiscoveredSession[] }> {
  const buckets = new Map<string, PanelDiscoveredSession[]>();
  for (const session of sessions) {
    if (!isPathInsideDir(session.cwd, workspaceDir)) continue;
    if (!canDeleteHistorySession(session)) continue;
    const key = session.agent || "other";
    const list = buckets.get(key) ?? [];
    list.push(session);
    buckets.set(key, list);
  }
  const result: Array<{ agent: string; items: PanelDiscoveredSession[] }> = [];
  for (const [agent, items] of buckets) {
    items.sort((a, b) => Date.parse(b.updatedAt || "") - Date.parse(a.updatedAt || ""));
    result.push({ agent, items });
  }
  result.sort((a, b) => a.agent.localeCompare(b.agent));
  return result;
}

/** 历史会话是否允许删除：运行中或重生中的不可删。 */
export function canDeleteHistorySession(session: PanelDiscoveredSession): boolean {
  if (session.runningInstanceName || session.runningInstanceAddress) return false;
  if (session.lifecycle === "rotating" || session.lifecycle === "rotating_blocked") return false;
  return true;
}

/** 过滤归属于当前工作区的回收站会话（无 cwd 元数据时保守展示）。 */
export function filterTrashedSessionsForWorkspace<T extends { cwd?: string | null }>(
  entries: readonly T[],
  workspaceDir: string,
): T[] {
  return entries.filter((entry) => !entry.cwd || isPathInsideDir(entry.cwd, workspaceDir));
}

/** 检测路径是否与现有工作区冲突（用于新建工作区浏览目录置灰）。 */
export function detectWorkspacePathConflict(
  candidatePath: string,
  workspaces: readonly CodingHubWorkspace[],
): { conflict: "self" | "parent" | "child"; workspace: CodingHubWorkspace } | null {
  const target = normalizeDirPath(candidatePath);
  if (!target) return null;
  for (const ws of workspaces) {
    const dir = normalizeDirPath(ws.dir);
    if (!dir) continue;
    if (target === dir) return { conflict: "self", workspace: ws };
    if (isPathInsideDir(target, dir)) return { conflict: "child", workspace: ws };
    if (isPathInsideDir(dir, target)) return { conflict: "parent", workspace: ws };
  }
  return null;
}

export function basenameOf(path: string): string {
  const norm = normalizeDirPath(path);
  if (!norm || norm === "/") return norm || "/";
  const idx = norm.lastIndexOf("/");
  return idx >= 0 ? norm.slice(idx + 1) : norm;
}

const SHELL_NAMES = new Set(["shell", "bash", "zsh", "sh", "fish", "dash", "ksh", "tcsh", "csh", "nu", "pwsh"]);

/** 判断活会话前台是否为纯 shell（无 agent 或已知 shell 名称，I-272 ②）。 */
export function isShellSession(pane: Pick<HerdrPane, "agent" | "display_agent">): boolean {
  const raw = (pane.display_agent || pane.agent || "").trim().toLowerCase();
  if (!raw) return true;
  return SHELL_NAMES.has(raw);
}

/** 将绝对路径格式化为 ~/... 形式（I-272 ⑦）。 */
export function formatHomePath(rawPath: string, homeDir: string): string {
  const p = normalizeDirPath(rawPath);
  const home = normalizeDirPath(homeDir);
  if (!p) return "";
  if (p === "~" || p.startsWith("~/")) return p;
  if (!home) return p;
  if (p === home) return "~";
  if (p.startsWith(`${home}/`)) return `~${p.slice(home.length)}`;
  return p;
}

/** 将 ~/... 展示路径还原为绝对路径（供后端 API 提交，I-272 ⑦）。 */
export function expandHomePath(rawPath: string, homeDir: string): string {
  const trimmed = rawPath.replace(/\\/g, "/").trim();
  const home = normalizeDirPath(homeDir);
  if (!trimmed) return "";
  if (trimmed === "~") return home || "~";
  if (trimmed.startsWith("~/")) {
    return home ? `${home}/${trimmed.slice(2)}` : trimmed;
  }
  return trimmed;
}

/**
 * 历史会话 / 回收站本地短时间格式（I-319）：当年 `MM-DD HH:mm`，跨年 `YYYY-MM-DD HH:mm`。
 * 非法 / 空输入兜底返回原始字符串（null/undefined 返回 ""），绝不抛错。
 * `now` 可注入以便测试确定性比对年份，缺省用当前本地时间。
 */
export function formatShortLocalTime(
  value: string | number | null | undefined,
  now: Date | number = new Date(),
): string {
  if (value === null || value === undefined) return "";
  if (typeof value === "number" && !Number.isFinite(value)) return String(value);
  const raw = typeof value === "string" ? value : value;
  const text = typeof raw === "string" ? raw.trim() : raw;
  if (text === "") return "";
  const ms = typeof text === "number" ? text : Date.parse(text);
  if (!Number.isFinite(ms)) return typeof value === "string" ? value : String(value);
  const d = new Date(ms);
  if (Number.isNaN(d.getTime())) return typeof value === "string" ? value : String(value);
  const nowDate = now instanceof Date ? now : new Date(now);
  const pad = (n: number) => String(n).padStart(2, "0");
  const monthDay = `${pad(d.getMonth() + 1)}-${pad(d.getDate())} ${pad(d.getHours())}:${pad(d.getMinutes())}`;
  if (d.getFullYear() === nowDate.getFullYear()) return monthDay;
  return `${d.getFullYear()}-${monthDay}`;
}

/** 兼容别名：历史/回收站共用短格式（I-319）。 */
export const formatHistorySessionTime = formatShortLocalTime;

/**
 * herdr 窗格编号的合法形态（与 herdr-core/src/terminals.rs `SYMBOLS` / `id_shaped` 一致，D-064 铁律）：
 * `t` + 首位 `1-9` + 其余取自 `0123456789bcdfghjkmnpqrstvwxyz`（如 t19g / t1xx / t201）。
 */
export const HERDR_PANE_ID_RE = /^t[1-9][0123456789bcdfghjkmnpqrstvwxyz]*$/;

export interface HerdrPaneIdSource {
  pane_id?: string | null;
  terminal_id?: string | null;
  address?: string | null;
  id?: string | null;
  paneId?: string | null;
  term?: string | null;
  // 以下字段仅为声明不可用来源：绝不从 name/label/title 取编号（D-064）。
  name?: string | null;
  label?: string | null;
  title?: string | null;
}

/**
 * 提取 herdr 窗格编号（I-318 / D-064）：只认 pane_id / terminal_id / address / id / paneId / term
 * 中符合 `HERDR_PANE_ID_RE` 的合法编号；取不到或非 t 编号返回 null，绝不回退到名字/标签/标题。
 * 复合地址（如 `t440s/t1xx`、`local:t19g`）只校验最后一段，避免误把机器名当编号。
 */
export function extractHerdrPaneId(pane: HerdrPaneIdSource | null | undefined): string | null {
  if (!pane) return null;
  const candidates: string[] = [];
  for (const raw of [pane.pane_id, pane.terminal_id, pane.address, pane.id, pane.paneId, pane.term]) {
    if (typeof raw === "string" && raw.trim() !== "") candidates.push(raw.trim());
  }
  for (const c of candidates) {
    if (HERDR_PANE_ID_RE.test(c)) return c;
  }
  for (const c of candidates) {
    const parts = c.split(/[^A-Za-z0-9]+/).filter(Boolean);
    const last = parts[parts.length - 1];
    if (last && HERDR_PANE_ID_RE.test(last)) return last;
  }
  return null;
}

/** 提取路径最后一段名称（用于新建文件夹显示名自动跟随，I-272 ⑥）。 */
export function lastPathSegment(rawPath: string): string {
  const trimmed = rawPath.replace(/\\/g, "/").trim().replace(/\/+$/, "");
  if (!trimmed || trimmed === "~" || trimmed === "/") return "";
  const idx = trimmed.lastIndexOf("/");
  return idx >= 0 ? trimmed.slice(idx + 1) : trimmed;
}

/** D-148：仅当会话目录与工作区根目录不同时才展示灰字副标题。 */
export function shouldShowSessionSubdir(paneCwd: string | null | undefined, workspaceDir: string | null | undefined): boolean {
  const cwd = normalizeDirPath(paneCwd);
  return Boolean(cwd) && cwd !== normalizeDirPath(workspaceDir);
}

/** D-148/C1777：决策短标签文案一律不带数字（总条数仅放 tooltip）。 */
export function formatDecisionBadgeLabel(shortLabel: string, _count: number): string {
  return shortLabel.trim();
}

/** D-148：按行宽计算右侧标签组可展示的高优先级项数；无布局引擎回退全显。 */
export function computeVisibleBadgeCount(opts: {
  rowClientWidth: number;
  reservedNonBadgeWidth: number;
  badgeWidths: readonly number[];
  gapPx?: number;
  overflowPillWidthPx?: number;
}): number {
  const k = opts.badgeWidths.length;
  if (k === 0) return 0;
  if (!Number.isFinite(opts.rowClientWidth) || opts.rowClientWidth <= 0) return k;
  const gap = opts.gapPx ?? 4;
  const plusW = opts.overflowPillWidthPx ?? 24;
  const budget = opts.rowClientWidth - opts.reservedNonBadgeWidth;
  let totalAll = 0;
  for (let i = 0; i < k; i++) totalAll += Math.max(0, opts.badgeWidths[i] ?? 0);
  if (totalAll + gap * (k - 1) <= budget) return k;
  for (let m = k - 1; m >= 0; m--) {
    let sum = 0;
    for (let i = 0; i < m; i++) sum += Math.max(0, opts.badgeWidths[i] ?? 0);
    if ((m === 0 ? 0 : sum + gap * m) + plusW <= budget) return m;
  }
  return 0;
}

/** D-148/C1777：汇总工作区待处理数（复活失败/重生失败、权限、未消标决策；每席位决策计 1 件，超阈值不计入）。 */
export function computeWorkspacePendingCount(opts: {
  localItems: readonly { specialState: SpecialSeatState; needsPermission: boolean; needsDecision: boolean; decisionCount: number }[];
  pluginSeats: readonly { needsAttention: boolean; needsDecision: boolean; decisionCount: number }[];
}): number {
  let total = 0;
  for (const it of opts.localItems) {
    if (it.specialState === "revive_failed" || it.specialState === "rotating_blocked") total += 1;
    if (it.needsPermission) total += 1;
    if (it.needsDecision) total += 1;
  }
  for (const s of opts.pluginSeats) {
    if (s.needsAttention) total += 1;
    if (s.needsDecision) total += 1;
  }
  return total;
}
