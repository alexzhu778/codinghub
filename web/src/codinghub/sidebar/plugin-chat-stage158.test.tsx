import { afterEach, beforeEach, describe, expect, test } from "bun:test";
import { act, createElement } from "react";
import { createRoot, type Root } from "react-dom/client";
import { Window } from "happy-dom";

import { SettingsProvider } from "../../lib/settings.ts";
import { CodingHubStatusProvider } from "../status/context.tsx";
import { CodingHubSidebar } from "./CodingHubSidebar.tsx";
import { PluginChatView, resetPluginChatDraftStoreForTests } from "./PluginChatView.tsx";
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
  (globalThis as unknown as Record<string, unknown>).MouseEvent = win.MouseEvent;
  (globalThis as unknown as Record<string, unknown>).KeyboardEvent = win.KeyboardEvent;
  (globalThis as unknown as Record<string, unknown>).File = win.File;
  (globalThis as unknown as Record<string, unknown>).sessionStorage = win.sessionStorage;
  (globalThis as unknown as Record<string, unknown>).localStorage = win.localStorage;
  mountEl = win.document.createElement("div") as unknown as HTMLDivElement;
  win.document.body.appendChild(mountEl as unknown as Parameters<typeof win.document.body.appendChild>[0]);
  root = createRoot(mountEl);
}

