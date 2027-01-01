import { afterEach, beforeEach, describe, expect, it } from "bun:test";
import { act, createElement } from "react";

import { en } from "../i18n/en.ts";

import type { Machine } from "../../../shared/machines.ts";
import type { HerdrPane } from "../../../shared/protocol.ts";
import type { AppActions } from "../../lib/actions.ts";
import { openPage, type Page } from "../../lib/page.fixture.ts";
import { SettingsProvider } from "../../lib/settings.ts";
import { zh } from "../i18n/zh.ts";
import { CodingHubSidebar, PluginSeatRow } from "./CodingHubSidebar.tsx";
import { PluginResourceModal } from "./PluginResourceModal.tsx";
import {
  assignPanesToWorkspaces,
  canDeleteHistorySession,
  computeGroupDotState,
  computeSessionMenuState,
  detectWorkspacePathConflict,
  expandHomePath,
  extractHerdrPaneId,
  formatHomePath,
  formatShortLocalTime,
  groupHistorySessionsByAgent,
  isShellSession,
  lastPathSegment,
  resolveSpecialSeatState,
  sortWorkspaces,
  validateTeamSeats,
} from "./logic.ts";
import { fetchInitializerPlugins, fetchPluginChatFeeds, fetchRotateCapabilities } from "./api.ts";
import { NewWorkspaceModal } from "./NewWorkspaceModal.tsx";
import { PluginChatSelectionContext, PluginChatView } from "./PluginChatView.tsx";
import { SessionHistoryModal } from "./SessionHistoryModal.tsx";
import { SessionRow, validRestartSessionId } from "./SessionRow.tsx";
import { TeamConfigModal } from "./TeamConfigModal.tsx";
import { WorkspaceMenu } from "./WorkspaceMenu.tsx";
import type { CodingHubWorkspace, PanelDiscoveredSession, SelectedPluginSeat, WorkspaceMember } from "./types.ts";

function fakePane(id: string, cwd: string, extra: Partial<HerdrPane> = {}): HerdrPane {
  return {
    pane_id: id,
    tab_id: `tab-${id}`,
    terminal_id: id,
    workspace_id: "hw-1",
    focused: false,
    revision: 1,
    agent_status: "idle",
    cwd,
    foreground_cwd: cwd,
    agent: "claude",
    display_agent: "claude",
    title: `Title ${id}`,
    label: id,
    ...extra,
  } as HerdrPane;
}

const WS_ROOT: CodingHubWorkspace = {
  id: "ws-root",
  dir: "/tmp/demo/project",
  name: "Root",
  kind: "chat",
  pinned: false,
  order: 2,
};

interface MockVisualViewport extends EventTarget {
  width: number;
  height: number;
  offsetTop: number;
  offsetLeft: number;
  pageTop: number;
  pageLeft: number;
  scale: number;
}

const WS_CHILD: CodingHubWorkspace = {
  id: "ws-child",
  dir: "/tmp/demo/project/codinghub",
  name: "CodingHub",
  kind: "project",
  pinned: true,
  order: 1,
  rosterHash: "hash-1",
  members: [
    {
      name: "leader",
      position: "leader",
      hcTerm: "leader",
      terminal: "p-leader",
      nativeId: "nat-leader",
      seatAccount: { profileName: "acct-A", instanceDir: "/tmp/a" },
    },
  ],
};

describe("CodingHub sidebar pure logic (AT7)", () => {
  it("groups panes by longest prefix and excludes panes outside all workspaces", () => {
    const pChild = fakePane("p1", "/tmp/demo/project/codinghub/repo");
    const pRoot = fakePane("p2", "/tmp/demo/project/other");
    const pPrefixTrap = fakePane("p3", "/tmp/demo/project/codinghub2/app");
    const pOutside = fakePane("p4", "/tmp/unregistered");

    const grouped = assignPanesToWorkspaces([WS_ROOT, WS_CHILD], [pChild, pRoot, pPrefixTrap, pOutside]);
    expect(grouped.get("ws-child")?.map((p) => p.pane_id)).toEqual(["p1"]);
    expect(grouped.get("ws-root")?.map((p) => p.pane_id)).toEqual(["p2", "p3"]);
    const allAssigned = [...grouped.values()].flat().map((p) => p.pane_id);
    expect(allAssigned).not.toContain("p4");
  });

  it("sorts pinned workspaces first then by order", () => {
    const sorted = sortWorkspaces([WS_ROOT, WS_CHILD]);
    expect(sorted.map((w) => w.id)).toEqual(["ws-child", "ws-root"]);
  });

  it("computes group status dot priority: attention > working > idle", () => {
    expect(computeGroupDotState([])).toBe("idle");
    expect(computeGroupDotState([{ agentStatus: "idle" }])).toBe("idle");
    expect(computeGroupDotState([{ agentStatus: "idle" }, { agentStatus: "working" }])).toBe("working");
    expect(computeGroupDotState([{ agentStatus: "idle" }, { specialState: "rotating" }])).toBe("working");
    expect(computeGroupDotState([{ agentStatus: "working" }, { agentStatus: "blocked" }])).toBe("attention");
    expect(computeGroupDotState([{ agentStatus: "working" }, { specialState: "revive_failed" }])).toBe("attention");
    expect(computeGroupDotState([{ agentStatus: "working" }, { offline: true }])).toBe("attention");
  });

  it("disables 3 rotate actions and shows cancel rotate while rotating; disables close for active seats", () => {
    const member = WS_CHILD.members![0]!;
    const normalSeat = computeSessionMenuState({
      member,
      isProject: true,
      specialState: "none",
      activeProfileName: "acct-A",
    });
    expect(normalSeat.canClose).toBe(false);
    expect(normalSeat.closeDisabledReason).toBe("seat_active");
    expect(normalSeat.showRotateActions).toBe(true);
    expect(normalSeat.rotateActionsDisabled).toBe(false);
    expect(normalSeat.showCancelRotate).toBe(false);

    const rotatingSeat = computeSessionMenuState({
      member,
      isProject: true,
      specialState: "rotating",
      activeProfileName: "acct-B",
    });
    expect(rotatingSeat.rotateActionsDisabled).toBe(true);
    expect(rotatingSeat.showCancelRotate).toBe(true);

    const nonMember = computeSessionMenuState({
      member: null,
      isProject: true,
      specialState: "none",
      activeProfileName: "acct-B",
    });
    expect(nonMember.canClose).toBe(true);
    expect(nonMember.showRotateActions).toBe(false);
    expect(nonMember.showCancelRotate).toBe(false);
  });

  it("validates team seats: missing leader and duplicate sessions are rejected", () => {
    expect(validateTeamSeats([{ name: "supervisor", position: "supervisor", hcTerm: "t1" }])).toEqual({
      valid: false,
      error: "missing_leader",
    });
    expect(
      validateTeamSeats([
        { name: "leader", position: "leader", hcTerm: "t1" },
        { name: "supervisor", position: "supervisor", hcTerm: "t1" },
      ]),
    ).toEqual({
      valid: false,
      error: "duplicate_session",
      duplicateTerm: "t1",
    });
    expect(
      validateTeamSeats([
        { name: "leader", position: "leader", hcTerm: "" },
        { name: "supervisor", position: "supervisor", hcTerm: "" },
      ]),
    ).toEqual({ valid: true, error: null });
  });

  it("filters out running/rotating sessions, groups history by agent descending, and keeps canDeleteHistorySession fallback", () => {
    const list: PanelDiscoveredSession[] = [
      { agent: "codex", sessionId: "s1", title: "Older", cwd: "/tmp/demo/project/codinghub", updatedAt: "2026-12-10T01:00:00Z" },
      { agent: "codex", sessionId: "s1b", title: "Newer idle", cwd: "/tmp/demo/project/codinghub/repo", updatedAt: "2026-12-10T12:00:00Z" },
      { agent: "codex", sessionId: "s2", title: "Running by name", cwd: "/tmp/demo/project/codinghub/repo", updatedAt: "2026-12-11T01:00:00Z", runningInstanceName: "leader" },
      { agent: "codex", sessionId: "s2b", title: "Running by addr", cwd: "/tmp/demo/project/codinghub", updatedAt: "2026-12-11T01:30:00Z", runningInstanceAddress: "t1" },
      { agent: "claude", sessionId: "s3", title: "Rot", cwd: "/tmp/demo/project/codinghub", updatedAt: "2026-12-11T02:00:00Z", lifecycle: "rotating" },
      { agent: "claude", sessionId: "s3b", title: "RotBlocked", cwd: "/tmp/demo/project/codinghub", updatedAt: "2026-12-11T02:30:00Z", lifecycle: "rotating_blocked" },
      { agent: "claude", sessionId: "s4", title: "Other", cwd: "/tmp/other", updatedAt: "2026-12-11T03:00:00Z" },
    ];
    const grouped = groupHistorySessionsByAgent(list, "/tmp/demo/project/codinghub");
    expect(grouped.map((g) => g.agent)).toEqual(["codex"]);
    expect(grouped[0]!.items.map((i) => i.sessionId)).toEqual(["s1b", "s1"]);
    expect(canDeleteHistorySession(list[0]!)).toBe(true);
    expect(canDeleteHistorySession(list[1]!)).toBe(true);
    expect(canDeleteHistorySession(list[2]!)).toBe(false);
    expect(canDeleteHistorySession(list[3]!)).toBe(false);
    expect(canDeleteHistorySession(list[4]!)).toBe(false);
    expect(canDeleteHistorySession(list[5]!)).toBe(false);
  });

  it("detects self/parent/child workspace path conflicts", () => {
    expect(detectWorkspacePathConflict("/tmp/demo/project/codinghub", [WS_CHILD])?.conflict).toBe("self");
    expect(detectWorkspacePathConflict("/tmp/demo/project/codinghub/sub", [WS_CHILD])?.conflict).toBe("child");
    expect(detectWorkspacePathConflict("/tmp/demo/project", [WS_CHILD])?.conflict).toBe("parent");
    expect(detectWorkspacePathConflict("/tmp/demo/other", [WS_CHILD])).toBeNull();
  });

  it("resolves rotating and rotating_blocked from /_portal/api/rotate/active payloads (dir + basename project)", () => {
    const member = WS_CHILD.members![0]!;
    expect(
      resolveSpecialSeatState({
        workspace: WS_CHILD,
        member,
        activeRotates: [{ project: "codinghub", dir: "/tmp/demo/project/codinghub", role: "leader", lifecycle: "rotating" }],
        alerts: [],
      }),
    ).toBe("rotating");
    expect(
      resolveSpecialSeatState({
        workspace: WS_CHILD,
        member,
        activeRotates: [{ project: "codinghub", role: "leader", lifecycle: "rotating_blocked" }],
        alerts: [],
      }),
    ).toBe("rotating_blocked");
  });

  it("formats short local time: same year MM-DD HH:mm, cross-year with year, invalid falls back to raw input (I-319)", () => {
    const now = new Date(2026, 11, 13, 12, 0, 0);
    const sameYear = new Date(2026, 11, 8, 9, 14, 0);
    expect(formatShortLocalTime(sameYear.toISOString(), now)).toBe("12-08 09:14");
    const prevYear = new Date(2025, 11, 8, 9, 14, 0);
    expect(formatShortLocalTime(prevYear.toISOString(), now)).toBe("2025-12-08 09:14");
    expect(formatShortLocalTime("not-a-date", now)).toBe("not-a-date");
    expect(formatShortLocalTime("", now)).toBe("");
    expect(formatShortLocalTime(null, now)).toBe("");
    expect(formatShortLocalTime(undefined, now)).toBe("");
  });

  it("extracts herdr pane id only from real 30-base t-shaped pane fields (last segment on compound), never from name/label/title (I-318 / D-064 / C663 #1)", () => {
    expect(extractHerdrPaneId({ pane_id: "t19g" })).toBe("t19g");
    expect(extractHerdrPaneId({ pane_id: "t1xx" })).toBe("t1xx");
    expect(extractHerdrPaneId({ pane_id: "t201" })).toBe("t201");
    expect(extractHerdrPaneId({ pane_id: "p-leader", terminal_id: "t12" })).toBe("t12");
    expect(extractHerdrPaneId({ pane_id: "p-leader", address: "t440s/t1xx" })).toBe("t1xx");
    expect(extractHerdrPaneId({ address: "local:t19g" })).toBe("t19g");
    expect(extractHerdrPaneId({ id: "t7" })).toBe("t7");
    // 复合地址只取最后一段：机器名像编号（t440s）但末段不是编号时返回 null
    expect(extractHerdrPaneId({ address: "t440s/leader" })).toBeNull();
    // 非法形态反例：元音 / 0 开头 / 字母 l / 普通词
    expect(extractHerdrPaneId({ pane_id: "team1" })).toBeNull();
    expect(extractHerdrPaneId({ pane_id: "t0a" })).toBeNull();
    expect(extractHerdrPaneId({ pane_id: "terminal" })).toBeNull();
    expect(extractHerdrPaneId({ pane_id: "t1l" })).toBeNull();
    // 铁律：仅为名字 / 标签时绝不回退显示名字或标签
    expect(extractHerdrPaneId({ pane_id: "leader", terminal_id: "leader", label: "leader", name: "leader", title: "leader" })).toBeNull();
    expect(extractHerdrPaneId({ pane_id: "", label: "t19g", name: "t19g" })).toBeNull();
    expect(extractHerdrPaneId({ label: "t19g" })).toBeNull();
    expect(extractHerdrPaneId(null)).toBeNull();
    expect(extractHerdrPaneId(undefined)).toBeNull();
  });

  it("I-360: fetchRotateCapabilities normalizes real object-model schema and filters dirty agents/models", async () => {
    const payload = {
      ok: true,
      agents: [
        {
          engine: " agy ",
          label: "Antigravity",
          defaultModel: "gemini-4-neon",
          defaultEffort: "high",
          models: [
            {
              id: "gemini-4-neon",
              label: "Gemini 4 Neon",
              efforts: ["low", 42, "", "high", "low"],
              defaultEffort: null,
            },
            { id: "   ", label: "Blank Id" },
            { label: "Missing Id" },
            null,
            "legacy-model",
            "  ",
          ],
        },
        { label: "No Engine" },
        { engine: "codex", models: ["gpt-5"], efforts: ["low", null, "high"] },
        null,
      ],
    };
    const fetchImpl = (async () => ({
      ok: true,
      status: 200,
      json: async () => payload,
    })) as unknown as typeof fetch;
    const res = await fetchRotateCapabilities(fetchImpl);
    expect(res.ok).toBe(true);
    const agents = res.data?.agents ?? [];
    expect(agents.map((a) => a.engine)).toEqual(["agy", "codex"]);
    expect(agents[0]).toMatchObject({
      engine: "agy",
      label: "Antigravity",
      defaultModel: "gemini-4-neon",
      defaultEffort: "high",
    });
    expect(agents[0]!.models).toEqual([
      { id: "gemini-4-neon", label: "Gemini 4 Neon", efforts: ["low", "high"], defaultEffort: null },
      { id: "legacy-model", label: "legacy-model", efforts: [] },
    ]);
    expect(agents[1]!.models).toEqual([{ id: "gpt-5", label: "gpt-5", efforts: [] }]);
    expect(agents[1]!.efforts).toEqual(["low", "high"]);
  });
});

