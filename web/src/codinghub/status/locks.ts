import type {
  ActivePtyLockEntry,
  ActiveRotateEntry,
  LockedTermInfo,
  MailPaneState,
} from "./types.ts";

/**
 * 21 input event types blocked in capture phase on locked panes
 * (1:1 equivalent to portal.html CH_PTY_LOCK_EVENTS).
 */
export const CH_PTY_LOCK_EVENTS = [
  "click",
  "pointerdown",
  "mousedown",
  "keydown",
  "keypress",
  "beforeinput",
  "input",
  "paste",
  "contextmenu",
  "auxclick",
  "dblclick",
  "pointerup",
  "mouseup",
  "keyup",
  "compositionstart",
  "compositionupdate",
  "compositionend",
  "drop",
  "dragstart",
  "touchstart",
  "touchend",
] as const;

export const OPTIMISTIC_LOCK_TTL_MS = 15_000;

export interface CollectLockedTermsInput {
  activeRotates: readonly ActiveRotateEntry[];
  activePtyLocks: readonly ActivePtyLockEntry[];
  optimisticLocks: Map<string, number>;
  activeMailState: Record<string, MailPaneState>;
  nowMs?: number;
}

/**
 * Pure lock-state aggregation matching portal.html collectLockedTerms():
 * rotating (excluding rotating_blocked) ∪ pty_lock ∪ unexpired optimistic lock ∪ mail phase === 'locked'.
 */
export function collectLockedTerms({
  activeRotates,
  activePtyLocks,
  optimisticLocks,
  activeMailState,
  nowMs = Date.now(),
}: CollectLockedTermsInput): Map<string, LockedTermInfo> {
  const map = new Map<string, LockedTermInfo>();

  for (const a of Array.isArray(activeRotates) ? activeRotates : []) {
    if (a?.lifecycle !== "rotating") continue;
    const term = a.address || a.hcTerm;
    if (!term || map.has(term)) continue;
    map.set(term, {
      reason: "rotating",
      message: "",
      project: a.project || "",
      role: a.role || "",
      engine: a.engine || "",
      phase: a.phase || "",
    });
  }

  for (const l of Array.isArray(activePtyLocks) ? activePtyLocks : []) {
    const term = l?.hcTerm || l?.address;
    if (!term || map.has(term)) continue;
    map.set(term, {
      reason: l.reason || "pty_lock",
      message: l.message || "",
      project: "",
      role: "",
      engine: "",
      phase: "",
    });
  }

  for (const [term, exp] of optimisticLocks) {
    if (exp <= nowMs) {
      optimisticLocks.delete(term);
      continue;
    }
    if (!map.has(term)) {
      map.set(term, {
        reason: "optimistic",
        message: "",
        project: "",
        role: "",
        engine: "",
        phase: "",
      });
    }
  }

  if (activeMailState && typeof activeMailState === "object") {
    for (const [term, st] of Object.entries(activeMailState)) {
      if (!term || !st || String(st.phase || "") !== "locked" || map.has(term)) continue;
      map.set(term, {
        reason: "mail",
        message: "",
        project: "",
        role: "",
        engine: "",
        phase: "locked",
      });
    }
  }

  return map;
}

export function isMailLock(info: LockedTermInfo | null | undefined): boolean {
  if (!info) return false;
  const reason = String(info.reason || "");
  return reason !== "rotating" && (reason === "mail" || reason.startsWith("mail:"));
}

export function shouldShowRotateFloatingBanner(
  active: boolean,
  rotateEntry: ActiveRotateEntry | null | undefined,
  lockInfo: LockedTermInfo | null | undefined,
): boolean {
  if (!active || !rotateEntry) return false;
  // Anti-ghosting (portal.html L1796-1803): hide floating banner when pane already has lock overlay,
  // except for rotating_blocked (which is unlocked so user can inspect/intervene).
  if (lockInfo && rotateEntry.lifecycle !== "rotating_blocked") return false;
  return true;
}
