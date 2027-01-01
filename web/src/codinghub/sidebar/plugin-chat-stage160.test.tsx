import { describe, expect, test } from "bun:test";

import { fetchPluginChatFeeds } from "./api.ts";

function mockFetchFeeds(feeds: unknown[]): typeof fetch {
  return (async () => ({
    ok: true,
    status: 200,
    json: async () => ({ feeds }),
  })) as unknown as typeof fetch;
}

describe("Stage 160 errata: api.ts copyActions passthrough", () => {
  test("1. forwards sanitized copyActions (trim label, truncate 60/8000, dedupe id, max 5)", async () => {
    const rawActions = [
      { id: "init-prompt", label: "  初始化提示词  ", text: "step 1\nstep 2" },
      { id: "bad id", label: "x", text: "y" },
      { id: "init-prompt", label: "duplicate", text: "dup" },
      { id: "empty-label", label: "   ", text: "y" },
      { id: "empty-text", label: "ok", text: "   " },
      { id: "long", label: `标\u0007签${"字".repeat(100)}`, text: "t".repeat(9000) },
      { id: "a2", label: "A2", text: "2" },
      { id: "a3", label: "A3", text: "3" },
      { id: "a4", label: "A4", text: "4" },
      { id: "a5", label: "A5", text: "5" },
      { id: "a6", label: "A6", text: "6" },
    ];
    const feeds = await fetchPluginChatFeeds(
      undefined,
      mockFetchFeeds([
        {
          name: "demo-plugin",
          title: "Demo",
          ready: true,
          connected: true,
          hint: "",
          seats: [{ id: "seat-a", label: "Seat A", copyActions: rawActions }],
        },
      ]),
    );
    expect(feeds.length).toBe(1);
    const firstFeed = feeds[0];
    const firstSeat = firstFeed?.seats[0];
    expect(firstSeat).toBeDefined();
    const actions = firstSeat?.copyActions ?? [];
    expect(actions.length).toBe(5);
    expect(actions[0]).toEqual({ id: "init-prompt", label: "初始化提示词", text: "step 1\nstep 2" });
    expect(actions[1]?.id).toBe("long");
    expect(actions[1]?.label.length).toBe(60);
    expect(actions[1]?.label.includes("\u0007")).toBe(false);
    expect(actions[1]?.text.length).toBe(8000);
    expect(actions.map((a) => a.id)).toEqual(["init-prompt", "long", "a2", "a3", "a4"]);
  });

  test("2. omits copyActions when absent, non-array, empty, or all invalid", async () => {
    const feeds = await fetchPluginChatFeeds(
      undefined,
      mockFetchFeeds([
        {
          name: "demo-plugin",
          title: "Demo",
          ready: true,
          connected: true,
          hint: "",
          seats: [
            { id: "s1", label: "S1" },
            { id: "s2", label: "S2", copyActions: "nope" },
            { id: "s3", label: "S3", copyActions: [] },
            { id: "s4", label: "S4", copyActions: [{ id: "", label: "", text: "" }] },
          ],
        },
      ]),
    );
    expect(feeds.length).toBe(1);
    const seats = feeds[0]?.seats ?? [];
    expect(seats.length).toBe(4);
    for (const seat of seats) {
      expect(Object.prototype.hasOwnProperty.call(seat, "copyActions")).toBe(false);
    }
  });

  test("3. normalizePluginChatSeatCopyActions handles send/copy/omitted/invalid modes", async () => {
    const feeds = await fetchPluginChatFeeds(
      undefined,
      mockFetchFeeds([
        {
          name: "demo-plugin",
          title: "Demo",
          ready: true,
          connected: true,
          hint: "",
          seats: [
            {
              id: "seat-a",
              label: "Seat A",
              capabilities: { canSend: true, canLoadOlder: true },
              copyActions: [
                { id: "send-it", label: "发送", text: "你好", mode: "send" },
                { id: "copy-it", label: "复制", text: "原文", mode: "copy" },
                { id: "plain", label: "普通", text: "plain" },
                { id: "bad-exec", label: "X", text: "1", mode: "exec" },
                { id: "bad-num", label: "Y", text: "2", mode: 123 },
              ],
            },
          ],
        },
      ]),
    );
    const actions = feeds[0]?.seats[0]?.copyActions ?? [];
    expect(actions).toEqual([
      { id: "send-it", label: "发送", text: "你好", mode: "send" },
      { id: "copy-it", label: "复制", text: "原文" },
      { id: "plain", label: "普通", text: "plain" },
    ]);
    expect(Object.prototype.hasOwnProperty.call(actions[1], "mode")).toBe(false);
    expect(Object.prototype.hasOwnProperty.call(actions[2], "mode")).toBe(false);
  });
});
