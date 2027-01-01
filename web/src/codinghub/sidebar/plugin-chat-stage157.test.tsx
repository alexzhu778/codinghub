import { afterEach, beforeEach, describe, expect, test } from "bun:test";
import { createElement, act } from "react";
import { createRoot, type Root } from "react-dom/client";
import { Window } from "happy-dom";

import { SettingsProvider } from "../../lib/settings.ts";
import { CodingHubStatusProvider } from "../status/context.tsx";
import { callJson } from "./api.ts";
import { CodingHubSidebar } from "./CodingHubSidebar.tsx";
import { PluginChatView, resetPluginChatDraftStoreForTests } from "./PluginChatView.tsx";
import { SessionRow } from "./SessionRow.tsx";
import type { CodingHubWorkspace, SelectedPluginSeat } from "./types.ts";

let win: Window;
let root: Root | null = null;
let mountEl: HTMLDivElement | null = null;
let origFetch: typeof globalThis.fetch;
let origNotification: unknown;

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
  (globalThis as unknown as Record<string, unknown>).File = win.File;
  (globalThis as unknown as Record<string, unknown>).sessionStorage = win.sessionStorage;
  (globalThis as unknown as Record<string, unknown>).localStorage = win.localStorage;
  mountEl = win.document.createElement("div") as unknown as HTMLDivElement;
  win.document.body.appendChild(mountEl as unknown as Parameters<typeof win.document.body.appendChild>[0]);
  root = createRoot(mountEl);
}

async function flush(ms = 20) {
  await act(async () => {
    await new Promise((r) => setTimeout(r, ms));
  });
}

function makeWorkspace(): CodingHubWorkspace {
  return {
    id: "ws-1",
    dir: "/tmp/demo-project",
    name: "demo",
    kind: "project",
    pinned: false,
    order: 0,
  };
}

function makeSelectedSeat(id: string, label: string): SelectedPluginSeat {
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
  origNotification = (globalThis as unknown as Record<string, unknown>).Notification;
  installDom();
  resetPluginChatDraftStoreForTests();
  win.sessionStorage.clear();
});

