import { afterEach, describe, expect, it } from "bun:test";
import { act, createElement } from "react";
import { openPage, type Page } from "./page.fixture.ts";
import { GhosttyVt } from "./ghostty/vt.ts";
import { ghosttyRows } from "./ghostty/screenRows.ts";
import { FrameGate, inputRowState, readScreen } from "./inputRow.ts";
import {
  CLEAR_JOINER_HISTORY,
  isTruncatedJoinReplay,
  RedrawNudgeController,
  screensMatchAuthoritative,
  verifyRealInputRow,
  verifyStillOpenBeforeSend,
} from "./terminalResync.ts";
import { useComposerSends } from "./useComposerSends.ts";
import { useTerminalSends } from "./useTerminalSends.ts";
import { usePeekReturn } from "./usePeekReturn.ts";
import { pendingMessages } from "./pendingMessages.ts";
import { EMPTY_DRAFT } from "./draft.ts";
import type { InputRowState } from "../../shared/input-row.ts";

const COLS = 80;
const ROWS = 16;
const RULE = "─".repeat(COLS);

const REAL_READY_ANSI = [
  "✻ Cooked for 57s · done 3:09 AM",
  "",
  `\x1b[2m${RULE}\x1b[0m`,
  "❯ ",
  `\x1b[2m${RULE}\x1b[0m`,
  "  5h 40% · 7d 72%  claude-opus-5-5",
].join("\n");

const REAL_CONFIG_MENU_ANSI = [
  "Settings  Status  Config  Usage",
  "───────────────────────────────",
  "❯ Auto-compact enabled   true",
  "  Verbose output         false",
  "Esc to cancel",
].join("\n");

const REAL_MODEL_PICKER_ANSI = [
  `\x1b[2m${RULE}\x1b[0m`,
  "Select model",
  "  ❯ 1. Claude Opus 5.5 (default)",
  "    2. Claude Sonnet 4.5",
  `\x1b[2m${RULE}\x1b[0m`,
  "Enter to confirm · Esc to cancel",
].join("\n");

const REAL_PERMISSION_CONFIRM_ANSI = [
  "Bash command",
  "  rm -rf /tmp/demo",
  "Do you want to proceed?",
  "❯ 1. Yes",
  "  2. Yes, and don't ask again",
  "  3. No",
].join("\n");

const REAL_DRAFT_ANSI = [
  "✻ Cooked for 57s · done 3:09 AM",
  `\x1b[2m${RULE}\x1b[0m`,
  "❯ unfinished user draft",
  `\x1b[2m${RULE}\x1b[0m`,
  "  5h 40% · 7d 72%  claude-opus-5-5",
].join("\n");

function dumpVtRows(vt: GhosttyVt, cols: number, rows: number): string[] {
  const snap = readScreen(ghosttyRows(vt), cols, rows);
  return snap.rows.map((r) => r.text);
}

