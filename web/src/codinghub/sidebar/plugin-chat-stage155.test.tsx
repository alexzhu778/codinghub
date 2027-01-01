import { afterEach, beforeEach, describe, expect, test } from "bun:test";
import { readFileSync } from "node:fs";
import { createElement, act } from "react";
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
  (globalThis as unknown as Record<string, unknown>).KeyboardEvent = win.KeyboardEvent;
  (globalThis as unknown as Record<string, unknown>).File = win.File;
  (globalThis as unknown as Record<string, unknown>).sessionStorage = win.sessionStorage;
  (globalThis as unknown as Record<string, unknown>).localStorage = win.localStorage;
  mountEl = win.document.createElement("div") as unknown as HTMLDivElement;
  win.document.body.appendChild(mountEl as unknown as Parameters<typeof win.document.body.appendChild>[0]);
  root = createRoot(mountEl);
}

async function flush(ms = 10) {
  await act(async () => {
    await new Promise((r) => setTimeout(r, ms));
  });
}

function makeSeat(id: string, label: string, canSend = true): SelectedPluginSeat {
  return {
    pluginName: "demo-feed",
    feedTitle: "Demo Feed",
    feedReady: true,
    feedConnected: true,
    feedHint: "",
    seat: {
      id,
      label,
      status: "online",
      capabilities: { canSend, canLoadOlder: true },
    },
    dir: "/tmp/demo-project",
  };
}

function setTextareaValue(textarea: HTMLTextAreaElement, value: string) {
  const setter = Object.getOwnPropertyDescriptor(win.HTMLTextAreaElement.prototype, "value")!.set!;
  setter.call(textarea, value);
  textarea.dispatchEvent(new win.Event("input", { bubbles: true }) as unknown as Event);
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
  if (win) {
    win.close();
  }
});

