import { useEffect, useState } from "react";

import { useT } from "../../lib/i18n.ts";
import { alertKeyOf, useCodingHubStatus } from "../status/context.tsx";
import { useSeatAutoFollow } from "../status/seatFollow.ts";
import type { ActiveRotateEntry } from "../status/types.ts";

/** 窗格的最小结构（真实 HerdrPane 字段 + 兼容简化夹具字段）。 */
export interface SidebarStatusPaneLike {
  pane_id?: string;
  id?: string;
  terminal_id?: string;
  term?: string;
  hcTerm?: string;
  name?: string;
  label?: string | null;
  title?: string | null;
  terminal_title?: string | null;
  terminal_title_stripped?: string | null;
  cwd?: string | null;
  state?: string | null;
  status?: string | null;
  exited?: boolean;
  offline?: boolean;
  alive?: boolean;
  agent_status?: string | null;
}

export interface SidebarStatusMachineLike {
  id?: string;
  snapshot?: { panes?: readonly SidebarStatusPaneLike[] | null } | null;
  panes?: readonly SidebarStatusPaneLike[];
}

export interface CodingHubSidebarStatusProps {
  /** 本地窗格所在机器列表；组件只按 address/hcTerm 精确匹配在其中找窗格。 */
  machines?: readonly SidebarStatusMachineLike[];
  /** 找到窗格后回调（App 侧 selectTarget("local", paneId) 并收起抽屉）。 */
  onFocusRotateTarget?: (paneId: string) => void;
  selectedMachineId?: string;
  selectedPaneId?: string | null;
  autoSelected?: boolean;
}

/** 多会话同时新生时的优先级：rotating_blocked 优先，其次第一个。 */
export function pickRotateTarget(
  activeRotates: readonly ActiveRotateEntry[],
): ActiveRotateEntry | null {
  return (
    activeRotates.find((a) => a.lifecycle === "rotating_blocked") ??
    activeRotates[0] ??
    null
  );
}

function paneIdOf(pane: SidebarStatusPaneLike): string | null {
  return pane.pane_id || pane.id || pane.terminal_id || pane.term || null;
}

function paneIdentifiers(pane: SidebarStatusPaneLike): string[] {
  // I-314：只比对窗格编号，绝不比对 label/name（同名 leader 跨项目会误跳）。
  return [
    pane.pane_id,
    pane.id,
    pane.terminal_id,
    pane.term,
  ].filter((v): v is string => Boolean(v));
}

/**
 * 在本地窗格中定位新生条目对应的窗格，返回其 pane_id（无则 null）。
 * C645-3 + I-314：只按窗格编号精确命中，找不到返回 null——
 * 绝不按 role/label/name 回落到别的项目的同名角色会话。
 * entry.address 为后端给的真实窗格地址（解析不出时为 null）：
 * null 直接未找到；非空仅按 address 匹配；undefined（旧后端未给该字段）才回落 hcTerm 比对窗格编号。
 */
export function findPaneIdForRotate(
  machines: readonly SidebarStatusMachineLike[] | undefined,
  entry: ActiveRotateEntry,
): string | null {
  if (!machines || machines.length === 0) return null;
  const local = machines.find((m) => m.id === "local");
  const machinePool = local ? [local] : machines;
  const panes: SidebarStatusPaneLike[] = [];
  for (const machine of machinePool) {
    const list = machine.snapshot?.panes ?? machine.panes ?? [];
    for (const pane of list) panes.push(pane);
  }
  if (panes.length === 0) return null;

  if ((entry.address as unknown) === null) return null;
  const identifiers: string[] = [];
  if (typeof entry.address === "string" && entry.address !== "") {
    identifiers.push(entry.address);
  } else if (entry.address === undefined && entry.hcTerm) {
    identifiers.push(entry.hcTerm);
  }
  for (const identifier of identifiers) {
    const hit = panes.find((pane) => paneIdentifiers(pane).includes(identifier));
    const paneId = hit ? paneIdOf(hit) : null;
    if (paneId) return paneId;
  }

  return null;
}

