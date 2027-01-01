import { useEffect, useRef, useState } from "react";
import type { PaneView } from "../../lib/actions.ts";
import { useT } from "../../lib/i18n.ts";
import { QuickKeysBar } from "../keys/QuickKeysBar.tsx";
import { cancelRotate, fetchWorkspaces } from "../sidebar/api.ts";
import { extractRotateRoleLabel, normalizeDirPath } from "../sidebar/logic.ts";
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

/** 键盘/输入类锁事件额外兼容以 document.activeElement 判定窗格归属。 */
const CH_PTY_LOCK_ACTIVE_ELEMENT_EVENTS = new Set<string>([
  "keydown",
  "keypress",
  "keyup",
  "beforeinput",
  "input",
  "paste",
  "compositionstart",
  "compositionupdate",
  "compositionend",
]);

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
  const { activeRotates, activeMailState, lockedTerms, refreshMailState, refreshRotates } =
    useCodingHubStatus();
  const markerRef = useRef<HTMLSpanElement | null>(null);
  const [rescuedNow, setRescuedNow] = useState(false);
  const [cancellingRotate, setCancellingRotate] = useState(false);
  const [cancelError, setCancelError] = useState<string | null>(null);

  const lockInfo = lockedTerms.get(paneId) ?? null;
  const mailLocked = isMailLock(lockInfo);
  const mailState = activeMailState[paneId];
  const paneRoleLabel = extractRotateRoleLabel({ labels });
  const paneDir = normalizeDirPath(labels?.["codinghub.dir"] || labels?.["codinghub.project_root"] || labels?.["ovis.workspace_dir"] || "");
  const paneProj = (labels?.["codinghub.project"] || labels?.["ovis.workspace"] || labels?.project || "").trim();
  const isSameProject = (rot: { dir?: string | null; project?: string | null }): boolean => {
    const rotDir = normalizeDirPath(rot.dir || "");
    const rotProj = (rot.project || "").trim();
    if (paneDir && rotDir) return paneDir === rotDir;
    return Boolean(paneProj && ((rotProj && rotProj === paneProj) || (rotDir && rotDir.split("/").filter(Boolean).pop() === paneProj)));
  };
  // C1680 #5: real address present -> match ONLY by address; absent -> hcTerm or same-project role fallback.
  const rotateMine =
    activeRotates.find((a) => {
      const addr = (a.address || "").trim();
      if (addr) return addr === paneId;
      const term = (a.hcTerm || "").trim();
      return (term && term === paneId) || (Boolean(paneRoleLabel) && a.role === paneRoleLabel && isSameProject(a));
    }) ?? null;
  const showRotateBanner = shouldShowRotateFloatingBanner(
    active,
    rotateMine,
    lockInfo,
  );

  const handleBannerCancelRotate = async () => {
    if (!rotateMine || cancellingRotate) return;
    const role = (rotateMine.role || paneRoleLabel || "").trim();
    if (!role) {
      setCancelError(t("session.error.cancelRotateFailed"));
      return;
    }
    setCancellingRotate(true);
    setCancelError(null);
    try {
      let workspaceId =
        typeof (rotateMine as { workspaceId?: unknown }).workspaceId === "string"
          ? ((rotateMine as { workspaceId?: string }).workspaceId ?? "").trim()
          : "";
      if (!workspaceId) {
        const wsRes = await fetchWorkspaces();
        if (!wsRes.ok) {
          setCancelError(wsRes.error || t("session.error.cancelRotateFailed"));
          return;
        }
        const list = wsRes.data?.workspaces ?? [];
        const rotDir = normalizeDirPath(rotateMine.dir || "");
        const rotProj = (rotateMine.project || "").trim();
        const hit = rotDir
          ? list.find((w) => normalizeDirPath(w.dir) === rotDir)
          : rotProj
            ? list.find((w) => w.name === rotProj)
            : undefined;
        workspaceId = hit?.id ?? "";
      }
      if (!workspaceId) {
        setCancelError(t("session.error.cancelRotateFailed"));
        return;
      }
      const res = await cancelRotate(workspaceId, role);
      if (!res.ok) {
        setCancelError(res.error || t("session.error.cancelRotateFailed"));
        return;
      }
      await refreshRotates();
    } finally {
      setCancellingRotate(false);
    }
  };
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
      const targetInside =
        ev.target instanceof Node && paneEl.contains(ev.target);
      const activeInside =
        CH_PTY_LOCK_ACTIVE_ELEMENT_EVENTS.has(ev.type) &&
        document.activeElement instanceof Node &&
        paneEl.contains(document.activeElement);
      if (!targetInside && !activeInside) return;
      ev.stopImmediatePropagation();
      ev.stopPropagation();
      ev.preventDefault();
    };
    for (const type of CH_PTY_LOCK_EVENTS) {
      document.addEventListener(type, guard, true);
    }
    return () => {
      for (const type of CH_PTY_LOCK_EVENTS) {
        document.removeEventListener(type, guard, true);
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
            {cancelError ? (
              <div className="rot-stage-err" role="alert">
                {cancelError}
              </div>
            ) : null}
          </div>
          {rotateMine.lifecycle === "rotating_blocked" ? (
            <button
              type="button"
              className="ch-rotate-cancel-btn"
              data-ch-rotate-cancel-btn="1"
              disabled={cancellingRotate}
              onClick={() => void handleBannerCancelRotate()}
            >
              {t("session.menu.cancelRotate")}
            </button>
          ) : null}
        </div>
      ) : null}

      {lockInfo ? (
        <div
          className="ch-pty-lock-overlay"
          data-ch-pty-lock-overlay="1"
          onContextMenu={(e) => {
            e.preventDefault();
            e.stopPropagation();
          }}
          onMouseDown={(e) => {
            e.preventDefault();
            e.stopPropagation();
          }}
          onPointerDown={(e) => {
            e.preventDefault();
            e.stopPropagation();
          }}
          onAuxClick={(e) => {
            e.preventDefault();
            e.stopPropagation();
          }}
        >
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
