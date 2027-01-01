import { afterEach, beforeEach, describe, expect, test } from "bun:test";
import { createElement, act } from "react";
import { createRoot, type Root } from "react-dom/client";
import { Window } from "happy-dom";

import { SettingsProvider } from "../../lib/settings.ts";
import { CodingHubStatusProvider } from "../status/context.tsx";
import { CodingHubSidebar, PluginSeatRow } from "./CodingHubSidebar.tsx";
import { computeVisibleBadgeCount, computeWorkspacePendingCount, shouldShowSessionSubdir } from "./logic.ts";
import { SessionRow } from "./SessionRow.tsx";
import type {
  CodingHubWorkspace,
  PluginChatFeedInfo,
  PluginChatSeat,
} from "./types.ts";

// D-133（Stage 184 Track A2）：直接渲染真实 SessionRow 与 CodingHubSidebar
// （含其导出的外部 PluginSeatRow），覆盖黄标亮/灭、title 回退、红在前黄在后，
// 以及 false -> true 首次跳变仅弹 1 次通知、持续为 true 不重复弹。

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
  try {
    (win as unknown as Record<string, unknown>).focus = () => {};
  } catch {
    // happy-dom 已有 focus 时忽略
  }
  mountEl = win.document.createElement("div") as unknown as HTMLDivElement;
  win.document.body.appendChild(mountEl as unknown as Parameters<typeof win.document.body.appendChild>[0]);
  root = createRoot(mountEl);
}

async function flush(ms = 20) {
  await act(async () => {
    await new Promise((r) => setTimeout(r, ms));
  });
}

async function waitFor(predicate: () => boolean, timeoutMs = 6000): Promise<boolean> {
  const start = Date.now();
  while (Date.now() - start < timeoutMs) {
    if (predicate()) return true;
    await flush(100);
  }
  return predicate();
}

interface CapturedNotification {
  title: string;
  options: NotificationOptions;
  clickListeners: Array<() => void>;
}

