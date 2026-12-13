import { inputRowState, readsInputRow, screenFromAnsi, type InputRowState } from "../../shared/input-row.ts";
import { fetchPaneVisibleAnsi } from "./api.ts";
export { CLEAR_JOINER_HISTORY, isTruncatedJoinReplay } from "./inputRow.ts";

/** Maximum time to wait for GET /api/pane/read before falling back to existing guard. */
export const READ_VERIFY_TIMEOUT_MS = 1_500;

/** Cooldown between program-driven redraw nudges on the same pane (prevents client ping-pong). */
export const REDRAW_NUDGE_COOLDOWN_MS = 15_000;

/** Suppress nudge right after an external pane-geometry change (another client already resized). */
export const EXTERNAL_RESIZE_SUPPRESS_MS = 3_000;

/** How long to hold the 1-row nudge before restoring the original geometry. */
export const REDRAW_NUDGE_RESTORE_MS = 120;

/** How long after restoring geometry to verify local screen against authoritative herdr screen. */
export const REDRAW_VERIFY_DELAY_MS = 250;

/** Maximum redraw nudge attempts per desync episode when ground-truth verification still disagrees. */
export const MAX_REDRAW_VERIFY_ATTEMPTS = 2;

export type VisibleAnsiReader = (paneId: string, machineId: string, signal: AbortSignal) => Promise<{ text: string }>;

/**
 * Compares local VT visible rows against herdr's authoritative ANSI visible screen (`pane/read`).
 * Trims trailing whitespace per row and ignores trailing blank lines; returns true iff both
 * have the same non-empty content row-by-row (so a blank/missing base screen never matches).
 */
export function screensMatchAuthoritative(localRows: readonly string[], realAnsi: string): boolean {
  const realRows = screenFromAnsi(realAnsi).rows.map((r) => r.text.trimEnd());
  const localTrimmed = localRows.map((r) => r.trimEnd());
  const trimTrailingBlank = (rows: string[]): string[] => {
    let end = rows.length;
    while (end > 0 && rows[end - 1] === "") end--;
    return rows.slice(0, end);
  };
  const a = trimTrailingBlank(localTrimmed);
  const b = trimTrailingBlank(realRows);
  if (a.length !== b.length) return false;
  if (b.length === 0) return false;
  for (let i = 0; i < b.length; i++) {
    if (a[i] !== b[i]) return false;
  }
  return true;
}

/**
 * Verifies the authoritative input-row state from herdr via GET /api/pane/read (visible + ansi),
 * strictly read-only (never written to the local terminal). Returns null on unsupported agent,
 * network/API failure, or timeout (> timeoutMs).
 */
export async function verifyRealInputRow(options: {
  paneId: string;
  agent: string | null | undefined;
  machineId?: string;
  timeoutMs?: number;
  readVisibleAnsi?: VisibleAnsiReader;
}): Promise<InputRowState | null> {
  const { paneId, agent, machineId = "local", timeoutMs = READ_VERIFY_TIMEOUT_MS, readVisibleAnsi = fetchPaneVisibleAnsi } = options;
  if (!paneId || !readsInputRow(agent)) return null;
  const controller = new AbortController();
  const timer = setTimeout(() => controller.abort(), timeoutMs);
  try {
    const read = await readVisibleAnsi(paneId, machineId, controller.signal);
    if (!read || typeof read.text !== "string") return null;
    return inputRowState(agent, screenFromAnsi(read.text));
  } catch {
    return null;
  } finally {
    clearTimeout(timer);
  }
}

export type StillOpenVerifyOutcome = "allow" | "block" | "draft" | "abort" | "working";

/**
 * Shared S1 pre-send verification used by every send entry point guarded by `stillOpenRef`:
 * 1. If local `inputRowNow()` is already `ready`, clears `stillOpen` and allows immediately.
 * 2. Otherwise reads herdr's authoritative visible ANSI screen (read-only, 1.5s timeout):
 *    - `ready` -> clears `stillOpen`, triggers program-driven redraw nudge, returns `allow`
 *    - `draft` -> clears `stillOpen`, returns `draft` (caller preserves existing input_draft refusal)
 *    - `gone`/`covered`/`unknown`/error/timeout -> returns `block`
 *    - pane switched / disconnected during wait -> returns `abort`
 *    - agent turned working during wait -> returns `working`
 */