describe("T607 S1 & S2: terminalResync + real GhosttyVt", () => {
  it("detects truncated herdr-core joiner replay and prevents FrameGate from settling until full redraw", async () => {
    const vt = await GhosttyVt.create(COLS, ROWS);
    try {
      const gate = new FrameGate();
      const truncatedReplay =
        CLEAR_JOINER_HISTORY +
        "\x1b[?2026h\x1b[11;1H✻ Cooked for 57s · done 3:09 AM\x1b[14;3H\x1b[?2026l";
      expect(isTruncatedJoinReplay(truncatedReplay)).toBe(true);
      expect(isTruncatedJoinReplay(CLEAR_JOINER_HISTORY + "\x1b[H\x1b[2J" + "ok")).toBe(false);

      const s1 = gate.enqueue(truncatedReplay, true);
      vt.write(truncatedReplay);
      expect(gate.settle(s1, true)).toBe(false);

      // Subsequent incremental patch ("71%" -> "72%" writing lone "2") must ALSO not settle
      const incPatch = "\x1b[?2026h\x1b[15;16H2\x1b[14;3H\x1b[?2026l";
      const s2 = gate.enqueue(incPatch, true);
      vt.write(incPatch);
      expect(gate.settle(s2, true)).toBe(false);

      // Local VT is genuinely missing the base screen (reads as "gone")
      const localState = inputRowState("claude", readScreen(ghosttyRows(vt), COLS, ROWS));
      expect(localState).toBe("gone");

      // S1 read-only verification against authoritative herdr ANSI screen allows send without mutating local VT
      let cleared = false;
      const nudges: string[] = [];
      const rowsBefore = dumpVtRows(vt, COLS, ROWS);
      const outcome = await verifyStillOpenBeforeSend({
        pane: "t1xm",
        agent: "claude",
        machineId: "local",
        inputRowNow: () => localState,
        clearStillOpen: () => { cleared = true; },
        nudgeRedraw: (reason) => nudges.push(reason),
        isStillValid: () => true,
        isWorkingNow: () => false,
        readVisibleAnsi: async () => ({ text: REAL_READY_ANSI }),
      });
      expect(outcome).toBe("allow");
      expect(cleared).toBe(true);
      expect(nudges).toEqual(["desync_verified"]);
      // Local VT must NOT have been injected with pane/read bytes
      expect(dumpVtRows(vt, COLS, ROWS)).toEqual(rowsBefore);
    } finally {
      vt.dispose();
    }
  });

  it("blocks real menus (/config, /model, permission confirmation) and preserves drafts", async () => {
    for (const [name, ansi] of [
      ["/config", REAL_CONFIG_MENU_ANSI],
      ["/model", REAL_MODEL_PICKER_ANSI],
      ["permission", REAL_PERMISSION_CONFIRM_ANSI],
    ] as const) {
      let cleared = false;
      const outcome = await verifyStillOpenBeforeSend({
        pane: "t1xm",
        agent: "claude",
        machineId: "local",
        inputRowNow: () => "gone",
        clearStillOpen: () => { cleared = true; },
        isStillValid: () => true,
        isWorkingNow: () => false,
        readVisibleAnsi: async () => ({ text: ansi }),
      });
      expect(outcome, name).toBe("block");
      expect(cleared, name).toBe(false);
    }

    let draftCleared = false;
    const draftOutcome = await verifyStillOpenBeforeSend({
      pane: "t1xm",
      agent: "claude",
      machineId: "local",
      inputRowNow: () => "gone",
      clearStillOpen: () => { draftCleared = true; },
      isStillValid: () => true,
      isWorkingNow: () => false,
      readVisibleAnsi: async () => ({ text: REAL_DRAFT_ANSI }),
    });
    expect(draftOutcome).toBe("draft");
    expect(draftCleared).toBe(true);
  });

  it("falls back to block on read failure or timeout (>1.5s), and aborts on pane switch / working", async () => {
    const errOutcome = await verifyStillOpenBeforeSend({
      pane: "t1xm",
      agent: "claude",
      machineId: "local",
      inputRowNow: () => "gone",
      clearStillOpen: () => {},
      isStillValid: () => true,
      isWorkingNow: () => false,
      readVisibleAnsi: async () => { throw new Error("network down"); },
    });
    expect(errOutcome).toBe("block");

    let aborted = false;
    const timeoutOutcome = await verifyStillOpenBeforeSend({
      pane: "t1xm",
      agent: "claude",
      machineId: "local",
      timeoutMs: 30,
      inputRowNow: () => "gone",
      clearStillOpen: () => {},
      isStillValid: () => true,
      isWorkingNow: () => false,
      readVisibleAnsi: (_p, _m, signal) => new Promise((_res, rej) => {
        signal.addEventListener("abort", () => { aborted = true; rej(new Error("aborted")); });
      }),
    });
    expect(aborted).toBe(true);
    expect(timeoutOutcome).toBe("block");

    const switched = await verifyStillOpenBeforeSend({
      pane: "t1xm",
      agent: "claude",
      machineId: "local",
      inputRowNow: () => "gone",
      clearStillOpen: () => {},
      isStillValid: () => false,
      isWorkingNow: () => false,
      readVisibleAnsi: async () => ({ text: REAL_READY_ANSI }),
    });
    expect(switched).toBe("abort");

    const working = await verifyStillOpenBeforeSend({
      pane: "t1xm",
      agent: "claude",
      machineId: "local",
      inputRowNow: () => "gone",
      clearStillOpen: () => {},
      isStillValid: () => true,
      isWorkingNow: () => true,
      readVisibleAnsi: async () => ({ text: REAL_READY_ANSI }),
    });
    expect(working).toBe("working");
  });

  it("S2: after program-driven redraw, subsequent relative cursor increments match reference GhosttyVt row-by-row", async () => {
    const refVt = await GhosttyVt.create(COLS, ROWS);
    const webVt = await GhosttyVt.create(COLS, ROWS);
    try {
      const gate = new FrameGate();
      // 1. Web VT starts from a truncated joiner replay (missing base screen)
      const truncated = CLEAR_JOINER_HISTORY + "\x1b[?2026h\x1b[15;16H2\x1b[14;3H\x1b[?2026l";
      gate.enqueue(truncated, true);
      webVt.write(truncated);

      // 2. RedrawNudgeController nudges rows-1 -> rows and restores size ownership
      let nowMs = 10_000;
      const resizes: [string, number, number][] = [];
      const releases: string[] = [];
      const timerBox: { fn: (() => void) | null } = { fn: null };
      const controller = new RedrawNudgeController({
        getPane: () => "t1xm",
        getGrid: () => ({ cols: COLS, rows: ROWS }),
        canNudge: () => true,
        holdsSize: () => false,
        sendResize: (p, c, r) => resizes.push([p, c, r]),
        releaseSize: (p) => releases.push(p),
        now: () => nowMs,
        setTimer: (fn) => { timerBox.fn = fn; return 1 as unknown as ReturnType<typeof setTimeout>; },
        clearTimer: () => { timerBox.fn = null; },
      });
      expect(controller.trigger("truncated_replay")).toBe(true);
      expect(resizes).toEqual([["t1xm", COLS, ROWS - 1]]);
      // Second immediate trigger is ignored while pending / in cooldown
      expect(controller.trigger("desync_verified")).toBe(false);
      // Restore fires
      timerBox.fn?.();
      expect(resizes).toEqual([["t1xm", COLS, ROWS - 1], ["t1xm", COLS, ROWS]]);
      expect(releases).toEqual(["t1xm"]);
      // Still blocked within 15s cooldown
      nowMs += 5_000;
      expect(controller.trigger("desync_verified")).toBe(false);
      // External pane-geometry suppresses nudge for 3s (anti-loop between two clients)
      nowMs += 15_000;
      controller.noteGeometry("t1xm", 90, 20);
      expect(controller.trigger("desync_verified")).toBe(false);

      // 3. Program responds to SIGWINCH with a full redraw (with exact cursor placement at row 13 col 3)
      const fullRedraw =
        "\x1b[?2026h\x1b[H\x1b[2J" +
        "\x1b[10;1H✻ Cooked for 57s · done 3:09 AM" +
        `\x1b[12;1H\x1b[2m${RULE}\x1b[0m` +
        "\x1b[13;1H❯ " +
        `\x1b[14;1H\x1b[2m${RULE}\x1b[0m` +
        "\x1b[15;1H  5h 40% · 7d 71%  claude-opus-5-5" +
        "\x1b[13;3H\x1b[?2026l";
      refVt.write(fullRedraw);
      gate.enqueue(fullRedraw, true);
      webVt.write(fullRedraw);
      // Ground-truth verification clears baseMissing once local screen matches authoritative screen
      expect(gate.isBaseMissing).toBe(true);
      const authAfterRedraw = dumpVtRows(refVt, COLS, ROWS).join("\n");
      expect(screensMatchAuthoritative(dumpVtRows(webVt, COLS, ROWS), authAfterRedraw)).toBe(true);
      gate.clearBaseMissing();
      expect(gate.isBaseMissing).toBe(false);

      // 4. Continue feeding RELATIVE cursor movement increments (CUD 2, CUF 13 -> write "2", then CUU 2, CUB 14)
      const relativeInc = "\x1b[?2026h\x1b[2B\x1b[13C2\x1b[2A\x1b[14D\x1b[?2026l";
      refVt.write(relativeInc);
      const sInc = gate.enqueue(relativeInc, true);
      webVt.write(relativeInc);
      expect(gate.settle(sInc, true)).toBe(true);

      expect(dumpVtRows(webVt, COLS, ROWS)).toEqual(dumpVtRows(refVt, COLS, ROWS));
      expect(inputRowState("claude", readScreen(ghosttyRows(webVt), COLS, ROWS))).toBe("ready");
    } finally {
      refVt.dispose();
      webVt.dispose();
    }
  });

  it("S2 fix-1: cancel/pane-switch mid-nudge restores origRows on original pane; external geometry only releases size", () => {
    let activePane: string | null = "p-orig";
    const resizes: [string, number, number][] = [];
    const releases: string[] = [];
    let timerId = 1;
    const timers = new Map<number, () => void>();

    const makeCtrl = () => new RedrawNudgeController({
      getPane: () => activePane,
      getGrid: () => ({ cols: 100, rows: 30 }),
      isConnected: () => true,
      canNudge: () => true,
      holdsSize: () => false,
      sendResize: (p, c, r) => resizes.push([p, c, r]),
      releaseSize: (p) => releases.push(p),
      now: () => 100_000,
      setTimer: (fn) => { const id = timerId++; timers.set(id, fn); return id as unknown as ReturnType<typeof setTimeout>; },
      clearTimer: (id) => { timers.delete(id as unknown as number); },
    });

    // (a) Pane switches mid-120ms-nudge and cancel() runs: MUST restore origRows on p-orig and releaseSize(p-orig)
    const c1 = makeCtrl();
    expect(c1.trigger("truncated_replay")).toBe(true);
    expect(resizes).toEqual([["p-orig", 100, 29]]);
    activePane = "p-other";
    c1.cancel();
    expect(resizes).toEqual([["p-orig", 100, 29], ["p-orig", 100, 30]]);
    expect(releases).toEqual(["p-orig"]);

    // (b) Timer fires after pane switched (without cancel): MUST still restore origRows on p-orig and releaseSize(p-orig)
    resizes.length = 0; releases.length = 0; timers.clear();
    activePane = "p-orig";
    const c2 = makeCtrl();
    expect(c2.trigger("truncated_replay")).toBe(true);
    activePane = "p-other";
    for (const fn of [...timers.values()]) fn();
    expect(resizes).toEqual([["p-orig", 100, 29], ["p-orig", 100, 30]]);
    expect(releases).toEqual(["p-orig"]);

    // (c) Another client sends pane-geometry mid-nudge: MUST NOT overwrite their size, ONLY releaseSize(p-orig)
    resizes.length = 0; releases.length = 0; timers.clear();
    activePane = "p-orig";
    const c3 = makeCtrl();
    expect(c3.trigger("truncated_replay")).toBe(true);
    c3.noteGeometry("p-orig", 80, 24);
    expect(resizes).toEqual([["p-orig", 100, 29]]); // did NOT send 100x30 over 80x24
    expect(releases).toEqual(["p-orig"]);
  });

  it("S2 fix-2: defers nudge while working/cooldown/external-suppress and retries automatically (cancels if baseMissing cleared)", () => {
    let working = true;
    let baseMissing = true;
    let nowMs = 50_000;
    const resizes: [string, number, number][] = [];
    let timerId = 1;
    const timers = new Map<number, { fn: () => void; ms: number }>();

    const ctrl = new RedrawNudgeController({
      getPane: () => "t1xm",
      getGrid: () => ({ cols: 100, rows: 30 }),
      isConnected: () => true,
      isWorking: () => working,
      isBaseMissing: () => baseMissing,
      canNudge: () => true,
      holdsSize: () => true,
      sendResize: (p, c, r) => resizes.push([p, c, r]),
      releaseSize: () => {},
      now: () => nowMs,
      setTimer: (fn, ms) => { const id = timerId++; timers.set(id, { fn, ms }); return id as unknown as ReturnType<typeof setTimeout>; },
      clearTimer: (id) => { timers.delete(id as unknown as number); },
    });

    // Truncated replay arrives while agent is working -> deferred, not dropped
    expect(ctrl.trigger("truncated_replay")).toBe(false);
    expect(resizes).toEqual([]);
    // Agent finishes turn -> onIdle fires the deferred nudge!
    working = false;
    ctrl.onIdle("t1xm");
    expect(resizes).toEqual([["t1xm", 100, 29]]);
    // Finish restore timer
    for (const [id, t] of [...timers.entries()]) { timers.delete(id); t.fn(); }
    expect(resizes).toEqual([["t1xm", 100, 29], ["t1xm", 100, 30]]);

    // Trigger during cooldown -> schedules deferred retry timer for remaining cooldown
    nowMs += 5_000;
    expect(ctrl.trigger("truncated_replay")).toBe(false);
    expect(timers.size).toBe(1);
    // Advance past cooldown and fire retry -> executes nudge
    nowMs += 10_000;
    for (const [id, t] of [...timers.entries()]) { timers.delete(id); t.fn(); }
    expect(resizes.length).toBe(3);
    for (const [id, t] of [...timers.entries()]) { timers.delete(id); t.fn(); }

    // External resize suppression -> schedules retry; if baseMissing clears before retry fires, retry is a no-op
    nowMs += 20_000;
    ctrl.noteGeometry("t1xm", 100, 30);
    expect(ctrl.trigger("truncated_replay")).toBe(false);
    expect(timers.size).toBe(1);
    baseMissing = false;
    nowMs += 3_000;
    const beforeCount = resizes.length;
    for (const [id, t] of [...timers.entries()]) { timers.delete(id); t.fn(); }
    expect(resizes.length).toBe(beforeCount);
  });

  it("S2 fix-3: post-restore ground-truth verify clears baseMissing on match and retries at most twice on mismatch", async () => {
    let matched = false;
    let restoredCount = 0;
    let verifyCalls = 0;
    const resizes: [string, number, number][] = [];
    let timerId = 1;
    const timers = new Map<number, () => void>();

    const ctrl = new RedrawNudgeController({
      getPane: () => "t1xm",
      getGrid: () => ({ cols: 100, rows: 30 }),
      isConnected: () => true,
      canNudge: () => true,
      holdsSize: () => true,
      sendResize: (p, c, r) => resizes.push([p, c, r]),
      releaseSize: () => {},
      verifyRestored: async () => { verifyCalls++; return matched; },
      onBaseRestored: () => { restoredCount++; },
      now: () => 200_000,
      setTimer: (fn) => { const id = timerId++; timers.set(id, fn); return id as unknown as ReturnType<typeof setTimeout>; },
      clearTimer: (id) => { timers.delete(id as unknown as number); },
    });

    // Attempt 1: nudge -> restore -> verify fails -> automatically triggers attempt 2
    expect(ctrl.trigger("truncated_replay")).toBe(true);
    for (const [id, fn] of [...timers.entries()]) { timers.delete(id); fn(); } // restore 1
    for (const [id, fn] of [...timers.entries()]) { timers.delete(id); fn(); } // verify 1
    await Promise.resolve();
    expect(verifyCalls).toBe(1);
    expect(restoredCount).toBe(0);
    expect(resizes.length).toBe(3); // attempt 2 nudge fired

    // Attempt 2: restore -> verify still fails -> stops (max 2 attempts, no infinite loop!)
    for (const [id, fn] of [...timers.entries()]) { timers.delete(id); fn(); } // restore 2
    for (const [id, fn] of [...timers.entries()]) { timers.delete(id); fn(); } // verify 2
    await Promise.resolve();
    expect(verifyCalls).toBe(2);
    expect(restoredCount).toBe(0);
    expect(resizes.length).toBe(4); // no 3rd attempt
    expect(timers.size).toBe(0);

    // Matching case clears baseMissing via onBaseRestored
    matched = true;
    expect(ctrl.trigger("desync_verified", true)).toBe(true);
    for (const [id, fn] of [...timers.entries()]) { timers.delete(id); fn(); } // restore
    for (const [id, fn] of [...timers.entries()]) { timers.delete(id); fn(); } // verify
    await Promise.resolve();
    expect(restoredCount).toBe(1);
  });
});

