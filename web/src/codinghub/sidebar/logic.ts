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
  if (!member) return "none";
  const wsDir = normalizeDirPath(workspace.dir);
  const terms = new Set<string>(
    [member.terminal, member.hcTerm, pane?.pane_id, pane?.terminal_id].filter((v): v is string => Boolean(v)),
  );

  for (const rot of activeRotates) {
    const rotDir = normalizeDirPath(rot.dir);
    const rotProj = (rot.project || "").trim();
    const sameProject = rotDir
      ? rotDir === wsDir
      : rotProj
        ? (rotProj === basenameOf(wsDir) || normalizeDirPath(rotProj) === wsDir)
        : true;
    const termHit = (rot.hcTerm && terms.has(rot.hcTerm)) || (rot.address && terms.has(rot.address));
    const roleHit = sameProject && rot.role === member.name;
    if (termHit || roleHit) {
      return rot.lifecycle === "rotating_blocked" ? "rotating_blocked" : "rotating";
    }
  }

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

/** 计算活会话菜单中各操作按钮的显隐与禁用状态（覆盖 AT7 各项判定）。 */
export function computeSessionMenuState(opts: {
  member: WorkspaceMember | null;
  isProject: boolean;
  specialState: SpecialSeatState;
  activeProfileName?: string | null;
}): SessionMenuState {
  const { member, isProject, specialState, activeProfileName } = opts;
  const isActiveSeat = Boolean(isProject && member);
  const isRotating = specialState === "rotating" || specialState === "rotating_blocked";

  let restartAccountMismatch: { current: string; seat: string } | null = null;
  const seatProfile = member?.seatAccount?.profileName?.trim() || "";
  const activeProfile = activeProfileName?.trim() || "";
  if (isActiveSeat && seatProfile && activeProfile && seatProfile !== activeProfile) {
    restartAccountMismatch = { current: activeProfile, seat: seatProfile };
  }

  return {
    canClose: !isActiveSeat,
    closeDisabledReason: isActiveSeat ? "seat_active" : null,
    showRotateActions: isActiveSeat,
    rotateActionsDisabled: isRotating,
    showCancelRotate: isActiveSeat && isRotating,
    restartAccountMismatch,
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
