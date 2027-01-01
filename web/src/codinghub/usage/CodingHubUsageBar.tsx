/**
 * 阶段 137 S7：左侧栏底部固定三条用量（对照 work/probes/home-usage-mockup）。
 * 左侧竖排三按钮与右侧三条逐行对齐：刷新这三条（单项接口、同一账户去重）、
 * 全部刷新（箭头中间固定 all，走契约 5）、设置齿轮（lucide Settings，约 22px）。
 * 右侧固定最多 3 条：图标（API 钥匙角标 / 鉴权副本编号角标）+ 双格窗口（5h + 7d/30d）+ 能量条。
 * 点击任意一条弹出上拉菜单换条：已在别条显示的条目互换，选择写入 settings.usagePinned（CH-31）。
 */
import { useEffect, useMemo, useRef, useState, type CSSProperties } from "react";
import { KeyRound, RefreshCw, Settings } from "lucide-react";

import { AgentMark } from "../../components/AgentMark.tsx";
import { VendorBadge, agentMarkId } from "../settings/ui/index.ts";
import { translate } from "../../lib/i18n.ts";
import { useT } from "../../lib/i18n.ts";
import "./usage.css";
import { balanceColorTone, balanceToneClass, isBalanceWindow, resolveBalanceText } from "./balance.ts";
import {
  buildUsageRows,
  displayPercentValue,
  formatLocalTime,
  formatWindowCell,
  homeWindowPair,
  isWindowResetPassed,
  normalizeUsageCount,
  quotaStatusLabel,
  resolvePinnedRows,
  swapPinnedKeys,
  windowBucketLabel,
  type NormalizedQuotaWindow,
  type UsageRow,
  type UsageTranslator,
} from "./model.ts";
import { useCodingHubUsage, useOptionalSettings } from "./useCodingHubUsage.ts";

export interface CodingHubUsageBarProps {
  watching?: boolean;
  selectedMachineId: string;
  selectedPaneId: string | null;
  selectedPaneAgent?: string | null;
  selectedPaneHerdrAddress?: string | null;
  fetchImpl?: typeof fetch;
  /** 已废弃：旧两行折叠的 maxVisible 不再使用（S7 固定三条），保留仅为兼容旧调用方。 */
  maxVisible?: number;
  /** 全部刷新进度轮询间隔（毫秒）。 */
  refreshStatusPollMs?: number;
  /** 自动刷新间隔（毫秒，测试可调小；默认 60 秒）。 */
  pollMs?: number;
  /** 打开设置页；提供时本组件承接齿轮按钮（MachineSidebar CH-23）。 */
  onOpenSettings?: () => void;
}

function canonicalAgent(agent: string): string {
  return agent === "agy" ? "antigravity" : agent;
}

function RowIcon({ row, copyIndex }: { row: UsageRow; copyIndex: number | null }) {
  if (row.kind === "api") {
    return (
      <span className="ch-usage-row-icon">
        <VendorBadge vendorId={row.vendorId || row.provider} label={row.provider} size="sm" />
        <span className="ch-usage-key-badge" aria-hidden="true">
          <KeyRound size={8} strokeWidth={2.5} />
        </span>
      </span>
    );
  }
  return (
    <span className="ch-usage-row-icon">
      <AgentMark agent={agentMarkId(canonicalAgent(row.agent))} size={16} />
      {copyIndex !== null && copyIndex > 0 ? <span className="ch-usage-copy-badge">{copyIndex}</span> : null}
    </span>
  );
}