describe("T607 S1: all stillOpenRef entry points use shared verification", () => {
  const t = (text: string) => text;
  let page: Page | null = null;
  afterEach(async () => { await page?.close(); page = null; });

  async function mountHook<T, P>(useHook: (props: P) => T, initial: P) {
    const p = page = openPage();
    let current!: T;
    let props = initial;
    function Probe() { current = useHook(props); return null; }
    await p.render(createElement(Probe));
    return {
      get current() { return current; },
      rerender: async (next: P) => { props = next; await p.render(createElement(Probe)); },
    };
  }

  type OpenState = { pane: string; agent: string; command: string; named: boolean; history: string | undefined } | null;

  it("useComposerSends composerSend: allows on real ready, dedups double-click, preserves draft, blocks real menu", async () => {
    const submitted: string[] = [];
    let stillOpen: OpenState = {
      pane: "t1xm", agent: "claude", command: "", named: false, history: undefined,
    };
    const stillOpenRef: { current: OpenState } = { current: stillOpen };
    const stillOpenNotedRef = { current: false };
    const paneRef = { current: "t1xm" as string | null };
    const socket = { connected: true, featuresListed: () => true, typesArrows: () => false } as any;
    const socketRef = { current: socket };
    const sessionRef = { current: { epoch: 1 } as any };
    const readBox: { resolve: ((v: { text: string }) => void) | null } = { resolve: null };
    const nudges: string[] = [];

    const makeDeps = (readVisibleAnsi: any) => ({
      agent: "claude",
      agentStatus: "idle" as const,
      answerPanePrompt: async () => {},
      answering: null,
      answerPending: false,
      chatNavigation: { current: 0 },
      draftHeldForRef: { current: null },
      dropSecondEscape: () => {},
      ended: false,
      heldByOpenQueue: false,
      heldRef: { current: false },
      inputRowNow: (): InputRowState => "gone",
      knownOutcomes: () => null,
      observeRef: { current: false },
      paneId: "t1xm",
      paneRef,
      pendingAnswer: null,
      pendingScopeRef: { current: "s1" },
      queueOwner: "local:t1xm",
      queueStore: null,
      machineId: "local",
      secretRef: { current: null },
      sessionRef,
      setChatLocalSend: () => {},
      setPendingAnswer: () => {},
      setPromptRefresh: () => {},
      setStillOpen: (next: OpenState) => { stillOpen = next; stillOpenRef.current = next; },
      nudgeRedrawRef: { current: (r: string) => nudges.push(r) },
      readVisibleAnsi,
      settings: { autoSendQueued: true },
      showSentCommand: () => {},
      socketRef,
      stillOpenNote: () => "Not sent: a screen is still open in the terminal.",
      stillOpenNotedRef,
      stillOpenRef,
      submitComposerMessage: (text: string) => { submitted.push(text); return Promise.resolve({ ok: true as const }); },
      submitRetention: null,
      t,
    });

    // 1. Double-click dedup + real ready -> clears stillOpen, sends ONCE
    const hook = await mountHook(
      ({ reader }) => useComposerSends(makeDeps(reader)),
      { reader: () => new Promise<{ text: string }>((r) => { readBox.resolve = r; }) },
    );
    const p1 = hook.current.composerSend("hello");
    const p2 = hook.current.composerSend("hello"); // double-click while verifying
    expect(p2).toBe(false);
    readBox.resolve?.({ text: REAL_READY_ANSI });
    expect(await p1).toBe(true);
    expect(submitted).toEqual(["hello"]);
    expect(stillOpenRef.current).toBeNull();
    expect(nudges).toEqual(["desync_verified"]);

    // 2. Real draft -> does NOT overwrite, returns input_draft note
    stillOpen = { pane: "t1xm", agent: "claude", command: "", named: false, history: undefined };
    stillOpenRef.current = stillOpen;
    await hook.rerender({ reader: async () => ({ text: REAL_DRAFT_ANSI }) });
    const draftRes = await hook.current.composerSend("overwrite?");
    expect(typeof draftRes).toBe("string");
    expect(String(draftRes)).toContain("not empty");
    expect(submitted).toEqual(["hello"]);

    // 3. Real /model menu -> keeps stillOpen and returns Send anyway refusal
    stillOpen = { pane: "t1xm", agent: "claude", command: "", named: false, history: undefined };
    stillOpenRef.current = stillOpen;
    await hook.rerender({ reader: async () => ({ text: REAL_MODEL_PICKER_ANSI }) });
    const menuRes = await hook.current.composerSend("into menu");
    expect(menuRes).toEqual({ note: "Not sent: a screen is still open in the terminal.", anyway: true, plain: true });
    expect(submitted).toEqual(["hello"]);
  });

  it("useComposerSends actOnPending(steer): verifies real screen before blocking or steering", async () => {
    const owner = `local:t1xm-steer-${Date.now()}`;
    const steered: string[] = [];
    let stillOpen: OpenState = {
      pane: "t1xm", agent: "claude", command: "", named: false, history: undefined,
    };
    const stillOpenRef: { current: OpenState } = { current: stillOpen };
    pendingMessages.publish(owner, [{
      id: "pm-1", text: "queued msg", state: "held", created_at: new Date().toISOString(),
    } as any], [], "scope-1");

    const socket = {
      connected: true,
      on: () => () => {},
      pendingAction: (_p: string, id: string, action: string) => {
        steered.push(`${action}:${id}`);
        return Promise.resolve({ ok: true as const });
      },
    } as any;

    const hook = await mountHook(() => useComposerSends({
      agent: "claude",
      agentStatus: "idle",
      answerPanePrompt: async () => {},
      answering: null,
      answerPending: false,
      chatNavigation: { current: 0 },
      draftHeldForRef: { current: null },
      dropSecondEscape: () => {},
      ended: false,
      heldByOpenQueue: false,
      heldRef: { current: false },
      inputRowNow: () => "gone",
      knownOutcomes: () => null,
      observeRef: { current: false },
      paneId: "t1xm",
      paneRef: { current: "t1xm" },
      pendingAnswer: null,
      pendingScopeRef: { current: "scope-1" },
      queueOwner: owner,
      queueStore: null,
      machineId: "local",
      secretRef: { current: null },
      sessionRef: { current: { epoch: 1 } as any },
      setChatLocalSend: () => {},
      setPendingAnswer: () => {},
      setPromptRefresh: () => {},
      setStillOpen: (next) => { stillOpen = next; stillOpenRef.current = next; },
      readVisibleAnsi: async () => ({ text: REAL_READY_ANSI }),
      settings: { autoSendQueued: true },
      showSentCommand: () => {},
      socketRef: { current: socket },
      stillOpenNote: () => "Not sent: a screen is still open in the terminal.",
      stillOpenNotedRef: { current: false },
      stillOpenRef,
      submitComposerMessage: () => Promise.resolve({ ok: true as const }),
      submitRetention: null,
      t,
    }), undefined);

    await act(async () => {
      await hook.current.actOnPending("pm-1", "steer");
    });
    expect(stillOpenRef.current).toBeNull();
    expect(steered).toEqual(["steer:pm-1"]);
  });

  it("useTerminalSends sendComposerText: allows on real ready, dedups double-click, blocks on real permission menu", async () => {
    const submitted: string[] = [];
    let stillOpen: OpenState = {
      pane: "t1xm", agent: "claude", command: "", named: false, history: undefined,
    };
    const stillOpenRef: { current: OpenState } = { current: stillOpen };
    const socket = {
      connected: true,
      submit: (_pane: string, text: string) => { submitted.push(text); return Promise.resolve({ ok: true as const }); },
    } as any;
    const term = { modes: { bracketedPasteMode: false }, scrollToBottom: () => {} } as any;
    const readBox: { resolve: ((v: { text: string }) => void) | null } = { resolve: null };

    const makeDeps = (readVisibleAnsi: any) => ({
      activeRef: { current: true },
      agent: "claude",
      agentStatusRef: { current: "idle" },
      cancelTouchRef: { current: () => {} },
      chatView: true,
      coarse: false,
      composingRef: { current: false },
      directTyping: false,
      draft: EMPTY_DRAFT,
      draftHeldForRef: { current: null },
      followCursorRef: { current: () => {} },
      heldRef: { current: false },
      hostRef: { current: null },
      inputLine: false,
      inputRowNow: (): InputRowState => "gone",
      keyboardHeld: false,
      keyboardOwnerRef: { current: "k" },
      keyboardToggleFocusRef: { current: false },
      lineFocus: { current: null },
      knownOutcomes: () => null,
      lineComposingRef: { current: false },
      machineId: "local",
      modifiersRef: { current: { ctrl: false, alt: false } as any },
      consumeModifiers: () => {},
      onChatSuggestion: () => {},
      onImmediateSubmit: () => {},
      paneId: "t1xm",
      paneRef: { current: "t1xm" },
      pendingEpochRef: { current: 1 },
      pendingSubmissionsRef: { current: new Set<{ pane: string; socket: any; epoch: number }>() },
      reassertIfStaleRef: { current: () => {} },
      redrawGreeting: () => {},
      releaseRef: { current: () => {} },
      secretRef: { current: null },
      sessionRef: { current: { epoch: 1, acceptPending: () => {} } as any },
      setChatRefresh: () => {},
      setChatSent: () => {},
      setChatUnsent: () => {},
      setDraft: () => {},
      setStillOpen: (next: OpenState) => { stillOpen = next; stillOpenRef.current = next; },
      readVisibleAnsi,
      showSentCommand: () => {},
      socketRef: { current: socket },
      stillOpenNote: () => "Not sent: a screen is still open in the terminal.",
      stillOpenRef,
      submitRetention: null,
      tRef: { current: t },
      termRef: { current: term },
      updateSettings: () => {},
    });

    const hook = await mountHook(
      ({ reader }) => useTerminalSends(makeDeps(reader)),
      { reader: () => new Promise<{ text: string }>((r) => { readBox.resolve = r; }) },
    );
    const p1 = hook.current.sendComposerText("quick reply");
    const p2 = hook.current.sendComposerText("quick reply");
    expect(p2).toBe(false);
    readBox.resolve?.({ text: REAL_READY_ANSI });
    expect(await p1).toBe(true);
    expect(submitted).toEqual(["quick reply"]);

    stillOpen = { pane: "t1xm", agent: "claude", command: "", named: false, history: undefined };
    stillOpenRef.current = stillOpen;
    await hook.rerender({ reader: async () => ({ text: REAL_PERMISSION_CONFIRM_ANSI }) });
    expect(await hook.current.sendComposerText("blocked")).toBe("Not sent: a screen is still open in the terminal.");
    expect(submitted).toEqual(["quick reply"]);
  });

  it("usePeekReturn noteRow: verifies before inferring stillOpen (ignores false gone, blocks real /config)", async () => {
    let localRow: InputRowState = "ready";
    const nudges: string[] = [];
    let reader = async () => ({ text: REAL_READY_ANSI });
    const frameGate = new FrameGate();

    const hook = await mountHook(
      ({ readFn }) => usePeekReturn({
        activeRef: { current: true },
        agent: "claude",
        agentRef: { current: "claude" },
        agentStatus: "idle",
        chatMounted: true,
        coarseRef: { current: false },
        compositionCommitPendingRef: { current: false },
        composingRef: { current: false },
        draftHeldForRef: { current: null },
        ended: false,
        findOpenRef: { current: false },
        frameGateRef: { current: frameGate },
        inputRowNow: () => localRow,
        lineComposingRef: { current: false },
        onEndPeekRef: { current: undefined },
        onOpenTerminal: undefined,
        onPeekRef: { current: undefined },
        paneId: "t1xm",
        paneRef: { current: "t1xm" },
        peek: null,
        peekRef: { current: null },
        presented: true,
        receiptRowRef: { current: null },
        stackRef: { current: null },
        termRef: { current: null },
        terminalId: "term-1",
        t,
        heldRef: { current: false },
        unsupportedRef: { current: false },
        machineId: "local",
        nudgeRedrawRef: { current: (r) => nudges.push(r) },
        readVisibleAnsi: readFn,
      }),
      { readFn: reader },
    );

    // Seed rowSeenRef with "ready"
    act(() => { hook.current.onInputRowFrameRef.current(); });
    expect(hook.current.stillOpenRef.current).toBeNull();

    // Local screen flips to "gone", but real herdr screen is "ready" -> must NOT infer stillOpen!
    localRow = "gone";
    await act(async () => {
      hook.current.onInputRowFrameRef.current();
      await Promise.resolve();
    });
    expect(hook.current.stillOpenRef.current).toBeNull();
    expect(nudges).toEqual(["desync_verified"]);

    // Now real herdr screen actually has /config open -> MUST infer stillOpen!
    reader = async () => ({ text: REAL_CONFIG_MENU_ANSI });
    await hook.rerender({ readFn: reader });
    await act(async () => {
      hook.current.onInputRowFrameRef.current();
      await Promise.resolve();
    });
    expect(hook.current.stillOpenRef.current).not.toBeNull();
  });

  it("verifyRealInputRow returns null for unsupported agent", async () => {
    expect(await verifyRealInputRow({ paneId: "t1xm", agent: "bash", readVisibleAnsi: async () => ({ text: REAL_READY_ANSI }) })).toBeNull();
  });
});

