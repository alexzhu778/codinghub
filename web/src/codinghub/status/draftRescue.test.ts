import { afterEach, describe, expect, test } from "bun:test";
import {
  clearAllRescuedDrafts,
  clearRescuedDraft,
  hasRescuedDraft,
  rescueTerminalDraftToComposer,
} from "./draftRescue.ts";

afterEach(() => {
  clearAllRescuedDrafts();
});

describe("rescueTerminalDraftToComposer", () => {
  test("rescues terminal draft, appends to composer, deduplicates, clears terminal, and sends ctrl+u once", () => {
    let terminalText = "fix the failing test";
    let composerText = "existing note";
    const ctrlUCalls: string[] = [];

    const deps = {
      readTerminal: () => terminalText,
      writeTerminal: (_owner: string, next: string) => {
        terminalText = next;
      },
      readComposer: () => composerText,
      appendComposer: (_key: string, next: string) => {
        composerText = next;
      },
      sendCtrlU: (paneId: string) => {
        ctrlUCalls.push(paneId);
      },
    };

    expect(rescueTerminalDraftToComposer("t10", deps)).toBe(true);
    expect(composerText).toBe("existing note\n\nfix the failing test");
    expect(terminalText).toBe("");
    expect(ctrlUCalls).toEqual(["t10"]);
    expect(hasRescuedDraft("t10")).toBe(true);

    // Same draft text appearing again while still locked must be deduplicated
    terminalText = "fix the failing test";
    expect(rescueTerminalDraftToComposer("t10", deps)).toBe(false);
    expect(ctrlUCalls).toEqual(["t10"]);

    // After unlock clears signature, new draft can be rescued again
    clearRescuedDraft("t10");
    expect(hasRescuedDraft("t10")).toBe(false);
    terminalText = "another draft";
    expect(rescueTerminalDraftToComposer("t10", deps)).toBe(true);
    expect(composerText).toBe("existing note\n\nfix the failing test\n\nanother draft");
    expect(ctrlUCalls).toEqual(["t10", "t10"]);
  });

  test("ignores blank terminal drafts and does not duplicate already-present composer text", () => {
    let composerText = "already here";
    const ctrlUCalls: string[] = [];

    expect(
      rescueTerminalDraftToComposer("t11", {
        readTerminal: () => "   ",
        writeTerminal: () => {},
        readComposer: () => composerText,
        appendComposer: (_k, v) => {
          composerText = v;
        },
        sendCtrlU: (id) => ctrlUCalls.push(id),
      }),
    ).toBe(false);
    expect(ctrlUCalls).toEqual([]);

    expect(
      rescueTerminalDraftToComposer("t11", {
        readTerminal: () => "already here",
        writeTerminal: () => {},
        readComposer: () => composerText,
        appendComposer: (_k, v) => {
          composerText = v;
        },
        sendCtrlU: (id) => ctrlUCalls.push(id),
      }),
    ).toBe(true);
    expect(composerText).toBe("already here");
    expect(ctrlUCalls).toEqual(["t11"]);
  });
});
