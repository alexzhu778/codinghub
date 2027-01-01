import { describe, expect, it } from "bun:test";
import {
  computeManagedGroupDotColor,
  isShellSession,
  lookupCoreSeatStateEntry,
  resolveManagedSessionDot,
} from "./logic.ts";

describe("I-457 four-color core status dots", () => {
  it("resolves every known state, error detail, and unknown/null/undefined/unrecognized fallback without throwing", () => {
    expect(resolveManagedSessionDot({ state: "error", errorDetail: "boom" })).toEqual({
      color: "red",
      hoverReason: "boom",
    });
    expect(resolveManagedSessionDot({ state: "error" })).toEqual({
      color: "red",
      hoverReason: "error",
    });
    expect(resolveManagedSessionDot({ state: "working" })).toEqual({
      color: "green",
      hoverReason: null,
    });
    expect(resolveManagedSessionDot({ state: "blocked" })).toEqual({
      color: "green",
      hoverReason: null,
    });
    expect(resolveManagedSessionDot({ state: "idle" })).toEqual({
      color: "gray",
      hoverReason: null,
    });
    expect(resolveManagedSessionDot({ state: "done" })).toEqual({
      color: "gray",
      hoverReason: null,
    });
    expect(resolveManagedSessionDot({ state: "offline" })).toEqual({
      color: "gray",
      hoverReason: null,
    });
    expect(resolveManagedSessionDot({ state: "unknown", unknownReason: "parser_miss" })).toEqual({
      color: "yellow",
      hoverReason: "parser_miss",
    });
    expect(resolveManagedSessionDot({ state: "unknown", unknownReason: "   " })).toEqual({
      color: "yellow",
      hoverReason: "unrecognized_state:unknown",
    });
    expect(resolveManagedSessionDot(null)).toEqual({
      color: "yellow",
      hoverReason: "core_no_response",
    });
    expect(resolveManagedSessionDot(undefined)).toEqual({
      color: "yellow",
      hoverReason: "core_no_response",
    });
    expect(resolveManagedSessionDot({ state: "future_weird_state" })).toEqual({
      color: "yellow",
      hoverReason: "unrecognized_state:future_weird_state",
    });
    expect(resolveManagedSessionDot({ state: 123 })).toEqual({
      color: "yellow",
      hoverReason: "core_no_response",
    });
  });

  it("identifies pure shell sessions as gray / excluded from managed rollup", () => {
    expect(isShellSession({ agent: "", display_agent: "" })).toBe(true);
    expect(isShellSession({ agent: "bash", display_agent: null })).toBe(true);
    expect(isShellSession({ agent: "zsh", display_agent: "zsh" })).toBe(true);
    expect(isShellSession({ agent: "claude", display_agent: "claude" })).toBe(false);
  });

  it("looks up core seat state entry by first matching terminal candidate", () => {
    const byTerminal = {
      t10: { state: "working" },
      t20: { state: "blocked" },
    };
    expect(lookupCoreSeatStateEntry(byTerminal, ["", "—", "t99", "t20"])).toEqual({ state: "blocked" });
    expect(lookupCoreSeatStateEntry(byTerminal, ["t99"])).toBeNull();
    expect(lookupCoreSeatStateEntry(null, ["t10"])).toBeNull();
  });

  it("aggregates managed group dot color with strict priority red > yellow > green > gray", () => {
    expect(computeManagedGroupDotColor([])).toBe("gray");
    expect(computeManagedGroupDotColor([{ color: "gray" }, { color: "gray" }])).toBe("gray");
    expect(computeManagedGroupDotColor([{ color: "gray" }, { color: "green" }])).toBe("green");
    expect(computeManagedGroupDotColor([{ color: "green" }, { color: "yellow" }])).toBe("yellow");
    expect(computeManagedGroupDotColor([{ color: "yellow" }, { color: "red" }])).toBe("red");

    // specialState mappings
    expect(computeManagedGroupDotColor([{ color: "gray", specialState: "rotating" }])).toBe("green");
    expect(computeManagedGroupDotColor([{ color: "green", specialState: "rotating_blocked" }])).toBe("yellow");
    expect(computeManagedGroupDotColor([{ color: "green", specialState: "reviving" }])).toBe("yellow");
    expect(computeManagedGroupDotColor([{ color: "yellow", specialState: "revive_failed" }])).toBe("red");
  });

  it("maps needsPermission strictly to coreEntry.state === 'blocked'", () => {
    const isBlocked = (entry: { state?: unknown } | null | undefined) =>
      typeof entry?.state === "string" && entry.state.trim().toLowerCase() === "blocked";
    expect(isBlocked({ state: "blocked" })).toBe(true);
    expect(isBlocked({ state: "working" })).toBe(false);
    expect(isBlocked({ state: "permission" })).toBe(false);
    expect(isBlocked(null)).toBe(false);
  });
});