describe("T607 S2 real SIGWINCH recordings (sanitized Claude haiku/low & Codex luna/low)", () => {
  const CLAUDE_HAIKU_LOW_NUDGE: readonly string[] = ["\u001b[?1000h\u001b[?1002h\u001b[?1003h\u001b[?1006h","\u001b[?2026h\u001b[?25l\u001b[2J\u001b[H\r\u001b[1B\u001b[38;2;215;119;87m ▐\u001b[48;2;0;0;0m▛███▛█\u001b[12G\u001b[39m\u001b[49m\u001b[1mClaude Code\u001b[24G\u001b[22m\u001b[38;2;153;153;153mv2.1.346\r\u001b[1B\u001b[38;2;215;119;87m▝▜\u001b[48;2;0;0;0m█████\u001b[49m█▀\u001b[12G\u001b[38;2;153;153;153mHaiku 5.5 with low effort · Claude Pro\r\u001b[1B\u001b[38;2;215;119;87m ▝▝   ▝▝ \u001b[12G\u001b[38;2;153;153;153m/tmp/demo-dir\r\u001b[83C\u001b[20B○ low · /effort\r\u001b[1B\u001b[38;2;136;136;136m────────────────────────────────────────────────────────────────────────────────────────────────────\r\u001b[1B\u001b[39m❯ \r\u001b[1B\u001b[38;2;136;136;136m────────────────────────────────────────────────────────────────────────────────────────────────────\r\u001b[2C\u001b[2B\u001b[38;2;255;193;7m⏵⏵ auto mode on\u001b[38;2;153;153;153m (shift+tab to cycle) · ← for agents\u001b[39m\u001b[29;1H\u001b[26;3H\u001b[?25h\u001b[?2026l","\u001b[?1000h\u001b[?1002h\u001b[?1003h\u001b[?1006h","\u001b[?2026h\u001b[?25l\u001b[2J\u001b[H\r\u001b[1B\u001b[38;2;215;119;87m ▐\u001b[48;2;0;0;0m▛███▛█\u001b[12G\u001b[39m\u001b[49m\u001b[1mClaude Code\u001b[24G\u001b[22m\u001b[38;2;153;153;153mv2.1.346\r\u001b[1B\u001b[38;2;215;119;87m▝▜\u001b[48;2;0;0;0m█████\u001b[49m█▀\u001b[12G\u001b[38;2;153;153;153mHaiku 5.5 with low effort · Claude Pro\r\u001b[1B\u001b[38;2;215;119;87m ▝▝   ▝▝ \u001b[12G\u001b[38;2;153;153;153m/tmp/demo-dir\r\u001b[83C\u001b[21B○ low · /effort\r\u001b[1B\u001b[38;2;136;136;136m────────────────────────────────────────────────────────────────────────────────────────────────────\r\u001b[1B\u001b[39m❯ \r\u001b[1B\u001b[38;2;136;136;136m────────────────────────────────────────────────────────────────────────────────────────────────────\r\u001b[2C\u001b[2B\u001b[38;2;255;193;7m⏵⏵ auto mode on\u001b[38;2;153;153;153m (shift+tab to cycle) · ← for agents\u001b[39m\u001b[30;1H\u001b[27;3H\u001b[?25h\u001b[?2026l","\u001b[?2026h\u001b[?25l\u001b[H\r\u001b[2C\u001b[28B\u001b[38;2;153;153;153m5h 33% · 7d 73%\u001b[39m\u001b[30;1H\u001b[27;3H\u001b[?25h\u001b[?2026l"];
  const CODEX_LUNA_LOW_NUDGE: readonly string[] = ["\u001b[?2026h\u001b[1;1H\u001b[J","\u001b[?25l\u001b[1;2H\u001b[0m\u001b[K\u001b[2;29H\u001b[0m\u001b[K\u001b[3;19H\u001b[0m\u001b[K\u001b[4;2H\u001b[0m\u001b[K\u001b[5;2H\u001b[0m\u001b[K\u001b[6;2H\u001b[0m\u001b[K\u001b[7;52H\u001b[0m\u001b[K\u001b[8;61H\u001b[0m\u001b[K\u001b[9;63H\u001b[0m\u001b[K\u001b[10;64H\u001b[0m\u001b[K\u001b[11;65H\u001b[0m\u001b[K\u001b[12;65H\u001b[0m\u001b[K\u001b[13;66H\u001b[0m\u001b[K\u001b[14;67H\u001b[0m\u001b[K\u001b[15;67H\u001b[0m\u001b[K\u001b[16;68H\u001b[0m\u001b[K\u001b[17;67H\u001b[0m\u001b[K\u001b[18;67H\u001b[0m\u001b[K\u001b[19;66H\u001b[0m\u001b[K\u001b[20;64H\u001b[0m\u001b[K\u001b[21;61H\u001b[0m\u001b[K\u001b[22;60H\u001b[0m\u001b[K\u001b[23;58H\u001b[0m\u001b[K\u001b[24;2H\u001b[0m\u001b[K\u001b[25;2H\u001b[0m\u001b[K\u001b[29;18H\u001b[0m\u001b[K\u001b[1;1H \u001b[2;1H  \u001b[38;2;99;168;248;49m>_ \u001b[1m\u001b[39;49mOpenAI Codex\u001b[22m\u001b[2m (v0.177.4)\u001b[3;1H\u001b[22m     \u001b[2m/tmp/demo-dir\u001b[4;1H\u001b[22m \u001b[5;1H \u001b[6;1H \u001b[7;1H                                             \u001b[38;2;68;72;80;49m⣀\u001b[38;2;67;71;78;49m⣤\u001b[38;2;67;72;78;49m⣤\u001b[38;2;65;70;77;49m⣤\u001b[38;2;63;68;77;49m⣀\u001b[38;2;58;64;74;49m⣀\u001b[8;1H\u001b[39;49m                                          \u001b[38;2;72;74;80;49m⣠\u001b[38;2;67;70;77;49m⣶\u001b[38;2;63;67;74;49m⣿\u001b[38;2;57;61;70;49m⣿\u001b[38;2;50;56;66;49m⣿\u001b[38;2;52;58;67;49m⣿\u001b[38;2;50;56;66;49m⣿\u001b[38;2;55;60;70;49m⣿\u001b[38;2;61;66;74;49m⣿\u001b[38;2;64;69;77;49m⣿\u001b[38;2;63;68;76;49m⣦\u001b[38;2;70;74;80;49m⣤⣤","\u001b[38;2;68;72;79;49m⣤\u001b[38;2;72;75;80;49m⣤\u001b[38;2;68;73;79;49m⣤\u001b[38;2;62;67;76;49m⣤\u001b[38;2;60;66;76;49m⡀\u001b[9;1H\u001b[39;49m                                        \u001b[38;2;63;69;78;49m⢀\u001b[38;2;67;71;78;49m⣾\u001b[38;2;58;63;71;49m⣿\u001b[38;2;45;53;65;49m⣿\u001b[38;2;43;52;64;49m⠿\u001b[38;2;42;50;62;49m⠋\u001b[38;2;42;49;61;49m⠉\u001b[38;2;42;48;61;49m⠉\u001b[38;2;50;56;67;49m⢉\u001b[38;2;59;64;73;49m⣭\u001b[38;2;60;65;73;49m⣿\u001b[38;2;63;67;75;49m⣿\u001b[38;2;53;59;69;49m⣿\u001b[38;2;49;55;66;49m⣿\u001b[38;2;46;52;64;49m⣿⠿\u001b[38;2;47;54;65;49m⣿⣿\u001b[38;2;55;61;71;49m⣿\u001b[38;2;62;67;76;49m⣿\u001b[38;2;63;68;77;49m⣷\u001b[38;2;59;65;74;49m⣄\u001b[10;1H\u001b[39;49m                                       \u001b[38;2;66;71;80;49m⣀\u001b[38;2;67;71;78;49m⣾\u001b[38;2;55;60;70;49m⣿\u001b[38;2;44;55;67;49m⣿\u001b[38;2;44;56;68;49m⠃\u001b[39;49m \u001b[38;2;65;71;80;49m⣀\u001b[38;2;65;69;78;49m⣴\u001b[38;2;69;73;79;49m⣾\u001b[38;2;61;65;74;49m⣿\u001b[38;2;51;57;68;49m⣿\u001b[38;2;46;53;65;49m⡿\u001b[38;2;42;49;61;49m⠟\u001b[38;2;43;51;63;49m⠋\u001b[39;49m \u001b[38;2;63;69;79;49m⣀\u001b[38;2;56;64;74;49m⡀\u001b[39;49m \u001b[38;2;41;48;60;49m⠈⠙\u001b[38;2;45;51;63;49m⢿\u001b[38;2;53;59;70;49m⣿\u001b[38;2;63;68;76;49m⣿\u001b[38;2;56;62;72;49m⣧\u001b[11;1H\u001b[39;49m                                    \u001b[38;2;66;70;77;49m⣀\u001b[38;2;70;74;80;49m⣶\u001b[38;2;64;69;76;49m⣿\u001b[38;2;59;64;73;49m⣿\u001b[38;2;63;68;76;49m⣿\u001b[38;2;50;56;68;49m⣿\u001b[38;2;46;62;73;49m⡇\u001b[39;49m \u001b[38;2;62;67;77;49m⢸\u001b[38;2;67;71;77;49m⣿\u001b[38;2;51;57;68;49m⣿\u001b[38;2;45;52;64;49m⡿\u001b[38;2;42;49;61;49m⠛\u001b[38;2;43;52;64;49m⠉\u001b[38;2;65;70;80;49m⢀\u001b[38;2;65;70;79;49m⣠\u001b[38;2;70;74;80;49m⣴\u001b[38;2;65;69;77;49m⣿\u001b[38;2;62;67;75;49m⣿\u001b[38;2;64;68;77;49m⣿\u001b[38;2;62;68;77;49m⣷\u001b[38;2;60;66;75;49m⣦\u001b[38;2;58;65;75;49m⣀\u001b[38;2;45;51;63;49m⠈⢻\u001b[38;2;58;64;74;49m⣿\u001b[38;2;63;68;76;49m⣿\u001b[38;2;51;58;70;49m⡇\u001b[12;1H\u001b[39;49m                                   \u001b[38;2;69;73;80;49m⣰\u001b[38;2;64;68;75;49m⣿\u001b[38;2;51;57;68;49m⣿\u001b[38;2;43;52;64;49m⡿\u001b[38;2;47;54;66;49m⢿\u001b[38;2;68;72;79;49m⣿\u001b[38;2;50;57;68;49m⣿\u001b[38;2;46;62;73;49m⡇\u001b[39;49m \u001b[38;2;62;68;77;49m⢸\u001b[38;2;63;67;75;49m","⣿\u001b[38;2;47;58;69;49m⣿\u001b[38;2;68;73;81;49m⢀\u001b[38;2;68;72;81;49m⣤\u001b[38;2;68;72;79;49m⣶\u001b[38;2;70;74;79;49m⣿\u001b[38;2;65;69;77;49m⣿\u001b[38;2;54;61;71;49m⣿\u001b[38;2;46;52;64;49m⠟\u001b[38;2;42;49;61;49m⠛\u001b[38;2;46;52;64;49m⠻\u001b[38;2;49;55;66;49m⣿\u001b[38;2;56;62;71;49m⣿\u001b[38;2;61;66;75;49m⣿\u001b[38;2;63;68;77;49m⣿\u001b[38;2;59;65;74;49m⣮\u001b[38;2;61;67;76;49m⣿\u001b[38;2;67;71;78;49m⣿\u001b[38;2;49;56;68;49m⡷\u001b[13;1H\u001b[39;49m                                  \u001b[38;2;66;71;79;49m⢰\u001b[38;2;68;71;77;49m⣿\u001b[38;2;47;53;65;49m⣿\u001b[38;2;44;56;68;49m⡟\u001b[38;2;45;58;69;49m⠁\u001b[38;2;59;65;75;49m⢸\u001b[38;2;62;67;76;49m⣿\u001b[38;2;51;57;68;49m⣿\u001b[38;2;46;62;73;49m⡇\u001b[39;49m \u001b[38;2;65;70;79;49m⢸\u001b[38;2;69;72;78;49m⣿\u001b[38;2;63;68;76;49m⣿\u001b[38;2;63;67;75;49m⣿\u001b[38;2;56;62;70;49m⣿\u001b[38;2;49;56;67;49m⠿\u001b[38;2;53;59;69;49m⠿\u001b[38;2;56;62;72;49m⣿\u001b[38;2;63;68;76;49m⣿\u001b[38;2;61;68;77;49m⣿\u001b[38;2;63;69;77;49m⣦\u001b[38;2;58;65;75;49m⣄\u001b[38;2;49;63;74;49m⡀\u001b[38;2;41;48;60;49m⠈\u001b[38;2;44;51;63;49m⠛\u001b[38;2;47;53;65;49m⠿\u001b[38;2;52;58;68;49m⣿\u001b[38;2;61;66;75;49m⣿\u001b[38;2;62;67;76;49m⣿\u001b[38;2;56;62;72;49m⣧\u001b[38;2;56;62;73;49m⡀\u001b[14;1H\u001b[39;49m                                  \u001b[38;2;63;68;76;49m⣾\u001b[38;2;60;65;73;49m⣿\u001b[38;2;46;58;69;49m⣿\u001b[38;2;45;60;71;49m⠃\u001b[39;49m \u001b[38;2;59;64;75;49m⢸\u001b[38;2;63;68;77;49m⣿\u001b[38;2;51;58;69;49m⣿\u001b[38;2;46;62;73;49m⡇\u001b[39;49m \u001b[38;2;65;70;79;49m⢸\u001b[38;2;65;69;76;49m⣿\u001b[38;2;48;57;68;49m⣿\u001b[38;2;42;49;61;49m⠋\u001b[38;2;42;50;62;49m⠁\u001b[39;49m  \u001b[38;2;41;48;60;49m⠈\u001b[38;2;43;50;62;49m⠙\u001b[38;2;55;61;71;49m⢻\u001b[38;2;69;73;79;49m⣿\u001b[38;2;64;69;77;49m⣿\u001b[38;2;65;70;78;49m⣿\u001b[38;2;62;67;77;49m⣶\u001b[38;2;59;67;77;49m⣤\u001b[38;2;57;63;73;49m⡀\u001b[39;49m \u001b[38;2;42;49;61;49m⠹\u001b[38;2;51;57;68;49m⢿\u001b[38;2;61;66;75;49m⣿\u001b[38;2;59;65;74;49m⣷\u001b[38;2;49;57;69;49m⡄\u001b[15;1H\u001b[39;49m                                  \u001b[38;2;61;67;76;49m⢸\u001b[38;2;61;66;75;49m⣿\u001b[38;2;48;56;67;49m⣿\u001b[38;2;46;63;74;49m⣇\u001b[39;49m \u001b[38;2;57;63;73;49m⠸\u001b[38;2;62;67;76;49m⣿\u001b[38;2;61;66;75;49m⣿\u001b[38;2;60;66;75;49m⣷\u001b[38;2;58;66;75;49m⣦\u001b[38;2;62;69;78;49m⣼\u001b[38;2;63;68;76;49m⣿\u001b[38;2;47;58;70;49m⣿\u001b[39;49m      \u001b[38;2;59;65;75;49m⢸\u001b[38;2;69;73;79;49m⣿\u001b[38;2;48;55;67;49m⣿\u001b[38;2;47;54;65;49m⠻\u001b[38;2;50;56;68;49m⢿\u001b[38;2;63;68;76;49m⣿\u001b[38;2;64;69;77;49m⣿\u001b[38;2;51;58;70;49m⡇\u001b[39;49m \u001b[38;2;44;51;62;49m⠘\u001b[38;2;52;58;69;49m⣿\u001b[38;2;65;69;77;49m⣿\u001b[38;2;51;58;70;49m⣿\u001b[16;1H\u001b[39;49m                                  \u001b[38;2;52;58;69;49m⠈\u001b[38;2;58;63;73;49m⢿\u001b[38;2;62;67;75;49m⣿\u001b[38;2;54;62;73;49m⣿\u001b[38;2;51;64;74;49m⣦\u001b[38;2;47;63;73;49m⡀\u001b[38;2;42;48;60;49m⠈\u001b[38;2;47;53;65;49m⠛\u001b[38;2;54;60;71;49m⠿\u001b[38;2;58;63;73;49m⣿\u001b[38;2;68;72;78;49m⣿\u001b[38;2;63;68;76;49m⣿\u001b[38;2;53;63;73;49m⣿\u001b[38;2;55;64;74;49m⣄\u001b[38;2;49;63;73;49m⡀\u001b[39;49m  \u001b[38;2;59;65;75;49m⢀\u001b[38;2;63;69;78;49m⣠\u001b[38;2;64;69;78;49m⣼\u001b[38;2;68;72;79;49m⣿\u001b[38;2;48;56;68;49m⣿\u001b[39;49m  \u001b[38;2;58;63;74;49m⣿\u001b[38;2;69;73;79;49m⣿\u001b[38;2;52;58;69;49m⡇\u001b[39;49m  \u001b[38;2;54;60;70;49m⣿\u001b[38;2;67;71;79;49m⣿\u001b[38;2;61;65;74;49m⣿","\u001b[38;2;44;54;66;49m⠇\u001b[17;1H\u001b[39;49m                                    \u001b[38;2;57;63;73;49m⢻\u001b[38;2;67;71;78;49m⣿\u001b[38;2;63;68;76;49m⣿\u001b[38;2;60;66;76;49m⣿\u001b[38;2;57;66;75;49m⣷\u001b[38;2;53;64;74;49m⣦\u001b[38;2;49;63;73;49m⣀\u001b[38;2;41;48;60;49m⠈\u001b[38;2;46;52;64;49m⠙\u001b[38;2;53;59;70;49m⠻\u001b[38;2;58;63;73;49m⣿\u001b[38;2;64;69;77;49m⣿\u001b[38;2;63;69;77;49m⣿\u001b[38;2;61;68;77;49m⣶\u001b[38;2;68;72;80;49m⣶\u001b[38;2;66;71;78;49m⣿\u001b[38;2;63;68;76;49m⣿\u001b[38;2;60;65;73;49m⣿\u001b[38;2;67;71;78;49m⣿\u001b[38;2;48;56;67;49m⣿\u001b[39;49m  \u001b[38;2;58;64;74;49m⣿\u001b[38;2;69;72;79;49m⣿\u001b[38;2;51;57;68;49m⡇\u001b[39;49m \u001b[38;2;58;64;74;49m⣠\u001b[38;2;60;66;76;49m⣿\u001b[38;2;71;74;79;49m⣿\u001b[38;2;48;54;66;49m⣿\u001b[18;1H\u001b[39;49m                                    \u001b[38;2;60;65;75;49m⢸\u001b[38;2;66;71;78;49m⣿\u001b[38;2;48;55;67;49m⣿\u001b[38;2;51;60;71;49m⡿\u001b[38;2;56;62;72;49m⢿\u001b[38;2;61;66;75;49m⣿\u001b[38;2;62;68;77;49m⣿\u001b[38;2;56;65;75;49m⣿\u001b[38;2;55;65;75;49m⣦\u001b[38;2;63;68;78;49m⣠\u001b[38;2;67;71;80;49m⣴\u001b[38;2;63;68;76;49m⣿\u001b[38;2;66;70;77;49m⣿","\u001b[38;2;59;64;73;49m⣿\u001b[38;2;54;59;69;49m⡿\u001b[38;2;47;53;65;49m⠟\u001b[38;2;43;50;62;49m⠋\u001b[38;2;59;65;75;49m⢸\u001b[38;2;68;72;79;49m⣿\u001b[38;2;49;57;68;49m⣿\u001b[39;49m  \u001b[38;2;58;63;74;49m⣿\u001b[38;2;68;72;79;49m⣿\u001b[38;2;49;60;71;49m⣷\u001b[38;2;61;66;76;49m⣴\u001b[38;2;66;71;79;49m⣿\u001b[38;2;70;74;79;49m⣿\u001b[38;2;57;62;71;49m⣿\u001b[38;2;43;51;63;49m⠃\u001b[19;1H\u001b[39;49m                                    \u001b[38;2;58;64;74;49m⠘\u001b[38;2;62;67;76;49m⣿\u001b[38;2;56;62;72;49m⣿\u001b[38;2;46;62;73;49m⣷\u001b[39;49m \u001b[38;2;50;56;68;49m⠈\u001b[38;2;51;57;68;49m⠛\u001b[38;2;55;61;71;49m⢿\u001b[38;2;63;67;76;49m⣿\u001b[38;2;62;67;75;49m⣿\u001b[38;2;53;59;69;49m⣿\u001b[38;2;49;55;67;49m⠿\u001b[38;2;46;53;64;49m⠋\u001b[38;2;42;49;62;49m⠉\u001b[39;49m \u001b[38;2;59;65;75;49m⣠\u001b[38;2;64;69;78;49m⣴\u001b[38;2;66;71;79;49m⣿\u001b[38;2;67;71;79;49m⣿\u001b[38;2;49;57;68;49m⣿\u001b[39;49m  \u001b[38;2;59;65;75;49m⣿\u001b[38;2;69;73;79;49m⣿\u001b[38;2;61;66;76;49m⣿\u001b[38;2;70;74;79;49m⣿\u001b[38;2;59;64;73;49m⣿\u001b[38;2;49;55;67;49m⠟\u001b[38;2;43;50;62;49m⠁\u001b[20;1H\u001b[39;49m                                     ","\u001b[38;2;55;61;71;49m⠻\u001b[38;2;60;65;75;49m⣿\u001b[38;2;61;67;75;49m⣿\u001b[38;2;52;63;74;49m⣿\u001b[38;2;48;63;74;49m⣤\u001b[38;2;48;63;73;49m⣀\u001b[39;49m \u001b[38;2;42;49;61;49m⠈\u001b[38;2;42;48;61;49m⠉\u001b[39;49m \u001b[38;2;60;65;75;49m⢀\u001b[38;2;63;68;78;49m⣤\u001b[38;2;66;71;79;49m⣶\u001b[38;2;68;72;80;49m⣿\u001b[38;2;65;70;78;49m⣿\u001b[38;2;63;67;75;49m⣿\u001b[38;2;57;62;71;49m⠿\u001b[38;2;46;53;65;49m⠟\u001b[38;2;42;49;62;49m⠁\u001b[39;49m \u001b[38;2;58;64;74;49m⣰\u001b[38;2;64;69;78;49m⣿\u001b[38;2;64;68;76;49m⣿\u001b[38;2;46;53;65;49m⡟\u001b[38;2;43;50;62;49m⠋\u001b[38;2;42;49;62;49m⠁\u001b[21;1H\u001b[39;49m                                      \u001b[38;2;56;61;72;49m⠈\u001b[38;2;56;62;72;49m⠿\u001b[38;2;60;65;74;49m⣿\u001b[38;2;63;69;77;49m⣿\u001b[38;2;62;68;76;49m⣿\u001b[38;2;61;68;77;49m⣿\u001b[38;2;64;70;78;49m⣶\u001b[38;2;64;69;78;49m⣾\u001b[38;2;66;71;79;49m⣿\u001b[38;2;70;74;80;49m⣿\u001b[38;2;67;71;78;49m⣿\u001b[38;2;56;62;71;49m⣿\u001b[38;2;49;55;67;49m⠟\u001b[38;2;43;50;62;49m⠋\u001b[38;2;42;50;63;49m⠁\u001b[39;49m  \u001b[38;2;60;65;75;49m⣠\u001b[38;2;61;67;77;49m⣼\u001b[38;2;68;72;80;49m⣿\u001b[38;2;68;71;77;49m⣿\u001b[38;2;50;56;67;49m⡟\u001b[22;1H\u001b[39;49m                                         \u001b[38;2;51;57;68;49m⠙⠛\u001b[38;2;55;60;70;49m⠛\u001b[38;2;57;62;72;49m⠛\u001b[38;2;56;61;70;49m⠻\u001b[38;2;49;55;66;49m⠛\u001b[38;2;57;63;73;49m⢿\u001b[38;2;60;65;74;49m⣿\u001b[38;2;65;70;78;49m⣿\u001b[38;2;59;67;76;49m⣿\u001b[38;2;61;68;77;49m⣿⣷\u001b[38;2;63;69;78;49m⣾\u001b[38;2;66;71;79;49m⣿\u001b[38;2;65;70;78;49m⣿\u001b[38;2;65;69;77;49m⣿\u001b[38;2;52;58;68;49m⡿\u001b[38;2;44;51;63;49m⠏\u001b[23;1H\u001b[39;49m                                                \u001b[38;2;50;56;67;49m⠈⠙\u001b[38;2;55;61;71;49m⠛\u001b[38;2;56;61;70;49m⠿\u001b[38;2;57;62;70;49m⠿\u001b[38;2;55;60;70;49m⠿\u001b[38;2;52;58;68;49m⠿\u001b[38;2;47;53;65;49m⠛\u001b[38;2;42;49;61;49m⠉\u001b[24;1H\u001b[39;49m \u001b[25;1H \u001b[26;1H\u001b[39;48;2;65;69;76m                                                                                                    \u001b[27;1H\u001b[1m›\u001b[22m \u001b[2mAsk Codex to do anything\u001b[22m                                                                          \u001b[28;1H                                                                                                    \u001b[29;1H\u001b[39;49m  \u001b[1m\u001b[38;2;255;255;255;49m?\u001b[22m\u001b[38;2;169;170;173;49m for shortcuts\u001b[39m\u001b[49m\u001b[0m\u001b[27;3H\u001b[?25h","\u001b[?2026l","\u001b[?2026h\u001b[39m\u001b[49m\u001b[0m\u001b[27;3H\u001b[?25h\u001b[?2026l","\u001b[?2026h\u001b[1;1H\u001b[J","\u001b[?25l\u001b[1;2H\u001b[0m\u001b[K\u001b[2;29H\u001b[0m\u001b[K\u001b[3;19H\u001b[0m\u001b[K\u001b[4;2H\u001b[0m\u001b[K\u001b[5;2H\u001b[0m\u001b[K\u001b[6;2H\u001b[0m\u001b[K\u001b[7;52H\u001b[0m\u001b[K\u001b[8;61H\u001b[0m\u001b[K\u001b[9;63H\u001b[0m\u001b[K\u001b[10;64H\u001b[0m\u001b[K\u001b[11;65H\u001b[0m\u001b[K\u001b[12;65H\u001b[0m\u001b[K\u001b[13;66H\u001b[0m\u001b[K\u001b[14;67H\u001b[0m\u001b[K\u001b[15;67H\u001b[0m\u001b[K\u001b[16;68H\u001b[0m\u001b[K\u001b[17;67H\u001b[0m\u001b[K\u001b[18;67H\u001b[0m\u001b[K\u001b[19;66H\u001b[0m\u001b[K\u001b[20;64H\u001b[0m\u001b[K\u001b[21;61H\u001b[0m\u001b[K\u001b[22;60H\u001b[0m\u001b[K\u001b[23;58H\u001b[0m\u001b[K\u001b[24;2H\u001b[0m\u001b[K\u001b[25;2H\u001b[0m\u001b[K\u001b[26;2H\u001b[0m\u001b[K\u001b[30;18H\u001b[0m\u001b[K\u001b[1;1H \u001b[2;1H  \u001b[38;2;99;168;248;49m>_ \u001b[1m\u001b[39;49mOpenAI Codex\u001b[22m\u001b[2m (v0.177.4)\u001b[3;1H\u001b[22m     \u001b[2m/tmp/demo-dir\u001b[4;1H\u001b[22m \u001b[5;1H \u001b[6;1H \u001b[7;1H                                             \u001b[38;2;68;72;80;49m⣀\u001b[38;2;67;71;78;49m⣤\u001b[38;2;67;72;78;49m⣤\u001b[38;2;65;70;77;49m⣤\u001b[38;2;63;68;77;49m⣀\u001b[38;2;58;64;74;49m⣀\u001b[8;1H\u001b[39;49m                                          \u001b[38;2;72;74;80;49m⣠\u001b[38;2;67;70;77;49m⣶\u001b[38;2;63;67;74;49m⣿\u001b[38;2;57;61;70;49m⣿\u001b[38;2;50;56;66;49m⣿\u001b[38;2;52;58;67;49m⣿\u001b[38;2;50;56;66;49m⣿\u001b[38;2;55;60;70;49m⣿\u001b[38;2;61;66;74;49m⣿\u001b[38;2;64;69;77;49m⣿\u001b[38;2;63;68;76;49m⣦","\u001b[38;2;70;74;80;49m⣤⣤\u001b[38;2;68;72;79;49m⣤\u001b[38;2;72;75;80;49m⣤\u001b[38;2;68;73;79;49m⣤\u001b[38;2;62;67;76;49m⣤\u001b[38;2;60;66;76;49m⡀\u001b[9;1H\u001b[39;49m                                        \u001b[38;2;63;69;78;49m⢀\u001b[38;2;67;71;78;49m⣾\u001b[38;2;58;63;71;49m⣿\u001b[38;2;45;53;65;49m⣿\u001b[38;2;43;52;64;49m⠿\u001b[38;2;42;50;62;49m⠋\u001b[38;2;42;49;61;49m⠉\u001b[38;2;42;48;61;49m⠉\u001b[38;2;50;56;67;49m⢉\u001b[38;2;59;64;73;49m⣭\u001b[38;2;60;65;73;49m⣿\u001b[38;2;63;67;75;49m⣿\u001b[38;2;53;59;69;49m⣿\u001b[38;2;49;55;66;49m⣿\u001b[38;2;46;52;64;49m⣿⠿\u001b[38;2;47;54;65;49m⣿⣿\u001b[38;2;55;61;71;49m⣿\u001b[38;2;62;67;76;49m⣿\u001b[38;2;63;68;77;49m⣷\u001b[38;2;59;65;74;49m⣄\u001b[10;1H\u001b[39;49m                                       \u001b[38;2;66;71;80;49m⣀\u001b[38;2;67;71;78;49m⣾\u001b[38;2;55;60;70;49m⣿\u001b[38;2;44;55;67;49m⣿\u001b[38;2;44;56;68;49m⠃\u001b[39;49m \u001b[38;2;65;71;80;49m⣀\u001b[38;2;65;69;78;49m⣴\u001b[38;2;69;73;79;49m⣾\u001b[38;2;61;65;74;49m⣿\u001b[38;2;51;57;68;49m⣿\u001b[38;2;46;53;65;49m⡿\u001b[38;2;42;49;61;49m⠟\u001b[38;2;43;51;63;49m⠋\u001b[39;49m \u001b[38;2;63;69;79;49m⣀\u001b[38;2;56;64;74;49m","⡀\u001b[39;49m \u001b[38;2;41;48;60;49m⠈⠙\u001b[38;2;45;51;63;49m⢿\u001b[38;2;53;59;70;49m⣿\u001b[38;2;63;68;76;49m⣿\u001b[38;2;56;62;72;49m⣧\u001b[11;1H\u001b[39;49m                                    \u001b[38;2;66;70;77;49m⣀\u001b[38;2;70;74;80;49m⣶\u001b[38;2;64;69;76;49m⣿\u001b[38;2;59;64;73;49m⣿\u001b[38;2;63;68;76;49m⣿\u001b[38;2;50;56;68;49m⣿\u001b[38;2;46;62;73;49m⡇\u001b[39;49m \u001b[38;2;62;67;77;49m⢸\u001b[38;2;67;71;77;49m⣿\u001b[38;2;51;57;68;49m⣿\u001b[38;2;45;52;64;49m⡿\u001b[38;2;42;49;61;49m⠛\u001b[38;2;43;52;64;49m⠉\u001b[38;2;65;70;80;49m⢀\u001b[38;2;65;70;79;49m⣠\u001b[38;2;70;74;80;49m⣴\u001b[38;2;65;69;77;49m⣿\u001b[38;2;62;67;75;49m⣿\u001b[38;2;64;68;77;49m⣿\u001b[38;2;62;68;77;49m⣷\u001b[38;2;60;66;75;49m⣦\u001b[38;2;58;65;75;49m⣀\u001b[38;2;45;51;63;49m⠈⢻\u001b[38;2;58;64;74;49m⣿\u001b[38;2;63;68;76;49m⣿\u001b[38;2;51;58;70;49m⡇\u001b[12;1H\u001b[39;49m                                   \u001b[38;2;69;73;80;49m⣰\u001b[38;2;64;68;75;49m⣿\u001b[38;2;51;57;68;49m⣿\u001b[38;2;43;52;64;49m⡿\u001b[38;2;47;54;66;49m⢿\u001b[38;2;68;72;79;49m⣿\u001b[38;2;50;57;68;49m⣿\u001b[38;2;46;62;73;49m⡇\u001b[39;49m \u001b[38;2;62;68;77;49m⢸","\u001b[38;2;63;67;75;49m⣿\u001b[38;2;47;58;69;49m⣿\u001b[38;2;68;73;81;49m⢀\u001b[38;2;68;72;81;49m⣤\u001b[38;2;68;72;79;49m⣶\u001b[38;2;70;74;79;49m⣿\u001b[38;2;65;69;77;49m⣿\u001b[38;2;54;61;71;49m⣿\u001b[38;2;46;52;64;49m⠟\u001b[38;2;42;49;61;49m⠛\u001b[38;2;46;52;64;49m⠻\u001b[38;2;49;55;66;49m⣿\u001b[38;2;56;62;71;49m⣿\u001b[38;2;61;66;75;49m⣿\u001b[38;2;63;68;77;49m⣿\u001b[38;2;59;65;74;49m⣮\u001b[38;2;61;67;76;49m⣿\u001b[38;2;67;71;78;49m⣿\u001b[38;2;49;56;68;49m⡷\u001b[13;1H\u001b[39;49m                                  \u001b[38;2;66;71;79;49m⢰\u001b[38;2;68;71;77;49m⣿\u001b[38;2;47;53;65;49m⣿\u001b[38;2;44;56;68;49m⡟\u001b[38;2;45;58;69;49m⠁\u001b[38;2;59;65;75;49m⢸\u001b[38;2;62;67;76;49m⣿\u001b[38;2;51;57;68;49m⣿\u001b[38;2;46;62;73;49m⡇\u001b[39;49m \u001b[38;2;65;70;79;49m⢸\u001b[38;2;69;72;78;49m⣿\u001b[38;2;63;68;76;49m⣿\u001b[38;2;63;67;75;49m⣿\u001b[38;2;56;62;70;49m⣿\u001b[38;2;49;56;67;49m⠿\u001b[38;2;53;59;69;49m⠿\u001b[38;2;56;62;72;49m⣿\u001b[38;2;63;68;76;49m⣿\u001b[38;2;61;68;77;49m⣿\u001b[38;2;63;69;77;49m⣦\u001b[38;2;58;65;75;49m⣄\u001b[38;2;49;63;74;49m⡀\u001b[38;2;41;48;60;49m⠈\u001b[38;2;44;51;63;49m⠛\u001b[38;2;47;53;65;49m⠿\u001b[38;2;52;58;68;49m⣿\u001b[38;2;61;66;75;49m⣿\u001b[38;2;62;67;76;49m⣿\u001b[38;2;56;62;72;49m⣧\u001b[38;2;56;62;73;49m⡀\u001b[14;1H\u001b[39;49m                                  \u001b[38;2;63;68;76;49m⣾\u001b[38;2;60;65;73;49m⣿\u001b[38;2;46;58;69;49m⣿\u001b[38;2;45;60;71;49m⠃\u001b[39;49m \u001b[38;2;59;64;75;49m⢸\u001b[38;2;63;68;77;49m⣿\u001b[38;2;51;58;69;49m⣿\u001b[38;2;46;62;73;49m⡇\u001b[39;49m \u001b[38;2;65;70;79;49m⢸\u001b[38;2;65;69;76;49m⣿\u001b[38;2;48;57;68;49m⣿\u001b[38;2;42;49;61;49m⠋\u001b[38;2;42;50;62;49m⠁\u001b[39;49m  \u001b[38;2;41;48;60;49m⠈\u001b[38;2;43;50;62;49m⠙\u001b[38;2;55;61;71;49m⢻\u001b[38;2;69;73;79;49m⣿\u001b[38;2;64;69;77;49m⣿\u001b[38;2;65;70;78;49m⣿\u001b[38;2;62;67;77;49m⣶\u001b[38;2;59;67;77;49m⣤\u001b[38;2;57;63;73;49m⡀\u001b[39;49m \u001b[38;2;42;49;61;49m⠹\u001b[38;2;51;57;68;49m⢿\u001b[38;2;61;66;75;49m⣿\u001b[38;2;59;65;74;49m⣷\u001b[38;2;49;57;69;49m⡄\u001b[15;1H\u001b[39;49m                                  \u001b[38;2;61;67;76;49m⢸\u001b[38;2;61;66;75;49m⣿\u001b[38;2;48;56;67;49m⣿\u001b[38;2;46;63;74;49m⣇\u001b[39;49m \u001b[38;2;57;63;73;49m⠸\u001b[38;2;62;67;76;49m⣿\u001b[38;2;61;66;75;49m⣿\u001b[38;2;60;66;75;49m⣷\u001b[38;2;58;66;75;49m⣦\u001b[38;2;62;69;78;49m⣼\u001b[38;2;63;68;76;49m⣿\u001b[38;2;47;58;70;49m⣿\u001b[39;49m      \u001b[38;2;59;65;75;49m⢸\u001b[38;2;69;73;79;49m⣿\u001b[38;2;48;55;67;49m⣿\u001b[38;2;47;54;65;49m⠻\u001b[38;2;50;56;68;49m⢿\u001b[38;2;63;68;76;49m⣿\u001b[38;2;64;69;77;49m⣿\u001b[38;2;51;58;70;49m⡇\u001b[39;49m \u001b[38;2;44;51;62;49m⠘\u001b[38;2;52;58;69;49m⣿\u001b[38;2;65;69;77;49m⣿\u001b[38;2;51;58;70;49m⣿\u001b[16;1H\u001b[39;49m                                  \u001b[38;2;52;58;69;49m⠈\u001b[38;2;58;63;73;49m⢿\u001b[38;2;62;67;75;49m⣿\u001b[38;2;54;62;73;49m⣿\u001b[38;2;51;64;74;49m⣦\u001b[38;2;47;63;73;49m⡀\u001b[38;2;42;48;60;49m⠈\u001b[38;2;47;53;65;49m⠛\u001b[38;2;54;60;71;49m⠿\u001b[38;2;58;63;73;49m⣿\u001b[38;2;68;72;78;49m⣿\u001b[38;2;63;68;76;49m⣿\u001b[38;2;53;63;73;49m⣿\u001b[38;2;55;64;74;49m⣄\u001b[38;2;49;63;73;49m⡀\u001b[39;49m  \u001b[38;2;59;65;75;49m⢀\u001b[38;2;63;69;78;49m⣠\u001b[38;2;64;69;78;49m⣼\u001b[38;2;68;72;79;49m⣿\u001b[38;2;48;56;68;49m⣿\u001b[39;49m  \u001b[38;2;58;63;74;49m⣿\u001b[38;2;69;73;79;49m⣿\u001b[38;2;52;58;69;49m⡇\u001b[39;49m  \u001b[38;2;54;60;70;49m⣿\u001b[38;2;67;71;79;49m⣿\u001b[38;2;61;65;74;49m⣿","\u001b[38;2;44;54;66;49m⠇\u001b[17;1H\u001b[39;49m                                    \u001b[38;2;57;63;73;49m⢻\u001b[38;2;67;71;78;49m⣿\u001b[38;2;63;68;76;49m⣿\u001b[38;2;60;66;76;49m⣿\u001b[38;2;57;66;75;49m⣷\u001b[38;2;53;64;74;49m⣦\u001b[38;2;49;63;73;49m⣀\u001b[38;2;41;48;60;49m⠈\u001b[38;2;46;52;64;49m⠙\u001b[38;2;53;59;70;49m⠻\u001b[38;2;58;63;73;49m⣿\u001b[38;2;64;69;77;49m⣿\u001b[38;2;63;69;77;49m⣿\u001b[38;2;61;68;77;49m⣶\u001b[38;2;68;72;80;49m⣶\u001b[38;2;66;71;78;49m⣿\u001b[38;2;63;68;76;49m⣿\u001b[38;2;60;65;73;49m⣿\u001b[38;2;67;71;78;49m⣿\u001b[38;2;48;56;67;49m⣿\u001b[39;49m  \u001b[38;2;58;64;74;49m⣿\u001b[38;2;69;72;79;49m⣿\u001b[38;2;51;57;68;49m⡇\u001b[39;49m \u001b[38;2;58;64;74;49m⣠\u001b[38;2;60;66;76;49m⣿\u001b[38;2;71;74;79;49m⣿\u001b[38;2;48;54;66;49m⣿\u001b[18;1H\u001b[39;49m                                    \u001b[38;2;60;65;75;49m⢸\u001b[38;2;66;71;78;49m⣿\u001b[38;2;48;55;67;49m⣿\u001b[38;2;51;60;71;49m⡿\u001b[38;2;56;62;72;49m⢿\u001b[38;2;61;66;75;49m⣿\u001b[38;2;62;68;77;49m⣿\u001b[38;2;56;65;75;49m⣿\u001b[38;2;55;65;75;49m⣦\u001b[38;2;63;68;78;49m⣠\u001b[38;2;67;71;80;49m⣴\u001b[38;2;63;68;76;49m⣿\u001b[38;2;66;70;77;49m⣿","\u001b[38;2;59;64;73;49m⣿\u001b[38;2;54;59;69;49m⡿\u001b[38;2;47;53;65;49m⠟\u001b[38;2;43;50;62;49m⠋\u001b[38;2;59;65;75;49m⢸\u001b[38;2;68;72;79;49m⣿\u001b[38;2;49;57;68;49m⣿\u001b[39;49m  \u001b[38;2;58;63;74;49m⣿\u001b[38;2;68;72;79;49m⣿\u001b[38;2;49;60;71;49m⣷\u001b[38;2;61;66;76;49m⣴\u001b[38;2;66;71;79;49m⣿\u001b[38;2;70;74;79;49m⣿\u001b[38;2;57;62;71;49m⣿\u001b[38;2;43;51;63;49m⠃\u001b[19;1H\u001b[39;49m                                    \u001b[38;2;58;64;74;49m⠘\u001b[38;2;62;67;76;49m⣿\u001b[38;2;56;62;72;49m⣿\u001b[38;2;46;62;73;49m⣷\u001b[39;49m \u001b[38;2;50;56;68;49m⠈\u001b[38;2;51;57;68;49m⠛\u001b[38;2;55;61;71;49m⢿\u001b[38;2;63;67;76;49m⣿\u001b[38;2;62;67;75;49m⣿\u001b[38;2;53;59;69;49m⣿\u001b[38;2;49;55;67;49m⠿\u001b[38;2;46;53;64;49m⠋\u001b[38;2;42;49;62;49m⠉\u001b[39;49m \u001b[38;2;59;65;75;49m⣠\u001b[38;2;64;69;78;49m⣴\u001b[38;2;66;71;79;49m⣿\u001b[38;2;67;71;79;49m⣿\u001b[38;2;49;57;68;49m⣿\u001b[39;49m  \u001b[38;2;59;65;75;49m⣿\u001b[38;2;69;73;79;49m⣿\u001b[38;2;61;66;76;49m⣿\u001b[38;2;70;74;79;49m⣿\u001b[38;2;59;64;73;49m⣿\u001b[38;2;49;55;67;49m⠟\u001b[38;2;43;50;62;49m⠁\u001b[20;1H\u001b[39;49m                                     ","\u001b[38;2;55;61;71;49m⠻\u001b[38;2;60;65;75;49m⣿\u001b[38;2;61;67;75;49m⣿\u001b[38;2;52;63;74;49m⣿\u001b[38;2;48;63;74;49m⣤\u001b[38;2;48;63;73;49m⣀\u001b[39;49m \u001b[38;2;42;49;61;49m⠈\u001b[38;2;42;48;61;49m⠉\u001b[39;49m \u001b[38;2;60;65;75;49m⢀\u001b[38;2;63;68;78;49m⣤\u001b[38;2;66;71;79;49m⣶\u001b[38;2;68;72;80;49m⣿\u001b[38;2;65;70;78;49m⣿\u001b[38;2;63;67;75;49m⣿\u001b[38;2;57;62;71;49m⠿\u001b[38;2;46;53;65;49m⠟\u001b[38;2;42;49;62;49m⠁\u001b[39;49m \u001b[38;2;58;64;74;49m⣰\u001b[38;2;64;69;78;49m⣿\u001b[38;2;64;68;76;49m⣿\u001b[38;2;46;53;65;49m⡟\u001b[38;2;43;50;62;49m⠋\u001b[38;2;42;49;62;49m⠁\u001b[21;1H\u001b[39;49m                                      \u001b[38;2;56;61;72;49m⠈\u001b[38;2;56;62;72;49m⠿\u001b[38;2;60;65;74;49m⣿\u001b[38;2;63;69;77;49m⣿\u001b[38;2;62;68;76;49m⣿\u001b[38;2;61;68;77;49m⣿\u001b[38;2;64;70;78;49m⣶\u001b[38;2;64;69;78;49m⣾\u001b[38;2;66;71;79;49m⣿\u001b[38;2;70;74;80;49m⣿\u001b[38;2;67;71;78;49m⣿\u001b[38;2;56;62;71;49m⣿\u001b[38;2;49;55;67;49m⠟\u001b[38;2;43;50;62;49m⠋\u001b[38;2;42;50;63;49m⠁\u001b[39;49m  \u001b[38;2;60;65;75;49m⣠\u001b[38;2;61;67;77;49m⣼\u001b[38;2;68;72;80;49m⣿\u001b[38;2;68;71;77;49m⣿\u001b[38;2;50;56;67;49m⡟\u001b[22;1H\u001b[39;49m                                         \u001b[38;2;51;57;68;49m⠙⠛\u001b[38;2;55;60;70;49m⠛\u001b[38;2;57;62;72;49m⠛\u001b[38;2;56;61;70;49m⠻\u001b[38;2;49;55;66;49m⠛\u001b[38;2;57;63;73;49m⢿\u001b[38;2;60;65;74;49m⣿\u001b[38;2;65;70;78;49m⣿\u001b[38;2;59;67;76;49m⣿\u001b[38;2;61;68;77;49m⣿⣷\u001b[38;2;63;69;78;49m⣾\u001b[38;2;66;71;79;49m⣿\u001b[38;2;65;70;78;49m⣿\u001b[38;2;65;69;77;49m⣿\u001b[38;2;52;58;68;49m⡿\u001b[38;2;44;51;63;49m⠏\u001b[23;1H\u001b[39;49m                                                \u001b[38;2;50;56;67;49m⠈⠙\u001b[38;2;55;61;71;49m⠛\u001b[38;2;56;61;70;49m⠿\u001b[38;2;57;62;70;49m⠿\u001b[38;2;55;60;70;49m⠿\u001b[38;2;52;58;68;49m⠿\u001b[38;2;47;53;65;49m⠛\u001b[38;2;42;49;61;49m⠉\u001b[24;1H\u001b[39;49m \u001b[25;1H \u001b[26;1H \u001b[27;1H\u001b[39;48;2;65;69;76m                                                                                                    \u001b[28;1H\u001b[1m›\u001b[22m \u001b[2mAsk Codex to do anything\u001b[22m                                                                          \u001b[29;1H                                                                                                    \u001b[30;1H\u001b[39;49m  \u001b[1m\u001b[38;2;255;255;255;49m?\u001b[22m\u001b[38;2;169;170;173;49m for shortcuts\u001b[39m\u001b[49m\u001b[0m\u001b[28;3H\u001b[?25h\u001b[?2026l","\u001b[?2026h\u001b[39m\u001b[49m\u001b[0m\u001b[28;3H\u001b[?25h\u001b[?2026l","\u001b[?2026h\u001b[39m\u001b[49m\u001b[0m\u001b[28;3H\u001b[?25h\u001b[?2026l","\u001b[?2026h\u001b[39m\u001b[49m\u001b[0m\u001b[28;3H\u001b[?25h\u001b[?2026l","\u001b[?2026h\u001b[39m\u001b[49m\u001b[0m\u001b[28;3H\u001b[?25h\u001b[?2026l","\u001b[?2026h\u001b[39m\u001b[49m\u001b[0m\u001b[28;3H\u001b[?25h\u001b[?2026l","\u001b[?2026h\u001b[39m\u001b[49m\u001b[0m\u001b[28;3H\u001b[?25h\u001b[?2026l","\u001b[?2026h\u001b[39m\u001b[49m\u001b[0m\u001b[28;3H\u001b[?25h\u001b[?2026l","\u001b[?2026h\u001b[39m\u001b[49m\u001b[0m\u001b[28;3H\u001b[?25h\u001b[?2026l","\u001b[?2026h\u001b[39m\u001b[49m\u001b[0m\u001b[28;3H\u001b[?25h\u001b[?2026l","\u001b[?2026h\u001b[39m\u001b[49m\u001b[0m\u001b[28;3H\u001b[?25h\u001b[?2026l","\u001b[?2026h\u001b[39m\u001b[49m\u001b[0m\u001b[28;3H\u001b[?25h\u001b[?2026l","\u001b[?2026h\u001b[39m\u001b[49m\u001b[0m\u001b[28;3H\u001b[?25h\u001b[?2026l","\u001b[?2026h\u001b[39m\u001b[49m\u001b[0m\u001b[28;3H\u001b[?25h\u001b[?2026l","\u001b]0;t607-rec\u0007"];

  it("verifies Codex real SIGWINCH redraw has NO CSI 2J yet restores base screen via ground-truth verification", async () => {
    // Prove empirically why relying on CSI 2J fails on Codex:
    expect(CODEX_LUNA_LOW_NUDGE.join("").includes("\x1b[2J")).toBe(false);
    expect(CLAUDE_HAIKU_LOW_NUDGE.join("").includes("\x1b[2J")).toBe(true);

    for (const [label, chunks] of [
      ["claude-haiku-low", CLAUDE_HAIKU_LOW_NUDGE],
      ["codex-luna-low", CODEX_LUNA_LOW_NUDGE],
    ] as const) {
      const refVt = await GhosttyVt.create(100, 30);
      const webVt = await GhosttyVt.create(100, 30);
      try {
        const gate = new FrameGate();
        // Web VT begins with truncated joiner replay (baseMissing = true)
        const trunc = CLEAR_JOINER_HISTORY + "\x1b[?2026h\x1b[29;16H2\x1b[?2026l";
        gate.enqueue(trunc, true);
        webVt.write(trunc);
        expect(gate.isBaseMissing, label).toBe(true);

        // Replay real recorded rows-1 -> rows SIGWINCH chunks into both VTs
        for (const chunk of chunks) {
          refVt.write(chunk);
          gate.enqueue(chunk, true);
          webVt.write(chunk);
        }
        // FrameGate does NOT prematurely clear baseMissing on CSI 2J alone
        expect(gate.isBaseMissing, label).toBe(true);
        // Ground-truth comparison against authoritative screen matches row-by-row and clears baseMissing
        const refRows = dumpVtRows(refVt, 100, 30);
        const webRows = dumpVtRows(webVt, 100, 30);
        expect(screensMatchAuthoritative(webRows, refRows.join("\n")), label).toBe(true);
        gate.clearBaseMissing();
        expect(gate.isBaseMissing, label).toBe(false);
      } finally {
        refVt.dispose();
        webVt.dispose();
      }
    }
  });
});
