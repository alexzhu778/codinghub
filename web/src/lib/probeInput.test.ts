import { describe, expect, it } from "bun:test";
import { createProbeInput, mergeDraftIntoStorage, PROBE_INPUT_WAIT_MS, type ProbeStorage, type ProbeTyped } from "./probeInput.ts";
import { paneStorageId } from "../../shared/machines.ts";
import { restoreDraft } from "./draft.ts";

function makeTyped(input: string, extra: Partial<ProbeTyped> = {}): ProbeTyped {
  return { input, keys: null, chord: false, stop: false, secret: false, typedAt: 100, ...extra };
}

function makeHarness() {
  let clock = 1000;
  let probing = true;
  let linkUpAt: number | null = 10;
  let connected = true;
  let lease = "1:0:0";
  let currentPane: string | null = "pane-1";
  let active = true;
  let secretNow = false;
  const held = new Set<string>();
  const sent: Array<{ pane: string; typed: ProbeTyped }> = [];
  const retained: Array<{ pane: string; typed: ProbeTyped; secretNow: boolean }> = [];
  const timers = new Map<number, { fn: () => void; at: number }>();
  let nextTimer = 1;
  const store = new Map<string, string>();
  const storage: ProbeStorage = {
    getItem: (k) => store.get(k) ?? null,
    setItem: (k, v) => { store.set(k, v); },
    removeItem: (k) => { store.delete(k); },
  };
  let onSend: ((pane: string, typed: ProbeTyped) => boolean) | null = null;

  const ctrl = createProbeInput({
    socket: {
      get connected() { return connected; },
      inputLease: () => lease,
      probingInput: (_pane, typedAt) => (probing && connected && linkUpAt !== null && (typedAt === undefined || typedAt > linkUpAt) ? linkUpAt : null),
    },
    storage,
    machineId: "m1",
    currentPane: () => currentPane,
    isActive: () => active,
    isHeld: (p) => held.has(p),
    secretNow: () => secretNow,
    send: (pane, typed) => {
      if (onSend) return onSend(pane, typed);
      sent.push({ pane, typed });
      return true;
    },
    retain: (pane, typed, sec) => {
      retained.push({ pane, typed, secretNow: sec });
    },
    lockHeld: (p) => { held.add(p); },
    now: () => clock,
    setTimeoutFn: (fn, ms) => {
      const id = nextTimer++;
      timers.set(id, { fn, at: clock + ms });
      return id as unknown as ReturnType<typeof setTimeout>;
    },
    clearTimeoutFn: (id) => {
      timers.delete(id as unknown as number);
    },
  });

  const advance = (ms: number) => {
    clock += ms;
    for (const [id, entry] of [...timers]) {
      if (entry.at <= clock) {
        timers.delete(id);
        entry.fn();
      }
    }
  };

  return {
    ctrl, sent, retained, held, store, storage, advance,
    setProbing: (v: boolean) => { probing = v; },
    setLinkUpAt: (v: number | null) => { linkUpAt = v; },
    setConnected: (v: boolean) => { connected = v; },
    setLease: (v: string) => { lease = v; },
    setPane: (v: string | null) => { currentPane = v; },
    setActive: (v: boolean) => { active = v; },
    setSecretNow: (v: boolean) => { secretNow = v; },
    setOnSend: (fn: ((pane: string, typed: ProbeTyped) => boolean) | null) => { onSend = fn; },
    timerCount: () => timers.size,
  };
}

