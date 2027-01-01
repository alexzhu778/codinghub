import { afterEach, beforeEach, describe, expect, test } from "bun:test";
import { act, createElement } from "react";
import { createRoot, type Root } from "react-dom/client";
import { Window } from "happy-dom";

import { SettingsProvider } from "../../lib/settings.ts";
import { PluginSeatRow } from "./CodingHubSidebar.tsx";
import { PluginChatView, resetPluginChatDraftStoreForTests } from "./PluginChatView.tsx";
import type { PluginChatFeedInfo, PluginChatSeat, SelectedPluginSeat } from "./types.ts";

let win: Window;
let root: Root | null = null;
let mountEl: HTMLDivElement | null = null;
const originalFetch = globalThis.fetch;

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
  (globalThis as unknown as Record<string, unknown>).MouseEvent = win.MouseEvent;
  (globalThis as unknown as Record<string, unknown>).KeyboardEvent = win.KeyboardEvent;
  (globalThis as unknown as Record<string, unknown>).sessionStorage = win.sessionStorage;
  (globalThis as unknown as Record<string, unknown>).localStorage = win.localStorage;
  win.localStorage.setItem("ovis:settings", JSON.stringify({ language: "zh" }));
  mountEl = win.document.createElement("div") as unknown as HTMLDivElement;
  win.document.body.appendChild(mountEl as unknown as Parameters<typeof win.document.body.appendChild>[0]);
  root = createRoot(mountEl);
}

function makeSelection(overrides?: {
  feedConnected?: boolean;
  seat?: Partial<PluginChatSeat>;
}): SelectedPluginSeat {
  return {
    pluginName: "demo-ext-chat",
    feedTitle: "External Chat",
    feedReady: true,
    feedConnected: overrides?.feedConnected ?? true,
    bridgeRunning: true,
    extensionConnected: true,
    feedHint: "",
    dir: "/tmp/demo-ws",
    seat: {
      id: "seat-462",
      label: "ext-seat-462",
      status: "online",
      capabilities: { canSend: true, canLoadOlder: true },
      ...overrides?.seat,
    },
  };
}

function jsonResponse(body: unknown, status = 200): Response {
  return {
    ok: status >= 200 && status < 300,
    status,
    statusText: status === 409 ? "Conflict" : "OK",
    headers: new Headers({ "Content-Type": "application/json" }),
    json: async () => body,
    text: async () => JSON.stringify(body),
  } as unknown as Response;
}

async function flushTicks(n = 4) {
  for (let i = 0; i < n; i += 1) {
    await act(async () => {
      await new Promise((r) => setTimeout(r, 10));
    });
  }
}

async function flushMs(ms: number) {
  await act(async () => {
    await new Promise((r) => setTimeout(r, ms));
  });
}

function setTextareaValue(textarea: HTMLTextAreaElement, value: string) {
  const nativeSetter = Object.getOwnPropertyDescriptor(win.HTMLTextAreaElement.prototype, "value")?.set;
  nativeSetter?.call(textarea, value);
  textarea.dispatchEvent(new win.Event("input", { bubbles: true }) as unknown as Event);
}

