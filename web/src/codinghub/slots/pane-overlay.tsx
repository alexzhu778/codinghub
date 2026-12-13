import { useEffect, useRef, useState } from "react";
import type { PaneView } from "../../lib/actions.ts";
import { useT } from "../../lib/i18n.ts";
import { QuickKeysBar } from "../keys/QuickKeysBar.tsx";
import { useCodingHubStatus } from "../status/context.tsx";
import {
  clearRescuedDraft,
  hasRescuedDraft,
  rescueTerminalDraftToComposer,
} from "../status/draftRescue.ts";
import {
  CH_PTY_LOCK_EVENTS,
  isMailLock,
  shouldShowRotateFloatingBanner,
} from "../status/locks.ts";
import { MailWidgets } from "../status/MailWidgets.tsx";

export function CodingHubPaneOverlay({
  paneId,
  view,
  active,
  hasFrameHead,
  labels,
}: {
  paneId: string;
  view: PaneView;
  active: boolean;
  hasFrameHead: boolean;
  labels?: Record<string, string> | null;
}) {
  const t = useT();
  const { activeRotates, activeMailState, lockedTerms, refreshMailState } =
    useCodingHubStatus();
  const markerRef = useRef<HTMLSpanElement | null>(null);
  const [rescuedNow, setRescuedNow] = useState(false);

  const lockInfo = lockedTerms.get(paneId) ?? null;
  const mailLocked = isMailLock(lockInfo);
  const mailState = activeMailState[paneId];
  const rotateMine =
    activeRotates.find((a) => (a.address || a.hcTerm) === paneId) ?? null;
  const showRotateBanner = shouldShowRotateFloatingBanner(
    active,
    rotateMine,
    lockInfo,
  );
  // 阶段 134 S1b（I-271）：带 kind=subcli 标签的任务窗格只读——顶部横幅提示并复用锁事件拦截器。
  const isSubcliReadOnly = labels?.kind === "subcli";
  const subcliJobId =
    typeof labels?.job === "string" ? labels.job.trim() : "";

  // Sync data-ch-pty-locked attribute, blur focus, capture-phase 21-event blocker, and non-mail draft rescue.
  // 阶段 134 S1b：subcli 只读窗格同样启用该拦截器（data-ch-subcli-readonly），但不走草稿救援。
  useEffect(() => {
    const paneEl = markerRef.current?.closest?.(
      "[data-layout-pane]",
    ) as HTMLElement | null;

    if (isSubcliReadOnly) {
      paneEl?.setAttribute("data-ch-subcli-readonly", "1");
    } else if (paneEl?.hasAttribute("data-ch-subcli-readonly")) {
      paneEl.removeAttribute("data-ch-subcli-readonly");
    }

    if (!lockInfo && !isSubcliReadOnly) {
      if (paneEl?.hasAttribute("data-ch-pty-locked")) {
        paneEl.removeAttribute("data-ch-pty-locked");
      }
      clearRescuedDraft(paneId);
      setRescuedNow(false);
      return;
    }

    if (lockInfo && !mailLocked) {
      const rescued = rescueTerminalDraftToComposer(paneId);
      if (rescued) setRescuedNow(true);
    }

    if (!paneEl) return;

    if (lockInfo) {
      paneEl.setAttribute("data-ch-pty-locked", "1");
    }
    try {
      if (
        typeof document !== "undefined" &&
        document.activeElement instanceof HTMLElement &&
        paneEl.contains(document.activeElement)
      ) {
        document.activeElement.blur();
      }
    } catch {
      // ignore
    }

    const guard = (ev: Event) => {
      ev.stopPropagation();
      ev.preventDefault();
    };
    for (const type of CH_PTY_LOCK_EVENTS) {
      paneEl.addEventListener(type, guard, true);
    }
    return () => {
      for (const type of CH_PTY_LOCK_EVENTS) {
        paneEl.removeEventListener(type, guard, true);
      }
      if (isSubcliReadOnly && paneEl.hasAttribute("data-ch-subcli-readonly")) {
        paneEl.removeAttribute("data-ch-subcli-readonly");
      }
    };
  }, [paneId, lockInfo, mailLocked, isSubcliReadOnly]);

  const isRotateLock = lockInfo?.reason === "rotating";
  const rescuedHint = !mailLocked && (rescuedNow || hasRescuedDraft(paneId));
  const metaParts = lockInfo
    ? [lockInfo.project, lockInfo.role, lockInfo.engine, lockInfo.phase]
        .filter(Boolean)
        .join(" · ")
    : "";

  return (
    <>
      <span ref={markerRef} style={{ display: "none" }} aria-hidden="true" />

      {isSubcliReadOnly ? (
        <div
          className="ch-subcli-readonly-banner"
          data-ch-subcli-readonly-banner="1"
        >
          {subcliJobId
            ? t("subcli.readonly.bannerWithJob", { job: subcliJobId })
            : t("subcli.readonly.banner")}
        </div>
      ) : null}

      {!hasFrameHead && view === "terminal" ? (
        <QuickKeysBar
          paneId={paneId}
          view={view}
          locked={Boolean(lockInfo) || isSubcliReadOnly}
          compact
        />
      ) : null}

      {showRotateBanner && rotateMine ? (
        <div
          className={`ch-rotate-stage-overlay${
            rotateMine.lifecycle === "rotating_blocked"
              ? " rotating_blocked"
              : " rotating"
          }`}
          data-ch-rotate-banner="1"
        >
          <span className="rot-stage-icon">
            {rotateMine.lifecycle === "rotating_blocked" ? "⚠" : "🔄"}
          </span>
          <div>
            <div className="rot-stage-main">
              {rotateMine.lifecycle === "rotating_blocked"
                ? t("status.rotate.bannerBlocked")
                : t("status.rotate.bannerRunning")}
            </div>
            <div className="rot-stage-sub">
              {[
                rotateMine.project,
                rotateMine.role,
                rotateMine.engine || "?",
                rotateMine.phase || "?",
              ]
                .filter(Boolean)
                .join(" · ")}
            </div>
          </div>
        </div>
      ) : null}

      {lockInfo ? (
        <div className="ch-pty-lock-overlay" data-ch-pty-lock-overlay="1">
          <div className="ch-pty-card">
            <div className="ch-pty-icon">
              {isRotateLock ? "🔄" : mailLocked ? "✉️" : "🔒"}
            </div>
            <div className="ch-pty-main">
              {isRotateLock
                ? t("status.lock.rotatingMain")
                : mailLocked
                  ? t("status.lock.mailMain")
                  : lockInfo.message || t("status.lock.defaultMain")}
            </div>
            <div className="ch-pty-sub">
              {mailLocked
                ? t("status.lock.mailSub")
                : rescuedHint
                  ? t("status.lock.rescuedSub")
                  : t("status.lock.defaultSub")}
            </div>
            <div className="ch-pty-hint">
              {mailLocked
                ? t("status.lock.mailHint")
                : t("status.lock.defaultHint")}
            </div>
            {metaParts ? <div className="ch-pty-meta">{metaParts}</div> : null}
          </div>
        </div>
      ) : null}

      <MailWidgets
        paneId={paneId}
        mailState={mailState}
        onRefresh={() => void refreshMailState()}
      />
    </>
  );
}
