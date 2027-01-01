import { describe, expect, test } from "bun:test";

import { normalizePluginChatMessage } from "./api.ts";
import { toConversationTurn } from "./PluginChatView.tsx";

describe("PluginChat end_ts passthrough", () => {
  test("preserves trimmed end_ts from normalizePluginChatMessage into toConversationTurn", () => {
    const normalized = normalizePluginChatMessage(
      {
        id: "m1",
        role: "assistant",
        ts: " 2026-10-13T10:00:00Z ",
        end_ts: " 2026-10-13T10:01:23Z ",
        text: "Finished.",
      },
      0,
    );
    expect(normalized).not.toBeNull();
    expect(normalized?.ts).toBe("2026-10-13T10:00:00Z");
    expect(normalized?.end_ts).toBe("2026-10-13T10:01:23Z");

    const turn = toConversationTurn(normalized!);
    expect(turn.ts).toBe("2026-10-13T10:00:00Z");
    expect(turn.end_ts).toBe("2026-10-13T10:01:23Z");
  });

  test("keeps null end_ts in normalized message and omits it in ConversationTurn", () => {
    const normalized = normalizePluginChatMessage(
      {
        id: "m2",
        role: "assistant",
        ts: "2026-10-13T10:00:00Z",
        end_ts: null,
        text: "Still running.",
      },
      1,
    );
    expect(normalized?.end_ts).toBeNull();

    const turn = toConversationTurn(normalized!);
    expect(turn.ts).toBe("2026-10-13T10:00:00Z");
    expect("end_ts" in turn).toBe(false);
    expect(turn.end_ts).toBeUndefined();
  });

  test("omits empty, whitespace, and non-string end_ts values", () => {
    for (const bad of ["", "   ", 12345, {}, undefined]) {
      const normalized = normalizePluginChatMessage(
        {
          id: "m3",
          role: "user",
          ts: "2026-10-13T10:02:00Z",
          end_ts: bad,
          text: "Hello",
        },
        2,
      );
      expect(normalized?.end_ts).toBeUndefined();

      const turn = toConversationTurn(normalized!);
      expect(turn.ts).toBe("2026-10-13T10:02:00Z");
      expect(turn.end_ts).toBeUndefined();
    }
  });

  test("rejects whitespace-only end_ts passed directly to toConversationTurn", () => {
    const turn = toConversationTurn({
      id: "m4",
      role: "assistant",
      ts: "2026-10-13T10:03:00Z",
      end_ts: "   ",
      text: "Fallback",
    });
    expect(turn.ts).toBe("2026-10-13T10:03:00Z");
    expect("end_ts" in turn).toBe(false);
  });
});