describe("I-462 plugin chat connection state and seat-not-connected提示", () => {
  beforeEach(() => {
    installDom();
    resetPluginChatDraftStoreForTests();
  });

  afterEach(async () => {
    globalThis.fetch = originalFetch;
    if (root) {
      await act(async () => {
        root!.unmount();
      });
      root = null;
    }
    if (mountEl) {
      mountEl.remove();
      mountEl = null;
    }
    resetPluginChatDraftStoreForTests();
    win.close();
  });

  test("1. poll unchanged merges connected/bridge/extension/modelControl and recovers without reload", async () => {
    let phase: "up" | "down" = "up";
    const fetchMock = (async (input: RequestInfo | URL) => {
      const url = new URL(String(input), "http://localhost:7320");
      if (url.pathname.endsWith("/messages")) {
        const sinceRev = url.searchParams.get("sinceRev");
        if (sinceRev === null) {
          return jsonResponse({
            feed: {
              seatId: "seat-462",
              connected: true,
              bridgeRunning: true,
              extensionConnected: true,
              hasMore: false,
              loadingOlder: false,
              updatedAt: "2026-12-22T10:00:00.000Z",
              unchanged: false,
              rev: 3,
              messages: [{ id: "m1", role: "assistant", ts: null, text: "hello i462", seq: 1 }],
              pendingActions: [],
              modelControl: {
                currentModel: "model-a",
                models: [{ id: "model-a" }, { id: "model-b" }],
                canSwitchModel: true,
                canRefreshModels: true,
              },
            },
          });
        }
        if (phase === "down") {
          return jsonResponse({
            feed: {
              seatId: "seat-462",
              connected: false,
              bridgeRunning: true,
              extensionConnected: false,
              hasMore: false,
              loadingOlder: false,
              updatedAt: "2026-12-22T10:00:00.000Z",
              unchanged: true,
              rev: 3,
              messages: [],
              pendingActions: [],
              modelControl: {
                currentModel: "model-b",
                models: [{ id: "model-a" }, { id: "model-b" }],
                canSwitchModel: true,
                canRefreshModels: true,
              },
            },
          });
        }
        return jsonResponse({
          feed: {
            seatId: "seat-462",
            connected: true,
            bridgeRunning: true,
            extensionConnected: true,
            hasMore: false,
            loadingOlder: false,
            updatedAt: "2026-12-22T10:00:00.000Z",
            unchanged: true,
            rev: 3,
            messages: [],
            pendingActions: [],
            modelControl: {
              currentModel: "model-b",
              models: [{ id: "model-a" }, { id: "model-b" }],
              canSwitchModel: true,
              canRefreshModels: true,
            },
          },
        });
      }
      return jsonResponse({ ok: true });
    }) as typeof fetch;

    await act(async () => {
      root!.render(
        createElement(
          SettingsProvider,
          null,
          createElement(PluginChatView, { selection: makeSelection(), fetchImpl: fetchMock, pollMs: 25 }),
        ),
      );
    });
    await flushTicks();
    expect(mountEl!.querySelector('[data-plugin-chat-status="connected"]')).toBeTruthy();
    expect(mountEl!.textContent).toContain("hello i462");

    phase = "down";
    await flushMs(120);
    expect(mountEl!.querySelector('[data-plugin-chat-status="disconnected"]')).toBeTruthy();
    expect(mountEl!.querySelector('[data-plugin-chat-status="connected"]')).toBeNull();
    expect(mountEl!.querySelector('[data-plugin-chat-disconnected="1"]')?.getAttribute("data-plugin-chat-disconnect-state")).toBe("extension_disconnected");
    expect(mountEl!.textContent).toContain("hello i462");
    expect(mountEl!.querySelector('[data-plugin-chat-model-pill="1"]')?.getAttribute("data-plugin-chat-model-current")).toBe("model-b");

    phase = "up";
    await flushMs(150);
    expect(mountEl!.querySelector('[data-plugin-chat-status="connected"]')).toBeTruthy();
    expect(mountEl!.querySelector('[data-plugin-chat-disconnected="1"]')).toBeNull();
    expect(mountEl!.textContent).toContain("hello i462");
  });

  test("2. without snapshot, offline per-seat status does not light green from feedConnected", async () => {
    const fetchMock = (async () => {
      await new Promise<never>(() => {});
      return jsonResponse({ ok: true });
    }) as unknown as typeof fetch;

    await act(async () => {
      root!.render(
        createElement(
          SettingsProvider,
          null,
          createElement(PluginChatView, {
            selection: makeSelection({ feedConnected: true, seat: { status: "offline" } }),
            fetchImpl: fetchMock,
            pollMs: 60_000,
          }),
        ),
      );
    });
    await flushTicks();

    expect(mountEl!.querySelector('[data-plugin-chat-status="disconnected"]')).toBeTruthy();
    expect(mountEl!.querySelector('[data-plugin-chat-status="connected"]')).toBeNull();
  });

  test("3a. send_message HTTP SEAT_NOT_CONNECTED shows readable tab-not-checked-in提示 and keeps draft", async () => {
    const fetchMock = (async (input: RequestInfo | URL) => {
      const url = String(input);
      if (url.includes("/messages")) {
        return jsonResponse({
          feed: {
            seatId: "seat-462",
            connected: true,
            hasMore: false,
            loadingOlder: false,
            updatedAt: null,
            messages: [],
          },
        });
      }
      if (url.includes("/action")) {
        return jsonResponse({ ok: false, code: "SEAT_NOT_CONNECTED", error: "SEAT_NOT_CONNECTED" }, 409);
      }
      return jsonResponse({ ok: true });
    }) as typeof fetch;

    await act(async () => {
      root!.render(
        createElement(
          SettingsProvider,
          null,
          createElement(PluginChatView, { selection: makeSelection(), fetchImpl: fetchMock, pollMs: 60_000 }),
        ),
      );
    });
    await flushTicks();

    const textarea = mountEl!.querySelector('[data-plugin-chat-input="1"]') as HTMLTextAreaElement;
    await act(async () => {
      setTextareaValue(textarea, "draft for i462");
    });
    const sendBtn = mountEl!.querySelector('[data-plugin-chat-send="1"]') as HTMLButtonElement;
    await act(async () => {
      sendBtn.click();
    });
    await flushTicks();

    const errEl = mountEl!.querySelector('[data-plugin-chat-error="1"]');
    expect(errEl).toBeTruthy();
    expect(errEl?.textContent || "").toContain("标签页未报到");
    expect(textarea.value).toBe("draft for i462");
  });

  test("3b. send_message result SEAT_NOT_CONNECTED shows readable tab-not-checked-in提示", async () => {
    const fetchMock = (async (input: RequestInfo | URL) => {
      const url = String(input);
      if (url.includes("/messages")) {
        return jsonResponse({
          feed: {
            seatId: "seat-462",
            connected: true,
            hasMore: false,
            loadingOlder: false,
            updatedAt: null,
            messages: [],
          },
        });
      }
      if (url.includes("/action")) {
        return jsonResponse({
          ok: true,
          result: { ok: false, code: "SEAT_NOT_CONNECTED", error: "SEAT_NOT_CONNECTED", message: "SEAT_NOT_CONNECTED" },
        });
      }
      return jsonResponse({ ok: true });
    }) as typeof fetch;

    await act(async () => {
      root!.render(
        createElement(
          SettingsProvider,
          null,
          createElement(PluginChatView, { selection: makeSelection(), fetchImpl: fetchMock, pollMs: 60_000 }),
        ),
      );
    });
    await flushTicks();

    const textarea = mountEl!.querySelector('[data-plugin-chat-input="1"]') as HTMLTextAreaElement;
    await act(async () => {
      setTextareaValue(textarea, "second draft");
    });
    const sendBtn = mountEl!.querySelector('[data-plugin-chat-send="1"]') as HTMLButtonElement;
    await act(async () => {
      sendBtn.click();
    });
    await flushTicks();

    const errEl = mountEl!.querySelector('[data-plugin-chat-error="1"]');
    expect(errEl?.textContent || "").toContain("标签页未报到");
    expect(textarea.value).toBe("second draft");
  });

  test("4. sidebar send-init-prompt SEAT_NOT_CONNECTED toast shows tab-not-checked-in提示", async () => {
    globalThis.fetch = (async (input: RequestInfo | URL) => {
      const url = String(input);
      if (url.includes("/action")) {
        return jsonResponse({ ok: false, code: "SEAT_NOT_CONNECTED", error: "SEAT_NOT_CONNECTED" }, 409);
      }
      return jsonResponse({ ok: true });
    }) as typeof fetch;

    const feed: PluginChatFeedInfo = {
      name: "demo-ext-chat",
      title: "External Chat",
      ready: true,
      connected: true,
      hint: "",
      seats: [],
    };
    const seat: PluginChatSeat = {
      id: "seat-462",
      label: "ext-seat-462",
      status: "online",
      capabilities: { canSend: true, canLoadOlder: true },
      copyActions: [{ id: "init-prompt", label: "Send init prompt", text: "Please init", mode: "send" }],
    };

    await act(async () => {
      root!.render(
        createElement(
          SettingsProvider,
          null,
          createElement(PluginSeatRow, { feed, seat, selected: false, dir: "/tmp/demo-ws", onOpen: () => {} }),
        ),
      );
    });
    await flushTicks();

    const row = mountEl!.querySelector('[data-plugin-seat-row="demo-ext-chat:seat-462"]')!;
    await act(async () => {
      row.querySelector<HTMLButtonElement>("[data-plugin-seat-menu-btn]")!.click();
    });
    await flushTicks();
    const sendBtn = mountEl!.querySelector<HTMLButtonElement>('[data-plugin-seat-send-action="init-prompt"]')!;
    expect(sendBtn).toBeTruthy();
    await act(async () => {
      sendBtn.click();
    });
    await flushTicks();

    const toast = mountEl!.querySelector('[data-plugin-seat-copied-toast="1"]');
    expect(toast?.textContent || "").toContain("标签页未报到");
  });
});