export async function verifyStillOpenBeforeSend(options: {
  pane: string;
  agent: string | null | undefined;
  machineId: string;
  inputRowNow: () => InputRowState | null;
  clearStillOpen: () => void;
  nudgeRedraw?: (reason: "desync_verified") => void;
  isStillValid: () => boolean;
  isWorkingNow: () => boolean;
  readVisibleAnsi?: VisibleAnsiReader;
  timeoutMs?: number;
}): Promise<StillOpenVerifyOutcome> {
  if (options.inputRowNow() === "ready") {
    options.clearStillOpen();
    return "allow";
  }
  const real = await verifyRealInputRow({
    paneId: options.pane,
    agent: options.agent,
    machineId: options.machineId,
    timeoutMs: options.timeoutMs,
    readVisibleAnsi: options.readVisibleAnsi,
  });
  if (!options.isStillValid()) return "abort";
  if (options.isWorkingNow()) return "working";
  if (real === "ready") {
    options.clearStillOpen();
    options.nudgeRedraw?.("desync_verified");
    return "allow";
  }
  if (real === "draft") {
    options.clearStillOpen();
    return "draft";
  }
  return "block";
}

export interface RedrawNudgeHooks {
  getPane: () => string | null;
  getGrid: () => { cols: number; rows: number } | null;
  isConnected?: () => boolean;
  isWorking?: () => boolean;
  isBaseMissing?: () => boolean;
  canNudge: () => boolean;
  holdsSize: (paneId: string) => boolean;
  sendResize: (paneId: string, cols: number, rows: number) => void;
  releaseSize: (paneId: string) => void;
  /** Optional post-restore ground-truth verification against herdr's visible screen. */
  verifyRestored?: (paneId: string) => Promise<boolean>;
  /** Called once `verifyRestored` confirms the local screen matches herdr (clears `baseMissing`). */
  onBaseRestored?: (paneId: string) => void;
  now?: () => number;
  setTimer?: (fn: () => void, ms: number) => ReturnType<typeof setTimeout>;
  clearTimer?: (id: ReturnType<typeof setTimeout>) => void;
  cooldownMs?: number;
  externalSuppressMs?: number;
  restoreMs?: number;
  verifyDelayMs?: number;
}

/**
 * Triggers a program-driven full-screen redraw via a brief 1-row resize nudge (`rows - 1` -> `rows`)
 * when a truncated replay or S1 desync is detected.
 *
 * Safety invariants (T607 C709-reply-2):
 * 1. Cancel / pane-switch / reattach during the 120ms nudge window ALWAYS restores `origRows` on
 *    the original pane (if still connected) and releases size ownership if we did not hold it;
 *    an external `pane-geometry` cancellation does NOT overwrite the other client's size and only
 *    releases size ownership.
 * 2. When blocked by `working`, cooldown, or external-resize suppression, records a deferred retry
 *    that fires when the agent becomes idle (`onIdle`) or the suppression/cooldown expires (and is
 *    cancelled immediately if `baseMissing` has already cleared).
 * 3. After restoring geometry, verifies the local screen row-by-row against herdr's authoritative
 *    screen (`verifyRestored`); only clears `baseMissing` on match, retrying up to max 2 attempts.
 */
export class RedrawNudgeController {
  private lastNudgeAt = new Map<string, number>();
  private lastExternalResizeAt = new Map<string, number>();
  private verifyAttempts = new Map<string, number>();
  private verifyTimer: ReturnType<typeof setTimeout> | null = null;
  private verifySeq = 0;
  private deferred = new Map<string, { reason: "truncated_replay" | "desync_verified"; timer: ReturnType<typeof setTimeout> | null }>();
  private pending: {
    paneId: string;
    cols: number;
    origRows: number;
    nudgedRows: number;
    hadSizeOwnership: boolean;
    reason: "truncated_replay" | "desync_verified";
    timer: ReturnType<typeof setTimeout>;
  } | null = null;

