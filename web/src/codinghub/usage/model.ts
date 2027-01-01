/**
 * 阶段 135 S4b + 阶段 137 S7：前端用量体系纯函数模型。
 *
 * 真实后端形状（agent-panel/src/models.rs，camelCase serde）：
 * - QuotaSnapshot { supported, planTier?, accountEmail?, windows[], isForbidden, error?, updatedAt }
 * - QuotaWindow   { id, label, group?, remainingPercent, resetAt?, detail? }
 *   窗口 id 因平台而异：five_hour / primary_5h / kimi_5h / rolling（5h）；
 *   seven_day / secondary_weekly / weekly（7d）；monthly / 30d（月度）。
 *   S7 起全部窗口（5h / 7d / 30d / 其他）全部保留并按 5h → 7d → 30d → 其他排序；
 *   agy（antigravity）的窗口按 group（gemini / claude_gpt）拆成独立条目。
 * 为兼容契约里可能出现的 fiveHour/weekly/usedPercent/resetsAt 等别名字段，
 * 归一化时一并接受别名，但以真实后端字段为准。
 */
import type { UsageCount, UsageGlance } from "../../lib/settings.ts";
import { CODINGHUB_ZH as zh } from "../i18n/index.ts";
import { extractLegacyBalanceText, isBalanceWindow, isLowBalanceWindow, isUnreadableQuota, resolveBalanceText } from "./balance.ts";
import { agentDisplayRank } from "../settings/agents/displayOrder.ts";
import { VENDOR_PRESETS } from "../settings/apipool/vendorRegistry.ts";

/** 用量文案翻译函数（组件传入 useT() 的结果；缺省时回落中文词典以保持既有纯函数调用兼容）。 */
export type UsageTranslator = (key: string, vars?: Record<string, string | number>) => string;

function applyUsageVars(text: string, vars?: Record<string, string | number>): string {
  if (!vars) return text;
  return text.replace(/\{(\w+)\}/g, (match, name: string) => (name in vars ? String(vars[name]) : match));
}

/** 缺省翻译：直接查 codinghub 中文字典（ComposerUsage 等未传 t 的既有调用保持中文输出）。 */
export const defaultUsageTranslator: UsageTranslator = (key, vars) => applyUsageVars(zh[key] ?? key, vars);

function tr(translate: UsageTranslator | undefined, key: string, vars?: Record<string, string | number>): string {
  return (translate ?? defaultUsageTranslator)(key, vars);
}

/** 按 vendorId 查标准供应商预设（复用 vendorRegistry 单一事实源）；无 vendorId / 未知供应商返回 undefined。 */
export function findVendorPreset(vendorId: string | null | undefined) {
  const id = (vendorId ?? "").trim().toLowerCase();
  if (id === "") return undefined;
  return VENDOR_PRESETS.find((p) => p.id === id);
}

export type UsageCountMode = UsageCount;
export type UsageGlanceMode = UsageGlance;
export type QuotaWindowKind = "fiveHour" | "weekly" | "monthly" | "other";
/** 窗口短档：5h → 7d → 30d → 其他（other 的短标取 label/id）。 */
export type QuotaWindowBucket = "5h" | "7d" | "30d" | "other";
export type UsageQuotaStatus = "ok" | "stale" | "expired" | "failed" | "reset" | "no-data" | "no-plan" | "unreadable";

export interface NormalizedQuotaWindow {
  kind: QuotaWindowKind;
  bucket: QuotaWindowBucket;
  /** 后端 group（agy 分组键，如 gemini / claude_gpt）；无分组为 null。 */
  group: string | null;
  id: string;
  label: string;
  remainingPercent: number | null;
  usedPercent: number | null;
  resetsAt: string | null;
  detail: string | null;
  balanceText: string | null;
  /** 重置时间已到（或后端 detail 标「已重置」）：窗口已重新开始计。 */
  resetPassed: boolean;
  /** 剩余 ≤ 20%（提示色）。 */
  isLow: boolean;
}

export interface NormalizedQuota {
  supported: boolean;
  planTier: string | null;
  accountEmail: string | null;
  fiveHour: NormalizedQuotaWindow | null;
  weekly: NormalizedQuotaWindow | null;
  monthly: NormalizedQuotaWindow | null;
  windows: NormalizedQuotaWindow[];
  isForbidden: boolean;
  error: string | null;
  updatedAt: string | null;
  status: UsageQuotaStatus;
  /** 查询失败但保留了旧窗口数据（变淡 + 悬停说明错误/时间）。 */
  staleError: boolean;
}

export interface UsageProfile {
  id: string;
  agent: string;
  name: string;
  authKind: string;
  isHostDefault?: boolean;
  createdAt: string | null;
  notes: string | null;
  tags: string[];
  quota: NormalizedQuota | null;
}

export interface UsageApiPoolEntry {
  id: string;
  name: string;
  /** 供应商标识（后端 vendorId，缺失时回落 provider）；图标与分组认此字段。 */
  vendorId: string;
  /** 供应商显示名（后端下发 vendorLabel 时保留，用户供应商据此显示名称）。 */
  vendorLabel?: string;
  provider: string;
  baseUrl: string;
  keyMasked: string;
  models: string[];
  createdAt: string | null;
  updatedAt: string | null;
  boundAgents: string[];
  quota: NormalizedQuota | null;
}

export interface UsageInstance {
  id: string | null;
  name: string | null;
  address: string | null;
  herdrAddress: string | null;
  paneId: string | null;
  agent: string | null;
  profileId: string | null;
  accountProfileId: string | null;
  profileName: string | null;
}

export interface UsageDataLike {
  profiles: readonly UsageProfile[];
  apiPool: readonly UsageApiPoolEntry[];
  instances: readonly UsageInstance[];
}

/* ---------------------------------------------------------------- helpers */

type Rec = Record<string, unknown>;

function isRecord(v: unknown): v is Rec {
  return typeof v === "object" && v !== null && !Array.isArray(v);
}

function strOf(rec: Rec, ...keys: string[]): string | null {
  for (const k of keys) {
    const v = rec[k];
    if (typeof v === "string" && v.trim() !== "") return v.trim();
    if (typeof v === "number" && Number.isFinite(v)) return String(v);
  }
  return null;
}

function numOf(rec: Rec, ...keys: string[]): number | null {
  for (const k of keys) {
    const v = rec[k];
    if (typeof v === "number" && Number.isFinite(v)) return v;
    if (typeof v === "string" && v.trim() !== "") {
      const n = Number(v);
      if (Number.isFinite(n)) return n;
    }
  }
  return null;
}

function boolOf(rec: Rec, ...keys: string[]): boolean | null {
  for (const k of keys) {
    if (typeof rec[k] === "boolean") return rec[k] as boolean;
  }
  return null;
}

function strArrayOf(rec: Rec, ...keys: string[]): string[] {
  for (const k of keys) {
    const v = rec[k];
    if (Array.isArray(v)) return v.filter((x): x is string => typeof x === "string" && x.trim() !== "");
  }
  return [];
}

