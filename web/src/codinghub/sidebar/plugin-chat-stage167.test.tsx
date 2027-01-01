import { afterEach, beforeEach, describe, expect, test } from "bun:test";
import { act, createElement } from "react";
import { createRoot, type Root } from "react-dom/client";
import { Window } from "happy-dom";

import { SettingsProvider } from "../../lib/settings.ts";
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
  (globalThis as unknown as Record<string, unknown>).MouseEvent = win.MouseEvent;
  (globalThis as unknown as Record<string, unknown>).KeyboardEvent = win.KeyboardEvent;
  (globalThis as unknown as Record<string, unknown>).sessionStorage = win.sessionStorage;
  mountEl = win.document.createElement("div") as unknown as HTMLDivElement;
  win.document.body.appendChild(mountEl as unknown as Parameters<typeof win.document.body.appendChild>[0]);
  root = createRoot(mountEl);
}

function makeSelection(overrides?: Partial<SelectedPluginSeat["seat"]>): SelectedPluginSeat {
  return {
    pluginName: "demo-ext-chat",
    feedTitle: "External Chat",
    feedReady: true,
    feedConnected: true,
    bridgeRunning: true,
    extensionConnected: true,
    feedHint: "",
    dir: "/tmp/demo-ws",
    seat: {
      id: "seat-167",
      label: "ext-seat-1",
      status: "online",
      capabilities: { canSend: true, canLoadOlder: true },
      ...overrides,
    },
  };
}

function jsonResponse(body: unknown, status = 200): Response {
  return {
    ok: status >= 200 && status < 300,
    status,
    statusText: status === 423 ? "Locked" : "OK",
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

describe("Stage 167 PluginChatView & plugin-chat-feed delivery lock thin linkage", () => {
  beforeEach(() => {
    installDom();
    resetPluginChatDraftStoreForTests();
  });

  afterEach(async () => {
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
  });

  test("2. renders countdown banner during delivering_countdown while keeping draft editable", async () => {
    const fetchMock = (async (input: RequestInfo | URL) => {
      const url = String(input);
      if (url.includes("/messages")) {
        return jsonResponse({
          feed: {
            seatId: "seat-167",
            connected: true,
            hasMore: false,
            loadingOlder: false,
            updatedAt: "2026-12-19T10:00:00.000Z",
            messages: [{ id: "m1", role: "assistant", ts: null, text: "ready", seq: 1 }],
            deliveryLock: {
              phase: "delivering_countdown",
              countdownSec: 7,
              reason: "dispatch",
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
          createElement(PluginChatView, {
            selection: makeSelection(),
            fetchImpl: fetchMock,
            pollMs: 60_000,
          }),
        ),
      );
    });
    await flushTicks();

    const banner = mountEl!.querySelector('[data-plugin-chat-delivery-countdown="1"]');
    expect(banner).toBeTruthy();
    expect(banner?.textContent || "").toContain("7");
    expect(mountEl!.querySelector('[data-plugin-chat-delivery-overlay="1"]')).toBeNull();
    const textarea = mountEl!.querySelector('[data-plugin-chat-input="1"]') as HTMLTextAreaElement;
    expect(textarea.disabled).toBe(false);
  });

  test("3. disables composer and shows lock overlay during delivering_locked", async () => {
    const fetchMock = (async (input: RequestInfo | URL) => {
      const url = String(input);
      if (url.includes("/messages")) {
        return jsonResponse({
          feed: {
            seatId: "seat-167",
            connected: true,
            hasMore: false,
            loadingOlder: false,
            updatedAt: "2026-12-19T10:00:00.000Z",
            messages: [],
            deliveryLock: {
              phase: "delivering_locked",
              countdownSec: 0,
              reason: "dispatch",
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
          createElement(PluginChatView, {
            selection: makeSelection(),
            fetchImpl: fetchMock,
            pollMs: 60_000,
          }),
        ),
      );
    });
    await flushTicks();

    expect(mountEl!.querySelector('[data-plugin-chat-delivery-overlay="1"]')).toBeTruthy();
    const textarea = mountEl!.querySelector('[data-plugin-chat-input="1"]') as HTMLTextAreaElement;
    const sendBtn = mountEl!.querySelector('[data-plugin-chat-send="1"]') as HTMLButtonElement;
    expect(textarea.disabled).toBe(true);
    expect(sendBtn.disabled).toBe(true);
  });

  test("4. preserves user draft and shows locked error on HTTP 423 Locked from send_message", async () => {
    const fetchMock = (async (input: RequestInfo | URL) => {
      const url = String(input);
      if (url.includes("/messages")) {
        return jsonResponse({
          feed: {
            seatId: "seat-167",
            connected: true,
            hasMore: false,
            loadingOlder: false,
            updatedAt: "2026-12-19T10:00:00.000Z",
            messages: [],
          },
        });
      }
      if (url.includes("/action")) {
        return jsonResponse(
          {
            ok: false,
            code: "delivery_locked",
            error: "自动投递中，请稍候",
          },
          423,
        );
      }
      return jsonResponse({ ok: true });
    }) as typeof fetch;

    await act(async () => {
      root!.render(
        createElement(
          SettingsProvider,
          null,
          createElement(PluginChatView, {
            selection: makeSelection(),
            fetchImpl: fetchMock,
            pollMs: 60_000,
          }),
        ),
      );
    });
    await flushTicks();

    const textarea = mountEl!.querySelector('[data-plugin-chat-input="1"]') as HTMLTextAreaElement;
    const nativeSetter = Object.getOwnPropertyDescriptor(win.HTMLTextAreaElement.prototype, "value")?.set;
    await act(async () => {
      nativeSetter?.call(textarea, "my important draft");
      textarea.dispatchEvent(new win.Event("input", { bubbles: true }) as unknown as Event);
    });

    const sendBtn = mountEl!.querySelector('[data-plugin-chat-send="1"]') as HTMLButtonElement;
    await act(async () => {
      sendBtn.click();
    });
    await flushTicks();

    const errEl = mountEl!.querySelector('[data-plugin-chat-error="1"]');
    expect(errEl).toBeTruthy();
    expect(textarea.value).toBe("my important draft");
  });
});
