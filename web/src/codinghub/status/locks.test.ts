import { describe, expect, test } from "bun:test";
import {
  CH_PTY_LOCK_EVENTS,
  collectLockedTerms,
  isMailLock,
  shouldShowRotateFloatingBanner,
} from "./locks.ts";

describe("collectLockedTerms", () => {
  test("covers 4 lock sources, excludes rotating_blocked, prunes expired optimistic lock", () => {
    const nowMs = 1_700_000_000_000;
    const optimisticLocks = new Map<string, number>([
      ["t-opt-live", nowMs + 5_000],
      ["t-opt-expired", nowMs - 1],
    ]);

    const locked = collectLockedTerms({
      activeRotates: [
        { hcTerm: "t-rot", lifecycle: "rotating", project: "p1", role: "leader", engine: "claude", phase: "switching" },
        { hcTerm: "t-blocked", lifecycle: "rotating_blocked", project: "p1", role: "supervisor", engine: "codex", phase: "preparing" },
      ],
      activePtyLocks: [
        { hcTerm: "t-pty", reason: "mail:deliver", message: "Delivering" },
        { hcTerm: "t-rot", reason: "pty_lock", message: "Should not override rotating" },
      ],
      optimisticLocks,
      activeMailState: {
        "t-mail": { phase: "locked" },
        "t-preview": { phase: "preview", until: nowMs + 8_000 },
        "t-manual": { phase: "manual_clear", manualClear: true },
      },
      nowMs,
    });

    expect(locked.get("t-rot")).toEqual({
      reason: "rotating",
      message: "",
      project: "p1",
      role: "leader",
      engine: "claude",
      phase: "switching",
    });
    expect(locked.has("t-blocked")).toBe(false);
    expect(locked.get("t-pty")?.reason).toBe("mail:deliver");
    expect(locked.get("t-pty")?.message).toBe("Delivering");
    expect(locked.get("t-opt-live")?.reason).toBe("optimistic");
    expect(locked.has("t-opt-expired")).toBe(false);
    expect(optimisticLocks.has("t-opt-expired")).toBe(false);
    expect(locked.get("t-mail")?.reason).toBe("mail");
    expect(locked.get("t-mail")?.phase).toBe("locked");
    expect(locked.has("t-preview")).toBe(false);
    expect(locked.has("t-manual")).toBe(false);
  });

  test("I-314: activeRotates 优先 address 而非 hcTerm 作锁表键", () => {
    const locked = collectLockedTerms({
      activeRotates: [
        { lifecycle: "rotating", address: "t1xm", hcTerm: "leader", project: "p1", role: "leader", engine: "claude", phase: "switching" },
      ],
      activePtyLocks: [],
      optimisticLocks: new Map(),
      activeMailState: {},
      nowMs: 1_700_000_000_000,
    });
    expect(locked.has("t1xm")).toBe(true);
    expect(locked.has("leader")).toBe(false);
    expect(locked.get("t1xm")?.reason).toBe("rotating");
  });

  test("I-314: activeRotates address 为 null/空 时回落 hcTerm", () => {
    const nullAddress = collectLockedTerms({
      activeRotates: [
        { lifecycle: "rotating", address: null as unknown as string, hcTerm: "leader", project: "p1", role: "leader" },
      ],
      activePtyLocks: [],
      optimisticLocks: new Map(),
      activeMailState: {},
      nowMs: 1_700_000_000_000,
    });
    expect(nullAddress.has("leader")).toBe(true);
    expect(nullAddress.get("leader")?.reason).toBe("rotating");

    const emptyAddress = collectLockedTerms({
      activeRotates: [
        { lifecycle: "rotating", address: "", hcTerm: "leader", project: "p1", role: "leader" },
      ],
      activePtyLocks: [],
      optimisticLocks: new Map(),
      activeMailState: {},
      nowMs: 1_700_000_000_000,
    });
    expect(emptyAddress.has("leader")).toBe(true);
  });

  test("I-314: activePtyLocks 行为不变（仍优先 hcTerm）", () => {
    const locked = collectLockedTerms({
      activeRotates: [],
      activePtyLocks: [
        { hcTerm: "t-pty-hc", address: "t-pty-addr", reason: "pty_lock", message: "locked" },
      ],
      optimisticLocks: new Map(),
      activeMailState: {},
      nowMs: 1_700_000_000_000,
    });
    expect(locked.has("t-pty-hc")).toBe(true);
    expect(locked.has("t-pty-addr")).toBe(false);
    expect(locked.get("t-pty-hc")?.reason).toBe("pty_lock");
  });

  test("401 cleared state produces empty lock map", () => {
    const locked = collectLockedTerms({
      activeRotates: [],
      activePtyLocks: [],
      optimisticLocks: new Map(),
      activeMailState: {},
    });
    expect(locked.size).toBe(0);
  });

  test("isMailLock distinguishes mail locks from rotating/generic locks", () => {
    expect(isMailLock({ reason: "mail", message: "", project: "", role: "", engine: "", phase: "locked" })).toBe(true);
    expect(isMailLock({ reason: "mail:deliver", message: "", project: "", role: "", engine: "", phase: "" })).toBe(true);
    expect(isMailLock({ reason: "rotating", message: "", project: "", role: "", engine: "", phase: "" })).toBe(false);
    expect(isMailLock({ reason: "pty_lock", message: "", project: "", role: "", engine: "", phase: "" })).toBe(false);
    expect(isMailLock(null)).toBe(false);
  });

  test("shouldShowRotateFloatingBanner prevents ghosting when locked unless rotating_blocked", () => {
    const rotLock = { reason: "rotating", message: "", project: "p", role: "r", engine: "e", phase: "s" };
    expect(shouldShowRotateFloatingBanner(true, { hcTerm: "t1", lifecycle: "rotating" }, rotLock)).toBe(false);
    expect(shouldShowRotateFloatingBanner(true, { hcTerm: "t1", lifecycle: "rotating" }, null)).toBe(true);
    expect(shouldShowRotateFloatingBanner(true, { hcTerm: "t1", lifecycle: "rotating_blocked" }, rotLock)).toBe(true);
    expect(shouldShowRotateFloatingBanner(false, { hcTerm: "t1", lifecycle: "rotating_blocked" }, null)).toBe(false);
  });

  test("CH_PTY_LOCK_EVENTS contains exact 21 input event types", () => {
    expect(CH_PTY_LOCK_EVENTS).toHaveLength(21);
    expect(new Set(CH_PTY_LOCK_EVENTS).size).toBe(21);
    expect(CH_PTY_LOCK_EVENTS).toContain("keydown");
    expect(CH_PTY_LOCK_EVENTS).toContain("paste");
    expect(CH_PTY_LOCK_EVENTS).toContain("compositionstart");
    expect(CH_PTY_LOCK_EVENTS).toContain("auxclick");
    expect(CH_PTY_LOCK_EVENTS).toContain("touchstart");
  });
});
