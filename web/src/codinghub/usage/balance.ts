/**
 * Stage 213 (I-665 / C2077): Pay-as-you-go balance window helpers (DeepSeek / Moonshot).
 * Pure functions shared by model.ts, CodingHubUsagePage, CodingHubUsageBar, and CodingHubComposerUsage.
 */
import type { NormalizedQuotaWindow } from "./model.ts";

/**
 * C2077 低余额标色阈值（仅视觉标色，不触发提醒或自动换号）：
 * CNY < 10 橙、USD < 2 橙、任意币种 <= 0 红；其他币种 > 0 不标色；读不到不标色。
 */
export const LOW_BALANCE_THRESHOLD_POLICY = {
  cnyWarn: 10,
  usdWarn: 2,
  dangerAtOrBelow: 0,
} as const;

export type BalanceTone = "none" | "warn" | "danger";

function parseBalanceAmount(text: string): { currency: "CNY" | "USD" | "OTHER"; amount: number } | null {
  const m = /^([-+]?)\s*(¥|\$|€|£|[A-Z]{2,5})\s*([-+]?\d+(?:\.\d+)?)$/.exec(text.trim());
  if (!m) return null;
  const rawNum = Number(m[3]);
  if (!Number.isFinite(rawNum)) return null;
  const amount = m[3]!.startsWith("-") || m[3]!.startsWith("+") ? rawNum : (m[1] === "-" ? -rawNum : rawNum);
  const unit = m[2]!.toUpperCase();
  const currency = unit === "¥" || unit === "CNY" || unit === "RMB" ? "CNY" : unit === "$" || unit === "USD" ? "USD" : "OTHER";
  return { currency, amount };
}

/** 余额窗口独立标色档位：多币种逐窗口判断，读不到或无法解析金额返回 "none"。 */
export function balanceColorTone(
  win: Pick<NormalizedQuotaWindow, "id" | "detail" | "balanceText"> | null | undefined,
): BalanceTone {
  const text = resolveBalanceText(win);
  if (text === null) return "none";
  const parsed = parseBalanceAmount(text);
  if (!parsed) return "none";
  if (parsed.amount <= LOW_BALANCE_THRESHOLD_POLICY.dangerAtOrBelow) return "danger";
  if (parsed.currency === "CNY" && parsed.amount < LOW_BALANCE_THRESHOLD_POLICY.cnyWarn) return "warn";
  if (parsed.currency === "USD" && parsed.amount < LOW_BALANCE_THRESHOLD_POLICY.usdWarn) return "warn";
  return "none";
}

export function balanceToneClass(
  win: Pick<NormalizedQuotaWindow, "id" | "detail" | "balanceText"> | null | undefined,
): string {
  const tone = balanceColorTone(win);
  return tone === "none" ? "" : ` ch-usage-balance-${tone}`;
}

/** 余额不参与整行/自动换号低额度告警，仅通过 balanceColorTone 做文字标色。 */
export function isLowBalanceWindow(_win: Pick<NormalizedQuotaWindow, "id" | "balanceText" | "remainingPercent"> | null | undefined): boolean {
  return false;
}

export function isBalanceWindowId(id: string | null | undefined): boolean {
  const s = (id ?? "").trim().toLowerCase();
  return s === "deepseek_balance" || s.startsWith("deepseek_balance_") || s === "moonshot_balance" || s.startsWith("moonshot_balance_");
}

/**
 * 旧缓存兼容：未刷新的旧快照不含 balanceText 时，从 legacy id（deepseek_balance / moonshot_balance）
 * 与 detail 文本中安全提取金额；提取不出返回 null（绝不抛错，交由旧逻辑兜底）。
 */
export function extractLegacyBalanceText(id: string | null | undefined, detail: string | null | undefined): string | null {
  if (!isBalanceWindowId(id) || typeof detail !== "string") return null;
  const text = detail.trim();
  if (!text) return null;
  const labeled = /(?:总|可用)\s*([-+]?(?:[¥$€£]\s*\d+(?:\.\d+)?|[A-Z]{2,5}\s+\d+(?:\.\d+)?))/.exec(text);
  const raw = labeled?.[1] ?? /^([-+]?(?:[¥$€£]\s*\d+(?:\.\d+)?|[A-Z]{2,5}\s+\d+(?:\.\d+)?))/.exec(text)?.[1] ?? null;
  if (!raw) return null;
  return raw.replace(/^([-+]?[¥$€£])\s+/, "$1").replace(/\s+/, " ");
}

export function resolveBalanceText(
  win: Pick<NormalizedQuotaWindow, "id" | "detail" | "balanceText"> | null | undefined,
): string | null {
  if (!win) return null;
  if (typeof win.balanceText === "string" && win.balanceText.trim() !== "") return win.balanceText.trim();
  return extractLegacyBalanceText(win.id, win.detail);
}

export function isBalanceWindow(
  win: Pick<NormalizedQuotaWindow, "id" | "detail" | "balanceText"> | null | undefined,
): boolean {
  return resolveBalanceText(win) !== null;
}

export function isUnreadableQuota(
  quota: { supported?: boolean; error?: string | null; windows?: readonly unknown[] } | null | undefined,
): boolean {
  if (!quota || (quota.windows && quota.windows.length > 0)) return false;
  const err = (quota.error ?? "").trim();
  if (!err) return false;
  return err.includes("读不到") || /unreadable|缺少.*(?:balance|available_balance|total_balance|balance_infos)|无法解析.*余额/i.test(err);
}
