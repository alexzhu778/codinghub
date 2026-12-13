import { afterEach, beforeEach, describe, expect, it } from "bun:test";
import { act, createElement } from "react";

import { openPage, reactProps, type Page } from "../../../lib/page.fixture.ts";
import { SettingsProvider } from "../../../lib/settings.ts";
import { loginPoller } from "../../login/loginPoller.ts";
import { CodingHubAgentsPage } from "./CodingHubAgentsPage.tsx";

interface RecordedCall {
  url: string;
  method: string;
  body: Record<string, unknown> | null;
}

function jsonResponse(payload: unknown, status = 200): Response {
  return new Response(JSON.stringify(payload), {
    status,
    headers: { "Content-Type": "application/json" },
  });
}

function makeProfiles(): Array<Record<string, unknown>> {
  return [
    {
      id: "builtin-host-claude",
      agent: "claude",
      name: "宿主默认",
      authKind: "oauth",
      isHostDefault: true,
      credentialHint: "host@example.com",
      lastCheckStatus: "valid",
      accountDir: "/home/test/.claude",
    },
    {
      id: "claude-copy-1",
      agent: "claude",
      name: "副号A",
      authKind: "oauth",
      credentialHint: "copy@example.com",
      lastCheckStatus: "warning",
      accountDir: "/tmp/claude-copy1",
    },
    {
      id: "claude-api-1",
      agent: "claude",
      name: "Claude API 卡",
      authKind: "api_key",
      notes: "managed-by: api-pool:pool-1",
      isActiveDefault: true,
      model: "glm-5.4",
      runtimeSettings: { defaultModel: "glm-5.4" },
    },
    {
      id: "claude-api-2",
      agent: "claude",
      name: "Claude API 二号",
      authKind: "api_key",
      notes: "managed-by: api-pool:pool-1",
      isActiveDefault: false,
      model: "retired-model",
      runtimeSettings: { defaultModel: "retired-model" },
    },
    {
      id: "codex-api-1",
      agent: "codex",
      name: "Codex API 卡",
      authKind: "api_key",
      notes: "managed-by: api-pool:pool-1",
      isActiveDefault: true,
      model: "glm-5.4",
      runtimeSettings: { defaultModel: "glm-5.4" },
    },
    {
      id: "codex-manual-host",
      agent: "codex",
      name: "手动原生",
      authKind: "oauth",
      isHostDefault: true,
      credentialHint: "manual@example.com",
      accountDir: "/home/test/.codex",
    },
    {
      id: "builtin-host-antigravity",
      agent: "antigravity",
      name: "Agy 宿主",
      authKind: "oauth",
      isHostDefault: true,
      accountDir: "/home/test",
    },
    {
      id: "copilot-1",
      agent: "copilot",
      name: "Copilot 账户",
      authKind: "oauth",
      credentialHint: "copilot@example.com",
    },
    {
      id: "opencode-1",
      agent: "opencode",
      name: "OpenCode 账户",
      authKind: "live_snapshot",
    },
    {
      id: "kimi-api-old",
      agent: "kimi",
      name: "Kimi 历史 API 卡",
      authKind: "api_key",
    },
    {
      id: "copilot-api-old",
      agent: "copilot",
      name: "Copilot 历史 API 卡",
      authKind: "api_key",
    },
    {
      id: "muse-api-old",
      agent: "muse",
      name: "Muse 历史 API 卡",
      authKind: "api_key",
    },
    {
      id: "omp-1",
      agent: "omp",
      name: "OMP 旧档案",
      authKind: "api_key",
    },
    {
      id: "zcode-1",
      agent: "zcode",
      name: "ZCode 档案",
      authKind: "oauth",
    },
  ];
}