function clampPercent(v: number): number {
  return Math.min(100, Math.max(0, v));
}

export function parseTimeMs(v: string | null | undefined): number | null {
  if (!v) return null;
  const t = Date.parse(v);
  return Number.isFinite(t) ? t : null;
}

/** createdAt 升序比较：无效/缺失时间排最后，再按 id/name 确定性兜底。 */
function compareCreated(aCreated: string | null, bCreated: string | null, aKey: string, bKey: string): number {
  const at = parseTimeMs(aCreated);
  const bt = parseTimeMs(bCreated);
  if (at !== null && bt !== null && at !== bt) return at - bt;
  if (at !== null && bt === null) return -1;
  if (at === null && bt !== null) return 1;
  return aKey < bKey ? -1 : aKey > bKey ? 1 : 0;
}

export function normalizeUsageCount(v: unknown): UsageCountMode {
  return v === "used" ? "used" : "left";
}

export function normalizeUsageGlance(v: unknown): UsageGlanceMode {
  return v === "week" || v === "weekly" || v === "7d" ? "week" : "session";
}

export function isOmpAgent(agent: string | null | undefined): boolean {
  return (agent ?? "").trim().toLowerCase() === "omp";
}

/** claude / codex 的第三方 API 是单选、唯一对应供应商时才框 API 块。 */
export function isSingleSelectApiAgent(agent: string | null | undefined): boolean {
  const a = (agent ?? "").trim().toLowerCase();
  return a === "claude" || a === "codex";
}

export function windowKindLabel(kind: QuotaWindowKind, translate?: UsageTranslator): string {
  switch (kind) {
    case "fiveHour": return tr(translate, "usage.windowFiveHour");
    case "weekly": return tr(translate, "usage.windowWeekly");
    case "monthly": return tr(translate, "usage.windowMonthly");
    default: return tr(translate, "usage.windowOther");
  }
}

/** 按当前时间判定窗口是否已过重置时刻（归一化时的 resetPassed 之外，时间推进后也要成立）。 */
export function isWindowResetPassed(win: NormalizedQuotaWindow | null | undefined, now: number = Date.now()): boolean {
  if (!win) return false;
  if (win.resetPassed) return true;
  const ms = parseTimeMs(win.resetsAt);
  return ms !== null && ms <= now;
}

/** 窗口短标：5h / 7d / 30d；其他窗口取其 label。 */
export function windowBucketLabel(win: NormalizedQuotaWindow): string {
  if (win.bucket === "5h") return "5h";
  if (win.bucket === "7d") return "7d";
  if (win.bucket === "30d") return "30d";
  return win.label || win.id;
}

export function bucketOfKind(kind: QuotaWindowKind): QuotaWindowBucket {
  switch (kind) {
    case "fiveHour": return "5h";
    case "weekly": return "7d";
    case "monthly": return "30d";
    default: return "other";
  }
}

/** 任一窗口剩余 ≤ 20% 即低额度（已重置的窗口不算低）。 */
export function isLowWindow(win: NormalizedQuotaWindow | null | undefined): boolean {
  if (!win) return false;
  if (isBalanceWindow(win)) return isLowBalanceWindow(win);
  return win.remainingPercent !== null && win.remainingPercent <= 20 && !win.resetPassed;
}

/** 本地时间：绝不直接展示原始 ISO 字符串。 */
export function formatLocalTime(iso: string | null | undefined): string {
  if (!iso) return "—";
  const d = new Date(iso);
  return Number.isNaN(d.getTime()) ? "—" : d.toLocaleString();
}

/** 首页双格的剩余时长短标：不足 1 天不写天、不足 1 小时只写分钟，零头为 0 不写。 */
export function formatRemainingShort(resetsAt: string | null | undefined, now: number = Date.now(), translate?: UsageTranslator): string | null {
  const ms = parseTimeMs(resetsAt ?? null);
  if (ms === null) return null;
  if (ms <= now) return tr(translate, "usage.resetDone");
  const totalMinutes = Math.floor((ms - now) / 60_000);
  const DAY = 1440;
  const HOUR_M = 60;
  if (totalMinutes >= DAY) {
    const days = Math.floor(totalMinutes / DAY);
    const hours = Math.floor((totalMinutes % DAY) / HOUR_M);
    return hours > 0 ? `${days}d•${hours}h` : `${days}d`;
  }
  if (totalMinutes >= HOUR_M) {
    const hours = Math.floor(totalMinutes / HOUR_M);
    const minutes = totalMinutes % HOUR_M;
    return minutes > 0 ? `${hours}h•${minutes}m` : `${hours}h`;
  }
  return `${totalMinutes}m`;
}

/**
 * 首页双格文本：如 `70% 2h•30m/5h`、`22% 5d•7h/7d`、`10% 12d•9h/30d`。
 * 已过重置时间写「已重置」，无数据写「—」；百分比沿用 usageCount（剩余/已用）。
 */
export function formatWindowCell(win: NormalizedQuotaWindow | null | undefined, count: UsageCountMode, now: number = Date.now(), translate?: UsageTranslator): string {
  if (!win) return "—";
  const balance = resolveBalanceText(win);
  if (balance !== null) return balance;
  if (isWindowResetPassed(win, now)) return tr(translate, "usage.resetDone");
  const pct = formatUsagePercent(win, count, now, translate);
  if (pct === "—") return "—";
  const left = formatRemainingShort(win.resetsAt, now, translate);
  if (left === null) return pct;
  return `${pct} ${left}/${windowBucketLabel(win)}`;
}

/** 首页双格窗口对：第一格 5h；第二格优先 7d，没有 7d 则月度（30d）。 */
export function homeWindowPair(windows: readonly NormalizedQuotaWindow[]): [NormalizedQuotaWindow | null, NormalizedQuotaWindow | null] {
  const first = windows.find((w) => w.bucket === "5h") ?? null;
  const second = windows.find((w) => w.bucket === "7d") ?? windows.find((w) => w.bucket === "30d") ?? null;
  if (first || second) return [first, second];
  const list = windows.some(isBalanceWindow) ? windows.filter(isBalanceWindow) : windows;
  return [list[0] ?? null, list[1] ?? null];
}

/** agy 判定：后端 agent 名 antigravity 与别名 agy 都算。 */
export function isAgyAgent(agent: string | null | undefined): boolean {
  const a = (agent ?? "").trim().toLowerCase();
  return a === "agy" || a === "antigravity";
}

/** agy 分组显示名：gemini →「Gemini」，claude/gpt →「Claude/GPT」，其余原样。 */
export function agyGroupLabel(group: string | null | undefined): string | null {
  if (!group) return null;
  const g = group.toLowerCase();
  if (g.includes("gemini")) return "Gemini";
  if (g.includes("claude") || g.includes("gpt")) return "Claude/GPT";
  return group;
}

