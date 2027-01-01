import { afterAll, afterEach, beforeAll, describe, expect, it } from "bun:test";
import { readFileSync } from "node:fs";
import { join } from "node:path";
import { act, createElement } from "react";
import { createRoot } from "react-dom/client";
import { Window } from "happy-dom";
import { Unplug } from "lucide-react";
import { draftIsEmpty, EMPTY_DRAFT, type InputDraft } from "../lib/draft.ts";
import { t as tr } from "../lib/i18n.ts";
import type { GhosttyFit, GhosttyTerminal } from "../lib/ghostty/terminal.ts";
import { FrameGate } from "../lib/inputRow.ts";
import { NO_STICKY_MODIFIERS } from "../lib/keys.ts";
import { MachineSessionRegistry } from "../lib/machineSession.ts";
import { openPage } from "../lib/page.fixture.ts";
import { hyperlinkFilter } from "../lib/terminalFileLinks.ts";
import { useTerminalMount, type TerminalMountDeps } from "../lib/useTerminalMount.ts";

const PANE_TERMINAL_PATH = join(import.meta.dir, "PaneTerminal.tsx");
const PANE_TERMINAL_CSS_PATH = join(import.meta.dir, "PaneTerminal.css");

const KEYS = {
  held: "Input held:",
  send: "Send held input",
  sendLabel: "Send held input",
  discard: "Discard held input",
  discardLabel: "Discard held input",
  truncated: "Some input could not be held and was left out.",
  leftOut: "An Enter or line break was left out: Send never presses Enter.",
};

function renderDraftBanner(props: {
  paneId: string | null;
  chatView?: boolean;
  ended?: boolean;
  noticesDocked?: boolean;
  draft: InputDraft;
  inputReady?: boolean;
  observing?: boolean;
  secretActive?: boolean;
  held?: boolean;
  onSend?: () => void;
  onDiscard?: () => void;
}) {
  const { paneId, chatView = false, ended = false, noticesDocked = false, draft, inputReady = true, observing = false, secretActive = false, held = false, onSend = () => {}, onDiscard = () => {} } = props;
  return createElement(
    "div",
    { className: "terminal-surface" },
    createElement("div", { className: "pane-terminal" }),
    paneId !== null && !chatView && !ended && !draftIsEmpty(draft) && !noticesDocked
      ? createElement(
        "div",
        { className: "terminal-banner terminal-banner-warning terminal-banner-draft", role: "status" },
        createElement(Unplug, { "aria-hidden": true }),
        createElement("span", null, tr(KEYS.held)),
        draft.text.length > 0 ? createElement("code", { className: "draft-text", title: draft.text }, draft.text) : null,
        createElement(
          "span",
          { className: "draft-actions" },
          createElement("button", { type: "button", className: "btn draft-send", "aria-label": tr(KEYS.sendLabel), disabled: draft.text.length === 0 || !inputReady || observing || secretActive || held, onClick: onSend }, tr(KEYS.send)),
          createElement("button", { type: "button", className: "btn btn-ghost draft-discard", "aria-label": tr(KEYS.discardLabel), onClick: onDiscard }, tr(KEYS.discard)),
        ),
        draft.truncated ? createElement("span", { className: "draft-truncated" }, tr(KEYS.truncated)) : null,
        draft.leftOut ? createElement("span", { className: "draft-truncated" }, tr(KEYS.leftOut)) : null,
      )
      : null,
  );
}

