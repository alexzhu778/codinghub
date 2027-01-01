/**
 * 阶段 135 S4b-3：输入框旁额度（保留 `.composer-usage` 类名）。
 * 平时只显示当前会话实际所用账户的 5 小时额度；悬停 title 含完整 5h + 7d、
 * 重置时间及账户名。enabled 由调用方按 showUsage && !mobile && local 计算。
 */
import { memo, useEffect, useMemo, useState } from "react";

import { useT } from "../../lib/i18n.ts";
import "./usage.css";
import { balanceColorTone, balanceToneClass, isBalanceWindow, resolveBalanceText } from "./balance.ts";
import {
  defaultUsageTranslator,
  displayPercentValue,
  formatLocalTime,
  formatUsagePercent,
  isQuotaAuthExpired,
  normalizeUsageCount,
  quotaStatusLabel,
  resolveComposerUsage,
  windowBucketLabel,
  type UsageTranslator,
} from "./model.ts";
import { useCodingHubUsage, useOptionalSettings } from "./useCodingHubUsage.ts";

export interface CodingHubComposerUsageProps {
  paneId: string;
  agent: string;
  enabled: boolean;
  fetchImpl?: typeof fetch;
}

export const CodingHubComposerUsage = memo(function CodingHubComposerUsage({
  paneId,
  agent,
  enabled,
  fetchImpl,
}: CodingHubComposerUsageProps) {
  const { settings } = useOptionalSettings();
  let t: UsageTranslator;
  try {
    t = useT();
  } catch {
    t = defaultUsageTranslator;
  }
  const count = normalizeUsageCount(settings.usageCount);
  const { profiles, apiPool, instances } = useCodingHubUsage({ enabled, fetchImpl });
  const [now, setNow] = useState(() => Date.now());

  const resolved = useMemo(
    () => (enabled ? resolveComposerUsage({ profiles, apiPool, instances }, { paneId, agent }, now) : null),
    [enabled, profiles, apiPool, instances, paneId, agent, now],
  );
  const quota = resolved?.quota ?? null;
  const five = quota?.fiveHour ?? null;
  const weekly = quota?.weekly ?? null;
  const fallbackWin = !five && !weekly && quota ? (quota.windows.find((w) => !isBalanceWindow(w)) ?? null) : null;
  const fiveResetsAt = five?.resetsAt ?? null;
  const weeklyResetsAt = weekly?.resetsAt ?? null;
  const fallbackResetsAt = fallbackWin?.resetsAt ?? null;

  // C570：数据对象未变时，跨过 resetAt 重置边界也要自动刷新 now 清掉过期旧数字。
  useEffect(() => {
    if (!enabled) return;
    const current = Date.now();
    const candidates = [fiveResetsAt, weeklyResetsAt, fallbackResetsAt]
      .map((raw) => (raw ? Date.parse(raw) : NaN))
      .filter((at) => Number.isFinite(at) && at > current);
    if (candidates.length === 0) return;
    const soonest = Math.min(...candidates);
    const delay = Math.min(30_000, Math.max(0, soonest - current + 5));
    const timer = setTimeout(() => setNow(Date.now()), delay);
    return () => clearTimeout(timer);
  }, [enabled, fiveResetsAt, weeklyResetsAt, fallbackResetsAt, now]);

  const formatted = useMemo(() => {
    if (!enabled || !resolved) return null;
    const activeWin = five ?? fallbackWin;
    const stale = Boolean(quota?.staleError);
    const status = activeWin?.resetPassed ? "reset" : stale ? "stale" : (quota?.status ?? resolved.status);
    const statusText = stale
      ? [
          quotaStatusLabel("stale", t),
          isQuotaAuthExpired(quota) ? t("usage.statusAuthExpired") : null,
          quota?.updatedAt ? formatLocalTime(quota.updatedAt) : null,
        ].filter(Boolean).join(" · ")
      : quotaStatusLabel(status, t);
    const name = resolved.accountName ?? quota?.accountEmail ?? agent;
    const balanceWins = !five && !weekly && quota ? quota.windows.filter(isBalanceWindow) : [];
    const primaryBalance = resolveBalanceText(balanceWins[0]);
    if (primaryBalance !== null) {
      const parts = [name, ...balanceWins.map((w) => `${windowBucketLabel(w)} ${resolveBalanceText(w)}`), statusText];
      return {
        status,
        stale,
        name,
        title: parts.join(" · "),
        visible: primaryBalance,
        v: 0,
        isHigh: false,
        isBalance: true,
        balanceTone: balanceColorTone(balanceWins[0]),
        balanceClass: balanceToneClass(balanceWins[0]),
      };
    }

    const resetSuffix = (w: typeof activeWin) =>
      `${w?.resetsAt ? ` · ${t("usage.resetIn", { time: w.resetsAt })}` : ""}${w?.resetPassed ? ` · ${t("usage.resetDone")}` : ""}`;
    const titleParts = fallbackWin
      ? [
          `${name}`,
          `${windowBucketLabel(fallbackWin)} ${formatUsagePercent(fallbackWin, count)}${resetSuffix(fallbackWin)}`,
          statusText,
        ]
      : [
          `${name}`,
          `${t("usage.windowFiveHour")} ${formatUsagePercent(five, count)}${resetSuffix(five)}`,
          `${t("usage.windowWeekly")} ${formatUsagePercent(weekly, count)}${resetSuffix(weekly)}`,
          statusText,
        ];
    const title = titleParts.join(" · ");

    let visible: string;
    if (!quota || status === "no-data") visible = "—";
    else if (status === "no-plan") visible = quotaStatusLabel("no-plan", t);
    else if (status === "unreadable") visible = quotaStatusLabel("unreadable", t);
    else if (status === "expired") visible = t("usage.statusExpired");
    else if (status === "failed") {
      const failedLabel = t("usage.statusFailed");
      visible = failedLabel === "查询失败" ? "失败" : failedLabel;
    } else if (status === "reset" || activeWin?.resetPassed) visible = t("usage.resetDone");
    else visible = formatUsagePercent(activeWin, count);

    const inactive =
      status === "expired" || status === "failed" || status === "no-data" || status === "no-plan" || status === "unreadable" || status === "reset" || activeWin?.resetPassed;
    const v = inactive ? 0 : (displayPercentValue(activeWin, count) ?? 0);
    const usedPct = inactive
      ? 0
      : (activeWin?.usedPercent ?? (activeWin?.remainingPercent !== null && activeWin?.remainingPercent !== undefined ? 100 - activeWin.remainingPercent : 0));
    const isHigh = usedPct >= 80;

    return { status, stale, name, title, visible, v, isHigh, isBalance: false, balanceTone: "none" as const, balanceClass: "" };
  }, [enabled, resolved, quota, five, weekly, fallbackWin, count, agent, t]);

  if (!enabled || !resolved || !formatted) return null;

  const { status, stale, name, title, visible, v, isHigh, isBalance, balanceTone, balanceClass } = formatted;

  return (
    <span
      className={`composer-usage${isHigh ? " is-high" : ""}${stale ? " is-stale" : ""}${status === "reset" ? " is-recorded" : ""}${balanceClass}`}
      data-ch-composer-usage="1"
      data-account-name={name}
      data-account-id={resolved.sourceProfileId ?? ""}
      data-usage-status={status}
      {...(isBalance ? { "data-balance-tone": balanceTone } : {})}
      title={title}
      aria-label={title}
    >
      {!isBalance ? (
        <span className="ch-usage-bars" aria-hidden="true">
          <span className="ch-usage-bar-track">
            <span className="ch-usage-bar-fill" style={{ width: `${v}%` }} />
          </span>
        </span>
      ) : null}
      <span>{visible}</span>
    </span>
  );
});
