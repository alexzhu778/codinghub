import { looksLikeKey } from "../../shared/secret-prompt.ts";
import { paneStorageId } from "../../shared/machines.ts";
import { applyToDraft, draftIsEmpty, HELD_RECORD_VERSION, restoreDraft } from "./draft.ts";
import { sendInOrder } from "./sendInOrder.ts";

export const PROBE_INPUT_WAIT_MS = 3000;

export type ProbeTyped = {
  input: string;
  keys: string[] | null;
  chord: boolean;
  stop: boolean;
  secret: boolean;
  typedAt: number;
  arrowModeEpoch?: number | null;
  automatic?: boolean;
};

export interface ProbeSocket {
  readonly connected: boolean;
  inputLease(paneId: string): string;
  probingInput(paneId: string, typedAt?: number): number | null;
}

export interface ProbeStorage {
  getItem(key: string): string | null;
  setItem(key: string, value: string): void;
  removeItem(key: string): void;
}

export interface ProbeInputDeps {
  socket: ProbeSocket;
  storage: ProbeStorage;
  machineId: string;
  currentPane: () => string | null;
  isActive: () => boolean;
  isHeld: (pane: string) => boolean;
  secretNow: (pane: string) => boolean;
  send: (pane: string, typed: ProbeTyped) => boolean;
  retain: (pane: string, typed: ProbeTyped, secretNow: boolean) => void;
  lockHeld?: (pane: string) => void;
  now?: () => number;
  setTimeoutFn?: (fn: () => void, ms: number) => ReturnType<typeof setTimeout>;
  clearTimeoutFn?: (id: ReturnType<typeof setTimeout>) => void;
}

interface ProbeBuffer {
  pane: string;
  lease: string;
  linkUpAt: number;
  since: number;
  items: ProbeTyped[];
}

export function mergeDraftIntoStorage(storage: ProbeStorage, machineId: string, pane: string, items: readonly ProbeTyped[], nowMs = Date.now()): void {
  const key = `ovis:terminal-draft:${paneStorageId(machineId, pane)}`;
  let draft = restoreDraft(storage.getItem(key), nowMs);
  const before = draft;
  for (const item of items) {
    if (item.secret || item.chord || item.automatic || looksLikeKey(item.input)) continue;
    draft = applyToDraft(draft, item.input);
  }
  if (draft === before) return;
  try {
    if (draftIsEmpty(draft)) storage.removeItem(key);
    else storage.setItem(key, JSON.stringify({ ...draft, at: nowMs, v: HELD_RECORD_VERSION }));
  } catch {}
}

const isMouseOrAuto = (t: ProbeTyped): boolean => t.automatic === true || /^\x1b\[(<|M)/.test(t.input);

export function createProbeInput(deps: ProbeInputDeps) {
  const now = deps.now ?? (() => performance.now());
  const setTimer = deps.setTimeoutFn ?? ((fn, ms) => setTimeout(fn, ms));
  const clearTimer = deps.clearTimeoutFn ?? ((id) => clearTimeout(id));
  let buf: ProbeBuffer | null = null;
  let timer: ReturnType<typeof setTimeout> | null = null;

  const stopTimer = (): void => { if (timer !== null) clearTimer(timer); timer = null; };
  const armTimer = (since: number): void => { stopTimer(); timer = setTimer(() => { timer = null; fail(); }, Math.max(0, PROBE_INPUT_WAIT_MS - (now() - since))); };
  const take = (): ProbeBuffer | null => { const cur = buf; buf = null; stopTimer(); return cur; };
  const retainItems = (pane: string, items: readonly ProbeTyped[], secretNow: boolean): void => {
    if (secretNow) { for (const item of items) deps.retain(pane, item, true); return; }
    if (deps.currentPane() !== pane) { mergeDraftIntoStorage(deps.storage, deps.machineId, pane, items); return; }
    let locked = false;
    for (const item of items) {
      if (item.automatic === true) continue;
      deps.retain(pane, item, false);
      if (!locked && !item.secret && !item.chord && !draftIsEmpty(applyToDraft({ text: "", truncated: false, leftOut: false }, item.input))) { locked = true; deps.lockHeld?.(pane); }
    }
  };
  const fail = (): void => { const cur = take(); if (cur !== null) retainItems(cur.pane, cur.items, deps.secretNow(cur.pane)); };

  const enqueue = (pane: string, typed: ProbeTyped): boolean => {
    if (buf !== null) {
      if (buf.pane !== pane) fail();
      else if (deps.socket.probingInput(pane) === null) {
        flush();
        if (buf !== null) { if (isMouseOrAuto(typed)) return false; if (typed.secret) { deps.retain(pane, typed, true); return true; } buf.items.push(typed); return true; }
        if (deps.isHeld(pane)) { if (typed.automatic === true) return false; deps.retain(pane, typed, typed.secret || deps.secretNow(pane)); return true; }
        return false;
      }
    }
    if (isMouseOrAuto(typed)) return false;
    const linkUpAt = deps.socket.probingInput(pane, typed.typedAt);
    if (linkUpAt === null || !deps.isActive()) return false;
    if (typed.secret) { deps.retain(pane, typed, true); return true; }
    const lease = deps.socket.inputLease(pane);
    if (buf !== null && (buf.lease !== lease || buf.linkUpAt !== linkUpAt)) fail();
    if (buf === null) { const since = now(); buf = { pane, lease, linkUpAt, since, items: [typed] }; armTimer(since); } else buf.items.push(typed);
    return true;
  };

  const flush = (): void => {
    const cur = take();
    if (cur === null) return;
    if (deps.secretNow(cur.pane)) { retainItems(cur.pane, cur.items, true); return; }
    const late = now() - cur.since > PROBE_INPUT_WAIT_MS;
    const ready = deps.currentPane() === cur.pane && deps.socket.inputLease(cur.pane) === cur.lease && deps.isActive() && deps.socket.connected && deps.socket.probingInput(cur.pane) === null;
    if (late || !ready || deps.isHeld(cur.pane)) { retainItems(cur.pane, cur.items, false); return; }
    let discarded = false;
    let reprobing = false;
    const requeued: ProbeTyped[] = [];
    const leftover: ProbeTyped[] = [];
    sendInOrder(
      cur.items,
      false,
      (item) => {
        if (deps.secretNow(cur.pane)) { discarded = true; deps.retain(cur.pane, item, true); return false; }
        if (deps.socket.probingInput(cur.pane, item.typedAt) !== null) { reprobing = true; requeued.push(item); return false; }
        return deps.send(cur.pane, item);
      },
      (item) => {
        if (discarded) deps.retain(cur.pane, item, true);
        else if (reprobing) requeued.push(item);
        else leftover.push(item);
      },
    );
    if (requeued.length > 0) {
      const newLink = deps.socket.probingInput(cur.pane, requeued[0]!.typedAt) ?? cur.linkUpAt;
      const newLease = deps.socket.inputLease(cur.pane);
      if (buf !== null && buf.pane === cur.pane && buf.lease === newLease && buf.linkUpAt === newLink) {
        buf.items = [...requeued, ...buf.items];
      } else {
        if (buf !== null) fail();
        const since = now();
        buf = { pane: cur.pane, lease: newLease, linkUpAt: newLink, since, items: requeued };
        armTimer(since);
      }
    }
    if (leftover.length > 0) retainItems(cur.pane, leftover, false);
  };

  return { active: (pane?: string) => buf !== null && (pane === undefined || buf.pane === pane), enqueue, flush, fail };
}