describe("CodingHubAgentsPage (Stage 135 S1b + Stage 136 S2.2)", () => {
  const descriptors = new Map<string, PropertyDescriptor | undefined>();
  let page: Page;
  let calls: RecordedCall[];
  let events: string[];
  let profilesData: Array<Record<string, unknown>>;
  let poolEntriesData: Array<Record<string, unknown>>;
  let ompProvidersData: Array<Record<string, unknown>>;
  let runtimeSettingsData: Record<string, Record<string, unknown>>;
  let profileDetailsData: Record<string, Record<string, unknown>>;
  let poolShould404: boolean;
  let loginTerminalBody: Record<string, unknown>;
  let apiEnvData: Record<
    string,
    {
      agent: string;
      mountedProfileId: string | null;
      mountedName: string | null;
      sessions: Array<Record<string, unknown>>;
    }
  >;
  let piLoginShould409: boolean;
  let piAuthCheckQueue: Array<Record<string, unknown>>;
  let enginesPayload: unknown;
  let enginesShouldFail: boolean;

  beforeEach(() => {
    loginPoller.resetForTests();
    page = openPage("https://codinghub.example/");
    page.window.localStorage.setItem(
      "ovis:settings",
      JSON.stringify({ language: "zh" }),
    );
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
    calls = [];
    events = [];
    profilesData = makeProfiles();
    poolEntriesData = [
      {
        id: "pool-1",
        name: "Pool One",
        vendorId: "glm",
        endpointId: "coding-cn",
        provider: "glm",
        models: ["glm-5.4", "glm-5.3-flash"],
        customUrls: null,
      },
      {
        id: "pool-2",
        name: "Pool Two",
        vendorId: "custom",
        endpointId: "manual",
        provider: "custom",
        models: ["custom-model"],
        customUrls: {
          anthropic: "https://custom.example/anthropic",
          openai: "https://custom.example/v1",
        },
      },
      {
        id: "pool-3",
        name: "Pool Three",
        vendorId: "deepseek",
        endpointId: "official",
        provider: "deepseek",
        models: ["deepseek-flash"],
        customUrls: null,
      },
      {
        id: "pool-4",
        name: "Pool Four",
        vendorId: "custom",
        endpointId: "manual",
        provider: "custom",
        models: ["custom-four-model"],
        customUrls: { anthropic: "https://custom4.example/anthropic" },
      },
    ];
    ompProvidersData = [
      { providerId: "openai", displayName: "OpenAI", authType: "api_key", disabled: false, configuredModels: [] },
      { providerId: "anthropic", displayName: "Anthropic", authType: "oauth", disabled: false, configuredModels: [] },
    ];
    poolShould404 = false;
    loginTerminalBody = { paneId: "pane-login-1" };
    apiEnvData = {
      claude: {
        agent: "claude",
        mountedProfileId: "claude-api-1",
        mountedName: "Claude API 卡",
        sessions: [],
      },
      codex: {
        agent: "codex",
        mountedProfileId: null,
        mountedName: null,
        sessions: [],
      },
    };
    piLoginShould409 = false;
    piAuthCheckQueue = [];
    enginesShouldFail = false;
    enginesPayload = {
      engines: Object.fromEntries(
        ["claude", "codex", "antigravity", "grok", "muse", "kimi", "opencode", "pi", "omp", "copilot", "gemini", "devin"].map(
          (id) => [id, { binary: id, installed: true }],
        ),
      ),
    };
    runtimeSettingsData = {
      "claude-api-1": {
        runtimeSettings: {
          defaultModel: "glm-5.4",
          defaultThinkingLevel: "high",
          subagentModel: "glm-5.3-flash",
          subagentThinkingLevel: "low",
          autoCompactEnabled: true,
          autoCompactTriggerTokens: 800000,
        },
        capabilities: {
          supportsDefaultModel: true,
          supportsGlobalThinking: true,
          supportsSubagentModel: true,
          supportsSubagentThinking: true,
          supportsAutoCompactToggle: true,
          supportsAutoCompactTrigger: true,
          thinkingLevels: ["low", "medium", "high"],
          subagentThinkingLevels: ["low", "high"],
        },
        availableModels: [{ id: "glm-5.4" }, { id: "glm-5.3-flash" }, { id: "runtime-only-model" }],
      },
      "claude-api-2": {
        runtimeSettings: { defaultModel: "retired-model" },
        capabilities: {},
        availableModels: [],
      },
      "codex-api-1": {
        runtimeSettings: {
          defaultModel: "glm-5.4",
          defaultThinkingLevel: "high",
          subagentModel: "glm-5.3-flash",
          subagentThinkingLevel: "low",
          autoCompactEnabled: false,
          autoCompactTriggerTokens: 100000,
        },
        capabilities: {
          supportsDefaultModel: true,
          supportsGlobalThinking: true,
          supportsSubagentModel: false,
          supportsSubagentThinking: false,
          supportsAutoCompactToggle: true,
          supportsAutoCompactTrigger: false,
          thinkingLevels: ["low", "high"],
          subagentThinkingLevels: ["low"],
        },
        availableModels: [{ id: "glm-5.4" }, { id: "glm-5.3-flash" }],
      },
    };
    profileDetailsData = {
      "claude-api-1": {
        providerOptions: {
          claudeOpusModel: "glm-5.4",
          claudeSonnetModel: "glm-5.3-flash",
          claudeHaikuModel: "glm-5.3-flash",
          claudeFableModel: "glm-5.4",
          claudeEnable1mSuffix: "true",
          claudeAuthMode: "auth_token",
          keepToken: "keep",
        },
      },
    };

    descriptors.set("fetch", Object.getOwnPropertyDescriptor(globalThis, "fetch"));
    globalThis.fetch = (async (input: string | URL | Request, init?: RequestInit) => {
      const url = typeof input === "string" ? input : input instanceof URL ? input.href : input.url;
      const method = init?.method ?? "GET";
      const body = init?.body ? (JSON.parse(String(init.body)) as Record<string, unknown>) : null;
      calls.push({ url, method, body });

      if (method === "GET" && url === "/_panel/api/v1/system/engines") {
        if (enginesShouldFail) return jsonResponse({ error: "engines boom" }, 500);
        return jsonResponse(enginesPayload);
      }
      if (method === "GET" && url === "/_panel/api/v1/profiles") {
        return jsonResponse(profilesData);
      }
      if (method === "GET" && url === "/_panel/api/v1/api-pool") {
        if (poolShould404) return jsonResponse({ error: "not found" }, 404);
        return jsonResponse({
          pool: poolEntriesData,
          bindings: { claude: ["pool-1"], pi: ["pool-2"] },
        });
      }
      if (method === "GET" && url === "/_panel/api/v1/agents/omp/providers") {
        return jsonResponse({ providers: ompProvidersData, configSummary: { modelRoles: {}, enabledModels: [] } });
      }
      if (method === "POST" && url === "/_panel/api/v1/profiles/accounts") {
        const agent = String(body?.agent ?? "");
        if (body?.mode === "host_default") {
          return jsonResponse({
            profile: {
              id: `new-host-${agent}`,
              agent,
              name: "新建原生",
              authKind: "oauth",
              accountDir: `/tmp/${agent}-host`,
            },
          });
        }
        return jsonResponse({
          profile: {
            id: `new-copy-${String(body?.name ?? "")}`,
            agent,
            name: String(body?.name ?? ""),
            authKind: "oauth",
            accountDir: `/tmp/${agent}-copy`,
          },
        });
      }
      const apiEnvMatch = url.match(
        /^\/_panel\/api\/v1\/agents\/(claude|codex)\/api-environment$/,
      );
      if (method === "GET" && apiEnvMatch) {
        const agent = decodeURIComponent(apiEnvMatch[1]!);
        const env = apiEnvData[agent];
        if (!env) return jsonResponse({ error: "not found" }, 404);
        return jsonResponse(env);
      }
      const apiEnvMountMatch = url.match(
        /^\/_panel\/api\/v1\/agents\/(claude|codex)\/api-environment\/mount$/,
      );
      if (method === "POST" && apiEnvMountMatch) {
        const agent = decodeURIComponent(apiEnvMountMatch[1]!);
        const profileId = String(body?.profileId ?? "");
        const profile = profilesData.find((entry) => entry.id === profileId);
        const current = apiEnvData[agent] ?? {
          agent,
          mountedProfileId: null,
          mountedName: null,
          sessions: [],
        };
        apiEnvData[agent] = {
          ...current,
          mountedProfileId: profileId !== "" ? profileId : null,
          mountedName:
            profileId !== ""
              ? ((profile?.name as string | undefined) ?? profileId)
              : null,
        };
        return jsonResponse({ ok: true, ...apiEnvData[agent] });
      }
      if (method === "POST" && url === "/_panel/api/v1/agents/pi/login-terminal") {
        events.push(`login-terminal:${url}`);
        if (piLoginShould409 && body?.confirmReplace !== true) {
          return jsonResponse({ error: "api key exists", authType: "api_key" }, 409);
        }
        return jsonResponse({
          paneId: "pane-pi-login",
          provider: String(body?.provider ?? ""),
          authType: "oauth",
        });
      }
      if (method === "GET" && url.startsWith("/_panel/api/v1/agents/pi/auth-check")) {
        const next = piAuthCheckQueue.length > 0 ? piAuthCheckQueue.shift()! : { status: "ready", authType: "oauth" };
        return jsonResponse(next);
      }
      if (method === "POST" && url.includes("/login-terminal")) {
        events.push(`login-terminal:${url}`);
        return jsonResponse(loginTerminalBody);
      }
      if (method === "POST" && url.endsWith("/check")) {
        return jsonResponse({ ok: true, status: "valid", message: "检测通过" });
      }
      if (method === "DELETE" && url.startsWith("/_panel/api/v1/profiles/")) {
        const deletedId = decodeURIComponent(
          url.replace("/_panel/api/v1/profiles/", "").split("?")[0]!,
        );
        for (const env of Object.values(apiEnvData)) {
          if (env.mountedProfileId === deletedId) {
            env.mountedProfileId = null;
            env.mountedName = null;
          }
        }
        return jsonResponse({ ok: true });
      }
      if (method === "POST" && url === "/_panel/api/v1/api-pool/bind") {
        return jsonResponse({ ok: true });
      }
      if (method === "POST" && url === "/_panel/api/v1/api-pool/agent-entries") {
        const agent = String(body?.agent ?? "");
        const poolId = String(body?.poolId ?? "");
        const created = {
          id: `api-entry-${agent}-${poolId}`,
          agent,
          name: `${poolId} API 卡`,
          authKind: "api_key",
          notes: `managed-by: api-pool:${poolId}`,
          isActiveDefault: false,
        };
        profilesData = [...profilesData, created];
        return jsonResponse({ ok: true, profile: created });
      }
      const activateMatch = url.match(/^\/_panel\/api\/v1\/profiles\/([^/]+)\/activate$/);
      if (method === "POST" && activateMatch) {
        const id = decodeURIComponent(activateMatch[1]!);
        const target = profilesData.find((entry) => entry.id === id);
        if (target) {
          for (const entry of profilesData) {
            if (entry.agent === target.agent) entry.isActiveDefault = entry.id === id;
          }
        }
        return jsonResponse({ ok: true });
      }
      const runtimeMatch = url.match(/^\/_panel\/api\/v1\/profiles\/([^/]+)\/runtime-settings$/);
      if (runtimeMatch && method === "GET") {
        const id = decodeURIComponent(runtimeMatch[1]!);
        return jsonResponse(runtimeSettingsData[id] ?? { runtimeSettings: {}, capabilities: {}, availableModels: [] });
      }
      if (runtimeMatch && method === "PUT") {
        const id = decodeURIComponent(runtimeMatch[1]!);
        profilesData = profilesData.map((entry) =>
          entry.id === id ? { ...entry, runtimeSettings: body ?? {} } : entry,
        );
        return jsonResponse({ ok: true });
      }
      if (method === "GET" && url === "/_panel/api/v1/agents/pi/global-runtime-settings") {
        return jsonResponse({
          runtimeSettings: { defaultModel: "pool-2/model-two", subagentModel: "pool-2/sub-model" },
          availableModels: [],
          capabilities: {},
        });
      }
      const profileIdMatch = url.match(/^\/_panel\/api\/v1\/profiles\/([^/]+)$/);
      if (profileIdMatch && method === "GET") {
        const id = decodeURIComponent(profileIdMatch[1]!);
        const found = profilesData.find((entry) => entry.id === id);
        if (!found) return jsonResponse({ error: "not found" }, 404);
        return jsonResponse({ ...found, ...(profileDetailsData[id] ?? {}) });
      }
      if (profileIdMatch && method === "PUT") {
        return jsonResponse({ ok: true });
      }
      return jsonResponse({ ok: false, error: `unexpected ${method} ${url}` }, 404);
    }) as unknown as typeof fetch;
  });

  afterEach(async () => {
    loginPoller.resetForTests();
    await page.close();
    for (const [key, descriptor] of descriptors) {
      if (descriptor) Object.defineProperty(globalThis, key, descriptor);
      else Reflect.deleteProperty(globalThis, key);
    }
    descriptors.clear();
  });

  const flush = async (ticks = 6) => {
    for (let i = 0; i < ticks; i += 1) {
      await act(async () => {
        await new Promise((r) => setTimeout(r, 0));
      });
    }
  };

  const renderPage = async (watching = false) => {
    await page.render(
      createElement(SettingsProvider, {
        children: createElement(CodingHubAgentsPage, {
          watching,
          onOpenPane: (paneId: string) => {
            events.push(`openPane:${paneId}`);
          },
          onCloseSettings: () => {
            events.push("closeSettings");
          },
        }),
      }),
    );
    await flush();
  };

  const card = (agentId: string): HTMLElement =>
    page.container.ownerDocument.querySelector<HTMLElement>(`[data-agent-card="${agentId}"]`)!;

  const buttonsIn = (scope: Element): HTMLButtonElement[] =>
    [...scope.querySelectorAll<HTMLButtonElement>("button")];

  const buttonByText = (scope: Element, text: string): HTMLButtonElement | undefined =>
    buttonsIn(scope).find((b) => (b.textContent ?? "").trim() === text);

  const profileRow = (scope: Element, profileId: string): HTMLElement =>
    scope.querySelector<HTMLElement>(`[data-profile-row="${profileId}"]`)!;

  const click = async (button: HTMLElement) => {
    await act(async () => {
      button.click();
    });
    await flush();
  };

  /** 展开指定 agent 行（默认收起，展开后内部两分区才渲染）。 */
  const expandAgent = async (agentId: string) => {
    const toggle = page.container.ownerDocument.querySelector<HTMLElement>(`[data-expand-toggle="${agentId}"]`);
    expect(toggle).not.toBeNull();
    if (toggle!.getAttribute("aria-expanded") !== "true") {
      await click(toggle!);
    }
  };

  const agentSection = (agentId: string, section: string): HTMLElement =>
    card(agentId).querySelector<HTMLElement>(`[data-agent-section="${section}"]`)!;

  const officialSection = (agentId: string): HTMLElement => agentSection(agentId, "official-auth");

  const thirdPartySection = (agentId: string): HTMLElement =>
    agentSection(agentId, "third-party-api");

  const setSelectValue = async (sel: HTMLSelectElement, value: string) => {
    const proto = (page.window as unknown as { HTMLSelectElement: { prototype: HTMLSelectElement } })
      .HTMLSelectElement.prototype;
    await act(async () => {
      Object.getOwnPropertyDescriptor(proto, "value")!.set!.call(sel, value);
      sel.dispatchEvent(new page.window.Event("change", { bubbles: true }) as unknown as Event);
    });
    await flush();
  };

  it("renders capability-driven cards in AGENT_DISPLAY_ORDER, hides zcode, ends with Command Code grey card", async () => {
    await renderPage();
    const cardIds = [...page.container.ownerDocument.querySelectorAll<HTMLElement>("[data-agent-card]")].map(
      (el) => el.dataset.agentCard,
    );
    expect(cardIds).toEqual([
      "claude",
      "codex",
      "antigravity",
      "grok",
      "muse",
      "kimi",
      "opencode",
      "pi",
      "omp",
      "copilot",
      "gemini",
      "devin",
      "command-code",
    ]);
    expect(page.container.ownerDocument.body.textContent ?? "").not.toContain("ZCode 档案");

    await expandAgent("claude");
    const claude = card("claude");
    expect(claude.querySelector('[data-agent-section="official-auth"]')).not.toBeNull();
    expect(claude.querySelector('[data-agent-section="third-party-api"]')).not.toBeNull();
    expect(claude.querySelector('[data-section="account-api"]')).not.toBeNull();
    expect(officialSection("claude").textContent ?? "").not.toContain("Claude API 卡");
    expect(thirdPartySection("claude").textContent ?? "").toContain("Claude API 卡");

    const command = card("command-code");
    expect(command.textContent ?? "").toContain("Command Code（暂未接入）");
    expect(command.querySelectorAll("button, input, select")).toHaveLength(0);

    // 接口确实被拉取（engines 可选、profiles、api-pool、omp providers）。
    const urls = calls.map((c) => c.url);
    expect(urls).toContain("/_panel/api/v1/system/engines");
    expect(urls).toContain("/_panel/api/v1/profiles");
    expect(urls).toContain("/_panel/api/v1/api-pool");
    expect(urls).toContain("/_panel/api/v1/agents/omp/providers");
  });

  it("builtin host shows no remove button and the builtin hint; manual host is removable", async () => {
    await renderPage();
    await expandAgent("claude");
    await expandAgent("codex");
    const builtinRow = profileRow(card("claude"), "builtin-host-claude");
    expect(builtinRow.textContent ?? "").toContain("系统内置的原生位");
    expect(buttonByText(builtinRow, "移除")).toBeUndefined();
    expect(buttonByText(builtinRow, "登录原生账户")).toBeUndefined();
    expect(buttonByText(builtinRow, "检测")).toBeDefined();
    expect(buttonByText(builtinRow, "重新登录")).toBeDefined();
    expect(builtinRow.textContent ?? "").toContain("host@example.com");

    const manualRow = profileRow(card("codex"), "codex-manual-host");
    expect(buttonByText(manualRow, "移除")).toBeDefined();
    expect(manualRow.textContent ?? "").not.toContain("系统内置的原生位");
  });

  it("replica removal: confirmation shows path + copy button, no delete-directory option, DELETE keeps dir", async () => {
    await renderPage();
    await expandAgent("claude");
    let copied = "";
    const originalNavigator = globalThis.navigator;
    Object.defineProperty(globalThis, "navigator", {
      configurable: true,
      value: {
        clipboard: {
          writeText: async (text: string) => {
            copied = text;
          },
        },
      },
    });

    const row = profileRow(card("claude"), "claude-copy-1");
    await click(buttonByText(row, "移除")!);

    const dialog = page.container.ownerDocument.querySelector<HTMLElement>("[data-remove-confirm]")!;
    expect(dialog).not.toBeNull();
    expect(dialog.textContent ?? "").toContain(
      "只移除登记，账户目录保留在 /tmp/claude-copy1（含登录凭据），如需删除请自行处理。",
    );
    expect(buttonByText(dialog, "同时删除目录")).toBeUndefined();
    expect(dialog.textContent ?? "").not.toContain("同时删除目录");

    await click(buttonByText(dialog, "复制路径")!);
    Object.defineProperty(globalThis, "navigator", {
      configurable: true,
      value: originalNavigator,
    });
    expect(copied).toBe("/tmp/claude-copy1");

    await click(buttonByText(dialog, "确认移除")!);
    const deleteCall = calls.find((c) => c.method === "DELETE");
    expect(deleteCall?.url).toBe("/_panel/api/v1/profiles/claude-copy-1?keepDir=true");
    await flush();
    expect(card("claude").querySelector('[data-profile-row="claude-copy-1"]')).toBeNull();
    expect(page.container.ownerDocument.querySelector("[data-remove-confirm]")).toBeNull();
  });

  it("manual native removal also goes through confirmation and keepDir=true", async () => {
    await renderPage();
    await expandAgent("codex");
    const row = profileRow(card("codex"), "codex-manual-host");
    await click(buttonByText(row, "移除")!);
    const dialog = page.container.ownerDocument.querySelector<HTMLElement>("[data-remove-confirm]")!;
    expect(dialog.textContent ?? "").toContain("/home/test/.codex");
    await click(buttonByText(dialog, "确认移除")!);
    const deleteCall = calls.find((c) => c.method === "DELETE");
    expect(deleteCall?.url).toBe("/_panel/api/v1/profiles/codex-manual-host?keepDir=true");
  });

  it("antigravity shows the agy no-third-party-API note and no selector", async () => {
    await renderPage();
    await expandAgent("antigravity");
    const agy = card("antigravity");
    expect(agy.textContent ?? "").toContain("不提供第三方 API");
    expect(agy.querySelector("select")).toBeNull();
    expect(officialSection("antigravity")).not.toBeNull();
    expect(thirdPartySection("antigravity").textContent ?? "").toContain("不提供第三方 API");
    expect(buttonByText(thirdPartySection("antigravity"), "从 API 池添加")).toBeUndefined();
    expect(thirdPartySection("antigravity").querySelectorAll("button, input, select")).toHaveLength(0);
  });

  it("single api agents always show account-api section with api_key entries, active tag and source pool", async () => {
    await renderPage();
    await expandAgent("claude");
    await expandAgent("codex");
    await expandAgent("kimi");
    const claude = card("claude");
    const section = thirdPartySection("claude");
    expect(section).not.toBeNull();
    expect(section.getAttribute("data-section")).toBe("account-api");
    expect(section.getAttribute("data-bind-mode")).toBe("single");
    expect(section.textContent ?? "").toContain("Claude API 卡");
    expect(section.textContent ?? "").toContain("Claude API 二号");
    // 常驻 API 专用环境行：按挂载态展示（claude 已挂载 claude-api-1）。
    const claudeEnv = section.querySelector<HTMLElement>('[data-api-environment="claude"]')!;
    expect(claudeEnv).not.toBeNull();
    expect(claudeEnv.textContent ?? "").toContain("API 专用环境");
    expect(claudeEnv.textContent ?? "").toContain("当前挂载：Claude API 卡");
    expect(claudeEnv.textContent ?? "").not.toContain("个运行中的会话在用");
    expect(section.querySelector('[data-api-entry-active="claude-api-1"]')).not.toBeNull();
    expect(section.querySelector('[data-api-entry-active="claude-api-1"]')!.textContent ?? "").toContain(
      "当前挂载",
    );
    expect(section.querySelector('[data-api-entry-active="claude-api-2"]')).toBeNull();
    // D-060：摘要分开默认鉴权账户与 API 挂载，不再混用「生效」。
    expect(page.container.ownerDocument.querySelector('[data-expand-toggle="claude"]')!.textContent ?? "").toContain(
      "鉴权 2 · API 2 · 默认：宿主默认 · API 挂载：Claude API 卡",
    );
    expect(page.container.ownerDocument.querySelector('[data-expand-toggle="codex"]')!.textContent ?? "").toContain(
      "鉴权 1 · API 1 · 默认：手动原生 · API 挂载：未挂载",
    );
    const claudeApiRow = section.querySelector<HTMLElement>('[data-api-entry="claude-api-1"]')!;
    expect(claudeApiRow.textContent ?? "").toContain("当前挂载");
    expect(buttonByText(claudeApiRow, "挂载")).toBeDefined();
    expect(buttonByText(claudeApiRow, "挂载")!.disabled).toBe(true);
    const claudeApiRow2 = section.querySelector<HTMLElement>('[data-api-entry="claude-api-2"]')!;
    expect(buttonByText(claudeApiRow2, "挂载")).toBeDefined();
    expect(buttonByText(claudeApiRow2, "挂载")!.disabled).toBe(false);
    expect(section.querySelector('[data-api-entry-pool="claude-api-1"]')!.textContent ?? "").toContain("Pool One");
    expect(claude.querySelector('select[data-api-bind="claude"]')).toBeNull();
    expect(buttonByText(section, "从 API 池添加")).toBeDefined();

    // codex 未挂载：专用环境行显示未挂载，codex-api-1 即便 isActiveDefault 也不再是生效标记。
    const codexSection = thirdPartySection("codex");
    const codexEnv = codexSection.querySelector<HTMLElement>('[data-api-environment="codex"]')!;
    expect(codexEnv.textContent ?? "").toContain("API 专用环境");
    expect(codexEnv.textContent ?? "").toContain("未挂载");
    expect(codexSection.querySelector('[data-api-entry-active="codex-api-1"]')).toBeNull();
    expect(buttonByText(codexSection, "挂载")).not.toBeUndefined();

    // kimi 为 simple：无从 API 池添加按钮，历史 api_key 条目只读仅留删除。
    const kimiSection = thirdPartySection("kimi");
    expect(kimiSection).not.toBeNull();
    expect(kimiSection.textContent ?? "").toContain("请自行在 Kimi CLI 的 TUI 内登录 / 配置");
    expect(buttonByText(kimiSection, "从 API 池添加")).toBeUndefined();
    const kimiOldRow = kimiSection.querySelector<HTMLElement>('[data-api-entry="kimi-api-old"]')!;
    expect(kimiOldRow).not.toBeNull();
    expect(kimiOldRow.textContent ?? "").toContain("Kimi 历史 API 卡");
    expect(buttonByText(kimiOldRow, "删除")).toBeDefined();
    expect(buttonByText(kimiOldRow, "挂载")).toBeUndefined();
    expect(buttonByText(kimiOldRow, "设置")).toBeUndefined();
    expect(buttonByText(kimiOldRow, "添加 API 条目")).toBeUndefined();
  });

  it("auth default badge stays 生效中 while mounted API entry badge is 当前挂载 (D-060)", async () => {
    profilesData.find((p) => p.id === "builtin-host-claude")!.isActiveDefault = true;
    await renderPage();
    await expandAgent("claude");
    const builtinRow = profileRow(card("claude"), "builtin-host-claude");
    expect(builtinRow.textContent ?? "").toContain("生效中");
    expect(builtinRow.textContent ?? "").not.toContain("当前挂载");
    expect(officialSection("claude").textContent ?? "").toContain("生效中");
    expect(officialSection("claude").textContent ?? "").not.toContain("当前挂载");
    const apiRow = thirdPartySection("claude").querySelector<HTMLElement>(
      '[data-api-entry="claude-api-1"]',
    )!;
    expect(apiRow.textContent ?? "").toContain("当前挂载");
    expect(buttonByText(apiRow, "挂载")).toBeDefined();
    expect(page.container.ownerDocument.querySelector('[data-expand-toggle="claude"]')!.textContent ?? "").toContain(
      "默认：宿主默认 · API 挂载：Claude API 卡",
    );
  });

  it("add api entry: claude/codex only allow preset or protocol-url pool entries, others are disabled with hints", async () => {
    await renderPage();
    await expandAgent("claude");
    await click(buttonByText(thirdPartySection("claude"), "从 API 池添加")!);
    const dialog = page.container.ownerDocument.querySelector<HTMLElement>('[data-add-api-entry-dialog="claude"]')!;
    expect(dialog).not.toBeNull();

    // claude 可选预设池条目（pool-1 非 custom）与带 anthropic 地址的 custom 条目。
    expect(dialog.querySelector<HTMLInputElement>('input[data-add-api-pool="pool-1"]')!.disabled).toBe(false);
    expect(dialog.querySelector<HTMLInputElement>('input[data-add-api-pool="pool-2"]')!.disabled).toBe(false);
    expect(dialog.querySelector<HTMLInputElement>('input[data-add-api-pool="pool-4"]')!.disabled).toBe(false);

    const pool2 = dialog.querySelector<HTMLInputElement>('input[data-add-api-pool="pool-2"]')!;
    await click(pool2);
    await click(buttonByText(dialog, "添加 API 条目")!);
    const create = calls.find((c) => c.method === "POST" && c.url === "/_panel/api/v1/api-pool/agent-entries");
    expect(create?.body).toEqual({ agent: "claude", poolId: "pool-2" });
    await flush();
    expect(page.container.ownerDocument.querySelector('[data-add-api-entry-dialog="claude"]')).toBeNull();
    expect(thirdPartySection("claude").textContent ?? "").toContain("pool-2 API 卡");

    // codex：custom 缺 openai 地址（pool-4 仅 anthropic）时禁用并提示缺少对应协议地址。
    await expandAgent("codex");
    await click(buttonByText(thirdPartySection("codex"), "从 API 池添加")!);
    const codexDialog = page.container.ownerDocument.querySelector<HTMLElement>('[data-add-api-entry-dialog="codex"]')!;
    expect(codexDialog.querySelector<HTMLInputElement>('input[data-add-api-pool="pool-1"]')!.disabled).toBe(false);
    expect(codexDialog.querySelector<HTMLInputElement>('input[data-add-api-pool="pool-2"]')!.disabled).toBe(false);
    const pool4 = codexDialog.querySelector<HTMLInputElement>('input[data-add-api-pool="pool-4"]')!;
    expect(pool4.disabled).toBe(true);
    expect(codexDialog.querySelector('[data-add-api-disabled-reason="pool-4"]')!.textContent ?? "").toContain(
      "缺少对应协议地址",
    );
    await click(buttonByText(codexDialog, "取消")!);

    // simple 组（kimi）已收掉从 API 池添加入口，不再提供添加 API 条目。
    await expandAgent("kimi");
    expect(buttonByText(thirdPartySection("kimi"), "从 API 池添加")).toBeUndefined();
  });

  it("cc-switch activate posts api-environment/mount {profileId} and refreshes the active tag; delete confirms then DELETE keepDir=true", async () => {
    await renderPage();
    await expandAgent("claude");
    const entry2 = card("claude").querySelector<HTMLElement>('[data-api-entry="claude-api-2"]')!;
    const activateBtn = buttonByText(entry2, "挂载")!;
    expect(activateBtn.disabled).toBe(false);
    await click(activateBtn);
    const mountCall = calls.find(
      (c) => c.method === "POST" && c.url === "/_panel/api/v1/agents/claude/api-environment/mount",
    );
    expect(mountCall).toBeDefined();
    expect(mountCall?.body).toEqual({ profileId: "claude-api-2" });
    await flush();
    expect(
      calls.some((c) => c.method === "POST" && c.url === "/_panel/api/v1/profiles/claude-api-2/activate"),
    ).toBe(false);
    const section = thirdPartySection("claude");
    expect(section.querySelector('[data-api-entry-active="claude-api-2"]')).not.toBeNull();
    expect(section.querySelector('[data-api-entry-active="claude-api-1"]')).toBeNull();
    // 无运行中会话时的成功提示仅含下次启动生效。
    const notice = section.querySelector<HTMLElement>('[data-api-mount-notice="claude"]')!;
    expect(notice.textContent ?? "").toContain("下次启动的会话生效");
    expect(notice.textContent ?? "").not.toContain("仍用原来的");
    expect(page.container.ownerDocument.querySelector('[data-expand-toggle="claude"]')!.textContent ?? "").toContain(
      "默认：宿主默认 · API 挂载：Claude API 二号",
    );
    expect(
      thirdPartySection("claude").querySelector('[data-api-entry-active="claude-api-2"]')!.textContent ?? "",
    ).toContain("当前挂载");

    const entry2After = card("claude").querySelector<HTMLElement>('[data-api-entry="claude-api-2"]')!;
    await click(buttonByText(entry2After, "删除")!);
    const dialog = page.container.ownerDocument.querySelector<HTMLElement>("[data-remove-confirm]")!;
    expect(dialog).not.toBeNull();
    await click(buttonByText(dialog, "确认移除")!);
    const deleteCall = calls.find((c) => c.method === "DELETE" && c.url.includes("claude-api-2"));
    expect(deleteCall?.url).toBe("/_panel/api/v1/profiles/claude-api-2?keepDir=true");
    await flush();
    expect(card("claude").querySelector('[data-api-entry="claude-api-2"]')).toBeNull();
  });

  it("mount with running sessions shows in-use count and the still-on-previous notice", async () => {
    apiEnvData.claude = {
      agent: "claude",
      mountedProfileId: "claude-api-1",
      mountedName: "Claude API 卡",
      sessions: [
        { name: "claude-1", terminalId: "t-1", profileId: "claude-api-1", profileName: "Claude API 卡" },
        { name: "claude-2", terminalId: "t-2", profileId: "claude-api-1", profileName: "Claude API 卡" },
      ],
    };
    await renderPage();
    await expandAgent("codex");
    await expandAgent("claude");
    const section = thirdPartySection("claude");
    expect(section.querySelector('[data-api-environment="claude"]')!.textContent ?? "").toContain(
      "2 个运行中的会话在用",
    );

    const entry2 = card("claude").querySelector<HTMLElement>('[data-api-entry="claude-api-2"]')!;
    await click(buttonByText(entry2, "挂载")!);
    const mountCall = calls.find(
      (c) => c.method === "POST" && c.url === "/_panel/api/v1/agents/claude/api-environment/mount",
    );
    expect(mountCall?.body).toEqual({ profileId: "claude-api-2" });
    await flush();
    const notice = thirdPartySection("claude").querySelector<HTMLElement>(
      '[data-api-mount-notice="claude"]',
    )!;
    expect(notice.textContent ?? "").toContain("下次启动的会话生效");
    expect(notice.textContent ?? "").toContain("2 个运行中的会话仍用原来的，重启后更新");

    // codex 同样走 mount 端点且请求体只有 profileId。
    const codexEntry = card("codex").querySelector<HTMLElement>('[data-api-entry="codex-api-1"]')!;
    await click(buttonByText(codexEntry, "挂载")!);
    const codexMount = calls.find(
      (c) => c.method === "POST" && c.url === "/_panel/api/v1/agents/codex/api-environment/mount",
    );
    expect(codexMount?.body).toEqual({ profileId: "codex-api-1" });
    await flush();
    expect(
      thirdPartySection("codex").querySelector('[data-api-entry-active="codex-api-1"]'),
    ).not.toBeNull();
    expect(
      thirdPartySection("codex").querySelector('[data-api-environment="codex"]')!.textContent ?? "",
    ).toContain("当前挂载：Codex API 卡");
  });

  it("entry whose default model left the source pool models shows a yellow warning", async () => {
    await renderPage();
    await expandAgent("claude");
    const section = thirdPartySection("claude");
    const warning = section.querySelector('[data-api-entry-warning="claude-api-2"]')!;
    expect(warning).not.toBeNull();
    expect(warning.textContent ?? "").toContain("当前默认模型已不在池账号可用模型中，请重选");
    expect(section.querySelector('[data-api-entry-warning="claude-api-1"]')).toBeNull();
  });

  it("claude entry settings show tier mapping, 1M and auth mode plus model/thinking/subagent/compact, and save via both PUTs", async () => {
    await renderPage();
    await expandAgent("claude");
    const entry = card("claude").querySelector<HTMLElement>('[data-api-entry="claude-api-1"]')!;
    await click(buttonByText(entry, "设置")!);
    await flush();
    const dialog = page.container.ownerDocument.querySelector<HTMLElement>(
      '[data-api-entry-settings-dialog="1"]',
    )!;
    expect(dialog).not.toBeNull();
    expect(dialog.getAttribute("role")).toBe("dialog");
    // 正确挂载 ApiEntrySettingsDialog：按 profileId 拉档案/运行设置、按 poolEntryId 拉来源池（pool-1 显示 Pool One）。
    expect(
      calls.some((c) => c.method === "GET" && c.url === "/_panel/api/v1/profiles/claude-api-1"),
    ).toBe(true);
    expect(
      calls.some(
        (c) => c.method === "GET" && c.url === "/_panel/api/v1/profiles/claude-api-1/runtime-settings",
      ),
    ).toBe(true);
    expect(dialog.textContent ?? "").toContain("Pool One");
    // Claude 分档为 S3 的 <select>（含「手动输入」选项），池模型在选项中，runtime-only-model 不在池中故不出现。
    const opus = dialog.querySelector<HTMLSelectElement>('select[data-field="claudeOpusModel"]')!;
    expect(opus).not.toBeNull();
    expect(opus.value).toBe("glm-5.4");
    expect(dialog.querySelector('input[data-field="claudeOpusModel"]')).toBeNull();
    const opusOptionValues = [...opus.querySelectorAll("option")].map(
      (o) => (o as HTMLOptionElement).value,
    );
    expect(opusOptionValues).toContain("glm-5.4");
    expect(opusOptionValues).toContain("glm-5.3-flash");
    expect(opusOptionValues).not.toContain("runtime-only-model");
    const manualOption = [...opus.querySelectorAll("option")].find((o) =>
      (o.textContent ?? "").includes("手动输入"),
    )!;
    expect(manualOption).not.toBeUndefined();
    expect((manualOption as HTMLOptionElement).value).toBe("__manual__");
    expect(dialog.querySelector<HTMLSelectElement>('select[data-field="claudeSonnetModel"]')!.value).toBe(
      "glm-5.3-flash",
    );
    expect(dialog.querySelector<HTMLSelectElement>('select[data-field="claudeHaikuModel"]')!.value).toBe(
      "glm-5.3-flash",
    );
    expect(dialog.querySelector<HTMLSelectElement>('select[data-field="claudeFableModel"]')!.value).toBe("glm-5.4");
    // 旧全局 1M 开关由逐档 [1M] 取代：档案 claudeEnable1mSuffix=true 且各档非空时逐档勾选，无全局字段。
    expect(dialog.querySelector<HTMLInputElement>('input[data-field="claudeOpusModel1m"]')!.checked).toBe(true);
    expect(dialog.querySelector<HTMLInputElement>('input[data-field="claudeSonnetModel1m"]')!.checked).toBe(true);
    expect(dialog.querySelector('[data-field="claudeEnable1mSuffix"]')).toBeNull();
    expect(dialog.querySelector<HTMLSelectElement>('select[data-field="claudeAuthMode"]')!.value).toBe(
      "auth_token",
    );

    expect(dialog.querySelector<HTMLSelectElement>('select[data-field="defaultModel"]')!.value).toBe("glm-5.4");
    const defaultOptions = [
      ...dialog.querySelectorAll<HTMLSelectElement>('select[data-field="defaultModel"] option'),
    ].map((o) => o.value);
    expect(defaultOptions).not.toContain("runtime-only-model");
    expect(dialog.querySelector<HTMLSelectElement>('select[data-field="defaultThinkingLevel"]')!.value).toBe(
      "high",
    );
    expect(dialog.querySelector<HTMLSelectElement>('select[data-field="subagentModel"]')!.value).toBe(
      "glm-5.3-flash",
    );
    expect(dialog.querySelector<HTMLSelectElement>('select[data-field="subagentThinkingLevel"]')!.value).toBe(
      "low",
    );
    expect(dialog.querySelector<HTMLInputElement>('input[data-field="autoCompactEnabled"]')!.checked).toBe(true);
    expect(dialog.querySelector<HTMLInputElement>('input[data-field="autoCompactTriggerTokens"]')!.value).toBe(
      "800000",
    );

    // 取消：回调 onClose 关闭弹窗且不发任何 PUT。
    await click(buttonByText(dialog, "取消")!);
    expect(page.container.ownerDocument.querySelector('[data-api-entry-settings-dialog="1"]')).toBeNull();
    expect(calls.some((c) => c.method === "PUT")).toBe(false);

    // 重新打开并保存：两步 PUT（先档案 providerOptions+model，后运行设置），随后 onSaved 刷新并关闭。
    const entryAgain = card("claude").querySelector<HTMLElement>('[data-api-entry="claude-api-1"]')!;
    const profilesBeforeSave = calls.filter(
      (c) => c.method === "GET" && c.url === "/_panel/api/v1/profiles",
    ).length;
    await click(buttonByText(entryAgain, "设置")!);
    await flush();
    const dialogAgain = page.container.ownerDocument.querySelector<HTMLElement>(
      '[data-api-entry-settings-dialog="1"]',
    )!;
    expect(dialogAgain).not.toBeNull();
    const opusAgain = dialogAgain.querySelector<HTMLSelectElement>('select[data-field="claudeOpusModel"]')!;
    await setSelectValue(opusAgain, "__manual__");
    const manualInput = dialogAgain.querySelector<HTMLInputElement>(
      'input[data-tier-manual-input="claudeOpusModel"]',
    )!;
    expect(manualInput).not.toBeNull();
    await page.type(manualInput, "glm-5.3-flash");
    await click(buttonByText(dialogAgain, "保存")!);
    await flush();

    const step1Idx = calls.findIndex(
      (c) => c.method === "PUT" && c.url === "/_panel/api/v1/profiles/claude-api-1",
    );
    const step2Idx = calls.findIndex(
      (c) => c.method === "PUT" && c.url === "/_panel/api/v1/profiles/claude-api-1/runtime-settings",
    );
    expect(step1Idx).toBeGreaterThanOrEqual(0);
    expect(step2Idx).toBeGreaterThan(step1Idx);
    expect(calls[step1Idx]!.body?.model).toBe("glm-5.4");
    const providerOptions = calls[step1Idx]!.body?.providerOptions as Record<string, unknown>;
    expect(providerOptions.claudeOpusModel).toBe("glm-5.3-flash[1M]");
    expect(providerOptions.claudeSonnetModel).toBe("glm-5.3-flash[1M]");
    expect(providerOptions.claudeHaikuModel).toBe("glm-5.3-flash[1M]");
    expect(providerOptions.claudeFableModel).toBe("glm-5.4[1M]");
    expect(providerOptions.claudeEnable1mSuffix).toBeUndefined();
    expect(providerOptions.claudeAuthMode).toBe("auth_token");
    expect(providerOptions.keepToken).toBe("keep");
    expect(calls[step2Idx]!.body).toEqual({
      defaultModel: "glm-5.4",
      defaultThinkingLevel: "high",
      subagentModel: "glm-5.3-flash",
      subagentThinkingLevel: "low",
      enabledModels: null,
      autoCompactEnabled: true,
      autoCompactTriggerTokens: 800000,
    });
    expect(page.container.ownerDocument.querySelector('[data-api-entry-settings-dialog="1"]')).toBeNull();
    // onSaved 回调触发 loadAll 刷新列表。
    expect(
      calls.filter((c) => c.method === "GET" && c.url === "/_panel/api/v1/profiles").length,
    ).toBeGreaterThan(profilesBeforeSave);
  });

  it("codex entry settings hide Claude mapping and grey out unsupported capability fields", async () => {
    await renderPage();
    await expandAgent("codex");
    const entry = card("codex").querySelector<HTMLElement>('[data-api-entry="codex-api-1"]')!;
    await click(buttonByText(entry, "设置")!);
    await flush();
    const dialog = page.container.ownerDocument.querySelector<HTMLElement>(
      '[data-api-entry-settings-dialog="1"]',
    )!;
    expect(dialog).not.toBeNull();
    // agent=codex 正确传入：Codex 专属字段在位，Claude 分档映射不出现；来源池按 poolEntryId=pool-1 拉取。
    expect(dialog.textContent ?? "").toContain("Pool One");
    expect(dialog.querySelector('[data-field="claudeOpusModel"]')).toBeNull();
    expect(dialog.querySelector('[data-claude-mapping="1"]')).toBeNull();
    expect(dialog.textContent ?? "").not.toContain("Claude 分档映射");
    expect(dialog.querySelector<HTMLInputElement>('input[data-field="codexModelProvider"]')).not.toBeNull();
    expect(dialog.querySelector<HTMLSelectElement>('select[data-field="codexWireApi"]')).not.toBeNull();
    // 能力不支持的字段不可操作：supportsSubagentModel=false 时子代理段与字段整体不渲染。
    expect(dialog.querySelector('[data-section="subagent-model"]')).toBeNull();
    expect(dialog.querySelector('[data-field="subagentModel"]')).toBeNull();
    expect(dialog.querySelector('[data-field="subagentThinkingLevel"]')).toBeNull();
    // 支持字段在位且可用，并按运行设置初值渲染。
    const defaultModelSelect = dialog.querySelector<HTMLSelectElement>('select[data-field="defaultModel"]')!;
    expect(defaultModelSelect.disabled).toBe(false);
    expect(defaultModelSelect.value).toBe("glm-5.4");
    const defaultThinkingSelect = dialog.querySelector<HTMLSelectElement>(
      'select[data-field="defaultThinkingLevel"]',
    )!;
    expect(defaultThinkingSelect.disabled).toBe(false);
    expect(defaultThinkingSelect.value).toBe("high");
    const autoCompactInput = dialog.querySelector<HTMLInputElement>('input[data-field="autoCompactEnabled"]')!;
    expect(autoCompactInput.disabled).toBe(false);
    expect(autoCompactInput.checked).toBe(false);
    expect(dialog.querySelector<HTMLInputElement>('input[data-field="autoCompactTriggerTokens"]')!.value).toBe(
      "100000",
    );
    // enabledModels 清单按池模型 + 已启用渲染：glm-5.4 已勾选、glm-5.3-flash 未勾选。
    expect(
      dialog.querySelector<HTMLInputElement>('input[data-field="enabledModels"][data-model-id="glm-5.4"]')!
        .checked,
    ).toBe(true);
    expect(
      dialog.querySelector<HTMLInputElement>(
        'input[data-field="enabledModels"][data-model-id="glm-5.3-flash"]',
      )!.checked,
    ).toBe(false);

    // 取消：回调 onClose 关闭弹窗且不发 PUT。
    await click(buttonByText(dialog, "取消")!);
    expect(page.container.ownerDocument.querySelector('[data-api-entry-settings-dialog="1"]')).toBeNull();
    expect(calls.some((c) => c.method === "PUT")).toBe(false);

    // 重新打开并保存：两步 PUT（codexModelConfigs 与 enabledModels 双写），随后 onSaved 刷新并关闭。
    const entryAgain = card("codex").querySelector<HTMLElement>('[data-api-entry="codex-api-1"]')!;
    const profilesBeforeSave = calls.filter(
      (c) => c.method === "GET" && c.url === "/_panel/api/v1/profiles",
    ).length;
    await click(buttonByText(entryAgain, "设置")!);
    await flush();
    const dialogAgain = page.container.ownerDocument.querySelector<HTMLElement>(
      '[data-api-entry-settings-dialog="1"]',
    )!;
    expect(dialogAgain).not.toBeNull();
    await setSelectValue(
      dialogAgain.querySelector<HTMLSelectElement>('select[data-field="codexWireApi"]')!,
      "chat",
    );
    await click(
      dialogAgain.querySelector<HTMLInputElement>(
        'input[data-field="enabledModels"][data-model-id="glm-5.3-flash"]',
      )!,
    );
    await click(buttonByText(dialogAgain, "保存")!);
    await flush();

    const step1Idx = calls.findIndex(
      (c) => c.method === "PUT" && c.url === "/_panel/api/v1/profiles/codex-api-1",
    );
    const step2Idx = calls.findIndex(
      (c) => c.method === "PUT" && c.url === "/_panel/api/v1/profiles/codex-api-1/runtime-settings",
    );
    expect(step1Idx).toBeGreaterThanOrEqual(0);
    expect(step2Idx).toBeGreaterThan(step1Idx);
    expect(calls[step1Idx]!.body?.model).toBe("glm-5.4");
    const providerOptions = calls[step1Idx]!.body?.providerOptions as Record<string, unknown>;
    expect(providerOptions.codexWireApi).toBe("chat");
    expect(JSON.parse(String(providerOptions.codexModelConfigs))).toEqual([
      { id: "glm-5.4" },
      { id: "glm-5.3-flash" },
    ]);
    expect(calls[step2Idx]!.body).toEqual({
      defaultModel: "glm-5.4",
      defaultThinkingLevel: "high",
      subagentModel: "glm-5.3-flash",
      subagentThinkingLevel: "low",
      enabledModels: [{ id: "glm-5.4" }, { id: "glm-5.3-flash" }],
      autoCompactEnabled: false,
      autoCompactTriggerTokens: 100000,
    });
    expect(page.container.ownerDocument.querySelector('[data-api-entry-settings-dialog="1"]')).toBeNull();
    expect(
      calls.filter((c) => c.method === "GET" && c.url === "/_panel/api/v1/profiles").length,
    ).toBeGreaterThan(profilesBeforeSave);
  });

  it("pi multi-bind: checking binds immediately; unchecking asks confirmation showing affected default models before bind", async () => {
    await renderPage();
    await expandAgent("pi");
    const pi = card("pi");
    expect(pi.querySelector('[data-section="native"]')).toBeNull();
    expect(pi.querySelector('[data-section="replica"]')).toBeNull();
    expect(officialSection("pi")).not.toBeNull();
    expect(officialSection("pi").textContent ?? "").toContain("第三方账号登录");
    expect(thirdPartySection("pi").querySelectorAll('input[data-api-pool]')).toHaveLength(4);
    const piPool1 = pi.querySelector<HTMLInputElement>('input[data-api-pool="pool-1"]')!;
    const piPool2 = pi.querySelector<HTMLInputElement>('input[data-api-pool="pool-2"]')!;
    expect(piPool1.checked).toBe(false);
    expect(piPool2.checked).toBe(true);

    await click(piPool1);
    let bindCalls = calls.filter((c) => c.url === "/_panel/api/v1/api-pool/bind");
    expect(bindCalls.at(-1)?.body).toEqual({ agent: "pi", poolIds: ["pool-2", "pool-1"] });

    // 取消勾选 pool-2：先弹确认框并展示受影响默认模型，不直接发 bind。
    const piPool2Now = card("pi").querySelector<HTMLInputElement>('input[data-api-pool="pool-2"]')!;
    await click(piPool2Now);
    const confirmDialog = page.container.ownerDocument.querySelector<HTMLElement>("[data-pi-unbind-confirm]")!;
    expect(confirmDialog).not.toBeNull();
    expect(confirmDialog.textContent ?? "").toContain("pool-2/model-two");
    expect(confirmDialog.textContent ?? "").toContain("pool-2/sub-model");
    expect(calls.some((c) => c.method === "GET" && c.url === "/_panel/api/v1/agents/pi/global-runtime-settings")).toBe(true);
    bindCalls = calls.filter((c) => c.url === "/_panel/api/v1/api-pool/bind");
    expect(bindCalls).toHaveLength(1);

    await click(buttonByText(confirmDialog, "取消")!);
    expect(page.container.ownerDocument.querySelector("[data-pi-unbind-confirm]")).toBeNull();
    expect(calls.filter((c) => c.url === "/_panel/api/v1/api-pool/bind")).toHaveLength(1);

    await click(card("pi").querySelector<HTMLInputElement>('input[data-api-pool="pool-2"]')!);
    const confirm2 = page.container.ownerDocument.querySelector<HTMLElement>("[data-pi-unbind-confirm]")!;
    await click(buttonByText(confirm2, "确认卸下")!);
    bindCalls = calls.filter((c) => c.url === "/_panel/api/v1/api-pool/bind");
    expect(bindCalls.at(-1)?.body).toEqual({ agent: "pi", poolIds: ["pool-1"] });
    expect(page.container.ownerDocument.querySelector("[data-pi-unbind-confirm]")).toBeNull();
  });

  it("pi cards: empty-baseUrl builtin entries show Pi built-in endpoint and can be checked; custom-url entries show their custom url (C676/C677/I-331)", async () => {
    poolEntriesData = [
      ...poolEntriesData,
      {
        id: "pool-pi-builtin",
        name: "Pi Builtin Pool",
        vendorId: "opencode",
        endpointId: "go",
        provider: "opencode-go",
        providerId: "opencode-go",
        piNativeBuiltin: true,
        baseUrl: "",
        models: ["deepseek-v4.1-flash"],
        customUrls: null,
      },
      {
        id: "pool-pi-custom",
        name: "Pi Custom Pool",
        vendorId: "opencode",
        endpointId: "go",
        provider: "opencode-go",
        providerId: "opencode-go",
        piNativeBuiltin: true,
        baseUrl: "https://relay.example.test/pi/v1",
        models: ["deepseek-v4.1-flash"],
        customUrls: null,
      },
      {
        id: "pool-pi-glm",
        name: "Pi GLM Pool",
        vendorId: "glm",
        endpointId: "coding-cn",
        provider: "glm",
        baseUrl: "",
        models: ["glm-5.4"],
        customUrls: null,
      },
    ];
    await renderPage();
    await expandAgent("pi");
    const piSection = thirdPartySection("pi");
    expect(piSection.querySelectorAll('input[data-api-pool]')).toHaveLength(7);

    const rowTextContaining = (checkbox: HTMLInputElement, label: string): string => {
      let node: Element | null = checkbox;
      while (node) {
        node = node.parentElement;
        if (!node) break;
        const text = node.textContent ?? "";
        if (text.includes(label)) return text;
      }
      return "";
    };

    // baseUrl 为空的自带 pi 条目（条目自身 piNativeBuiltin/providerId，或 glm 预设绑定）显示自带地址文案。
    const builtinCheckbox = piSection.querySelector<HTMLInputElement>(
      'input[data-api-pool="pool-pi-builtin"]',
    )!;
    expect(builtinCheckbox).not.toBeNull();
    const builtinRowText = rowTextContaining(builtinCheckbox, "Pi Builtin Pool");
    expect(builtinRowText).toContain("使用 pi 自带地址");
    expect(builtinRowText).not.toContain("relay.example.test");

    const glmRowText = rowTextContaining(
      piSection.querySelector<HTMLInputElement>('input[data-api-pool="pool-pi-glm"]')!,
      "Pi GLM Pool",
    );
    expect(glmRowText).toContain("使用 pi 自带地址");

    // 既有 pool-1（glm/coding-cn、无 baseUrl）同样显示自带地址文案。
    expect(piSection.textContent ?? "").toContain("使用 pi 自带地址");

    // 自定义 baseUrl 的 pi 条目照常显示该自定义地址，不显示自带地址文案。
    const customCheckbox = piSection.querySelector<HTMLInputElement>(
      'input[data-api-pool="pool-pi-custom"]',
    )!;
    const customRowText = rowTextContaining(customCheckbox, "Pi Custom Pool");
    expect(customRowText).toContain("https://relay.example.test/pi/v1");
    expect(customRowText).not.toContain("使用 pi 自带地址");

    // 空地址自带条目可正常勾选绑定（不被缺地址逻辑拦截），绑定请求照常发出。
    expect(builtinCheckbox.disabled).toBe(false);
    await click(builtinCheckbox);
    const bindCalls = calls.filter((c) => c.url === "/_panel/api/v1/api-pool/bind");
    expect(bindCalls.at(-1)?.body).toEqual({ agent: "pi", poolIds: ["pool-2", "pool-pi-builtin"] });
  });

  it("omp card is read-only: providers + refresh + hint, zero write controls", async () => {
    await renderPage();
    await expandAgent("omp");
    const omp = card("omp");
    const ompOfficial = officialSection("omp");
    const ompThirdParty = thirdPartySection("omp");
    expect(omp.textContent ?? "").toContain("请在 omp CLI 内登录后点刷新");
    expect(omp.textContent ?? "").toContain("OpenAI");
    expect(omp.textContent ?? "").toContain("Anthropic");
    expect(omp.textContent ?? "").not.toContain("OMP 旧档案");
    expect(omp.querySelector('[data-section="native"]')).toBeNull();
    expect(omp.querySelector('[data-section="replica"]')).toBeNull();
    expect(omp.querySelector('[data-section="api"]')).toBeNull();
    expect(omp.querySelectorAll("input, select")).toHaveLength(0);
    expect(ompThirdParty.querySelectorAll("button, input, select")).toHaveLength(0);
    expect(ompOfficial.querySelectorAll("[data-omp-provider]")).toHaveLength(2);
    expect(buttonsIn(ompOfficial).map((b) => (b.textContent ?? "").trim())).toEqual(["刷新"]);

    ompProvidersData = [
      ...ompProvidersData,
      { providerId: "newprov", displayName: "NewProvider", authType: "api_key", disabled: false, configuredModels: [] },
    ];
    const before = calls.filter((c) => c.url === "/_panel/api/v1/agents/omp/providers").length;
    await click(buttonByText(omp, "刷新")!);
    expect(calls.filter((c) => c.url === "/_panel/api/v1/agents/omp/providers").length).toBe(before + 1);
    expect(card("omp").textContent ?? "").toContain("NewProvider");
  });

  it("opencode shows official-auth explanation and read-only existing accounts", async () => {
    await renderPage();
    await expandAgent("opencode");
    await expandAgent("copilot");
    const oc = card("opencode");
    expect(thirdPartySection("opencode").textContent ?? "").toContain(
      "请自行在 OpenCode 的 TUI 内登录 / 配置",
    );
    expect(buttonByText(thirdPartySection("opencode"), "从 API 池添加")).toBeUndefined();
    expect(oc.querySelector("select")).toBeNull();
    expect(oc.textContent ?? "").toContain("OpenCode 账户");
    expect(officialSection("opencode").textContent ?? "").toContain("OpenCode 账户");
    const row = profileRow(oc, "opencode-1");
    // 只读鉴权行仅保留「改名」（无检测/重登录/移除）。
    expect([...row.querySelectorAll("button")].map((b) => (b.textContent ?? "").trim())).toEqual(["改名"]);
    expect(card("copilot").textContent ?? "").toContain("Copilot 账户");
    expect(officialSection("copilot").textContent ?? "").toContain("Copilot 账户");
    // copilot 历史 API 条目只读仅留删除。
    const copilotOld = thirdPartySection("copilot").querySelector<HTMLElement>(
      '[data-api-entry="copilot-api-old"]',
    )!;
    expect(copilotOld).not.toBeNull();
    expect(buttonByText(copilotOld, "删除")).toBeDefined();
    expect(buttonByText(copilotOld, "挂载")).toBeUndefined();
    expect(buttonByText(copilotOld, "设置")).toBeUndefined();
  });

  it("check button posts /check and displays the result", async () => {
    await renderPage();
    await expandAgent("claude");
    const row = profileRow(card("claude"), "claude-copy-1");
    await click(buttonByText(row, "检测")!);
    const checkCall = calls.find((c) => c.method === "POST" && c.url.endsWith("/check"));
    expect(checkCall?.url).toBe("/_panel/api/v1/profiles/claude-copy-1/check");
    expect(profileRow(card("claude"), "claude-copy-1").textContent ?? "").toContain("检测通过");
  });

  it("relogin order: login-terminal -> onCloseSettings -> onOpenPane -> poller.start", async () => {
    loginTerminalBody = { terminalName: "pane-login-1" };
    await renderPage();
    const originalStart = loginPoller.start;
    (loginPoller as { start: typeof loginPoller.start }).start = (opts) => {
      events.push("pollerStart");
      originalStart(opts);
    };
    await expandAgent("claude");
    try {
      events.length = 0;
      const row = profileRow(card("claude"), "claude-copy-1");
      await click(buttonByText(row, "重新登录")!);
      const loginEvent = events.find((e) => e.startsWith("login-terminal:"));
      expect(loginEvent).toContain("/_panel/api/v1/profiles/claude-copy-1/login-terminal");
      const sequence = events.map((e) =>
        e.startsWith("login-terminal:") ? "login-terminal" : e,
      );
      expect(sequence).toEqual([
        "login-terminal",
        "closeSettings",
        "openPane:pane-login-1",
        "pollerStart",
      ]);
    } finally {
      (loginPoller as { start: typeof loginPoller.start }).start = originalStart;
    }
  });

  it("login native when no host profile: POST host_default then starts login flow", async () => {
    await renderPage();
    await expandAgent("kimi");
    const loginBtn = buttonByText(officialSection("kimi"), "登录原生账户")!;
    expect(loginBtn).toBeDefined();
    events.length = 0;
    await click(loginBtn);
    const create = calls.find((c) => c.url === "/_panel/api/v1/profiles/accounts");
    expect(create?.body).toEqual({ agent: "kimi", mode: "host_default" });
    expect(events.some((e) => e.includes("/profiles/new-host-kimi/login-terminal"))).toBe(true);
    expect(events).toContain("openPane:pane-login-1");
  });

  it("add replica: POST isolated with entered name then starts login flow", async () => {
    await renderPage();
    await expandAgent("claude");
    const claude = card("claude");
    const input = claude.querySelector<HTMLInputElement>('input[data-replica-name="claude"]')!;
    await page.type(input, "SecondCopy");
    const addBtn = buttonByText(officialSection("claude"), "添加副本账户")!;
    await click(addBtn);
    const create = calls.find((c) => c.url === "/_panel/api/v1/profiles/accounts");
    expect(create?.body).toEqual({ agent: "claude", name: "SecondCopy", mode: "isolated" });
    expect(events.some((e) => e.includes("/profiles/new-copy-SecondCopy/login-terminal"))).toBe(true);
  });

  it("watching disables write controls but keeps omp refresh and read views", async () => {
    await renderPage(true);
    await expandAgent("claude");
    await expandAgent("kimi");
    await expandAgent("pi");
    await expandAgent("omp");
    const claudeRow = profileRow(card("claude"), "claude-copy-1");
    expect(buttonByText(claudeRow, "重新登录")!.disabled).toBe(true);
    expect(buttonByText(claudeRow, "移除")!.disabled).toBe(true);
    expect(buttonByText(officialSection("claude"), "添加副本账户")!.disabled).toBe(true);
    expect(officialSection("kimi").querySelector<HTMLButtonElement>('button[data-action="login-native"]')!.disabled).toBe(true);
    expect(buttonByText(thirdPartySection("claude"), "从 API 池添加")!.disabled).toBe(true);
    const apiEntryRow = card("claude").querySelector<HTMLElement>('[data-api-entry="claude-api-2"]')!;
    expect(buttonByText(apiEntryRow, "挂载")!.disabled).toBe(true);
    expect(buttonByText(apiEntryRow, "设置")!.disabled).toBe(true);
    expect(buttonByText(apiEntryRow, "删除")!.disabled).toBe(true);
    expect(card("pi").querySelector<HTMLInputElement>('input[data-api-pool="pool-1"]')!.disabled).toBe(true);
    expect(officialSection("pi").querySelector<HTMLButtonElement>('button[data-action="pi-login"]')!.disabled).toBe(true);
    await expandAgent("opencode");
    expect(officialSection("opencode").querySelector<HTMLButtonElement>('button[data-action="opencode-login"]')!.disabled).toBe(true);
    const kimiOldRow = thirdPartySection("kimi").querySelector<HTMLElement>('[data-api-entry="kimi-api-old"]')!;
    expect(buttonByText(kimiOldRow, "删除")!.disabled).toBe(true);
    expect(buttonByText(officialSection("omp"), "刷新")!.disabled).toBe(false);
    expect(card("claude").textContent ?? "").toContain("副号A");
  });

  it("api-pool 404 degrades to an empty pool while cards still render", async () => {
    poolShould404 = true;
    await renderPage();
    await expandAgent("claude");
    await expandAgent("pi");
    const section = thirdPartySection("claude");
    expect(section).not.toBeNull();
    expect(section.getAttribute("data-section")).toBe("account-api");
    expect(buttonByText(section, "从 API 池添加")).toBeDefined();
    await click(buttonByText(section, "从 API 池添加")!);
    const dialog = page.container.ownerDocument.querySelector<HTMLElement>('[data-add-api-entry-dialog="claude"]')!;
    expect(dialog).not.toBeNull();
    expect(dialog.textContent ?? "").toContain("API 池暂无可用账号");
    await click(buttonByText(dialog, "取消")!);
    expect(card("pi").querySelector('[data-agent-section="third-party-api"]')).not.toBeNull();
    expect(card("pi").querySelector('[data-section="api"]')).not.toBeNull();
    expect(card("pi").querySelectorAll('input[data-api-pool]')).toHaveLength(0);
    expect(card("claude").textContent ?? "").toContain("副号A");
  });

  it("every agent row including Command Code renders a logo (.agent-mark)", async () => {
    await renderPage();
    const ids = [
      "antigravity",
      "claude",
      "codex",
      "gemini",
      "copilot",
      "grok",
      "kimi",
      "devin",
      "muse",
      "pi",
      "opencode",
      "omp",
      "command-code",
    ];
    for (const id of ids) {
      expect(card(id).querySelector(".agent-mark"), `${id} 应有 logo`).not.toBeNull();
    }
    expect(card("antigravity").querySelector(".agent-mark.agy")).not.toBeNull();
    expect(card("command-code").querySelector(".agent-mark.cmd")).not.toBeNull();
  });

  it("rows default collapsed; expanding Claude shows exactly official-auth then third-party-api with summary counts", async () => {
    await renderPage();
    const toggles = [...page.container.ownerDocument.querySelectorAll<HTMLElement>("[data-expand-toggle]")];
    expect(toggles).toHaveLength(12);
    for (const toggle of toggles) {
      expect(toggle.getAttribute("aria-expanded")).toBe("false");
    }
    expect(card("claude").querySelectorAll("[data-agent-section]")).toHaveLength(0);
    expect(page.container.ownerDocument.querySelector('[data-expand-toggle="claude"]')!.textContent ?? "").toContain(
      "鉴权 2 · API 2 · 默认：宿主默认 · API 挂载：Claude API 卡",
    );
    expect(page.container.ownerDocument.querySelector('[data-expand-toggle="codex"]')!.textContent ?? "").toContain(
      "鉴权 1 · API 1 · 默认：手动原生 · API 挂载：未挂载",
    );
    expect(page.container.ownerDocument.querySelector('[data-expand-toggle="kimi"]')!.textContent ?? "").toContain(
      "鉴权 0 · API 0 · 生效：未指定",
    );

    await expandAgent("claude");
    expect(page.container.ownerDocument.querySelector('[data-expand-toggle="claude"]')!.getAttribute("aria-expanded")).toBe("true");
    expect(page.window.localStorage.getItem("ch-agents-expanded:claude") ?? page.container.ownerDocument.defaultView?.localStorage.getItem("ch-agents-expanded:claude")).toBe("1");
    const sections = [...card("claude").querySelectorAll<HTMLElement>("[data-agent-section]")];
    expect(sections.map((el) => el.dataset.agentSection)).toEqual(["official-auth", "third-party-api"]);
    expect(sections[0]!.textContent ?? "").toContain("官方鉴权");
    expect(sections[1]!.textContent ?? "").toContain("第三方 API");

    // 收起后展开状态写入 localStorage 为 0，再次展开恢复正常。
    await click(page.container.ownerDocument.querySelector<HTMLElement>('[data-expand-toggle="claude"]')!);
    expect(page.container.ownerDocument.querySelector('[data-expand-toggle="claude"]')!.getAttribute("aria-expanded")).toBe("false");
    await expandAgent("claude");
    expect(card("claude").querySelectorAll("[data-agent-section]")).toHaveLength(2);
  });

  it("row action buttons are inside .ch-ui-account-actions with unified class and danger actions rightmost", async () => {
    await renderPage();
    await expandAgent("claude");
    const claude = card("claude");
    const accountActionButtons = [...claude.querySelectorAll<HTMLButtonElement>(".ch-ui-account-actions button")];
    expect(accountActionButtons.length).toBeGreaterThan(0);
    for (const button of accountActionButtons) {
      expect(button.classList.contains("ch-ui-action-btn")).toBe(true);
    }

    const replicaRow = profileRow(claude, "claude-copy-1");
    const replicaButtons = buttonsIn(replicaRow.querySelector(".ch-ui-account-actions")!);
    expect(replicaButtons.map((b) => (b.textContent ?? "").trim())).toEqual(["改名", "检测", "重新登录", "移除"]);
    expect(replicaButtons.at(-1)!.classList.contains("is-danger")).toBe(true);
    expect(replicaButtons.at(-1)!.getAttribute("data-action")).toBe("remove");

    const apiRow = claude.querySelector<HTMLElement>('[data-api-entry="claude-api-2"]')!;
    const apiButtons = buttonsIn(apiRow.querySelector(".ch-ui-account-actions")!);
    expect(apiButtons.map((b) => (b.textContent ?? "").trim())).toEqual(["挂载", "设置", "删除"]);
    expect(apiButtons.at(-1)!.classList.contains("is-danger")).toBe(true);
    expect(apiButtons.at(-1)!.getAttribute("data-action")).toBe("delete-api-entry");
    for (const button of apiButtons) {
      expect(button.classList.contains("ch-ui-action-btn")).toBe(true);
      expect(button.classList.contains("is-sm")).toBe(true);
    }

    const builtinRow = profileRow(claude, "builtin-host-claude");
    const builtinButtons = buttonsIn(builtinRow.querySelector(".ch-ui-account-actions")!);
    expect(builtinButtons.map((b) => (b.textContent ?? "").trim())).toEqual(["改名", "检测", "重新登录"]);
    expect(builtinRow.querySelector("[data-builtin-host-hint]")).not.toBeNull();
  });

  it("agy / omp / pi third-party-api sections render their special cases", async () => {
    await renderPage();
    await expandAgent("antigravity");
    await expandAgent("omp");
    await expandAgent("pi");
    await expandAgent("opencode");

    const agyThird = thirdPartySection("antigravity");
    expect(agyThird.textContent ?? "").toContain("不提供第三方 API");
    expect(agyThird.querySelectorAll("button, input, select")).toHaveLength(0);
    expect(officialSection("antigravity").textContent ?? "").toContain("Agy 宿主");

    const ompThird = thirdPartySection("omp");
    expect(ompThird.textContent ?? "").toContain("请在 omp CLI 内登录后点刷新");
    expect(ompThird.querySelectorAll("button, input, select")).toHaveLength(0);
    expect(officialSection("omp").querySelectorAll("[data-omp-provider]")).toHaveLength(2);
    expect(officialSection("omp").textContent ?? "").toContain("官方鉴权");

    const piThird = thirdPartySection("pi");
    expect(piThird.querySelectorAll('input[data-api-pool][data-api-bind="pi"]')).toHaveLength(4);
    expect(piThird.querySelector('[data-action="add-api-entry"]')).toBeNull();
    expect(piThird.textContent ?? "").toContain("Pool One");
    expect(officialSection("pi")).not.toBeNull();

    expect(thirdPartySection("opencode").textContent ?? "").toContain(
      "请自行在 OpenCode 的 TUI 内登录 / 配置",
    );
  });

  it("all 12 agents render third-party-api by access group", async () => {
    await renderPage();
    const ids = [
      "antigravity",
      "claude",
      "codex",
      "gemini",
      "copilot",
      "grok",
      "kimi",
      "devin",
      "muse",
      "pi",
      "opencode",
      "omp",
    ];
    for (const id of ids) await expandAgent(id);

    // single_api
    for (const id of ["claude", "codex"]) {
      const sec = thirdPartySection(id);
      expect(sec.querySelector(`[data-api-environment="${id}"]`), id).not.toBeNull();
      expect(sec.textContent ?? "", id).toContain("API 专用环境");
      expect(buttonByText(sec, "从 API 池添加"), id).toBeDefined();
    }
    // multi_api
    const piSec = thirdPartySection("pi");
    expect(piSec.querySelectorAll('input[data-api-pool][data-api-bind="pi"]')).toHaveLength(4);
    expect(piSec.querySelector('[data-action="add-api-entry"]')).toBeNull();
    // simple
    const simpleLabels: Record<string, string> = {
      gemini: "Gemini CLI",
      copilot: "GitHub Copilot",
      grok: "Grok CLI",
      kimi: "Kimi CLI",
      devin: "Devin CLI",
      opencode: "OpenCode",
    };
    for (const [id, label] of Object.entries(simpleLabels)) {
      const sec = thirdPartySection(id);
      expect(sec.textContent ?? "", id).toContain(
        `请自行在 ${label} 的 TUI 内登录 / 配置`,
      );
      expect(buttonByText(sec, "从 API 池添加"), id).toBeUndefined();
      expect(sec.querySelector('[data-api-environment]'), id).toBeNull();
    }
    // kimi / copilot 历史条目只读可删
    for (const [agent, entryId] of [
      ["kimi", "kimi-api-old"],
      ["copilot", "copilot-api-old"],
    ] as const) {
      const row = thirdPartySection(agent).querySelector<HTMLElement>(
        `[data-api-entry="${entryId}"]`,
      )!;
      expect(row, entryId).not.toBeNull();
      expect(buttonByText(row, "删除")).toBeDefined();
      expect(buttonByText(row, "挂载")).toBeUndefined();
      expect(buttonByText(row, "设置")).toBeUndefined();
    }
    // auth_only
    for (const id of ["antigravity", "muse"]) {
      const sec = thirdPartySection(id);
      expect(sec.textContent ?? "", id).toContain("不提供第三方 API");
      expect(buttonByText(sec, "从 API 池添加"), id).toBeUndefined();
      expect(sec.querySelector("select"), id).toBeNull();
    }
    const museOld = thirdPartySection("muse").querySelector<HTMLElement>(
      '[data-api-entry="muse-api-old"]',
    )!;
    expect(museOld).not.toBeNull();
    expect(buttonByText(museOld, "删除")).toBeDefined();
    expect(buttonByText(museOld, "挂载")).toBeUndefined();
    expect(buttonByText(museOld, "设置")).toBeUndefined();
    // readonly
    const ompSec = thirdPartySection("omp");
    expect(ompSec.textContent ?? "").toContain("请在 omp CLI 内登录后点刷新");
    expect(buttonByText(ompSec, "从 API 池添加")).toBeUndefined();
    expect(ompSec.querySelectorAll("input[data-api-pool]")).toHaveLength(0);
  });

  it("pi third-party login: 409 confirmReplace resend and oauth-only auth-check polling", async () => {
    piLoginShould409 = true;
    piAuthCheckQueue = [
      { status: "ready", authType: "api_key" },
      { status: "ready", authType: "api_key" },
      { status: "ready", authType: "oauth" },
    ];
    const originalSetTimeout = globalThis.setTimeout;
    await renderPage();
    await expandAgent("pi");
    const official = officialSection("pi");
    expect(official.textContent ?? "").toContain("第三方账号登录");
    const providerSel = official.querySelector<HTMLSelectElement>('select[data-pi-provider-select="pi"]')!;
    const optionValues = [...providerSel.querySelectorAll("option")].map(
      (o) => (o as HTMLOptionElement).value,
    );
    expect(optionValues).toEqual([
      "anthropic",
      "openai-codex",
      "google-gemini-cli",
      "google-antigravity",
      "github-copilot",
      "xai",
      "kimi",
      "openrouter",
      "deepseek",
    ]);
    const loginBtn = official.querySelector<HTMLButtonElement>('button[data-action="pi-login"]')!;
    expect(loginBtn).not.toBeNull();
    await setSelectValue(providerSel, "openai-codex");

    // 加速轮询间隔（pollPiAuthCheck 用全局 setTimeout）：把 >0 延时压到 0。
    globalThis.setTimeout = ((fn: (...args: unknown[]) => void, ms?: number, ...args: unknown[]) =>
      originalSetTimeout(fn, ms && ms > 0 ? 0 : ms, ...args)) as typeof setTimeout;
    try {
      await click(loginBtn);
      await flush();
      const firstPosts = calls.filter(
        (c) => c.method === "POST" && c.url === "/_panel/api/v1/agents/pi/login-terminal",
      );
      expect(firstPosts).toHaveLength(1);
      expect(firstPosts[0]!.body).toEqual({ provider: "openai-codex" });
      const confirm = page.container.ownerDocument.querySelector<HTMLElement>(
        "[data-pi-login-replace-confirm]",
      )!;
      expect(confirm).not.toBeNull();
      expect(confirm.textContent ?? "").toContain("登录会取代已保存的 key");

      // 取消则不重发。
      await click(buttonByText(confirm, "取消")!);
      expect(page.container.ownerDocument.querySelector("[data-pi-login-replace-confirm]")).toBeNull();
      expect(
        calls.filter((c) => c.method === "POST" && c.url === "/_panel/api/v1/agents/pi/login-terminal"),
      ).toHaveLength(1);

      await click(
        officialSection("pi").querySelector<HTMLButtonElement>('button[data-action="pi-login"]')!,
      );
      await flush();
      const confirm2 = page.container.ownerDocument.querySelector<HTMLElement>(
        "[data-pi-login-replace-confirm]",
      )!;
      expect(confirm2).not.toBeNull();
      events.length = 0;
      await click(buttonByText(confirm2, "登录并取代已保存的 key")!);
      await flush(20);
      const posts = calls.filter(
        (c) => c.method === "POST" && c.url === "/_panel/api/v1/agents/pi/login-terminal",
      );
      expect(posts.at(-1)?.body).toEqual({ provider: "openai-codex", confirmReplace: true });
      // 成功后关闭设置并打开终端。
      expect(events).toContain("closeSettings");
      expect(events).toContain("openPane:pane-pi-login");
      // 轮询：ready+api_key 两次都不算完成，直到 ready+oauth。
      const authChecks = calls.filter(
        (c) => c.method === "GET" && c.url === "/_panel/api/v1/agents/pi/auth-check?provider=openai-codex",
      );
      expect(authChecks.length).toBeGreaterThanOrEqual(3);
      const statusEl = officialSection("pi").querySelector<HTMLElement>("[data-pi-login-status]")!;
      expect(statusEl.textContent ?? "").toContain("第三方账号登录完成");
    } finally {
      globalThis.setTimeout = originalSetTimeout;
    }
  });

  it("opencode login button calls login-terminal, closes settings, opens pane, hints auth switch, no replica copy", async () => {
    loginTerminalBody = { paneId: "pane-opencode-login" };
    await renderPage();
    await expandAgent("opencode");
    const official = officialSection("opencode");
    const loginBtn = official.querySelector<HTMLButtonElement>('button[data-action="opencode-login"]')!;
    expect(loginBtn).not.toBeNull();
    expect(official.textContent ?? "").toContain("opencode auth switch");
    expect(official.textContent ?? "").toContain("多账号切换请使用");
    // 不做副本：无副本输入/添加按钮。
    expect(official.querySelector('input[data-replica-name="opencode"]')).toBeNull();
    expect(buttonByText(official, "添加副本账户")).toBeUndefined();
    events.length = 0;
    await click(loginBtn);
    expect(
      calls.some((c) => c.method === "POST" && c.url === "/_panel/api/v1/agents/opencode/login-terminal"),
    ).toBe(true);
    expect(events.filter((e) => !e.startsWith("login-terminal:"))).toEqual([
      "closeSettings",
      "openPane:pane-opencode-login",
    ]);
  });

  it("opencode and pi login-terminal reused=true jump to existing pane and display reused status copy (C604)", async () => {
    loginTerminalBody = { paneId: "pane-opencode-existing", reused: true };
    await renderPage();
    await expandAgent("opencode");
    const officialOc = officialSection("opencode");
    events.length = 0;
    await click(officialOc.querySelector<HTMLButtonElement>('button[data-action="opencode-login"]')!);
    expect(events.filter((e) => !e.startsWith("login-terminal:"))).toEqual([
      "closeSettings",
      "openPane:pane-opencode-existing",
    ]);
    const ocReused = officialOc.querySelector<HTMLElement>('[data-opencode-login-status="reused"]');
    expect(ocReused?.textContent ?? "").toContain("已切回该终端");

    // pi reused=true
    const origFetch = globalThis.fetch;
    globalThis.fetch = (async (input: RequestInfo | URL, init?: RequestInit) => {
      const url = typeof input === "string" ? input : input instanceof URL ? input.toString() : input.url;
      if (url === "/_panel/api/v1/agents/pi/login-terminal") {
        return jsonResponse({ paneId: "pane-pi-existing", provider: "anthropic", reused: true });
      }
      if (url.startsWith("/_panel/api/v1/agents/pi/auth-check")) {
        return jsonResponse({ status: "unauthenticated", authType: "none" });
      }
      return origFetch(input, init);
    }) as typeof fetch;
    try {
      await expandAgent("pi");
      const officialPi = officialSection("pi");
      events.length = 0;
      await click(officialPi.querySelector<HTMLButtonElement>('button[data-action="pi-login"]')!);
      expect(events).toContain("closeSettings");
      expect(events).toContain("openPane:pane-pi-existing");
      const piStatus = officialPi.querySelector<HTMLElement>("[data-pi-login-status]");
      expect(piStatus?.textContent ?? "").toContain("已切回该终端");
    } finally {
      globalThis.fetch = origFetch;
    }
  });

  it("test-full-copy API card shows neutral 测试专用 badge with hover hint, unmounted test-only env copy, and refreshes env on add (C611)", async () => {
    // Replace claude API profiles with a single test-full-copy card and unmounted api-environment
    profilesData = profilesData
      .filter((p) => !(p.agent === "claude" && p.authKind === "api_key"))
      .concat([
        {
          id: "claude-test-copy",
          agent: "claude",
          name: "测试隔离卡",
          authKind: "api_key",
          configDirMode: "isolated",
          isHostDefault: false,
          isBuiltinHost: false,
          isActiveDefault: false,
          tags: ["test-full-copy"],
          notes: "managed-by: api-pool:pool-1",
          providerOptions: { codinghubApiPoolId: "pool-1" },
          lastCheckStatus: "ok",
        },
      ]);
    apiEnvData.claude = {
      agent: "claude",
      mountedProfileId: null,
      mountedName: null,
      sessions: [],
    };
    await renderPage();
    await expandAgent("claude");

    const envBar = card("claude").querySelector<HTMLElement>('[data-api-environment="claude"]')!;
    expect(envBar.textContent ?? "").toContain("未挂载：现有的是测试专用卡，请从 API 池添加");

    const testRow = card("claude").querySelector<HTMLElement>('[data-api-entry="claude-test-copy"]')!;
    expect(testRow.querySelector('[data-action="activate-api-entry"]')).toBeNull();
    const badge = testRow.querySelector<HTMLElement>('[data-api-entry-test-only="claude-test-copy"]')!;
    expect(badge).not.toBeNull();
    expect(badge.dataset.tone).toBe("neutral");
    expect(badge.textContent?.trim()).toBe("测试专用");
    expect(badge.getAttribute("title")).toBe("测试用的隔离卡，不能挂载到 API 专用环境");

    // Adding a normal card from the same pool refreshes apiEnvironment so it immediately displays as mounted
    const origFetch = globalThis.fetch;
    globalThis.fetch = (async (input: RequestInfo | URL, init?: RequestInit) => {
      const url = typeof input === "string" ? input : input instanceof URL ? input.toString() : input.url;
      if (init?.method === "POST" && url === "/_panel/api/v1/api-pool/agent-entries") {
        profilesData = [
          ...profilesData,
          {
            id: "claude-normal-new",
            agent: "claude",
            name: "智谱 GLM 正常卡",
            authKind: "api_key",
            configDirMode: "isolated",
            isHostDefault: false,
            isBuiltinHost: false,
            isActiveDefault: false,
            tags: [],
            notes: "managed-by: api-pool:pool-1",
            providerOptions: { codinghubApiPoolId: "pool-1" },
            lastCheckStatus: "ok",
          },
        ];
        apiEnvData.claude = {
          agent: "claude",
          mountedProfileId: "claude-normal-new",
          mountedName: "智谱 GLM 正常卡",
          sessions: [],
        };
        return jsonResponse({ id: "claude-normal-new" }, 201);
      }
      return origFetch(input, init);
    }) as typeof fetch;
    try {
      await click(buttonByText(thirdPartySection("claude"), "从 API 池添加")!);
      const radio = document.querySelector<HTMLInputElement>('[data-add-api-pool="pool-1"]')!;
      expect(radio.disabled).toBe(false);
      await click(radio);
      await click(document.querySelector<HTMLButtonElement>('[data-action="confirm-add-api-entry"]')!);
      const envBarAfter = card("claude").querySelector<HTMLElement>('[data-api-environment="claude"]')!;
      expect(envBarAfter.textContent ?? "").toContain("当前挂载：智谱 GLM 正常卡");
      expect(
        card("claude").querySelector('[data-api-entry-active="claude-normal-new"]'),
      ).not.toBeNull();
    } finally {
      globalThis.fetch = origFetch;
    }
  });

  it("not-installed agents sort below installed, red badge, builtin preset card hidden, real accounts kept, no login/add buttons", async () => {
    enginesPayload = {
      engines: {
        claude: { binary: "claude", installed: false },
        codex: { binary: "codex", installed: true },
        antigravity: { binary: "agy", installed: false },
        pi: { binary: "pi", installed: false },
      },
    };
    await renderPage();
    const cardIds = [...page.container.ownerDocument.querySelectorAll<HTMLElement>("[data-agent-card]")].map(
      (el) => el.dataset.agentCard,
    );
    // 已安装/未知在上（显示序），未安装在下（显示序 claude < antigravity < pi）。
    expect(cardIds).toEqual([
      "codex", "grok", "muse", "kimi", "opencode", "omp", "copilot", "gemini", "devin",
      "claude", "antigravity", "pi", "command-code",
    ]);
    const claudeBadge = page.container.ownerDocument.querySelector<HTMLElement>('[data-not-installed-badge="claude"]')!;
    expect(claudeBadge).not.toBeNull();
    expect(claudeBadge.textContent ?? "").toContain("未安装");
    expect(claudeBadge.className).toContain("not-installed");

    await expandAgent("claude");
    const claudeText = card("claude").textContent ?? "";
    expect(claudeText).not.toContain("宿主默认");
    expect(claudeText).toContain("副号A");
    expect(buttonByText(card("claude"), "登录原生账户")).toBeUndefined();
    expect(buttonByText(card("claude"), "添加副本账户")).toBeUndefined();
    expect(buttonByText(card("claude"), "从 API 池添加")).toBeUndefined();
    expect(buttonByText(card("claude"), "重新登录")).toBeUndefined();

    await expandAgent("antigravity");
    expect(card("antigravity").textContent ?? "").not.toContain("Agy 宿主");

    await expandAgent("pi");
    expect(card("pi").querySelector('button[data-action="pi-login"]')).toBeNull();
  });

  it("engines probe failure falls back to plain display order without red badges or hidden builtin cards", async () => {
    enginesShouldFail = true;
    await renderPage();
    const cardIds = [...page.container.ownerDocument.querySelectorAll<HTMLElement>("[data-agent-card]")].map(
      (el) => el.dataset.agentCard,
    );
    expect(cardIds.slice(0, 3)).toEqual(["claude", "codex", "antigravity"]);
    expect(page.container.ownerDocument.querySelector("[data-not-installed-badge]")).toBeNull();
    await expandAgent("antigravity");
    expect(card("antigravity").textContent ?? "").toContain("Agy 宿主");
  });

  it("engines without installed fields falls back without red badges", async () => {
    enginesPayload = { engines: { claude: { binary: "claude" }, pi: { binary: "pi" } } };
    await renderPage();
    expect(page.container.ownerDocument.querySelector("[data-not-installed-badge]")).toBeNull();
    const cardIds = [...page.container.ownerDocument.querySelectorAll<HTMLElement>("[data-agent-card]")].map(
      (el) => el.dataset.agentCard,
    );
    expect(cardIds[0]).toBe("claude");
  });

  it("auth rename: Enter saves with body exactly {name}, Esc cancels, empty name cannot save, API entry has no rename", async () => {
    await renderPage();
    await expandAgent("claude");
    const row = profileRow(card("claude"), "claude-copy-1");
    const apiRow = thirdPartySection("claude").querySelector<HTMLElement>('[data-api-entry="claude-api-1"]')!;
    expect(buttonByText(apiRow, "改名")).toBeUndefined();

    await click(buttonByText(row, "改名")!);
    const input = row.querySelector<HTMLInputElement>('input[data-profile-rename-input="claude-copy-1"]')!;
    expect(input).not.toBeNull();
    expect(input.value).toBe("副号A");

    await page.type(input, "   ");
    await act(async () => {
      input.dispatchEvent(new page.window.KeyboardEvent("keydown", { key: "Enter", bubbles: true }) as unknown as Event);
    });
    await flush();
    expect(calls.some((c) => c.method === "PUT" && c.url === "/_panel/api/v1/profiles/claude-copy-1")).toBe(false);
    expect(row.querySelector('input[data-profile-rename-input="claude-copy-1"]')).not.toBeNull();

    await page.type(input, "新名字");
    await act(async () => {
      input.dispatchEvent(new page.window.KeyboardEvent("keydown", { key: "Enter", bubbles: true }) as unknown as Event);
    });
    await flush();
    const put = calls.find((c) => c.method === "PUT" && c.url === "/_panel/api/v1/profiles/claude-copy-1");
    expect(put).toBeDefined();
    expect(Object.keys(put!.body ?? {})).toEqual(["name"]);
    expect(put!.body?.name).toBe("新名字");
    expect(profileRow(card("claude"), "claude-copy-1").textContent ?? "").toContain("新名字");
    expect(profileRow(card("claude"), "claude-copy-1").querySelector('input[data-profile-rename-input="claude-copy-1"]')).toBeNull();

    // Esc 取消：重新进入编辑后 Esc，不发 PUT 且恢复原名展示。
    const rowAgain = profileRow(card("claude"), "claude-copy-1");
    await click(buttonByText(rowAgain, "改名")!);
    const inputAgain = rowAgain.querySelector<HTMLInputElement>('input[data-profile-rename-input="claude-copy-1"]')!;
    await page.type(inputAgain, "不应保存");
    const putsBefore = calls.filter((c) => c.method === "PUT" && c.url === "/_panel/api/v1/profiles/claude-copy-1").length;
    await act(async () => {
      inputAgain.dispatchEvent(new page.window.KeyboardEvent("keydown", { key: "Escape", bubbles: true }) as unknown as Event);
    });
    await flush();
    expect(calls.filter((c) => c.method === "PUT" && c.url === "/_panel/api/v1/profiles/claude-copy-1").length).toBe(putsBefore);
    expect(profileRow(card("claude"), "claude-copy-1").textContent ?? "").toContain("新名字");
  });

  it("auth rename IME guard: composing Enter/Escape (isComposing or keyCode 229) neither saves nor cancels editing", async () => {
    await renderPage();
    await expandAgent("claude");
    const row = profileRow(card("claude"), "claude-copy-1");
    await click(buttonByText(row, "改名")!);
    const input = row.querySelector<HTMLInputElement>('input[data-profile-rename-input="claude-copy-1"]')!;
    expect(input).not.toBeNull();
    await page.type(input, "拼音组合中");

    const callKeyDown = async (key: string, extra: { isComposing?: boolean; keyCode?: number }) => {
      const current = profileRow(card("claude"), "claude-copy-1").querySelector<HTMLInputElement>(
        'input[data-profile-rename-input="claude-copy-1"]',
      )!;
      const onKeyDown = reactProps(current).onKeyDown as ((event: unknown) => void) | undefined;
      expect(onKeyDown).toBeDefined();
      await act(async () => {
        onKeyDown!({
          key,
          keyCode: extra.keyCode,
          nativeEvent: { isComposing: extra.isComposing === true },
          isComposing: extra.isComposing === true,
          preventDefault: () => {},
          stopPropagation: () => {},
          currentTarget: current,
          target: current,
        });
      });
      await flush();
    };

    // 组合中 Enter：不提交（无 PUT）、仍在编辑态。
    await callKeyDown("Enter", { isComposing: true });
    expect(calls.some((c) => c.method === "PUT" && c.url === "/_panel/api/v1/profiles/claude-copy-1")).toBe(false);
    expect(profileRow(card("claude"), "claude-copy-1").querySelector('input[data-profile-rename-input="claude-copy-1"]')).not.toBeNull();

    // 组合中 Esc：不取消、不退出编辑态。
    await callKeyDown("Escape", { isComposing: true });
    expect(profileRow(card("claude"), "claude-copy-1").querySelector('input[data-profile-rename-input="claude-copy-1"]')).not.toBeNull();
    expect(calls.some((c) => c.method === "PUT" && c.url === "/_panel/api/v1/profiles/claude-copy-1")).toBe(false);

    // keyCode 229（部分输入法组合态回车）：同样不提交也不取消。
    await callKeyDown("Enter", { keyCode: 229 });
    await callKeyDown("Escape", { keyCode: 229 });
    expect(calls.some((c) => c.method === "PUT" && c.url === "/_panel/api/v1/profiles/claude-copy-1")).toBe(false);
    expect(profileRow(card("claude"), "claude-copy-1").querySelector('input[data-profile-rename-input="claude-copy-1"]')).not.toBeNull();

    // 非组合 Enter 正常保存（证明守卫只拦组合态）：
    await callKeyDown("Enter", { isComposing: false, keyCode: 13 });
    const put = calls.find((c) => c.method === "PUT" && c.url === "/_panel/api/v1/profiles/claude-copy-1");
    expect(put?.body).toEqual({ name: "拼音组合中" });
    expect(profileRow(card("claude"), "claude-copy-1").querySelector('input[data-profile-rename-input="claude-copy-1"]')).toBeNull();
  });

  it("watching disables auth rename button", async () => {
    await renderPage(true);
    await expandAgent("claude");
    const row = profileRow(card("claude"), "claude-copy-1");
    expect(buttonByText(row, "改名")!.disabled).toBe(true);
  });

  it("copy path failure (no clipboard API) selects text and prompts manual copy instead of claiming copied", async () => {
    await renderPage();
    await expandAgent("claude");
    const row = profileRow(card("claude"), "claude-copy-1");
    await click(buttonByText(row, "移除")!);
    const dialog = page.container.ownerDocument.querySelector<HTMLElement>("[data-remove-confirm]")!;
    expect(dialog).not.toBeNull();
    // 非安全上下文：navigator.clipboard 为 undefined 且 execCommand 复制失败 → copyText 返回 false。
    const originalNavigator = globalThis.navigator;
    const doc = globalThis.document as unknown as { execCommand?: unknown };
    const originalExec = doc.execCommand;
    Object.defineProperty(globalThis, "navigator", {
      configurable: true,
      value: { clipboard: undefined },
    });
    doc.execCommand = () => false;
    try {
      await click(buttonByText(dialog, "复制路径")!);
    } finally {
      Object.defineProperty(globalThis, "navigator", { configurable: true, value: originalNavigator });
      doc.execCommand = originalExec;
    }
    await flush();
    expect(dialog.textContent ?? "").toContain("手动复制");
    expect(dialog.textContent ?? "").not.toContain("已复制");
  });
});