  constructor(private readonly hooks: RedrawNudgeHooks) {}

  private now(): number { return this.hooks.now ? this.hooks.now() : Date.now(); }
  private isConnected(): boolean { return this.hooks.isConnected ? this.hooks.isConnected() : true; }
  private setTimer(fn: () => void, ms: number): ReturnType<typeof setTimeout> {
    return this.hooks.setTimer ? this.hooks.setTimer(fn, ms) : setTimeout(fn, ms);
  }
  private clearTimer(id: ReturnType<typeof setTimeout>): void {
    if (this.hooks.clearTimer) this.hooks.clearTimer(id);
    else clearTimeout(id);
  }

  private clearVerifyTimer(): void {
    this.verifySeq++;
    if (this.verifyTimer !== null) {
      this.clearTimer(this.verifyTimer);
      this.verifyTimer = null;
    }
  }

  /** Clear any deferred retry for `paneId` (e.g. once `baseMissing` has cleared). */
  clearDeferred(paneId?: string): void {
    if (paneId === undefined) {
      for (const entry of this.deferred.values()) {
        if (entry.timer !== null) this.clearTimer(entry.timer);
      }
      this.deferred.clear();
      return;
    }
    const entry = this.deferred.get(paneId);
    if (!entry) return;
    if (entry.timer !== null) this.clearTimer(entry.timer);
    this.deferred.delete(paneId);
  }

  private scheduleDeferred(paneId: string, reason: "truncated_replay" | "desync_verified", delayMs: number | null): void {
    this.clearDeferred(paneId);
    let timer: ReturnType<typeof setTimeout> | null = null;
    if (delayMs !== null) {
      timer = this.setTimer(() => {
        const cur = this.deferred.get(paneId);
        if (!cur || cur.timer !== timer) return;
        this.deferred.delete(paneId);
        if (this.hooks.getPane() !== paneId) return;
        if (this.hooks.isBaseMissing && !this.hooks.isBaseMissing()) return;
        this.trigger(cur.reason);
      }, Math.max(1, delayMs));
    }
    this.deferred.set(paneId, { reason, timer });
  }

  /** Record a pane-geometry frame; ignores our own in-flight nudge geometry. */
  noteGeometry(paneId: string, cols: number, rows: number): void {
    if (this.pending && this.pending.paneId === paneId
      && this.pending.cols === cols && (rows === this.pending.nudgedRows || rows === this.pending.origRows)) {
      return;
    }
    this.lastExternalResizeAt.set(paneId, this.now());
    // Another client resized this pane: do NOT overwrite their size, only release size ownership if we took it.
    if (this.pending && this.pending.paneId === paneId) this.cancel({ restoreGeometry: false });
  }

  /** Called when `agentStatus` leaves `"working"` so a deferred nudge can run immediately. */
  onIdle(paneId: string | null): void {
    if (!paneId) return;
    const entry = this.deferred.get(paneId);
    if (!entry) return;
    if (this.hooks.isBaseMissing && !this.hooks.isBaseMissing()) {
      this.clearDeferred(paneId);
      return;
    }
    if (entry.timer === null) {
      this.deferred.delete(paneId);
      this.trigger(entry.reason);
    }
  }

  /**
   * Cancel any in-flight nudge restore timer.
   * - `restoreGeometry: true` (default, e.g. pane switch / reattach / release / dispose):
   *   if still connected, immediately restores `origRows` on the ORIGINAL pane and releases size ownership if borrowed.
   * - `restoreGeometry: false` (external client resized):
   *   does NOT overwrite the external size, only releases size ownership if borrowed.
   */
  cancel(options?: { restoreGeometry?: boolean; clearDeferred?: boolean }): void {
    const restoreGeometry = options?.restoreGeometry !== false;
    this.clearVerifyTimer();
    if (options?.clearDeferred) this.clearDeferred();
    if (!this.pending) return;
    const current = this.pending;
    this.pending = null;
    this.clearTimer(current.timer);
    if (this.isConnected()) {
      if (restoreGeometry) this.hooks.sendResize(current.paneId, current.cols, current.origRows);
      if (!current.hadSizeOwnership) this.hooks.releaseSize(current.paneId);
    }
  }