describe("PaneTerminal draft banner", () => {
  let win: Window;
  let host: HTMLDivElement | null = null;
  const savedGlobals: Record<string, unknown> = {};

  beforeAll(() => {
    win = new Window();
    for (const key of ["window", "document", "HTMLElement", "HTMLButtonElement", "Event", "MouseEvent", "IS_REACT_ACT_ENVIRONMENT"]) {
      savedGlobals[key] = (globalThis as Record<string, unknown>)[key];
    }
    Object.assign(globalThis, {
      window: win,
      document: win.document,
      HTMLElement: win.HTMLElement,
      HTMLButtonElement: win.HTMLButtonElement,
      Event: win.Event,
      MouseEvent: win.MouseEvent,
      IS_REACT_ACT_ENVIRONMENT: true,
    });
  });

  afterAll(() => {
    for (const [key, value] of Object.entries(savedGlobals)) {
      if (value === undefined) delete (globalThis as Record<string, unknown>)[key];
      else (globalThis as Record<string, unknown>)[key] = value;
    }
  });

  afterEach(() => {
    host?.remove();
    host = null;
  });

  it("mounts .terminal-banner-draft inside .terminal-surface with warning style, Unplug, visible label, and text buttons", () => {
    const src = readFileSync(PANE_TERMINAL_PATH, "utf8");
    const surfaceIdx = src.indexOf('<div className="terminal-surface">');
    const bannerIdx = src.indexOf('className="terminal-banner terminal-banner-warning terminal-banner-draft"');
    expect(surfaceIdx).toBeGreaterThan(-1);
    expect(bannerIdx).toBeGreaterThan(surfaceIdx);
    expect(src).not.toContain('className="draft-held"');
    expect(src).toContain("!chatView && !ended && !draftIsEmpty(draft) && !noticesDocked");
    expect(src).toMatch(/<span>\{t\("Input held:"\)\}<\/span>/);
    expect(src).toContain("disabled={draft.text.length === 0 || !inputReady || observing || secretActive || held}");
    expect(src).toContain("warning: true, mark: <Unplug />");
    expect(src).not.toMatch(/<span className="visually-hidden">\{t\("Input held:"\)\}<\/span>/);

    const css = readFileSync(PANE_TERMINAL_CSS_PATH, "utf8");
    expect(css).toContain("position: absolute;");
    expect(css).toContain("bottom: var(--space-2);");
    expect(css).toContain("z-index: calc(var(--z-banner) + 1);");
  });

  it("renders visible held input banner with Send disabled when not ready, enabled when ready, and handles Discard", async () => {
    host = document.createElement("div");
    document.body.appendChild(host);
    const root = createRoot(host);
    let sent = 0;
    let discarded = 0;

    await act(async () => {
      root.render(renderDraftBanner({
        paneId: "p1",
        draft: { text: "echo hi", truncated: false, leftOut: true },
        inputReady: false,
        onSend: () => { sent++; },
        onDiscard: () => { discarded++; },
      }));
    });
    const banner = host.querySelector(".terminal-surface > .terminal-banner-draft");
    expect(banner).not.toBeNull();
    expect(banner!.classList.contains("terminal-banner-warning")).toBe(true);
    expect(banner!.querySelector("svg")).not.toBeNull();
    expect(banner!.textContent).toContain(tr(KEYS.held));
    expect(banner!.textContent).toContain("echo hi");
    expect(banner!.querySelector(".visually-hidden")).toBeNull();
    const sendBtn = banner!.querySelector<HTMLButtonElement>(".draft-send")!;
    const discardBtn = banner!.querySelector<HTMLButtonElement>(".draft-discard")!;
    expect(sendBtn.disabled).toBe(true);
    expect(sendBtn.textContent).toBe(tr(KEYS.send));
    expect(discardBtn.textContent).toBe(tr(KEYS.discard));

    await act(async () => {
      root.render(renderDraftBanner({
        paneId: "p1",
        draft: { text: "echo hi", truncated: false, leftOut: false },
        inputReady: true,
        onSend: () => { sent++; },
        onDiscard: () => { discarded++; },
      }));
    });
    expect(host.querySelector<HTMLButtonElement>(".draft-send")!.disabled).toBe(false);
    await act(async () => { host!.querySelector<HTMLButtonElement>(".draft-send")!.click(); });
    await act(async () => { host!.querySelector<HTMLButtonElement>(".draft-discard")!.click(); });
    expect(sent).toBe(1);
    expect(discarded).toBe(1);
    await act(async () => { root.unmount(); });
  });

  it("hides banner when empty, ended, chatView, or noticesDocked", async () => {
    host = document.createElement("div");
    document.body.appendChild(host);
    const root = createRoot(host);
    for (const props of [
      { paneId: "p1", draft: EMPTY_DRAFT },
      { paneId: "p1", draft: { text: "a", truncated: false, leftOut: false }, ended: true },
      { paneId: "p1", draft: { text: "a", truncated: false, leftOut: false }, chatView: true },
      { paneId: "p1", draft: { text: "a", truncated: false, leftOut: false }, noticesDocked: true },
    ]) {
      await act(async () => { root.render(renderDraftBanner(props)); });
      expect(host.querySelector(".terminal-banner-draft")).toBeNull();
    }
    await act(async () => { root.unmount(); });
  });

  async function withRealMount(opts: { coarse?: boolean; secret?: string | null }, run: (ctx: { ws: { sent: { type: string; text?: string; pane_id?: string }[]; receive: (m: unknown) => void; open: () => void }; term: GhosttyTerminal; socket: NonNullable<TerminalMountDeps["socketRef"]["current"]>; doc: Document; win: Window; errors: string[]; getDraft: () => InputDraft; setVisibility: (v: "visible" | "hidden") => void }) => Promise<void>) {
    class FakeWS {
      static CONNECTING = 0; static OPEN = 1; static CLOSING = 2; static CLOSED = 3; static all: FakeWS[] = [];
      readyState = 0; sent: { type: string; text?: string; pane_id?: string }[] = []; listeners = new Map<string, ((e: unknown) => void)[]>();
      constructor(public url: string) { FakeWS.all.push(this); }
      addEventListener(t: string, fn: (e: unknown) => void) { this.listeners.set(t, [...(this.listeners.get(t) ?? []), fn]); }
      send(s: string) { this.sent.push(JSON.parse(s)); }
      close() { this.readyState = 3; }
      open() { this.readyState = 1; for (const fn of this.listeners.get("open") ?? []) fn({}); }
      receive(m: unknown) { const data = JSON.stringify(m); for (const fn of this.listeners.get("message") ?? []) fn({ data }); }
    }
    const page = await openPage("http://localhost/");
    const saved = new Map<string, PropertyDescriptor | undefined>();
    const sessions = new MachineSessionRegistry();
    const raf = (cb: FrameRequestCallback) => setTimeout(() => cb(performance.now()), 0) as unknown as number;
    const caf = (id: number) => clearTimeout(id);
    let visibility: "visible" | "hidden" = "visible";
    Object.defineProperty(page.window.navigator, "platform", { configurable: true, value: "Linux" });
    Object.defineProperty(page.window.document, "visibilityState", { configurable: true, get: () => visibility });
    Object.defineProperty(page.window.document, "hasFocus", { configurable: true, value: () => true });
    for (const [k, v] of Object.entries({ WebSocket: FakeWS, requestAnimationFrame: raf, cancelAnimationFrame: caf, localStorage: page.window.localStorage, sessionStorage: page.window.sessionStorage, HTMLElement: page.window.HTMLElement, HTMLDivElement: page.window.HTMLDivElement, HTMLInputElement: page.window.HTMLInputElement, HTMLTextAreaElement: page.window.HTMLTextAreaElement, Element: page.window.Element, Node: page.window.Node, Event: page.window.Event, CustomEvent: page.window.CustomEvent, KeyboardEvent: page.window.KeyboardEvent, MouseEvent: page.window.MouseEvent, PointerEvent: page.window.PointerEvent, WheelEvent: page.window.WheelEvent, InputEvent: page.window.InputEvent, CompositionEvent: page.window.CompositionEvent, ResizeObserver: page.window.ResizeObserver })) {
      saved.set(k, Object.getOwnPropertyDescriptor(globalThis, k));
      Object.defineProperty(globalThis, k, { configurable: true, value: v });
    }
    try {
      const el = document.createElement("div"); el.className = "pane-terminal"; page.container.appendChild(el);
      const r = <T,>(c: T) => ({ current: c }); const n = () => {};
      const termRef = r<GhosttyTerminal | null>(null); const socketRef = r<TerminalMountDeps["socketRef"]["current"]>(null);
      const errors: string[] = []; const secretRef = r<string | null>(opts.secret ?? null); const releasedRef = r(false);
      let draft: InputDraft = EMPTY_DRAFT;
      const setDraft: Parameters<typeof useTerminalMount>[0]["setDraft"] = (u) => { draft = typeof u === "function" ? u(draft) : u; };
      function H() {
        useTerminalMount({ activeRef: r(true), agentRef: r(null), barKeyRef: r(null), baseFontRef: r(13), pinchingRef: r(false), cachedRef: r(false), watchedRef: r(false), cachedReleaseRef: r(false), cancelLeaveRef: r(n), cancelTouchRef: r(n), chatMountedRef: r(false), chatOutputRef: r(null), chatDeltaRef: r(null), chatViewRef: r(false), clearModifiers: n, consumeModifiers: n, clipboardTimerRef: r(null), coarseRef: r(opts.coarse ?? false), commitPendingText: n, composingRef: r(false), compositionCommitPendingRef: r(false), deferAttachRef: r(() => false), draftHeldForRef: r(null), draftPaneRef: r(null), endedRef: r(false), findOpenRef: r(false), fitRef: r<GhosttyFit | null>(null), fittedRef: r(n), fixedGridRef: r(false), followCursorRef: r(n), followRef: r(false), frameGateRef: r(new FrameGate()), heldRef: r(false), hostRef: r(el), hyperlinksRef: r(hyperlinkFilter()), keyboardHoldsRef: r(() => false), keyboardToggleFocusRef: r(false), leaveRef: r(n), typeAheadRef: r(n), lineScroll: r(null), machineId: "local", machineSessions: sessions, mirroredRef: r(false), mirrorWrapRef: r(false), modifiersRef: r(NO_STICKY_MODIFIERS), modifyOtherKeysRef: r(0), noteClipboard: n, observeRef: r(false), onChatSuggestion: n, onInputRowFrameRef: r(n), onRoleAckRef: r(undefined), onServerMessageRef: r(undefined), openFileRef: r(null), openWebRef: r(() => false), reuseExternalLinkTabRef: r(false), osc52AllowedRef: r(false), codexDragRef: r(false), setTerminalHistory: n, outputTargetRef: r('["w1:p1",null]'), colors: { background: "#000", foreground: "#fff", cursor: "#fff", selectionBackground: "#333" }, paneRef: r("w1:p1"), pendingEpochRef: r(0), pendingScopeRef: r(null), pendingSubmissionsRef: r(new Set()), pinchBadgeRef: r(null), pinchStatusRef: r(null), presentationRef: r(n), presentedRef: r(true), reassertIfStaleRef: r(n), reattachRef: r(n), redrawGreeting: n, releaseAwayRef: r(false), idleReleaseRef: r(false), setIdleView: n, releaseRef: r(n), releasedRef, retireOutputRef: r(n), secretRef, secretNowRef: r(() => secretRef.current), sessionRef: r(null), setChatInvalidation: n, setChatRefresh: n, setChatSent: n, setComposing: n, setConnected: n, setConnectedBefore: n, setConversationPushes: n, setDraft, setEnded: n, setHeld: n, setInputError: (m) => { if (typeof m === "string") errors.push(m); }, setInputReady: n, setObserving: n, setOutputError: n, setOutputReady: n, setParsedTarget: n, setReleased: (next) => { releasedRef.current = next; }, setSecret: n, setSelectionQuote: n, setTouchHandles: n, touchHandleDragRef: r(null), captureNativeSelectTextRef: r(null), setTerminal: n, setUnsupported: n, setWatching: n, setViewHeld: n, sharedGridRef: r({ cols: 80, rows: 24 }), shortcutSettings: r({}), shownRef: r(true), sizesPty: () => true, socketRef, stackRef: r(null), stalledRef: r(false), stopKeyRef: r(null), submitRetention: null, syncNativeScrollRef: r(n), t: (s) => s, tRef: r((s: string) => s), termRef, terminalFontSize: 13, updateSettings: n, uploadFileRef: r(async () => ""), attachFilesRef: r(n), gridPasteRef: r(() => false), watchingRef: r(false), wheelStateRef: r({ speed: 1, omoQuestion: false }) });
        return null;
      }
      await page.render(createElement(H));
      const ws = FakeWS.all.at(-1)!; const term = termRef.current!;
      await act(async () => { ws.open(); ws.receive({ type: "features", features: ["input-receipt"] }); socketRef.current!.attach("w1:p1", 80, 24); ws.receive({ type: "input-ready", pane_id: "w1:p1", ready: true }); });
      await run({ ws, term, socket: socketRef.current!, doc: page.window.document as unknown as Document, win: page.window as unknown as Window, errors, getDraft: () => draft, setVisibility: (v) => { visibility = v; page.window.document.dispatchEvent(new page.window.Event("visibilitychange")); } });
    } finally {
      await page.render(null); sessions.closeAll(); await page.close();
      for (const [k, d] of saved) { if (d) Object.defineProperty(globalThis, k, d); else Reflect.deleteProperty(globalThis, k); }
    }
  }

  it("sends masked password keystrokes via real useTerminalMount when not probing, and refuses without queueing when probing", async () => {
    await withRealMount({ secret: "password" }, async ({ ws, term, socket, errors }) => {
      await act(async () => { term.input("p"); term.input("w"); });
      expect(ws.sent.filter((m) => m.type === "input").map((m) => m.text)).toEqual(["p", "w"]);
      expect(errors).toHaveLength(0);
      (socket as unknown as { probingInput: (p: string) => number | null }).probingInput = () => 1;
      await act(async () => { term.input("x"); });
      expect(ws.sent.filter((m) => m.type === "input").map((m) => m.text)).toEqual(["p", "w"]);
      expect(errors.length).toBeGreaterThan(0);
    });
  });

  it("queues and flushes keys in order after mobile backgrounding detach -> return before input-ready", async () => {
    await withRealMount({ coarse: true }, async ({ ws, term, getDraft, setVisibility }) => {
      await act(async () => { setVisibility("hidden"); }); expect(ws.sent.some((m) => m.type === "detach")).toBe(true);
      await act(async () => { setVisibility("visible"); }); expect(ws.sent.some((m) => m.type === "attach")).toBe(true);
      await act(async () => { term.input("a"); term.input("b"); term.input("c"); });
      expect(ws.sent.filter((m) => m.type === "input")).toHaveLength(0); expect(draftIsEmpty(getDraft())).toBe(true);
      await act(async () => { ws.receive({ type: "input-ready", pane_id: "w1:p1", ready: true }); });
      expect(ws.sent.filter((m) => m.type === "input").map((m) => m.text)).toEqual(["a", "b", "c"]); expect(draftIsEmpty(getDraft())).toBe(true);
    });
  });

  it("preserves buffered resume keys across consecutive back() calls (visibilitychange followed by focus)", async () => {
    await withRealMount({ coarse: true }, async ({ ws, term, win, getDraft, setVisibility }) => {
      await act(async () => { setVisibility("hidden"); setVisibility("visible"); });
      await act(async () => { term.input("x"); term.input("y"); });
      await act(async () => { win.dispatchEvent(new win.Event("focus")); }); expect(draftIsEmpty(getDraft())).toBe(true);
      await act(async () => { term.input("z"); ws.receive({ type: "input-ready", pane_id: "w1:p1", ready: true }); });
      expect(ws.sent.filter((m) => m.type === "input").map((m) => m.text)).toEqual(["x", "y", "z"]); expect(draftIsEmpty(getDraft())).toBe(true);
    });
  });

  it("keeps keys typed while desktop probing queued across focus back() and flushes them on pong", async () => {
    await withRealMount({ coarse: false }, async ({ ws, term, socket, win, getDraft }) => {
      const sock = socket as unknown as { canInput: (p: string) => boolean; probingInput: (p: string) => number | null };
      const origCanInput = socket.canInput.bind(socket); let probing = true;
      sock.canInput = (p) => !probing && origCanInput(p); sock.probingInput = () => (probing ? 1 : null);
      await act(async () => { term.input("a"); term.input("b"); });
      expect(ws.sent.filter((m) => m.type === "input")).toHaveLength(0);
      await act(async () => { win.dispatchEvent(new win.Event("focus")); });
      probing = false;
      await act(async () => { ws.receive({ type: "pong", id: 1 }); });
      expect(ws.sent.filter((m) => m.type === "input").map((m) => m.text)).toEqual(["a", "b"]);
      expect(draftIsEmpty(getDraft())).toBe(true);
    });
  });

  it("keeps resume keys waiting when input-ready arrives during probe, then flushes once on pong without duplicates", async () => {
    await withRealMount({ coarse: true }, async ({ ws, term, socket, getDraft, setVisibility }) => {
      const sock = socket as unknown as { canInput: (p: string) => boolean; probingInput: (p: string) => number | null };
      const origCanInput = socket.canInput.bind(socket); let probing = true;
      sock.canInput = (p) => !probing && origCanInput(p); sock.probingInput = () => (probing ? 1 : null);
      await act(async () => { setVisibility("hidden"); setVisibility("visible"); });
      await act(async () => { term.input("1"); term.input("2"); });
      await act(async () => { ws.receive({ type: "input-ready", pane_id: "w1:p1", ready: true }); });
      expect(ws.sent.filter((m) => m.type === "input")).toHaveLength(0); expect(draftIsEmpty(getDraft())).toBe(true);
      probing = false;
      await act(async () => { ws.receive({ type: "pong" }); ws.receive({ type: "input-ready", pane_id: "w1:p1", ready: true }); });
      expect(ws.sent.filter((m) => m.type === "input").map((m) => m.text)).toEqual(["1", "2"]); expect(draftIsEmpty(getDraft())).toBe(true);
    });
  });

  it("retains resume keys into draft after RESUME_INPUT_WAIT_MS (5s) and ignores late input-ready", async () => {
    await withRealMount({ coarse: true }, async ({ ws, term, win, getDraft, setVisibility }) => {
      const origSetTimeout = win.setTimeout.bind(win); const timers: (() => void)[] = [];
      win.setTimeout = ((fn: () => void, ms?: number) => (ms !== undefined && ms >= 4000 && ms <= 6000 ? (timers.push(fn), 999999 as unknown as ReturnType<typeof setTimeout>) : origSetTimeout(fn, ms))) as typeof win.setTimeout;
      try {
        await act(async () => { setVisibility("hidden"); setVisibility("visible"); });
        await act(async () => { term.input("h"); term.input("i"); }); expect(timers.length).toBe(1);
        await act(async () => { for (const fn of timers) fn(); }); expect(getDraft().text).toBe("hi");
        await act(async () => { ws.receive({ type: "input-ready", pane_id: "w1:p1", ready: true }); });
        expect(ws.sent.filter((m) => m.type === "input")).toHaveLength(0);
      } finally { win.setTimeout = origSetTimeout; }
    });
  });
});
