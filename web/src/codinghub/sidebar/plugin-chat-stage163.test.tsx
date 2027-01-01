import { afterEach, beforeEach, describe, expect, test } from "bun:test";
import { createElement, act } from "react";
import { createRoot, type Root } from "react-dom/client";
import { Window } from "happy-dom";

import { SettingsProvider } from "../../lib/settings.ts";
import { fetchPluginChatMessages } from "./api.ts";
import { PluginChatView, resetPluginChatDraftStoreForTests } from "./PluginChatView.tsx";
import type { SelectedPluginSeat } from "./types.ts";

let win: Window;
let root: Root | null = null;
let mountEl: HTMLDivElement | null = null;

function installDom() {
  win = new Window({ url: "http://localhost:7320/" });
  (globalThis as unknown as Record<string, unknown>).IS_REACT_ACT_ENVIRONMENT = true;
  (globalThis as unknown as Record<string, unknown>).window = win;
  (globalThis as unknown as Record<string, unknown>).getComputedStyle = win.getComputedStyle.bind(win);
  (globalThis as unknown as Record<string, unknown>).document = win.document;
  (globalThis as unknown as Record<string, unknown>).navigator = win.navigator;
  (globalThis as unknown as Record<string, unknown>).HTMLElement = win.HTMLElement;
  (globalThis as unknown as Record<string, unknown>).HTMLTextAreaElement = win.HTMLTextAreaElement;
  (globalThis as unknown as Record<string, unknown>).Event = win.Event;
  (globalThis as unknown as Record<string, unknown>).KeyboardEvent = win.KeyboardEvent;
  (globalThis as unknown as Record<string, unknown>).File = win.File;
  (globalThis as unknown as Record<string, unknown>).sessionStorage = win.sessionStorage;
  (globalThis as unknown as Record<string, unknown>).localStorage = win.localStorage;
  mountEl = win.document.createElement("div") as unknown as HTMLDivElement;
  win.document.body.appendChild(mountEl as unknown as Parameters<typeof win.document.body.appendChild>[0]);
  root = createRoot(mountEl);
}

async function flush(ms = 15) {
  await act(async () => {
    await new Promise((r) => setTimeout(r, ms));
  });
}

function makeSeat(seatId = "seat-a"): SelectedPluginSeat {
  return {
    pluginName: "demo-feed",
    feedTitle: "Demo Feed",
    feedReady: true,
    feedConnected: true,
    feedHint: "",
    seat: {
      id: seatId,
      label: "Remote Seat",
      status: "online",
      capabilities: { canSend: false, canLoadOlder: true },
    },
    dir: "/tmp/demo-project",
  };
}

async function renderView(selection: SelectedPluginSeat, fetchImpl: typeof fetch, pollMs = 0) {
  await act(async () => {
    root!.render(
      createElement(SettingsProvider, {
        children: createElement(PluginChatView, { selection, fetchImpl, pollMs }),
      }),
    );
  });
  await flush();
}

function jsonResponse(body: unknown) {
  return {
    ok: true,
    status: 200,
    json: async () => body,
  };
}

beforeEach(() => {
  installDom();
  resetPluginChatDraftStoreForTests();
  win.sessionStorage.clear();
});

afterEach(async () => {
  if (root) {
    await act(async () => {
      root!.unmount();
    });
    root = null;
  }
  resetPluginChatDraftStoreForTests();
  if (win) win.close();
});