afterEach(async () => {
  globalThis.fetch = origFetch;
  (globalThis as unknown as Record<string, unknown>).Notification = origNotification;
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

describe("Stage 157 S1b: local SessionRow permission pill", () => {
  test("2. renders red permission pill without exclamation icon when blocked and hides when cleared", async () => {
    const ws = makeWorkspace();
    const makePane = (agentStatus: string) => ({
      pane_id: "t-1",
      terminal_id: "t-1",
      label: "t-1",
      title: "Leader",
      cwd: ws.dir,
      agent: "claude",
      display_agent: "claude",
      agent_status: agentStatus,
      running: true,
    }) as any;

    // I-457: permission pill is driven by core seat state (CodingHubStatusContext.coreSeatStates),
    // not pane agent_status. Inject via the seat-states endpoint the provider polls;
    // remounting the provider (key change) forces a refetch on transition.
    let coreState = "blocked";
    globalThis.fetch = (async (input: RequestInfo | URL) => {
      const url = String(input);
      if (url.includes("/_portal/api/seat-states")) {
        return new Response(JSON.stringify({
          ok: true,
          baselineReady: true,
          seq: 1,
          byTerminal: { "t-1": { state: coreState } },
        }), { status: 200 });
      }
      if (url.includes("/_portal/api/rotate/active")) {
        return new Response(JSON.stringify({ active: [], locks: [], overThresholds: [] }), { status: 200 });
      }
      if (url.includes("/_init/api/alerts")) {
        return new Response(JSON.stringify({ alerts: [] }), { status: 200 });
      }
      if (url.includes("/_portal/api/mail/state")) {
        return new Response(JSON.stringify({ panes: {} }), { status: 200 });
      }
      return new Response(JSON.stringify({ ok: true }), { status: 200 });
    }) as typeof fetch;

    const renderRow = async (agentStatus: string) => {
      await act(async () => {
        root!.render(
          createElement(
            SettingsProvider,
            null,
            createElement(CodingHubStatusProvider, {
              key: coreState,
              children: createElement(SessionRow, {
                pane: makePane(agentStatus),
                workspace: ws,
                member: { name: "leader", position: "leader", hcTerm: "t-1", terminal: "t-1" },
                specialState: "none",
                selected: false,
                onSelect: () => {},
                onChanged: () => {},
              }),
            }),
          ),
        );
      });
      await flush(30);
    };

    await renderRow("blocked");

    const badge = mountEl!.querySelector("[data-permission-badge='1']") as HTMLElement | null;
    expect(badge).not.toBeNull();
    expect(badge!.className).toContain("ch-sb-perm-pill");
    expect(badge!.textContent).not.toContain("⚠");
    expect(badge!.textContent).not.toContain("!");

    // Transition out of blocked (core state) -> pill disappears immediately
    coreState = "working";
    await renderRow("working");

    expect(mountEl!.querySelector("[data-permission-badge='1']")).toBeNull();
  });
});

describe("Stage 157 S1b: plugin seat permission pill, Ovis blocked notification, and non-destructive menu", () => {
  test("3. triggers Ovis blocked notification once on false->true, shows permission pill, and menu has only wake/resync", async () => {
    const notifications: Array<{ title: string; options: NotificationOptions }> = [];
    class FakeNotification {
      static permission = "granted";
      tag?: string;
      data?: unknown;
      constructor(title: string, options: NotificationOptions = {}) {
        this.tag = options.tag;
        this.data = options.data;
        notifications.push({ title, options });
      }
      addEventListener() {}
      close() {}
    }
    (globalThis as unknown as Record<string, unknown>).Notification = FakeNotification;
    Object.defineProperty(win.document, "hidden", { configurable: true, get: () => true });

    const postedActions: Array<{ url: string; body: Record<string, unknown> }> = [];
    let seatNeedsAttention = false;

    globalThis.fetch = (async (input: RequestInfo | URL, init?: RequestInit) => {
      const url = String(input);
      if (url.includes("/_portal/api/workspaces")) {
        return new Response(JSON.stringify({
          workspaces: [
            makeWorkspace(),
            { id: "ws-2", dir: "/tmp/demo-project-2", name: "demo2", kind: "project", pinned: false, order: 1 },
          ],
        }), { status: 200 });
      }
      if (url.includes("/_portal/api/plugins/chat-feeds") && (!init?.method || init.method === "GET")) {
        const dir = new URL(url, "http://localhost").searchParams.get("dir");
        const feeds = dir === "/tmp/demo-project-2"
          ? [
              {
                name: "ext-plugin",
                title: "External Plugin",
                ready: true,
                connected: true,
                hint: "",
                seats: [
                  {
                    id: "seat-ext-1",
                    label: "External Seat",
                    status: "online",
                    capabilities: { canSend: true, canLoadOlder: true },
                    needsAttention: seatNeedsAttention,
                    pendingActionsCount: seatNeedsAttention ? 1 : 0,
                    accountBound: true,
                    authWarning: "login_required",
                  },
                ],
              },
            ]
          : [];
        return new Response(JSON.stringify({ feeds }), { status: 200 });
      }
      if (url.includes("/action") && init?.method === "POST") {
        postedActions.push({
          url,
          body: JSON.parse(String(init.body || "{}")),
        });
        return new Response(JSON.stringify({ ok: true, action: "wake_seat" }), { status: 200 });
      }
      return new Response(JSON.stringify({ ok: true }), { status: 200 });
    }) as typeof fetch;

    const actionsStub = {
      agentStarted: () => {},
      closePane: () => {},
    } as any;

    const renderSidebar = async () => {
      await act(async () => {
        root!.render(
          createElement(
            SettingsProvider,
            null,
            createElement(
              CodingHubStatusProvider,
              null,
              createElement(CodingHubSidebar, {
                machines: [{ id: "local", name: "Local", kind: "local", snapshot: { panes: [] } } as any],
                selectedMachineId: "local",
                selectedPaneId: null,
                actions: actionsStub,
                onSelect: () => {},
              }),
            ),
          ),
        );
      });
    };

    // Initial render: needsAttention = false -> no badge, no notification
    await renderSidebar();
    await flush(30);
    expect(mountEl!.querySelector("[data-permission-badge='1']")).toBeNull();
    expect(notifications.length).toBe(0);

    // Open ... menu -> Stage 158: 4 tab/sync actions + switch_route toggle, ZERO delete/remove
    const menuBtn = mountEl!.querySelector("button[data-plugin-seat-menu-btn='ext-plugin:seat-ext-1']") as HTMLButtonElement;
    expect(menuBtn).not.toBeNull();
    await act(async () => {
      menuBtn.click();
    });
    const actionItems = Array.from(
      mountEl!.querySelectorAll("[data-plugin-seat-menu='ext-plugin:seat-ext-1'] [data-plugin-seat-action]"),
    ) as HTMLButtonElement[];
    expect(actionItems.map((b) => b.getAttribute("data-plugin-seat-action"))).toEqual([
      "reload_tab",
      "reopen_tab",
      "close_tab",
      "refresh",
    ]);
    const combinedMenuText = actionItems.map((b) => b.textContent || "").join(" ");
    expect(combinedMenuText).not.toMatch(/删除|移入回收站|Delete|Remove/i);

    // Click reload_tab -> posts reload_tab action
    await act(async () => {
      actionItems[0]!.click();
    });
    await flush(20);
    expect(postedActions.length).toBe(1);
    expect(postedActions[0]!.body).toMatchObject({ action: "reload_tab", seatId: "seat-ext-1" });

    const renderWithPane = async (paneId: string, cwd: string) => {
      await act(async () => {
        root!.render(
          createElement(
            SettingsProvider,
            null,
            createElement(
              CodingHubStatusProvider,
              null,
              createElement(CodingHubSidebar, {
                machines: [
                  {
                    id: "local",
                    name: "Local",
                    kind: "local",
                    snapshot: {
                      panes: [
                        { pane_id: "p-1", cwd: "/tmp/demo-project" },
                        { pane_id: "p-2", cwd: "/tmp/demo-project-2" },
                      ],
                    },
                  } as any,
                ],
                selectedMachineId: "local",
                selectedPaneId: paneId,
                actions: actionsStub,
                onSelect: () => {},
              }),
            ),
          ),
        );
      });
      await flush(30);
    };

    // Trigger false -> true transition by switching activeWorkspaceDir to ws-2
    seatNeedsAttention = true;
    await renderWithPane("p-2", "/tmp/demo-project-2");
    await flush(10200);

    const extBadge = mountEl!.querySelector("[data-plugin-seat-row='ext-plugin:seat-ext-1'] [data-permission-badge='1']");
    expect(extBadge).not.toBeNull();
    expect(extBadge!.textContent).not.toContain("⚠");
    expect(notifications.length).toBe(1);
    expect(notifications[0]!.title).toBe("External Seat");
    expect((notifications[0]!.options.data as { kind?: string })?.kind).toBe("input");

    // Staying true on next poll/switch must NOT re-trigger notification
    await renderWithPane("p-1", "/tmp/demo-project");
    expect(notifications.length).toBe(1);

    // Transition true -> false clears the permission pill on the next poll
    seatNeedsAttention = false;
    await renderWithPane("p-2", "/tmp/demo-project-2");
    await flush(10200);
    expect(mountEl!.querySelector("[data-plugin-seat-row='ext-plugin:seat-ext-1'] [data-permission-badge='1']")).toBeNull();
  }, 30_000);
});

describe("Stage 157 S1b: PluginChatView centered lightbox & scroll-to-bottom button", () => {
  test("4. opens centered lightbox dialog with close button and toggles scroll-to-bottom button on scroll", async () => {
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
          updatedAt: "2026-12-17T08:00:00Z",
          messages: [
            {
              id: "m-1",
              role: "assistant",
              ts: null,
              text: "Preview image",
              images: [{ src: safePng, alt: "Sample" }],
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
            selection: makeSelectedSeat("seat-1", "Seat 1"),
            fetchImpl: mockFetch,
            pollMs: 60_000,
          }),
        ),
      );
    });
    await flush(30);

    // Lightbox dialog structure & close button
    const imgBtn = mountEl!.querySelector("button[data-plugin-chat-msg-img-btn='1']") as HTMLButtonElement;
    expect(imgBtn).not.toBeNull();
    await act(async () => {
      imgBtn.click();
    });
    const backdrop = mountEl!.querySelector(".ch-pc-lightbox-backdrop[data-plugin-chat-lightbox='1']");
    const dialog = mountEl!.querySelector(".ch-pc-lightbox-dialog[data-plugin-chat-lightbox-dialog='1']");
    const closeBtn = mountEl!.querySelector("button.ch-pc-lightbox-close[data-plugin-chat-lightbox-close='1']") as HTMLButtonElement;
    expect(backdrop).not.toBeNull();
    expect(dialog).not.toBeNull();
    expect(closeBtn).not.toBeNull();

    await act(async () => {
      closeBtn.click();
    });
    expect(mountEl!.querySelector("[data-plugin-chat-lightbox='1']")).toBeNull();

    // Scroll away from bottom (> 96px) -> shows circular ↓ button
    const scrollEl = mountEl!.querySelector("[data-plugin-chat-scroll='1']") as HTMLDivElement;
    expect(scrollEl).not.toBeNull();
    Object.defineProperty(scrollEl, "scrollHeight", { configurable: true, value: 1200 });
    Object.defineProperty(scrollEl, "clientHeight", { configurable: true, value: 400 });
    scrollEl.scrollTop = 500; // distanceFromBottom = 1200 - 500 - 400 = 300 > 96
    await act(async () => {
      scrollEl.dispatchEvent(new win.Event("scroll", { bubbles: true }) as unknown as Event);
    });
    const scrollBtn = mountEl!.querySelector("button.ch-pc-scroll-bottom-btn[data-plugin-chat-scroll-bottom='1']") as HTMLButtonElement;
    expect(scrollBtn).not.toBeNull();

    // Click ↓ button -> jumps to bottom & hides button
    await act(async () => {
      scrollBtn.click();
    });
    expect(scrollEl.scrollTop).toBe(1200);
    expect(mountEl!.querySelector("[data-plugin-chat-scroll-bottom='1']")).toBeNull();
  });
});

describe("Stage 157 S1b: callJson AbortController timeout fallback", () => {
  test("5. aborts stalled request and returns status 408 timeout result", async () => {
    const hangingFetch = ((_url: RequestInfo | URL, init?: RequestInit) =>
      new Promise<Response>((_resolve, reject) => {
        init?.signal?.addEventListener("abort", () => {
          reject(new Error("aborted"));
        });
      })) as unknown as typeof fetch;

    const res = await callJson("/_init/api/save", { method: "POST", body: "{}" }, hangingFetch, 40);
    expect(res.ok).toBe(false);
    expect(res.status).toBe(408);
    expect(res.code).toBe("timeout");
    expect(res.error).toBe("请求超时，请稍后重试");
    expect(res.data).toBeNull();
  });
});