describe("Stage 155: PluginChatView 5 UX enhancements", () => {
  test("1. sidebar.css aligns .ch-pchat-composer outer background to transparent with no border-top", () => {
    const css = readFileSync(new URL("./sidebar.css", import.meta.url), "utf8");
    const match = /\.ch-pchat-composer\s*\{([^}]*)\}/.exec(css);
    expect(match).not.toBeNull();
    const body = match![1]!;
    expect(body).toContain("background: transparent;");
    expect(body).not.toContain("var(--bg-panel");
    expect(body).toContain("border-top: none;");
  });

  test("2. persists drafts per pluginName:seatId across seat switches and clears only sent seat", async () => {
    const mockFetch = (async (input: RequestInfo | URL) => {
      const url = String(input);
      if (url.includes("/messages")) {
        const seatId = new URL(url, "http://localhost:7320").searchParams.get("seatId") || "seat-a";
        return {
          ok: true,
          status: 200,
          json: async () => ({
            ok: true,
            feed: {
              seatId,
              connected: true,
              hasMore: false,
              loadingOlder: false,
              updatedAt: "2026-12-16T20:00:00Z",
              messages: [{ id: "m1", role: "assistant", ts: null, text: `Hi ${seatId}` }],
              pendingActions: [],
            },
          }),
        };
      }
      return {
        ok: true,
        status: 200,
        json: async () => ({
          ok: true,
          result: { ok: true, sent: true },
        }),
      };
    }) as unknown as typeof fetch;

    const seatA = makeSeat("seat-a", "Seat A");
    const seatB = makeSeat("seat-b", "Seat B");

    await act(async () => {
      root!.render(
        createElement(SettingsProvider, {
          children: createElement(PluginChatView, { selection: seatA, fetchImpl: mockFetch, pollMs: 0 }),
        }),
      );
    });
    await flush();

    let textarea = mountEl!.querySelector<HTMLTextAreaElement>('[data-plugin-chat-input="1"]')!;
    await act(async () => { setTextareaValue(textarea, "Draft for A"); });
    expect(win.sessionStorage.getItem("ch:pchat:draft:demo-feed:seat-a")).toBe("Draft for A");

    // Switch to Seat B
    await act(async () => {
      root!.render(
        createElement(SettingsProvider, {
          children: createElement(PluginChatView, { selection: seatB, fetchImpl: mockFetch, pollMs: 0 }),
        }),
      );
    });
    await flush();
    textarea = mountEl!.querySelector<HTMLTextAreaElement>('[data-plugin-chat-input="1"]')!;
    expect(textarea.value).toBe("");
    await act(async () => { setTextareaValue(textarea, "Draft for B"); });

    // Switch back to Seat A -> draft preserved
    await act(async () => {
      root!.render(
        createElement(SettingsProvider, {
          children: createElement(PluginChatView, { selection: seatA, fetchImpl: mockFetch, pollMs: 0 }),
        }),
      );
    });
    await flush();
    textarea = mountEl!.querySelector<HTMLTextAreaElement>('[data-plugin-chat-input="1"]')!;
    expect(textarea.value).toBe("Draft for A");

    // Send Seat A -> clears A, keeps B
    const sendBtn = mountEl!.querySelector<HTMLButtonElement>('[data-plugin-chat-send="1"]')!;
    await act(async () => { sendBtn.click(); });
    await flush();
    expect(textarea.value).toBe("");
    expect(win.sessionStorage.getItem("ch:pchat:draft:demo-feed:seat-a")).toBeNull();
    expect(win.sessionStorage.getItem("ch:pchat:draft:demo-feed:seat-b")).toBe("Draft for B");
  });

  test("3. renders optimistic message immediately, deduplicates on snapshot arrival, and rolls back on failure", async () => {
    let resolveSend!: (val: unknown) => void;
    let shouldFail = false;
    let remoteMessages: Array<{ id: string; role: "assistant" | "user"; ts: null; text: string }> = [
      { id: "m1", role: "assistant", ts: null, text: "Hello" },
    ];

    const mockFetch = (async (input: RequestInfo | URL, init?: RequestInit) => {
      const url = String(input);
      if (url.includes("/messages")) {
        return {
          ok: true,
          status: 200,
          json: async () => ({
            ok: true,
            feed: {
              seatId: "seat-opt",
              connected: true,
              hasMore: false,
              loadingOlder: false,
              updatedAt: "2026-12-16T20:00:00Z",
              messages: remoteMessages,
              pendingActions: [],
            },
          }),
        };
      }
      if (url.includes("/action")) {
        const body = JSON.parse(String(init?.body || "{}"));
        if (shouldFail) {
          return {
            ok: true,
            status: 200,
            json: async () => ({ ok: true, result: { ok: false, message: "bridge_offline" } }),
          };
        }
        return await new Promise((resolve) => {
          resolveSend = () => {
            remoteMessages = [
              ...remoteMessages,
              { id: "m2", role: "user", ts: null, text: body.text },
            ];
            resolve({
              ok: true,
              status: 200,
              json: async () => ({
                ok: true,
                result: {
                  ok: true,
                  sent: true,
                  feed: {
                    seatId: "seat-opt",
                    connected: true,
                    hasMore: false,
                    loadingOlder: false,
                    updatedAt: "2026-12-16T20:00:02Z",
                    messages: remoteMessages,
                    pendingActions: [],
                  },
                },
              }),
            });
          };
        });
      }
      return { ok: true, status: 200, json: async () => ({ ok: true }) };
    }) as unknown as typeof fetch;

    const seat = makeSeat("seat-opt", "Opt Seat");
    await act(async () => {
      root!.render(
        createElement(SettingsProvider, {
          children: createElement(PluginChatView, { selection: seat, fetchImpl: mockFetch, pollMs: 0 }),
        }),
      );
    });
    await flush();

    const textarea = mountEl!.querySelector<HTMLTextAreaElement>('[data-plugin-chat-input="1"]')!;
    await act(async () => { setTextareaValue(textarea, "Optimistic ping"); });
    const sendBtn = mountEl!.querySelector<HTMLButtonElement>('[data-plugin-chat-send="1"]')!;
    await act(async () => { sendBtn.click(); });
    await flush(5);

    // Immediately visible as optimistic bubble while request is still in-flight
    expect(mountEl!.querySelectorAll("[data-plugin-chat-optimistic]").length).toBe(1);
    expect(textarea.value).toBe("");

    // Resolve send with matching snapshot -> optimistic bubble deduplicated
    await act(async () => { resolveSend(null); });
    await flush();
    expect(mountEl!.querySelectorAll("[data-plugin-chat-optimistic]").length).toBe(0);
    expect(mountEl!.textContent).toContain("Optimistic ping");

    // Failure -> removes optimistic bubble and restores draft
    shouldFail = true;
    await act(async () => { setTextareaValue(textarea, "Will fail"); });
    await act(async () => { sendBtn.click(); });
    await flush();
    expect(mountEl!.querySelectorAll("[data-plugin-chat-optimistic]").length).toBe(0);
    expect(textarea.value).toBe("Will fail");
    expect(mountEl!.querySelector('[data-plugin-chat-error="1"]')?.textContent).toContain("bridge_offline");
  });

  test("4. supports image file attach, validation errors, removal, and pure-image send", async () => {
    const sentBodies: Array<Record<string, unknown>> = [];
    const mockFetch = (async (input: RequestInfo | URL, init?: RequestInit) => {
      const url = String(input);
      if (url.includes("/messages")) {
        return {
          ok: true,
          status: 200,
          json: async () => ({
            ok: true,
            feed: {
              seatId: "seat-img",
              connected: true,
              hasMore: false,
              loadingOlder: false,
              updatedAt: "2026-12-16T20:00:00Z",
              messages: [],
              pendingActions: [],
            },
          }),
        };
      }
      if (url.includes("/action")) {
        sentBodies.push(JSON.parse(String(init?.body || "{}")));
        return { ok: true, status: 200, json: async () => ({ ok: true, result: { ok: true, sent: true } }) };
      }
      return { ok: true, status: 200, json: async () => ({ ok: true }) };
    }) as unknown as typeof fetch;

    const seat = makeSeat("seat-img", "Img Seat");
    await act(async () => {
      root!.render(
        createElement(SettingsProvider, {
          children: createElement(PluginChatView, { selection: seat, fetchImpl: mockFetch, pollMs: 0 }),
        }),
      );
    });
    await flush();

    const fileInput = mountEl!.querySelector<HTMLInputElement>('[data-plugin-chat-file-input="1"]')!;
    const pngFile = new win.File([new Uint8Array([137, 80, 78, 71])], "clip.png", { type: "image/png" });
    const badFile = new win.File([new Uint8Array([1, 2, 3])], "bad.txt", { type: "text/plain" });

    // Invalid file shows error alert
    Object.defineProperty(fileInput, "files", { value: [badFile], configurable: true });
    await act(async () => {
      fileInput.dispatchEvent(new win.Event("change", { bubbles: true }) as unknown as Event);
    });
    await flush();
    expect(mountEl!.querySelector('[data-plugin-chat-error="1"]')).not.toBeNull();
    expect(mountEl!.querySelector('[data-plugin-chat-attachments="1"]')).toBeNull();

    // Valid PNG attaches thumbnail & enables pure-image send
    Object.defineProperty(fileInput, "files", { value: [pngFile], configurable: true });
    await act(async () => {
      fileInput.dispatchEvent(new win.Event("change", { bubbles: true }) as unknown as Event);
    });
    await flush();
    expect(mountEl!.querySelectorAll("[data-plugin-chat-attachment-item]").length).toBe(1);
    const sendBtn = mountEl!.querySelector<HTMLButtonElement>('[data-plugin-chat-send="1"]')!;
    expect(sendBtn.disabled).toBe(false);

    await act(async () => { sendBtn.click(); });
    await flush();
    expect(sentBodies.length).toBe(1);
    expect(sentBodies[0]!.action).toBe("send_message");
    expect(sentBodies[0]!.text).toBe("");
    const atts = sentBodies[0]!.attachments as Array<{ name: string; mimeType: string; dataBase64: string }>;
    expect(atts.length).toBe(1);
    expect(atts[0]!.name).toBe("clip.png");
    expect(atts[0]!.mimeType).toBe("image/png");
    expect(atts[0]!.dataBase64.length).toBeGreaterThan(0);
  });

  test("5. renders pendingActions cards, forwards trigger_action clicks, and disables in watching/read-only mode", async () => {
    const actionBodies: Array<Record<string, unknown>> = [];
    const mockFetch = (async (input: RequestInfo | URL, init?: RequestInit) => {
      const url = String(input);
      if (url.includes("/messages")) {
        return {
          ok: true,
          status: 200,
          json: async () => ({
            ok: true,
            feed: {
              seatId: "seat-act",
              connected: true,
              hasMore: false,
              loadingOlder: false,
              updatedAt: "2026-12-16T20:00:00Z",
              messages: [{ id: "m1", role: "assistant", ts: null, text: "Need approval" }],
              pendingActions: [
                {
                  id: "act-42",
                  title: "Run command",
                  summary: "Execute unit test suite",
                  buttons: [
                    { id: "allow", label: "Allow", variant: "primary" },
                    { id: "deny", label: "Deny", variant: "danger" },
                  ],
                },
              ],
            },
          }),
        };
      }
      if (url.includes("/action")) {
        const body = JSON.parse(String(init?.body || "{}"));
        actionBodies.push(body);
        return {
          ok: true,
          status: 200,
          json: async () => ({
            ok: true,
            result: {
              ok: true,
              triggered: true,
              feed: {
                seatId: "seat-act",
                connected: true,
                hasMore: false,
                loadingOlder: false,
                updatedAt: "2026-12-16T20:00:05Z",
                messages: [{ id: "m1", role: "assistant", ts: null, text: "Approved" }],
                pendingActions: [],
              },
            },
          }),
        };
      }
      return { ok: true, status: 200, json: async () => ({ ok: true }) };
    }) as unknown as typeof fetch;

    const seat = makeSeat("seat-act", "Action Seat", true);
    await act(async () => {
      root!.render(
        createElement(SettingsProvider, {
          children: createElement(PluginChatView, { selection: seat, fetchImpl: mockFetch, pollMs: 0 }),
        }),
      );
    });
    await flush();

    const allowBtn = mountEl!.querySelector<HTMLButtonElement>('[data-plugin-chat-pending-btn="act-42:allow"]')!;
    expect(allowBtn).not.toBeNull();
    expect(allowBtn.disabled).toBe(false);
    expect(allowBtn.className).toContain("is-primary");

    await act(async () => { allowBtn.click(); });
    await flush();
    expect(actionBodies.length).toBe(1);
    expect(actionBodies[0]).toMatchObject({
      action: "trigger_action",
      seatId: "seat-act",
      actionId: "act-42",
      buttonId: "allow",
    });
    expect(mountEl!.querySelector('[data-plugin-chat-pending-actions="1"]')).toBeNull();

    // Watching mode disables buttons & shows read-only hint
    const seatWatch = makeSeat("seat-act-watch", "Action Seat Watch", true);
    await act(async () => {
      root!.render(
        createElement(SettingsProvider, {
          children: createElement(PluginChatView, { selection: seatWatch, watching: true, fetchImpl: mockFetch, pollMs: 0 }),
        }),
      );
    });
    await flush();
    const watchedBtn = mountEl!.querySelector<HTMLButtonElement>('[data-plugin-chat-pending-btn="act-42:allow"]')!;
    expect(watchedBtn.disabled).toBe(true);
    expect(mountEl!.querySelector('[data-plugin-chat-pending-readonly="1"]')).not.toBeNull();
  });
});