async function flush(ms = 25) {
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

describe("Stage 158 S1b: PluginSeatRow menu, close_tab non-removal, switch_route dropdown & hover card", () => {
  test("2. menu has exact 5 items (no wake_seat, no inputs), close_tab keeps row, switch_route lists online liveRoutes or empty hint", async () => {
    const postedActions: Array<Record<string, unknown>> = [];
    let currentLiveRoutes: Array<{ profileId: number; account: string | null }> = [
      { profileId: 0, account: "p0@example.com" },
      { profileId: 1, account: "p1@example.com" },
    ];

    globalThis.fetch = (async (input: RequestInfo | URL, init?: RequestInit) => {
      const url = String(input);
      if (url.includes("/_portal/api/workspaces")) {
        return new Response(JSON.stringify({ workspaces: [makeWorkspace()] }), { status: 200 });
      }
      if (url.includes("/_portal/api/plugins/chat-feeds") && (!init?.method || init.method === "GET")) {
        return new Response(
          JSON.stringify({
            feeds: [
              {
                name: "ext-plugin",
                title: "External Plugin",
                ready: true,
                connected: true,
                bridgeRunning: true,
                extensionConnected: true,
                hint: "",
                seats: [
                  {
                    id: "seat-158-menu",
                    label: "Remote Seat",
                    engine: "ext-web",
                    engineLabel: "Remote Web App",
                    status: "online",
                    capabilities: { canSend: true, canLoadOlder: true },
                    profileId: 0,
                    account: "p0@example.com",
                    tabOpen: true,
                    liveRoutes: currentLiveRoutes,
                  },
                ],
              },
            ],
          }),
          { status: 200 },
        );
      }
      if (url.includes("/action") && init?.method === "POST") {
        const parsed = JSON.parse(String(init.body || "{}"));
        postedActions.push(parsed);
        return new Response(JSON.stringify({ ok: true, action: parsed.action }), { status: 200 });
      }
      return new Response(JSON.stringify({ ok: true }), { status: 200 });
    }) as typeof fetch;

    const actionsStub = { agentStarted: () => {}, closePane: () => {} } as any;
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
      await flush(30);
    };

    await renderSidebar();

    const menuBtn = mountEl!.querySelector("button[data-plugin-seat-menu-btn='ext-plugin:seat-158-menu']") as HTMLButtonElement;
    expect(menuBtn).not.toBeNull();
    await act(async () => {
      menuBtn.click();
    });

    const menu = mountEl!.querySelector("[data-plugin-seat-menu='ext-plugin:seat-158-menu']") as HTMLElement;
    expect(menu).not.toBeNull();
    expect(menu.querySelector("input")).toBeNull();
    expect(menu.querySelector("[data-plugin-seat-action='wake_seat']")).toBeNull();

    const actionBtns = Array.from(menu.querySelectorAll("[data-plugin-seat-action]")) as HTMLButtonElement[];
    expect(actionBtns.map((b) => b.getAttribute("data-plugin-seat-action"))).toEqual([
      "reload_tab",
      "reopen_tab",
      "close_tab",
      "refresh",
    ]);

    // Click close_tab -> sends POST close_tab and NEVER removes sidebar row
    const closeBtn = menu.querySelector("[data-plugin-seat-action='close_tab']") as HTMLButtonElement;
    await act(async () => {
      closeBtn.click();
    });
    await flush(20);
    expect(postedActions[0]).toMatchObject({ action: "close_tab", seatId: "seat-158-menu" });
    expect(mountEl!.querySelector("[data-plugin-seat-row='ext-plugin:seat-158-menu']")).not.toBeNull();

    // Open menu again -> expand switch_route dropdown -> verify checkmark on #0 and click #1
    await act(async () => {
      menuBtn.click();
    });
    const routeToggle = mountEl!.querySelector("[data-plugin-seat-route-toggle='1']") as HTMLButtonElement;
    expect(routeToggle).not.toBeNull();
    await act(async () => {
      routeToggle.click();
    });
    const routeList = mountEl!.querySelector("[data-plugin-seat-route-list='1']") as HTMLElement;
    expect(routeList).not.toBeNull();
    expect(routeList.querySelector("input")).toBeNull();

    const opt0 = routeList.querySelector("[data-plugin-seat-route-option='0']") as HTMLButtonElement;
    const opt1 = routeList.querySelector("[data-plugin-seat-route-option='1']") as HTMLButtonElement;
    expect(opt0.textContent).toContain("✓");
    expect(opt0.textContent).toContain("Profile #0 · p0@example.com");
    expect(opt1.textContent).toContain("Profile #1 · p1@example.com");

    await act(async () => {
      opt1.click();
    });
    await flush(20);
    expect(postedActions[1]).toMatchObject({
      action: "switch_route",
      seatId: "seat-158-menu",
      profileId: 1,
    });

    // Empty liveRoutes -> shows empty hint
    currentLiveRoutes = [];
    await act(async () => {
      root!.unmount();
    });
    root = createRoot(mountEl!);
    await renderSidebar();
    const menuBtn2 = mountEl!.querySelector("button[data-plugin-seat-menu-btn='ext-plugin:seat-158-menu']") as HTMLButtonElement;
    await act(async () => {
      menuBtn2.click();
    });
    const routeToggle2 = mountEl!.querySelector("[data-plugin-seat-route-toggle='1']") as HTMLButtonElement;
    await act(async () => {
      routeToggle2.click();
    });
    const emptyHint = mountEl!.querySelector("[data-plugin-seat-route-empty='1']") as HTMLElement;
    expect(emptyHint).not.toBeNull();
    expect(emptyHint.textContent).toContain("Profile");
  });

  test("3. hover card shows 4 fixed rows (engine, profileId, account, sessionId) without herdr and copies sessionId", async () => {
    const copiedValues: string[] = [];
    Object.defineProperty(win.navigator, "clipboard", {
      configurable: true,
      value: {
        writeText: async (txt: string) => {
          copiedValues.push(txt);
        },
      },
    });

    globalThis.fetch = (async (input: RequestInfo | URL, init?: RequestInit) => {
      const url = String(input);
      if (url.includes("/_portal/api/workspaces")) {
        return new Response(JSON.stringify({ workspaces: [makeWorkspace()] }), { status: 200 });
      }
      if (url.includes("/_portal/api/plugins/chat-feeds") && (!init?.method || init.method === "GET")) {
        return new Response(
          JSON.stringify({
            feeds: [
              {
                name: "ext-plugin",
                title: "External Plugin",
                ready: true,
                connected: true,
                hint: "",
                seats: [
                  {
                    id: "sess-copy-158",
                    label: "Architect Seat",
                    engine: "ext-web",
                    engineLabel: "Remote Web App",
                    status: "online",
                    capabilities: { canSend: true, canLoadOlder: true },
                    profileId: 1,
                    account: "dev@example.com",
                  },
                ],
              },
            ],
          }),
          { status: 200 },
        );
      }
      return new Response(JSON.stringify({ ok: true }), { status: 200 });
    }) as typeof fetch;

    const actionsStub = { agentStarted: () => {}, closePane: () => {} } as any;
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
    await flush(30);

    const row = mountEl!.querySelector("[data-plugin-seat-row='ext-plugin:sess-copy-158']") as HTMLElement;
    expect(row).not.toBeNull();
    expect(row.getAttribute("title")).toBeNull();

    await act(async () => {
      row.dispatchEvent(new win.MouseEvent("mouseover", { bubbles: true }) as unknown as MouseEvent);
    });
    const card = mountEl!.querySelector("[data-plugin-seat-hover-card='1']") as HTMLElement;
    expect(card).not.toBeNull();
    expect(card.querySelector("[data-plugin-seat-hover-engine='1']")?.textContent).toBe("Remote Web App");
    expect(card.querySelector("[data-plugin-seat-hover-profile='1']")?.textContent).toBe("1");
    expect(card.querySelector("[data-plugin-seat-hover-account='1']")?.textContent).toBe("dev@example.com");
    expect(card.querySelector("[data-plugin-seat-hover-session-id='1']")?.textContent).toBe("sess-copy-158");
    expect((card.textContent || "").toLowerCase()).not.toContain("herdr");

    const copyBtn = card.querySelector("[data-plugin-seat-copy-id='1']") as HTMLButtonElement;
    expect(copyBtn).not.toBeNull();
    await act(async () => {
      copyBtn.click();
    });
    await flush(20);
    expect(copiedValues).toEqual(["sess-copy-158"]);
    expect(copyBtn.textContent).toMatch(/已复制|Copied/);
  });
});