describe("probeInput", () => {
  it("1. 慢应答补发: flushes buffered items in strict FIFO order on pong within 3000ms", () => {
    const h = makeHarness();
    expect(h.ctrl.enqueue("pane-1", makeTyped("l", { typedAt: 11 }))).toBe(true);
    expect(h.ctrl.enqueue("pane-1", makeTyped("s", { typedAt: 12 }))).toBe(true);
    expect(h.sent).toHaveLength(0);
    h.advance(1500);
    expect(h.sent).toHaveLength(0);
    h.setProbing(false);
    h.ctrl.flush();
    expect(h.sent.map((x) => x.typed.input)).toEqual(["l", "s"]);
    expect(h.retained).toHaveLength(0);
    expect(h.timerCount()).toBe(0);
  });

  it("2. 中文组词中途遇到检查: keeps CJK composition commit ahead of subsequent Enter", () => {
    const h = makeHarness();
    expect(h.ctrl.enqueue("pane-1", makeTyped("你好世界", { typedAt: 20 }))).toBe(true);
    expect(h.ctrl.enqueue("pane-1", makeTyped("\r", { typedAt: 21 }))).toBe(true);
    h.advance(800);
    h.setProbing(false);
    h.ctrl.flush();
    expect(h.sent.map((x) => x.typed.input)).toEqual(["你好世界", "\r"]);
  });

  it("3. 回车、退格、粘贴: preserves raw Enter/Backspace/paste on flush, and folds properly on fail", () => {
    const h = makeHarness();
    h.ctrl.enqueue("pane-1", makeTyped("ab"));
    h.ctrl.enqueue("pane-1", makeTyped("\x7f"));
    h.ctrl.enqueue("pane-1", makeTyped("\x1b[200~hi\x1b[201~"));
    h.ctrl.enqueue("pane-1", makeTyped("\r"));
    h.setProbing(false);
    h.ctrl.flush();
    expect(h.sent.map((x) => x.typed.input)).toEqual(["ab", "\x7f", "\x1b[200~hi\x1b[201~", "\r"]);
    h.setProbing(true);
    h.ctrl.enqueue("pane-1", makeTyped("echo"));
    h.ctrl.enqueue("pane-1", makeTyped("\r"));
    h.ctrl.fail();
    expect(h.retained.map((x) => x.typed.input)).toEqual(["echo", "\r"]);
    expect(h.held.has("pane-1")).toBe(true);
  });

  it("4. 超时转保留: converts buffer to held draft after 3000ms timeout and locks held", () => {
    const h = makeHarness();
    h.ctrl.enqueue("pane-1", makeTyped("cmd"));
    h.advance(PROBE_INPUT_WAIT_MS - 1);
    expect(h.retained).toHaveLength(0);
    expect(h.ctrl.active("pane-1")).toBe(true);
    h.advance(1);
    expect(h.retained.map((x) => x.typed.input)).toEqual(["cmd"]);
    expect(h.held.has("pane-1")).toBe(true);
    expect(h.ctrl.active("pane-1")).toBe(false);
  });

  it("5. 断线转保留: fail() on disconnect retains buffered input and never sends", () => {
    const h = makeHarness();
    h.ctrl.enqueue("pane-1", makeTyped("git status"));
    h.setConnected(false);
    h.ctrl.fail();
    expect(h.sent).toHaveLength(0);
    expect(h.retained.map((x) => x.typed.input)).toEqual(["git status"]);
    expect(h.held.has("pane-1")).toBe(true);
  });

  it("6. 晚到应答不冒字: late pong after timeout or disconnect sends nothing", () => {
    const h = makeHarness();
    h.ctrl.enqueue("pane-1", makeTyped("late"));
    h.advance(PROBE_INPUT_WAIT_MS);
    expect(h.retained).toHaveLength(1);
    h.setProbing(false);
    h.ctrl.flush();
    expect(h.sent).toHaveLength(0);
  });

  it("7. 切终端不串: pane switch merges non-secret non-combo items into old pane storage only", () => {
    const h = makeHarness();
    h.ctrl.enqueue("pane-1", makeTyped("old-pane-text"));
    h.ctrl.enqueue("pane-1", makeTyped("\x03", { chord: true, keys: ["ctrl+c"] }));
    h.ctrl.enqueue("pane-1", makeTyped("sk-1234567890abcdefghijklmnop"));
    h.setPane("pane-2");
    h.ctrl.fail();
    expect(h.retained).toHaveLength(0);
    expect(h.held.has("pane-2")).toBe(false);
    const key1 = `ovis:terminal-draft:${paneStorageId("m1", "pane-1")}`;
    const saved = restoreDraft(h.store.get(key1) ?? null, Date.now());
    expect(saved.text).toBe("old-pane-text");
    expect(h.store.get(`ovis:terminal-draft:${paneStorageId("m1", "pane-2")}`)).toBeUndefined();
    mergeDraftIntoStorage(h.storage, "m1", "pane-1", [makeTyped("!", { secret: true })]);
    expect(restoreDraft(h.store.get(key1) ?? null, Date.now()).text).toBe("old-pane-text");
  });

  it("8. 密码不入队: secret input never queued; password prompt during flush aborts and discards", () => {
    const h = makeHarness();
    expect(h.ctrl.enqueue("pane-1", makeTyped("pw", { secret: true }))).toBe(true);
    expect(h.ctrl.active("pane-1")).toBe(false);
    expect(h.retained).toEqual([{ pane: "pane-1", typed: makeTyped("pw", { secret: true }), secretNow: true }]);
    h.retained.length = 0;
    h.ctrl.enqueue("pane-1", makeTyped("a"));
    h.ctrl.enqueue("pane-1", makeTyped("b"));
    h.setProbing(false);
    h.setOnSend((pane, typed) => {
      h.sent.push({ pane, typed });
      h.setSecretNow(true);
      return true;
    });
    h.ctrl.flush();
    expect(h.sent.map((x) => x.typed.input)).toEqual(["a"]);
    expect(h.retained).toEqual([{ pane: "pane-1", typed: makeTyped("b"), secretNow: true }]);
  });

  it("9. 补发中再次检查: re-probe mid-flush preserves FIFO order without duplicates or reordering", () => {
    const h = makeHarness();
    h.ctrl.enqueue("pane-1", makeTyped("1", { typedAt: 11 }));
    h.ctrl.enqueue("pane-1", makeTyped("2", { typedAt: 12 }));
    h.ctrl.enqueue("pane-1", makeTyped("3", { typedAt: 13 }));
    h.setProbing(false);
    h.setOnSend((pane, typed) => {
      h.sent.push({ pane, typed });
      if (typed.input === "1") {
        h.setProbing(true);
        h.ctrl.enqueue("pane-1", makeTyped("4", { typedAt: 14 }));
      }
      return true;
    });
    h.ctrl.flush();
    expect(h.sent.map((x) => x.typed.input)).toEqual(["1"]);
    expect(h.ctrl.active("pane-1")).toBe(true);
    h.setOnSend(null);
    h.setProbing(false);
    h.ctrl.flush();
    expect(h.sent.map((x) => x.typed.input)).toEqual(["1", "2", "3", "4"]);
    expect(h.retained).toHaveLength(0);
  });

  it("rejects admission when inactive or linkUpAt changed or typedAt precedes linkUpAt", () => {
    const h = makeHarness();
    h.setActive(false);
    expect(h.ctrl.enqueue("pane-1", makeTyped("x"))).toBe(false);
    h.setActive(true);
    expect(h.ctrl.enqueue("pane-1", makeTyped("x", { typedAt: 5 }))).toBe(false);
    expect(h.ctrl.enqueue("pane-1", makeTyped("x", { typedAt: 15 }))).toBe(true);
    h.setLease("2:0:0");
    h.setProbing(false);
    h.ctrl.flush();
    expect(h.sent).toHaveLength(0);
    expect(h.retained.map((x) => x.typed.input)).toEqual(["x"]);
  });

  it("10. 非检查期间密码直发: secret input returns false when not probing so sendTyped delivers it", () => {
    const h = makeHarness();
    h.setProbing(false);
    expect(h.ctrl.enqueue("pane-1", makeTyped("s", { secret: true, typedAt: 11 }))).toBe(false);
    expect(h.ctrl.active("pane-1")).toBe(false);
    expect(h.retained).toHaveLength(0);
    h.setProbing(true);
    expect(h.ctrl.enqueue("pane-1", makeTyped("p", { secret: true, typedAt: 12 }))).toBe(true);
    expect(h.ctrl.active("pane-1")).toBe(false);
    expect(h.retained.map((x) => [x.typed.input, x.secretNow])).toEqual([["p", true]]);
  });

  it("11. pong先到未flush时新按键严格FIFO: flushes old items before new key; retains both on failure", () => {
    const h = makeHarness();
    const order: string[] = [];
    h.setOnSend((pane, typed) => { order.push(typed.input); h.sent.push({ pane, typed }); return true; });
    expect(h.ctrl.enqueue("pane-1", makeTyped("a", { typedAt: 11 }))).toBe(true);
    h.setProbing(false);
    expect(h.ctrl.enqueue("pane-1", makeTyped("b", { typedAt: 12 }))).toBe(false);
    order.push("b");
    expect(order).toEqual(["a", "b"]);
    expect(h.retained).toHaveLength(0);
    order.length = 0;
    h.setProbing(true);
    h.setOnSend((pane, typed) => { h.retained.push({ pane, typed, secretNow: false }); h.held.add(pane); return false; });
    expect(h.ctrl.enqueue("pane-1", makeTyped("a", { typedAt: 13 }))).toBe(true);
    h.setProbing(false);
    expect(h.ctrl.enqueue("pane-1", makeTyped("b", { typedAt: 14 }))).toBe(true);
    expect(h.retained.map((x) => x.typed.input)).toEqual(["a", "b"]);
    expect(h.held.has("pane-1")).toBe(true);
    expect(order).toEqual([]);
  });

  it("12. 鼠标报告与自动应答不入队且不转保留: excludes SGR/X10 mouse and automatic replies", () => {
    const h = makeHarness();
    for (const input of ["\x1b[<0;10;5M", "\x1b[<64;10;5M", "\x1b[M !#"]) {
      expect(h.ctrl.enqueue("pane-1", makeTyped(input, { typedAt: 11 }))).toBe(false);
    }
    expect(h.ctrl.enqueue("pane-1", makeTyped("\x1b[?62;c", { automatic: true, typedAt: 12 }))).toBe(false);
    expect(h.ctrl.enqueue("pane-1", makeTyped("auto", { automatic: true, typedAt: 13 }))).toBe(false);
    expect(h.ctrl.active("pane-1")).toBe(false);
    expect(h.retained).toHaveLength(0);
    h.ctrl.enqueue("pane-1", makeTyped("x", { typedAt: 14 }));
    h.setLease("2:0:0");
    h.setProbing(false);
    expect(h.ctrl.enqueue("pane-1", makeTyped("auto-after", { automatic: true, typedAt: 15 }))).toBe(false);
    expect(h.retained.map((x) => x.typed.input)).toEqual(["x"]);
    const key1 = `ovis:terminal-draft:${paneStorageId("m1", "pane-1")}`;
    mergeDraftIntoStorage(h.storage, "m1", "pane-1", [makeTyped("auto-only", { automatic: true })]);
    expect(h.store.get(key1)).toBeUndefined();
  });
});
