import { afterEach, beforeEach, describe, expect, test } from "bun:test";
import { act, createElement } from "react";
import { createRoot, type Root } from "react-dom/client";
import { Window } from "happy-dom";

import { SettingsProvider } from "../../lib/settings.ts";
import { fetchPluginChatFeeds } from "./api.ts";
import { normalizeModelControl, PluginChatView, resetPluginChatDraftStoreForTests } from "./PluginChatView.tsx";
import type { PluginChatModelControl, SelectedPluginSeat } from "./types.ts";

describe("I-450 PluginChatView modelControl normalization & contract", () => {
  test("never leaks expectedModel or expected_model into currentModel", () => {
    const normalized = normalizeModelControl({
      expectedModel: "should-never-appear",
      expected_model: "should-never-appear-2",
      models: [
        { id: "model-alpha", label: "Model Alpha", locked: false },
        { id: "model-beta", label: "Model Beta", locked: true },
      ],
      canSwitchModel: true,
      canRefreshModels: true,
    });
    expect(normalized?.currentModel).toBeUndefined();
    expect(normalized?.models).toEqual([
      { id: "model-alpha", label: "Model Alpha", locked: false },
      { id: "model-beta", label: "Model Beta", locked: true },
    ]);
    expect(normalized?.canSwitchModel).toBe(true);
    expect(normalized?.canRefreshModels).toBe(true);
  });

  test("preserves trimmed real-time currentModel and drops empty strings to null", () => {
    expect(normalizeModelControl({ currentModel: "  live-model-x  " })?.currentModel).toBe("live-model-x");
    expect(normalizeModelControl({ currentModel: "   " })?.currentModel).toBeNull();
    expect(normalizeModelControl({ currentModel: null })?.currentModel).toBeNull();
  });

  test("filters invalid model entries and strips non-model metadata like context length or thinking level", () => {
    const normalized = normalizeModelControl({
      currentModel: "model-live",
      contextLength: "128k",
      thinkingLevel: "high",
      models: [
        { id: "valid-1", label: "Valid 1", locked: false },
        { id: "   ", label: "Empty ID" },
        null,
        { id: "locked-1", locked: true },
      ],
    });
    expect(normalized).toEqual({
      currentModel: "model-live",
      models: [
        { id: "valid-1", label: "Valid 1", locked: false },
        { id: "locked-1", locked: true },
      ],
    });
  });

  test("returns undefined for non-object inputs", () => {
    expect(normalizeModelControl(null)).toBeUndefined();
    expect(normalizeModelControl(undefined)).toBeUndefined();
    expect(normalizeModelControl("model-x")).toBeUndefined();
  });

  test("api.ts seat normalization retains cleaned modelControl", async () => {
    const modelControl = {
      currentModel: "model-alpha",
      models: [
        { id: "model-alpha", label: "Model Alpha", locked: false },
        { id: "model-locked", label: "Model Locked", locked: true },
      ],
      menuCapturedAt: "2026-12-22T00:00:00Z",
      canSwitchModel: true,
      canRefreshModels: true,
      expectedModel: "must-strip",
      contextLength: "128k",
    };
    const mockFetch = (async () => new Response(JSON.stringify({
      ok: true,
      feeds: [{
        name: "demo-feed",
        title: "Demo Feed",
        ready: true,
        connected: true,
        hint: "",
        seats: [{
          id: "seat-1",
          label: "Seat 1",
          status: "online",
          capabilities: { canSend: true, canLoadOlder: false },
          modelControl,
        }],
      }],
    }), { status: 200 })) as unknown as typeof fetch;
    const feeds = await fetchPluginChatFeeds(undefined, mockFetch);
    expect(feeds.length).toBe(1);
    expect(feeds[0]!.seats[0]!.modelControl).toEqual({
      currentModel: "model-alpha",
      models: [
        { id: "model-alpha", label: "Model Alpha", locked: false },
        { id: "model-locked", label: "Model Locked", locked: true },
      ],
      menuCapturedAt: "2026-12-22T00:00:00Z",
      canSwitchModel: true,
      canRefreshModels: true,
    });
  });
});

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
  (globalThis as unknown as Record<string, unknown>).File = win.File;
  (globalThis as unknown as Record<string, unknown>).sessionStorage = win.sessionStorage;
  (globalThis as unknown as Record<string, unknown>).localStorage = win.localStorage;
  const el = win.document.createElement("div");
  mountEl = el as unknown as HTMLDivElement;
  win.document.body.appendChild(el);
  root = createRoot(mountEl);
}