export function CodingHubSidebarStatus(props: CodingHubSidebarStatusProps) {
  const { machines, onFocusRotateTarget, selectedMachineId, selectedPaneId, autoSelected } = props ?? {};
  const t = useT();
  const { activeRotates, alerts, dismissAlert, dismissedAlertKeys } =
    useCodingHubStatus();
  const [showNotFound, setShowNotFound] = useState(false);
  useSeatAutoFollow({ machines, activeRotates, selectedMachineId, selectedPaneId, autoSelected, onFocusRotateTarget });

  // C645-3：「未找到」提示随当前目标变化自动清除：目标标识
  // （address/hcTerm/role/lifecycle）变化、或 activeRotates 清空（目标变 null）时立即清零。
  // 用序列化字符串作依赖：轮询返回同值新对象时字符串相等，不会误清刚触发的提示。
  const rotateTarget = pickRotateTarget(activeRotates);
  const rotateTargetKey = rotateTarget
    ? [
        rotateTarget.address ?? "",
        rotateTarget.hcTerm ?? "",
        rotateTarget.role ?? "",
        rotateTarget.lifecycle ?? "",
      ].join("\u001f")
    : "";
  useEffect(() => {
    setShowNotFound(false);
  }, [rotateTargetKey]);

  const visibleAlerts = alerts
    .map((item, idx) => ({ item, key: alertKeyOf(item, idx) }))
    .filter(({ key }) => !dismissedAlertKeys.has(key));

  const firstRotate = activeRotates[0] ?? null;
  const hasBlocked = activeRotates.some(
    (a) => a.lifecycle === "rotating_blocked",
  );

  const focusRotateTarget = () => {
    const target = pickRotateTarget(activeRotates);
    if (!target) return;
    const paneId = findPaneIdForRotate(machines, target);
    if (paneId && onFocusRotateTarget) {
      setShowNotFound(false);
      onFocusRotateTarget(paneId);
      return;
    }
    // 找不到对应窗格（或未接回调）时只内联提示，不打开外站、不跳转、不报错。
    setShowNotFound(true);
  };

  if (!firstRotate && visibleAlerts.length === 0) return null;

  return (
    <>
      {firstRotate ? (
        <div className="ch-sidebar-status" data-ch-sidebar-status="1">
          <button
            type="button"
            className={`ch-sidebar-rotate-badge${
              hasBlocked ? " rotating_blocked" : " rotating"
            }`}
            title={t("status.rotate.focusTitle")}
            onClick={focusRotateTarget}
          >
            {activeRotates.length === 1 && firstRotate.lifecycle === "rotating_blocked"
              ? t("status.rotate.badgeBlocked", {
                  role: firstRotate.role || "?",
                })
              : activeRotates.length === 1
                ? t("status.rotate.badgeRunning", {
                    role: firstRotate.role || "?",
                    phase: firstRotate.phase || "?",
                  })
                : t("status.rotate.badgeMulti", {
                    count: activeRotates.length,
                    target: `${firstRotate.project || ""}/${firstRotate.role || ""}`,
                  })}
          </button>
          {showNotFound ? (
            <span role="status" data-ch-sidebar-rotate-not-found="1">
              {t("status.rotate.notFound")}
            </span>
          ) : null}
        </div>
      ) : null}

      {visibleAlerts.length > 0 ? (
        <div className="ch-alerts-banner" role="alert" data-ch-alerts-banner="1">
          {visibleAlerts.map(({ item, key }) => {
            const label = [
              item.project || item.dir || "",
              item.role || "",
              item.event || "",
              item.detail || item.message || "",
            ]
              .filter(Boolean)
              .join(" · ");
            return (
              <div key={key} className="ch-alert-row">
                <span>
                  ⚠ {t("status.alerts.title")}: {label}
                </span>
                <button
                  type="button"
                  className="ch-alert-close"
                  aria-label={t("status.alerts.dismiss")}
                  title={t("status.alerts.dismiss")}
                  onClick={() => dismissAlert(key)}
                >
                  ×
                </button>
              </div>
            );
          })}
        </div>
      ) : null}
    </>
  );
}
