import { afterEach, beforeEach, describe, expect, it } from "bun:test";
import { act } from "react";

import type { Machine } from "../../../shared/machines.ts";
import type { PaneInfo, SessionSnapshot, WorkspaceInfo } from "../../../shared/protocol.ts";
import type { AppActions } from "../../lib/actions.ts";
import { translate } from "../../lib/i18n.ts";
import { AppLayoutContext, appLayoutOf, ReorderContext } from "../../lib/machineContext.tsx";
import { openPage, type Page } from "../../lib/page.fixture.ts";
import { settingsPageEntries } from "../../lib/paletteSettings.ts";
import { SettingsProvider } from "../../lib/settings.ts";
import { SETTINGS_PAGES } from "../../lib/settingsPages.ts";
import { inactiveSidebarFilter } from "../../lib/sidebarFilter.ts";
import { SidebarFilterProvider } from "../../lib/sidebarFilterContext.ts";
import { setSidebarPins } from "../../lib/sidebarPins.ts";
import { SETTINGS_STORAGE_KEY } from "../../lib/themeBoot.ts";
import type { SecurityFacts } from "../../lib/useAccess.ts";
import type { UpdatesModel } from "../../lib/updates.ts";
import { ReorderCoordinator } from "../../lib/workspaceOrder.ts";
import { CommandPalette } from "../../components/CommandPalette.tsx";
import { NewSessionDialog } from "../../components/NewSessionDialog.tsx";
import { SettingsDialog } from "../../components/SettingsDialog.tsx";
import { Sidebar } from "../../components/Sidebar.tsx";

const ROTATE_DEFAULTS = {
  warnEnabled: true,
  agyDbMb: 50,
  agyJsonlMb: 8,
  jsonlMb: 16,
  zcodeRssMb: 2000,
  warnCooldownMin: 60,
  prepareTimeoutMin: 3,
  maxPrepareRetries: 2,
  switchDeadlockMin: 5,
};

const BACKUP_NOTE = "修改该 agent 原生及全部官方鉴权副本的配置文件（API 副本不受影响），修改前自动备份";

function jsonResponse(payload: unknown, status = 200): Response {
  return new Response(JSON.stringify(payload), {
    status,
    headers: { "Content-Type": "application/json" },
  });
}