async function flush(ms = 20) {
  await act(async () => {
    await new Promise((r) => setTimeout(r, ms));
  });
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

describe("I-450 PluginChatView model menu disabled state", () => {
  const makeSelection = (modelControl: PluginChatModelControl): SelectedPluginSeat => ({
    pluginName: "demo-feed",
    feedTitle: "Demo Feed",
    feedReady: true,
    feedConnected: true,
    feedHint: "",
    seat: {
      id: "seat-1",
      label: "Seat 1",
      status: "online",
      capabilities: { canSend: true, canLoadOlder: false },
      modelControl,
    },
    dir: "/tmp/demo-project",
  });

  const renderModelMenu = async (canSwitchModel: boolean) => {
    const modelControl: PluginChatModelControl = {
      currentModel: "model-alpha",
      models: [
        { id: "model-alpha", label: "Model Alpha", locked: false },
        { id: "model-beta", label: "Model Beta", locked: false },
      ],
      canSwitchModel,
      canRefreshModels: true,
    };
    const mockFetch = (async () => new Response(JSON.stringify({
      ok: true,
      feed: {
        seatId: "seat-1",
        connected: true,
        hasMore: false,
        loadingOlder: false,
        updatedAt: "2026-12-21T08:00:00Z",
        messages: [],
        pendingActions: [],
        modelControl,
      },
    }), { status: 200 })) as unknown as typeof fetch;

    await act(async () => {
      root!.render(
        createElement(
          SettingsProvider,
          null,
          createElement(PluginChatView, {
            selection: makeSelection(modelControl),
            fetchImpl: mockFetch,
            pollMs: 60_000,
          }),
        ),
      );
    });
    await flush(30);

    const pill = mountEl!.querySelector("button[data-plugin-chat-model-pill='1']") as HTMLButtonElement | null;
    expect(pill).not.toBeNull();
    await act(async () => {
      pill!.click();
    });
    await flush(10);

    const options = Array.from(
      mountEl!.querySelectorAll("button[data-plugin-chat-model-option]"),
    ) as HTMLButtonElement[];
    const hint = mountEl!.querySelector("[data-plugin-chat-model-readonly-hint='1']");
    return { options, hint };
  };

  test("disables every model menu item when canSwitchModel is false", async () => {
    const { options, hint } = await renderModelMenu(false);
    expect(options.length).toBe(2);
    expect(options.every((b) => b.disabled)).toBe(true);
    expect(hint).not.toBeNull();
  });

  test("leaves unlocked model menu items enabled when canSwitchModel is true", async () => {
    const { options, hint } = await renderModelMenu(true);
    expect(options.length).toBe(2);
    expect(options.every((b) => !b.disabled)).toBe(true);
    expect(hint).toBeNull();
  });

  test("queued select_model keeps confirmed model until polling telemetry updates label", async () => {
    const alphaControl: PluginChatModelControl = {
      currentModel: "model-alpha",
      models: [
        { id: "model-alpha", label: "Model Alpha", locked: false },
        { id: "model-beta", label: "Model Beta", locked: false },
      ],
      menuCapturedAt: "2026-12-22T00:00:00Z",
      canSwitchModel: true,
      canRefreshModels: true,
    };
    const betaControl: PluginChatModelControl = {
      ...alphaControl,
      currentModel: "model-beta",
      menuCapturedAt: "2026-12-22T00:01:00Z",
    };
    let pollControl: PluginChatModelControl = alphaControl;
    const seenBodies: Array<Record<string, unknown>> = [];
    const mockFetch = (async (_input: unknown, init?: RequestInit) => {
      if (init?.method === "POST") {
        const body = JSON.parse(String(init.body ?? "{}")) as Record<string, unknown>;
        seenBodies.push(body);
        return new Response(JSON.stringify({
          ok: true,
          result: {
            ok: true,
            action: "select_model",
            seatId: "seat-1",
            queued: true,
            modelControl: alphaControl,
          },
        }), { status: 200, headers: { "Content-Type": "application/json" } });
      }
      return new Response(JSON.stringify({
        ok: true,
        feed: {
          seatId: "seat-1",
          connected: true,
          hasMore: false,
          loadingOlder: false,
          updatedAt: "2026-12-22T00:00:00Z",
          messages: [],
          pendingActions: [],
          modelControl: pollControl,
        },
      }), { status: 200, headers: { "Content-Type": "application/json" } });
    }) as unknown as typeof fetch;

    await act(async () => {
      root!.render(
        createElement(
          SettingsProvider,
          null,
          createElement(PluginChatView, {
            selection: makeSelection(alphaControl),
            fetchImpl: mockFetch,
            pollMs: 30,
          }),
        ),
      );
    });
    await flush(60);

    const labelText = () => mountEl!.querySelector("[data-plugin-chat-model-label='1']")?.textContent?.trim() ?? "";
    expect(labelText()).toBe("model-alpha");

    const pill = mountEl!.querySelector("button[data-plugin-chat-model-pill='1']") as HTMLButtonElement | null;
    expect(pill).not.toBeNull();
    await act(async () => {
      pill!.click();
    });
    await flush(10);

    const betaOption = mountEl!.querySelector("button[data-plugin-chat-model-option='model-beta']") as HTMLButtonElement | null;
    expect(betaOption).not.toBeNull();
    await act(async () => {
      betaOption!.click();
    });
    await flush(60);

    expect(seenBodies.length).toBe(1);
    expect(seenBodies[0]!.action).toBe("select_model");
    expect(seenBodies[0]!.model).toBe("model-beta");
    // Queued: still show the confirmed model, never the optimistic click target.
    expect(labelText()).toBe("model-alpha");

    pollControl = betaControl;
    await flush(250);
    // New polling telemetry wins immediately over the queued action result.
    expect(labelText()).toBe("model-beta");
  });
});