export function quotaStatusLabel(status: UsageQuotaStatus, translate?: UsageTranslator): string {
  switch (status) {
    case "ok": return tr(translate, "usage.statusOk");
    case "stale": return tr(translate, "usage.statusStale");
    case "expired": return tr(translate, "usage.statusExpired");
    case "failed": return tr(translate, "usage.statusFailed");
    case "reset": return tr(translate, "usage.resetDone");
    case "no-data": return tr(translate, "usage.statusNoData");
    case "no-plan": return tr(translate, "usage.statusNoPlan");
    case "unreadable": return tr(translate, "usage.statusUnreadable");
  }
}
export function isQuotaAuthExpired(q: NormalizedQuota | null | undefined): boolean {
  return Boolean(q && (q.isForbidden || explicitStatus(q.error) === "expired"));
}
/* ------------------------------------------------------- quota normalize */

interface WindowCandidate {
  raw: Rec;
  kind: QuotaWindowKind;
  priority: number;
}

function classifyWindow(raw: Rec, forced?: QuotaWindowKind): { kind: QuotaWindowKind; priority: number } {
  const id = (strOf(raw, "id", "kind", "window", "name") ?? "").toLowerCase();
  const label = (strOf(raw, "label", "title") ?? "").toLowerCase();
  const group = (strOf(raw, "group") ?? "").toLowerCase();
  const hint = `${id} ${label} ${group}`;
  const monthlyHint =
    id.includes("month") || id.includes("30d") || id === "30" ||
    label.includes("月度") || label.includes("monthly") || label.trim() === "月" ||
    label.includes("30 天") || label.includes("30天") || label.includes("30d");
  if (forced) {
    // 别名字段强制归类，但对象本身明显是月窗时仍归月窗（S7 起月窗保留）。
    if (monthlyHint) return { kind: "monthly", priority: 90 };
    return { kind: forced, priority: 100 };
  }
  if (monthlyHint) return { kind: "monthly", priority: id.includes("month") ? 80 : 60 };

  const fiveMain =
    id === "five_hour" || id === "primary_5h" || id === "rolling" || id === "opencode_go_rolling" ||
    id === "session" || id === "fiveHour" || id === "fivehour";
  const fiveHint =
    fiveMain || id.includes("5h") || id.includes("five") || id === "rolling" || id.endsWith("_rolling") ||
    label.includes("5 小时") || label.includes("5小时") || label.includes("5h") || label.includes("five") ||
    label.includes("session") || hint.includes("5 小时窗口");
  const sevenMain =
    id === "seven_day" || id === "secondary_weekly" || id === "weekly" || id === "opencode_go_weekly" ||
    id === "sevenDay" || id === "sevenday";
  const sevenVariant =
    id.startsWith("seven_day_") || id.startsWith("seven-day-") || id.startsWith("secondary_");
  const sevenHint =
    sevenMain || sevenVariant || id.includes("weekly") || id.includes("seven") || id.includes("7d") || id === "week" ||
    label.includes("7 天") || label.includes("7天") || label.includes("7d") || label.includes("weekly") ||
    label.includes("week") || label.includes("周配额") || label.includes("每周");

  if (fiveMain) return { kind: "fiveHour", priority: 100 };
  if (sevenMain) return { kind: "weekly", priority: 100 };
  if (fiveHint && sevenHint) {
    // 混合提示时用 id 的强信号决断（*_5h / *_weekly）。
    if (id.includes("5h") || id.includes("five")) return { kind: "fiveHour", priority: 60 };
    return { kind: "weekly", priority: 60 };
  }
  if (fiveHint) return { kind: "fiveHour", priority: 50 };
  if (sevenHint) return { kind: "weekly", priority: sevenVariant ? 40 : 50 };
  // 供应商返回的其他窗口全部保留（other 档，排在最后）。
  return { kind: "other", priority: 10 };
}

function normalizeWindow(raw: Rec, kind: QuotaWindowKind, now: number): NormalizedQuotaWindow {
  const id = strOf(raw, "id", "kind", "window", "name") ?? kind;
  const label = strOf(raw, "label", "title") ?? windowKindLabel(kind);
  const group = strOf(raw, "group");
  const detail = strOf(raw, "detail", "statusText");
  const resetsAt = strOf(raw, "resetsAt", "resetAt", "resets_at", "reset_at", "resetTime", "reset_time");
  let remaining =
    numOf(raw, "remainingPercent", "remaining_percent", "remainingPct") ??
    (() => {
      const u = numOf(raw, "usedPercent", "used_percent", "usedPct", "percent", "percentage");
      return u === null ? null : 100 - u;
    })() ??
    (() => {
      const f = numOf(raw, "remainingFraction", "remaining_fraction");
      return f === null ? null : f * 100;
    })() ??
    (() => {
      const f = numOf(raw, "usedFraction", "used_fraction", "usedRatio", "used_ratio");
      return f === null ? null : (1 - f) * 100;
    })();
  if (remaining !== null) remaining = clampPercent(Math.round(remaining));
  const resetMs = parseTimeMs(resetsAt);
  const resetPassed = (detail !== null && detail.includes("已重置")) || (resetMs !== null && resetMs <= now);
  if (resetPassed) remaining = 100;
  const balanceText = strOf(raw, "balanceText", "balance_text") ?? extractLegacyBalanceText(id, detail);
  const win: NormalizedQuotaWindow = {
    kind, bucket: bucketOfKind(kind), group, id, label,
    remainingPercent: remaining, usedPercent: remaining === null ? null : clampPercent(100 - remaining),
    resetsAt, detail, balanceText, resetPassed, isLow: false,
  };
  win.isLow = isLowWindow(win);
  return win;
}

function emptyQuota(status: UsageQuotaStatus = "no-data"): NormalizedQuota {
  return {
    supported: false, planTier: null, accountEmail: null, fiveHour: null, weekly: null, monthly: null,
    windows: [], isForbidden: false, error: null, updatedAt: null, status, staleError: false,
  };
}

function explicitStatus(rawText: string | null): UsageQuotaStatus | null {
  if (!rawText) return null;
  const s = rawText.trim().toLowerCase();
  if (s === "ok" || s === "normal" || s === "active" || s === "正常") return "ok";
  if (/expired|expire|forbidden|unauthor|invalid.*token|token.*invalid|sign-?in.*expired|http\s*(?:401|403)\b|已过期|过期/.test(s)) return "expired";
  if (/reset|started over|已重置|重置/.test(s)) return "reset";
  if (/unreadable|读不到/.test(s)) return "unreadable";
  if (/fail|error|unreachable|timeout|busy|失败|错误/.test(s)) return "failed";
  if (/no[-_ ]?plan|没有可查的套餐/.test(s)) return "no-plan";
  if (/no[-_ ]?data|nodata|empty|missing|unsupported|unknown|none|无数据|不支持/.test(s)) return "no-data";
  return null;
}

