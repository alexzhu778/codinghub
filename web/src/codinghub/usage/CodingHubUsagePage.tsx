/**
 * 阶段 137 S7：设置 → 用量页重排。
 * 从上到下三块：显示设置（showUsage 开关 + 百分比计数，标题右侧「立即刷新」带进度
 * 与本地格式更新时间）、鉴权账户（按统一显示顺序分组、omp 不显示、未安装且无数据隐藏、
 * agy 按组拆行）、第三方 API（按供应商分组，与池条目一一对应）。
 * 每行展示全部额度窗口（进度条 + 百分比 + 重置倒计时/本地时间 + 状态）与本行独立刷新按钮。
 */
import { useEffect, useState, type ReactNode } from "react";

import { AgentMark } from "../../components/AgentMark.tsx";
import { SettingsRow, Toggle } from "../../components/SettingsControls.tsx";
import { translate, useT } from "../../lib/i18n.ts";
import { SettingsProvider, useSettings } from "../../lib/settings.ts";
import { fetchEngines, type EngineInstalledInfo } from "./api.ts";
import { balanceColorTone, balanceToneClass, resolveBalanceText } from "./balance.ts";
import {
  buildUsageRows,
  displayPercentValue,
  formatLocalTime,
  formatResetCountdown,
  formatUsagePercent,
  isAgyAgent,
  isQuotaAuthExpired,
  isWindowResetPassed,
  normalizeUsageCount,
  quotaStatusLabel,
  windowBucketLabel,
  type NormalizedQuotaWindow,
  type UsageRow,
  type UsageTranslator,
} from "./model.ts";
import { AGENT_CAPABILITIES } from "../settings/agents/capabilities.ts";
import { ActionButton, SettingsSection, VendorBadge, agentMarkId } from "../settings/ui/index.ts";
import { useCodingHubUsage, useOptionalSettings, usageRefreshTargetKey } from "./useCodingHubUsage.ts";
import "./usage.css";

export interface CodingHubUsagePageProps {
  watching?: boolean;
  fetchImpl?: typeof fetch;
  /** 全部刷新进度轮询间隔（毫秒）。 */
  refreshStatusPollMs?: number;
  /** 自动刷新间隔（毫秒，测试可调小；默认 60 秒）。 */
  pollMs?: number;
}

/**
 * Ovis `SettingsRow` 内部调用 `useSettings()` / `useT()`，无 Provider 时抛错。
 * 真实应用中 SettingsDialog 外层已有 `SettingsProvider`，此时直接透传；
 * 直接渲染本页的单元测试未包 Provider，则在此补一个（与权限/模型页同一范式）。
 */
function SettingsProviderFallback({ children }: { children: ReactNode }) {
  try {
    useSettings();
  } catch {
    return <SettingsProvider>{children}</SettingsProvider>;
  }
  return <>{children}</>;
}

function canonicalAgent(agent: string): string {
  return agent === "agy" ? "antigravity" : agent;
}

function agentLabel(agent: string): string {
  return AGENT_CAPABILITIES[canonicalAgent(agent)]?.label ?? agent;
}

function WindowLine({ win, count, now, t }: { win: NormalizedQuotaWindow; count: ReturnType<typeof normalizeUsageCount>; now: number; t: UsageTranslator }) {
  const balance = resolveBalanceText(win);
  if (balance !== null) {
    return (
      <span className={`ch-usage-win-line ch-usage-win-balance${balanceToneClass(win)}`} data-usage-window-line="balance" data-balance-tone={balanceColorTone(win)}>
        <span className="ch-usage-win-line-head">
          <span>{windowBucketLabel(win)}</span>
          <span className="ch-usage-win-line-pct" data-usage-balance="1">{balance}</span>
        </span>
        {win.detail ? <span className="ch-usage-win-line-meta">{win.detail}</span> : null}
      </span>
    );
  }
  const resetPassed = isWindowResetPassed(win, now);
  // 已重置：剩余模式进度 100、已用模式进度 0（displayPercentValue 按当前时间判定）。
  const pct = displayPercentValue(win, count, now);
  const countdown = resetPassed ? null : formatResetCountdown(win.resetsAt, now, t);
  const meta = [
    resetPassed ? t("usage.resetDone") : countdown ? t("usage.resetIn", { time: countdown }) : null,
    win.resetsAt ? formatLocalTime(win.resetsAt) : null,
  ].filter(Boolean).join(" · ");
  return (
    <span className={`ch-usage-win-line${win.isLow && !resetPassed ? " is-low" : ""}`} data-usage-window-line={win.bucket}>
      <span className="ch-usage-win-line-head">
        <span>{windowBucketLabel(win)}</span>
        <span className="ch-usage-win-line-pct">{formatUsagePercent(win, count, now, t)}</span>
        <span className="ch-usage-win-line-meta">{meta}</span>
      </span>
      <progress className="ch-usage-progress" value={pct ?? 0} max={100} aria-label={`${windowBucketLabel(win)} ${formatUsagePercent(win, count, now, t)}`} />
    </span>
  );
}