function WindowCell({ win, count, now, t, hideWhenEmpty }: { win: NormalizedQuotaWindow | null; count: ReturnType<typeof normalizeUsageCount>; now: number; t: UsageTranslator; hideWhenEmpty?: boolean }) {
  if (!win) {
    if (hideWhenEmpty) return <span className="ch-usage-win ch-usage-win-blank" data-usage-window="blank" aria-hidden="true" />;
    return (
      <span className="ch-usage-win" data-usage-window="empty">
        <strong>—</strong>
      </span>
    );
  }
  const balance = resolveBalanceText(win);
  if (balance !== null) {
    return (
      <span className={`ch-usage-win ch-usage-win-balance${balanceToneClass(win)}`} data-usage-window="balance" data-balance-tone={balanceColorTone(win)}>
        <strong>{balance}</strong>
      </span>
    );
  }
  const resetPassed = isWindowResetPassed(win, now);
  const text = formatWindowCell(win, count, now, t);
  // 已重置时按计数模式落格：剩余 100%（满条），已用 0%（空条）。
  const barPct = Math.round(displayPercentValue(win, count, now) ?? 0);
  const spaceAt = text.indexOf(" ");
  const head = spaceAt >= 0 ? text.slice(0, spaceAt) : text;
  const rest = spaceAt >= 0 && !resetPassed ? text.slice(spaceAt + 1) : "";
  const slashAt = rest.indexOf("/");
  const countdown = slashAt >= 0 ? rest.slice(0, slashAt + 1) : "";
  const bucket = slashAt >= 0 ? rest.slice(slashAt + 1) : rest;
  return (
    <span className={`ch-usage-win${win.isLow && !resetPassed ? " is-low" : ""}`} data-usage-window={win.bucket}>
      <strong>{head}</strong>
      {rest ? (
        <span className="ch-usage-win-left">
          {" "}
          {countdown ? <span className="ch-usage-win-cd">{countdown}</span> : null}
          {bucket ? <span className="ch-usage-win-bucket">{bucket}</span> : null}
        </span>
      ) : null}
      <i className="ch-usage-energy" style={{ "--v": `${barPct}%` } as CSSProperties} aria-hidden="true" />
    </span>
  );
}