export function normalizeQuotaSnapshot(raw: unknown, now: number = Date.now()): NormalizedQuota {
  if (!isRecord(raw)) return emptyQuota();
  // 兼容 { quota: {...} } / ProfileSummary 形状：无自身窗口字段时解包一层。
  let src: Rec = raw;
  if (!("windows" in src) && !("fiveHour" in src) && !("weekly" in src) && isRecord(src["quota"])) {
    src = src["quota"] as Rec;
  }

  const candidates: WindowCandidate[] = [];
  const seenWindowKeys = new Set<string>();
  const pushRaw = (item: unknown, forced?: QuotaWindowKind) => {
    if (!isRecord(item)) return;
    const c = classifyWindow(item, forced);
    // 去重：同档 + 同 group + 同显式 id 只保留先出现的一个（别名字段与 windows[] 重复时不双份）。
    const explicitId = strOf(item, "id", "kind", "window", "name") ?? "";
    const dedupeKey = `${bucketOfKind(c.kind)}|${(strOf(item, "group") ?? "").toLowerCase()}|${explicitId.toLowerCase()}`;
    if (seenWindowKeys.has(dedupeKey)) return;
    seenWindowKeys.add(dedupeKey);
    candidates.push({ raw: item, kind: c.kind, priority: c.priority });
  };

  const windowsRaw = src["windows"];
  if (Array.isArray(windowsRaw)) {
    for (const w of windowsRaw) pushRaw(w);
  } else if (isRecord(windowsRaw)) {
    for (const [k, v] of Object.entries(windowsRaw)) {
      pushRaw(v, /month|30/i.test(k) ? "monthly" : /week|seven|7/i.test(k) ? "weekly" : "fiveHour");
    }
  }
  // 别名字段：fiveHour / session / rolling → 5h；weekly / sevenDay → 7d；monthly → 30d。
  pushRaw(src["fiveHour"], "fiveHour");
  pushRaw(src["five_hour"], "fiveHour");
  pushRaw(src["session"], "fiveHour");
  pushRaw(src["rolling"], "fiveHour");
  pushRaw(src["weekly"], "weekly");
  pushRaw(src["sevenDay"], "weekly");
  pushRaw(src["seven_day"], "weekly");
  pushRaw(src["monthly"], "monthly");
  pushRaw(src["month"], "monthly");

  const pick = (kind: QuotaWindowKind): NormalizedQuotaWindow | null => {
    let best: WindowCandidate | null = null;
    for (const c of candidates) {
      if (c.kind !== kind) continue;
      if (best === null || c.priority > best.priority) best = c;
    }
    return best ? normalizeWindow(best.raw, kind, now) : null;
  };
  const fiveHour = pick("fiveHour");
  const weekly = pick("weekly");
  const monthly = pick("monthly");
  // 全部窗口：5h → 7d → 30d → 其他，同档保持出现顺序（稳定排序）。
  const bucketRank = (b: QuotaWindowBucket): number => (b === "5h" ? 0 : b === "7d" ? 1 : b === "30d" ? 2 : 3);
  const windows = candidates
    .map((c, index) => ({ win: normalizeWindow(c.raw, c.kind, now), index }))
    .sort((a, b2) => bucketRank(a.win.bucket) - bucketRank(b2.win.bucket) || a.index - b2.index)
    .map((entry) => entry.win);

  const supportedExplicit = boolOf(src, "supported");
  const supported = supportedExplicit ?? windows.length > 0;
  const updatedAt = strOf(src, "updatedAt", "updated_at", "lastUpdatedAt", "checkedAt", "checked_at");
  const error = strOf(src, "error", "errorMessage", "failureMessage");
  const isForbidden = boolOf(src, "isForbidden", "is_forbidden", "forbidden") ?? false;
  const rawStatus = explicitStatus(strOf(src, "status", "state", "problem"));
  const errorStatus = explicitStatus(error);

  let status: UsageQuotaStatus;
  if (isForbidden) {
    status = "expired";
  } else if (rawStatus === "expired" || rawStatus === "failed" || rawStatus === "unreadable") {
    status = rawStatus;
  } else if (windows.length === 0 && isUnreadableQuota({ supported, error, windows })) {
    status = "unreadable";
  } else if (supportedExplicit === false && windows.length === 0) {
    status = "no-data";
  } else if (error !== null && windows.length === 0) {
    status = errorStatus === "expired" || errorStatus === "no-plan" ? errorStatus : "failed";
  } else if (windows.length === 0) {
    status = "no-data";
  } else if (windows.every((w) => w.resetPassed)) {
    status = "reset";
  } else if (error !== null && windows.length > 0) {
    status = "stale";
  } else {
    status = "ok";
  }

  return {
    supported,
    planTier: strOf(src, "planTier", "plan_tier", "plan"),
    accountEmail: strOf(src, "accountEmail", "account_email", "account", "email"),
    fiveHour,
    weekly,
    monthly,
    windows,
    isForbidden,
    error,
    updatedAt,
    status,
    // 后端本次直接带回旧窗口 + error 时也算 stale（保留展示、变淡说明）。
    staleError: error !== null && windows.length > 0,
  };
}

/** 从可能的响应包中取出额度快照并归一化（裸快照 / {quota} / ProfileSummary）。 */
export function extractQuota(raw: unknown, now: number = Date.now()): NormalizedQuota | null {
  if (!isRecord(raw)) return null;
  const candidate: unknown = isRecord(raw["quota"]) ? raw["quota"] : raw;
  if (!isRecord(candidate)) return null;
  const looksLike =
    "windows" in candidate || "fiveHour" in candidate || "weekly" in candidate ||
    "supported" in candidate || "updatedAt" in candidate || "remainingPercent" in candidate;
  if (!looksLike && !("quota" in raw)) return null;
  return normalizeQuotaSnapshot(candidate, now);
}

export function glanceWindowOf(quota: NormalizedQuota | null | undefined, glance: UsageGlanceMode): NormalizedQuotaWindow | null {
  if (!quota) return null;
  const mode = normalizeUsageGlance(glance);
  return mode === "week" ? (quota.weekly ?? quota.fiveHour) : (quota.fiveHour ?? quota.weekly);
}

export function displayPercentValue(win: NormalizedQuotaWindow | null | undefined, count: UsageCountMode, now: number = Date.now()): number | null {
  if (!win) return null;
  const mode = normalizeUsageCount(count);
  // 窗口已重置：剩余模式满格 100%、已用模式归零 0%（能量条同理），与原始百分比无关。
  if (isWindowResetPassed(win, now)) return mode === "used" ? 0 : 100;
  const v = mode === "used" ? win.usedPercent : win.remainingPercent;
  return v === null ? null : clampPercent(v);
}

export function formatUsagePercent(win: NormalizedQuotaWindow | null | undefined, count: UsageCountMode, now: number = Date.now(), _translate?: UsageTranslator): string {
  const v = displayPercentValue(win, count, now);
  return v === null ? "—" : `${Math.round(v)}%`;
}