interface RowLineProps {
  row: UsageRow;
  count: ReturnType<typeof normalizeUsageCount>;
  now: number;
  disabled: boolean;
  refreshingThis: boolean;
  onRefresh: () => void;
  t: UsageTranslator;
}

function UsageRowLine({ row, count, now, disabled, refreshingThis, onRefresh, t }: RowLineProps) {
  const quota = row.quota;
  const staleTime = quota?.updatedAt ? formatLocalTime(quota.updatedAt) : null;
  const staleAuthExpired = row.staleError && isQuotaAuthExpired(quota);
  const authExpiredText = staleAuthExpired ? t("usage.statusAuthExpired") : null;
  const errHasAuthExpired = Boolean(authExpiredText && quota?.error?.includes(authExpiredText));
  const staleTitle = row.staleError
    ? [quotaStatusLabel("stale", t), errHasAuthExpired ? null : authExpiredText, quota?.error ?? null, staleTime].filter(Boolean).join(" · ")
    : undefined;
  const displayName = row.groupLabel ? `${row.name} · ${row.groupLabel}` : row.name;
  const effectiveReset = row.windows.length > 0 && row.windows.every((w) => isWindowResetPassed(w, now));
  const status = effectiveReset ? "reset" as const : row.staleError ? "stale" as const : quota?.status ?? "no-data";
  const isLowEffective = !effectiveReset && row.windows.some((w) => w.isLow && !isWindowResetPassed(w, now));
  return (
    <div
      className={`ch-usage-line${isLowEffective ? " is-low" : ""}${row.staleError ? " is-stale" : ""}`}
      data-usage-row={row.key}
      data-usage-row-id={row.id}
      data-usage-kind={row.kind}
      {...(isLowEffective ? { "data-low": "true" } : {})}
      title={staleTitle}
    >
      <div className="ch-usage-line-head">
        {row.kind === "auth" ? (
          <AgentMark agent={agentMarkId(canonicalAgent(row.agent))} size={18} />
        ) : (
          <VendorBadge vendorId={row.vendorId || row.provider} label={row.provider} size="sm" />
        )}
        <span className="ch-usage-line-name">{displayName}</span>
        <span className="ch-usage-line-status" data-usage-status={status}>
          {status === "stale" ? [quotaStatusLabel("stale", t), authExpiredText, staleTime].filter(Boolean).join(" · ") : quotaStatusLabel(status, t)}
        </span>
        <ActionButton
          data-usage-refresh={row.key}
          disabled={disabled || refreshingThis}
          aria-busy={refreshingThis || undefined}
          onClick={onRefresh}
        >
          {refreshingThis ? <span className="ch-usage-refresh-spin" aria-hidden="true">↻</span> : null}
          {refreshingThis ? t("usage.refreshing") : t("usage.refresh")}
        </ActionButton>
      </div>
      <div className="ch-usage-line-windows">
        {row.windows.length > 0 ? (
          row.windows.map((win, idx) => (
            <WindowLine key={`${win.bucket}|${win.group ?? ""}|${win.id}|${idx}`} win={win} count={count} now={now} t={t} />
          ))
        ) : (
          <span className="ch-usage-line-empty">—</span>
        )}
      </div>
    </div>
  );
}

