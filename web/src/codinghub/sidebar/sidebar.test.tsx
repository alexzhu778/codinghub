import { afterEach, beforeEach, describe, expect, it } from "bun:test";
import { act, createElement } from "react";

import type { Machine } from "../../../shared/machines.ts";
import type { HerdrPane } from "../../../shared/protocol.ts";
import type { AppActions } from "../../lib/actions.ts";
import { openPage, type Page } from "../../lib/page.fixture.ts";
import { SettingsProvider } from "../../lib/settings.ts";
import { en } from "../i18n/en.ts";
import { zh } from "../i18n/zh.ts";
import { CodingHubSidebar } from "./CodingHubSidebar.tsx";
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
import { NewWorkspaceModal } from "./NewWorkspaceModal.tsx";
import { SessionHistoryModal } from "./SessionHistoryModal.tsx";
import { SessionRow } from "./SessionRow.tsx";
import { TeamConfigModal } from "./TeamConfigModal.tsx";
import { WorkspaceMenu } from "./WorkspaceMenu.tsx";
import type { CodingHubWorkspace, PanelDiscoveredSession, WorkspaceMember } from "./types.ts";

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
    expect(normalSeat.restartAccountMismatch).toBeNull();

    const rotatingSeat = computeSessionMenuState({
      member,
      isProject: true,
      specialState: "rotating",
      activeProfileName: "acct-B",
    });
    expect(rotatingSeat.rotateActionsDisabled).toBe(true);
    expect(rotatingSeat.showCancelRotate).toBe(true);
    expect(rotatingSeat.restartAccountMismatch).toEqual({ current: "acct-B", seat: "acct-A" });

    const nonMember = computeSessionMenuState({
      member: null,
      isProject: true,
      specialState: "none",
      activeProfileName: "acct-B",
    });
    expect(nonMember.canClose).toBe(true);
    expect(nonMember.showRotateActions).toBe(false);
    expect(nonMember.showCancelRotate).toBe(false);
    expect(nonMember.restartAccountMismatch).toBeNull();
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

  it("renders rotating seat menu with disabled rotate buttons, visible cancel rotate, and disabled close button", async () => {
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

    expect(byText("Close session")?.disabled).toBe(true);
    expect(byText("Rotate (same agent)")?.disabled).toBe(true);
    expect(byText("Rotate (switch agent)")?.disabled).toBe(true);
    expect(byText("Force rotate")?.disabled).toBe(true);
    expect(byText("Cancel rotation")?.disabled).toBe(false);

    // Click Restart session -> triggers account mismatch warning modal because acct-B != acct-A
    await act(async () => { byText("Restart session")!.click(); });
    await flush();
    expect(bodyEl().textContent ?? "").toContain("acct-B");
    expect(bodyEl().textContent ?? "").toContain("acct-A");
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
    expect(mainChildren[1]!.querySelector(".ch-sb-pane-sub")?.textContent).toBe("codinghub");
    expect(row.querySelector('[data-rotate-icon="rotating_blocked"]')?.textContent).toBe("⚠");
    expect(row.querySelector('[data-pane-age="56m"]')?.textContent).toBe("56m");
    expect(row.querySelector('.ch-sb-pane-tail [data-session-dot="attention"]')).not.toBeNull();
    const badges = [...row.querySelectorAll(".ch-sb-badge")].map((el) => el.textContent);
    expect(badges).not.toContain("claude");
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

  it("C668 #2: SessionHistoryModal hides resumeWithAuth for pi/omp/opencode/copilot and keeps it for claude", async () => {
    const prevFetch = globalThis.fetch;
    globalThis.fetch = (async (input: RequestInfo | URL) => {
      const url = typeof input === "string" ? input : input instanceof URL ? input.toString() : input.url;
      if (url.includes("/_panel/api/v1/sessions/trash")) return { ok: true, status: 200, json: async () => ([]) };
      if (url.includes("/_panel/api/v1/sessions")) {
        return {
          ok: true,
          status: 200,
          json: async () => ([
            { agent: "claude", sessionId: "s-claude", cwd: WS_CHILD.dir, title: "Claude hist", updatedAt: "2026-12-08T09:14:00+08:00" },
            { agent: "pi", sessionId: "s-pi", cwd: WS_CHILD.dir, title: "Pi hist", updatedAt: "2026-12-08T09:14:00+08:00" },
            { agent: "omp", sessionId: "s-omp", cwd: WS_CHILD.dir, title: "Omp hist", updatedAt: "2026-12-08T09:14:00+08:00" },
            { agent: "opencode", sessionId: "s-oc", cwd: WS_CHILD.dir, title: "Opencode hist", updatedAt: "2026-12-08T09:14:00+08:00" },
            { agent: "copilot", sessionId: "s-cp", cwd: WS_CHILD.dir, title: "Copilot hist", updatedAt: "2026-12-08T09:14:00+08:00" },
          ]),
        };
      }
      if (url.includes("/_portal/api/sessions/preview")) return { ok: true, status: 200, json: async () => ({ ok: true, previews: {} }) };
      return { ok: true, status: 200, json: async () => ({}) };
    }) as unknown as typeof fetch;
    try {
      await page.render(
        createElement(SettingsProvider, {
          children: createElement(SessionHistoryModal, {
            open: true,
            workspace: WS_CHILD,
            onClose: () => {},
            onResumed: () => {},
          }),
        }),
      );
      await flush();

      const rows = [...bodyEl().querySelectorAll<HTMLElement>(".ch-history-row")];
      expect(rows.length).toBe(5);
      const authBtns = rows.filter((r) => (r.textContent ?? "").includes("Resume with auth"));
      expect(authBtns.length).toBe(1);
      expect(authBtns[0]!.textContent ?? "").toContain("Claude hist");
    } finally {
      globalThis.fetch = prevFetch;
    }
  });

  it("C668 #2: SessionRow menu hides switchProfile for pi/omp/opencode/copilot (incl. copilot) and keeps it for claude", async () => {
    for (const [agent, shouldShow] of [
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
      expect((menu.textContent ?? "").includes("Switch account")).toBe(shouldShow);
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
});