/** reset 倒计时；只应在弹出菜单/总表中显示，块面不显示。已过期返回「已重置」（走 i18n）。 */
export function formatResetCountdown(resetsAt: string | null | undefined, now: number = Date.now(), translate?: UsageTranslator): string | null {
  const ms = parseTimeMs(resetsAt ?? null);
  if (ms === null) return null;
  if (ms <= now) return tr(translate, "usage.resetDone");
  const minutes = Math.ceil((ms - now) / 60_000);
  if (minutes < 60) return tr(translate, "usage.countdownMinutes", { n: minutes });
  const hours = Math.floor(minutes / 60);
  if (hours < 24) return tr(translate, "usage.countdownHoursMinutes", { h: hours, m: minutes % 60 });
  return tr(translate, "usage.countdownDaysHours", { d: Math.floor(hours / 24), h: hours % 24 });
}

export const formatResetIn = formatResetCountdown;

/* ------------------------------------------------------- entity normalize */

function unwrapSummary(raw: unknown): Rec {
  if (!isRecord(raw)) return {};
  if (isRecord(raw["summary"])) return { ...(raw["summary"] as Rec), ...pickSummarySiblings(raw) };
  return raw;
}

function pickSummarySiblings(raw: Rec): Rec {
  const out: Rec = {};
  for (const k of ["quota", "runtimeCapabilities"]) {
    if (k in raw && !(k in (raw["summary"] as Rec))) out[k] = raw[k];
  }
  return out;
}

export interface NormalizeProfileOptions {
  now?: number;
  /** 显式传入的额度原始响应（覆盖内嵌 quota）；null 表示明确无额度。 */
  quota?: unknown;
}

export function normalizeProfile(raw: unknown, opts: NormalizeProfileOptions = {}): UsageProfile {
  const now = opts.now ?? Date.now();
  const rec = unwrapSummary(raw);
  const quota =
    opts.quota === undefined
      ? extractQuota(rec, now)
      : opts.quota === null
        ? null
        : extractQuota(opts.quota, now) ?? normalizeQuotaSnapshot(opts.quota, now);
  const id = strOf(rec, "id", "profileId", "profile_id") ?? "";
  const configDirMode = (strOf(rec, "configDirMode", "config_dir_mode", "accountMode", "account_mode") ?? "").toLowerCase();
  const isHostDefault =
    rec["isHostDefault"] === true ||
    rec["is_host_default"] === true ||
    rec["isBuiltinHost"] === true ||
    rec["is_builtin_host"] === true ||
    configDirMode === "host_default" ||
    id.startsWith("builtin-host-");
  return {
    id,
    agent: (strOf(rec, "agent", "engine") ?? "").toLowerCase(),
    name: strOf(rec, "name", "label", "displayName") ?? strOf(rec, "id", "profileId") ?? "",
    authKind: (strOf(rec, "authKind", "auth_kind", "authType", "auth_type") ?? "").toLowerCase(),
    isHostDefault,
    createdAt: strOf(rec, "createdAt", "created_at"),
    notes: strOf(rec, "notes", "note", "remark", "remarks", "comment", "description"),
    tags: strArrayOf(rec, "tags"),
    quota,
  };
}

export interface NormalizeApiPoolOptions {
  now?: number;
  quota?: unknown;
}

export function normalizeApiPoolEntry(raw: unknown, opts: NormalizeApiPoolOptions = {}): UsageApiPoolEntry {
  const now = opts.now ?? Date.now();
  const rec = isRecord(raw) ? raw : {};
  const quota =
    opts.quota === undefined
      ? extractQuota(rec, now)
      : opts.quota === null
        ? null
        : extractQuota(opts.quota, now) ?? normalizeQuotaSnapshot(opts.quota, now);
  const providerRaw = strOf(rec, "provider", "vendor") ?? "";
  // vendorId 优先（后端新字段）；缺失时才回落 provider，保证旧数据仍可识别供应商。
  const vendorId = (strOf(rec, "vendorId", "vendor_id") ?? providerRaw).trim().toLowerCase();
  const vendorLabel = strOf(rec, "vendorLabel", "vendor_label", "vendorName", "vendor_name") ?? undefined;
  return {
    id: strOf(rec, "id", "entryId") ?? "",
    name: strOf(rec, "name", "label") ?? strOf(rec, "id") ?? "",
    vendorId,
    ...(vendorLabel ? { vendorLabel } : {}),
    provider: providerRaw,
    baseUrl: strOf(rec, "baseUrl", "base_url") ?? "",
    keyMasked: strOf(rec, "keyMasked", "key_masked", "maskedKey") ?? "",
    models: strArrayOf(rec, "models"),
    createdAt: strOf(rec, "createdAt", "created_at"),
    updatedAt: strOf(rec, "updatedAt", "updated_at"),
    boundAgents: strArrayOf(rec, "boundAgents", "bound_agents", "agents").map((a) => a.toLowerCase()),
    quota,
  };
}

export function normalizeInstance(raw: unknown): UsageInstance {
  const rec = isRecord(raw) ? raw : {};
  const address = strOf(rec, "address", "herdrAddress", "herdr_address") ;
  return {
    id: strOf(rec, "id"),
    name: strOf(rec, "name"),
    address,
    herdrAddress: strOf(rec, "herdrAddress", "herdr_address", "address"),
    paneId: strOf(rec, "paneId", "pane_id"),
    agent: (strOf(rec, "agent") ?? "").toLowerCase() || null,
    profileId: strOf(rec, "profileId", "profile_id"),
    accountProfileId: strOf(rec, "accountProfileId", "account_profile_id", "accountId"),
    profileName: strOf(rec, "profileName", "profile_name"),
  };
}

/** 受管 API 卡：备注（含 tags）含 `managed-by: api-pool:`。 */
export function isManagedApiPoolProfile(profile: Pick<UsageProfile, "notes" | "tags">): boolean {
  return extractManagedApiPoolId(profile) !== null;
}

export function extractManagedApiPoolId(profile: Pick<UsageProfile, "notes" | "tags">): string | null {
  const texts = [profile.notes ?? "", ...(profile.tags ?? [])];
  for (const text of texts) {
    const m = /managed-by:\s*api-pool:([^\s,;]+)/i.exec(text);
    if (m && m[1]) return m[1].trim();
  }
  return null;
}

export function isAuthUsageProfile(profile: UsageProfile): boolean {
  return !isOmpAgent(profile.agent) && profile.authKind !== "api_key" && !isManagedApiPoolProfile(profile);
}

/* ------------------------------------------------------------ grouping */

export function sortByCreatedAt<T extends { createdAt: string | null; id: string }>(items: readonly T[]): T[] {
  return [...items].sort((a, b) => compareCreated(a.createdAt, b.createdAt, a.id, b.id));
}

export interface AuthProfileOrderable {
  id: string;
  createdAt?: string | null;
  created_at?: string | null;
  isHostDefault?: boolean;
  is_host_default?: boolean;
  isBuiltinHost?: boolean;
  is_builtin_host?: boolean;
  configDirMode?: string | null;
  config_dir_mode?: string | null;
  accountMode?: string | null;
}

export interface OrderedAuthProfile<T extends AuthProfileOrderable> {
  profile: T;
  isHost: boolean;
  /** 原生账户恒为 null（不编号）；副本按创建时间升序从 1 起编号。 */
  copyIndex: number | null;
}