function CodingHubUsagePageInner({ watching = false, fetchImpl, refreshStatusPollMs, pollMs }: CodingHubUsagePageProps) {
  const { settings, update } = useOptionalSettings();
  let t: ReturnType<typeof useT>;
  try {
    t = useT();
  } catch {
    t = ((key: string, vars?: Record<string, string | number>) => translate("en", key, vars)) as ReturnType<typeof useT>;
  }
  const showUsage = settings.showUsage === true;
  const count = normalizeUsageCount(settings.usageCount);
  const {
    profiles,
    apiPool,
    data,
    refreshing,
    refreshingIds,
    refreshProgress,
    manualError,
    refreshAll,
    refreshItem,
    vendorLabels,
  } = useCodingHubUsage({ enabled: showUsage, fetchImpl, refreshStatusPollMs, pollMs });
  const [now, setNow] = useState(() => Date.now());

  // 倒计时以当前时间为准：每次拿到新数据或每 60 秒刷新 now，resetPassed 据此重算。
  useEffect(() => {
    setNow(Date.now());
  }, [data, profiles, apiPool]);
  useEffect(() => {
    const timer = setInterval(() => setNow(Date.now()), 60_000);
    return () => clearInterval(timer);
  }, []);
  const [engines, setEngines] = useState<Record<string, EngineInstalledInfo>>({});

  useEffect(() => {
    if (!showUsage) return;
    let cancelled = false;
    void (async () => {
      const found = await fetchEngines(fetchImpl);
      if (!cancelled) setEngines(found);
    })();
    return () => {
      cancelled = true;
    };
  }, [showUsage, fetchImpl]);

  const rows = showUsage ? buildUsageRows(profiles, apiPool, { vendorLabels }) : [];
  const authRows = rows.filter((r) => r.kind === "auth");
  const apiRows = rows.filter((r) => r.kind === "api");

  // 鉴权按统一显示顺序分组（rows 已按该序排列）；未安装且组内无任何额度数据的 agent 隐藏。
  const authAgentOrder: string[] = [];
  for (const row of authRows) {
    if (row.kind === "auth" && !authAgentOrder.includes(row.agent)) authAgentOrder.push(row.agent);
  }
  const visibleAuthAgents = authAgentOrder.filter((agent) => {
    const installed = engines[canonicalAgent(agent)]?.installed ?? engines[agent]?.installed;
    if (installed !== false) return true;
    return authRows.some((r) => r.kind === "auth" && r.agent === agent && r.windows.length > 0);
  });

  const apiGroups: Array<{ vendorId: string; provider: string }> = [];
  for (const row of apiRows) {
    if (row.kind !== "api") continue;
    if (!apiGroups.some((g) => g.vendorId === row.vendorId)) apiGroups.push({ vendorId: row.vendorId, provider: row.provider });
  }

  const overallBusy = watching === true || refreshing;
  const updatedAtText = data ? formatLocalTime(new Date(data.fetchedAt).toISOString()) : "—";
  const progressText = refreshProgress && refreshProgress.total > 0 ? ` (${refreshProgress.done}/${refreshProgress.total})` : "";

  const refreshOne = (row: UsageRow) => {
    void refreshItem({ kind: row.kind, id: row.id });
  };
  const isRefreshingRow = (row: UsageRow): boolean => refreshingIds.includes(usageRefreshTargetKey({ kind: row.kind, id: row.id }));

  return (
      <section className="ch-usage-page" data-ch-usage-page="1" aria-label={t("usage.title")}>
        {manualError ? (
          <div className="ch-usage-alert" role="alert">
            {t("usage.refreshFailed", { err: manualError })}
          </div>
        ) : null}
        <SettingsSection
          title={t("usage.displaySettings")}
          dataSection="display"
          actions={
            <>
              <span className="ch-usage-updated-at" data-usage-updated-at="1">
                {updatedAtText}
              </span>
              <ActionButton
                data-usage-action="refresh-all"
                disabled={overallBusy || !showUsage}
                aria-busy={refreshing || undefined}
                onClick={() => void refreshAll()}
              >
                {refreshing ? t("usage.refreshing") : t("usage.refreshNow")}{progressText}
              </ActionButton>
            </>
          }
        >
          <SettingsRow label={t("usage.showUsage")} htmlFor="ch-usage-show-toggle">
            <span data-usage-setting="showUsage">
              <Toggle
                id="ch-usage-show-toggle"
                label={t("usage.showUsage")}
                checked={showUsage}
                onChange={(checked) => update({ showUsage: checked })}
              />
            </span>
          </SettingsRow>
          <SettingsRow label={t("usage.percentDisplay")}>
            <span className="ch-usage-count-btns" role="group" aria-label={t("usage.percentDisplay")}>
              <button
                type="button"
                data-usage-count-option="left"
                aria-pressed={count === "left"}
                onClick={() => update({ usageCount: "left" })}
              >
                {t("usage.remaining")}
              </button>
              <button
                type="button"
                data-usage-count-option="used"
                aria-pressed={count === "used"}
                onClick={() => update({ usageCount: "used" })}
              >
                {t("usage.used")}
              </button>
            </span>
          </SettingsRow>
        </SettingsSection>

        <SettingsSection title={t("usage.authAccounts")} dataSection="auth">
          <div data-ch-usage-auth="1" data-usage-rows="auth">
            {!showUsage ? (
              <div className="ch-usage-line ch-usage-line-empty">{t("usage.showUsageHintAuth")}</div>
            ) : visibleAuthAgents.length === 0 ? (
              <div className="ch-usage-line ch-usage-line-empty">{t("usage.noAuthAccountsConfigured")}</div>
            ) : (
              visibleAuthAgents.map((agent) => (
                <div key={agent} data-usage-agent-group={agent}>
                  <div className="ch-usage-group-head">
                    <AgentMark agent={agentMarkId(canonicalAgent(agent))} size={18} />
                    <span>{agentLabel(agent)}</span>
                    {isAgyAgent(agent) ? <span className="ch-usage-line-status">agy</span> : null}
                  </div>
                  {authRows
                    .filter((r) => r.kind === "auth" && r.agent === agent)
                    .map((row) => (
                      <UsageRowLine
                        key={row.key}
                        row={row}
                        count={count}
                        now={now}
                        disabled={overallBusy}
                        refreshingThis={isRefreshingRow(row)}
                        onRefresh={() => refreshOne(row)}
                        t={t}
                      />
                    ))}
                </div>
              ))
            )}
          </div>
        </SettingsSection>

        <SettingsSection title={t("usage.thirdPartyApi")} dataSection="api">
          <div data-ch-usage-api="1" data-usage-rows="api">
            {!showUsage ? (
              <div className="ch-usage-line ch-usage-line-empty">{t("usage.showUsageHintApi")}</div>
            ) : apiGroups.length === 0 ? (
              <div className="ch-usage-line ch-usage-line-empty">{t("usage.noApiEntriesConfigured")}</div>
            ) : (
              apiGroups.map((group) => (
                <div key={group.vendorId} data-usage-provider-group={group.vendorId}>
                  <div className="ch-usage-group-head">
                    <VendorBadge vendorId={group.vendorId} label={group.provider} size="sm" />
                    <span>{group.provider}</span>
                  </div>
                  {apiRows
                    .filter((r) => r.kind === "api" && r.vendorId === group.vendorId)
                    .map((row) => (
                      <UsageRowLine
                        key={row.key}
                        row={row}
                        count={count}
                        now={now}
                        disabled={overallBusy}
                        refreshingThis={isRefreshingRow(row)}
                        onRefresh={() => refreshOne(row)}
                        t={t}
                      />
                    ))}
                </div>
              ))
            )}
          </div>
        </SettingsSection>
      </section>
  );
}

export function CodingHubUsagePage(props: CodingHubUsagePageProps) {
  return (
    <SettingsProviderFallback>
      <CodingHubUsagePageInner {...props} />
    </SettingsProviderFallback>
  );
}