describe("Stage 158 S1b: PluginChatView two-state disconnect banner", () => {
  test("4. hides Start Bridge when bridgeRunning=true & extensionConnected=false, and shows it when bridgeRunning=false", async () => {
    const makeSelection = (bridgeRunning: boolean, extensionConnected: boolean): SelectedPluginSeat => ({
      pluginName: "ext-plugin",
      feedTitle: "External Plugin",
      feedReady: true,
      feedConnected: false,
      bridgeRunning,
      extensionConnected,
      feedHint: "",
      seat: {
        id: "seat-disc-158",
        label: "Remote Seat",
        status: "offline",
        capabilities: { canSend: true, canLoadOlder: false },
      },
      dir: "/tmp/demo-project",
    });

    const mockFetch = (async () =>
      new Response(
        JSON.stringify({
          ok: true,
          feed: {
            seatId: "seat-disc-158",
            connected: false,
            hasMore: false,
            loadingOlder: false,
            updatedAt: null,
            messages: [],
          },
        }),
        { status: 200 },
      )) as unknown as typeof fetch;

    // State A: bridgeRunning=true, extensionConnected=false -> NO Start Bridge button
    await act(async () => {
      root!.render(
        createElement(
          SettingsProvider,
          null,
          createElement(PluginChatView, {
            selection: makeSelection(true, false),
            fetchImpl: mockFetch,
            pollMs: 60_000,
          }),
        ),
      );
    });
    await flush(30);

    const bannerA = mountEl!.querySelector("[data-plugin-chat-disconnected='1']") as HTMLElement;
    expect(bannerA).not.toBeNull();
    expect(bannerA.getAttribute("data-plugin-chat-disconnect-state")).toBe("extension_disconnected");
    expect(bannerA.textContent).toContain("chrome://extensions");
    expect(bannerA.querySelector("[data-plugin-chat-start='1']")).toBeNull();
    expect(bannerA.querySelector("[data-plugin-chat-retry='1']")).not.toBeNull();

    // State B: bridgeRunning=false, extensionConnected=false -> keeps Start Bridge button
    await act(async () => {
      root!.render(
        createElement(
          SettingsProvider,
          null,
          createElement(PluginChatView, {
            selection: makeSelection(false, false),
            fetchImpl: mockFetch,
            pollMs: 60_000,
          }),
        ),
      );
    });
    await flush(30);

    const bannerB = mountEl!.querySelector("[data-plugin-chat-disconnected='1']") as HTMLElement;
    expect(bannerB).not.toBeNull();
    expect(bannerB.getAttribute("data-plugin-chat-disconnect-state")).toBe("bridge_stopped");
    expect(bannerB.querySelector("[data-plugin-chat-start='1']")).not.toBeNull();
    expect(bannerB.querySelector("[data-plugin-chat-retry='1']")).not.toBeNull();
  });
});