/** 识别后端原生账户：显式原生标记 / host_default 模式 / 旧数据 builtin-host- 前缀。 */
export function isHostAuthProfile(profile: AuthProfileOrderable): boolean {
  if (profile.isHostDefault === true || profile.is_host_default === true) return true;
  if (profile.isBuiltinHost === true || profile.is_builtin_host === true) return true;
  const mode = (profile.configDirMode ?? profile.config_dir_mode ?? profile.accountMode ?? "").toLowerCase();
  if (mode === "host_default") return true;
  return profile.id.startsWith("builtin-host-");
}

/**
 * 鉴权账户统一排序与副本编号（单源函数：首页三条、上拉菜单、用量设置页、Agent 页、新建会话下拉、输入框旁用量共用）：
 * - 原生账户永远排最前，且不编号（copyIndex = null）；
 * - 副本按创建时间升序（同时间按 id 稳定序）排列，从 1 起连续编号（1, 2, ...）。
 */
export function orderAuthProfiles<T extends AuthProfileOrderable>(
  items: readonly T[],
): OrderedAuthProfile<T>[] {
  const hosts: T[] = [];
  const copies: T[] = [];
  for (const item of items) {
    if (isHostAuthProfile(item)) hosts.push(item);
    else copies.push(item);
  }
  const cmp = (a: T, b: T) =>
    compareCreated(a.createdAt ?? a.created_at ?? null, b.createdAt ?? b.created_at ?? null, a.id, b.id);
  hosts.sort(cmp);
  copies.sort(cmp);
  const out: OrderedAuthProfile<T>[] = [];
  for (const h of hosts) out.push({ profile: h, isHost: true, copyIndex: null });
  copies.forEach((c, idx) => out.push({ profile: c, isHost: false, copyIndex: idx + 1 }));
  return out;
}

export function sortAuthProfiles<T extends AuthProfileOrderable>(items: readonly T[]): T[] {
  return orderAuthProfiles(items).map((entry) => entry.profile);
}

export interface AuthAgentGroup {
  agent: string;
  profiles: UsageProfile[];
  representative: UsageProfile;
  count: number;
}

export function groupAuthProfiles(profiles: readonly UsageProfile[]): AuthAgentGroup[] {
  const byAgent = new Map<string, UsageProfile[]>();
  for (const p of profiles.filter(isAuthUsageProfile)) {
    const key = p.agent || "unknown";
    const list = byAgent.get(key) ?? [];
    list.push(p);
    byAgent.set(key, list);
  }
  const out: AuthAgentGroup[] = [];
  for (const [agent, list] of byAgent.entries()) {
    const ordered = sortAuthProfiles(list);
    if (ordered.length === 0) continue;
    out.push({ agent, profiles: ordered, representative: ordered[0]!, count: ordered.length });
  }
  return out;
}

export interface ApiProviderGroup {
  /** 标准供应商显示名（vendor 预设名优先，如智谱 GLM）；无预设时为 provider 原值。 */
  provider: string;
  /** 分组键：vendorId（缺失回落 provider 再回落 unknown）。 */
  vendorId: string;
  entries: UsageApiPoolEntry[];
  representative: UsageApiPoolEntry;
  count: number;
}

export type VendorLabelSource =
  | ReadonlyMap<string, string>
  | Readonly<Record<string, string>>
  | undefined;

function vendorLabelFromSource(source: VendorLabelSource, vendorId: string): string | undefined {
  if (!source) return undefined;
  if (source instanceof Map) return source.get(vendorId) ?? source.get(vendorId.toLowerCase());
  const record = source as Readonly<Record<string, string>>;
  return record[vendorId] ?? record[vendorId.toLowerCase()];
}

export function groupApiPoolByProvider(
  entries: readonly UsageApiPoolEntry[],
  vendorLabels?: VendorLabelSource,
): ApiProviderGroup[] {
  const groups = new Map<string, ApiProviderGroup>();
  for (const e of sortByCreatedAt(entries.filter((x) => x.id !== ""))) {
    const vendorId = (e.vendorId || e.provider || "unknown").trim().toLowerCase();
    // 标准预设名优先；用户供应商（user-*）依次认条目自带 vendorLabel、页面拉取的预设表标签、provider 原值。
    const display =
      findVendorPreset(vendorId)?.label ??
      vendorLabelFromSource(vendorLabels, vendorId) ??
      e.vendorLabel ??
      e.provider ??
      "";
    const displayName = display !== "" && display !== vendorId ? display : display !== "" ? display : vendorId;
    const key = vendorId;
    const existing = groups.get(key);
    if (existing) existing.entries.push(e);
    else groups.set(key, { provider: displayName, vendorId, entries: [e], representative: e, count: 1 });
  }
  const out = [...groups.values()];
  for (const g of out) {
    g.count = g.entries.length;
    g.representative = g.entries[0]!;
  }
  return out;
}

export function earliestProfile(profiles: readonly UsageProfile[]): UsageProfile | undefined {
  return sortAuthProfiles(profiles.filter(isAuthUsageProfile))[0];
}

export function earliestApiEntry(entries: readonly UsageApiPoolEntry[]): UsageApiPoolEntry | undefined {
  return sortByCreatedAt(entries)[0];
}

/* ------------------------------------------------- session / representative */

export interface SessionIdentity {
  paneId?: string | null;
  herdrAddress?: string | null;
  agent?: string | null;
}

export function findInstanceForSession(
  instances: readonly UsageInstance[],
  session: SessionIdentity,
): UsageInstance | undefined {
  const targets = new Set(
    [session.herdrAddress, session.paneId].filter((v): v is string => typeof v === "string" && v.trim() !== "").map((v) => v.trim()),
  );
  if (targets.size === 0) return undefined;
  return instances.find((inst) => {
    const keys = [inst.herdrAddress, inst.address, inst.paneId, inst.id, inst.name].filter(
      (v): v is string => typeof v === "string" && v.trim() !== "",
    );
    return keys.some((k) => targets.has(k.trim()));
  });
}

export function sessionProfileIdOf(instance: UsageInstance | undefined | null): string | null {
  if (!instance) return null;
  return instance.accountProfileId ?? instance.profileId ?? null;
}

export function resolveSessionProfileId(
  instances: readonly UsageInstance[],
  session: SessionIdentity,
): string | null {
  return sessionProfileIdOf(findInstanceForSession(instances, session));
}

/**
 * 代表账户：当前会话实际使用的账户优先（需在本组内），否则最先生成。
 * props 变化（切会话）时调用方重新计算即可实时跟随。
 */
export function pickRepresentativeAuthProfile(
  groupProfiles: readonly UsageProfile[],
  sessionProfileId: string | null | undefined,
): UsageProfile | undefined {
  if (sessionProfileId) {
    const hit = groupProfiles.find((p) => p.id === sessionProfileId);
    if (hit) return hit;
  }
  return sortAuthProfiles(groupProfiles)[0];
}

/* ------------------------------------------------------------ highlight */