function installFakeNotification(): CapturedNotification[] {
  const captured: CapturedNotification[] = [];
  class FakeNotification {
    static permission = "granted";
    tag?: string;
    data?: unknown;
    private readonly record: CapturedNotification;
    constructor(title: string, options: NotificationOptions = {}) {
      this.tag = options.tag;
      this.data = options.data;
      this.record = { title, options, clickListeners: [] };
      captured.push(this.record);
    }
    addEventListener(type: string, listener: () => void) {
      if (type === "click") this.record.clickListeners.push(listener);
    }
    close() {}
  }
  (globalThis as unknown as Record<string, unknown>).Notification = FakeNotification;
  Object.defineProperty(win.document, "hidden", { configurable: true, get: () => true });
  return captured;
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

function makePane() {
  const ws = makeWorkspace();
  return {
    pane_id: "t-1",
    terminal_id: "t-1",
    label: "t-1",
    title: "Leader",
    cwd: ws.dir,
    agent: "claude",
    display_agent: "claude",
    agent_status: "working",
    running: true,
  } as any;
}

function makeSeat(overrides: Partial<PluginChatSeat> = {}): PluginChatSeat {
  return {
    id: "seat-ext-1",
    label: "External Seat",
    status: "online",
    capabilities: { canSend: true, canLoadOlder: false },
    ...overrides,
  };
}

function makeFeed(seat: PluginChatSeat): PluginChatFeedInfo {
  return {
    name: "ext-plugin",
    title: "External Plugin",
    ready: true,
    connected: true,
    hint: "",
    seats: [seat],
  };
}

/** 按 DOM 顺序返回红/黄标出现次序（验证红在前、黄在后）。 */
function pillOrder(): string[] {
  const order: string[] = [];
  for (const el of Array.from(mountEl!.querySelectorAll("span"))) {
    const cls = (el as HTMLElement).className;
    if (cls.includes("ch-sb-perm-pill")) order.push("perm");
    else if (cls.includes("ch-sb-decision-pill")) order.push("decision");
  }
  return order;
}

function installLocalFetch(getEntry: () => Record<string, unknown>) {
  globalThis.fetch = (async (input: RequestInfo | URL) => {
    const url = String(input);
    if (url.includes("/_portal/api/seat-states")) {
      return new Response(
        JSON.stringify({ ok: true, baselineReady: true, seq: 1, byTerminal: { "t-1": getEntry() } }),
        { status: 200 },
      );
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
}

async function renderLocalRow(onSelect: () => void = () => {}, specialState: "none" | "revive_failed" = "none") {
  await act(async () => {
    root!.render(
      createElement(
        SettingsProvider,
        null,
        createElement(
          CodingHubStatusProvider,
          null,
          createElement(SessionRow, {
            pane: makePane(),
            workspace: makeWorkspace(),
            member: { name: "leader", position: "leader", hcTerm: "t-1", terminal: "t-1" },
            specialState,
            selected: false,
            onSelect,
            onChanged: () => {},
          }),
        ),
      ),
    );
  });
  await flush(60);
}

async function renderPluginRow(
  seatOverrides: Partial<PluginChatSeat>,
  onOpen: (feed: PluginChatFeedInfo, seat: PluginChatSeat) => void = () => {},
) {
  const seat = makeSeat(seatOverrides);
  const feed = makeFeed(seat);
  await act(async () => {
    root!.render(
      createElement(
        SettingsProvider,
        null,
        createElement(PluginSeatRow, {
          feed,
          seat,
          selected: false,
          dir: "/tmp/demo-project",
          onOpen,
        }),
      ),
    );
  });
  await flush(40);
  return { feed, seat };
}

beforeEach(() => {
  origFetch = globalThis.fetch;
  origNotification = (globalThis as unknown as Record<string, unknown>).Notification;
  installDom();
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
  if (win) {
    win.close();
  }
});

describe("D-133 local SessionRow decision badge", () => {
  test("false -> true 跳变亮黄标、红在前黄在后、title 显示问题且仅弹 1 次通知", async () => {
    const notifications = installFakeNotification();
    let entry: Record<string, unknown> = {
      state: "working",
      needsDecision: false,
      decisionQuestion: null,
    };
    installLocalFetch(() => entry);

    let selectCount = 0;
    await renderLocalRow(() => {
      selectCount += 1;
    });
    await flush(80);
    expect(mountEl!.querySelector("[data-decision-badge='1']")).toBeNull();
    expect(notifications.length).toBe(0);

    entry = { state: "blocked", needsDecision: true, decisionQuestion: "是否删除历史会话？" };
    const appeared = await waitFor(
      () => mountEl!.querySelector("[data-decision-badge='1']") !== null,
      6000,
    );
    expect(appeared).toBe(true);
    await flush(120);

    const badge = mountEl!.querySelector("[data-decision-badge='1']") as HTMLElement;
    expect(badge.className).toContain("ch-sb-decision-pill");
    expect(["Decision", "决策"]).toContain(badge.textContent?.trim());
    expect(badge.getAttribute("title")).toBe("是否删除历史会话？");
    expect(pillOrder()).toEqual(["perm", "decision"]);

    expect(notifications.length).toBe(1);
    expect(notifications[0]!.title).toContain("leader");
    expect(notifications[0]!.title).toContain("是否删除历史会话？");

    // 持续为 true 再经历一轮席位状态轮询，仍不重复弹
    await flush(2300);
    expect(notifications.length).toBe(1);

    // 点击通知直跳该本地窗格
    const click = notifications[0]!.clickListeners[0];
    expect(click).toBeDefined();
    await act(async () => {
      click!();
    });
    expect(selectCount).toBe(1);
  }, 30_000);

  test("初始即为 true 且问题为空时 title 回退标签文案", async () => {
    const notifications = installFakeNotification();
    installLocalFetch(() => ({
      state: "working",
      needsDecision: true,
      decisionQuestion: "   ",
    }));

    await renderLocalRow();
    const appeared = await waitFor(
      () => mountEl!.querySelector("[data-decision-badge='1']") !== null,
      4000,
    );
    expect(appeared).toBe(true);
    await flush(80);

    const badge = mountEl!.querySelector("[data-decision-badge='1']") as HTMLElement;
    expect(mountEl!.querySelector("[data-permission-badge='1']")).toBeNull();
    expect(badge.getAttribute("title")).toBe(badge.textContent?.trim());
    // 初始挂载即为 true 按 false -> true 统一口径弹 1 次
    expect(notifications.length).toBe(1);
  }, 15_000);
});

describe("D-133 plugin PluginSeatRow decision badge", () => {
  test("needsDecision=false 不渲染；true 时 title 回退/原文、红在前黄在后", async () => {
    installFakeNotification();

    await renderPluginRow({
      needsAttention: true,
      needsDecision: false,
      decisionQuestion: "不应显示的问题",
    });
    expect(mountEl!.querySelector("[data-permission-badge='1']")).not.toBeNull();
    expect(mountEl!.querySelector("[data-decision-badge='1']")).toBeNull();

    await renderPluginRow({
      needsAttention: true,
      needsDecision: true,
      decisionQuestion: "选择哪种导入流程？",
    });
    const badge = mountEl!.querySelector("[data-decision-badge='1']") as HTMLElement;
    expect(badge).not.toBeNull();
    expect(badge.className).toContain("ch-sb-decision-pill");
    expect(["Decision", "决策"]).toContain(badge.textContent?.trim());
    expect(badge.getAttribute("title")).toBe("选择哪种导入流程？");
    expect(pillOrder()).toEqual(["perm", "decision"]);

    await renderPluginRow({
      needsAttention: false,
      needsDecision: true,
      decisionQuestion: null,
    });
    const fallbackBadge = mountEl!.querySelector("[data-decision-badge='1']") as HTMLElement;
    expect(fallbackBadge).not.toBeNull();
    expect(mountEl!.querySelector("[data-permission-badge='1']")).toBeNull();
    expect(["Decision", "需要决策"]).toContain(fallbackBadge.getAttribute("title") ?? "");
  }, 15_000);

  test("false -> true 首次跳变仅弹 1 次通知且点击直跳席位", async () => {
    const notifications = installFakeNotification();
    const opened: Array<{ feedName: string; seatId: string }> = [];
    const onOpen = (feed: PluginChatFeedInfo, seat: PluginChatSeat) => {
      opened.push({ feedName: feed.name, seatId: seat.id });
    };

    await renderPluginRow(
      { needsDecision: false, decisionQuestion: "尚未触发的问题" },
      onOpen,
    );
    await flush(80);
    expect(notifications.length).toBe(0);

    await renderPluginRow(
      { needsDecision: true, decisionQuestion: "是否启用新路由？" },
      onOpen,
    );
    const fired = await waitFor(() => notifications.length >= 1, 3000);
    expect(fired).toBe(true);
    expect(notifications.length).toBe(1);
    expect(notifications[0]!.title).toContain("External Seat");
    expect(notifications[0]!.title).toContain("是否启用新路由？");
    expect((notifications[0]!.options.data as { kind?: string } | undefined)?.kind).toBe("input");

    // 持续 true 再次渲染不重复弹
    await renderPluginRow(
      { needsDecision: true, decisionQuestion: "是否启用新路由？" },
      onOpen,
    );
    await flush(120);
    expect(notifications.length).toBe(1);

    const click = notifications[0]!.clickListeners[0];
    expect(click).toBeDefined();
    await act(async () => {
      click!();
    });
    expect(opened).toEqual([{ feedName: "ext-plugin", seatId: "seat-ext-1" }]);
  }, 15_000);

  test("CodingHubSidebar 全量渲染时插件席位亮黄标并通知 1 次", async () => {
    const notifications = installFakeNotification();
    const ws = makeWorkspace();
    const seat = makeSeat({
      needsAttention: false,
      pendingActionsCount: 0,
      needsDecision: true,
      decisionQuestion: "是否切换到新模型？",
    });
    const feed = makeFeed(seat);

    globalThis.fetch = (async (input: RequestInfo | URL, init?: RequestInit) => {
      const url = String(input);
      if (url.includes("/_portal/api/workspaces")) {
        return new Response(JSON.stringify({ workspaces: [ws] }), { status: 200 });
      }
      if (url.includes("/_portal/api/plugins/chat-feeds") && (!init?.method || init.method === "GET")) {
        const dir = new URL(url, "http://localhost").searchParams.get("dir");
        return new Response(
          JSON.stringify({ feeds: dir === ws.dir ? [feed] : [] }),
          { status: 200 },
        );
      }
      if (url.includes("/_portal/api/seat-states")) {
        return new Response(
          JSON.stringify({ ok: true, baselineReady: true, seq: 1, byTerminal: {} }),
          { status: 200 },
        );
      }
      return new Response(JSON.stringify({ ok: true }), { status: 200 });
    }) as typeof fetch;

    const actionsStub = {
      agentStarted: () => {},
      closePane: () => {},
    } as any;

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

    const appeared = await waitFor(
      () =>
        mountEl!.querySelector(
          "[data-plugin-seat-row='ext-plugin:seat-ext-1'] [data-decision-badge='1']",
        ) !== null,
      8000,
    );
    expect(appeared).toBe(true);
    await flush(120);

    const badge = mountEl!.querySelector(
      "[data-plugin-seat-row='ext-plugin:seat-ext-1'] [data-decision-badge='1']",
    ) as HTMLElement;
    expect(badge.getAttribute("title")).toBe("是否切换到新模型？");
    expect(notifications.length).toBe(1);
    expect(notifications[0]!.title).toContain("External Seat");
    expect(notifications[0]!.title).toContain("是否切换到新模型？");
  }, 25_000);
});

describe("I-588 decisionCount and manual dismiss", () => {
  test("SessionRow renders (2) when decisionCount=2, and × dismiss calls API and hides badge", async () => {
    const dismissCalls: Array<{ projectRoot?: string; seat?: string }> = [];
    const orig = installLocalFetch;
    void orig;
    globalThis.fetch = (async (input: RequestInfo | URL, init?: RequestInit) => {
      const url = typeof input === "string" ? input : input instanceof URL ? input.toString() : input.url;
      if (url.includes("/_portal/api/decision/dismiss")) {
        const body = init?.body ? JSON.parse(String(init.body)) : {};
        dismissCalls.push(body);
        return new Response(JSON.stringify({ ok: true, cleared: true }), { status: 200 });
      }
      if (url.includes("/_portal/api/seat-states")) {
        return new Response(
          JSON.stringify({
            ok: true,
            baselineReady: true,
            seq: 1,
            byTerminal: {
              "t-1": {
                state: "working",
                needsDecision: true,
                decisionCount: 2,
                decisionQuestion: "是否保留旧接口？",
              },
            },
          }),
          { status: 200 },
        );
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

    await renderLocalRow();
    const appeared = await waitFor(
      () => mountEl!.querySelector("[data-decision-badge='1']") !== null,
      6000,
    );
    expect(appeared).toBe(true);
    await flush(60);

    const badge = mountEl!.querySelector("[data-decision-badge='1']") as HTMLElement;
    expect(["Decision", "决策"]).toContain(badge.textContent?.trim());
    expect(badge.getAttribute("title")).toContain("(2)");

    const dismissBtn = mountEl!.querySelector("[data-decision-dismiss='1']") as HTMLButtonElement;
    expect(dismissBtn).not.toBeNull();
    await act(async () => {
      dismissBtn.click();
    });
    await flush(60);

    expect(dismissCalls).toEqual([{ projectRoot: "/tmp/demo-project", seat: "leader" }]);
    expect(mountEl!.querySelector("[data-decision-badge='1']")).toBeNull();
  }, 15_000);

  test("SessionRow menu dismiss-decision item calls API and hides badge", async () => {
    const dismissCalls: Array<{ projectRoot?: string; seat?: string }> = [];
    globalThis.fetch = (async (input: RequestInfo | URL, init?: RequestInit) => {
      const url = typeof input === "string" ? input : input instanceof URL ? input.toString() : input.url;
      if (url.includes("/_portal/api/decision/dismiss")) {
        dismissCalls.push(init?.body ? JSON.parse(String(init.body)) : {});
        return new Response(JSON.stringify({ ok: true, cleared: true }), { status: 200 });
      }
      if (url.includes("/_portal/api/seat-states")) {
        return new Response(
          JSON.stringify({
            ok: true,
            baselineReady: true,
            seq: 1,
            byTerminal: {
              "t-1": {
                state: "working",
                needsDecision: true,
                decisionCount: 1,
                decisionQuestion: "菜单消标测试",
              },
            },
          }),
          { status: 200 },
        );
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

    await renderLocalRow();
    const appeared = await waitFor(
      () => mountEl!.querySelector("[data-decision-badge='1']") !== null,
      6000,
    );
    expect(appeared).toBe(true);
    await flush(60);

    const menuTrigger = mountEl!.querySelector(".ch-sb-menu-wrap .ch-sb-icon-btn") as HTMLButtonElement;
    expect(menuTrigger).not.toBeNull();
    await act(async () => {
      menuTrigger.click();
    });
    await flush(40);

    const menuDismiss = mountEl!.querySelector("[data-session-action='dismiss-decision']") as HTMLButtonElement;
    expect(menuDismiss).not.toBeNull();
    await act(async () => {
      menuDismiss.click();
    });
    await flush(60);

    expect(dismissCalls).toEqual([{ projectRoot: "/tmp/demo-project", seat: "leader" }]);
    expect(mountEl!.querySelector("[data-decision-badge='1']")).toBeNull();
  }, 15_000);

  test("C1781: revive_failed moves revive action to top of ... menu without inline button", async () => {
    const reviveCalls: unknown[] = [];
    globalThis.fetch = (async (input: RequestInfo | URL, init?: RequestInit) => {
      const url = typeof input === "string" ? input : input instanceof URL ? input.toString() : input.url;
      if (url.includes("/_portal/api/seat/revive")) { reviveCalls.push(init?.body ? JSON.parse(String(init.body)) : {}); return new Response(JSON.stringify({ ok: true }), { status: 200 }); }
      return new Response(JSON.stringify({ active: [], locks: [], overThresholds: [], alerts: [], panes: {}, byTerminal: {} }), { status: 200 });
    }) as typeof fetch;
    await renderLocalRow(() => {}, "revive_failed");
    await flush(60);
    expect(mountEl!.querySelector(".ch-revive-btn")).toBeNull();
    await act(async () => { (mountEl!.querySelector(".ch-sb-menu-wrap .ch-sb-icon-btn") as HTMLButtonElement).click(); });
    await flush(40);
    const items = mountEl!.querySelectorAll("[role='menuitem']");
    expect(items[0]?.getAttribute("data-session-action")).toBe("revive");
    await act(async () => { (items[0] as HTMLButtonElement).click(); });
    await flush(60);
    expect(reviveCalls).toEqual([{ workspaceId: "ws-1", name: "leader" }]);
  }, 15_000);

  test("PluginSeatRow renders (2), × button and menu dismiss-decision call API and hide badge", async () => {
    const dismissCalls: Array<{ projectRoot?: string; seat?: string }> = [];
    globalThis.fetch = (async (input: RequestInfo | URL, init?: RequestInit) => {
      const url = typeof input === "string" ? input : input instanceof URL ? input.toString() : input.url;
      if (url.includes("/_portal/api/decision/dismiss")) {
        dismissCalls.push(init?.body ? JSON.parse(String(init.body)) : {});
        return new Response(JSON.stringify({ ok: true, cleared: true }), { status: 200 });
      }
      return new Response(JSON.stringify({ ok: true }), { status: 200 });
    }) as typeof fetch;

    await renderPluginRow({
      id: "ext-architect",
      position: "architect",
      needsDecision: true,
      decisionQuestion: "插件方案二选一",
      decisionCount: 2,
    } as Partial<PluginChatSeat>);

    const badge = mountEl!.querySelector("[data-decision-badge='1']") as HTMLElement;
    expect(["Decision", "决策"]).toContain(badge.textContent?.trim());
    expect(badge.getAttribute("title")).toContain("(2)");

    const dismissBtn = mountEl!.querySelector("[data-decision-dismiss='1']") as HTMLButtonElement;
    expect(dismissBtn).not.toBeNull();
    await act(async () => {
      dismissBtn.click();
    });
    await flush(60);

    expect(dismissCalls).toEqual([{ projectRoot: "/tmp/demo-project", seat: "architect" }]);
    expect(mountEl!.querySelector("[data-decision-badge='1']")).toBeNull();

    // Render another PluginSeatRow and test menu dismiss
    await renderPluginRow({
      id: "ext-supervisor",
      position: "supervisor",
      needsDecision: true,
      decisionQuestion: "菜单消标",
    });
    const menuTrigger = mountEl!.querySelector(".ch-sb-menu-wrap .ch-sb-icon-btn") as HTMLButtonElement;
    await act(async () => {
      menuTrigger.click();
    });
    await flush(40);
    const menuDismiss = mountEl!.querySelector("[data-plugin-seat-action='dismiss-decision']") as HTMLButtonElement;
    expect(menuDismiss).not.toBeNull();
    await act(async () => {
      menuDismiss.click();
    });
    await flush(60);

    expect(dismissCalls).toEqual([
      { projectRoot: "/tmp/demo-project", seat: "architect" },
      { projectRoot: "/tmp/demo-project", seat: "supervisor" },
    ]);
    expect(mountEl!.querySelector("[data-decision-badge='1']")).toBeNull();
  });
});

describe("D-148 badge layout, collapse math, and workspace pending count", () => {
  test("computeVisibleBadgeCount handles full fit, step-down +1/+2/+3, and rowClientWidth=0 fallback", () => {
    const widths = [80, 40, 60, 18]; // sum = 198, gaps = 12 => total = 210
    expect(computeVisibleBadgeCount({ rowClientWidth: 0, reservedNonBadgeWidth: 160, badgeWidths: widths })).toBe(4);
    expect(computeVisibleBadgeCount({ rowClientWidth: 400, reservedNonBadgeWidth: 160, badgeWidths: widths })).toBe(4);
    // budget = 370 - 160 = 210 => exact fit, no +N
    expect(computeVisibleBadgeCount({ rowClientWidth: 370, reservedNonBadgeWidth: 160, badgeWidths: widths })).toBe(4);
    // budget = 369 - 160 = 209 => m=3 uses 80+40+60 + 12 + 24 = 216 > 209; m=2 uses 80+40 + 8 + 24 = 152 <= 209
    expect(computeVisibleBadgeCount({ rowClientWidth: 369, reservedNonBadgeWidth: 160, badgeWidths: widths })).toBe(2);
    // budget = 380 - 160 = 220 with slightly wider last item so m=3 fits (+1)
    expect(computeVisibleBadgeCount({ rowClientWidth: 380, reservedNonBadgeWidth: 160, badgeWidths: [80, 40, 60, 50] })).toBe(3);
    // budget = 110 => m=1 uses 80 + 4 + 24 = 108 <= 110 (+3)
    expect(computeVisibleBadgeCount({ rowClientWidth: 270, reservedNonBadgeWidth: 160, badgeWidths: widths })).toBe(1);
    // budget = 50 => m=0 (+4)
    expect(computeVisibleBadgeCount({ rowClientWidth: 210, reservedNonBadgeWidth: 160, badgeWidths: widths })).toBe(0);
  });

  test("shouldShowSessionSubdir & computeWorkspacePendingCount follow D-148 rules", () => {
    expect(shouldShowSessionSubdir("/tmp/demo/", "/tmp/demo")).toBe(false);
    expect(shouldShowSessionSubdir("/tmp/demo/worktrees/j1", "/tmp/demo")).toBe(true);
    expect(
      computeWorkspacePendingCount({
        localItems: [
          { specialState: "revive_failed", needsPermission: true, needsDecision: true, decisionCount: 2 },
          { specialState: "rotating", needsPermission: false, needsDecision: false, decisionCount: 1 },
        ],
        pluginSeats: [
          { needsAttention: true, needsDecision: true, decisionCount: 3 },
        ],
      }),
    ).toBe(5);
  });

  test("CodingHubSidebar collapsed workspace shows [data-workspace-pending] without altering group dot color", async () => {
    const ws = makeWorkspace();
    const seat = makeSeat({
      id: "ext-architect",
      position: "architect",
      needsAttention: true,
      needsDecision: true,
      decisionCount: 2,
      decisionQuestion: "请选择方案",
    } as Partial<PluginChatSeat>);
    const feed = makeFeed(seat);

    globalThis.fetch = (async (input: RequestInfo | URL, init?: RequestInit) => {
      const url = String(input);
      if (url.includes("/_portal/api/workspaces")) {
        return new Response(JSON.stringify({ workspaces: [ws] }), { status: 200 });
      }
      if (url.includes("/_portal/api/plugins/chat-feeds") && (!init?.method || init.method === "GET")) {
        return new Response(JSON.stringify({ feeds: [feed] }), { status: 200 });
      }
      if (url.includes("/_portal/api/seat-states")) {
        return new Response(
          JSON.stringify({
            ok: true,
            baselineReady: true,
            seq: 1,
            byTerminal: {
              "t-1": { state: "working", needsDecision: true, decisionCount: 1, decisionQuestion: "确认合并？" },
            },
          }),
          { status: 200 },
        );
      }
      return new Response(JSON.stringify({ ok: true }), { status: 200 });
    }) as typeof fetch;

    await act(async () => {
      root!.render(
        createElement(
          SettingsProvider,
          null,
          createElement(
            CodingHubStatusProvider,
            null,
            createElement(CodingHubSidebar, {
              machines: [{ id: "local", name: "Local", kind: "local", snapshot: { panes: [makePane()] } } as any],
              selectedMachineId: "local",
              selectedPaneId: null,
              actions: { agentStarted: () => {}, closePane: () => {} } as any,
              onSelect: () => {},
            }),
          ),
        ),
      );
    });

    const loaded = await waitFor(
      () => mountEl!.querySelector("[data-plugin-seat-row='ext-plugin:ext-architect']") !== null,
      6000,
    );
    expect(loaded).toBe(true);
    // Expanded: no collapsed pending badge
    expect(mountEl!.querySelector("[data-workspace-pending]")).toBeNull();

    const toggleBtn = mountEl!.querySelector(".ch-sb-group-toggle") as HTMLButtonElement;
    await act(async () => {
      toggleBtn.click();
    });
    await flush(60);

    // Collapsed: 1 (local decision) + 1 (plugin attention) + 1 (plugin decision) = 3
    const pendingEl = mountEl!.querySelector("[data-workspace-pending]") as HTMLElement | null;
    expect(pendingEl).not.toBeNull();
    expect(pendingEl!.getAttribute("data-workspace-pending")).toBe("3");
    // Erratum 1: groupDot stays green (working), NOT forced to yellow
    const dotEl = mountEl!.querySelector("[data-group-dot]") as HTMLElement | null;
    expect(dotEl?.getAttribute("data-group-dot")).toBe("green");
  }, 20_000);
});
