/**
 * 阶段 135 S4b-3：输入框旁额度（保留 `.composer-usage` 类名）。
 * 平时只显示当前会话实际所用账户的 5 小时额度；悬停 title 含完整 5h + 7d、
 * 重置时间及账户名。enabled 由调用方按 showUsage && !mobile && local 计算。
 */
import { memo, useEffect, useMemo, useState } from "react";

import "./usage.css";
import {
  displayPercentValue,
  formatUsagePercent,
  normalizeUsageCount,
  quotaStatusLabel,
  resolveComposerUsage,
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
  const fiveResetsAt = five?.resetsAt ?? null;
  const weeklyResetsAt = weekly?.resetsAt ?? null;

  // C570：数据对象未变时，跨过 resetAt 重置边界也要自动刷新 now 清掉过期旧数字。
  useEffect(() => {
    if (!enabled) return;
    const current = Date.now();
    const candidates = [fiveResetsAt, weeklyResetsAt]
      .map((raw) => (raw ? Date.parse(raw) : NaN))
      .filter((at) => Number.isFinite(at) && at > current);
    if (candidates.length === 0) return;
    const soonest = Math.min(...candidates);
    const delay = Math.min(30_000, Math.max(0, soonest - current + 5));
    const timer = setTimeout(() => setNow(Date.now()), delay);
    return () => clearTimeout(timer);
  }, [enabled, fiveResetsAt, weeklyResetsAt, now]);

  const formatted = useMemo(() => {
    if (!enabled || !resolved) return null;
    const status = quota?.status ?? resolved.status;
    const name = resolved.accountName ?? quota?.accountEmail ?? agent;

    const titleParts = [
      `${name}`,
      `5 小时 ${formatUsagePercent(five, count)}${five?.resetsAt ? ` · 重置 ${five.resetsAt}` : ""}${five?.resetPassed ? " · 已重置" : ""}`,
      `7 天 ${formatUsagePercent(weekly, count)}${weekly?.resetsAt ? ` · 重置 ${weekly.resetsAt}` : ""}${weekly?.resetPassed ? " · 已重置" : ""}`,
      quotaStatusLabel(status),
    ];
    const title = titleParts.join(" · ");

    let visible: string;
    if (!quota || status === "no-data") visible = "—";
    else if (status === "expired") visible = "已过期";
    else if (status === "failed") visible = "失败";
    else if (status === "reset" || five?.resetPassed) visible = "已重置";
    else visible = formatUsagePercent(five, count);

    const v =
      status === "expired" || status === "failed" || status === "no-data" || status === "reset" || five?.resetPassed
        ? 0
        : (displayPercentValue(five, count) ?? 0);

    return { status, name, title, visible, v };
  }, [enabled, resolved, quota, five, weekly, count, agent]);

  if (!enabled || !resolved || !formatted) return null;

  const { status, name, title, visible, v } = formatted;

  return (
    <span
      className={`composer-usage${v >= 80 ? " is-high" : ""}${status === "reset" ? " is-recorded" : ""}`}
      data-ch-composer-usage="1"
      data-account-name={name}
      data-account-id={resolved.sourceProfileId ?? ""}
      data-usage-status={status}
      title={title}
      aria-label={title}
    >
      <span className="ch-usage-bars" aria-hidden="true">
        <span className="ch-usage-bar-track">
          <span className="ch-usage-bar-fill" style={{ width: `${v}%` }} />
        </span>
      </span>
      <span>{visible}</span>
    </span>
  );
});