export interface ActiveHighlight {
  kind: "auth" | "api";
  /** auth 高亮的 agent / api 高亮的 provider */
  agent?: string;
  provider?: string;
  profileId: string | null;
  entryId: string | null;
}

export function linkedApiPoolEntryForProfile(
  profile: UsageProfile | undefined,
  apiPool: readonly UsageApiPoolEntry[],
): UsageApiPoolEntry | undefined {
  if (!profile) return undefined;
  const managedId = extractManagedApiPoolId(profile);
  if (managedId) {
    const hit = apiPool.find((e) => e.id === managedId);
    if (hit) return hit;
  }
  return apiPool.find((e) => e.id === profile.id);
}

export function resolveActiveHighlight(input: {
  sessionProfileId: string | null | undefined;
  sessionAgent?: string | null;
  profiles: readonly UsageProfile[];
  apiPool: readonly UsageApiPoolEntry[];
}): ActiveHighlight | null {
  const { sessionProfileId, sessionAgent, profiles, apiPool } = input;
  if (!sessionProfileId) return null;
  const profile = profiles.find((p) => p.id === sessionProfileId);
  if (profile && profile.authKind !== "api_key" && !isOmpAgent(profile.agent) && !isManagedApiPoolProfile(profile)) {
    return { kind: "auth", agent: profile.agent, profileId: profile.id, entryId: null };
  }
  const entry = profile
    ? linkedApiPoolEntryForProfile(profile, apiPool)
    : apiPool.find((e) => e.id === sessionProfileId);
  if (!entry) return null;
  const agent = (sessionAgent ?? profile?.agent ?? "").toLowerCase();
  if (!isSingleSelectApiAgent(agent)) return null;
  return { kind: "api", provider: entry.vendorId || entry.provider, profileId: sessionProfileId, entryId: entry.id };
}

/* --------------------------------------------------------------- rows */

export type UsageRow =
  | {
      kind: "auth";
      /** 条目 key：auth:<profileId>，agy 为 auth:<profileId>:<group>。 */
      key: string;
      /** 底层账户 id（profileId；agy 两组共用同一 id）。 */
      id: string;
      name: string;
      owner: string;
      agent: string;
      profile: UsageProfile;
      quota: NormalizedQuota | null;
      /** 本条目实际展示的窗口（agy 按 group 过滤，其余为全部窗口）。 */
      windows: NormalizedQuotaWindow[];
      /** agy 分组显示名（Gemini / Claude/GPT），非 agy 为 null。 */
      groupLabel: string | null;
      /** 副本编号：原生为 null（不编号），副本按创建时间从 1 起编号（由 orderAuthProfiles 统一计算）。 */
      copyIndex: number | null;
      isLow: boolean;
      staleError: boolean;
    }
  | {
      kind: "api";
      /** 条目 key：api:<poolId>。 */
      key: string;
      id: string;
      name: string;
      owner: string;
      provider: string;
      /** 供应商标识：图标与分组认此字段（标准显示名在 provider）。 */
      vendorId: string;
      entry: UsageApiPoolEntry;
      quota: NormalizedQuota | null;
      windows: NormalizedQuotaWindow[];
      groupLabel: string | null;
      isLow: boolean;
      staleError: boolean;
    };

function rowFlags(quota: NormalizedQuota | null, windows: readonly NormalizedQuotaWindow[]): { isLow: boolean; staleError: boolean } {
  return {
    isLow: windows.some((w) => w.isLow),
    // staleError 只在后端同时保留旧窗口并带回错误时成立（前端不再自行合并旧值）。
    staleError: quota !== null && quota.error !== null && quota.windows.length > 0,
  };
}

function subQuotaForWindows(quota: NormalizedQuota, windows: NormalizedQuotaWindow[]): NormalizedQuota {
  return {
    ...quota,
    windows,
    fiveHour: windows.find((w) => w.bucket === "5h") ?? null,
    weekly: windows.find((w) => w.bucket === "7d") ?? null,
    monthly: windows.find((w) => w.bucket === "30d") ?? null,
  };
}

/**
 * 首页/设置页共用条目集：鉴权（按统一显示顺序分组、组内原生在前、过滤 omp/受管卡，
 * agy 按 group 拆条）+ API（按供应商分组、与池条目一一对应）。
 */
export interface BuildUsageRowsOptions {
  /** 供应商 id → 显示名（页面从 vendor-presets 拉取，用户供应商 user-* 据此识别名称）。 */
  vendorLabels?: VendorLabelSource;
}

export function buildUsageRows(
  profiles: readonly UsageProfile[],
  apiPool: readonly UsageApiPoolEntry[],
  options?: BuildUsageRowsOptions,
): UsageRow[] {
  const rows: UsageRow[] = [];
  const groups = groupAuthProfiles(profiles);
  const agentRank = (agent: string): number => agentDisplayRank(agent);
  const orderedGroups = [...groups].sort((a, b2) => agentRank(a.agent) - agentRank(b2.agent) || (a.agent < b2.agent ? -1 : a.agent > b2.agent ? 1 : 0));
  for (const g of orderedGroups) {
    // 组内原生永远第一且不编号，副本按创建时间升序从 1 编号（orderAuthProfiles 单源函数）。
    const orderedEntries = orderAuthProfiles(g.profiles);
    for (const { profile: p, copyIndex } of orderedEntries) {
      const quota = p.quota;
      const allWindows = quota?.windows ?? [];
      if (isAgyAgent(p.agent) && quota && allWindows.length > 0) {
        const groupKeys: string[] = [];
        for (const w of allWindows) {
          const gk = w.group ?? "";
          if (!groupKeys.includes(gk)) groupKeys.push(gk);
        }
        if (groupKeys.length > 1) {
          for (const gk of groupKeys) {
            const wins = allWindows.filter((w) => (w.group ?? "") === gk);
            const flags = rowFlags(quota, wins);
            rows.push({
              kind: "auth",
              key: gk ? `auth:${p.id}:${gk}` : `auth:${p.id}`,
              id: p.id,
              name: p.name || p.id,
              owner: g.agent,
              agent: g.agent,
              profile: p,
              quota: subQuotaForWindows(quota, wins),
              windows: wins,
              groupLabel: agyGroupLabel(gk || null),
              copyIndex,
              ...flags,
            });
          }
          continue;
        }
      }
      const flags = rowFlags(quota, allWindows);
      rows.push({
        kind: "auth",
        key: `auth:${p.id}`,
        id: p.id,
        name: p.name || p.id,
        owner: g.agent,
        agent: g.agent,
        profile: p,
        quota,
        windows: allWindows,
        groupLabel: null,
        copyIndex,
        ...flags,
      });
    }
  }
  for (const g of groupApiPoolByProvider(apiPool, options?.vendorLabels)) {
    for (const e of g.entries) {
      const wins = e.quota?.windows ?? [];
      const flags = rowFlags(e.quota, wins);
      rows.push({
        kind: "api",
        key: `api:${e.id}`,
        id: e.id,
        name: e.name || e.id,
        owner: g.provider,
        provider: g.provider,
        vendorId: g.vendorId,
        entry: e,
        quota: e.quota,
        windows: wins,
        groupLabel: null,
        ...flags,
      });
    }
  }
  return rows;
}