describe("CodingHub sidebar DOM interactions (AT7)", () => {
  const descriptors = new Map<string, PropertyDescriptor | undefined>();
  let page: Page;

  beforeEach(() => {
    page = openPage("https://codinghub.example/");
    for (const [key, value] of Object.entries({
      HTMLElement: page.window.HTMLElement,
      Event: page.window.Event,
      localStorage: page.window.localStorage,
      sessionStorage: page.window.sessionStorage,
      matchMedia: page.window.matchMedia.bind(page.window),
    })) {
      descriptors.set(key, Object.getOwnPropertyDescriptor(globalThis, key));
      Object.defineProperty(globalThis, key, { configurable: true, value });
    }
    Object.assign(page.window, { setTimeout, clearTimeout });
  });

  afterEach(async () => {
    await page.close();
    for (const [key, descriptor] of descriptors) {
      if (descriptor) Object.defineProperty(globalThis, key, descriptor);
      else Reflect.deleteProperty(globalThis, key);
    }
    descriptors.clear();
  });

  const flush = async () => {
    await act(async () => { await new Promise((r) => setTimeout(r, 0)); });
    await act(async () => { await new Promise((r) => setTimeout(r, 0)); });
  };

  const setSelectValue = async (el: HTMLSelectElement, value: string) => {
    await act(async () => {
      const descriptor = Object.getOwnPropertyDescriptor(page.window.HTMLSelectElement.prototype, "value");
      if (descriptor?.set) descriptor.set.call(el, value);
      else el.value = value;
      el.dispatchEvent(new page.window.Event("change", { bubbles: true }) as unknown as Event);
    });
    await flush();
  };

  const renderRotateMemberRow = async () => {
    const pane = fakePane("p-leader", "/tmp/demo/project/codinghub");
    await page.render(
      createElement(SettingsProvider, {
        children: createElement(SessionRow, {
          pane,
          workspace: WS_CHILD,
          member: WS_CHILD.members![0]!,
          specialState: "none",
          selected: false,
          onSelect: () => {},
          onChanged: () => {},
        }),
      }),
    );
    await flush();
  };

  const openRowMenu = async () => {
    const trigger = bodyEl().querySelector<HTMLButtonElement>('button[aria-expanded="false"]')!;
    await act(async () => { trigger.click(); });
    await flush();
  };

  const clickRowMenuItem = async (label: string) => {
    const items = [...bodyEl().querySelectorAll<HTMLButtonElement>('[role="menuitem"]')];
    const item = items.find((b) => (b.textContent ?? "") === label);
    expect(item).toBeDefined();
    await act(async () => { item!.click(); });
    await flush();
  };

  const installRotateFetchMock = () => {
    const triggerPayloads: Record<string, unknown>[] = [];
    const profileRequests: string[] = [];
    const capabilities = {
      ok: true,
      agents: [
        { engine: "claude", label: "Claude", models: ["claude-sonnet-4", "claude opus (max)"], efforts: ["low", "high"] },
        { engine: "codex", label: "Codex", models: ["gpt-5"], efforts: [] },
      ],
    };
    const profilesByAgent: Record<string, unknown[]> = {
      claude: [
        { id: "builtin-host-claude", agent: "claude", name: "Host Default", isHostDefault: true, authKind: "oauth" },
        { id: "prof-claude-2", agent: "claude", name: "Personal", createdAt: "2026-02-01T00:00:00Z", authKind: "oauth" },
        { id: "prof-claude-1", agent: "claude", name: "Work", createdAt: "2026-01-01T00:00:00Z", authKind: "oauth" },
        { id: "prof-claude-api", agent: "claude", name: "API Key", authKind: "api_key" },
      ],
      codex: [
        { id: "prof-codex-1", agent: "codex", name: "Codex Work", createdAt: "2026-01-01T00:00:00Z", authKind: "oauth" },
      ],
    };
    descriptors.set("fetch", Object.getOwnPropertyDescriptor(globalThis, "fetch"));
    globalThis.fetch = (async (input: string | URL | Request, init?: RequestInit) => {
      const url = typeof input === "string" ? input : input instanceof URL ? input.href : input.url;
      if (url.startsWith("/_init/api/rotate/capabilities")) {
        return { ok: true, status: 200, json: async () => capabilities };
      }
      if (url.startsWith("/_panel/api/v1/profiles")) {
        profileRequests.push(url);
        const agent = new URL(url, "https://codinghub.example/").searchParams.get("agent") ?? "";
        return { ok: true, status: 200, json: async () => profilesByAgent[agent] ?? [] };
      }
      if (url.startsWith("/_init/api/rotate/trigger")) {
        triggerPayloads.push(JSON.parse(String(init?.body ?? "{}")) as Record<string, unknown>);
        return { ok: true, status: 200, json: async () => ({ ok: true }) };
      }
      return { ok: true, status: 200, json: async () => ({ ok: true }) };
    }) as unknown as typeof fetch;
    return { triggerPayloads, profileRequests };
  };

  const installRealSchemaRotateFetchMock = () => {
    const triggerPayloads: Record<string, unknown>[] = [];
    const capabilities = {
      ok: true,
      agents: [
        {
          engine: "agy",
          label: "Antigravity",
          defaultModel: "gemini-4-neon",
          defaultEffort: "high",
          models: [
            {
              id: "gemini-4-neon",
              label: "Gemini 4 Neon",
              efforts: ["low", "medium", "high", "xhigh"],
              defaultEffort: null,
            },
            {
              id: "claude-sonnet-4-6",
              label: "Claude Sonnet 4.6",
              efforts: ["low", "high"],
              defaultEffort: null,
            },
            { id: "fast-no-effort", label: "Fast No Effort", efforts: [], defaultEffort: null },
            { id: "   ", label: "Blank Id" },
            { label: "Missing Id" },
            null,
          ],
        },
        {
          engine: "claude",
          label: "Claude",
          defaultModel: null,
          defaultEffort: null,
          models: [
            { id: "claude-opus-4", label: "Claude Opus 4", efforts: ["low", "high"] },
          ],
        },
        { label: "No Engine Agent", models: ["x"] },
        null,
      ],
    };
    descriptors.set("fetch", Object.getOwnPropertyDescriptor(globalThis, "fetch"));
    globalThis.fetch = (async (input: string | URL | Request, init?: RequestInit) => {
      const url = typeof input === "string" ? input : input instanceof URL ? input.href : input.url;
      if (url.startsWith("/_init/api/rotate/capabilities")) {
        return { ok: true, status: 200, json: async () => capabilities };
      }
      if (url.startsWith("/_panel/api/v1/profiles")) {
        return { ok: true, status: 200, json: async () => [] };
      }
      if (url.startsWith("/_init/api/rotate/trigger")) {
        triggerPayloads.push(JSON.parse(String(init?.body ?? "{}")) as Record<string, unknown>);
        return { ok: true, status: 200, json: async () => ({ ok: true }) };
      }
      return { ok: true, status: 200, json: async () => ({ ok: true }) };
    }) as unknown as typeof fetch;
    return { triggerPayloads };
  };

  // 阶段 140 S2：弹窗经 CodingHubModal Portal 挂到 document.body，以下查询统一从 body 找，
  // 并把 happy-dom 的 body cast 回 lib.dom HTMLElement 以保留 querySelector 泛型返回类型。
  const bodyEl = () => page.window.document.body as unknown as HTMLElement;

  const setupKeyboardViewport = () => {
    Object.defineProperty(page.window, "innerHeight", { configurable: true, value: 844 });
    // 用页面窗口自身的 EventTarget/Event 配对（本 harness 已把全局 Event 换成 happy-dom 的，
    // 与 Bun 原生 EventTarget 跨 realm dispatch 会被拒）
    const TargetCtor = (page.window as unknown as { EventTarget: new () => EventTarget }).EventTarget;
    const vv = new TargetCtor() as MockVisualViewport;
    vv.width = 390;
    vv.height = 844;
    vv.offsetTop = 0;
    vv.offsetLeft = 0;
    vv.pageTop = 0;
    vv.pageLeft = 0;
    vv.scale = 1;
    Object.defineProperty(page.window, "visualViewport", { configurable: true, value: vv });
    return vv;
  };

  const simulateKeyboardShrink = async (dialog: HTMLElement, input: HTMLInputElement, vv: MockVisualViewport) => {
    const scrim = bodyEl().querySelector<HTMLElement>('[data-ch-modal-scrim="1"]')!;
    expect(scrim).not.toBeNull();
    expect(scrim.getAttribute("data-keyboard-open")).toBeNull();
    // 模拟 422px 可视高度内弹窗容器（12..408），底部输入框初始落在 520px（被键盘遮挡）
    dialog.getBoundingClientRect = () =>
      ({ top: 12, bottom: 408, left: 12, right: 378, width: 366, height: 396, x: 12, y: 12, toJSON() {} }) as DOMRect;
    let scrolledIntoViewCount = 0;
    input.scrollIntoView = () => { scrolledIntoViewCount += 1; };
    input.getBoundingClientRect = () => {
      const top = 520 - dialog.scrollTop;
      return { top, bottom: top + 40, left: 24, right: 354, width: 330, height: 40, x: 24, y: top, toJSON() {} } as DOMRect;
    };
    await act(async () => {
      input.focus();
      input.dispatchEvent(new page.window.FocusEvent("focusin", { bubbles: true }) as unknown as Event);
    });
    // 键盘占去下半屏：上游 viewport.ts 置上 data-keyboard 与 --app-height
    await act(async () => {
      page.window.document.documentElement.setAttribute("data-keyboard", "");
      page.window.document.documentElement.style.setProperty("--app-height", "422px");
      await new Promise((r) => setTimeout(r, 0));
    });
    // 遮罩收缩到键盘上方
    expect(scrim.getAttribute("data-keyboard-open")).toBe("1");
    expect(scrolledIntoViewCount).toBeGreaterThan(0);
    // 聚焦输入框经整卡滚动修正后完全落入可视区
    const rectAfter = input.getBoundingClientRect();
    expect(rectAfter.bottom).toBeLessThanOrEqual(408);
    expect(rectAfter.top).toBeGreaterThanOrEqual(12);
  };

  it("renders rotating seat menu with D-109 human unblock actions enabled while same-agent rotate remains disabled", async () => {
    const pane = fakePane("p-leader", "/tmp/demo/project/codinghub");
    const member: WorkspaceMember = WS_CHILD.members![0]!;
    await page.render(
      createElement(SettingsProvider, {
        children: createElement(SessionRow, {
          pane,
          workspace: WS_CHILD,
          member,
          specialState: "rotating",
          activeProfileName: "acct-B",
          selected: false,
          onSelect: () => {},
          onChanged: () => {},
        }),
      }),
    );
    await flush();

    const menuTrigger = bodyEl().querySelector<HTMLButtonElement>('button[aria-expanded="false"]')!;
    await act(async () => { menuTrigger.click(); });
    await flush();

    const items = [...bodyEl().querySelectorAll<HTMLButtonElement>('[role="menuitem"]')];
    const byText = (label: string) => items.find((b) => (b.textContent ?? "") === label);

    expect(byText("Close session")?.disabled).toBe(false);
    expect(byText("Rotate (same agent)")?.disabled).toBe(true);
    expect(byText("Rotate (switch agent)")?.disabled).toBe(false);
    expect(byText("Force rotate")?.disabled).toBe(false);
    expect(byText("Cancel rotation")?.disabled).toBe(false);

    // D-112: Restart session menu item removed; Switch account disabled while rotating
    expect(byText("Restart session")).toBeUndefined();
    expect(byText("Switch account")?.disabled).toBe(true);
  });

  it("D-112: validRestartSessionId stays intact, Restart session is removed, and Switch account gates & fetches switch-options", async () => {
    // 纯函数口径与后端 validate_session_id 一致（含 trim 与 ≤128）
    expect(validRestartSessionId("ses_valid-1.2_X")).toBe("ses_valid-1.2_X");
    expect(validRestartSessionId("  padded-ok  ")).toBe("padded-ok");
    expect(validRestartSessionId("")).toBeNull();
    expect(validRestartSessionId("   ")).toBeNull();
    expect(validRestartSessionId(null)).toBeNull();
    expect(validRestartSessionId(undefined)).toBeNull();
    expect(validRestartSessionId("bad id/with..dots")).toBeNull();
    expect(validRestartSessionId("a..b")).toBeNull();
    expect(validRestartSessionId(".")).toBeNull();
    expect(validRestartSessionId("x".repeat(129))).toBeNull();
    expect(validRestartSessionId("ünïcode")).toBeNull();

    let requestedUrl = "";
    let switchBody: Record<string, unknown> | null = null;
    descriptors.set("fetch", Object.getOwnPropertyDescriptor(globalThis, "fetch"));
    globalThis.fetch = (async (input: string | URL | Request, init?: RequestInit) => {
      const url = typeof input === "string" ? input : input instanceof URL ? input.href : input.url;
      if (url.includes("/switch-options")) {
        requestedUrl = url;
        return {
          ok: true,
          status: 200,
          json: async () => ({
            agent: "claude",
            allowed: true,
            currentProfileId: "prof-official-1",
            currentProfileName: "Work Official",
            options: [
              {
                profileId: "builtin-host-claude",
                name: "宿主原生环境",
                isNative: true,
                isCurrent: false,
                selectable: true,
              },
              {
                profileId: "prof-official-1",
                name: "Work Official",
                isNative: false,
                isCurrent: true,
                selectable: true,
              },
              {
                profileId: "prof-deleted-1",
                name: "Old Account",
                isNative: false,
                isCurrent: false,
                selectable: false,
                deleted: true,
              },
            ],
          }),
        };
      }
      if (url.includes("/switch-profile")) {
        switchBody = JSON.parse(String(init?.body ?? "{}")) as Record<string, unknown>;
        return { ok: true, status: 200, json: async () => ({ ok: true }) };
      }
      return { ok: true, status: 200, json: async () => ({ ok: true }) };
    }) as unknown as typeof fetch;

    const member: WorkspaceMember = { ...WS_CHILD.members![0]!, nativeId: "ses_ok_1" };
    await page.render(
      createElement(SettingsProvider, {
        children: createElement(SessionRow, {
          pane: fakePane("p-leader", "/tmp/demo/project/codinghub", { agent: "claude", display_agent: "claude" }),
          workspace: WS_CHILD,
          member,
          specialState: "none",
          selected: false,
          onSelect: () => {},
          onChanged: () => {},
        }),
      }),
    );
    await flush();
    const menuTrigger = bodyEl().querySelector<HTMLButtonElement>('button[aria-expanded="false"]')!;
    await act(async () => { menuTrigger.click(); });
    await flush();
    const menuItems = [...bodyEl().querySelectorAll<HTMLButtonElement>('[role="menuitem"]')];
    expect(menuItems.find((b) => (b.textContent ?? "") === "Restart session")).toBeUndefined();
    const switchItem = menuItems.find((b) => (b.textContent ?? "") === "Switch account");
    expect(switchItem).toBeDefined();
    expect(switchItem!.disabled).toBe(false);

    await act(async () => { switchItem!.click(); });
    await flush();
    expect(requestedUrl).toContain("/_panel/api/v1/instances/p-leader/switch-options");
    const select = bodyEl().querySelector<HTMLSelectElement>("select")!;
    expect(select).not.toBeNull();
    expect(select.value).toBe("prof-official-1");
    const optTexts = [...select.options].map((o) => o.textContent ?? "");
    expect(optTexts.some((t) => t.includes("Work Official") && t.includes("（生效环境）"))).toBe(true);
    expect([...select.options].find((o) => o.value === "prof-deleted-1")?.disabled).toBe(true);

    // Submit switch-profile
    const confirmBtn = bodyEl().querySelector<HTMLButtonElement>('[data-switch-profile-confirm="1"]');
    expect(confirmBtn).not.toBeNull();
    await act(async () => { confirmBtn!.click(); });
    await flush();
    expect(switchBody).toMatchObject({ profileId: "prof-official-1" });
  });

  it("D-112: Switch account disabled for API seats by accurate identity fields, never by account name", async () => {
    // 1) 准确字段①：herdr profile_id == account-api → 置灰
    const renderCase = async (opts: {
      paneExtra?: Record<string, unknown>;
      member?: WorkspaceMember;
      accountLabel?: string;
    }) => {
      await page.render(
        createElement(SettingsProvider, {
          children: createElement(SessionRow, {
            pane: fakePane("p-api", "/tmp/demo/project/codinghub", {
              agent: "claude",
              display_agent: "claude",
              ...(opts.paneExtra ?? {}),
            }),
            workspace: WS_CHILD,
            member: opts.member ?? WS_CHILD.members![0]!,
            specialState: "none",
            accountLabel: opts.accountLabel ?? null,
            selected: false,
            onSelect: () => {},
            onChanged: () => {},
          }),
        }),
      );
      await flush();
    };
    const openMenu = async () => {
      const trigger = bodyEl().querySelector<HTMLButtonElement>('button[aria-expanded="false"]')!;
      await act(async () => { trigger.click(); });
      await flush();
      const items = [...bodyEl().querySelectorAll<HTMLButtonElement>('[role="menuitem"]')];
      return {
        items,
        switchBtn: items.find((b) => (b.textContent ?? "") === "Switch account"),
      };
    };

    descriptors.set("fetch", Object.getOwnPropertyDescriptor(globalThis, "fetch"));
    globalThis.fetch = (async (input: string | URL | Request) => {
      const url = typeof input === "string" ? input : input instanceof URL ? input.href : input.url;
      if (url.includes("/switch-options")) {
        return {
          ok: true,
          status: 200,
          json: async () => ({
            agent: "claude",
            allowed: true,
            currentProfileId: "builtin-host-claude",
            currentProfileName: "原生鉴权",
            options: [
              { profileId: "builtin-host-claude", name: "原生鉴权", isNative: true, isCurrent: true, selectable: true },
            ],
          }),
        };
      }
      return { ok: true, status: 200, json: async () => ({}) };
    }) as unknown as typeof fetch;

    await renderCase({ paneExtra: { state_labels: { "agent_panel.profile_id": "account-api" } } });
    expect((await openMenu()).switchBtn?.disabled).toBe(true);

    await page.render(createElement("div"));
    await renderCase({
      member: {
        ...WS_CHILD.members![0]!,
        seatAccount: { accountHome: "/home/x/.agent-panel/claude-accounts/account-api", instanceDir: null },
      },
    });
    expect((await openMenu()).switchBtn?.disabled).toBe(true);

    // 2) 官方副本名字里带 api 不得误判（旧实现按展示名 includes("api") 会误禁）
    await page.render(createElement("div"));
    await renderCase({ accountLabel: "副本·api-team" });
    const replicaMenu = await openMenu();
    expect(replicaMenu.switchBtn?.disabled).toBe(false);
    await act(async () => { replicaMenu.switchBtn!.click(); });
    await flush();
    expect(bodyEl().querySelector<HTMLSelectElement>("select")).not.toBeNull();
  });

  it("D-112: unknown identity is not pre-judged in frontend; switch-options allowed gates the modal", async () => {
    descriptors.set("fetch", Object.getOwnPropertyDescriptor(globalThis, "fetch"));
    globalThis.fetch = (async (input: string | URL | Request) => {
      const url = typeof input === "string" ? input : input instanceof URL ? input.href : input.url;
      if (url.includes("/switch-options")) {
        return {
          ok: true,
          status: 200,
          json: async () => ({
            agent: "claude",
            allowed: false,
            reason: "第三方 API 会话不支持原壳换号",
            isApiSession: true,
            options: [],
          }),
        };
      }
      return { ok: true, status: 200, json: async () => ({}) };
    }) as unknown as typeof fetch;

    await page.render(
      createElement(SettingsProvider, {
        children: createElement(SessionRow, {
          pane: fakePane("p-unknown", "/tmp/demo/project/codinghub", { agent: "claude", display_agent: "claude" }),
          workspace: WS_CHILD,
          member: { ...WS_CHILD.members![0]!, seatAccount: null, nativeId: null },
          specialState: "none",
          selected: false,
          onSelect: () => {},
          onChanged: () => {},
        }),
      }),
    );
    await flush();
    const trigger = bodyEl().querySelector<HTMLButtonElement>('button[aria-expanded="false"]')!;
    await act(async () => { trigger.click(); });
    await flush();
    const items = [...bodyEl().querySelectorAll<HTMLButtonElement>('[role="menuitem"]')];
    const switchBtn = items.find((b) => (b.textContent ?? "") === "Switch account")!;
    expect(switchBtn.disabled).toBe(false);
    await act(async () => { switchBtn.click(); });
    await flush();
    const blocked = bodyEl().querySelector<HTMLElement>("[data-switch-blocked]");
    expect(blocked?.textContent ?? "").toContain("不支持原壳换号");
  });

  it("blocks saving TeamConfigModal when two seats pick the same session", async () => {
    descriptors.set("fetch", Object.getOwnPropertyDescriptor(globalThis, "fetch"));
    globalThis.fetch = (async () => ({
      ok: true,
      status: 200,
      json: async () => ({
        initialized: true,
        rosterHash: "hash-1",
        members: [
          { name: "leader", position: "leader", hcTerm: "t1" },
          { name: "supervisor", position: "supervisor", hcTerm: "t1" },
        ],
        subcliConfig: {},
        subclis: [],
      }),
    })) as unknown as typeof fetch;

    await page.render(
      createElement(SettingsProvider, {
        children: createElement(TeamConfigModal, {
          open: true,
          workspace: WS_CHILD,
          livePanes: [fakePane("t1", WS_CHILD.dir), fakePane("t2", WS_CHILD.dir)],
          onClose: () => {},
          onSaved: () => {},
        }),
      }),
    );
    await flush();

    const saveBtn = [...bodyEl().querySelectorAll<HTMLButtonElement>("button")].find(
      (b) => b.textContent === "Save team",
    )!;
    expect(saveBtn.disabled).toBe(true);
    expect(bodyEl().textContent ?? "").toContain("cannot be assigned to multiple seats");
  });

  it("renders SessionRow as agent icon -> title -> subtitle -> age -> rightmost status dot without text engine pill (C496)", async () => {
    const pane = fakePane("p-leader", "/tmp/demo/project/codinghub", {
      agent: "claude",
      display_agent: "claude",
      changed_at: Date.now() - 56 * 60_000,
    });
    const member: WorkspaceMember = WS_CHILD.members![0]!;
    await page.render(
      createElement(SettingsProvider, {
        children: createElement(SessionRow, {
          pane,
          workspace: WS_CHILD,
          member,
          specialState: "rotating_blocked",
          selected: false,
          onSelect: () => {},
          onChanged: () => {},
        }),
      }),
    );
    await flush();

    const row = bodyEl().querySelector<HTMLElement>('[data-session-row="p-leader"]')!;
    const children = [...row.children];
    expect(children[0]!.className).toContain("ch-sb-pane-main");
    expect(children[children.length - 1]!.className).toContain("ch-sb-pane-tail");
    const mainChildren = [...children[0]!.children];
    expect(mainChildren[0]!.className).toContain("ch-sb-agent-icon");
    expect(mainChildren[0]!.getAttribute("data-agent-icon")).toBe("claude");
    expect(mainChildren[1]!.querySelector(".ch-sb-pane-title")?.textContent).toBe("[leader] leader");
    expect(mainChildren[1]!.querySelector(".ch-sb-pane-sub")).toBeNull();
    expect(row.getAttribute("data-has-badges")).toBe("1");
    expect(["Rotate failed", "重生失败"]).toContain(
      row.querySelector('.ch-sb-pane-tail [data-rotate-icon="rotating_blocked"]')?.textContent?.trim() ?? "",
    );
    expect(row.querySelector('[data-pane-age="56m"]')).toBeNull();
    expect(row.querySelector('.ch-sb-pane-tail [data-session-dot="yellow"]')).not.toBeNull();
    const badges = [...row.querySelectorAll(".ch-sb-badge")].map((el) => el.textContent);
    expect(badges).not.toContain("claude");
  });

  it("D-148: renders .ch-sb-pane-sub only for different subdir and shows age when no badges", async () => {
    const subPane = fakePane("p-sub", "/tmp/demo/project/codinghub/work/subcli/worktrees/j1", {
      agent: "claude",
      display_agent: "claude",
      changed_at: Date.now() - 56 * 60_000,
    });
    const member: WorkspaceMember = { ...WS_CHILD.members![0]!, position: "supervisor", name: "supervisor2" };
    await page.render(
      createElement(SettingsProvider, {
        children: createElement(SessionRow, {
          pane: subPane,
          workspace: WS_CHILD,
          member,
          specialState: "none",
          selected: false,
          onSelect: () => {},
          onChanged: () => {},
        }),
      }),
    );
    await flush();

    const row = bodyEl().querySelector<HTMLElement>('[data-session-row="p-sub"]')!;
    expect(row.getAttribute("data-has-badges")).toBe("0");
    expect(row.querySelector(".ch-sb-pane-title")?.textContent).toBe("[supervisor] supervisor2");
    expect(row.querySelector(".ch-sb-seat-pos")?.textContent).toBe("[supervisor] ");
    expect(row.querySelector(".ch-sb-seat-name")?.textContent).toBe("supervisor2");
    expect(row.querySelector(".ch-sb-pane-sub")?.textContent).toBe("j1");
    expect(row.querySelector('[data-pane-age="56m"]')?.textContent).toBe("56m");
  });

  it("renders per-seat Enable subcli toggle and CLI/model/effort controls without useWorktree, stripping legacy no-worktree on save (C533)", async () => {
    let savedPayload: Record<string, unknown> | null = null;
    descriptors.set("fetch", Object.getOwnPropertyDescriptor(globalThis, "fetch"));
    globalThis.fetch = (async (input: string | URL | Request, init?: RequestInit) => {
      const url = typeof input === "string" ? input : input instanceof URL ? input.href : input.url;
      if (url.startsWith("/_init/api/save")) {
        savedPayload = JSON.parse(String(init?.body ?? "{}")) as Record<string, unknown>;
        return { ok: true, status: 200, json: async () => ({ ok: true, rosterHash: "hash-2" }) };
      }
      return {
        ok: true,
        status: 200,
        json: async () => ({
          initialized: true,
          rosterHash: "hash-1",
          subcliClis: ["opencode", "codex", "claude"],
          members: [
            { name: "leader", position: "leader", hcTerm: "t1" },
            { name: "supervisor", position: "supervisor", hcTerm: "t2" },
          ],
          subcliConfig: { maxRunning: 6, timeoutMinutes: 60, maxWrite: 5, worktreeSeed: "" },
          subclis: [
            { name: "subcli1", parentName: "leader", cli: "opencode", model: "opencode-go/muse", effort: "low", status: "🟢", note: "custom-note no-worktree keep-this" },
          ],
        }),
      };
    }) as unknown as typeof fetch;

    await page.render(
      createElement(SettingsProvider, {
        children: createElement(TeamConfigModal, {
          open: true,
          workspace: WS_CHILD,
          livePanes: [fakePane("t1", WS_CHILD.dir), fakePane("t2", WS_CHILD.dir)],
          onClose: () => {},
          onSaved: () => {},
        }),
      }),
    );
    await flush();

    // leader has subcli enabled with opencode + opencode-go/muse; supervisor is disabled initially
    const leaderCb = bodyEl().querySelector<HTMLInputElement>('[data-seat-subcli-toggle="leader"]')!;
    const supCb = bodyEl().querySelector<HTMLInputElement>('[data-seat-subcli-toggle="supervisor"]')!;
    expect(leaderCb.checked).toBe(true);
    expect(supCb.checked).toBe(false);
    expect(bodyEl().querySelector('[aria-label="leader CLI"]')).not.toBeNull();
    expect(bodyEl().querySelector('[aria-label="supervisor CLI"]')).toBeNull();
    // C533: useWorktree checkbox must NOT be rendered
    expect(bodyEl().querySelector('[data-seat-subcli-worktree]')).toBeNull();

    // Enable supervisor subcli and save
    await act(async () => { supCb.click(); });
    await flush();
    expect(bodyEl().querySelector('[aria-label="supervisor CLI"]')).not.toBeNull();
    expect(bodyEl().querySelector('[data-seat-subcli-worktree]')).toBeNull();

    const saveBtn = [...bodyEl().querySelectorAll<HTMLButtonElement>("button")].find(
      (b) => b.textContent === "Save team",
    )!;
    await act(async () => { saveBtn.click(); });
    await flush();

    expect(savedPayload).not.toBeNull();
    const savedCfg = (savedPayload! as { subcliConfig: Record<string, unknown> }).subcliConfig;
    expect("worktreeSeed" in savedCfg).toBe(false);
    expect("worktree_seed" in savedCfg).toBe(false);
    const subclis = (savedPayload! as { subclis: Array<Record<string, unknown>> }).subclis;
    expect(subclis.length).toBe(2);
    // C533: existing no-worktree token is stripped while preserving other note text; new subcli has no no-worktree
    expect(subclis[0]).toMatchObject({ name: "subcli1", parentName: "leader", cli: "opencode", model: "opencode-go/muse", effort: "low", note: "custom-note keep-this" });
    expect(subclis[1]).toMatchObject({ parentName: "supervisor", cli: "opencode", status: "🟢", note: "" });
  });

  it("identifies shell sessions, renders bordered shell icon and 'shell' title, and formats [position] name (AT2)", async () => {
    expect(isShellSession({ agent: null, display_agent: null })).toBe(true);
    expect(isShellSession({ agent: "zsh", display_agent: "zsh" })).toBe(true);
    expect(isShellSession({ agent: "claude", display_agent: "claude" })).toBe(false);
    expect(formatHomePath("/tmp/demo/project/demo", "/tmp/demo")).toBe("~/project/demo");
    expect(expandHomePath("~/project/demo", "/tmp/demo")).toBe("/tmp/demo/project/demo");
    expect(lastPathSegment("~/project/demo")).toBe("demo");

    const shellPane = fakePane("p-sh", "/tmp/demo/project", { agent: null, display_agent: null, title: "bash" });
    await page.render(
      createElement(SettingsProvider, {
        children: createElement(SessionRow, {
          pane: shellPane,
          workspace: WS_ROOT,
          member: null,
          specialState: "none",
          selected: false,
          onSelect: () => {},
          onChanged: () => {},
        }),
      }),
    );
    await flush();
    const row = bodyEl().querySelector<HTMLElement>('[data-session-row="p-sh"]')!;
    expect(row.querySelector(".ch-sb-agent-icon.is-shell")).not.toBeNull();
    expect(row.querySelector(".ch-sb-pane-title")?.textContent).toBe("[shell]");

    // Non-member agent session renders [Non-member] Title (I-274 B)
    const agentPane = fakePane("p-ag", "/tmp/demo/project", { agent: "claude", display_agent: "claude", title: "Scratchpad" });
    await page.render(
      createElement(SettingsProvider, {
        children: createElement(SessionRow, {
          pane: agentPane,
          workspace: WS_ROOT,
          member: null,
          specialState: "none",
          selected: false,
          onSelect: () => {},
          onChanged: () => {},
        }),
      }),
    );
    await flush();
    expect(bodyEl().querySelector('[data-session-row="p-ag"] .ch-sb-pane-title')?.textContent).toBe("[Non-member] Scratchpad");
  });

  it("renders agent and CLI icons in TeamConfigModal IconSelect dropdowns (AT2 ④)", async () => {
    descriptors.set("fetch", Object.getOwnPropertyDescriptor(globalThis, "fetch"));
    globalThis.fetch = (async () => ({
      ok: true,
      status: 200,
      json: async () => ({
        initialized: true,
        rosterHash: "hash-1",
        subcliClis: ["opencode", "codex"],
        members: [{ name: "leader", position: "leader", hcTerm: "t1" }],
        subcliConfig: { maxRunning: 6, worktreeSeed: "should-strip" },
        subclis: [{ name: "subcli1", parentName: "leader", cli: "opencode", model: "m", effort: "low", status: "🟢" }],
      }),
    })) as unknown as typeof fetch;

    await page.render(
      createElement(SettingsProvider, {
        children: createElement(TeamConfigModal, {
          open: true,
          workspace: WS_CHILD,
          livePanes: [fakePane("t1", WS_CHILD.dir, { agent: "claude", display_agent: "claude" })],
          onClose: () => {},
          onSaved: () => {},
        }),
      }),
    );
    await flush();

    // Open seat session dropdown -> verify agent icon inside listbox
    const seatCombo = bodyEl().querySelector<HTMLButtonElement>('button[role="combobox"][aria-label="leader"]')!;
    await act(async () => { seatCombo.click(); });
    await flush();
    expect(bodyEl().querySelector('[role="listbox"] [data-option-icon="claude"]')).not.toBeNull();

    // Open CLI dropdown -> verify CLI icon inside listbox
    const cliCombo = bodyEl().querySelector<HTMLButtonElement>('button[role="combobox"][aria-label="leader CLI"]')!;
    await act(async () => { cliCombo.click(); });
    await flush();
    expect(bodyEl().querySelector('[role="listbox"] [data-option-icon="opencode"]')).not.toBeNull();
    // Verify worktreeSeed input is absent (AT4 ⑧)
    expect(bodyEl().textContent ?? "").not.toContain("Worktree seed");
  });

  it("allows browsing into conflict directories, prefills new folder ~/ path with auto-following name, and ignores drag-select onto backdrop (AT1 ①⑤⑥⑦ + AT8 ⑨)", async () => {
    let closed = 0;
    let lastCreateBody: Record<string, unknown> | null = null;
    descriptors.set("fetch", Object.getOwnPropertyDescriptor(globalThis, "fetch"));
    globalThis.fetch = (async (input: string | URL | Request, init?: RequestInit) => {
      const url = typeof input === "string" ? input : input instanceof URL ? input.href : input.url;
      if (url.startsWith("/_init/api/browse")) {
        const pathParam = new URL(url, "http://localhost").searchParams.get("path") || "~";
        if (pathParam === "~" || pathParam === "/tmp/demo") {
          return { ok: true, status: 200, json: async () => ({ path: "/tmp/demo", parent: null, dirs: ["project"] }) };
        }
        if (pathParam === "/tmp/demo/project") {
          return { ok: true, status: 200, json: async () => ({ path: "/tmp/demo/project", parent: "/tmp/demo", dirs: ["codinghub", "fresh-dir"] }) };
        }
      }
      if (url.startsWith("/_portal/api/workspaces/preflight")) {
        return {
          ok: true,
          status: 200,
          json: async () => ({
            ok: true,
            normalizedDir: "/tmp/demo/project/fresh-dir",
            exists: true,
            empty: false,
            entries: ["AGENTS.md", "ledger"],
            entryCount: 2,
            registered: null,
            conflict: null,
            hasProjectStructure: true,
          }),
        };
      }
      if (url === "/_portal/api/workspaces") {
        lastCreateBody = JSON.parse(String(init?.body ?? "{}")) as Record<string, unknown>;
        return { ok: true, status: 200, json: async () => ({ ok: true }) };
      }
      return { ok: true, status: 200, json: async () => ({ ok: true }) };
    }) as unknown as typeof fetch;

    await page.render(
      createElement(SettingsProvider, {
        children: createElement(NewWorkspaceModal, {
          open: true,
          existingWorkspaces: [WS_CHILD],
          onClose: () => { closed += 1; },
          onCreated: () => {},
        }),
      }),
    );
    await flush();

    // ⑦ At home root: breadcrumb shows ~ and parent button is disabled
    expect(bodyEl().querySelector('[data-browse-breadcrumb="1"]')?.textContent).toBe("~");
    expect(bodyEl().querySelector<HTMLButtonElement>('[data-parent-dir-btn="1"]')?.disabled).toBe(true);

    // ①/C "project" is a parent conflict of WS_CHILD: single-click does NOT select it, double-click enters it!
    const projectBtn = bodyEl().querySelector<HTMLButtonElement>('[data-dir-entry="project"]')!;
    expect(projectBtn.disabled).toBe(false);
    expect(projectBtn.getAttribute("data-dir-conflict")).toBe("parent");
    await act(async () => { projectBtn.click(); });
    await flush();
    expect(bodyEl().querySelector<HTMLInputElement>('[data-selected-dir-input="1"]')?.value).toBe("");
    await act(async () => {
      projectBtn.dispatchEvent(new page.window.MouseEvent("dblclick", { bubbles: true }) as unknown as Event);
    });
    await flush();
    expect(bodyEl().querySelector('[data-browse-breadcrumb="1"]')?.textContent).toBe("~/project");
    // C: registered workspace "codinghub" is disabled (cannot select, cannot enter)
    const registeredBtn = bodyEl().querySelector<HTMLButtonElement>('[data-dir-entry="codinghub"]')!;
    expect(registeredBtn.disabled).toBe(true);
    expect(registeredBtn.getAttribute("data-dir-conflict")).toBe("self");
    expect(bodyEl().querySelector('[data-dir-entry="fresh-dir"]')).not.toBeNull();

    // ⑥ Switch to "New folder" mode: path input prefills ~/project/, display name auto-follows then stops on manual edit
    const newFolderModeBtn = [...bodyEl().querySelectorAll<HTMLButtonElement>("button")].find(
      (b) => b.textContent === "New folder",
    )!;
    await act(async () => { newFolderModeBtn.click(); });
    await flush();
    const folderInput = bodyEl().querySelector<HTMLInputElement>('[data-new-folder-input="1"]')!;
    const nameInput = bodyEl().querySelector<HTMLInputElement>('[data-display-name-input="1"]')!;
    expect(folderInput.value).toBe("~/project/");

    await page.type(folderInput, "~/project/alpha-app");
    expect(nameInput.value).toBe("alpha-app");
    await page.type(nameInput, "Custom Name");
    await page.type(folderInput, "~/project/beta-app");
    expect(nameInput.value).toBe("Custom Name");

    // ⑤ Drag-select starting on input and releasing on scrim must NOT close modal
    const scrim = bodyEl().querySelector<HTMLElement>('[data-ch-modal-scrim="1"]')!;
    await act(async () => {
      folderInput.dispatchEvent(new page.window.MouseEvent("mousedown", { bubbles: true }) as unknown as Event);
      scrim.dispatchEvent(new page.window.MouseEvent("click", { bubbles: true }) as unknown as Event);
    });
    expect(closed).toBe(0);

    // ⑨ Chat + hasProjectStructure triggers strong warning + "Join as project instead (reuse structure)"
    const nextBtn = [...bodyEl().querySelectorAll<HTMLButtonElement>("button")].find(
      (b) => b.textContent === "Next",
    )!;
    await act(async () => { nextBtn.click(); });
    await flush();
    const joinBtn = bodyEl().querySelector<HTMLButtonElement>('[data-join-as-project-btn="1"]')!;
    expect(joinBtn).not.toBeNull();
    await act(async () => { joinBtn.click(); });
    await flush();
    expect(lastCreateBody).toMatchObject({ kind: "project", confirmBak: false, reuseProject: true });
    expect(closed).toBe(1);
  });

  it("defaults to reuseProject when upgrading a chat workspace with existing project structure (AT8 ⑨)", async () => {
    let upgradeBody: Record<string, unknown> | null = null;
    descriptors.set("fetch", Object.getOwnPropertyDescriptor(globalThis, "fetch"));
    globalThis.fetch = (async (input: string | URL | Request, init?: RequestInit) => {
      const url = typeof input === "string" ? input : input instanceof URL ? input.href : input.url;
      if (url.startsWith("/_portal/api/workspaces/preflight")) {
        return {
          ok: true,
          status: 200,
          json: async () => ({
            ok: true,
            normalizedDir: WS_ROOT.dir,
            exists: true,
            empty: false,
            entries: ["AGENTS.md", "ledger"],
            entryCount: 2,
            registered: null,
            conflict: null,
            hasProjectStructure: true,
          }),
        };
      }
      if (url.endsWith("/kind")) {
        upgradeBody = JSON.parse(String(init?.body ?? "{}")) as Record<string, unknown>;
        return { ok: true, status: 200, json: async () => ({ ok: true }) };
      }
      return { ok: true, status: 200, json: async () => ({ ok: true }) };
    }) as unknown as typeof fetch;

    await page.render(
      createElement(SettingsProvider, {
        children: createElement(WorkspaceMenu, {
          workspace: WS_ROOT,
          onNewSession: () => {},
          onOpenHistory: () => {},
          onOpenTeamConfig: () => {},
          onChanged: () => {},
        }),
      }),
    );
    await flush();

    const trigger = bodyEl().querySelector<HTMLButtonElement>("button.ch-sb-icon-btn")!;
    await act(async () => { trigger.click(); });
    await flush();
    const upgradeItem = [...bodyEl().querySelectorAll<HTMLButtonElement>('[role="menuitem"]')].find(
      (b) => b.textContent === "Upgrade to project",
    )!;
    await act(async () => { upgradeItem.click(); });
    await flush();

    expect(bodyEl().querySelector('[data-upgrade-structure="1"]')).not.toBeNull();
    const confirmBtn = [...bodyEl().querySelectorAll<HTMLButtonElement>("button")].find(
      (b) => b.textContent === "Upgrade",
    )!;
    await act(async () => { confirmBtn.click(); });
    await flush();
    expect(upgradeBody as Record<string, unknown> | null).toEqual({ kind: "project", confirmBak: false, reuseProject: true });
  });

  it("C810/S3: chat 工作区目标目录非空时进入备份确认态，并按当前语言渲染确认文案（M3）", async () => {
    let closed = 0;
    let lastCreateBody: Record<string, unknown> | null = null;
    descriptors.set("fetch", Object.getOwnPropertyDescriptor(globalThis, "fetch"));
    globalThis.fetch = (async (input: string | URL | Request, init?: RequestInit) => {
      const url = typeof input === "string" ? input : input instanceof URL ? input.href : input.url;
      if (url.startsWith("/_init/api/browse")) {
        return { ok: true, status: 200, json: async () => ({ path: "/tmp/demo", parent: null, dirs: ["plain-dir"] }) };
      }
      if (url.startsWith("/_portal/api/workspaces/preflight")) {
        return {
          ok: true,
          status: 200,
          json: async () => ({
            ok: true,
            normalizedDir: "/tmp/demo/plain-dir",
            exists: true,
            empty: false,
            entries: ["notes.txt", "data"],
            entryCount: 2,
            registered: null,
            conflict: null,
            hasProjectStructure: false,
          }),
        };
      }
      if (url === "/_portal/api/workspaces") {
        lastCreateBody = JSON.parse(String(init?.body ?? "{}")) as Record<string, unknown>;
        return { ok: true, status: 200, json: async () => ({ ok: true }) };
      }
      return { ok: true, status: 200, json: async () => ({ ok: true }) };
    }) as unknown as typeof fetch;

    await page.render(
      createElement(SettingsProvider, {
        children: createElement(NewWorkspaceModal, {
          open: true,
          existingWorkspaces: [WS_CHILD],
          onClose: () => { closed += 1; },
          onCreated: () => {},
        }),
      }),
    );
    await flush();

    // kind 默认 chat：选中非空目录后点 Next 必须进入备份确认态而不是直接创建
    await act(async () => {
      bodyEl().querySelector<HTMLButtonElement>('[data-dir-entry="plain-dir"]')!.click();
    });
    await flush();
    const nextBtn = [...bodyEl().querySelectorAll<HTMLButtonElement>("button")].find(
      (b) => b.textContent === "Next",
    )!;
    await act(async () => { nextBtn.click(); });
    await flush();

    expect(lastCreateBody).toBeNull();
    const warn = bodyEl().querySelector<HTMLElement>('[data-bak-confirm="1"]')!;
    expect(warn).not.toBeNull();
    expect(warn.textContent ?? "").toContain("not empty");
    expect(warn.textContent ?? "").toContain("notes.txt");
    expect(warn.textContent ?? "").toContain("data");
    expect(bodyEl().textContent ?? "").toContain(en["workspace.new.bakConfirmPrompt"]!.replace("{count}", "2"));
    expect(zh["workspace.new.bakConfirmPrompt"]).toBeTruthy();

    const confirmBtn = [...bodyEl().querySelectorAll<HTMLButtonElement>("button")].find(
      (b) => b.textContent === "Confirm & create",
    )!;
    expect(confirmBtn).not.toBeUndefined();
    await act(async () => { confirmBtn.click(); });
    await flush();

    expect(lastCreateBody).toMatchObject({ kind: "chat", confirmBak: true });
    expect(closed).toBe(1);
  });

  it("C810/S3: 竞态下创建返回 409 bak_confirm_required 时自动切回备份确认态并可确认提交（M3）", async () => {
    let closed = 0;
    const createBodies: Array<Record<string, unknown>> = [];
    descriptors.set("fetch", Object.getOwnPropertyDescriptor(globalThis, "fetch"));
    globalThis.fetch = (async (input: string | URL | Request, init?: RequestInit) => {
      const url = typeof input === "string" ? input : input instanceof URL ? input.href : input.url;
      if (url.startsWith("/_init/api/browse")) {
        return { ok: true, status: 200, json: async () => ({ path: "/tmp/demo", parent: null, dirs: ["race-dir"] }) };
      }
      if (url.startsWith("/_portal/api/workspaces/preflight")) {
        // 预检时目录为空 → 直接提交
        return {
          ok: true,
          status: 200,
          json: async () => ({
            ok: true,
            normalizedDir: "/tmp/demo/race-dir",
            exists: true,
            empty: true,
            entries: [],
            entryCount: 0,
            registered: null,
            conflict: null,
            hasProjectStructure: false,
          }),
        };
      }
      if (url === "/_portal/api/workspaces") {
        const body = JSON.parse(String(init?.body ?? "{}")) as Record<string, unknown>;
        createBodies.push(body);
        if (body.confirmBak !== true) {
          return {
            ok: false,
            status: 409,
            json: async () => ({
              ok: false,
              code: "bak_confirm_required",
              error: "目标目录非空，确认后将把现有内容移入 ref/bak-* 备份",
              entries: ["race-a.txt", "race-b.txt"],
              entryCount: 2,
              normalizedDir: "/tmp/demo/race-dir",
              hasProjectStructure: false,
              agentsMdSigned: false,
              swapOnly: false,
            }),
          };
        }
        return { ok: true, status: 200, json: async () => ({ ok: true }) };
      }
      return { ok: true, status: 200, json: async () => ({ ok: true }) };
    }) as unknown as typeof fetch;

    await page.render(
      createElement(SettingsProvider, {
        children: createElement(NewWorkspaceModal, {
          open: true,
          existingWorkspaces: [WS_CHILD],
          onClose: () => { closed += 1; },
          onCreated: () => {},
        }),
      }),
    );
    await flush();

    await act(async () => {
      bodyEl().querySelector<HTMLButtonElement>('[data-dir-entry="race-dir"]')!.click();
    });
    await flush();
    const nextBtn = [...bodyEl().querySelectorAll<HTMLButtonElement>("button")].find(
      (b) => b.textContent === "Next",
    )!;
    await act(async () => { nextBtn.click(); });
    await flush();

    // 首次提交 confirmBak=false 被 409 拒绝，但弹窗不关闭、不显示失败，而是切回备份确认态
    expect(createBodies.length).toBe(1);
    expect(createBodies[0]).toMatchObject({ kind: "chat", confirmBak: false });
    expect(closed).toBe(0);
    expect(bodyEl().querySelector('[role="alert"]')).toBeNull();
    const warn = bodyEl().querySelector<HTMLElement>('[data-bak-confirm="1"]')!;
    expect(warn).not.toBeNull();
    expect(warn.textContent ?? "").toContain("not empty");
    expect(warn.textContent ?? "").toContain("race-a.txt");
    expect(warn.textContent ?? "").toContain("race-b.txt");

    const confirmBtn = [...bodyEl().querySelectorAll<HTMLButtonElement>("button")].find(
      (b) => b.textContent === "Confirm & create",
    )!;
    await act(async () => { confirmBtn.click(); });
    await flush();

    expect(createBodies.length).toBe(2);
    expect(createBodies[1]).toMatchObject({ kind: "chat", confirmBak: true });
    expect(closed).toBe(1);
  });

  it("renders honest swapOnly / agentsMdSigned copy on downgrade (AT9 ⑩)", async () => {
    let signedFlag = true;
    let downgradeBody: Record<string, unknown> | null = null;
    descriptors.set("fetch", Object.getOwnPropertyDescriptor(globalThis, "fetch"));
    globalThis.fetch = (async (input: string | URL | Request, init?: RequestInit) => {
      const url = typeof input === "string" ? input : input instanceof URL ? input.href : input.url;
      if (url.startsWith("/_portal/api/workspaces/preflight")) {
        return {
          ok: true,
          status: 200,
          json: async () => ({
            ok: true,
            normalizedDir: WS_CHILD.dir,
            exists: true,
            empty: false,
            entries: ["AGENTS.md", "ledger", "repo"],
            entryCount: 3,
            registered: WS_CHILD.id,
            conflict: "self",
            hasProjectStructure: true,
            agentsMdSigned: signedFlag,
            swapOnly: true,
          }),
        };
      }
      if (url.endsWith("/kind")) {
        downgradeBody = JSON.parse(String(init?.body ?? "{}")) as Record<string, unknown>;
        return { ok: true, status: 200, json: async () => ({ ok: true, swapOnly: true, agentsMdSigned: signedFlag }) };
      }
      return { ok: true, status: 200, json: async () => ({ ok: true }) };
    }) as unknown as typeof fetch;

    await page.render(
      createElement(SettingsProvider, {
        children: createElement(WorkspaceMenu, {
          workspace: WS_CHILD,
          onNewSession: () => {},
          onOpenHistory: () => {},
          onOpenTeamConfig: () => {},
          onChanged: () => {},
        }),
      }),
    );
    await flush();

    // Case 1: signed AGENTS.md -> overwritten directly, skills removed & redeployed, custom backed up
    const trigger = bodyEl().querySelector<HTMLButtonElement>("button.ch-sb-icon-btn")!;
    await act(async () => { trigger.click(); });
    await flush();
    const downgradeItem = [...bodyEl().querySelectorAll<HTMLButtonElement>('[role="menuitem"]')].find(
      (b) => b.textContent === "Downgrade to chat",
    )!;
    await act(async () => { downgradeItem.click(); });
    await flush();
    const warn1 = bodyEl().querySelector<HTMLElement>('[data-downgrade-swap="1"]')!;
    expect(warn1.textContent ?? "").toContain("Only AGENTS.md will be replaced (signed");
    expect(warn1.textContent ?? "").toContain("custom skills are backed up to ref/bak");

    // Cancel and re-open with agentsMdSigned=false -> AGENTS.md moved to ref/bak
    const cancelBtn = [...bodyEl().querySelectorAll<HTMLButtonElement>("button")].find(
      (b) => b.textContent === "Cancel",
    )!;
    await act(async () => { cancelBtn.click(); });
    await flush();

    signedFlag = false;
    await act(async () => { trigger.click(); });
    await flush();
    const downgradeItem2 = [...bodyEl().querySelectorAll<HTMLButtonElement>('[role="menuitem"]')].find(
      (b) => b.textContent === "Downgrade to chat",
    )!;
    await act(async () => { downgradeItem2.click(); });
    await flush();
    const warn2 = bodyEl().querySelector<HTMLElement>('[data-downgrade-swap="1"]')!;
    expect(warn2.textContent ?? "").toContain("AGENTS.md has been modified and will be moved to ref/bak");

    const confirmBtn = [...bodyEl().querySelectorAll<HTMLButtonElement>("button")].find(
      (b) => b.textContent === "Force convert",
    )!;
    await act(async () => { confirmBtn.click(); });
    await flush();
    expect(downgradeBody as Record<string, unknown> | null).toEqual({ kind: "chat", confirmBak: true, force: true });
  });

  it("renders TeamConfigModal two-line seat meta, fixed-width select box, and top-right remove button (Stage 133 AT1 A)", async () => {
    descriptors.set("fetch", Object.getOwnPropertyDescriptor(globalThis, "fetch"));
    globalThis.fetch = (async () => ({
      ok: true,
      status: 200,
      json: async () => ({
        initialized: true,
        rosterHash: "hash-1",
        subcliClis: ["opencode"],
        members: [
          { name: "leader", position: "leader", hcTerm: "t1" },
          { name: "supervisor2", position: "supervisor", hcTerm: "t2" },
        ],
        subcliConfig: {},
        subclis: [],
      }),
    })) as unknown as typeof fetch;

    await page.render(
      createElement(SettingsProvider, {
        children: createElement(TeamConfigModal, {
          open: true,
          workspace: WS_CHILD,
          livePanes: [fakePane("t1", WS_CHILD.dir), fakePane("t2", WS_CHILD.dir)],
          onClose: () => {},
          onSaved: () => {},
        }),
      }),
    );
    await flush();

    const leaderMeta = bodyEl().querySelector<HTMLElement>('[data-seat-meta="leader"]')!;
    expect(leaderMeta.querySelector('[data-seat-position="leader"]')?.textContent).toBe("[leader]");
    expect(leaderMeta.querySelector('[data-seat-codename="leader"]')?.textContent).toBe("leader");

    const supMeta = bodyEl().querySelector<HTMLElement>('[data-seat-meta="supervisor2"]')!;
    expect(supMeta.querySelector('[data-seat-position="supervisor"]')?.textContent).toBe("[supervisor]");
    expect(supMeta.querySelector('[data-seat-codename="supervisor2"]')?.textContent).toBe("supervisor2");

    // Both seat cards share identical uniform-width select wrapper & full-width IconSelect structure
    const leaderSelect = bodyEl().querySelector<HTMLElement>('[data-seat-select-box="leader"]')!;
    const supSelect = bodyEl().querySelector<HTMLElement>('[data-seat-select-box="supervisor2"]')!;
    expect(leaderSelect.className).toBe("ch-team-session-select");
    expect(supSelect.className).toBe("ch-team-session-select");
    expect(leaderSelect.querySelector(".ch-icon-select")).not.toBeNull();
    expect(supSelect.querySelector(".ch-icon-select")).not.toBeNull();
    const css = await Bun.file(new URL("./sidebar.css", import.meta.url)).text();
    expect(css).toMatch(/\.ch-team-session-select\s*\{[^}]*flex:\s*1\s+1\s+0%/);
    expect(css).toMatch(/\.ch-icon-select\s*\{[^}]*display:\s*flex;[^}]*width:\s*100%/);
    expect(bodyEl().querySelector('[data-seat-row="supervisor2"] .ch-team-seat-remove')).not.toBeNull();
    expect(bodyEl().querySelector('[data-seat-row="leader"] .ch-team-seat-remove')).toBeNull();
  });

  it("renders unified Orca-style CodingHubSidebar with Search filter, dropdown jump, FolderPlus, and ↳ subcli child (Stage 133 AT2 D)", async () => {
    descriptors.set("fetch", Object.getOwnPropertyDescriptor(globalThis, "fetch"));
    globalThis.fetch = (async () => ({
      ok: true,
      status: 200,
      json: async () => ({ workspaces: [WS_CHILD, WS_ROOT] }),
    })) as unknown as typeof fetch;

    let scrolledCount = 0;
    const prevScroll = page.window.HTMLElement.prototype.scrollIntoView;
    page.window.HTMLElement.prototype.scrollIntoView = () => { scrolledCount += 1; };

    const pLeader = fakePane("p-leader", WS_CHILD.dir, { agent: "claude", display_agent: "claude" });
    const pSubcli = fakePane("p-sub", WS_CHILD.dir, { agent: "opencode", display_agent: "opencode", parent_pane_id: "p-leader", title: "worker" });
    const pChat = fakePane("p-chat", WS_ROOT.dir, { agent: null, display_agent: null });
    const mockMachine = {
      id: "local",
      kind: "local",
      name: "Local",
      enabled: true,
      state: "connected",
      snapshot: { panes: [pLeader, pSubcli, pChat], workspaces: [], tabs: [] },
    } as unknown as Machine;
    const mockActions = new Proxy({}, { get: () => () => {} }) as AppActions;

    try {
      await page.render(
        createElement(SettingsProvider, {
          children: createElement(CodingHubSidebar, {
            machines: [mockMachine],
            selectedMachineId: "local",
            selectedPaneId: "p-leader",
            actions: mockActions,
            onSelect: () => {},
          }),
        }),
      );
      await flush();

      // Single unified list: search box placeholder is literally "Search", FolderPlus button present, ↳ on subcli child
      const searchInput = bodyEl().querySelector<HTMLInputElement>('[data-sidebar-search="1"]')!;
      expect(searchInput.placeholder).toBe("Search");
      expect(bodyEl().querySelector('[data-new-workspace-btn="1"]')).not.toBeNull();
      expect(bodyEl().querySelector('[data-session-row="p-sub"] [data-subcli-arrow="1"]')?.textContent).toBe("↳");
      expect(bodyEl().querySelector('[data-session-row="p-sub"]')?.className).toContain("is-subcli-child");

      // Dropdown nav scrolls & highlights target workspace
      const navTrigger = bodyEl().querySelector<HTMLButtonElement>('[data-workspace-nav-trigger="1"]')!;
      await act(async () => { navTrigger.click(); });
      await flush();
      const jumpBtn = bodyEl().querySelector<HTMLButtonElement>('[data-workspace-nav-item="ws-root"]')!;
      await act(async () => { jumpBtn.click(); });
      await flush();
      expect(scrolledCount).toBeGreaterThanOrEqual(1);
      expect(bodyEl().querySelector('[data-workspace-row="ws-root"] [data-workspace-highlighted="1"]')).not.toBeNull();

      // Search filters to matching session/workspace
      await page.type(searchInput, "worker");
      await flush();
      expect(bodyEl().querySelector('[data-session-row="p-sub"]')).not.toBeNull();
      expect(bodyEl().querySelector('[data-session-row="p-chat"]')).toBeNull();
    } finally {
      page.window.HTMLElement.prototype.scrollIntoView = prevScroll;
    }
  });

  it("localizes CodingHubSidebar search placeholder and aria-label in zh locale (C725)", async () => {
    page.window.localStorage.setItem("ovis:settings", JSON.stringify({ language: "zh" }));
    const mockActions = new Proxy({}, { get: () => () => {} }) as AppActions;
    await page.render(
      createElement(SettingsProvider, {
        children: createElement(CodingHubSidebar, {
          machines: [],
          selectedMachineId: "",
          selectedPaneId: null,
          actions: mockActions,
          onSelect: () => {},
        }),
      }),
    );
    await flush();
    const searchInput = bodyEl().querySelector<HTMLInputElement>('[data-sidebar-search="1"]')!;
    expect(searchInput.placeholder).toBe("搜索");
    expect(searchInput.getAttribute("aria-label")).toBe("搜索");
  });

  it("fetches and renders firstLine and lastLine previews in SessionHistoryModal", async () => {
    descriptors.set("fetch", Object.getOwnPropertyDescriptor(globalThis, "fetch"));
    let previewUrl = "";
    globalThis.fetch = (async (input: RequestInfo | URL) => {
      const url = typeof input === "string" ? input : input instanceof URL ? input.toString() : input.url;
      if (url.includes("/_portal/api/sessions/preview")) {
        previewUrl = url;
        return {
          ok: true,
          status: 200,
          json: async () => ({
            previews: {
              "claude::h-1": {
                firstLine: "Please refactor the sidebar like Orca",
                lastLine: "Done! All tests pass.",
              },
            },
          }),
        };
      }
      return {
        ok: true,
        status: 200,
        json: async () => ([
          {
            agent: "claude",
            sessionId: "h-1",
            title: "Refactor sidebar",
            cwd: WS_CHILD.dir,
            updatedAt: "2026-12-11T10:00:00Z",
          },
        ]),
      };
    }) as unknown as typeof fetch;

    await page.render(
      createElement(SettingsProvider, {
        children: createElement(SessionHistoryModal, {
          open: true,
          workspace: WS_CHILD,
          onClose: () => {},
        }),
      }),
    );
    await flush();

    expect(previewUrl).toContain("/_portal/api/sessions/preview?ids=");
    expect(bodyEl().querySelector('[data-history-first-line="1"]')?.textContent).toBe("Please refactor the sidebar like Orca");
    expect(bodyEl().querySelector('[data-history-last-line="1"]')?.textContent).toBe("Done! All tests pass.");
  });

  it("wires SchedulesModal and WorktreeCleanupModal in WorkspaceMenu for project workspaces only (Stage 133 Wave 2)", async () => {
    descriptors.set("fetch", Object.getOwnPropertyDescriptor(globalThis, "fetch"));
    const fetchedUrls: string[] = [];
    globalThis.fetch = (async (input: RequestInfo | URL) => {
      const url = typeof input === "string" ? input : input instanceof URL ? input.toString() : input.url;
      fetchedUrls.push(url);
      if (url.includes("/_init/api/schedules")) {
        return { ok: true, status: 200, json: async () => ({ ok: true, tasks: [] }) };
      }
      if (url.includes("/_init/api/subcli/worktrees")) {
        return {
          ok: true,
          status: 200,
          json: async () => ({
            ok: true,
            summary: { active: 0, orphan: 0, protected: 0 },
            jobs: [],
            orphans: [],
            storage: { worktreesBytes: 0, cargoTargetBytes: 0 },
          }),
        };
      }
      return { ok: true, status: 200, json: async () => ({ ok: true }) };
    }) as unknown as typeof fetch;

    // 1. Project workspace shows Schedules & Clean worktrees and opens both modals
    await page.render(
      createElement(SettingsProvider, {
        children: createElement(WorkspaceMenu, {
          workspace: WS_CHILD,
          onNewSession: () => {},
          onOpenHistory: () => {},
          onOpenTeamConfig: () => {},
          onChanged: () => {},
        }),
      }),
    );
    await flush();

    const trigger = bodyEl().querySelector<HTMLButtonElement>("button.ch-sb-icon-btn")!;
    await act(async () => { trigger.click(); });
    await flush();
    const schedBtn = bodyEl().querySelector<HTMLButtonElement>('[data-workspace-menu-schedules="1"]');
    const wtBtn = bodyEl().querySelector<HTMLButtonElement>('[data-workspace-menu-worktrees="1"]');
    expect(schedBtn).not.toBeNull();
    expect(wtBtn).not.toBeNull();

    await act(async () => { schedBtn!.click(); });
    await flush();
    expect(fetchedUrls.some((u) => u.includes("/_init/api/schedules"))).toBe(true);
    expect(bodyEl().querySelector('[role="dialog"]')).not.toBeNull();

    // Open worktrees modal
    await act(async () => { trigger.click(); });
    await flush();
    await act(async () => { bodyEl().querySelector<HTMLButtonElement>('[data-workspace-menu-worktrees="1"]')!.click(); });
    await flush();
    expect(fetchedUrls.some((u) => u.includes("/_init/api/subcli/worktrees"))).toBe(true);

    // 2. Chat workspace does NOT show Schedules or Clean worktrees
    await page.render(
      createElement(SettingsProvider, {
        children: createElement(WorkspaceMenu, {
          workspace: WS_ROOT,
          onNewSession: () => {},
          onOpenHistory: () => {},
          onOpenTeamConfig: () => {},
          onChanged: () => {},
        }),
      }),
    );
    await flush();
    const chatTrigger = bodyEl().querySelector<HTMLButtonElement>("button.ch-sb-icon-btn")!;
    await act(async () => { chatTrigger.click(); });
    await flush();
    expect(bodyEl().querySelector('[data-workspace-menu-schedules="1"]')).toBeNull();
    expect(bodyEl().querySelector('[data-workspace-menu-worktrees="1"]')).toBeNull();
  });

  it("SessionHistoryModal excludes running/rotating sessions, renders risk hint, keeps delete button visible, and isolates expanded checkbox hit area (I-275 / C534)", async () => {
    expect(zh["session.history.runningHint"]).toBe(
      "删除的会话将移入回收站，可在「回收站」页签恢复。",
    );
    expect(en["session.history.runningHint"]).toBeTruthy();

    descriptors.set("fetch", Object.getOwnPropertyDescriptor(globalThis, "fetch"));
    globalThis.fetch = (async (input: RequestInfo | URL) => {
      const url = typeof input === "string" ? input : input instanceof URL ? input.toString() : input.url;
      if (url.includes("/_panel/api/v1/sessions/trash")) {
        return { ok: true, status: 200, json: async () => ([]) };
      }
      if (url.includes("/_portal/api/sessions/preview")) {
        return {
          ok: true,
          status: 200,
          json: async () => ({
            previews: {
              "claude::h-ok-1": { firstLine: "First user line", lastLine: "Last assistant line" },
            },
          }),
        };
      }
      return {
        ok: true,
        status: 200,
        json: async () => ([
          {
            agent: "claude",
            sessionId: "h-ok-1",
            title: "Stopped Session 1",
            cwd: WS_CHILD.dir,
            updatedAt: "2026-12-11T10:00:00Z",
          },
          {
            agent: "claude",
            sessionId: "h-ok-2",
            title: "Stopped Session 2",
            cwd: WS_CHILD.dir,
            updatedAt: "2026-12-11T09:00:00Z",
          },
          {
            agent: "claude",
            sessionId: "h-run-name",
            title: "Active by name",
            cwd: WS_CHILD.dir,
            updatedAt: "2026-12-11T11:00:00Z",
            runningInstanceName: "leader",
          },
          {
            agent: "claude",
            sessionId: "h-run-addr",
            title: "Active by addr",
            cwd: WS_CHILD.dir,
            updatedAt: "2026-12-11T11:05:00Z",
            runningInstanceAddress: "t9",
          },
          {
            agent: "codex",
            sessionId: "h-rot",
            title: "Rotating session",
            cwd: WS_CHILD.dir,
            updatedAt: "2026-12-11T11:10:00Z",
            lifecycle: "rotating",
          },
          {
            agent: "codex",
            sessionId: "h-rot-blk",
            title: "Rotating blocked session",
            cwd: WS_CHILD.dir,
            updatedAt: "2026-12-11T11:15:00Z",
            lifecycle: "rotating_blocked",
          },
        ]),
      };
    }) as unknown as typeof fetch;

    await page.render(
      createElement(SettingsProvider, {
        children: createElement(SessionHistoryModal, {
          open: true,
          workspace: WS_CHILD,
          onClose: () => {},
        }),
      }),
    );
    await flush();

    // 1. Risk hint is always rendered above the list
    const riskHint = bodyEl().querySelector('[data-history-risk-hint="1"]');
    expect(riskHint).not.toBeNull();
    expect(riskHint?.textContent?.trim()).toBeTruthy();

    // 2. Running and rotating sessions are excluded; group count updates accordingly
    const rows = bodyEl().querySelectorAll('[data-history-session]');
    expect(rows.length).toBe(2);
    expect(bodyEl().querySelector('[data-history-session="h-ok-1"]')).not.toBeNull();
    expect(bodyEl().querySelector('[data-history-session="h-ok-2"]')).not.toBeNull();
    expect(bodyEl().querySelector('[data-history-session="h-run-name"]')).toBeNull();
    expect(bodyEl().querySelector('[data-history-session="h-run-addr"]')).toBeNull();
    expect(bodyEl().querySelector('[data-history-session="h-rot"]')).toBeNull();
    expect(bodyEl().querySelector('[data-history-session="h-rot-blk"]')).toBeNull();
    const sectionHeads = bodyEl().querySelectorAll(".ch-sb-section-head");
    expect(sectionHeads.length).toBe(1);
    expect(sectionHeads[0]!.textContent).toContain("claude");
    expect(sectionHeads[0]!.textContent).toContain("2");

    // 3. Delete button is always rendered and disabled when N=0
    const deleteBtn = bodyEl().querySelector<HTMLButtonElement>('[data-history-delete-btn="1"]')!;
    expect(deleteBtn).not.toBeNull();
    expect(deleteBtn.disabled).toBe(true);
    expect(deleteBtn.textContent).toMatch(/0/);

    // 4. Expanded hit label wraps only the checkbox; clicking title/preview does NOT toggle selection
    const hitLabel = bodyEl().querySelector<HTMLLabelElement>('[data-history-check-hit="h-ok-1"]')!;
    expect(hitLabel).not.toBeNull();
    expect(hitLabel.className).toContain("ch-history-check-hit");
    expect(hitLabel.querySelectorAll("input[type='checkbox']").length).toBe(1);
    expect(hitLabel.querySelector("button")).toBeNull();
    expect(hitLabel.textContent?.trim()).toBe("");

    const titleEl = bodyEl().querySelector<HTMLElement>('[data-history-session="h-ok-1"] .ch-sb-pane-title')!;
    const previewEl = bodyEl().querySelector<HTMLElement>('[data-history-session="h-ok-1"] [data-history-first-line="1"]')!;
    await act(async () => {
      titleEl.click();
      previewEl.click();
    });
    await flush();
    expect(deleteBtn.disabled).toBe(true);
    expect(deleteBtn.textContent).toMatch(/0/);

    // 5. Clicking the checkbox enables delete button and updates count to 1; confirm flow stays intact
    const checkbox = hitLabel.querySelector<HTMLInputElement>('input[type="checkbox"]')!;
    await act(async () => { checkbox.click(); });
    await flush();
    expect(checkbox.checked).toBe(true);
    expect(deleteBtn.disabled).toBe(false);
    expect(deleteBtn.textContent).toMatch(/1/);

    await act(async () => { deleteBtn.click(); });
    await flush();
    expect(bodyEl().querySelector(".ch-modal-warn")).not.toBeNull();

    // Unchecking returns to N=0, disables delete button, and closes confirmation
    await act(async () => { checkbox.click(); });
    await flush();
    expect(deleteBtn.disabled).toBe(true);
    expect(deleteBtn.textContent).toMatch(/0/);
    expect(bodyEl().querySelector(".ch-modal-warn")).toBeNull();

    // 6. Watching mode keeps delete button visible & disabled and disables checkboxes
    await page.render(
      createElement(SettingsProvider, {
        children: createElement(SessionHistoryModal, {
          open: true,
          workspace: WS_CHILD,
          watching: true,
          onClose: () => {},
        }),
      }),
    );
    await flush();
    const watchDeleteBtn = bodyEl().querySelector<HTMLButtonElement>('[data-history-delete-btn="1"]')!;
    expect(watchDeleteBtn).not.toBeNull();
    expect(watchDeleteBtn.disabled).toBe(true);
    const watchCheckbox = bodyEl().querySelector<HTMLInputElement>('[data-history-check-hit="h-ok-1"] input[type="checkbox"]')!;
    expect(watchCheckbox.disabled).toBe(true);
  });

  it("SessionHistoryModal Trash tab lists trashed sessions, restores with conflict handling, and requires confirmation before permanent purge (Stage 134 S2b)", async () => {
    descriptors.set("fetch", Object.getOwnPropertyDescriptor(globalThis, "fetch"));
    const calls: Array<{ url: string; method: string; body?: string }> = [];
    let trashItems = [
      {
        trashId: "20261211/claude/tr-1",
        agent: "claude",
        sessionId: "tr-1",
        title: "Trashed Session One",
        cwd: WS_CHILD.dir,
        deletedAt: "2026-12-11T12:00:00Z",
        expiresAt: "2026-12-12T12:00:00Z",
      },
      {
        trashId: "20261211/pi/tr-2",
        agent: "pi",
        sessionId: "tr-2",
        title: "Trashed Pi Session",
        cwd: WS_CHILD.dir,
        deletedAt: "2026-12-11T11:00:00Z",
        expiresAt: "2026-12-18T11:00:00Z",
      },
      {
        trashId: "20261211/claude/tr-other",
        agent: "claude",
        sessionId: "tr-other",
        title: "Other Workspace Session",
        cwd: "/tmp/unrelated-ws",
        deletedAt: "2026-12-11T10:00:00Z",
        expiresAt: "2026-12-12T10:00:00Z",
      },
    ];
    let rejectFirstRestore = true;

    globalThis.fetch = (async (input: RequestInfo | URL, init?: RequestInit) => {
      const url = typeof input === "string" ? input : input instanceof URL ? input.toString() : input.url;
      const method = init?.method || "GET";
      const body = typeof init?.body === "string" ? init.body : undefined;
      calls.push({ url, method, body });
      if (url.includes("/_panel/api/v1/sessions/trash/restore")) {
        if (rejectFirstRestore) {
          rejectFirstRestore = false;
          return { ok: false, status: 409, json: async () => ({ error: "原路径已存在同名文件，已拒绝恢复" }) };
        }
        trashItems = trashItems.filter((i) => i.sessionId !== "tr-1");
        return { ok: true, status: 200, json: async () => ({ sessionId: "tr-1" }) };
      }
      if (url.includes("/_panel/api/v1/sessions/trash/purge")) {
        trashItems = trashItems.filter((i) => i.sessionId !== "tr-2");
        return { ok: true, status: 200, json: async () => ({ ok: true, purged: true }) };
      }
      if (url.includes("/_panel/api/v1/sessions/trash")) {
        return { ok: true, status: 200, json: async () => trashItems };
      }
      if (url.includes("/_portal/api/sessions/preview")) {
        return { ok: true, status: 200, json: async () => ({ previews: {} }) };
      }
      return { ok: true, status: 200, json: async () => ([]) };
    }) as unknown as typeof fetch;

    await page.render(
      createElement(SettingsProvider, {
        children: createElement(SessionHistoryModal, {
          open: true,
          workspace: WS_CHILD,
          onClose: () => {},
        }),
      }),
    );
    await flush();

    // Trash tab shows count 2 (excludes tr-other from unrelated workspace)
    const trashTab = bodyEl().querySelector<HTMLButtonElement>('[data-history-tab="trash"]')!;
    expect(trashTab.textContent).toMatch(/2/);
    await act(async () => { trashTab.click(); });
    await flush();

    expect(bodyEl().querySelector('[data-trash-session="tr-1"]')).not.toBeNull();
    expect(bodyEl().querySelector('[data-trash-session="tr-2"]')).not.toBeNull();
    expect(bodyEl().querySelector('[data-trash-session="tr-other"]')).toBeNull();

    // First restore fails with 409 conflict and shows inline error
    await act(async () => {
      bodyEl().querySelector<HTMLButtonElement>('[data-trash-restore="tr-1"]')!.click();
    });
    await flush();
    expect(bodyEl().querySelector('[role="alert"]')?.textContent).toContain("已存在同名文件");

    // Second restore succeeds and removes tr-1 from trash list
    await act(async () => {
      bodyEl().querySelector<HTMLButtonElement>('[data-trash-restore="tr-1"]')!.click();
    });
    await flush();
    expect(bodyEl().querySelector('[data-trash-session="tr-1"]')).toBeNull();

    // Permanent delete requires two-step confirmation
    await act(async () => {
      bodyEl().querySelector<HTMLButtonElement>('[data-trash-purge="tr-2"]')!.click();
    });
    await flush();
    expect(bodyEl().querySelector('[data-trash-purge-confirm="1"]')).not.toBeNull();
    expect(calls.some((c) => c.url.includes("/trash/purge"))).toBe(false);

    await act(async () => {
      bodyEl().querySelector<HTMLButtonElement>('[data-trash-purge-confirm-btn="1"]')!.click();
    });
    await flush();
    expect(calls.some((c) => c.url.includes("/trash/purge"))).toBe(true);
    expect(bodyEl().querySelector('[data-trash-session="tr-2"]')).toBeNull();
  });

  it("mounts replaced modal via Portal to document.body (off sidebar DOM) with data-ch-modal and stops inner clicks bubbling to sidebar container (Stage 140 S2)", async () => {
    descriptors.set("fetch", Object.getOwnPropertyDescriptor(globalThis, "fetch"));
    globalThis.fetch = (async () => ({
      ok: true,
      status: 200,
      json: async () => ({ path: "/tmp/demo", parent: null, dirs: ["project"] }),
    })) as unknown as typeof fetch;

    let parentClicks = 0;
    let parentPointerDowns = 0;
    await page.render(
      createElement(SettingsProvider, {
        children: createElement(
          "div",
          {
            id: "sidebar-drawer",
            onClick: () => { parentClicks += 1; },
            onPointerDown: () => { parentPointerDowns += 1; },
          },
          createElement(NewWorkspaceModal, {
            open: true,
            existingWorkspaces: [WS_CHILD],
            onClose: () => {},
            onCreated: () => {},
          }),
        ),
      }),
    );
    await flush();

    const dialog = bodyEl().querySelector<HTMLElement>('[data-ch-modal="1"]')!;
    expect(dialog).not.toBeNull();
    expect(dialog.getAttribute("data-ch-modal")).toBe("1");
    expect(dialog.className).toContain("ch-modal");
    // Portal：挂到 document.body，脱离侧栏容器（React 根与侧栏抽屉）DOM
    expect(bodyEl().contains(dialog)).toBe(true);
    expect(document.body!.contains(dialog)).toBe(true);
    expect(page.container.contains(dialog)).toBe(false);
    const sidebarDrawer = bodyEl().querySelector<HTMLElement>("#sidebar-drawer")!;
    expect(sidebarDrawer.contains(dialog)).toBe(false);

    const input = dialog.querySelector<HTMLInputElement>('[data-display-name-input="1"]')!;
    expect(input).not.toBeNull();
    const newFolderBtn = [...dialog.querySelectorAll<HTMLButtonElement>("button")].find(
      (b) => b.textContent === "New folder",
    )!;
    expect(newFolderBtn).not.toBeUndefined();
    await act(async () => {
      input.dispatchEvent(new page.window.Event("pointerdown", { bubbles: true }) as unknown as Event);
      input.click();
      newFolderBtn.click();
    });
    await flush();
    // 弹窗内点击/按下不通过 React 树冒泡回侧栏容器
    expect(parentClicks).toBe(0);
    expect(parentPointerDowns).toBe(0);
  });

  it("shrinks NewWorkspaceModal to above keyboard via visualViewport and scrolls focused input into view (Stage 140 S2)", async () => {
    const vv = setupKeyboardViewport();
    descriptors.set("fetch", Object.getOwnPropertyDescriptor(globalThis, "fetch"));
    globalThis.fetch = (async () => ({
      ok: true,
      status: 200,
      json: async () => ({ path: "/tmp/demo", parent: null, dirs: ["project"] }),
    })) as unknown as typeof fetch;

    await page.render(
      createElement(SettingsProvider, {
        children: createElement(NewWorkspaceModal, {
          open: true,
          existingWorkspaces: [WS_CHILD],
          onClose: () => {},
          onCreated: () => {},
        }),
      }),
    );
    await flush();

    const dialog = bodyEl().querySelector<HTMLElement>('[data-ch-modal="1"]')!;
    expect(dialog).not.toBeNull();
    const input = dialog.querySelector<HTMLInputElement>('[data-display-name-input="1"]')!;
    expect(input).not.toBeNull();
    await simulateKeyboardShrink(dialog, input, vv);
  });

  it("shrinks WorkspaceMenu rename modal to above keyboard via visualViewport and scrolls focused input into view (Stage 140 S2)", async () => {
    const vv = setupKeyboardViewport();

    await page.render(
      createElement(SettingsProvider, {
        children: createElement(WorkspaceMenu, {
          workspace: WS_ROOT,
          onNewSession: () => {},
          onOpenHistory: () => {},
          onOpenTeamConfig: () => {},
          onChanged: () => {},
        }),
      }),
    );
    await flush();

    const trigger = page.container.querySelector<HTMLButtonElement>("button.ch-sb-icon-btn")!;
    await act(async () => { trigger.click(); });
    await flush();
    const renameItem = [...page.container.querySelectorAll<HTMLButtonElement>('[role="menuitem"]')].find(
      (b) => b.textContent === "Rename",
    )!;
    await act(async () => { renameItem.click(); });
    await flush();

    const dialog = bodyEl().querySelector<HTMLElement>('[data-ch-modal="1"]')!;
    expect(dialog).not.toBeNull();
    const input = dialog.querySelector<HTMLInputElement>("input")!;
    expect(input).not.toBeNull();
    await simulateKeyboardShrink(dialog, input, vv);
  });

  it("shrinks TeamConfigModal to above keyboard via visualViewport and scrolls focused input into view (Stage 140 S2)", async () => {
    const vv = setupKeyboardViewport();
    descriptors.set("fetch", Object.getOwnPropertyDescriptor(globalThis, "fetch"));
    globalThis.fetch = (async () => ({
      ok: true,
      status: 200,
      json: async () => ({
        initialized: true,
        rosterHash: "hash-1",
        subcliClis: ["opencode"],
        members: [{ name: "leader", position: "leader", hcTerm: "t1" }],
        subcliConfig: { maxRunning: 6, timeoutMinutes: 60, maxWrite: 5 },
        subclis: [],
      }),
    })) as unknown as typeof fetch;

    await page.render(
      createElement(SettingsProvider, {
        children: createElement(TeamConfigModal, {
          open: true,
          workspace: WS_CHILD,
          livePanes: [fakePane("t1", WS_CHILD.dir)],
          onClose: () => {},
          onSaved: () => {},
        }),
      }),
    );
    await flush();

    const dialog = bodyEl().querySelector<HTMLElement>('[data-ch-modal="1"]')!;
    expect(dialog).not.toBeNull();
    const input = dialog.querySelector<HTMLInputElement>('input[type="number"]')!;
    expect(input).not.toBeNull();
    await simulateKeyboardShrink(dialog, input, vv);
  });

  it("history and trash rows share layered content/actions structure, short local time, and mobile column CSS (I-319)", async () => {
    descriptors.set("fetch", Object.getOwnPropertyDescriptor(globalThis, "fetch"));
    globalThis.fetch = (async (input: RequestInfo | URL) => {
      const url = typeof input === "string" ? input : input instanceof URL ? input.toString() : input.url;
      if (url.includes("/_panel/api/v1/sessions/trash")) {
        return {
          ok: true,
          status: 200,
          json: async () => ([
            {
              trashId: "20261211/claude/tr-9",
              agent: "claude",
              sessionId: "tr-9",
              title: "Trashed short-time session",
              cwd: WS_CHILD.dir,
              deletedAt: "2025-12-08T09:14:00.000Z",
              expiresAt: "2026-12-18T09:14:00.000Z",
            },
          ]),
        };
      }
      if (url.includes("/_portal/api/sessions/preview")) {
        return {
          ok: true,
          status: 200,
          json: async () => ({
            previews: {
              "claude::h-short-1": { firstLine: "First long line that must wrap anywhere on mobile", lastLine: "Last long line that must wrap anywhere on mobile" },
            },
          }),
        };
      }
      return {
        ok: true,
        status: 200,
        json: async () => ([
          {
            agent: "claude",
            sessionId: "h-short-1",
            title: "Short time history session",
            cwd: WS_CHILD.dir,
            updatedAt: "2026-12-08T09:14:00.000Z",
          },
        ]),
      };
    }) as unknown as typeof fetch;

    await page.render(
      createElement(SettingsProvider, {
        children: createElement(SessionHistoryModal, {
          open: true,
          workspace: WS_CHILD,
          onClose: () => {},
        }),
      }),
    );
    await flush();

    const historyRow = bodyEl().querySelector<HTMLElement>('[data-history-session="h-short-1"]')!;
    expect(historyRow).not.toBeNull();
    expect(historyRow.querySelector(".ch-history-content")).not.toBeNull();
    expect(historyRow.querySelector(".ch-history-actions")).not.toBeNull();
    expect(historyRow.querySelector(".ch-history-content .ch-sb-pane-title")?.textContent).toContain("Short time history session");
    expect(historyRow.querySelector(".ch-history-content [data-history-first-line='1']")).not.toBeNull();
    expect(historyRow.querySelector(".ch-history-content [data-history-last-line='1']")).not.toBeNull();
    expect(historyRow.querySelector(".ch-history-actions button")).not.toBeNull();
    const historyText = historyRow.textContent ?? "";
    expect(historyText).not.toContain("2026-12-08T09:14:00.000Z");
    expect(historyText).toMatch(/(\d{4}-)?\d{2}-\d{2} \d{2}:\d{2}/);

    await act(async () => {
      bodyEl().querySelector<HTMLButtonElement>('[data-history-tab="trash"]')!.click();
    });
    await flush();
    const trashRow = bodyEl().querySelector<HTMLElement>('[data-trash-session="tr-9"]')!;
    expect(trashRow).not.toBeNull();
    expect(trashRow.querySelector(".ch-history-content")).not.toBeNull();
    expect(trashRow.querySelector(".ch-history-actions")).not.toBeNull();
    expect(trashRow.querySelector(".ch-history-actions button")).not.toBeNull();
    const trashText = trashRow.textContent ?? "";
    expect(trashText).not.toContain("2025-12-08T09:14:00.000Z");
    expect(trashText).toMatch(/2025-\d{2}-\d{2} \d{2}:\d{2}|12-08 \d{2}:\d{2}/);

    const css = await Bun.file(new URL("./sidebar.css", import.meta.url)).text();
    const mediaIdx = css.indexOf("@media (max-width: 640px)");
    expect(mediaIdx).toBeGreaterThanOrEqual(0);
    const rowRule = /\.ch-history-row\s*\{[^}]*flex-direction:\s*column/;
    const rowMatch = rowRule.exec(css);
    expect(rowMatch).not.toBeNull();
    expect(rowMatch!.index).toBeGreaterThan(mediaIdx);
    expect(css).toMatch(/\.ch-history-actions\s*\{[^}]*flex-wrap:\s*wrap/);
    expect(css).toMatch(/overflow-wrap:\s*anywhere/);
    expect(css).toMatch(/\.ch-history-content\s*\{[^}]*min-width:\s*0/);
  });

  it("settings pages stack label above control at max-width 640px in ui/agents/apipool/github CSS (I-317)", async () => {
    const uiCss = await Bun.file(new URL("../settings/ui/ui.css", import.meta.url)).text();
    expect(uiCss).toContain("@media (max-width: 640px)");
    const uiMediaIdx = uiCss.indexOf("@media (max-width: 640px)");
    expect(uiCss.slice(uiMediaIdx)).toMatch(/\.ch-settings-row[^}]*flex-direction:\s*column/);
    expect(uiCss.slice(uiMediaIdx)).toMatch(/\.settings-row[^}]*flex-direction:\s*column/);
    expect(uiCss.slice(uiMediaIdx)).toMatch(/align-items:\s*stretch/);
    expect(uiCss.slice(uiMediaIdx)).toMatch(/min-width:\s*0/);
    expect(uiCss.slice(uiMediaIdx)).toMatch(/width:\s*100%/);

    const agentsCss = await Bun.file(new URL("../settings/agents/agents.css", import.meta.url)).text();
    expect(agentsCss).toContain("@media (max-width: 640px)");
    expect(agentsCss.slice(agentsCss.indexOf("@media (max-width: 640px)"))).toMatch(/flex-direction:\s*column/);
    expect(agentsCss.slice(agentsCss.indexOf("@media (max-width: 640px)"))).toMatch(/align-items:\s*stretch/);

    const apipoolCss = await Bun.file(new URL("../settings/apipool/apipool.css", import.meta.url)).text();
    expect(apipoolCss).toContain("@media (max-width: 640px)");
    expect(apipoolCss.slice(apipoolCss.indexOf("@media (max-width: 640px)"))).toMatch(/flex-direction:\s*column/);
    expect(apipoolCss.slice(apipoolCss.indexOf("@media (max-width: 640px)"))).toMatch(/width:\s*100%/);

    const githubCss = await Bun.file(new URL("../settings/github/github.css", import.meta.url)).text();
    expect(githubCss).toContain("@media (max-width: 640px)");
    expect(githubCss.slice(githubCss.indexOf("@media (max-width: 640px)"))).toMatch(/flex-direction:\s*column/);
    expect(githubCss.slice(githubCss.indexOf("@media (max-width: 640px)"))).toMatch(/align-items:\s*stretch/);
  });

  it("shows real t pane id on agent row badge and menu, click copies with feedback (I-318)", async () => {
    const pane = fakePane("t209", "/tmp/demo/project/codinghub", { agent: "claude", display_agent: "claude", label: "leader" });
    await page.render(
      createElement(SettingsProvider, {
        children: createElement(SessionRow, {
          pane,
          workspace: WS_CHILD,
          member: null,
          specialState: "none",
          selected: false,
          onSelect: () => {},
          onChanged: () => {},
        }),
      }),
    );
    await flush();

    const badge = bodyEl().querySelector<HTMLButtonElement>('[data-session-pane-id="t209"]')!;
    expect(badge).not.toBeNull();
    expect(badge.className).toContain("ch-sb-pane-id-badge");
    expect(badge.textContent).toBe("t209");
    expect(badge.disabled).toBe(false);
    await act(async () => { badge.click(); });
    await flush();
    expect(badge.textContent).toContain("t209");
    expect(badge.textContent).toMatch(/Copied|已复制/);

    const trigger = bodyEl().querySelector<HTMLButtonElement>('button[aria-expanded="false"]')!;
    await act(async () => { trigger.click(); });
    await flush();
    const menuItem = bodyEl().querySelector<HTMLButtonElement>('[data-session-pane-id-menu="1"]')!;
    expect(menuItem).not.toBeNull();
    expect(menuItem.textContent).toContain("t209");
    expect(menuItem.disabled).toBe(false);
    await act(async () => { menuItem.click(); });
    await flush();
    expect(menuItem.textContent).toMatch(/Copied|已复制/);
    expect(menuItem.textContent).toContain("t209");
  });

  it("shows real t pane id on shell row and menu, click copies with feedback (I-318)", async () => {
    const pane = fakePane("t12", "/tmp/demo/project/codinghub", { agent: null, display_agent: null, label: "shell-label" });
    await page.render(
      createElement(SettingsProvider, {
        children: createElement(SessionRow, {
          pane,
          workspace: WS_CHILD,
          member: null,
          specialState: "none",
          selected: false,
          onSelect: () => {},
          onChanged: () => {},
        }),
      }),
    );
    await flush();

    const badge = bodyEl().querySelector<HTMLButtonElement>('[data-session-pane-id="t12"]')!;
    expect(badge).not.toBeNull();
    expect(badge.textContent).toBe("t12");
    await act(async () => { badge.click(); });
    await flush();
    expect(badge.textContent).toMatch(/Copied|已复制/);

    const trigger = bodyEl().querySelector<HTMLButtonElement>('button[aria-expanded="false"]')!;
    await act(async () => { trigger.click(); });
    await flush();
    const menuItem = bodyEl().querySelector<HTMLButtonElement>('[data-session-pane-id-menu="1"]')!;
    expect(menuItem.textContent).toContain("Session ID");
    expect(menuItem.textContent).toContain("t12");
  });

  it("shows Unknown and never falls back to name/label when pane id is not a t number (I-318 / D-064)", async () => {
    const pane = fakePane("leader", "/tmp/demo/project/codinghub", {
      agent: "claude",
      display_agent: "claude",
      label: "leader",
      title: "leader",
      terminal_id: "leader",
    });
    await page.render(
      createElement(SettingsProvider, {
        children: createElement(SessionRow, {
          pane,
          workspace: WS_CHILD,
          member: WS_CHILD.members![0]!,
          specialState: "none",
          selected: false,
          onSelect: () => {},
          onChanged: () => {},
        }),
      }),
    );
    await flush();

    const badge = bodyEl().querySelector<HTMLButtonElement>(".ch-sb-pane-id-badge")!;
    expect(badge).not.toBeNull();
    expect(badge.textContent).toBe("Unknown");
    expect(badge.disabled).toBe(true);
    expect(badge.getAttribute("data-session-pane-id")).toBe("");
    expect(badge.textContent).not.toContain("leader");

    const trigger = bodyEl().querySelector<HTMLButtonElement>('button[aria-expanded="false"]')!;
    await act(async () => { trigger.click(); });
    await flush();
    const menuItem = bodyEl().querySelector<HTMLButtonElement>('[data-session-pane-id-menu="1"]')!;
    expect(menuItem).not.toBeNull();
    expect(menuItem.textContent).toContain("Unknown");
    expect(menuItem.textContent).not.toContain("leader");
    expect(menuItem.disabled).toBe(true);
    // Menu label line uses the i18n pane-id label key (en: Session ID)
    expect(menuItem.textContent).toContain("Session ID");
  });

  it("C663 #6: shows copy failed (never Copied) when clipboard write rejects on pane id copy", async () => {
    const pane = fakePane("t19g", "/tmp/demo/project/codinghub", {
      terminal_id: "t19g",
    });
    const prevClip = Object.getOwnPropertyDescriptor(page.window.navigator, "clipboard");
    const prevExec = Object.getOwnPropertyDescriptor(page.window.document, "execCommand");
    Object.defineProperty(page.window.navigator, "clipboard", {
      configurable: true,
      value: { writeText: async () => { throw new Error("denied"); } },
    });
    Object.defineProperty(page.window.document, "execCommand", {
      configurable: true,
      value: () => false,
    });
    try {
      await page.render(
        createElement(SettingsProvider, {
          children: createElement(SessionRow, {
            pane,
            workspace: WS_CHILD,
            member: WS_CHILD.members![0]!,
            specialState: "none",
            selected: false,
            onSelect: () => {},
            onChanged: () => {},
          }),
        }),
      );
      await flush();

      const badge = bodyEl().querySelector<HTMLButtonElement>(".ch-sb-pane-id-badge")!;
      expect(badge.textContent).toBe("t19g");
      await act(async () => { badge.click(); });
      await flush();
      expect(badge.textContent).toBe("Copy failed");
      expect(badge.textContent).not.toContain("Copied");
    } finally {
      if (prevClip) Object.defineProperty(page.window.navigator, "clipboard", prevClip);
      else Reflect.deleteProperty(page.window.navigator, "clipboard");
      if (prevExec) Object.defineProperty(page.window.document, "execCommand", prevExec);
      else Reflect.deleteProperty(page.window.document, "execCommand");
    }
  });

  it("D-112: SessionHistoryModal removes auth picker, shows unresumable, confirms native resume for claude API history", async () => {
    const prevFetch = globalThis.fetch;
    const resumeRequests: Array<{ url: string; body: Record<string, unknown> }> = [];
    const allUrls: string[] = [];
    globalThis.fetch = (async (input: RequestInfo | URL, init?: RequestInit) => {
      const url = typeof input === "string" ? input : input instanceof URL ? input.toString() : input.url;
      allUrls.push(url);
      if (url.includes("/_panel/api/v1/sessions/trash")) return { ok: true, status: 200, json: async () => ([]) };
      if (url.includes("/_panel/api/v1/sessions")) {
        return {
          ok: true,
          status: 200,
          json: async () => ([
            { agent: "claude", sessionId: "s-plain", cwd: WS_CHILD.dir, title: "Claude plain", updatedAt: "2026-12-08T09:14:00+08:00", resumable: true, resumeUsesNativeAccount: false },
            { agent: "claude", sessionId: "s-claude-api", cwd: WS_CHILD.dir, title: "Claude API hist", updatedAt: "2026-12-08T09:15:00+08:00", resumable: true, resumeUsesNativeAccount: true },
            { agent: "codex", sessionId: "s-codex-api", cwd: WS_CHILD.dir, title: "Codex API hist", updatedAt: "2026-12-08T09:16:00+08:00", resumable: false, unresumableReason: "Codex 第三方 API 历史会话不支持恢复" },
            { agent: "kimi", sessionId: "s-kimi", cwd: WS_CHILD.dir, title: "Kimi hist", updatedAt: "2026-12-08T09:17:00+08:00", resumable: true, resumeUsesNativeAccount: false },
          ]),
        };
      }
      if (url.includes("/_panel/api/v1/instances/resume")) {
        const body = JSON.parse(String(init?.body ?? "{}")) as Record<string, unknown>;
        resumeRequests.push({ url, body });
        return { ok: true, status: 200, json: async () => ({ ok: true }) };
      }
      if (url.includes("/_portal/api/sessions/preview")) return { ok: true, status: 200, json: async () => ({ ok: true, previews: {} }) };
      return { ok: true, status: 200, json: async () => ({}) };
    }) as unknown as typeof fetch;
    try {
      let resumed = 0;
      let closed = 0;
      await page.render(
        createElement(SettingsProvider, {
          children: createElement(SessionHistoryModal, {
            open: true,
            workspace: WS_CHILD,
            onClose: () => { closed += 1; },
            onResumed: () => { resumed += 1; },
          }),
        }),
      );
      await flush();

      const modalText = bodyEl().textContent ?? "";
      expect(modalText).not.toContain("选鉴权恢复");
      expect(modalText).not.toContain("Resume with auth");
      expect("session.history.resumeWithAuth" in en).toBe(false);
      expect("session.history.pickProfile" in en).toBe(false);
      const rows = [...bodyEl().querySelectorAll<HTMLElement>("[data-history-session]")];
      expect(rows.length).toBe(4);

      const rowOf = (sid: string) => bodyEl().querySelector<HTMLElement>(`[data-history-session="${sid}"]`)!;

      // codex API: 无法恢复 + hover reason, no resume button
      const codexRow = rowOf("s-codex-api");
      const unresumable = codexRow.querySelector<HTMLElement>('[data-history-unresumable="1"]')!;
      expect(unresumable).not.toBeNull();
      expect(unresumable.textContent).toBe(en["session.history.unresumable"]!);
      expect(unresumable.getAttribute("title")).toBe("Codex 第三方 API 历史会话不支持恢复");
      expect(codexRow.querySelector("[data-history-resume]")).toBeNull();
      expect([...codexRow.querySelectorAll("button")].some((b) => (b.textContent ?? "").includes("Resume"))).toBe(false);

      // plain row: direct resume, payload only agent/sessionId/cwd
      const plainBtn = rowOf("s-plain").querySelector<HTMLButtonElement>('[data-history-resume="s-plain"]')!;
      await act(async () => { plainBtn.click(); });
      await flush();
      expect(resumeRequests.length).toBe(1);
      expect(resumeRequests[0]!.url).toContain("/_panel/api/v1/instances/resume");
      expect(resumeRequests[0]!.body).toEqual({ agent: "claude", sessionId: "s-plain", cwd: WS_CHILD.dir });
      expect("profileId" in resumeRequests[0]!.body).toBe(false);
      expect("model" in resumeRequests[0]!.body).toBe(false);
      expect("effort" in resumeRequests[0]!.body).toBe(false);
      expect(resumed).toBe(1);
      expect(closed).toBe(1);

      // claude API row: click -> confirm; cancel -> zero request; confirm -> one clean request
      const apiBtn = rowOf("s-claude-api").querySelector<HTMLButtonElement>('[data-history-resume="s-claude-api"]')!;
      await act(async () => { apiBtn.click(); });
      await flush();
      const confirmBox = bodyEl().querySelector<HTMLElement>('[data-history-native-confirm="1"]')!;
      expect(confirmBox).not.toBeNull();
      expect(confirmBox.textContent ?? "").toContain(en["session.history.nativeConfirmTitle"]!);
      expect(confirmBox.textContent ?? "").toContain(en["session.history.nativeConfirmBody"]!);
      expect(resumeRequests.length).toBe(1);
      const cancelBtn = confirmBox.querySelector<HTMLButtonElement>('[data-history-native-cancel-btn="1"]')!;
      await act(async () => { cancelBtn.click(); });
      await flush();
      expect(bodyEl().querySelector('[data-history-native-confirm="1"]')).toBeNull();
      expect(resumeRequests.length).toBe(1);
      expect(resumed).toBe(1);
      await act(async () => { apiBtn.click(); });
      await flush();
      const confirmBtn = bodyEl().querySelector<HTMLButtonElement>('[data-history-native-confirm-btn="1"]')!;
      await act(async () => { confirmBtn.click(); });
      await flush();
      expect(resumeRequests.length).toBe(2);
      expect(resumeRequests[1]!.body).toEqual({ agent: "claude", sessionId: "s-claude-api", cwd: WS_CHILD.dir });
      expect("profileId" in resumeRequests[1]!.body).toBe(false);
      expect("model" in resumeRequests[1]!.body).toBe(false);
      expect("effort" in resumeRequests[1]!.body).toBe(false);
      expect(resumed).toBe(2);
      expect(closed).toBe(2);

      // kimi single-env row: direct resume
      const kimiBtn = rowOf("s-kimi").querySelector<HTMLButtonElement>('[data-history-resume="s-kimi"]')!;
      await act(async () => { kimiBtn.click(); });
      await flush();
      expect(resumeRequests.length).toBe(3);
      expect(resumeRequests[2]!.body).toEqual({ agent: "kimi", sessionId: "s-kimi", cwd: WS_CHILD.dir });
      expect(allUrls.some((u) => u.includes("/_panel/api/v1/profiles"))).toBe(false);
    } finally {
      globalThis.fetch = prevFetch;
    }
  });

  it("D-112: SessionRow menu disables switchProfile for pi/omp/opencode/copilot and keeps it enabled for claude", async () => {
    for (const [agent, enabled] of [
      ["pi", false],
      ["omp", false],
      ["opencode", false],
      ["copilot", false],
      ["claude", true],
    ] as const) {
      const pane = fakePane("t19g", WS_CHILD.dir, { agent, display_agent: agent, terminal_id: "t19g" });
      await page.render(
        createElement(SettingsProvider, {
          key: agent,
          children: createElement(SessionRow, {
            key: agent,
            pane,
            workspace: WS_CHILD,
            member: null,
            specialState: "none",
            selected: false,
            onSelect: () => {},
            onChanged: () => {},
          }),
        }),
      );
      await flush();
      const trigger = bodyEl().querySelector<HTMLButtonElement>(".ch-sb-menu-wrap .ch-sb-icon-btn")!;
      if (trigger.getAttribute("aria-expanded") !== "true") {
        await act(async () => { trigger.click(); });
        await flush();
      }
      const menu = bodyEl().querySelector<HTMLElement>('[data-session-menu="t19g"]')!;
      expect(menu).not.toBeNull();
      const switchBtn = [...menu.querySelectorAll<HTMLButtonElement>('[role="menuitem"]')]
        .find((b) => (b.textContent ?? "") === "Switch account");
      expect(switchBtn).toBeDefined();
      expect(switchBtn!.disabled).toBe(!enabled);
    }
  });

  it("C673: .ch-modal-list and all audited flex-column scroll lists disable flex-shrink and narrow .ch-history-row uses flex-wrap: nowrap", async () => {
    const { readFileSync } = await import("node:fs");
    const { join } = await import("node:path");
    const codinghubRoot = join(import.meta.dir, "..");
    const sidebarCss = readFileSync(join(codinghubRoot, "sidebar/sidebar.css"), "utf8");
    const authCss = readFileSync(join(codinghubRoot, "auth/auth.css"), "utf8");
    const schedulesCss = readFileSync(join(codinghubRoot, "schedules/schedules.css"), "utf8");
    const worktreesCss = readFileSync(join(codinghubRoot, "worktrees/worktrees.css"), "utf8");
    const apipoolCss = readFileSync(join(codinghubRoot, "settings/apipool/apipool.css"), "utf8");

    expect(sidebarCss).toContain(".ch-modal-list > *");
    expect(sidebarCss).toContain("flex-shrink: 0;");
    expect(sidebarCss).toContain("flex-wrap: nowrap;");
    expect(sidebarCss).toContain(".ch-icon-select-list > *");
    expect(sidebarCss).toContain(".ch-team-seats-list > *");
    expect(authCss).toContain(".ch-auth-sheet > *");
    expect(schedulesCss).toContain('[data-ch-schedules-dialog="1"] [data-sched-list="1"] > *');
    expect(worktreesCss).toContain('[data-ch-worktrees-dialog="1"] > *');
    expect(apipoolCss).toContain('.ch-modal-shell-dialog[data-apipool-dialog="import-preview"] > *');
  });

  it("C844: omits external seats section entirely when no plugins are enabled", async () => {
    descriptors.set("fetch", Object.getOwnPropertyDescriptor(globalThis, "fetch"));
    globalThis.fetch = (async (input: string | URL | Request) => {
      const url = typeof input === "string" ? input : input instanceof URL ? input.href : input.url;
      if (url.startsWith("/_init/api/plugins")) {
        return { ok: true, status: 200, json: async () => ({ plugins: [] }) };
      }
      return {
        ok: true,
        status: 200,
        json: async () => ({
          initialized: true,
          rosterHash: "hash-1",
          subcliClis: ["opencode"],
          members: [{ name: "leader", position: "leader", hcTerm: "t1" }],
          subcliConfig: {},
          subclis: [],
        }),
      };
    }) as unknown as typeof fetch;

    await page.render(
      createElement(SettingsProvider, {
        children: createElement(TeamConfigModal, {
          open: true,
          workspace: WS_CHILD,
          livePanes: [fakePane("t1", WS_CHILD.dir)],
          onClose: () => {},
          onSaved: () => {},
        }),
      }),
    );
    await flush();

    expect(bodyEl().querySelector('[data-external-plugins-section="1"]')).toBeNull();
    expect(bodyEl().textContent ?? "").not.toContain(en["team.external.title"]!);
  });

  it("C844: local architect seat toggle renders and saves as a regular local member", async () => {
    let savedPayload: Record<string, unknown> | null = null;
    descriptors.set("fetch", Object.getOwnPropertyDescriptor(globalThis, "fetch"));
    globalThis.fetch = (async (input: string | URL | Request, init?: RequestInit) => {
      const url = typeof input === "string" ? input : input instanceof URL ? input.href : input.url;
      if (url.startsWith("/_init/api/plugins")) {
        return { ok: true, status: 200, json: async () => ({ plugins: [] }) };
      }
      if (url.startsWith("/_init/api/save")) {
        savedPayload = JSON.parse(String(init?.body ?? "{}")) as Record<string, unknown>;
        return { ok: true, status: 200, json: async () => ({ ok: true, rosterHash: "hash-2" }) };
      }
      return {
        ok: true,
        status: 200,
        json: async () => ({
          initialized: true,
          rosterHash: "hash-1",
          subcliClis: ["opencode"],
          members: [{ name: "leader", position: "leader", hcTerm: "t1" }],
          subcliConfig: {},
          subclis: [],
        }),
      };
    }) as unknown as typeof fetch;

    await page.render(
      createElement(SettingsProvider, {
        children: createElement(TeamConfigModal, {
          open: true,
          workspace: WS_CHILD,
          livePanes: [fakePane("t1", WS_CHILD.dir), fakePane("t2", WS_CHILD.dir)],
          onClose: () => {},
          onSaved: () => {},
        }),
      }),
    );
    await flush();

    const toggle = bodyEl().querySelector<HTMLButtonElement>('[data-team-toggle-architect="1"]')!;
    expect(toggle).not.toBeNull();
    expect(toggle.textContent).toBe(en["team.addArchitect"]!);
    await act(async () => { toggle.click(); });
    await flush();

    const architectMeta = bodyEl().querySelector<HTMLElement>('[data-seat-meta="architect"]')!;
    expect(architectMeta).not.toBeNull();
    expect(architectMeta.querySelector('[data-seat-position="architect"]')?.textContent).toBe("[architect]");
    expect(bodyEl().querySelector<HTMLButtonElement>('[data-team-toggle-architect="1"]')?.textContent).toBe(
      en["team.removeArchitect"]!,
    );

    const saveBtn = [...bodyEl().querySelectorAll<HTMLButtonElement>("button")].find(
      (b) => b.textContent === "Save team",
    )!;
    await act(async () => { saveBtn.click(); });
    await flush();

    expect(savedPayload).not.toBeNull();
    const members = (savedPayload! as { members: Array<Record<string, unknown>> }).members;
    expect(members).toContainEqual(expect.objectContaining({ name: "architect", position: "architect" }));
    expect(members.some((m) => m.name === "leader" && m.position === "leader")).toBe(true);
  });

  it("C844: renders enabled mock plugin with initialState echo, dynamic seat rows, and submits externalPlugins without polluting local members", async () => {
    let savedPayload: Record<string, unknown> | null = null;
    const mockPlugin = {
      pluginName: "mock-ext",
      title: "Mock Extension",
      description: "Mock external seats extension",
      fields: [
        { key: "region", label: "Region", type: "text", default: "local", required: true },
        { key: "strict", label: "Strict", type: "checkbox", default: false },
      ],
      seats: [],
      seatColumns: [
        { key: "name", title: "Name", type: "string", required: true },
        { key: "position", title: "Position", type: "string", enum: ["architect", "supervisor"], default: "architect", required: true },
        { key: "engine", title: "Engine", type: "string", default: "claude-code" },
      ],
      initialState: {
        enabled: true,
        config: { region: "eu", strict: true },
        seats: [{ name: "advisor", position: "architect", engine: "claude-code" }],
      },
    };

    descriptors.set("fetch", Object.getOwnPropertyDescriptor(globalThis, "fetch"));
    globalThis.fetch = (async (input: string | URL | Request, init?: RequestInit) => {
      const url = typeof input === "string" ? input : input instanceof URL ? input.href : input.url;
      if (url.startsWith("/_init/api/plugins")) {
        return { ok: true, status: 200, json: async () => ({ plugins: [mockPlugin] }) };
      }
      if (url.startsWith("/_init/api/save")) {
        savedPayload = JSON.parse(String(init?.body ?? "{}")) as Record<string, unknown>;
        return { ok: true, status: 200, json: async () => ({ ok: true, rosterHash: "hash-2" }) };
      }
      return {
        ok: true,
        status: 200,
        json: async () => ({
          initialized: true,
          rosterHash: "hash-1",
          subcliClis: ["opencode"],
          members: [{ name: "leader", position: "leader", hcTerm: "t1" }],
          subcliConfig: {},
          subclis: [],
        }),
      };
    }) as unknown as typeof fetch;

    await page.render(
      createElement(SettingsProvider, {
        children: createElement(TeamConfigModal, {
          open: true,
          workspace: WS_CHILD,
          livePanes: [fakePane("t1", WS_CHILD.dir)],
          onClose: () => {},
          onSaved: () => {},
        }),
      }),
    );
    await flush();

    const card = bodyEl().querySelector<HTMLElement>('[data-external-plugin="mock-ext"]')!;
    expect(card).not.toBeNull();
    expect(bodyEl().textContent ?? "").toContain("Mock Extension");
    expect(bodyEl().textContent ?? "").toContain("Mock external seats extension");
    const pluginToggle = bodyEl().querySelector<HTMLInputElement>('[data-external-plugin-toggle="mock-ext"]')!;
    expect(pluginToggle.checked).toBe(true);

    // initialState.config echo
    const regionInput = bodyEl().querySelector<HTMLInputElement>('[data-external-field="mock-ext:region"]')!;
    expect(regionInput.value).toBe("eu");
    const strictInput = bodyEl().querySelector<HTMLInputElement>('[data-external-field="mock-ext:strict"]')!;
    expect(strictInput.checked).toBe(true);

    // initialState.seats echo in dynamic table
    expect(bodyEl().querySelectorAll('[data-external-seat-row]').length).toBe(1);
    expect(bodyEl().querySelector<HTMLInputElement>('[data-external-seat-cell="mock-ext:0:name"]')?.value).toBe("advisor");
    expect(bodyEl().querySelector<HTMLSelectElement>('[data-external-seat-cell="mock-ext:0:position"]')?.value).toBe("architect");
    expect(bodyEl().querySelector<HTMLInputElement>('[data-external-seat-cell="mock-ext:0:engine"]')?.value).toBe("claude-code");

    // Synced architect row is read-only and cannot be deleted independently
    expect(bodyEl().querySelector<HTMLElement>('[data-external-seat-row="0"]')?.getAttribute("data-external-seat-synced")).toBe("architect");
    expect(bodyEl().querySelector('[data-external-seat-remove="mock-ext:0"]')).toBeNull();

    // Add manual row (position locked to supervisor), edit, remove, then add again
    const addBtn = bodyEl().querySelector<HTMLButtonElement>('[data-external-seat-add="mock-ext"]')!;
    await act(async () => { addBtn.click(); });
    await flush();
    expect(bodyEl().querySelectorAll('[data-external-seat-row]').length).toBe(2);
    expect(bodyEl().querySelector<HTMLSelectElement>('[data-external-seat-cell="mock-ext:1:position"]')?.value).toBe("supervisor");
    expect(bodyEl().querySelector<HTMLInputElement>('[data-external-seat-cell="mock-ext:1:engine"]')?.value).toBe("claude-code");
    const removeSecond = bodyEl().querySelector<HTMLButtonElement>('[data-external-seat-remove="mock-ext:1"]')!;
    await act(async () => { removeSecond.click(); });
    await flush();
    expect(bodyEl().querySelectorAll('[data-external-seat-row]').length).toBe(1);
    expect(bodyEl().querySelector<HTMLInputElement>('[data-external-seat-cell="mock-ext:0:name"]')?.value).toBe("advisor");

    await act(async () => { addBtn.click(); });
    await flush();
    const newNameInput = bodyEl().querySelector<HTMLInputElement>('[data-external-seat-cell="mock-ext:1:name"]')!;
    await page.type(newNameInput, "reviewer");
    await flush();

    const saveBtn = [...bodyEl().querySelectorAll<HTMLButtonElement>("button")].find(
      (b) => b.textContent === "Save team",
    )!;
    await act(async () => { saveBtn.click(); });
    await flush();

    expect(savedPayload).not.toBeNull();
    const payload = savedPayload! as {
      members: Array<Record<string, unknown>>;
      externalPlugins?: Array<Record<string, unknown>>;
    };
    // local members stay pure local seats
    expect(payload.members.map((m) => m.name)).toEqual(["leader"]);
    expect(payload.members.some((m) => m.name === "advisor" || m.name === "reviewer")).toBe(false);
    expect(payload.externalPlugins).toEqual([
      {
        pluginName: "mock-ext",
        enabled: true,
        config: { region: "eu", strict: true },
        externalSeats: [
          { name: "advisor", position: "architect", engine: "claude-code" },
          { name: "reviewer", position: "supervisor", engine: "claude-code" },
        ],
      },
    ]);
  });

  it("C844: surfaces explicit hook error when save returns 502 / externalHookError", async () => {
    const mockPlugin = {
      pluginName: "mock-ext",
      title: "Mock Extension",
      description: "",
      fields: [{ key: "note", label: "Note", type: "text", default: "" }], // Stage 166 M5: 项目级字段使夹具插件可渲染（isRenderableExternalPlugin）
      seats: [],
      seatColumns: [],
      initialState: { enabled: true, config: {}, seats: [] },
    };
    descriptors.set("fetch", Object.getOwnPropertyDescriptor(globalThis, "fetch"));
    globalThis.fetch = (async (input: string | URL | Request) => {
      const url = typeof input === "string" ? input : input instanceof URL ? input.href : input.url;
      if (url.startsWith("/_init/api/plugins")) {
        return { ok: true, status: 200, json: async () => [mockPlugin] };
      }
      if (url.startsWith("/_init/api/save")) {
        return {
          ok: false,
          status: 502,
          json: async () => ({
            ok: false,
            error: "插件 mock-ext 初始化钩子失败：退出码 3；stderr: boom",
            externalHookError: { pluginName: "mock-ext", stderr: "boom" },
          }),
        };
      }
      return {
        ok: true,
        status: 200,
        json: async () => ({
          initialized: true,
          rosterHash: "hash-1",
          subcliClis: ["opencode"],
          members: [{ name: "leader", position: "leader", hcTerm: "t1" }],
          subcliConfig: {},
          subclis: [],
        }),
      };
    }) as unknown as typeof fetch;

    await page.render(
      createElement(SettingsProvider, {
        children: createElement(TeamConfigModal, {
          open: true,
          workspace: WS_CHILD,
          livePanes: [fakePane("t1", WS_CHILD.dir)],
          onClose: () => {},
          onSaved: () => {},
        }),
      }),
    );
    await flush();

    expect(bodyEl().querySelector<HTMLInputElement>('[data-external-plugin-toggle="mock-ext"]')?.checked).toBe(true);
    const saveBtn = [...bodyEl().querySelectorAll<HTMLButtonElement>("button")].find(
      (b) => b.textContent === "Save team",
    )!;
    await act(async () => { saveBtn.click(); });
    await flush();

    const alerts = [...bodyEl().querySelectorAll<HTMLElement>('[role="alert"]')];
    const text = alerts.map((el) => el.textContent ?? "").join("\n");
    expect(text).toContain("初始化钩子失败");
    expect(text).toContain("boom");
    expect(bodyEl().querySelector('[data-ch-modal="1"]')).not.toBeNull();
  });

  it("C847: fetchInitializerPlugins normalizes and preserves initialState.copyBlocks", async () => {
    const plugin = {
      pluginName: "mock-ext",
      title: "Mock Extension",
      fields: [],
      seats: [],
      seatColumns: [],
      initialState: {
        enabled: true,
        config: {},
        seats: [],
        copyBlocks: [
          {
            id: "  b1  ",
            group: "  Alpha  ",
            title: "  First  ",
            subtitle: "  Sub  ",
            badge: "  tag  ",
            content: "line1\nline2",
            path: "/etc/passwd",
            unknownField: "drop-me",
          },
          { id: "no-title", content: "ignored" },
          { title: "No id", content: "content-2" },
          { title: "No content" },
        ],
      },
    };
    const fetchImpl = (async () => ({
      ok: true,
      status: 200,
      json: async () => ({ plugins: [plugin] }),
    })) as unknown as typeof fetch;
    const result = await fetchInitializerPlugins("/tmp/demo", fetchImpl);
    expect(result.length).toBe(1);
    const blocks = result[0]!.initialState?.copyBlocks;
    expect(blocks).toEqual([
      {
        id: "b1",
        group: "Alpha",
        title: "First",
        subtitle: "Sub",
        badge: "tag",
        content: "line1\nline2",
      },
      { id: "block-2", title: "No id", content: "content-2" },
    ]);

    const emptyFetch = (async () => ({
      ok: true,
      status: 200,
      json: async () => ({
        plugins: [{ ...plugin, initialState: { enabled: true, config: {}, seats: [], copyBlocks: [] } }],
      }),
    })) as unknown as typeof fetch;
    const emptyResult = await fetchInitializerPlugins("/tmp/demo", emptyFetch);
    expect(emptyResult[0]!.initialState?.copyBlocks).toBeUndefined();
    expect("copyBlocks" in (emptyResult[0]!.initialState ?? {})).toBe(false);
  });

  it("C847: TeamConfigModal renders copyBlocks grouped by group order, previews content, and copies on click", async () => {
    const mockPlugin = {
      pluginName: "mock-ext",
      title: "Mock Extension",
      description: "",
      fields: [],
      seats: [],
      seatColumns: [],
      initialState: {
        enabled: true,
        config: {},
        seats: [],
        copyBlocks: [
          { id: "b1", group: "Alpha", title: "First", content: "one" },
          { id: "b2", group: "Beta", title: "Second", content: "two" },
          { id: "b3", group: "Alpha", title: "Third", subtitle: "Sub three", badge: "tag", content: "three" },
          { id: "b4", title: "Ungrouped", content: "four" },
        ],
      },
    };
    descriptors.set("fetch", Object.getOwnPropertyDescriptor(globalThis, "fetch"));
    globalThis.fetch = (async (input: string | URL | Request) => {
      const url = typeof input === "string" ? input : input instanceof URL ? input.href : input.url;
      if (url.startsWith("/_init/api/plugins")) {
        return { ok: true, status: 200, json: async () => ({ plugins: [mockPlugin] }) };
      }
      return {
        ok: true,
        status: 200,
        json: async () => ({
          initialized: true,
          rosterHash: "hash-1",
          subcliClis: ["opencode"],
          members: [{ name: "leader", position: "leader", hcTerm: "t1" }],
          subcliConfig: {},
          subclis: [],
        }),
      };
    }) as unknown as typeof fetch;

    const copiedTexts: string[] = [];
    const prevClip = Object.getOwnPropertyDescriptor(page.window.navigator, "clipboard");
    Object.defineProperty(page.window.navigator, "clipboard", {
      configurable: true,
      value: { writeText: async (text: string) => { copiedTexts.push(text); } },
    });
    try {
      await page.render(
        createElement(SettingsProvider, {
          children: createElement(TeamConfigModal, {
            open: true,
            workspace: WS_CHILD,
            livePanes: [fakePane("t1", WS_CHILD.dir)],
            onClose: () => {},
            onSaved: () => {},
          }),
        }),
      );
      await flush();

      const section = bodyEl().querySelector<HTMLElement>('[data-external-copy-blocks="mock-ext"]');
      expect(section).not.toBeNull();
      const groupTitles = [...section!.querySelectorAll<HTMLElement>(".ch-external-copy-group-title")]
        .map((el) => el.textContent);
      expect(groupTitles).toEqual(["Alpha", "Beta"]);
      const order = [...section!.querySelectorAll<HTMLElement>("[data-external-copy-block]")]
        .map((el) => el.getAttribute("data-external-copy-block"));
      expect(order).toEqual(["mock-ext:b1", "mock-ext:b3", "mock-ext:b2", "mock-ext:b4"]);
      expect(section!.textContent).toContain("tag");
      expect(section!.textContent).toContain("Sub three");
      const preview = section!.querySelector<HTMLElement>('[data-external-copy-block="mock-ext:b1"] pre');
      expect(preview?.textContent).toBe("one");

      const copyBtn = section!.querySelector<HTMLButtonElement>('[data-external-copy-btn="mock-ext:b1"]')!;
      expect(copyBtn.textContent).toBe(en["team.external.copyAction"]!);
      await act(async () => { copyBtn.click(); });
      await flush();
      expect(copiedTexts).toEqual(["one"]);
      expect(copyBtn.textContent).toBe(en["team.external.copiedAction"]!);
    } finally {
      if (prevClip) Object.defineProperty(page.window.navigator, "clipboard", prevClip);
      else Reflect.deleteProperty(page.window.navigator, "clipboard");
    }
  });

  it("C847: TeamConfigModal omits the copy blocks section when copyBlocks is empty or absent", async () => {
    const plugins = [
      {
        pluginName: "absent-ext",
        title: "Absent",
        description: "",
        fields: [],
        seats: [],
        seatColumns: [],
        initialState: { enabled: true, config: {}, seats: [] },
      },
      {
        pluginName: "empty-ext",
        title: "Empty",
        description: "",
        fields: [],
        seats: [],
        seatColumns: [],
        initialState: { enabled: true, config: {}, seats: [], copyBlocks: [] },
      },
    ];
    descriptors.set("fetch", Object.getOwnPropertyDescriptor(globalThis, "fetch"));
    globalThis.fetch = (async (input: string | URL | Request) => {
      const url = typeof input === "string" ? input : input instanceof URL ? input.href : input.url;
      if (url.startsWith("/_init/api/plugins")) {
        return { ok: true, status: 200, json: async () => ({ plugins }) };
      }
      return {
        ok: true,
        status: 200,
        json: async () => ({
          initialized: true,
          rosterHash: "hash-1",
          subcliClis: ["opencode"],
          members: [{ name: "leader", position: "leader", hcTerm: "t1" }],
          subcliConfig: {},
          subclis: [],
        }),
      };
    }) as unknown as typeof fetch;

    await page.render(
      createElement(SettingsProvider, {
        children: createElement(TeamConfigModal, {
          open: true,
          workspace: WS_CHILD,
          livePanes: [fakePane("t1", WS_CHILD.dir)],
          onClose: () => {},
          onSaved: () => {},
        }),
      }),
    );
    await flush();

    expect(bodyEl().querySelector('[data-external-copy-blocks]')).toBeNull();
  });

  it("I-362: fetchInitializerPlugins normalizes and preserves prerequisites with dirty-field filtering and fallback", async () => {
    const many = Array.from({ length: 14 }, (_, i) => ` dep-${i} `);
    const plugin = {
      pluginName: "mock-ext",
      title: "Mock Extension",
      fields: [],
      seats: [],
      seatColumns: [],
      initialState: {
        enabled: false,
        config: {},
        seats: [],
        prerequisites: {
          ready: false,
          missing: [" docker ", "", "   ", 42, "x".repeat(300), ...many],
          guide: "  install docker first  ",
          secretPath: "/etc/passwd",
          extra: "drop-me",
        },
      },
    };
    const fetchImpl = (async () => ({
      ok: true,
      status: 200,
      json: async () => ({ plugins: [plugin] }),
    })) as unknown as typeof fetch;
    const result = await fetchInitializerPlugins("/tmp/demo", fetchImpl);
    expect(result.length).toBe(1);
    expect(result[0]!.initialState?.prerequisites).toEqual({
      ready: false,
      missing: ["docker", "x".repeat(240), ...Array.from({ length: 10 }, (_, i) => `dep-${i}`)],
      guide: "install docker first",
    });

    const fallbackFetch = (async () => ({
      ok: true,
      status: 200,
      json: async () => ({
        plugins: [
          { ...plugin, initialState: { enabled: false, config: {}, seats: [] } },
          { ...plugin, initialState: { enabled: false, config: {}, seats: [], prerequisites: "bad" } },
          { ...plugin, initialState: { enabled: false, config: {}, seats: [], prerequisites: { ready: "yes", missing: "nope" } } },
        ],
      }),
    })) as unknown as typeof fetch;
    const fallbackResult = await fetchInitializerPlugins("/tmp/demo", fallbackFetch);
    expect(fallbackResult.length).toBe(3);
    for (const item of fallbackResult) {
      expect(item.initialState?.prerequisites).toEqual({ ready: true, missing: [] });
    }
  });

  it("I-362: TeamConfigModal blocks enabling a plugin whose prerequisites are not ready and shows missing + guide", async () => {
    const mockPlugin = {
      pluginName: "blocked-ext",
      title: "Blocked Extension",
      description: "",
      fields: [{ key: "note", label: "Note", type: "text", default: "" }], // Stage 166 M5: 项目级字段使夹具插件可渲染（isRenderableExternalPlugin）
      seats: [],
      seatColumns: [],
      initialState: {
        enabled: false,
        config: {},
        seats: [],
        prerequisites: {
          ready: false,
          missing: ["missing-bin", "python3"],
          guide: "Install missing-bin and python3, then reload.",
        },
      },
    };
    descriptors.set("fetch", Object.getOwnPropertyDescriptor(globalThis, "fetch"));
    globalThis.fetch = (async (input: string | URL | Request) => {
      const url = typeof input === "string" ? input : input instanceof URL ? input.href : input.url;
      if (url.startsWith("/_init/api/plugins")) {
        return { ok: true, status: 200, json: async () => ({ plugins: [mockPlugin] }) };
      }
      return {
        ok: true,
        status: 200,
        json: async () => ({
          initialized: true,
          rosterHash: "hash-1",
          subcliClis: ["opencode"],
          members: [{ name: "leader", position: "leader", hcTerm: "t1" }],
          subcliConfig: {},
          subclis: [],
        }),
      };
    }) as unknown as typeof fetch;

    await page.render(
      createElement(SettingsProvider, {
        children: createElement(TeamConfigModal, {
          open: true,
          workspace: WS_CHILD,
          livePanes: [fakePane("t1", WS_CHILD.dir)],
          onClose: () => {},
          onSaved: () => {},
        }),
      }),
    );
    await flush();

    const toggle = bodyEl().querySelector<HTMLInputElement>('[data-external-plugin-toggle="blocked-ext"]')!;
    expect(toggle.checked).toBe(false);
    await act(async () => { toggle.click(); });
    await flush();

    expect(toggle.checked).toBe(false);
    const alert = bodyEl().querySelector<HTMLElement>('[data-external-prereq-alert="blocked-ext"]');
    expect(alert).not.toBeNull();
    expect(alert!.textContent).toContain("missing-bin");
    expect(alert!.textContent).toContain("python3");
    expect(alert!.textContent).toContain("Install missing-bin and python3, then reload.");
  });

  it("I-362: TeamConfigModal enables normally when prerequisites are ready", async () => {
    const mockPlugin = {
      pluginName: "ready-ext",
      title: "Ready Extension",
      description: "",
      fields: [{ key: "note", label: "Note", type: "text", default: "" }], // Stage 166 M5: 项目级字段使夹具插件可渲染（isRenderableExternalPlugin）
      seats: [],
      seatColumns: [],
      initialState: {
        enabled: false,
        config: {},
        seats: [],
        prerequisites: { ready: true, missing: [] },
      },
    };
    descriptors.set("fetch", Object.getOwnPropertyDescriptor(globalThis, "fetch"));
    globalThis.fetch = (async (input: string | URL | Request) => {
      const url = typeof input === "string" ? input : input instanceof URL ? input.href : input.url;
      if (url.startsWith("/_init/api/plugins")) {
        return { ok: true, status: 200, json: async () => ({ plugins: [mockPlugin] }) };
      }
      return {
        ok: true,
        status: 200,
        json: async () => ({
          initialized: true,
          rosterHash: "hash-1",
          subcliClis: ["opencode"],
          members: [{ name: "leader", position: "leader", hcTerm: "t1" }],
          subcliConfig: {},
          subclis: [],
        }),
      };
    }) as unknown as typeof fetch;

    await page.render(
      createElement(SettingsProvider, {
        children: createElement(TeamConfigModal, {
          open: true,
          workspace: WS_CHILD,
          livePanes: [fakePane("t1", WS_CHILD.dir)],
          onClose: () => {},
          onSaved: () => {},
        }),
      }),
    );
    await flush();

    const toggle = bodyEl().querySelector<HTMLInputElement>('[data-external-plugin-toggle="ready-ext"]')!;
    expect(toggle.checked).toBe(false);
    await act(async () => { toggle.click(); });
    await flush();
    expect(toggle.checked).toBe(true);
    expect(bodyEl().querySelector('[data-external-prereq-alert="ready-ext"]')).toBeNull();
  });

  it("I-358: switch-agent rotate default confirm sends only minimal payload and never silently sends model/effort/profile", async () => {
    const { triggerPayloads } = installRotateFetchMock();
    await renderRotateMemberRow();
    await openRowMenu();
    await clickRowMenuItem("Rotate (switch agent)");
    await flush();

    const modelSelect = bodyEl().querySelector<HTMLSelectElement>('[data-rotate-model="1"]')!;
    const effortSelect = bodyEl().querySelector<HTMLSelectElement>('[data-rotate-effort="1"]')!;
    const profileSelect = bodyEl().querySelector<HTMLSelectElement>('[data-rotate-profile="1"]')!;
    expect(modelSelect.value).toBe("");
    expect(effortSelect.value).toBe("");
    expect(profileSelect.value).toBe("");
    // C932：claude 环境下拉 = 固定「API 专用环境」一项（本夹具未挂载→禁用哨兵值）+
    // 非 API 订阅副本（prof-claude-1/2）；面板中的 api_key 卡不再逐张列出，宿主默认仍剔除
    expect([...profileSelect.options].map((o) => o.value)).toEqual(["", "native", "__api_env_unmounted__", "prof-claude-1", "prof-claude-2"]);
    expect([...modelSelect.options].map((o) => o.value)).toEqual(["", "claude-sonnet-4", "claude opus (max)"]);
    expect([...effortSelect.options].map((o) => o.value)).toEqual(["", "low", "high"]);

    await act(async () => { bodyEl().querySelector<HTMLButtonElement>('[data-rotate-confirm="1"]')!.click(); });
    await flush();

    expect(triggerPayloads.length).toBe(1);
    expect(triggerPayloads[0]).toEqual({
      dir: WS_CHILD.dir,
      role: "leader",
      mode: "auto",
      targetEngine: "claude",
    });
    expect(Object.keys(triggerPayloads[0]!).sort()).toEqual(["dir", "mode", "role", "targetEngine"]);
  });

  it("switch-agent rotate passes chosen model/effort/profile and resets + refetches when engine changes", async () => {
    const { triggerPayloads, profileRequests } = installRotateFetchMock();
    await renderRotateMemberRow();
    await openRowMenu();
    await clickRowMenuItem("Rotate (switch agent)");
    await flush();

    await setSelectValue(bodyEl().querySelector<HTMLSelectElement>('[data-rotate-model="1"]')!, "claude opus (max)");
    await setSelectValue(bodyEl().querySelector<HTMLSelectElement>('[data-rotate-effort="1"]')!, "high");
    await setSelectValue(bodyEl().querySelector<HTMLSelectElement>('[data-rotate-profile="1"]')!, "prof-claude-1");

    await act(async () => { bodyEl().querySelector<HTMLButtonElement>('[data-rotate-confirm="1"]')!.click(); });
    await flush();

    expect(triggerPayloads.length).toBe(1);
    expect(triggerPayloads[0]).toEqual({
      dir: WS_CHILD.dir,
      role: "leader",
      mode: "auto",
      targetEngine: "claude",
      targetModel: "claude opus (max)",
      targetEffort: "high",
      targetProfile: "prof-claude-1",
    });

    // Reopen and switch engine: model/effort/profile reset, profiles refetched for the new engine,
    // and the effort select disappears for an engine with no efforts.
    await openRowMenu();
    await clickRowMenuItem("Rotate (switch agent)");
    await flush();
    await setSelectValue(bodyEl().querySelector<HTMLSelectElement>('[data-rotate-model="1"]')!, "claude-sonnet-4");
    await setSelectValue(bodyEl().querySelector<HTMLSelectElement>('[data-rotate-effort="1"]')!, "low");
    await setSelectValue(bodyEl().querySelector<HTMLSelectElement>('[data-rotate-profile="1"]')!, "prof-claude-2");

    await setSelectValue(bodyEl().querySelector<HTMLSelectElement>('[data-rotate-engine="1"]')!, "codex");
    await flush();

    const modelAfter = bodyEl().querySelector<HTMLSelectElement>('[data-rotate-model="1"]')!;
    const profileAfter = bodyEl().querySelector<HTMLSelectElement>('[data-rotate-profile="1"]')!;
    expect(modelAfter.value).toBe("");
    expect(profileAfter.value).toBe("");
    expect(bodyEl().querySelector('[data-rotate-effort="1"]')).toBeNull();
    expect([...modelAfter.options].map((o) => o.value)).toEqual(["", "gpt-5"]);
    // C932：codex 同理为固定 API 项（未挂载哨兵）+ 订阅副本
    expect([...profileAfter.options].map((o) => o.value)).toEqual(["", "native", "__api_env_unmounted__", "prof-codex-1"]);
    expect(profileRequests.some((url) => url.includes("agent=codex"))).toBe(true);

    await setSelectValue(modelAfter, "gpt-5");
    await setSelectValue(profileAfter, "native");
    await act(async () => { bodyEl().querySelector<HTMLButtonElement>('[data-rotate-confirm="1"]')!.click(); });
    await flush();

    expect(triggerPayloads.length).toBe(2);
    expect(triggerPayloads[1]).toEqual({
      dir: WS_CHILD.dir,
      role: "leader",
      mode: "auto",
      targetEngine: "codex",
      targetModel: "gpt-5",
      targetProfile: "native",
    });
    expect("targetEffort" in triggerPayloads[1]!).toBe(false);
  });

  it("force rotate opens confirm modal and default confirm sends minimal force payload", async () => {
    const { triggerPayloads } = installRotateFetchMock();
    await renderRotateMemberRow();
    await openRowMenu();
    await clickRowMenuItem("Force rotate");
    await flush();

    expect(bodyEl().querySelector('[data-rotate-modal="force_rotate"]')).not.toBeNull();
    const engineSelect = bodyEl().querySelector<HTMLSelectElement>('[data-rotate-engine="1"]')!;
    expect(engineSelect.value).toBe("");
    expect([...engineSelect.options].map((o) => o.value)).toEqual(["", "claude", "codex"]);
    const profileSelect = bodyEl().querySelector<HTMLSelectElement>('[data-rotate-profile="1"]')!;
    expect(profileSelect.options[0]!.value).toBe("");
    expect(profileSelect.options[0]!.textContent).toBe(en["session.rotate.keepCurrentProfile"]!);

    await act(async () => { bodyEl().querySelector<HTMLButtonElement>('[data-rotate-confirm="1"]')!.click(); });
    await flush();

    expect(triggerPayloads.length).toBe(1);
    expect(triggerPayloads[0]).toEqual({
      dir: WS_CHILD.dir,
      role: "leader",
      mode: "force",
    });
    expect(Object.keys(triggerPayloads[0]!).sort()).toEqual(["dir", "mode", "role"]);
  });

  it("force rotate full options transmit engine/profile/model/effort/skipWait exactly", async () => {
    const { triggerPayloads } = installRotateFetchMock();
    await renderRotateMemberRow();
    await openRowMenu();
    await clickRowMenuItem("Force rotate");
    await flush();

    await setSelectValue(bodyEl().querySelector<HTMLSelectElement>('[data-rotate-engine="1"]')!, "claude");
    await setSelectValue(bodyEl().querySelector<HTMLSelectElement>('[data-rotate-profile="1"]')!, "prof-claude-1");
    await setSelectValue(bodyEl().querySelector<HTMLSelectElement>('[data-rotate-model="1"]')!, "claude opus (max)");
    await setSelectValue(bodyEl().querySelector<HTMLSelectElement>('[data-rotate-effort="1"]')!, "high");
    const skip = bodyEl().querySelector<HTMLInputElement>('[data-rotate-skip-wait="1"]')!;
    await act(async () => { skip.click(); });
    await flush();
    expect(skip.checked).toBe(true);

    await act(async () => { bodyEl().querySelector<HTMLButtonElement>('[data-rotate-confirm="1"]')!.click(); });
    await flush();

    expect(triggerPayloads.length).toBe(1);
    expect(triggerPayloads[0]).toEqual({
      dir: WS_CHILD.dir,
      role: "leader",
      mode: "force",
      targetEngine: "claude",
      targetProfile: "prof-claude-1",
      targetModel: "claude opus (max)",
      targetEffort: "high",
      skipWait: true,
    });
  });

  it("I-360: switch-agent rotate handles real object-model schema, renders labels, defaults effort, and transmits model id", async () => {
    const { triggerPayloads } = installRealSchemaRotateFetchMock();
    await renderRotateMemberRow();
    await openRowMenu();
    await clickRowMenuItem("Rotate (switch agent)");
    await flush();

    expect(bodyEl().querySelector('[data-rotate-modal="switch_agent"]')).not.toBeNull();
    const engineSelect = bodyEl().querySelector<HTMLSelectElement>('[data-rotate-engine="1"]')!;
    expect([...engineSelect.options].map((o) => o.value)).toEqual(["agy", "claude"]);

    let modelSelect = bodyEl().querySelector<HTMLSelectElement>('[data-rotate-model="1"]')!;
    expect([...modelSelect.options].map((o) => o.value)).toEqual([
      "",
      "gemini-4-neon",
      "claude-sonnet-4-6",
      "fast-no-effort",
    ]);
    const geminiOption = [...modelSelect.options].find((o) => o.value === "gemini-4-neon")!;
    expect(geminiOption.textContent).toBe("Gemini 4 Neon");
    expect([...modelSelect.options].some((o) => (o.textContent ?? "").includes("Missing Id"))).toBe(false);
    expect([...modelSelect.options].some((o) => (o.textContent ?? "").includes("[object"))).toBe(false);

    // 未选模型时按 defaultModel（gemini-4-neon）展示思考等级
    let effortSelect = bodyEl().querySelector<HTMLSelectElement>('[data-rotate-effort="1"]')!;
    expect(effortSelect).not.toBeNull();
    expect([...effortSelect.options].map((o) => o.value)).toEqual(["", "low", "medium", "high", "xhigh"]);

    // 已选 xhigh 切到仅支持 low/high 的模型：等级联动，effort 自动重置为 ""
    await setSelectValue(effortSelect, "xhigh");
    await setSelectValue(modelSelect, "claude-sonnet-4-6");
    effortSelect = bodyEl().querySelector<HTMLSelectElement>('[data-rotate-effort="1"]')!;
    expect(effortSelect).not.toBeNull();
    expect(effortSelect.value).toBe("");
    expect([...effortSelect.options].map((o) => o.value)).toEqual(["", "low", "high"]);

    // 切到无 efforts 模型：不渲染思考等级；切回 gemini 后 effort 仍为 ""
    await setSelectValue(effortSelect, "high");
    await setSelectValue(modelSelect, "fast-no-effort");
    expect(bodyEl().querySelector('[data-rotate-effort="1"]')).toBeNull();
    await setSelectValue(modelSelect, "gemini-4-neon");
    effortSelect = bodyEl().querySelector<HTMLSelectElement>('[data-rotate-effort="1"]')!;
    expect(effortSelect).not.toBeNull();
    expect(effortSelect.value).toBe("");
    expect([...effortSelect.options].map((o) => o.value)).toEqual(["", "low", "medium", "high", "xhigh"]);

    await setSelectValue(effortSelect, "xhigh");
    await act(async () => { bodyEl().querySelector<HTMLButtonElement>('[data-rotate-confirm="1"]')!.click(); });
    await flush();
    expect(triggerPayloads.length).toBe(1);
    expect(triggerPayloads[0]).toEqual({
      dir: WS_CHILD.dir,
      role: "leader",
      mode: "auto",
      targetEngine: "agy",
      targetModel: "gemini-4-neon",
      targetEffort: "xhigh",
    });
  });

  it("I-360: force rotate handles real object-model schema, ignores dirty entries, and links effort on model change", async () => {
    const { triggerPayloads } = installRealSchemaRotateFetchMock();
    await renderRotateMemberRow();
    await openRowMenu();
    await clickRowMenuItem("Force rotate");
    await flush();

    expect(bodyEl().querySelector('[data-rotate-modal="force_rotate"]')).not.toBeNull();
    // 未选引擎时回落当前 pane 引擎 claude：模型下拉展示 label
    let modelSelect = bodyEl().querySelector<HTMLSelectElement>('[data-rotate-model="1"]')!;
    expect([...modelSelect.options].map((o) => o.value)).toEqual(["", "claude-opus-4"]);
    expect(modelSelect.options[1]!.textContent).toBe("Claude Opus 4");
    expect(modelSelect.options[0]!.textContent).toBe(en["session.rotate.defaultOption"]!);
    let effortSelect = bodyEl().querySelector<HTMLSelectElement>('[data-rotate-effort="1"]')!;
    expect([...effortSelect.options].map((o) => o.value)).toEqual(["", "low", "high"]);

    await setSelectValue(bodyEl().querySelector<HTMLSelectElement>('[data-rotate-engine="1"]')!, "agy");
    await flush();
    modelSelect = bodyEl().querySelector<HTMLSelectElement>('[data-rotate-model="1"]')!;
    expect([...modelSelect.options].map((o) => o.value)).toEqual([
      "",
      "gemini-4-neon",
      "claude-sonnet-4-6",
      "fast-no-effort",
    ]);
    effortSelect = bodyEl().querySelector<HTMLSelectElement>('[data-rotate-effort="1"]')!;
    expect([...effortSelect.options].map((o) => o.value)).toEqual(["", "low", "medium", "high", "xhigh"]);

    await setSelectValue(effortSelect, "xhigh");
    await setSelectValue(modelSelect, "gemini-4-neon");
    effortSelect = bodyEl().querySelector<HTMLSelectElement>('[data-rotate-effort="1"]')!;
    expect(effortSelect.value).toBe("xhigh");

    await setSelectValue(modelSelect, "claude-sonnet-4-6");
    effortSelect = bodyEl().querySelector<HTMLSelectElement>('[data-rotate-effort="1"]')!;
    expect(effortSelect.value).toBe("");
    expect([...effortSelect.options].map((o) => o.value)).toEqual(["", "low", "high"]);

    await setSelectValue(effortSelect, "high");
    await act(async () => { bodyEl().querySelector<HTMLButtonElement>('[data-rotate-confirm="1"]')!.click(); });
    await flush();
    expect(triggerPayloads.length).toBe(1);
    expect(triggerPayloads[0]).toMatchObject({
      dir: WS_CHILD.dir,
      role: "leader",
      mode: "force",
      targetEngine: "agy",
      targetModel: "claude-sonnet-4-6",
      targetEffort: "high",
    });
  });

  it("plugin chat feeds: empty GET response renders no sidebar seat row DOM", async () => {
    const fetchUrls: string[] = [];
    descriptors.set("fetch", Object.getOwnPropertyDescriptor(globalThis, "fetch"));
    globalThis.fetch = (async (input: string | URL | Request) => {
      const url = typeof input === "string" ? input : input instanceof URL ? input.href : input.url;
      fetchUrls.push(url);
      if (url.startsWith("/_portal/api/plugins/chat-feeds")) {
        return { ok: true, status: 200, json: async () => ({ feeds: [] }) };
      }
      return { ok: true, status: 200, json: async () => ({ workspaces: [WS_CHILD] }) };
    }) as unknown as typeof fetch;
    const mockActions = new Proxy({}, { get: () => () => {} }) as AppActions;

    await page.render(
      createElement(SettingsProvider, {
        children: createElement(CodingHubSidebar, {
          machines: [],
          selectedMachineId: "local",
          selectedPaneId: null,
          actions: mockActions,
          onSelect: () => {},
        }),
      }),
    );
    await flush();
    await flush();

    expect(fetchUrls.some((url) => url.startsWith("/_portal/api/plugins/chat-feeds"))).toBe(true);
    expect(bodyEl().querySelectorAll("[data-plugin-seat-row]").length).toBe(0);
  });

  it("I-401: sidebar close kills then DELETEs the instance and removes the row immediately", async () => {
    const calls: Array<[string, string]> = [];
    let changedCount = 0;
    descriptors.set("fetch", Object.getOwnPropertyDescriptor(globalThis, "fetch"));
    globalThis.fetch = (async (input: string | URL | Request, init?: RequestInit) => {
      const url = typeof input === "string" ? input : input instanceof URL ? input.href : input.url;
      calls.push([init?.method ?? "GET", url]);
      return { ok: true, status: 200, json: async () => ({ ok: true, deleted: true }) };
    }) as unknown as typeof fetch;

    await page.render(
      createElement(SettingsProvider, {
        children: createElement(SessionRow, {
          pane: fakePane("p-other", WS_ROOT.dir),
          workspace: WS_ROOT,
          member: null,
          specialState: "none",
          selected: false,
          onSelect: () => {},
          onChanged: () => { changedCount += 1; },
        }),
      }),
    );
    await flush();
    expect(bodyEl().querySelector('[data-session-row="p-other"]')).not.toBeNull();

    const menuTrigger = bodyEl().querySelector<HTMLButtonElement>('button[aria-expanded="false"]')!;
    await act(async () => { menuTrigger.click(); });
    await flush();
    const items = [...bodyEl().querySelectorAll<HTMLButtonElement>('[role="menuitem"]')];
    const closeItem = items.find((b) => (b.textContent ?? "") === "Close session");
    expect(closeItem).toBeDefined();
    expect(closeItem!.disabled).toBe(false);
    await act(async () => { closeItem!.click(); });
    await flush();
    await flush();

    const instanceCalls = calls.filter(([, url]) => url.startsWith("/_panel/api/v1/instances/"));
    expect(instanceCalls).toEqual([
      ["POST", "/_panel/api/v1/instances/p-other/kill"],
      ["DELETE", "/_panel/api/v1/instances/p-other?cleanupDir=false"],
    ]);
    // 行立即消失（不等刷新），且 onChanged 已通知父级
    expect(bodyEl().querySelector('[data-session-row="p-other"]')).toBeNull();
    expect(changedCount).toBe(1);
  });

  it("I-402: plugin seats stay under their own project when another project's pane is selected", async () => {
    const fetchUrls: string[] = [];
    const pluginFeed = {
      name: "ext-plugin",
      title: "Plugin",
      ready: true,
      connected: true,
      hint: "",
      seats: [
        {
          id: "ext-supervisor",
          label: "ext-supervisor",
          status: "online" as const,
          capabilities: { canSend: true, canLoadOlder: true },
        },
        {
          id: "ext-architect",
          label: "ext-architect",
          status: "online" as const,
          capabilities: { canSend: true, canLoadOlder: true },
        },
      ],
    };
    descriptors.set("fetch", Object.getOwnPropertyDescriptor(globalThis, "fetch"));
    globalThis.fetch = (async (input: string | URL | Request) => {
      const url = typeof input === "string" ? input : input instanceof URL ? input.href : input.url;
      fetchUrls.push(url);
      if (url.startsWith("/_portal/api/plugins/chat-feeds")) {
        const dir = new URL(url, "https://codinghub.example/").searchParams.get("dir");
        return { ok: true, status: 200, json: async () => (dir === WS_CHILD.dir ? { feeds: [pluginFeed] } : { feeds: [] }) };
      }
      return { ok: true, status: 200, json: async () => ({ workspaces: [WS_CHILD, WS_ROOT] }) };
    }) as unknown as typeof fetch;
    const mockActions = new Proxy({}, { get: () => () => {} }) as AppActions;

    // 选中 Root 项目(ws-root)的会话——codinghub 项目(ws-child)下的插件席位仍须显示在 ws-child 分区
    const mockMachine = {
      id: "local",
      kind: "local",
      name: "Local",
      enabled: true,
      state: "connected",
      snapshot: {
        panes: [
          fakePane("p-leader", WS_CHILD.dir, { agent: "claude", display_agent: "claude" }),
          fakePane("p-other", WS_ROOT.dir, { agent: null, display_agent: null }),
        ],
        workspaces: [],
        tabs: [],
      },
    } as unknown as Machine;

    await page.render(
      createElement(SettingsProvider, {
        children: createElement(CodingHubSidebar, {
          machines: [mockMachine],
          selectedMachineId: "local",
          selectedPaneId: "p-other",
          actions: mockActions,
          onSelect: () => {},
        }),
      }),
    );
    await flush();
    await flush();

    // 两个项目各拉了一次 feeds（按各自 dir）
    expect(fetchUrls.some((url) => url.startsWith("/_portal/api/plugins/chat-feeds") && url.includes(`dir=${encodeURIComponent(WS_CHILD.dir)}`))).toBe(true);
    expect(fetchUrls.some((url) => url.startsWith("/_portal/api/plugins/chat-feeds") && url.includes(`dir=${encodeURIComponent(WS_ROOT.dir)}`))).toBe(true);
    // 插件两席位行挂在 ws-child 分区内
    const childRows = bodyEl().querySelectorAll('[data-workspace-row="ws-child"] [data-plugin-seat-row]');
    expect(childRows.length).toBe(2);
    expect(bodyEl().textContent ?? "").toContain("ext-supervisor");
    expect(bodyEl().textContent ?? "").toContain("ext-architect");
  });

  it("TeamConfigModal can enable and save an external plugin without an architect seat", async () => {
    let savedPayload: Record<string, unknown> | null = null;
    const mockPlugin = {
      pluginName: "solo-ext",
      title: "Solo Extension",
      description: "Seats without an architect",
      fields: [{ key: "mode", label: "Mode", type: "text", default: "auto" }],
      seats: [],
      seatColumns: [],
    };
    descriptors.set("fetch", Object.getOwnPropertyDescriptor(globalThis, "fetch"));
    globalThis.fetch = (async (input: string | URL | Request, init?: RequestInit) => {
      const url = typeof input === "string" ? input : input instanceof URL ? input.href : input.url;
      if (url.startsWith("/_init/api/plugins")) {
        return { ok: true, status: 200, json: async () => ({ plugins: [mockPlugin] }) };
      }
      if (url.startsWith("/_init/api/save")) {
        savedPayload = JSON.parse(String(init?.body ?? "{}")) as Record<string, unknown>;
        return { ok: true, status: 200, json: async () => ({ ok: true, rosterHash: "hash-2" }) };
      }
      return {
        ok: true,
        status: 200,
        json: async () => ({
          initialized: true,
          rosterHash: "hash-1",
          subcliClis: ["opencode"],
          members: [{ name: "leader", position: "leader", hcTerm: "t1" }],
          subcliConfig: {},
          subclis: [],
        }),
      };
    }) as unknown as typeof fetch;

    await page.render(
      createElement(SettingsProvider, {
        children: createElement(TeamConfigModal, {
          open: true,
          workspace: WS_CHILD,
          livePanes: [fakePane("t1", WS_CHILD.dir)],
          onClose: () => {},
          onSaved: () => {},
        }),
      }),
    );
    await flush();

    expect(bodyEl().querySelector('[data-seat-meta="architect"]')).toBeNull();
    expect(bodyEl().querySelector('[data-external-plugins-section="1"]')).not.toBeNull();
    const toggle = bodyEl().querySelector<HTMLInputElement>('[data-external-plugin-toggle="solo-ext"]')!;
    expect(toggle).not.toBeNull();
    expect(toggle.checked).toBe(false);
    await act(async () => { toggle.click(); });
    await flush();
    expect(toggle.checked).toBe(true);

    const saveBtn = [...bodyEl().querySelectorAll<HTMLButtonElement>("button")].find(
      (button) => button.textContent === en["team.action.save"]!,
    )!;
    expect(saveBtn).not.toBeUndefined();
    await act(async () => { saveBtn.click(); });
    await flush();

    expect(savedPayload).not.toBeNull();
    const payload = savedPayload! as {
      members: Array<Record<string, unknown>>;
      externalPlugins?: Array<Record<string, unknown>>;
    };
    expect(payload.members.some((member) => member.position === "architect")).toBe(false);
    expect(payload.members.map((member) => member.name)).toEqual(["leader"]);
    expect(payload.externalPlugins).toEqual([
      { pluginName: "solo-ext", enabled: true, config: { mode: "auto" }, externalSeats: [] },
    ]);
  });

  it("sidebar plugin seat rows render 15x15 SVG icons with distinct id/url prefixes", async () => {
    const repeatedIcon = '<svg viewBox="0 0 16 16"><defs><linearGradient id="g1"><stop offset="0" stop-color="#fff"/></linearGradient></defs><rect width="16" height="16" fill="url(#g1)"/><use href="#g1"/></svg>';
    const mockFeed = {
      name: "icon-feed",
      title: "Icon Feed",
      ready: true,
      connected: true,
      hint: "",
      seats: [
        {
          id: "seat-a",
          label: "Alpha",
          iconSvg: repeatedIcon,
          status: "online",
          capabilities: { canSend: false, canLoadOlder: true },
        },
        {
          id: "seat-b",
          label: "Beta",
          iconSvg: repeatedIcon,
          status: "idle",
          capabilities: { canSend: false, canLoadOlder: true },
        },
      ],
    };
    descriptors.set("fetch", Object.getOwnPropertyDescriptor(globalThis, "fetch"));
    globalThis.fetch = (async (input: string | URL | Request) => {
      const url = typeof input === "string" ? input : input instanceof URL ? input.href : input.url;
      if (url.startsWith("/_portal/api/plugins/chat-feeds")) {
        return { ok: true, status: 200, json: async () => ({ feeds: [mockFeed] }) };
      }
      return { ok: true, status: 200, json: async () => ({ workspaces: [WS_CHILD] }) };
    }) as unknown as typeof fetch;
    const mockActions = new Proxy({}, { get: () => () => {} }) as AppActions;

    await page.render(
      createElement(SettingsProvider, {
        children: createElement(CodingHubSidebar, {
          machines: [],
          selectedMachineId: "local",
          selectedPaneId: null,
          actions: mockActions,
          onSelect: () => {},
        }),
      }),
    );
    await flush();
    await flush();

    const rowA = bodyEl().querySelector<HTMLElement>('[data-plugin-seat-row="icon-feed:seat-a"]');
    const rowB = bodyEl().querySelector<HTMLElement>('[data-plugin-seat-row="icon-feed:seat-b"]');
    expect(rowA).not.toBeNull();
    expect(rowB).not.toBeNull();
    expect(rowA!.textContent ?? "").toContain("Alpha");
    expect(rowB!.textContent ?? "").toContain("Beta");
    expect(rowA!.querySelector(".ch-sb-plugin-seat-dot.is-online")).not.toBeNull();
    expect(rowB!.querySelector(".ch-sb-plugin-seat-dot.is-offline")).not.toBeNull();

    const iconA = rowA!.querySelector<HTMLElement>('[data-plugin-seat-icon="1"]')!;
    const iconB = rowB!.querySelector<HTMLElement>('[data-plugin-seat-icon="1"]')!;
    expect(iconA).not.toBeNull();
    expect(iconB).not.toBeNull();
    expect(iconA.style.width).toBe("15px");
    expect(iconA.style.height).toBe("15px");
    expect(iconB.style.width).toBe("15px");
    expect(iconB.style.height).toBe("15px");

    const prefixOf = (icon: HTMLElement): string | undefined => /id="([\w-]+)-g1"/.exec(icon.innerHTML)?.[1];
    const prefixA = prefixOf(iconA);
    const prefixB = prefixOf(iconB);
    expect(prefixA).toBeTruthy();
    expect(prefixB).toBeTruthy();
    expect(prefixA).not.toBe(prefixB);
    expect(iconA.innerHTML).not.toContain('id="g1"');
    expect(iconB.innerHTML).not.toContain('id="g1"');
    expect(iconA.innerHTML).toContain(`url(#${prefixA}-g1)`);
    expect(iconB.innerHTML).toContain(`url(#${prefixB}-g1)`);
    expect(iconA.innerHTML).toContain(`href="#${prefixA}-g1"`);
    expect(iconB.innerHTML).toContain(`href="#${prefixB}-g1"`);
  });

  it("plugin chat view: selecting seat renders read-only ChatTurn timeline, triggers load_older, and clears on local session click", async () => {
    const mockFeed = {
      name: "demo-feed",
      title: "Demo Feed",
      ready: true,
      connected: true,
      hint: "",
      seats: [
        {
          id: "seat-main",
          label: "Remote Seat",
          status: "online" as const,
          capabilities: { canSend: false, canLoadOlder: true },
        },
      ],
    };
    const actionRequests: Array<Record<string, unknown>> = [];
    const localSelections: Array<{ machineId: string; paneId: string | null }> = [];
    const baseMessages = [
      { id: "m-1", role: "user", ts: "2026-12-16T08:00:00Z", text: "Hello **world**" },
      { id: "m-2", role: "assistant", ts: "2026-12-16T08:00:05Z", text: "Reply with `inlineCode`" },
    ];
    const olderMessages = [
      { id: "m-0", role: "user", ts: "2026-12-16T07:55:00Z", text: "Earlier prompt" },
      ...baseMessages,
    ];
    descriptors.set("fetch", Object.getOwnPropertyDescriptor(globalThis, "fetch"));
    globalThis.fetch = (async (input: string | URL | Request, init?: RequestInit) => {
      const url = typeof input === "string" ? input : input instanceof URL ? input.href : input.url;
      if (url.startsWith("/_portal/api/plugins/chat-feeds/demo-feed/messages")) {
        return {
          ok: true,
          status: 200,
          json: async () => ({
            ok: true,
            feed: {
              seatId: "seat-main",
              connected: true,
              hasMore: true,
              loadingOlder: false,
              updatedAt: "2026-12-16T08:00:05Z",
              messages: baseMessages,
            },
          }),
        };
      }
      if (url.startsWith("/_portal/api/plugins/chat-feeds/demo-feed/action")) {
        const body = JSON.parse(String(init?.body ?? "{}")) as Record<string, unknown>;
        actionRequests.push(body);
        return {
          ok: true,
          status: 200,
          json: async () => ({
            ok: true,
            result: {
              ok: true,
              action: body.action,
              seatId: "seat-main",
              loadedMore: true,
              feed: {
                seatId: "seat-main",
                connected: true,
                hasMore: false,
                loadingOlder: false,
                updatedAt: "2026-12-16T08:01:00Z",
                messages: olderMessages,
              },
            },
          }),
        };
      }
      if (url.startsWith("/_portal/api/plugins/chat-feeds")) {
        return { ok: true, status: 200, json: async () => ({ feeds: [mockFeed] }) };
      }
      return { ok: true, status: 200, json: async () => ({ workspaces: [WS_CHILD] }) };
    }) as unknown as typeof fetch;

    const mockActions = new Proxy({}, { get: () => () => {} }) as AppActions;
    const localPane = fakePane("pane-1", WS_CHILD.dir, { title: "Local Leader" });
    const mockMachine: Machine = {
      id: "local",
      name: "Local",
      kind: "local",
      state: "connected",
      snapshot: { workspaces: [], panes: [localPane] },
    } as unknown as Machine;

    let selectedSeat: SelectedPluginSeat | null = null;
    const rerender = async () => {
      await page.render(
        createElement(SettingsProvider, {
          children: createElement(
            PluginChatSelectionContext.Provider,
            {
              value: {
                selectedSeat,
                selectSeat: (next: SelectedPluginSeat | null) => {
                  selectedSeat = next;
                },
              },
            },
            createElement(
              "div",
              null,
              createElement(CodingHubSidebar, {
                machines: [mockMachine],
                selectedMachineId: "local",
                selectedPaneId: "pane-1",
                actions: mockActions,
                onSelect: (machineId: string, paneId: string | null) => {
                  localSelections.push({ machineId, paneId });
                },
              }),
              selectedSeat !== null
                ? createElement(PluginChatView, {
                    selection: selectedSeat,
                    pollMs: 0,
                  })
                : null,
            ),
          ),
        }),
      );
      await flush();
      await flush();
    };

    await rerender();

    const seatBtn = bodyEl().querySelector<HTMLButtonElement>('[data-plugin-seat-row="demo-feed:seat-main"]');
    expect(seatBtn).not.toBeNull();
    await act(async () => { seatBtn!.click(); });
    expect(selectedSeat).not.toBeNull();
    expect(selectedSeat!.seat.id).toBe("seat-main");

    await rerender();

    const chatView = bodyEl().querySelector<HTMLElement>('[data-plugin-chat-view="demo-feed"]');
    expect(chatView).not.toBeNull();
    expect(chatView!.querySelector('[data-plugin-chat-readonly="1"]')?.textContent).toBe(en["pluginChat.readOnlyBadge"]!);
    expect(chatView!.querySelector("textarea")).toBeNull();
    expect(chatView!.querySelector(".view-switch")).toBeNull();
    expect(chatView!.querySelector('[data-plugin-chat-timeline="1"]')).not.toBeNull();
    expect(chatView!.textContent).toContain("Hello");
    expect(chatView!.textContent).toContain("inlineCode");
    expect(chatView!.querySelector("strong")?.textContent).toBe("world");
    expect(chatView!.querySelector("code")?.textContent).toBe("inlineCode");

    const loadOlderBtn = chatView!.querySelector<HTMLButtonElement>('[data-plugin-chat-load-older="1"]');
    expect(loadOlderBtn).not.toBeNull();
    await act(async () => { loadOlderBtn!.click(); });
    await flush();

    expect(actionRequests.length).toBe(1);
    expect(actionRequests[0]!.action).toBe("load_older");
    expect(actionRequests[0]!.seatId).toBe("seat-main");
    expect(chatView!.textContent).toContain("Earlier prompt");

    const localRow = bodyEl().querySelector<HTMLButtonElement>('[data-session-row="pane-1"] button.ch-sb-pane-main');
    expect(localRow).not.toBeNull();
    await act(async () => { localRow!.click(); });
    expect(selectedSeat).toBeNull();
    expect(localSelections).toEqual([{ machineId: "local", paneId: "pane-1" }]);
  });

  it("plugin chat view: disconnected state shows start bridge CTA and triggers start action", async () => {
    const actionRequests: Array<Record<string, unknown>> = [];
    descriptors.set("fetch", Object.getOwnPropertyDescriptor(globalThis, "fetch"));
    globalThis.fetch = (async (input: string | URL | Request, init?: RequestInit) => {
      const url = typeof input === "string" ? input : input instanceof URL ? input.href : input.url;
      if (url.startsWith("/_portal/api/plugins/chat-feeds/demo-feed/action")) {
        const body = JSON.parse(String(init?.body ?? "{}")) as Record<string, unknown>;
        actionRequests.push(body);
        return { ok: true, status: 200, json: async () => ({ ok: true, result: { ok: true, action: "start", running: true } }) };
      }
      if (url.startsWith("/_portal/api/plugins/chat-feeds/demo-feed/messages")) {
        return {
          ok: true,
          status: 200,
          json: async () => ({
            ok: true,
            feed: {
              seatId: "seat-main",
              connected: false,
              hasMore: false,
              loadingOlder: false,
              updatedAt: null,
              messages: [],
            },
          }),
        };
      }
      return { ok: true, status: 200, json: async () => ({ feeds: [] }) };
    }) as unknown as typeof fetch;

    const selection: SelectedPluginSeat = {
      pluginName: "demo-feed",
      feedTitle: "Demo Feed",
      feedReady: true,
      feedConnected: false,
      feedHint: "Start the local bridge service first.",
      seat: {
        id: "seat-main",
        label: "Remote Seat",
        status: "offline",
        capabilities: { canSend: false, canLoadOlder: true },
      },
      dir: WS_CHILD.dir,
    };

    await page.render(
      createElement(SettingsProvider, {
        children: createElement(PluginChatView, {
          selection,
          pollMs: 0,
        }),
      }),
    );
    await flush();
    await flush();

    expect(bodyEl().querySelector('[data-plugin-chat-status="disconnected"]')).not.toBeNull();
    expect(bodyEl().querySelector('[data-plugin-chat-disconnected="1"]')).not.toBeNull();
    expect(bodyEl().querySelector('[data-plugin-chat-hint="1"]')?.textContent).toContain("Start the local bridge service first.");

    const startBtn = bodyEl().querySelector<HTMLButtonElement>('[data-plugin-chat-start="1"]')!;
    expect(startBtn.textContent).toBe(en["pluginChat.startBridge"]!);
    await act(async () => { startBtn.click(); });
    await flush();

    expect(actionRequests.length).toBe(1);
    expect(actionRequests[0]!.action).toBe("start");
  });

  it("stage152: initial load scrolls to bottom, intercepts https links into resource modal, and supports unsupported fallback", async () => {
    const resourceRequests: string[] = [];
    descriptors.set("fetch", Object.getOwnPropertyDescriptor(globalThis, "fetch"));
    let resolveMessages!: () => void;
    const messagesGate = new Promise<void>((r) => { resolveMessages = r; });
    globalThis.fetch = (async (input: string | URL | Request) => {
      const url = typeof input === "string" ? input : input instanceof URL ? input.href : input.url;
      if (url.startsWith("/_portal/api/plugins/chat-feeds/demo-feed/messages")) {
        await messagesGate;
        return {
          ok: true,
          status: 200,
          json: async () => ({
            ok: true,
            feed: {
              seatId: "seat-main",
              connected: true,
              hasMore: false,
              loadingOlder: false,
              updatedAt: "2026-12-16T06:00:00Z",
              messages: [
                {
                  id: "m1",
                  role: "assistant",
                  ts: "2026-12-16T06:00:00Z",
                  text: "See [Design Doc](https://files.example.org/doc/readme) and [Archive](https://files.example.org/bin.zip)",
                },
              ],
            },
          }),
        };
      }
      if (url.startsWith("/_portal/api/plugins/chat-feeds/demo-feed/resource")) {
        resourceRequests.push(url);
        if (url.includes("readme")) {
          return {
            ok: true,
            status: 200,
            json: async () => ({
              ok: true,
              resource: {
                supported: true,
                title: "Design Doc.md",
                mimeType: "text/markdown",
                kind: "markdown",
                content: "# Preview Heading\n\nPreview **body**",
                truncated: false,
                url: "https://files.example.org/doc/readme",
              },
            }),
          };
        }
        return {
          ok: true,
          status: 200,
          json: async () => ({
            ok: true,
            resource: {
              supported: false,
              title: "bin.zip",
              mimeType: "application/zip",
              kind: "unsupported",
              content: "",
              truncated: false,
              url: "https://files.example.org/bin.zip",
              reason: "Binary archive cannot be previewed",
            },
          }),
        };
      }
      return { ok: true, status: 200, json: async () => ({ ok: true }) };
    }) as unknown as typeof fetch;

    const selection: SelectedPluginSeat = {
      pluginName: "demo-feed",
      feedTitle: "Demo Feed",
      feedReady: true,
      feedConnected: true,
      feedHint: "",
      seat: {
        id: "seat-main",
        label: "Remote Seat",
        status: "online",
        capabilities: { canSend: false, canLoadOlder: true },
      },
      dir: WS_CHILD.dir,
    };

    await page.render(
      createElement(SettingsProvider, {
        children: createElement(PluginChatView, {
          selection,
          pollMs: 0,
        }),
      }),
    );

    const scrollEl = bodyEl().querySelector<HTMLDivElement>('[data-plugin-chat-scroll="1"]')!;
    Object.defineProperty(scrollEl, "scrollHeight", { value: 920, configurable: true });
    resolveMessages();
    await flush();
    await flush();

    // 1. Initial load scrolls to bottom and hides composer when canSend === false
    expect(scrollEl.scrollTop).toBe(920);
    expect(bodyEl().querySelector('[data-plugin-chat-composer="1"]')).toBeNull();
    expect(bodyEl().querySelector('[data-plugin-chat-readonly="1"]')).not.toBeNull();

    // 2. Click markdown link -> intercepts default navigation and opens PluginResourceModal
    const links = Array.from(bodyEl().querySelectorAll<HTMLAnchorElement>('[data-plugin-chat-timeline="1"] a[href]'));
    expect(links.length).toBeGreaterThanOrEqual(2);
    const mdLink = links.find((a) => a.getAttribute("href")?.includes("readme"))!;
    const clickEv = new window.MouseEvent("click", { bubbles: true, cancelable: true });
    await act(async () => { mdLink.dispatchEvent(clickEv); });
    await flush();
    await flush();

    expect(clickEv.defaultPrevented).toBe(true);
    expect(resourceRequests.length).toBe(1);
    const modal = document.body.querySelector('[data-plugin-resource-modal="1"]');
    expect(modal).not.toBeNull();
    expect(modal!.querySelector('[data-plugin-resource-markdown="1"]')?.textContent).toContain("Preview Heading");
    expect(modal!.querySelector('[data-plugin-resource-open-external="1"]')?.getAttribute("href")).toBe("https://files.example.org/doc/readme");

    // Close modal then open unsupported link
    const closeBtn = modal!.querySelector<HTMLButtonElement>('[data-plugin-resource-close="1"]')!;
    await act(async () => { closeBtn.click(); });
    await flush();
    expect(document.body.querySelector('[data-plugin-resource-modal="1"]')).toBeNull();

    const zipLink = links.find((a) => a.getAttribute("href")?.includes("bin.zip"))!;
    await act(async () => { zipLink.dispatchEvent(new window.MouseEvent("click", { bubbles: true, cancelable: true })); });
    await flush();
    await flush();

    const modal2 = document.body.querySelector('[data-plugin-resource-modal="1"]');
    expect(modal2).not.toBeNull();
    expect(modal2!.querySelector('[data-plugin-resource-unsupported="1"]')?.textContent).toContain("Binary archive cannot be previewed");
    expect(modal2!.querySelector('[data-plugin-resource-fallback-open="1"]')?.getAttribute("href")).toBe("https://files.example.org/bin.zip");
  });

  it("stage152: canSend composer sends on Enter, clears draft on success, preserves draft on error, and hides in watching mode", async () => {
    const sentPayloads: Array<Record<string, unknown>> = [];
    let shouldFail = false;
    descriptors.set("fetch", Object.getOwnPropertyDescriptor(globalThis, "fetch"));
    globalThis.fetch = (async (input: string | URL | Request, init?: RequestInit) => {
      const url = typeof input === "string" ? input : input instanceof URL ? input.href : input.url;
      if (url.startsWith("/_portal/api/plugins/chat-feeds/demo-feed/action")) {
        const body = JSON.parse(String(init?.body ?? "{}")) as Record<string, unknown>;
        sentPayloads.push(body);
        if (shouldFail) {
          return { ok: false, status: 500, json: async () => ({ ok: false, error: "tab_offline" }) };
        }
        return {
          ok: true,
          status: 200,
          json: async () => ({
            ok: true,
            result: {
              ok: true,
              action: "send_message",
              sent: true,
              seatId: "seat-main",
            },
          }),
        };
      }
      if (url.startsWith("/_portal/api/plugins/chat-feeds/demo-feed/messages")) {
        return {
          ok: true,
          status: 200,
          json: async () => ({
            ok: true,
            feed: {
              seatId: "seat-main",
              connected: true,
              hasMore: false,
              loadingOlder: false,
              updatedAt: "2026-12-16T06:00:00Z",
              messages: [{ id: "m1", role: "user", ts: null, text: "Existing" }],
            },
          }),
        };
      }
      return { ok: true, status: 200, json: async () => ({ ok: true }) };
    }) as unknown as typeof fetch;

    const selection: SelectedPluginSeat = {
      pluginName: "demo-feed",
      feedTitle: "Demo Feed",
      feedReady: true,
      feedConnected: true,
      feedHint: "",
      seat: {
        id: "seat-main",
        label: "Duplex Seat",
        status: "online",
        capabilities: { canSend: true, canLoadOlder: true },
      },
      dir: WS_CHILD.dir,
    };

    await page.render(
      createElement(SettingsProvider, {
        children: createElement(PluginChatView, {
          selection,
          pollMs: 0,
        }),
      }),
    );
    await flush();
    await flush();

    const textarea = bodyEl().querySelector<HTMLTextAreaElement>('[data-plugin-chat-input="1"]')!;
    expect(textarea).not.toBeNull();
    expect(bodyEl().querySelector('[data-plugin-chat-readonly="1"]')).toBeNull();

    // Enter sends and clears draft on success
    const nativeSetter = Object.getOwnPropertyDescriptor(window.HTMLTextAreaElement.prototype, "value")!.set!;
    await act(async () => {
      nativeSetter.call(textarea, "Hello from composer");
      textarea.dispatchEvent(new window.Event("input", { bubbles: true }));
    });
    await act(async () => {
      textarea.dispatchEvent(new window.KeyboardEvent("keydown", { key: "Enter", bubbles: true, cancelable: true }));
    });
    await flush();
    await flush();

    expect(sentPayloads.length).toBe(1);
    expect(sentPayloads[0]!.action).toBe("send_message");
    expect(sentPayloads[0]!.text).toBe("Hello from composer");
    expect(textarea.value).toBe("");

    // Failure preserves draft and shows error alert
    shouldFail = true;
    await act(async () => {
      nativeSetter.call(textarea, "Retry me");
      textarea.dispatchEvent(new window.Event("input", { bubbles: true }));
    });
    const sendBtn = bodyEl().querySelector<HTMLButtonElement>('[data-plugin-chat-send="1"]')!;
    await act(async () => { sendBtn.click(); });
    await flush();
    await flush();

    expect(textarea.value).toBe("Retry me");
    expect(bodyEl().querySelector('[data-plugin-chat-error="1"]')?.textContent).toContain("tab_offline");

    // Watching mode hides composer even when canSend is true
    await page.render(
      createElement(SettingsProvider, {
        children: createElement(PluginChatView, {
          selection,
          watching: true,
          pollMs: 0,
        }),
      }),
    );
    await flush();
    expect(bodyEl().querySelector('[data-plugin-chat-composer="1"]')).toBeNull();
  });

  // Stage 160 S1b: PluginResourceModal opaque modal class and PluginSeatRow copyActions menu
  it("(a) PluginResourceModal mounts with both ch-modal and ch-pchat-resource-modal classes", async () => {
    const mockFetch = async () =>
      new Response(
        JSON.stringify({
          supported: true,
          title: "spec.md",
          mimeType: "text/markdown",
          kind: "markdown",
          content: "# Spec\nHello",
          truncated: false,
          url: "https://example.test/doc/1",
        }),
        { status: 200, headers: { "content-type": "application/json" } },
      );

    await page.render(
      createElement(SettingsProvider, {
        children: createElement(PluginResourceModal, {
          pluginName: "demo-chat",
          url: "https://example.test/doc/1",
          onClose: () => {},
          fetchImpl: mockFetch as unknown as typeof fetch,
        }),
      }),
    );
    await flush();
    await flush();

    const modalEl = bodyEl().querySelector('[data-plugin-resource-modal="1"]');
    expect(modalEl).not.toBeNull();
    expect(modalEl!.classList.contains("ch-modal")).toBe(true);
    expect(modalEl!.classList.contains("ch-pchat-resource-modal")).toBe(true);
  });

  it("(b) PluginSeatRow renders copyActions in menu, copies text on click, closes menu, and omits when absent", async () => {
    const copiedTexts: string[] = [];
    const origClipboard = Object.getOwnPropertyDescriptor(window.navigator, "clipboard");
    Object.defineProperty(window.navigator, "clipboard", {
      configurable: true,
      value: {
        writeText: async (text: string) => {
          copiedTexts.push(text);
        },
      },
    });

    const feed = {
      name: "demo-chat",
      title: "External Chat",
      ready: true,
      connected: true,
      bridgeRunning: true,
      extensionConnected: true,
      hint: "",
      seats: [],
    };
    const seatWithCopy = {
      id: "seat-with-copy",
      label: "Seat Alpha",
      engine: "ext-web",
      status: "online" as const,
      capabilities: { canSend: true, canLoadOlder: true },
      copyActions: [
        { id: "init-prompt", label: "Copy Setup Prompt", text: "Step 1: init seat alpha" },
      ],
    };
    const seatNoCopy = {
      id: "seat-no-copy",
      label: "Seat Beta",
      engine: "ext-web",
      status: "online" as const,
      capabilities: { canSend: true, canLoadOlder: true },
    };

    try {
      await page.render(
        createElement(SettingsProvider, {
          children: createElement(
            "div",
            null,
            createElement(PluginSeatRow, {
              feed,
              seat: seatWithCopy,
              selected: false,
              dir: "/tmp/demo-160",
              onOpen: () => {},
            }),
            createElement(PluginSeatRow, {
              feed,
              seat: seatNoCopy,
              selected: false,
              dir: "/tmp/demo-160",
              onOpen: () => {},
            }),
          ),
        }),
      );
      await flush();

      // Open menu on seat-with-copy
      const rowA = bodyEl().querySelector('[data-plugin-seat-row="demo-chat:seat-with-copy"]')!;
      expect(rowA).not.toBeNull();
      const menuBtnA = rowA.querySelector<HTMLButtonElement>("[data-plugin-seat-menu-btn]")!;
      await act(async () => { menuBtnA.click(); });
      await flush();

      const copyBtn = bodyEl().querySelector<HTMLButtonElement>('[data-plugin-seat-copy-action="init-prompt"]');
      expect(copyBtn).not.toBeNull();
      expect(copyBtn!.textContent).toContain("Copy Setup Prompt");

      await act(async () => { copyBtn!.click(); });
      await flush();

      expect(copiedTexts).toEqual(["Step 1: init seat alpha"]);
      expect(bodyEl().querySelector('[data-plugin-seat-menu="demo-chat:seat-with-copy"]')).toBeNull();
      expect(rowA.querySelector('[data-plugin-seat-copied-toast="1"]')).not.toBeNull();

      // Open menu on seat-no-copy -> must NOT render any copyAction item
      const rowB = bodyEl().querySelector('[data-plugin-seat-row="demo-chat:seat-no-copy"]')!;
      expect(rowB).not.toBeNull();
      const menuBtnB = rowB.querySelector<HTMLButtonElement>("[data-plugin-seat-menu-btn]")!;
      await act(async () => { menuBtnB.click(); });
      await flush();

      expect(bodyEl().querySelector('[data-plugin-seat-menu="demo-chat:seat-no-copy"]')).not.toBeNull();
      expect(bodyEl().querySelector("[data-plugin-seat-copy-action]")).toBeNull();
    } finally {
      if (origClipboard) {
        Object.defineProperty(window.navigator, "clipboard", origClipboard);
      } else {
        delete (window.navigator as unknown as Record<string, unknown>).clipboard;
      }
    }
  });

  it("(c) PluginSeatRow mode:send sends via send_message, shows sent notice, and mode:copy still copies", async () => {
    page.window.localStorage.setItem("ovis:settings", JSON.stringify({ language: "zh" }));
    const copiedTexts: string[] = [];
    const origClipboard = Object.getOwnPropertyDescriptor(window.navigator, "clipboard");
    Object.defineProperty(window.navigator, "clipboard", {
      configurable: true,
      value: { writeText: async (text: string) => { copiedTexts.push(text); } },
    });
    const actionRequests: Array<Record<string, unknown>> = [];
    descriptors.set("fetch", Object.getOwnPropertyDescriptor(globalThis, "fetch"));
    globalThis.fetch = (async (input: string | URL | Request, init?: RequestInit) => {
      const url = typeof input === "string" ? input : input instanceof URL ? input.href : input.url;
      if (url.startsWith("/_portal/api/plugins/chat-feeds/demo-chat/action")) {
        const body = JSON.parse(String(init?.body ?? "{}")) as Record<string, unknown>;
        actionRequests.push(body);
        return {
          ok: true,
          status: 200,
          json: async () => ({ ok: true, result: { ok: true, action: "send_message", seatId: body.seatId, sent: true } }),
        };
      }
      return { ok: true, status: 200, json: async () => ({ ok: true }) };
    }) as unknown as typeof fetch;

    const feed = { name: "demo-chat", title: "External Chat", ready: true, connected: true, hint: "", seats: [] };
    const seat = {
      id: "seat-send",
      label: "Seat Send",
      engine: "ext-web",
      status: "online" as const,
      capabilities: { canSend: true, canLoadOlder: true },
      copyActions: [
        { id: "send-prompt", label: "Send Setup Prompt", text: "Please init seat", mode: "send" as const },
        { id: "copy-prompt", label: "Copy Setup Prompt", text: "copy this text", mode: "copy" as const },
        { id: "plain-copy", label: "Plain Copy", text: "plain text" },
      ],
    };

    try {
      await page.render(
        createElement(SettingsProvider, {
          children: createElement(PluginSeatRow, { feed, seat, selected: false, dir: "/tmp/demo-172", onOpen: () => {} }),
        }),
      );
      await flush();

      const row = bodyEl().querySelector('[data-plugin-seat-row="demo-chat:seat-send"]')!;
      await act(async () => { row.querySelector<HTMLButtonElement>("[data-plugin-seat-menu-btn]")!.click(); });
      await flush();

      const sendBtn = bodyEl().querySelector<HTMLButtonElement>('[data-plugin-seat-send-action="send-prompt"]');
      expect(sendBtn).not.toBeNull();
      expect(sendBtn!.textContent).toContain("Send Setup Prompt");
      expect(sendBtn!.disabled).toBe(false);
      expect(bodyEl().querySelector('[data-plugin-seat-copy-action="copy-prompt"]')).not.toBeNull();
      expect(bodyEl().querySelector('[data-plugin-seat-copy-action="plain-copy"]')).not.toBeNull();
      expect(bodyEl().querySelector('[data-plugin-seat-copy-action="send-prompt"]')).toBeNull();

      await act(async () => { sendBtn!.click(); });
      await flush();
      await flush();

      expect(actionRequests).toEqual([
        { action: "send_message", seatId: "seat-send", text: "Please init seat", dir: "/tmp/demo-172" },
      ]);
      expect(bodyEl().querySelector('[data-plugin-seat-menu="demo-chat:seat-send"]')).toBeNull();
      expect(bodyEl().querySelector('[data-plugin-seat-copied-toast="1"]')?.textContent).toBe(zh["sidebar.pluginSeatPromptSent"]);
      expect(copiedTexts).toEqual([]);

      // mode:"copy" still uses clipboard and does not call the action endpoint
      const row2 = bodyEl().querySelector('[data-plugin-seat-row="demo-chat:seat-send"]')!;
      await act(async () => { row2.querySelector<HTMLButtonElement>("[data-plugin-seat-menu-btn]")!.click(); });
      await flush();
      const copyBtn = bodyEl().querySelector<HTMLButtonElement>('[data-plugin-seat-copy-action="copy-prompt"]')!;
      await act(async () => { copyBtn.click(); });
      await flush();
      expect(copiedTexts).toEqual(["copy this text"]);
      expect(actionRequests.length).toBe(1);
    } finally {
      if (origClipboard) {
        Object.defineProperty(window.navigator, "clipboard", origClipboard);
      } else {
        delete (window.navigator as unknown as Record<string, unknown>).clipboard;
      }
    }
  });

  it("(d) PluginSeatRow mode:send shows send-failed notice on rejection", async () => {
    page.window.localStorage.setItem("ovis:settings", JSON.stringify({ language: "zh" }));
    const actionRequests: Array<Record<string, unknown>> = [];
    descriptors.set("fetch", Object.getOwnPropertyDescriptor(globalThis, "fetch"));
    globalThis.fetch = (async (input: string | URL | Request, init?: RequestInit) => {
      const url = typeof input === "string" ? input : input instanceof URL ? input.href : input.url;
      if (url.startsWith("/_portal/api/plugins/chat-feeds/demo-chat/action")) {
        const body = JSON.parse(String(init?.body ?? "{}")) as Record<string, unknown>;
        actionRequests.push(body);
        return { ok: false, status: 500, json: async () => ({ ok: false, code: "send_not_supported", error: "boom" }) };
      }
      return { ok: true, status: 200, json: async () => ({ ok: true }) };
    }) as unknown as typeof fetch;

    const feed = { name: "demo-chat", title: "External Chat", ready: true, connected: true, hint: "", seats: [] };
    const seat = {
      id: "seat-send-fail",
      label: "Seat Send Fail",
      engine: "ext-web",
      status: "online" as const,
      capabilities: { canSend: true, canLoadOlder: true },
      copyActions: [{ id: "send-prompt", label: "Send Setup Prompt", text: "Please init", mode: "send" as const }],
    };

    await page.render(
      createElement(SettingsProvider, {
        children: createElement(PluginSeatRow, { feed, seat, selected: false, dir: "/tmp/demo-172", onOpen: () => {} }),
      }),
    );
    await flush();
    const row = bodyEl().querySelector('[data-plugin-seat-row="demo-chat:seat-send-fail"]')!;
    await act(async () => { row.querySelector<HTMLButtonElement>("[data-plugin-seat-menu-btn]")!.click(); });
    await flush();
    const sendBtn = bodyEl().querySelector<HTMLButtonElement>('[data-plugin-seat-send-action="send-prompt"]')!;
    expect(sendBtn).not.toBeNull();
    await act(async () => { sendBtn.click(); });
    await flush();
    await flush();
    expect(actionRequests).toEqual([
      { action: "send_message", seatId: "seat-send-fail", text: "Please init", dir: "/tmp/demo-172" },
    ]);
    expect(bodyEl().querySelector('[data-plugin-seat-copied-toast="1"]')?.textContent).toContain(zh["sidebar.pluginSeatPromptSendFailed"]);
    expect(bodyEl().querySelector('[data-plugin-seat-copied-toast="1"]')?.textContent).toContain("boom");
  });

  it("(e) PluginSeatRow mode:send is disabled when canSend is false", async () => {
    const actionRequests: Array<Record<string, unknown>> = [];
    descriptors.set("fetch", Object.getOwnPropertyDescriptor(globalThis, "fetch"));
    globalThis.fetch = (async (input: string | URL | Request, init?: RequestInit) => {
      const url = typeof input === "string" ? input : input instanceof URL ? input.href : input.url;
      if (url.startsWith("/_portal/api/plugins/chat-feeds/demo-chat/action")) {
        actionRequests.push(JSON.parse(String(init?.body ?? "{}")) as Record<string, unknown>);
        return { ok: true, status: 200, json: async () => ({ ok: true, result: { ok: true, sent: true } }) };
      }
      return { ok: true, status: 200, json: async () => ({ ok: true }) };
    }) as unknown as typeof fetch;

    const feed = { name: "demo-chat", title: "External Chat", ready: true, connected: true, hint: "", seats: [] };
    const seat = {
      id: "seat-readonly",
      label: "Seat Readonly",
      engine: "ext-web",
      status: "online" as const,
      capabilities: { canSend: false, canLoadOlder: true },
      copyActions: [
        { id: "send-prompt", label: "Send Setup Prompt", text: "Please init", mode: "send" as const },
        { id: "copy-prompt", label: "Copy Prompt", text: "copy me" },
      ],
    };

    await page.render(
      createElement(SettingsProvider, {
        children: createElement(PluginSeatRow, { feed, seat, selected: false, dir: "/tmp/demo-172", onOpen: () => {} }),
      }),
    );
    await flush();
    const row = bodyEl().querySelector('[data-plugin-seat-row="demo-chat:seat-readonly"]')!;
    await act(async () => { row.querySelector<HTMLButtonElement>("[data-plugin-seat-menu-btn]")!.click(); });
    await flush();
    const sendBtn = bodyEl().querySelector<HTMLButtonElement>('[data-plugin-seat-send-action="send-prompt"]');
    expect(sendBtn).not.toBeNull();
    expect(sendBtn!.disabled).toBe(true);
    const copyBtn = bodyEl().querySelector<HTMLButtonElement>('[data-plugin-seat-copy-action="copy-prompt"]');
    expect(copyBtn).not.toBeNull();
    expect(copyBtn!.disabled).toBe(false);
    await act(async () => { sendBtn!.click(); });
    await flush();
    expect(actionRequests).toEqual([]);
  });

  it("(f) normalizePluginChatSeatCopyActions via fetchPluginChatFeeds handles send/copy/invalid modes", async () => {
    const feeds = await fetchPluginChatFeeds(
      undefined,
      (async () => ({
        ok: true,
        status: 200,
        json: async () => ({
          feeds: [
            {
              name: "demo-chat",
              title: "External Chat",
              ready: true,
              connected: true,
              hint: "",
              seats: [
                {
                  id: "seat-a",
                  label: "Seat A",
                  capabilities: { canSend: true, canLoadOlder: true },
                  copyActions: [
                    { id: "send-it", label: "Send", text: "hi", mode: "send" },
                    { id: "copy-it", label: "Copy", text: "orig", mode: "copy" },
                    { id: "plain", label: "Plain", text: "plain" },
                    { id: "bad", label: "Bad", text: "x", mode: "exec" },
                    { id: "bad2", label: "Bad2", text: "y", mode: 123 },
                  ],
                },
              ],
            },
          ],
        }),
      })) as unknown as typeof fetch,
    );
    expect(feeds[0]?.seats[0]?.copyActions).toEqual([
      { id: "send-it", label: "Send", text: "hi", mode: "send" },
      { id: "copy-it", label: "Copy", text: "orig" },
      { id: "plain", label: "Plain", text: "plain" },
    ]);
    expect(en["sidebar.pluginSeatPromptSent"]).toBe("Sent");
    expect(en["sidebar.pluginSeatPromptSendFailed"]).toBe("Send failed");
  });
});