describe("Stage 163 Wave 2: plugin chat incremental pagination", () => {
  test("1. initial fetch uses limit=50; polling carries sinceRev and unchanged:true causes zero redraw", async () => {
    const messageRequests: URL[] = [];
    let pollCount = 0;
    const mockFetch = (async (input: RequestInfo | URL) => {
      const url = new URL(String(input), "http://localhost:7320");
      if (url.pathname.endsWith("/messages")) {
        messageRequests.push(url);
        const sinceRev = url.searchParams.get("sinceRev");
        if (sinceRev === null) {
          return jsonResponse({
            ok: true,
            feed: {
              seatId: "seat-a",
              connected: true,
              hasMore: true,
              loadingOlder: false,
              updatedAt: "2026-12-18T04:00:00Z",
              unchanged: false,
              rev: 3,
              totalCount: 120,
              nextBefore: 101,
              messages: [
                { id: "m-102", role: "user", ts: null, text: "Latest visible message" },
              ],
              pendingActions: [],
            },
          });
        }
        pollCount += 1;
        return jsonResponse({
          ok: true,
          feed: {
            seatId: "seat-a",
            connected: true,
            hasMore: false,
            loadingOlder: false,
            updatedAt: "2026-12-18T04:00:00Z",
            unchanged: true,
            rev: 3,
            totalCount: 120,
            nextBefore: null,
            messages: [{ id: "m-should-not-render", role: "user", ts: null, text: "SHOULD_NOT_RENDER" }],
            pendingActions: [],
          },
        });
      }
      return jsonResponse({ ok: true, feeds: [] });
    }) as unknown as typeof fetch;

    await renderView(makeSeat(), mockFetch, 25);
    expect(messageRequests.length).toBeGreaterThanOrEqual(1);
    const initial = messageRequests[0]!;
    expect(initial.searchParams.get("seatId")).toBe("seat-a");
    expect(initial.searchParams.get("limit")).toBe("50");
    expect(initial.searchParams.get("before")).toBeNull();
    expect(initial.searchParams.get("sinceRev")).toBeNull();
    expect(mountEl!.textContent).toContain("Latest visible message");

    await flush(90);
    expect(pollCount).toBeGreaterThanOrEqual(1);
    const pollReq = messageRequests.find((u) => u.searchParams.get("sinceRev") === "3");
    expect(pollReq).toBeDefined();
    expect(pollReq!.searchParams.get("limit")).toBe("50");
    expect(mountEl!.textContent).toContain("Latest visible message");
    expect(mountEl!.textContent).not.toContain("SHOULD_NOT_RENDER");
  });

  test("2. new pagination path fetches before=nextBefore&limit=50, prepends, preserves scroll, never calls load_older action", async () => {
    const actionRequests: Array<Record<string, unknown>> = [];
    let scrollEl: HTMLElement | null = null;
    let fakeScrollHeight = 500;
    const mockFetch = (async (input: RequestInfo | URL, init?: RequestInit) => {
      const url = new URL(String(input), "http://localhost:7320");
      if (url.pathname.endsWith("/messages")) {
        const before = url.searchParams.get("before");
        if (before === null) {
          return jsonResponse({
            ok: true,
            feed: {
              seatId: "seat-a",
              connected: true,
              hasMore: true,
              loadingOlder: false,
              updatedAt: "2026-12-18T04:00:00Z",
              unchanged: false,
              rev: 5,
              totalCount: 120,
              nextBefore: 101,
              messages: [
                { id: "m-102", role: "user", ts: null, text: "Message 102" },
                { id: "m-103", role: "assistant", ts: null, text: "Message 103" },
              ],
              pendingActions: [],
            },
          });
        }
        expect(before).toBe("101");
        expect(url.searchParams.get("limit")).toBe("50");
        // Simulate DOM growth as older page is inserted.
        fakeScrollHeight = 700;
        return jsonResponse({
          ok: true,
          feed: {
            seatId: "seat-a",
            connected: true,
            hasMore: true,
            loadingOlder: false,
            updatedAt: "2026-12-18T03:59:00Z",
            unchanged: false,
            rev: 5,
            totalCount: 120,
            nextBefore: 51,
            messages: [
              { id: "m-100", role: "user", ts: null, text: "Message 100" },
              { id: "m-101", role: "assistant", ts: null, text: "Message 101" },
            ],
            pendingActions: [],
          },
        });
      }
      if (url.pathname.endsWith("/action")) {
        const body = JSON.parse(String(init?.body ?? "{}")) as Record<string, unknown>;
        actionRequests.push(body);
        return jsonResponse({ ok: true, result: { ok: true, action: body.action, seatId: "seat-a", feed: { seatId: "seat-a", connected: true, hasMore: false, loadingOlder: false, updatedAt: null, messages: [], pendingActions: [] } } });
      }
      return jsonResponse({ ok: true, feeds: [] });
    }) as unknown as typeof fetch;

    await renderView(makeSeat(), mockFetch, 0);
    scrollEl = mountEl!.querySelector<HTMLElement>('[data-plugin-chat-scroll="1"]');
    expect(scrollEl).not.toBeNull();
    Object.defineProperty(scrollEl!, "scrollHeight", {
      configurable: true,
      get: () => fakeScrollHeight,
    });
    scrollEl!.scrollTop = 100;

    const loadOlderBtn = mountEl!.querySelector<HTMLButtonElement>('[data-plugin-chat-load-older="1"]');
    expect(loadOlderBtn).not.toBeNull();
    await act(async () => {
      loadOlderBtn!.click();
      await new Promise((r) => setTimeout(r, 20));
    });
    await flush(20);

    expect(actionRequests).toEqual([]);
    expect(mountEl!.textContent).toContain("Message 100");
    expect(mountEl!.textContent).toContain("Message 101");
    expect(mountEl!.textContent).toContain("Message 102");
    expect(mountEl!.textContent!.indexOf("Message 100")).toBeLessThan(mountEl!.textContent!.indexOf("Message 102"));
    expect(scrollEl!.scrollTop).toBe(300);
  });

  test("3. old plugin without rev/nextBefore keeps full display and load_older action fallback", async () => {
    const actionRequests: Array<Record<string, unknown>> = [];
    const messageRequests: URL[] = [];
    const mockFetch = (async (input: RequestInfo | URL, init?: RequestInit) => {
      const url = new URL(String(input), "http://localhost:7320");
      if (url.pathname.endsWith("/messages")) {
        messageRequests.push(url);
        return jsonResponse({
          ok: true,
          feed: {
            seatId: "seat-a",
            connected: true,
            hasMore: true,
            loadingOlder: false,
            updatedAt: "2026-12-16T08:00:05Z",
            messages: [
              { id: "m-1", role: "user", ts: null, text: "Old plugin message 1" },
              { id: "m-2", role: "assistant", ts: null, text: "Old plugin message 2" },
            ],
          },
        });
      }
      if (url.pathname.endsWith("/action")) {
        const body = JSON.parse(String(init?.body ?? "{}")) as Record<string, unknown>;
        actionRequests.push(body);
        return jsonResponse({
          ok: true,
          result: {
            ok: true,
            action: body.action,
            seatId: "seat-a",
            loadedMore: true,
            feed: {
              seatId: "seat-a",
              connected: true,
              hasMore: false,
              loadingOlder: false,
              updatedAt: "2026-12-16T08:01:00Z",
              messages: [
                { id: "m-0", role: "user", ts: null, text: "Old plugin earlier message" },
                { id: "m-1", role: "user", ts: null, text: "Old plugin message 1" },
                { id: "m-2", role: "assistant", ts: null, text: "Old plugin message 2" },
              ],
            },
          },
        });
      }
      return jsonResponse({ ok: true, feeds: [] });
    }) as unknown as typeof fetch;

    await renderView(makeSeat(), mockFetch, 0);
    expect(messageRequests[0]!.searchParams.get("limit")).toBe("50");
    expect(mountEl!.textContent).toContain("Old plugin message 1");
    expect(mountEl!.textContent).toContain("Old plugin message 2");

    const loadOlderBtn = mountEl!.querySelector<HTMLButtonElement>('[data-plugin-chat-load-older="1"]');
    expect(loadOlderBtn).not.toBeNull();
    await act(async () => {
      loadOlderBtn!.click();
      await new Promise((r) => setTimeout(r, 20));
    });
    await flush(20);
    expect(actionRequests.length).toBe(1);
    expect(actionRequests[0]!.action).toBe("load_older");
    expect(mountEl!.textContent).toContain("Old plugin earlier message");
  });

  test("3b. old plugin polling without rev never sends sinceRev", async () => {
    const messageRequests: URL[] = [];
    const mockFetch = (async (input: RequestInfo | URL) => {
      const url = new URL(String(input), "http://localhost:7320");
      if (url.pathname.endsWith("/messages")) {
        messageRequests.push(url);
        return jsonResponse({
          ok: true,
          feed: {
            seatId: "seat-a",
            connected: true,
            hasMore: false,
            loadingOlder: false,
            updatedAt: "2026-12-16T08:00:05Z",
            messages: [{ id: "old-m1", role: "user", ts: null, text: "Old polling message" }],
          },
        });
      }
      return jsonResponse({ ok: true, feeds: [] });
    }) as unknown as typeof fetch;

    await renderView(makeSeat(), mockFetch, 20);
    await flush(80);
    expect(messageRequests.length).toBeGreaterThanOrEqual(2);
    for (const req of messageRequests) {
      expect(req.searchParams.get("sinceRev")).toBeNull();
    }
    expect(mountEl!.textContent).toContain("Old polling message");
  });

  test("2b. polling rev change merges by stable seq preserving older page, updates tail, keeps nextBefore and scroll", async () => {
    let pollMode: "unchanged" | "changed" = "unchanged";
    const messageRequests: URL[] = [];
    const mockFetch = (async (input: RequestInfo | URL) => {
      const url = new URL(String(input), "http://localhost:7320");
      if (url.pathname.endsWith("/messages")) {
        messageRequests.push(url);
        const before = url.searchParams.get("before");
        const sinceRev = url.searchParams.get("sinceRev");
        if (before === null && sinceRev === null) {
          return jsonResponse({
            ok: true,
            feed: {
              seatId: "seat-a",
              connected: true,
              hasMore: true,
              loadingOlder: false,
              updatedAt: "2026-12-18T04:00:00Z",
              unchanged: false,
              rev: 10,
              totalCount: 6,
              nextBefore: 4,
              messages: [
                { id: "m-4", role: "user", ts: null, text: "Message 4", seq: 4 },
                { id: "m-5", role: "assistant", ts: null, text: "Message 5 v1", seq: 5 },
              ],
              pendingActions: [],
            },
          });
        }
        if (before === "4") {
          return jsonResponse({
            ok: true,
            feed: {
              seatId: "seat-a",
              connected: true,
              hasMore: true,
              loadingOlder: false,
              updatedAt: "2026-12-18T03:59:00Z",
              unchanged: false,
              rev: 10,
              totalCount: 6,
              nextBefore: 2,
              messages: [
                { id: "m-2", role: "user", ts: null, text: "Message 2", seq: 2 },
                { id: "m-3", role: "assistant", ts: null, text: "Message 3", seq: 3 },
              ],
              pendingActions: [],
            },
          });
        }
        if (before === "2") {
          return jsonResponse({
            ok: true,
            feed: {
              seatId: "seat-a",
              connected: true,
              hasMore: false,
              loadingOlder: false,
              updatedAt: "2026-12-18T03:58:00Z",
              unchanged: false,
              rev: 11,
              totalCount: 7,
              nextBefore: null,
              messages: [
                { id: "m-1", role: "user", ts: null, text: "Message 1", seq: 1 },
              ],
              pendingActions: [],
            },
          });
        }
        if (sinceRev === "10") {
          if (pollMode === "unchanged") {
            return jsonResponse({
              ok: true,
              feed: {
                seatId: "seat-a",
                connected: true,
                hasMore: false,
                loadingOlder: false,
                updatedAt: "2026-12-18T04:00:00Z",
                unchanged: true,
                rev: 10,
                totalCount: 6,
                nextBefore: null,
                messages: [],
                pendingActions: [],
              },
            });
          }
          // Rev changed: latest page overlaps at seq 4/5; tail seq 5 changed id/text but seq stays 5, plus new seq 6.
          return jsonResponse({
            ok: true,
            feed: {
              seatId: "seat-a",
              connected: true,
              hasMore: true,
              loadingOlder: false,
              updatedAt: "2026-12-18T04:00:02Z",
              unchanged: false,
              rev: 11,
              totalCount: 7,
              nextBefore: 4,
              messages: [
                { id: "m-4", role: "user", ts: null, text: "Message 4", seq: 4 },
                { id: "m-5-streamed", role: "assistant", ts: null, text: "Message 5 updated", seq: 5 },
                { id: "m-6", role: "user", ts: null, text: "Message 6", seq: 6 },
              ],
              pendingActions: [],
            },
          });
        }
        return jsonResponse({
          ok: true,
          feed: {
            seatId: "seat-a",
            connected: true,
            hasMore: true,
            loadingOlder: false,
            updatedAt: "2026-12-18T04:00:03Z",
            unchanged: true,
            rev: 11,
            totalCount: 7,
            nextBefore: null,
            messages: [],
            pendingActions: [],
          },
        });
      }
      return jsonResponse({ ok: true, feeds: [] });
    }) as unknown as typeof fetch;

    await renderView(makeSeat(), mockFetch, 40);
    // Wait until initial loaded; first poll may fire unchanged.
    const loadOlderBtn = mountEl!.querySelector<HTMLButtonElement>('[data-plugin-chat-load-older="1"]');
    expect(loadOlderBtn).not.toBeNull();
    await act(async () => {
      loadOlderBtn!.click();
      await new Promise((r) => setTimeout(r, 30));
    });
    await flush(20);
    expect(messageRequests.some((u) => u.searchParams.get("before") === "4")).toBe(true);
    expect(mountEl!.textContent).toContain("Message 2");
    expect(mountEl!.textContent).toContain("Message 3");
    expect(mountEl!.textContent).toContain("Message 4");
    expect(mountEl!.textContent).toContain("Message 5 v1");

    const scrollEl = mountEl!.querySelector<HTMLElement>('[data-plugin-chat-scroll="1"]')!;
    Object.defineProperty(scrollEl, "scrollHeight", { configurable: true, value: 1200 });
    Object.defineProperty(scrollEl, "clientHeight", { configurable: true, value: 400 });
    scrollEl.scrollTop = 300;
    await act(async () => {
      scrollEl.dispatchEvent(new win.Event("scroll", { bubbles: true }) as unknown as Event);
    });

    pollMode = "changed";
    await flush(160);
    await flush(30);

    const text = mountEl!.textContent!;
    expect(text).toContain("Message 2");
    expect(text).toContain("Message 3");
    expect(text).toContain("Message 4");
    expect(text).toContain("Message 5 updated");
    expect(text).toContain("Message 6");
    expect(text).not.toContain("Message 5 v1");
    expect((text.match(/Message 4/g) ?? []).length).toBe(1);
    expect((text.match(/Message 5 updated/g) ?? []).length).toBe(1);
    expect(scrollEl.scrollTop).toBe(300);

    // nextBefore must remain the older-loaded cursor (2), not reset to new page's 4.
    await flush(1520);
    await act(async () => {
      const btn2 = mountEl!.querySelector<HTMLButtonElement>('[data-plugin-chat-load-older="1"]');
      expect(btn2).not.toBeNull();
      btn2!.click();
      await new Promise((r) => setTimeout(r, 30));
    });
    await flush(20);
    expect(messageRequests.some((u) => u.searchParams.get("before") === "2")).toBe(true);
    expect(messageRequests.filter((u) => u.searchParams.get("before") === "4").length).toBe(1);
  });

  test("4. api.ts forwards limit/before/sinceRev and normalizes pagination fields (legacy compatible)", async () => {
    const urls: URL[] = [];
    const mockFetch = (async (input: RequestInfo | URL) => {
      const url = new URL(String(input), "http://localhost:7320");
      urls.push(url);
      return jsonResponse({
        ok: true,
        feed: {
          seatId: "seat-a",
          connected: true,
          hasMore: true,
          loadingOlder: false,
          updatedAt: null,
          unchanged: false,
          rev: 9,
          totalCount: 200,
          nextBefore: 151,
          messages: [{ id: "m1", role: "user", ts: null, text: "hi", seq: 7 }, { id: "m2", role: "assistant", ts: null, text: "bad seq", seq: -2 }],
        },
      });
    }) as unknown as typeof fetch;

    const snap = await fetchPluginChatMessages("demo-feed", "seat-a", "/tmp/demo", mockFetch, {
      limit: 50,
      before: 151,
      sinceRev: 9,
    });
    expect(urls[0]!.searchParams.get("limit")).toBe("50");
    expect(urls[0]!.searchParams.get("before")).toBe("151");
    expect(urls[0]!.searchParams.get("sinceRev")).toBe("9");
    expect(urls[0]!.searchParams.get("dir")).toBe("/tmp/demo");
    expect(snap.unchanged).toBe(false);
    expect(snap.rev).toBe(9);
    expect(snap.totalCount).toBe(200);
    expect(snap.nextBefore).toBe(151);
    expect(snap.messages[0]?.seq).toBe(7);
    expect(snap.messages[1]?.seq).toBeUndefined();

    const snap2 = await fetchPluginChatMessages("demo-feed", "seat-a", { limit: 25, sinceRev: 0 }, mockFetch);
    expect(snap2.seatId).toBe("seat-a");
    expect(urls[1]!.searchParams.get("limit")).toBe("25");
    expect(urls[1]!.searchParams.get("sinceRev")).toBe("0");
    expect(urls[1]!.searchParams.has("before")).toBe(false);

    // Legacy response without new fields normalizes without inventing values
    const legacyFetch = (async () => jsonResponse({
      ok: true,
      feed: {
        seatId: "seat-a",
        connected: true,
        hasMore: false,
        loadingOlder: false,
        updatedAt: null,
        messages: [{ id: "old", role: "assistant", ts: null, text: "legacy" }],
      },
    })) as unknown as typeof fetch;
    const legacySnap = await fetchPluginChatMessages("demo-feed", "seat-a", undefined, legacyFetch);
    expect(legacySnap.unchanged).toBeUndefined();
    expect(legacySnap.rev).toBeUndefined();
    expect(legacySnap.nextBefore).toBeUndefined();
    expect(legacySnap.messages[0]?.text).toBe("legacy");
    expect(legacySnap.messages[0]?.seq).toBeUndefined();
  });
});