export function CodingHubUsageBar(props: CodingHubUsageBarProps) {
  const { settings, update } = useOptionalSettings();
  let t: ReturnType<typeof useT>;
  try {
    t = useT();
  } catch {
    t = ((key: string, vars?: Record<string, string | number>) => translate("en", key, vars)) as ReturnType<typeof useT>;
  }
  const showUsage = settings.showUsage === true;
  // 用量数据来自本机后端面板：只在本机（local）的侧栏显示，切到其他机器不渲染也不拉取。
  const isLocalMachine = !props.selectedMachineId || props.selectedMachineId === "local";
  const count = normalizeUsageCount(settings.usageCount);
  const { data, profiles, apiPool, refreshing, error, manualError, refreshAll, refreshItems, vendorLabels } = useCodingHubUsage({
    enabled: showUsage && isLocalMachine,
    fetchImpl: props.fetchImpl,
    refreshStatusPollMs: props.refreshStatusPollMs,
    pollMs: props.pollMs,
  });

  const [openIndex, setOpenIndex] = useState<number | null>(null);
  const [pinBusy, setPinBusy] = useState(false);
  const [localPinned, setLocalPinned] = useState<readonly string[] | null>(null);
  const [now, setNow] = useState(() => Date.now());
  const rootRef = useRef<HTMLDivElement>(null);
  const menuRef = useRef<HTMLDivElement>(null);

  const settingsPinned = settings.usagePinned ?? [];
  const settingsPinnedSig = settingsPinned.join("\n");
  useEffect(() => {
    setLocalPinned(null);
    // 仅当设置侧的 pinned 变化时丢弃本地兜底（无 Provider 时 update 为 noop，不会变化）。
  }, [settingsPinnedSig]);

  // 倒计时以当前时间为准：每次拿到新数据或每 60 秒刷新 now，resetPassed 据此重算。
  useEffect(() => {
    setNow(Date.now());
  }, [data, profiles, apiPool]);
  useEffect(() => {
    const timer = setInterval(() => setNow(Date.now()), 60_000);
    return () => clearInterval(timer);
  }, []);

  const rows = useMemo(() => (showUsage && isLocalMachine ? buildUsageRows(profiles, apiPool, { vendorLabels }) : []), [showUsage, isLocalMachine, profiles, apiPool, vendorLabels]);
  const pinnedRows = useMemo(() => resolvePinnedRows(rows, localPinned ?? settingsPinned), [rows, localPinned, settingsPinnedSig]); // eslint-disable-line react-hooks/exhaustive-deps

  const closeMenu = () => setOpenIndex(null);

  useEffect(() => {
    if (openIndex === null) return;
    const onPointerDown = (event: PointerEvent) => {
      const root = rootRef.current;
      if (root && !root.contains(event.target as Node | null)) setOpenIndex(null);
    };
    const onKeyDown = (event: KeyboardEvent) => {
      if (event.key === "Escape") setOpenIndex(null);
    };
    document.addEventListener("pointerdown", onPointerDown, true);
    document.addEventListener("keydown", onKeyDown, true);
    return () => {
      document.removeEventListener("pointerdown", onPointerDown, true);
      document.removeEventListener("keydown", onKeyDown, true);
    };
  }, [openIndex !== null]);

  if (!showUsage || !isLocalMachine) return null;

  const busy = pinBusy || refreshing || props.watching === true;

  const refreshPinned = async () => {
    if (busy) return;
    const targets: Array<{ kind: "auth" | "api"; id: string }> = [];
    const seen = new Set<string>();
    for (const row of pinnedRows) {
      const key = `${row.kind}:${row.id}`;
      if (seen.has(key)) continue;
      seen.add(key);
      targets.push({ kind: row.kind, id: row.id });
    }
    if (targets.length === 0) return;
    setPinBusy(true);
    try {
      await refreshItems(targets);
    } finally {
      setPinBusy(false);
    }
  };

  const choose = (chosen: UsageRow) => {
    if (openIndex === null) return;
    const currentKeys = pinnedRows.map((r) => r.key);
    const next = swapPinnedKeys(currentKeys, openIndex, chosen.key);
    setLocalPinned(next);
    update({ usagePinned: next });
    setOpenIndex(null);
  };

  const menuItem = (row: UsageRow) => {
    const at = pinnedRows.findIndex((r) => r.key === row.key);
    const title = row.kind === "auth" ? `${row.agent} · ${row.name}${row.groupLabel ? ` · ${row.groupLabel}` : ""}` : `${row.provider} · ${row.name}`;
    return (
      <button
        key={row.key}
        type="button"
        className={`ch-usage-menu-item${at === openIndex && openIndex !== null ? " is-on" : ""}`}
        data-usage-menu-item={row.key}
        title={title}
        onClick={() => choose(row)}
      >
        <span className="ch-usage-at" title={at >= 0 ? t("usage.shownInSlot", { n: at + 1 }) : undefined}>
          {at >= 0 ? at + 1 : ""}
        </span>
        <span className="ch-usage-menu-icon">
          {row.kind === "auth" ? (
            <AgentMark agent={agentMarkId(canonicalAgent(row.agent))} size={14} />
          ) : (
            <VendorBadge vendorId={row.vendorId || row.provider} label={row.provider} size="sm" />
          )}
        </span>
        <em>{row.groupLabel ? `${row.name} · ${row.groupLabel}` : row.name}</em>
        <small>
          {row.windows.map((w, idx) => (
            <span key={`${w.bucket}|${w.group ?? ""}|${idx}`} className={isBalanceWindow(w) ? (balanceToneClass(w).trim() || undefined) : (w.isLow && !isWindowResetPassed(w, now) ? "is-low" : undefined)} data-balance-tone={isBalanceWindow(w) ? balanceColorTone(w) : undefined}>
              {windowBucketLabel(w)} {resolveBalanceText(w) ?? formatWindowCell(w, count, now, t).split(" ")[0]}
              {idx < row.windows.length - 1 ? " " : ""}
            </span>
          ))}
        </small>
      </button>
    );
  };

  const authMenuRows = rows.filter((r) => r.kind === "auth");
  const apiMenuRows = rows.filter((r) => r.kind === "api");
  const openRow = openIndex !== null ? pinnedRows[openIndex] : undefined;

  return (
    <div
      className="ch-usage-home"
      data-ch-usage-bar="1"
      ref={rootRef}
      onKeyDown={(e) => {
        if (e.key === "Escape") closeMenu();
      }}
    >
      <div className="ch-usage-home-main">
        <div className="ch-usage-tools">
        <button
          type="button"
          className="ch-usage-tool-btn"
          data-usage-action="refresh-pinned"
          aria-label={t("usage.refreshTheseThree")}
          title={t("usage.refreshTheseThree")}
          disabled={busy}
          onClick={() => void refreshPinned()}
        >
          <span className="ch-usage-rf-icon" aria-hidden="true">
            <RefreshCw size={22} strokeWidth={1.7} className={pinBusy ? "ch-usage-spin" : undefined} />
          </span>
        </button>
        <button
          type="button"
          className="ch-usage-tool-btn"
          data-usage-action="refresh-all"
          aria-label={t("usage.refreshAll")}
          title={t("usage.refreshAll")}
          disabled={busy}
          onClick={() => void refreshAll()}
        >
          <span className="ch-usage-rf-icon" aria-hidden="true">
            <RefreshCw size={22} strokeWidth={1.7} className={refreshing ? "ch-usage-spin" : undefined} />
            <span className="ch-usage-rf-word">all</span>
          </span>
        </button>
        {props.onOpenSettings && (
          <button
            type="button"
            className="ch-usage-tool-btn"
            data-usage-action="open-settings"
            aria-label={t("usage.settings")}
            title={t("usage.settings")}
            onClick={props.onOpenSettings}
          >
            <Settings size={22} strokeWidth={1.7} aria-hidden="true" />
          </button>
        )}
      </div>

      <div className={`ch-usage-rows${busy ? " is-busy" : ""}`}>
        {pinnedRows.length === 0 && error ? (
          <div className="ch-usage-load-error" role="alert" data-usage-load-error="1" title={error}>
            <span>{t("usage.loadFailed")}</span>
            <span aria-hidden="true">·</span>
            <button
              type="button"
              className="ch-usage-retry-btn"
              data-usage-action="retry-load"
              disabled={busy}
              onClick={() => void refreshAll()}
            >
              {t("usage.retry")}
            </button>
          </div>
        ) : null}
        {pinnedRows.map((row, i) => {
          const pair = homeWindowPair(row.windows);
          const owner = row.kind === "auth" ? row.agent : row.provider;
          const titleParts = [`${owner} · ${row.name}${row.groupLabel ? ` · ${row.groupLabel}` : ""}`];
          if (row.staleError) {
            const bits = [
              quotaStatusLabel("stale", t),
              row.quota?.error ?? null,
              row.quota?.updatedAt ? formatLocalTime(row.quota.updatedAt) : null,
            ].filter(Boolean);
            if (bits.length > 0) titleParts.push(bits.join(" · "));
          }
          return (
            <button
              key={row.key}
              type="button"
              className={`ch-usage-rowline${row.isLow ? " is-low" : ""}${row.staleError ? " is-stale" : ""}`}
              data-usage-pinned-row={row.key}
              data-pinned-index={i}
              data-usage-kind={row.kind}
              aria-expanded={openIndex === i}
              aria-haspopup="dialog"
              title={titleParts.join(" · ")}
              onClick={() => setOpenIndex((cur) => (cur === i ? null : i))}
            >
              <RowIcon row={row} copyIndex={row.kind === "auth" ? row.copyIndex : null} />
              <WindowCell win={pair[0]} count={count} now={now} t={t} />
              <WindowCell win={pair[1]} count={count} now={now} t={t} hideWhenEmpty={isBalanceWindow(pair[0]) || pair[0]?.bucket === "other"} />
            </button>
          );
        })}
        </div>
      </div>

      {manualError ? (
        <div className="ch-usage-alert" role="alert">
          {t("usage.refreshFailed", { err: manualError })}
        </div>
      ) : null}

      {openIndex !== null && openRow && (
        <div
          className="ch-usage-menu"
          role="dialog"
          aria-label={t("usage.chooseEntry")}
          data-usage-menu="1"
          ref={menuRef}
          onKeyDown={(e) => {
            if (e.key !== "ArrowDown" && e.key !== "ArrowUp") return;
            const items = [...(menuRef.current?.querySelectorAll<HTMLButtonElement>("[data-usage-menu-item]") ?? [])];
            const current = document.activeElement;
            const idx = items.indexOf(current as HTMLButtonElement);
            const nextItem = items[idx + (e.key === "ArrowDown" ? 1 : -1)];
            if (nextItem) {
              e.preventDefault();
              nextItem.focus();
            }
          }}
        >
          {authMenuRows.length > 0 && (
            <>
              <h4 className="ch-usage-menu-title">{t("usage.authAccounts")}</h4>
              {authMenuRows.map(menuItem)}
            </>
          )}
          {apiMenuRows.length > 0 && (
            <>
              <h4 className="ch-usage-menu-title">{t("usage.thirdPartyApi")}</h4>
              {apiMenuRows.map(menuItem)}
            </>
          )}
        </div>
      )}
    </div>
  );
}