describe("stage135 S5 seams (CH-20..CH-24, AT5) + S5c (CH-26..CH-28)", () => {
  const descriptors = new Map<string, PropertyDescriptor | undefined>();
  let page: Page;
  let runtimeSettingsByAgent: Record<string, { defaultModel?: string | null; defaultThinkingLevel?: string | null }> = {};
  let createdBodies: Array<Record<string, unknown>> = [];

  const mockFetch = (async (input: string | URL | Request, init?: RequestInit) => {
    const url = typeof input === "string" ? input : input instanceof URL ? input.href : input.url;
    const method = init?.method ?? "GET";
    if (url === "/_init/api/rotate/settings" && method === "GET") {
      return jsonResponse({ ok: true, settings: ROTATE_DEFAULTS, defaults: ROTATE_DEFAULTS, path: "/tmp/rotate-settings.json" });
    }
    if (url === "/_init/api/rotate/settings" || url === "/_init/api/rotate/settings/reset") {
      return jsonResponse({ ok: true, settings: ROTATE_DEFAULTS, defaults: ROTATE_DEFAULTS, path: "/tmp/rotate-settings.json" });
    }
    if (url === "/_portal/api/launch-defaults") return jsonResponse({ agents: {} });
    if (url === "/_panel/api/v1/api-pool") return jsonResponse([]);
    if (url === "/_panel/api/v1/profiles") return jsonResponse([]);
    if (url === "/_panel/api/v1/instances") return jsonResponse([]);
    const runtimeMatch = /\/_panel\/api\/v1\/agents\/([^/]+)\/default-runtime-settings/.exec(url);
    if (runtimeMatch) {
      const agentName = decodeURIComponent(runtimeMatch[1]!);
      return jsonResponse({ runtimeSettings: runtimeSettingsByAgent[agentName] ?? {}, capabilities: null, availableModels: [] });
    }
    if (url === "/api/agents" && method === "GET") {
      return jsonResponse({ agents: [
        { kind: "claude", label: "Claude Code", installed: true },
        { kind: "codex", label: "Codex", installed: true },
      ] });
    }
    if (url.startsWith("/api/agent/commands")) return jsonResponse({ commands: [] });
    if (url === "/api/workspace/create" && method === "POST") {
      createdBodies.push(init?.body ? (JSON.parse(String(init.body)) as Record<string, unknown>) : {});
      return jsonResponse({ pane_id: "pane-1", agent_started: true });
    }
    if (/\/api\/worktree\/(list|inventory)/.test(url)) {
      return jsonResponse({ error: { code: "not_a_repository", message: "not a repository" } }, 400);
    }
    if (url.includes("/agent-catalog")) return jsonResponse({ platform: "linux", agents: [] });
    return jsonResponse({ ok: false, error: `unexpected ${method} ${url}` }, 404);
  }) as unknown as typeof fetch;

  beforeEach(() => {
    runtimeSettingsByAgent = {};
    createdBodies = [];
    page = openPage("https://codinghub.example/");
    const win = page.window as unknown as Record<string, unknown>;
    const values: Record<string, unknown> = {
      HTMLElement: win["HTMLElement"],
      Element: win["Element"],
      Event: win["Event"],
      localStorage: page.window.localStorage,
      sessionStorage: page.window.sessionStorage,
      matchMedia: page.window.matchMedia.bind(page.window),
      ResizeObserver: win["ResizeObserver"],
      MutationObserver: win["MutationObserver"],
      CSS: win["CSS"],
      __HERDR_TEST_HOOKS__: false,
      __APP_VERSION__: "0.5.9",
    };
    for (const [key, value] of Object.entries(values)) {
      descriptors.set(key, Object.getOwnPropertyDescriptor(globalThis, key));
      Object.defineProperty(globalThis, key, { configurable: true, writable: true, value });
    }
    Object.assign(page.window, { setTimeout, clearTimeout });
    page.window.localStorage.setItem(
      SETTINGS_STORAGE_KEY,
      JSON.stringify({ showUsage: true, usageCount: "left", usageGlance: "session" }),
    );
    descriptors.set("fetch", Object.getOwnPropertyDescriptor(globalThis, "fetch"));
    globalThis.fetch = mockFetch;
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
    for (let i = 0; i < 4; i += 1) {
      await act(async () => { await new Promise((r) => setTimeout(r, 0)); });
    }
  };

  const mount = async () => {
    const noop = () => {};
    await page.render(
      <SettingsProvider>
        <SettingsDialog
          open
          onClose={noop}
          onUsageLogin={noop}
          onOpenPane={noop}
          actions={{} as AppActions}
          updates={{} as UpdatesModel}
          auth={null}
          herdrVersion={null}
          security={{} as SecurityFacts}
          onEnableNotifications={async () => ({ ok: true }) as never}
          saveError={null}
          savePaused={false}
          saveRetrying={false}
          onRetrySave={noop}
        />
      </SettingsProvider>,
    );
    await flush();
  };

  const openTab = async (id: string) => {
    const tab = page.container.querySelector<HTMLButtonElement>(`[data-settings-page="${id}"]`);
    expect(tab).not.toBeNull();
    await act(async () => { tab!.click(); });
    await flush();
  };

  const panel = (): HTMLElement =>
    page.container.querySelector<HTMLElement>("#settings-panel") ?? page.container;

  it("lists api-pool immediately after models in SETTINGS_PAGES and palette entries (CH-20/CH-21)", () => {
    const ids = SETTINGS_PAGES.map((entry) => entry.id);
    const modelsIndex = ids.indexOf("models");
    expect(modelsIndex).toBeGreaterThanOrEqual(0);
    expect(ids[modelsIndex + 1]).toBe("api-pool");
    const apiPoolPage = SETTINGS_PAGES[modelsIndex + 1]!;
    expect(apiPoolPage.group).toBe("agents");
    expect(apiPoolPage.icon).toBeDefined();

    const entries = settingsPageEntries((key, vars) => translate("en", key, vars));
    const entryIds = entries.map((entry) => entry.id);
    const modelsEntryIndex = entryIds.indexOf("models");
    expect(modelsEntryIndex).toBeGreaterThanOrEqual(0);
    expect(entryIds[modelsEntryIndex + 1]).toBe("api-pool");
    expect(entries[modelsEntryIndex + 1]!.label).toBe("API Pool");
  });

  it("permissions renders the CodingHub permissions page without the Ovis per-agent tier table (CH-22)", async () => {
    await mount();
    await openTab("permissions");
    expect(page.container.querySelector('[data-ch-permissions-page="1"]')).not.toBeNull();
    const bodyText = panel().textContent ?? "";
    expect(bodyText).toContain("默认全权限");
    expect(bodyText).not.toContain("Permission mode");
    expect(bodyText).not.toContain("Sandbox and approvals");
  });

  it("models renders the CodingHub models page with the omp greyed note and backup note (CH-22)", async () => {
    await mount();
    await openTab("models");
    expect(page.container.querySelector('[data-ch-models-page="1"]')).not.toBeNull();
    expect(panel().querySelector('[data-model-omp-note="1"]')).not.toBeNull();
    const bodyText = panel().textContent ?? "";
    // 语言随宿主 navigator（en-US 环境为英文词典）：双语兼容断言文案存在性，不绑死单一语言。
    expect(bodyText.includes("omp 不支持默认运行设置") || bodyText.includes("omp does not support default runtime settings")).toBe(true);
    expect(bodyText.includes(BACKUP_NOTE) || bodyText.includes("Modifies this agent's native and all official-auth replica config files (API replicas untouched), with an automatic backup first")).toBe(true);
    expect(panel().querySelector("[data-model-backup-note]")).not.toBeNull();
  });

  it("api-pool renders CodingHubApiPoolPage (CH-20/CH-21/CH-22)", async () => {
    await mount();
    await openTab("api-pool");
    expect(page.container.querySelector('[data-ch-api-pool-page="1"]')).not.toBeNull();
    expect(panel().textContent ?? "").toMatch(/api pool/i);
  });

  it("usage renders the CodingHub usage table without Ovis in-settings login or status-line install switch (CH-22)", async () => {
    await mount();
    await openTab("usage");
    expect(page.container.querySelector('[data-ch-usage-page="1"]')).not.toBeNull();
    expect(panel().querySelector("[data-ch-usage-auth]")).not.toBeNull();
    const bodyText = panel().textContent ?? "";
    expect(bodyText).not.toContain("Sign in again");
    expect(bodyText).not.toContain("Start sign-in");
    expect(bodyText).not.toContain("Read Claude's limits from its status line");
    expect(bodyText).not.toContain("从 Claude 状态栏读取");
    expect(panel().querySelector(".usage-sign-in-again")).toBeNull();
  });

  it("agents renders CodingHubAgentsPage and keeps the CH-18 rotate settings block (CH-22)", async () => {
    await mount();
    await openTab("agents");
    expect(page.container.querySelector('[data-ch-agents="1"]')).not.toBeNull();
    expect(page.container.querySelector('[data-ch-rotate-settings="1"]')).not.toBeNull();
  });

  it("agents/permissions/models/usage tabs never render Ovis AgentsSettings permission rows (C572-1)", async () => {
    await mount();
    for (const id of ["permissions", "models", "usage", "agents"]) {
      await openTab(id);
      const bodyText = panel().textContent ?? "";
      expect(bodyText).not.toContain("Permission mode");
      expect(bodyText).not.toContain("Sandbox and approvals");
      expect(panel().querySelector("#settings-claude-launch-mode")).toBeNull();
      expect(panel().querySelector("#settings-codex-launch-mode")).toBeNull();
    }
  });

  it("CommandPalette offers no New/Open worktree actions (CH-26)", async () => {
    const tui = appLayoutOf({ version: "0.9.5", protocol: 22 });
    const ws = (id: string, linked: boolean): WorkspaceInfo => ({
      workspace_id: id, label: id, active_tab_id: `${id}:t1`, number: 1, tab_count: 1, pane_count: 1,
      focused: false, agent_status: "idle",
      worktree: { repo_key: "r", repo_name: "r", repo_root: "/r", checkout_path: linked ? "/r-wt" : "/r", is_linked_worktree: linked } as WorkspaceInfo["worktree"],
    });
    const pane = (id: string, workspaceId: string, tabId: string): PaneInfo =>
      ({ pane_id: id, workspace_id: workspaceId, tab_id: tabId, terminal_id: `${id}:term`, revision: 1, focused: false, agent_status: "idle" });
    const snap: SessionSnapshot = {
      protocol: 22, version: "test", agents: [], layouts: [],
      workspaces: [ws("w1", false), ws("w2", false)],
      tabs: [
        { tab_id: "w1:t1", workspace_id: "w1", label: "", number: 1, pane_count: 1, focused: true, agent_status: "idle" },
        { tab_id: "w2:t1", workspace_id: "w2", label: "", number: 1, pane_count: 1, focused: false, agent_status: "idle" },
      ],
      panes: [pane("p1", "w1", "w1:t1"), pane("p3", "w2", "w2:t1")],
    };
    const machines: Machine[] = [{ id: "local", name: "Host", kind: "local", enabled: true, state: "connected", error: null, snapshot: snap }];
    const paletteActions = new Proxy(
      { splitPane: null, zoomPane: null, enableNotifications: null, openFiles: null, reopenPanel: null, lock: null, openLocalPage: null, closeTab: null, openWorktree: () => {} },
      { get: (own, key) => (key in own ? own[key as keyof typeof own] : () => {}) },
    ) as unknown as AppActions;
    await page.render(
      <SettingsProvider>
        <AppLayoutContext.Provider value={tui}>
          <CommandPalette open initialQuery=">" onClose={() => {}} machines={machines} onSelect={() => {}} snapshot={snap} online selectedPaneId="p1" view="chat" actions={paletteActions} />
        </AppLayoutContext.Provider>
      </SettingsProvider>,
    );
    await flush();
    const listed = [...page.container.querySelectorAll('[class="menu-item-main"]')]
      .filter((node) => node.childNodes.length === 1 && node.firstChild?.nodeType === 3)
      .map((node) => node.textContent ?? "");
    // sanity: the actions-only list did render (New tab kept, Ovis New workspace & worktree entries hidden by CH-26/C573)
    expect(listed).toContain("New tab");
    expect(listed).not.toContain("New workspace");
    expect(listed).not.toContain("New worktree");
    expect(listed).not.toContain("Open worktree…");
    expect(page.container.textContent ?? "").not.toContain("New workspace");
    expect(page.container.textContent ?? "").not.toContain("New worktree");
    expect(page.container.textContent ?? "").not.toContain("Open worktree");
  });

  it("Sidebar workspace menu offers no new-worktree/open-worktree items (CH-27)", async () => {
    setSidebarPins([]);
    Object.defineProperties(page.window, {
      innerWidth: { configurable: true, value: 1280 },
      innerHeight: { configurable: true, value: 800 },
      requestAnimationFrame: { configurable: true, value: () => 1 },
      cancelAnimationFrame: { configurable: true, value: () => {} },
    });
    Object.defineProperty(page.window.navigator, "platform", { configurable: true, value: "Linux" });
    Object.defineProperty(page.window.document, "visibilityState", { configurable: true, value: "visible" });
    for (const key of ["Node", "CustomEvent"] as const) {
      descriptors.set(key, Object.getOwnPropertyDescriptor(globalThis, key));
      Object.defineProperty(globalThis, key, { configurable: true, writable: true, value: (page.window as unknown as Record<string, unknown>)[key] });
    }
    const tui = appLayoutOf({ version: "0.9.5", protocol: 22 });
    const sbWorktree = (linked: boolean) => ({ is_linked_worktree: linked, repo_key: "r", repo_name: "r", checkout_path: "/test-project" }) as WorkspaceInfo["worktree"];
    const sbWorkspace = (id: string, tree: WorkspaceInfo["worktree"] = null): WorkspaceInfo =>
      ({ workspace_id: id, label: id, active_tab_id: `${id}:t`, number: 1, tab_count: 1, pane_count: 1, focused: false, agent_status: "idle", worktree: tree });
    const workspaces = [sbWorkspace("root", sbWorktree(false)), sbWorkspace("child", sbWorktree(true))];
    const snap: SessionSnapshot = {
      protocol: 22, version: "test", workspaces, layouts: [], agents: [],
      tabs: workspaces.map((w) => ({ tab_id: w.active_tab_id, workspace_id: w.workspace_id, label: w.label, number: 1, pane_count: 1, focused: false, agent_status: "idle" })),
      panes: workspaces.map((w) => ({ pane_id: `${w.workspace_id}:p`, workspace_id: w.workspace_id, tab_id: w.active_tab_id, terminal_id: `${w.workspace_id}:term`, revision: 1, focused: false, agent_status: "idle" })),
    };
    const sidebarActions = new Proxy({}, { get: () => () => {} }) as unknown as AppActions;
    await page.render(
      <SettingsProvider>
        <SidebarFilterProvider value={{ filter: inactiveSidebarFilter(), reportBranches: () => {} }}>
          <AppLayoutContext.Provider value={tui}>
            <ReorderContext.Provider value={new ReorderCoordinator()}>
              <Sidebar snapshot={snap} online={false} selectedPaneId="root:p" actions={sidebarActions} />
            </ReorderContext.Provider>
          </AppLayoutContext.Provider>
        </SidebarFilterProvider>
      </SettingsProvider>,
    );
    await flush();
    await act(async () => { page.one('[aria-label="More for root"]').click(); });
    const menuItems = [...page.window.document.querySelectorAll(".row-menu button[data-item]")].map((item) => item.getAttribute("data-item"));
    // sanity: the workspace menu did render its other items
    expect(menuItems).toContain("close");
    expect(menuItems).not.toContain("new-worktree");
    expect(menuItems).not.toContain("open-worktree");
    expect(page.window.document.body.textContent ?? "").not.toContain("New worktree");
    expect(page.window.document.body.textContent ?? "").not.toContain("Open worktree");
  });

  const mountNewSession = async () => {
    page.window.localStorage.setItem("ovis:new-session-agent", "claude");
    const created: string[] = [];
    await page.render(
      <SettingsProvider>
        <NewSessionDialog open defaultCwd="/tmp/proj" onClose={() => {}} onCreated={(paneId) => { created.push(paneId); }} />
      </SettingsProvider>,
    );
    await flush();
    return created;
  };

  const submitNewSession = async () => {
    const form = page.container.querySelector("form");
    expect(form).not.toBeNull();
    await act(async () => { form!.dispatchEvent(new page.window.Event("submit", { bubbles: true, cancelable: true }) as unknown as Event); });
    await flush();
  };

  const agentArgsOf = (body: Record<string, unknown>): string[] => {
    const agent = body.agent as { kind?: string; args?: string[] } | null;
    return agent?.args ?? [];
  };

  it("NewSessionDialog shows 跟随默认（model · thinking） and passes no --model/--effort until edited (CH-28)", async () => {
    runtimeSettingsByAgent = { claude: { defaultModel: "claude-sonnet-4-6", defaultThinkingLevel: "high" } };
    await mountNewSession();
    const modelInput = page.container.querySelector<HTMLInputElement>("#new-session-model");
    expect(modelInput).not.toBeNull();
    expect(modelInput!.value).toBe("");
    expect(modelInput!.getAttribute("placeholder")).toBe("跟随默认（claude-sonnet-4-6 · high）");
    const effortSelect = page.container.querySelector<HTMLSelectElement>("#new-session-effort");
    expect(effortSelect).not.toBeNull();
    expect(effortSelect!.value).toBe("");
    expect(effortSelect!.querySelector('option[value=""]')?.textContent).toBe("跟随默认（claude-sonnet-4-6 · high）");

    // direct submit: the fetched defaults are display-only, never launch arguments
    await submitNewSession();
    expect(createdBodies.length).toBe(1);
    expect((createdBodies[0]!.agent as { kind?: string }).kind).toBe("claude");
    const untouchedArgs = agentArgsOf(createdBodies[0]!);
    expect(untouchedArgs).not.toContain("--model");
    expect(untouchedArgs).not.toContain("--effort");
    expect(untouchedArgs.join(" ")).not.toContain("claude-sonnet-4-6");

    // manual edits only now become launch arguments
    await page.type(modelInput!, "opus");
    const effortNow = page.container.querySelector<HTMLSelectElement>("#new-session-effort")!;
    const selectProto = (page.window as unknown as { HTMLSelectElement: { prototype: HTMLSelectElement } }).HTMLSelectElement.prototype;
    await act(async () => {
      Object.getOwnPropertyDescriptor(selectProto, "value")!.set!.call(effortNow, "high");
      effortNow.dispatchEvent(new page.window.Event("input", { bubbles: true }) as unknown as Event);
      effortNow.dispatchEvent(new page.window.Event("change", { bubbles: true }) as unknown as Event);
    });
    await flush();
    expect(modelInput!.value).toBe("opus");
    expect(effortNow.value).toBe("high");
    await submitNewSession();
    expect(createdBodies.length).toBe(2);
    const editedArgs = agentArgsOf(createdBodies[1]!);
    expect(editedArgs).toContain("--model");
    expect(editedArgs).toContain("opus");
    expect(editedArgs).toContain("--effort");
    expect(editedArgs).toContain("high");
  });

  it("NewSessionDialog shows plain 跟随默认 when the agent has no CodingHub defaults (CH-28)", async () => {
    runtimeSettingsByAgent = {};
    await mountNewSession();
    const modelInput = page.container.querySelector<HTMLInputElement>("#new-session-model");
    expect(modelInput).not.toBeNull();
    expect(modelInput!.value).toBe("");
    expect(modelInput!.getAttribute("placeholder")).toBe("跟随默认");
    const effortSelect = page.container.querySelector<HTMLSelectElement>("#new-session-effort");
    expect(effortSelect!.querySelector('option[value=""]')?.textContent).toBe("跟随默认");
  });

  it("hides Ovis New workspace buttons behind HIDE_UPSTREAM.ovisNewWorkspace (CH-29/CH-30/C573)", async () => {
    const { HIDE_UPSTREAM } = await import("../config.ts");
    expect(HIDE_UPSTREAM.ovisNewWorkspace).toBe(true);
    expect(HIDE_UPSTREAM.newWorktree).toBe(true);
  });

  it("CommandPalette hides earlier-sessions row while the PC is disconnected (C575-4)", async () => {
    const tui = appLayoutOf({ version: "0.9.5", protocol: 22 });
    const snap: SessionSnapshot = {
      protocol: 22, version: "test", agents: [], layouts: [],
      workspaces: [{ workspace_id: "w1", active_tab_id: "w1:t1", number: 1, label: "w1", tab_count: 1, pane_count: 1, focused: true, agent_status: "idle" }],
      tabs: [{ tab_id: "w1:t1", workspace_id: "w1", label: "", number: 1, pane_count: 1, focused: true, agent_status: "idle" }],
      panes: [{ pane_id: "p1", workspace_id: "w1", tab_id: "w1:t1", terminal_id: "term-p1", revision: 1, focused: true, agent_status: "idle" }],
    };
    const machines: Machine[] = [{ id: "local", name: "Host", kind: "local", enabled: true, state: "disconnected", error: null, snapshot: snap }];
    const paletteActions = new Proxy(
      { splitPane: null, zoomPane: null, enableNotifications: null, openFiles: null, reopenPanel: null, lock: null, openLocalPage: null, closeTab: null, openWorktree: () => {} },
      { get: (own, key) => (key in own ? own[key as keyof typeof own] : () => {}) },
    ) as unknown as AppActions;
    await page.render(
      <SettingsProvider>
        <AppLayoutContext.Provider value={tui}>
          <CommandPalette open initialQuery=">" onClose={() => {}} machines={machines} onSelect={() => {}} snapshot={snap} online={false} selectedPaneId="p1" view="chat" actions={paletteActions} />
        </AppLayoutContext.Provider>
      </SettingsProvider>,
    );
    await flush();
    expect(page.container.textContent ?? "").not.toContain("Earlier sessions");
    expect(page.container.textContent ?? "").not.toContain("New worktree");
  });

  it("Sidebar still lets a workspace holding a locked pinned agent close and delete (#2432 / C575-1, erratum 5)", async () => {
    setSidebarPins(["local:locked-ws:p"]);
    Object.defineProperties(page.window, {
      innerWidth: { configurable: true, value: 1280 },
      innerHeight: { configurable: true, value: 800 },
      requestAnimationFrame: { configurable: true, value: () => 1 },
      cancelAnimationFrame: { configurable: true, value: () => {} },
    });
    Object.defineProperty(page.window.navigator, "platform", { configurable: true, value: "Linux" });
    Object.defineProperty(page.window.document, "visibilityState", { configurable: true, value: "visible" });
    for (const key of ["Node", "CustomEvent"] as const) {
      descriptors.set(key, Object.getOwnPropertyDescriptor(globalThis, key));
      Object.defineProperty(globalThis, key, { configurable: true, writable: true, value: (page.window as unknown as Record<string, unknown>)[key] });
    }
    const tui = appLayoutOf({ version: "0.9.5", protocol: 22 });
    const wsLocked: WorkspaceInfo = {
      workspace_id: "locked-ws",
      label: "locked-ws",
      active_tab_id: "locked-ws:t",
      number: 1,
      tab_count: 1,
      pane_count: 1,
      focused: false,
      agent_status: "idle",
      worktree: { is_linked_worktree: true, repo_key: "r", repo_name: "r", checkout_path: "/tmp/locked-ws", repo_root: "/tmp/locked-ws" },
    };
    const snap: SessionSnapshot = {
      protocol: 22,
      version: "test",
      workspaces: [wsLocked],
      layouts: [],
      agents: [],
      tabs: [{ tab_id: "locked-ws:t", workspace_id: "locked-ws", label: "locked-ws", number: 1, pane_count: 1, focused: false, agent_status: "idle" }],
      panes: [{ pane_id: "locked-ws:p", workspace_id: "locked-ws", tab_id: "locked-ws:t", terminal_id: "locked-ws:term", revision: 1, focused: false, agent_status: "idle" }],
    };
    const sidebarActions = new Proxy({}, { get: () => () => {} }) as unknown as AppActions;
    // Enable agentLocks via localStorage so the pinned agent is locked; it can still close and delete its workspace
    page.window.localStorage.setItem("ovis:settings", JSON.stringify({ agentLocks: true, lockedAgents: ["local:locked-ws:p"] }));
    await page.render(
      <SettingsProvider>
        <SidebarFilterProvider value={{ filter: inactiveSidebarFilter(), reportBranches: () => {} }}>
          <AppLayoutContext.Provider value={tui}>
            <ReorderContext.Provider value={new ReorderCoordinator()}>
              <Sidebar snapshot={snap} online selectedPaneId="locked-ws:p" actions={sidebarActions} />
            </ReorderContext.Provider>
          </AppLayoutContext.Provider>
        </SidebarFilterProvider>
      </SettingsProvider>,
    );
    await flush();
    await act(async () => { page.one('[aria-label="More for locked-ws"]').click(); });
    const menuItems = [...page.window.document.querySelectorAll(".row-menu button[data-item]")].map((item) => item.getAttribute("data-item"));
    expect(menuItems).toContain("close");
    expect(menuItems).toContain("delete-worktree");
    setSidebarPins([]);
    window.localStorage.removeItem("ovis:settings");
  });
});