  /** Request a 1-row resize nudge. Returns true if a nudge was initiated right now. */
  trigger(reason: "truncated_replay" | "desync_verified", bypassCooldown = false): boolean {
    const paneId = this.hooks.getPane();
    if (!paneId || this.pending !== null) return false;
    if (!this.isConnected() || !this.hooks.canNudge()) return false;
    if (this.hooks.isWorking?.()) {
      this.scheduleDeferred(paneId, reason, null);
      return false;
    }
    const grid = this.hooks.getGrid();
    if (!grid || grid.cols < 2 || grid.rows <= 2) return false;
    const t = this.now();
    const cooldown = this.hooks.cooldownMs ?? REDRAW_NUDGE_COOLDOWN_MS;
    const lastNudge = this.lastNudgeAt.get(paneId);
    if (!bypassCooldown && lastNudge !== undefined && t - lastNudge < cooldown) {
      this.scheduleDeferred(paneId, reason, cooldown - (t - lastNudge));
      return false;
    }
    const suppress = this.hooks.externalSuppressMs ?? EXTERNAL_RESIZE_SUPPRESS_MS;
    const lastExt = this.lastExternalResizeAt.get(paneId);
    if (lastExt !== undefined && t - lastExt < suppress) {
      this.scheduleDeferred(paneId, reason, suppress - (t - lastExt));
      return false;
    }

    this.clearDeferred(paneId);
    this.clearVerifyTimer();
    if (!bypassCooldown) this.verifyAttempts.set(paneId, 0);
    const hadSizeOwnership = this.hooks.holdsSize(paneId);
    const nudgedRows = grid.rows - 1;
    this.lastNudgeAt.set(paneId, t);
    this.hooks.sendResize(paneId, grid.cols, nudgedRows);
    const timer = this.setTimer(() => {
      const current = this.pending;
      this.pending = null;
      if (!current) return;
      if (this.isConnected()) {
        this.hooks.sendResize(current.paneId, current.cols, current.origRows);
        if (!current.hadSizeOwnership) this.hooks.releaseSize(current.paneId);
      }
      if (this.hooks.verifyRestored && this.hooks.getPane() === current.paneId) {
        this.scheduleVerify(current.paneId, current.reason);
      }
    }, this.hooks.restoreMs ?? REDRAW_NUDGE_RESTORE_MS);
    this.pending = { paneId, cols: grid.cols, origRows: grid.rows, nudgedRows, hadSizeOwnership, reason, timer };
    return true;
  }

  private scheduleVerify(paneId: string, reason: "truncated_replay" | "desync_verified"): void {
    this.clearVerifyTimer();
    const seq = this.verifySeq;
    const verify = this.hooks.verifyRestored;
    if (!verify) return;
    this.verifyTimer = this.setTimer(() => {
      this.verifyTimer = null;
      if (seq !== this.verifySeq || this.hooks.getPane() !== paneId) return;
      const attempt = (this.verifyAttempts.get(paneId) ?? 0) + 1;
      this.verifyAttempts.set(paneId, attempt);
      void verify(paneId).then((matched) => {
        if (seq !== this.verifySeq || this.hooks.getPane() !== paneId) return;
        if (matched) {
          this.verifyAttempts.delete(paneId);
          this.clearDeferred(paneId);
          this.hooks.onBaseRestored?.(paneId);
          return;
        }
        if (attempt < MAX_REDRAW_VERIFY_ATTEMPTS) {
          this.trigger(reason, true);
        }
      }).catch(() => {});
    }, this.hooks.verifyDelayMs ?? REDRAW_VERIFY_DELAY_MS);
  }
}