/* --------------------------------------------------------- pinned (CH-31) */

/**
 * 首页固定三条：已选 pinned（按选择顺序、只保留仍存在的条目）优先，
 * 不足 3 条时按菜单顺序（rows 顺序）用未显示的条目补齐；总数不足 3 条有多少显示多少。
 */
export function resolvePinnedRows(rows: readonly UsageRow[], pinned: readonly string[] | null | undefined): UsageRow[] {
  const byKey = new Map(rows.map((r) => [r.key, r]));
  const chosen: UsageRow[] = [];
  const used = new Set<string>();
  for (const key of pinned ?? []) {
    const row = byKey.get(key);
    if (row && !used.has(key)) {
      used.add(key);
      chosen.push(row);
    }
  }
  for (const row of rows) {
    if (chosen.length >= 3) break;
    if (!used.has(row.key)) {
      used.add(row.key);
      chosen.push(row);
    }
  }
  return chosen.slice(0, 3);
}

/** 槽位换条：选中已在别条显示的条目则两条互换，否则替换本槽位。 */
export function swapPinnedKeys(currentKeys: readonly string[], slotIndex: number, chosenKey: string): string[] {
  const next = [...currentKeys];
  if (slotIndex < 0 || slotIndex >= next.length) return next;
  const at = next.indexOf(chosenKey);
  if (at >= 0) {
    const displaced = next[slotIndex]!;
    next[slotIndex] = chosenKey;
    next[at] = displaced;
  } else {
    next[slotIndex] = chosenKey;
  }
  return next.slice(0, 3);
}

/* -------------------------------------------------------------- folding */

/** 角标：多于 1 时显示 ×N，单条不显示（清晰规则）。 */
export function countBadge(count: number): string {
  return count > 1 ? `×${count}` : "";
}

export function foldBlocks<T>(blocks: readonly T[], maxVisible?: number | null): { visible: T[]; hidden: T[]; foldedCount: number } {
  if (maxVisible === null || maxVisible === undefined || !Number.isFinite(maxVisible) || maxVisible >= blocks.length) {
    return { visible: [...blocks], hidden: [], foldedCount: 0 };
  }
  const max = Math.max(0, Math.floor(maxVisible));
  return { visible: blocks.slice(0, max), hidden: blocks.slice(max), foldedCount: Math.max(0, blocks.length - max) };
}

/* ----------------------------------------------------------- composer */

export interface ComposerUsageResolution {
  quota: NormalizedQuota | null;
  profile: UsageProfile | null;
  apiEntry: UsageApiPoolEntry | null;
  accountName: string | null;
  sourceProfileId: string | null;
  status: UsageQuotaStatus;
}

export function resolveComposerUsage(
  data: UsageDataLike,
  session: SessionIdentity & { paneId?: string | null },
  now: number = Date.now(),
): ComposerUsageResolution {
  const instance = findInstanceForSession(data.instances, session);
  const wantedId = sessionProfileIdOf(instance);
  const agent = (session.agent ?? instance?.agent ?? "").toLowerCase();

  if (wantedId && !isOmpAgent(agent)) {
    const found = data.profiles.find((p) => p.id === wantedId) ?? null;
    // omp 只读、不进用量：其档案额度一律不作为当前会话用量展示。
    const profile = found && isOmpAgent(found.agent) ? null : found;
    if (profile && isAuthUsageProfile(profile)) {
      const quota = profile.quota ? normalizeQuotaSnapshot(serializeQuota(profile.quota), now) : null;
      return { quota, profile, apiEntry: null, accountName: profile.name || quota?.accountEmail || null, sourceProfileId: profile.id, status: quota?.status ?? "no-data" };
    }
    const entry =
      (profile ? linkedApiPoolEntryForProfile(profile, data.apiPool) : undefined) ??
      data.apiPool.find((e) => e.id === wantedId) ??
      null;
    if (entry) {
      const quota = entry.quota ? normalizeQuotaSnapshot(serializeQuota(entry.quota), now) : null;
      return { quota, profile, apiEntry: entry, accountName: entry.name || profile?.name || quota?.accountEmail || null, sourceProfileId: wantedId, status: quota?.status ?? "no-data" };
    }
    if (profile) {
      const quota = profile.quota ? normalizeQuotaSnapshot(serializeQuota(profile.quota), now) : null;
      if (quota && (quota.fiveHour || quota.weekly)) {
        return { quota, profile, apiEntry: null, accountName: profile.name || quota.accountEmail || null, sourceProfileId: profile.id, status: quota.status };
      }
      // 有档案但无额度：仍以该档案为当前会话账户展示无数据，不串到别的账户。
      return { quota, profile, apiEntry: null, accountName: profile.name || null, sourceProfileId: profile.id, status: quota?.status ?? "no-data" };
    }
  }

  // 回落：该 agent 最先生成的鉴权账户；无鉴权时回落绑定该 agent 的最先生成 API 条目。
  if (agent) {
    const authHit = groupAuthProfiles(data.profiles).find((g) => g.agent === agent)?.profiles[0] ?? null;
    if (authHit) {
      const quota = authHit.quota ? normalizeQuotaSnapshot(serializeQuota(authHit.quota), now) : null;
      return { quota, profile: authHit, apiEntry: null, accountName: authHit.name || quota?.accountEmail || null, sourceProfileId: authHit.id, status: quota?.status ?? "no-data" };
    }
    const bound = sortByCreatedAt(data.apiPool.filter((e) => e.boundAgents.some((a) => a.toLowerCase() === agent)))[0] ?? null;
    if (bound) {
      const quota = bound.quota ? normalizeQuotaSnapshot(serializeQuota(bound.quota), now) : null;
      return { quota, profile: null, apiEntry: bound, accountName: bound.name || quota?.accountEmail || null, sourceProfileId: bound.id, status: quota?.status ?? "no-data" };
    }
  }
  void now;
  return { quota: null, profile: null, apiEntry: null, accountName: null, sourceProfileId: null, status: "no-data" };
}

/** 把已归一化的 quota 还原为原始形状再归一化（供按当前时间重算已重置判定）。 */
function serializeQuota(q: NormalizedQuota): Rec {
  return {
    supported: q.supported,
    planTier: q.planTier ?? undefined,
    accountEmail: q.accountEmail ?? undefined,
    isForbidden: q.isForbidden,
    error: q.error ?? undefined,
    updatedAt: q.updatedAt ?? undefined,
    windows: q.windows.map((w) => ({
      id: w.id,
      kind: w.bucket,
      group: w.group ?? undefined,
      label: w.label,
      remainingPercent: w.remainingPercent ?? undefined,
      resetAt: w.resetsAt ?? undefined, detail: w.detail ?? undefined, balanceText: w.balanceText ?? undefined,
    })),
  };
}
