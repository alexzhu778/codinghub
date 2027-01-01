import { afterEach, beforeEach, describe, expect, test } from "bun:test";
import { createElement, act } from "react";
import { createRoot, type Root } from "react-dom/client";
import { Window } from "happy-dom";

import { SettingsProvider } from "../../lib/settings.ts";
import { PluginChatView, resetPluginChatDraftStoreForTests } from "./PluginChatView.tsx";
import { TeamConfigModal } from "./TeamConfigModal.tsx";
import type { CodingHubWorkspace, SelectedPluginSeat } from "./types.ts";

let win: Window;
let root: Root | null = null;
let mountEl: HTMLDivElement | null = null;
let origFetch: typeof globalThis.fetch;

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

function makeSeat(id: string, label: string): SelectedPluginSeat {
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
      capabilities: { canSend: true, canLoadOlder: false },
    },
    dir: "/tmp/demo-project",
  };
}

beforeEach(() => {
  origFetch = globalThis.fetch;
  installDom();
  resetPluginChatDraftStoreForTests();
  win.sessionStorage.clear();
});

afterEach(async () => {
  globalThis.fetch = origFetch;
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

describe("Stage 156 S1b: PluginChatView inline images & lightbox", () => {
  test("2. renders pure-image and text+image messages, filters unsafe src, and opens/closes zoom lightbox", async () => {
    const safePng = "data:image/png;base64,iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAQAAAC1HAwCAAAAC0lEQVR42mP8/x8AAwMCAO+X2dIAAAAASUVORK5CYII=";
    const mockFetch = (async () => ({
      ok: true,
      status: 200,
      json: async () => ({
        ok: true,
        feed: {
          seatId: "seat-1",
          connected: true,
          hasMore: false,
          loadingOlder: false,
          updatedAt: "2026-12-17T06:00:00Z",
          messages: [
            {
              id: "m-img-only",
              role: "user",
              ts: null,
              text: "",
              images: [
                { src: safePng, alt: "Pure Img" },
                { src: "javascript:alert(1)", alt: "Unsafe" },
              ],
            },
            {
              id: "m-mixed",
              role: "assistant",
              ts: null,
              text: "Here is the chart:",
              images: [{ src: "https://example.com/chart.webp", alt: "Chart" }],
            },
          ],
          pendingActions: [],
        },
      }),
    })) as unknown as typeof fetch;

    await act(async () => {
      root!.render(
        createElement(
          SettingsProvider,
          null,
          createElement(PluginChatView, {
            selection: makeSeat("seat-1", "Remote Seat"),
            fetchImpl: mockFetch,
            pollMs: 60_000,
          }),
        ),
      );
    });
    await flush(30);

    const imgs = Array.from(mountEl!.querySelectorAll("img[data-plugin-chat-msg-img='1']"));
    expect(imgs.length).toBe(2);
    expect(imgs[0]!.getAttribute("src")).toBe(safePng);
    expect(imgs[1]!.getAttribute("src")).toBe("https://example.com/chart.webp");

    // Click first thumbnail -> opens lightbox
    const firstBtn = mountEl!.querySelector("button[data-plugin-chat-msg-img-btn='1']") as HTMLButtonElement;
    expect(firstBtn).not.toBeNull();
    await act(async () => {
      firstBtn.click();
    });
    const lightbox = mountEl!.querySelector("[data-plugin-chat-lightbox='1']") as HTMLDivElement;
    expect(lightbox).not.toBeNull();
    expect(lightbox.querySelector("img")?.getAttribute("src")).toBe(safePng);

    // Press Escape -> closes lightbox
    await act(async () => {
      win.dispatchEvent(new win.KeyboardEvent("keydown", { key: "Escape", bubbles: true }));
    });
    expect(mountEl!.querySelector("[data-plugin-chat-lightbox='1']")).toBeNull();

    // Open again and click backdrop -> closes lightbox
    await act(async () => {
      firstBtn.click();
    });
    const lightbox2 = mountEl!.querySelector("[data-plugin-chat-lightbox='1']") as HTMLDivElement;
    expect(lightbox2).not.toBeNull();
    await act(async () => {
      lightbox2.click();
    });
    expect(mountEl!.querySelector("[data-plugin-chat-lightbox='1']")).toBeNull();
  });
});

describe("Stage 156 S1b: TeamConfigModal close button stays enabled after save", () => {
  test("3. handleSave resets saving in finally so close button invokes onClose even when save throws or stays open", async () => {
    let closeCalls = 0;
    let saveCalls = 0;
    const workspace: CodingHubWorkspace = {
      id: "ws-1",
      dir: "/tmp/stage156-demo",
      name: "demo",
      kind: "project",
      pinned: false,
      order: 0,
    };

    globalThis.fetch = (async (input: RequestInfo | URL, init?: RequestInit) => {
      const url = String(input);
      if (url.includes("/api/plugins")) {
        return new Response(JSON.stringify({ ok: true, plugins: [] }), { status: 200 });
      }
      if (url.includes("/api/project") && (!init?.method || init.method === "GET")) {
        return new Response(JSON.stringify({
          initialized: true,
          mode: "M",
          fullAccess: true,
          verifierMode: "leader",
          rosterHash: "hash-1",
          members: [
            { name: "leader", position: "leader", hcTerm: "t-1", status: "🟢" },
            { name: "supervisor", position: "supervisor", hcTerm: "t-2", status: "🟢" },
          ],
          subclis: [],
          subcliClis: ["opencode"],
        }), { status: 200 });
      }
      if (init?.method === "POST") {
        saveCalls += 1;
        throw new Error("network interrupted during save");
      }
      return new Response(JSON.stringify({ ok: true }), { status: 200 });
    }) as typeof fetch;

    const fakePane = (id: string) => ({
      pane_id: id,
      label: id,
      title: `Pane ${id}`,
      cwd: workspace.dir,
      agent: "claude",
      display_agent: "claude",
      status: "idle",
      running: true,
    }) as any;

    await act(async () => {
      root!.render(
        createElement(
          SettingsProvider,
          null,
          createElement(TeamConfigModal, {
            open: true,
            workspace,
            livePanes: [fakePane("t-1"), fakePane("t-2")],
            onClose: () => { closeCalls += 1; },
            onSaved: () => {},
          }),
        ),
      );
    });
    await flush(40);

    const buttons = Array.from(win.document.body.querySelectorAll("button"));
    const closeBtn = buttons.find((b) => b.textContent?.trim() === "✕") as unknown as HTMLButtonElement;
    const saveBtn = buttons.find((b) => /save|保存/i.test(b.textContent || "")) as unknown as HTMLButtonElement;
    expect(closeBtn).not.toBeNull();
    expect(saveBtn).not.toBeNull();

    await act(async () => {
      saveBtn.click();
    });
    await flush(30);

    expect(saveCalls).toBe(1);
    expect(closeBtn.disabled).toBe(false);

    await act(async () => {
      closeBtn.click();
    });
    expect(closeCalls).toBe(1);
  });
});
