import { afterEach, beforeEach, describe, expect, it } from "bun:test";
import { act, createElement } from "react";
import { readFileSync } from "node:fs";
import { resolve } from "node:path";

import { openPage, type Page } from "../../../lib/page.fixture.ts";
import { SettingsProvider } from "../../../lib/settings.ts";
import { zh } from "../../i18n/zh.ts";
import { en } from "../../i18n/en.ts";
import {
  accessGroupOf,
  agentCategoryOf,
  hasThirdPartyApiSection,
  usesEnvSummarySection,
} from "./accessGroup.ts";
import { formatEnvProviderLabel, type AgentEnvSummary } from "./api.ts";
import { CodingHubAgentsPage } from "./CodingHubAgentsPage.tsx";
import { CodingHubModelsPage } from "../models/CodingHubModelsPage.tsx";
import { fetchLaunchModelCandidates } from "../../session/api.ts";
import { isRenderableExternalPlugin } from "../../sidebar/TeamConfigModal.tsx";
import { resolveRotateModelsForProfile } from "../../sidebar/SessionRow.tsx";
import type { RotateCapabilityAgent } from "../../sidebar/types.ts";
type ExternalPluginSection = Parameters<typeof isRenderableExternalPlugin>[0];

function jsonResp(payload: unknown, status = 200): Response {
  return new Response(JSON.stringify(payload), {
    status,
    headers: { "Content-Type": "application/json" },
  });
}

describe("Stage 166 W1-C: D-105 five-category Agents UI, env-summary, Models native scope & TeamConfig filter", () => {
  let page: Page | null = null;
  let origFetch: typeof globalThis.fetch;

  beforeEach(() => {
    origFetch = globalThis.fetch;
  });

  afterEach(async () => {
    globalThis.fetch = origFetch;
    if (page) {
      await page.close();
      page = null;
    }
  });

  it("accessGroupOf & five-category helpers classify all 12 agents accurately", () => {
    expect(agentCategoryOf("antigravity")).toBe("official_multi");
    expect(hasThirdPartyApiSection("antigravity")).toBe(true);
    expect(usesEnvSummarySection("antigravity")).toBe(false);

    for (const id of ["claude", "codex"]) {
      expect(accessGroupOf(id)).toBe("single_api");
      expect(agentCategoryOf(id)).toBe("panel_single_api");
      expect(hasThirdPartyApiSection(id)).toBe(true);
      expect(usesEnvSummarySection(id)).toBe(false);
    }

    expect(accessGroupOf("pi")).toBe("multi_api");
    expect(agentCategoryOf("pi")).toBe("panel_multi_api");
    expect(hasThirdPartyApiSection("pi")).toBe(true);
    expect(usesEnvSummarySection("pi")).toBe(false);

    for (const id of ["kimi", "grok"]) {
      expect(accessGroupOf(id)).toBe("multi_env_tui");
      expect(agentCategoryOf(id)).toBe("multi_env_tui");
      expect(hasThirdPartyApiSection(id)).toBe(false);
      expect(usesEnvSummarySection(id)).toBe(true);
    }

    expect(accessGroupOf("omp")).toBe("readonly");
    expect(agentCategoryOf("omp")).toBe("single_env_readonly");
    expect(hasThirdPartyApiSection("omp")).toBe(false);
    expect(usesEnvSummarySection("omp")).toBe(true);

    for (const id of ["opencode", "gemini", "copilot", "devin", "muse"]) {
      expect(accessGroupOf(id)).toBe("native_tui");
      expect(agentCategoryOf(id)).toBe("single_env_tui");
      expect(hasThirdPartyApiSection(id)).toBe(false);
      expect(usesEnvSummarySection(id)).toBe(true);
    }
  });

  it("formatEnvProviderLabel follows Leader D-103 pool-match / TUI-custom / auth rules", () => {
    expect(
      formatEnvProviderLabel(
        {
          kind: "api",
          displayLabel: "公司共享 DeepSeek",
          rawProvider: "deepseek",
          matchedApiPoolId: "pool-ds-1",
          matchedApiPoolName: "公司共享 DeepSeek",
        },
        zh["agents.tuiCustomSuffix"]!,
      ),
    ).toBe("公司共享 DeepSeek");

    expect(
      formatEnvProviderLabel(
        {
          kind: "api",
          displayLabel: "moonshot",
          rawProvider: "moonshot",
          matchedApiPoolId: null,
          matchedApiPoolName: null,
        },
        zh["agents.tuiCustomSuffix"]!,
      ),
    ).toBe("moonshot（TUI 自配）");

    expect(
      formatEnvProviderLabel(
        {
          kind: "api",
          displayLabel: "moonshot",
          rawProvider: "moonshot",
          matchedApiPoolId: null,
          matchedApiPoolName: null,
        },
        en["agents.tuiCustomSuffix"]!,
      ),
    ).toBe("moonshot (TUI custom)");

    expect(
      formatEnvProviderLabel(
        {
          kind: "auth",
          displayLabel: "openai",
          rawProvider: "openai",
          matchedApiPoolId: null,
          matchedApiPoolName: null,
        },
        zh["agents.tuiCustomSuffix"]!,
      ),
    ).toBe("openai");
  });

  it("T-166-3: AgentsPage renders kimi/grok Env Dirs, omp read-only env-summary, native_tui Native Env without second third-party-api section, and refreshes per-profile", async () => {
    const refreshCalls: Array<{ url: string; body: unknown }> = [];
    const kimiSummary: AgentEnvSummary = {
      agent: "kimi",
      envs: [
        {
          profileId: "builtin-host-kimi",
          envDir: "/home/u/.kimi",
          isNative: true,
          configured: true,
          sourceKind: "mixed",
          modelCount: 3,
          models: [
            { id: "kimi-k2", label: "Kimi K2", efforts: ["low", "high"] },
            { id: "kimi-k2-thinking" },
            { id: "kimi-k1.5" },
          ],
          providers: [
            {
              kind: "api",
              displayLabel: "公司 Moonshot 池",
              rawProvider: "moonshot",
              matchedApiPoolId: "pool-ms",
              matchedApiPoolName: "公司 Moonshot 池",
            },
            {
              kind: "api",
              displayLabel: "custom-relay",
              rawProvider: "custom-relay",
              matchedApiPoolId: null,
              matchedApiPoolName: null,
            },
          ],
          scannedAt: "2026-12-18T00:00:00Z",
        },
        {
          profileId: "kimi-copy-1",
          envDir: "/home/u/.codinghub/accounts/kimi/copy1",
          isNative: false,
          configured: false,
          sourceKind: "unconfigured",
          modelCount: 0,
          models: [],
          providers: [],
          scannedAt: "2026-12-18T00:00:00Z",
        },
      ],
    };

    const ompSummary: AgentEnvSummary = {
      agent: "omp",
      envs: [
        {
          profileId: "builtin-host-omp",
          envDir: "/home/u/.omp",
          isNative: true,
          configured: true,
          sourceKind: "mixed",
          modelCount: 5,
          models: [{ id: "m1" }, { id: "m2" }, { id: "m3" }, { id: "m4" }, { id: "m5" }],
          providers: [
            {
              kind: "auth",
              displayLabel: "anthropic",
              rawProvider: "anthropic",
              matchedApiPoolId: null,
              matchedApiPoolName: null,
            },
            {
              kind: "api",
              displayLabel: "OpenAI 企业池",
              rawProvider: "openai",
              matchedApiPoolId: "pool-oai",
              matchedApiPoolName: "OpenAI 企业池",
            },
          ],
          scannedAt: "2026-12-18T00:00:00Z",
        },
      ],
    };

    const opencodeSummary: AgentEnvSummary = {
      agent: "opencode",
      envs: [
        {
          profileId: "builtin-host-opencode",
          envDir: "/home/u/.config/opencode",
          isNative: true,
          configured: true,
          sourceKind: "readonly_api",
          modelCount: 4,
          models: [{ id: "o1" }, { id: "o2" }, { id: "o3" }, { id: "o4" }],
          providers: [
            {
              kind: "api",
              displayLabel: "openrouter",
              rawProvider: "openrouter",
              matchedApiPoolId: null,
              matchedApiPoolName: null,
            },
          ],
          scannedAt: "2026-12-18T00:00:00Z",
        },
      ],
    };

    globalThis.fetch = (async (input: RequestInfo | URL, init?: RequestInit) => {
      const url = typeof input === "string" ? input : input.toString();
      const method = (init?.method ?? "GET").toUpperCase();
      if (url.endsWith("/_panel/api/v1/system/engines")) {
        return jsonResp({
          engines: {
            claude: { installed: true },
            codex: { installed: true },
            antigravity: { installed: true },
            pi: { installed: true },
            kimi: { installed: true },
            grok: { installed: true },
            omp: { installed: true },
            opencode: { installed: true },
            gemini: { installed: true },
            copilot: { installed: true },
            devin: { installed: true },
            muse: { installed: true },
          },
        });
      }
      if (url.endsWith("/_panel/api/v1/profiles")) {
        return jsonResp({
          profiles: [
            {
              id: "builtin-host-kimi",
              agent: "kimi",
              name: "Kimi 原生",
              authKind: "oauth",
              isHostDefault: true,
              accountDir: "/home/u/.kimi",
            },
            {
              id: "kimi-copy-1",
              agent: "kimi",
              name: "Kimi 副本1",
              authKind: "oauth",
              accountDir: "/home/u/.codinghub/accounts/kimi/copy1",
            },
            {
              id: "builtin-host-opencode",
              agent: "opencode",
              name: "OpenCode 原生",
              authKind: "oauth",
              isHostDefault: true,
            },
          ],
        });
      }
      if (url.endsWith("/_panel/api/v1/api-pool")) {
        return jsonResp({ entries: [], bindings: {} });
      }
      if (url.endsWith("/_panel/api/v1/agents/omp/providers")) {
        return jsonResp({ providers: [] });
      }
      if (url.includes("/api-environment")) {
        return jsonResp({ mountedProfileId: null, sessions: [] });
      }
      if (url.endsWith("/_panel/api/v1/agents/kimi/env-summary")) {
        return jsonResp(kimiSummary);
      }
      if (url.endsWith("/_panel/api/v1/agents/omp/env-summary")) {
        return jsonResp(ompSummary);
      }
      if (url.endsWith("/_panel/api/v1/agents/opencode/env-summary")) {
        return jsonResp(opencodeSummary);
      }
      if (url.endsWith("/_panel/api/v1/agents/kimi/refresh-env") && method === "POST") {
        const parsedBody = init?.body ? JSON.parse(String(init.body)) : null;
        refreshCalls.push({ url, body: parsedBody });
        return jsonResp({
          agent: "kimi",
          envs: [
            {
              profileId: "kimi-copy-1",
              envDir: "/home/u/.codinghub/accounts/kimi/copy1",
              isNative: false,
              configured: true,
              sourceKind: "auth",
              modelCount: 2,
              models: [{ id: "kimi-k2" }, { id: "kimi-k1.5" }],
              providers: [
                {
                  kind: "auth",
                  displayLabel: "moonshot-oauth",
                  rawProvider: "moonshot-oauth",
                  matchedApiPoolId: null,
                  matchedApiPoolName: null,
                },
              ],
              scannedAt: "2026-12-18T00:05:00Z",
            },
          ],
        });
      }
      if (url.includes("/env-summary")) {
        return jsonResp({ agent: "other", envs: [] });
      }
      return jsonResp({}, 404);
    }) as typeof fetch;

    page = await openPage();
    page.window.localStorage.setItem("ovis:settings", JSON.stringify({ language: "zh" }));
    await page.render(
      createElement(
        SettingsProvider,
        null,
        createElement(CodingHubAgentsPage, {
          watching: false,
          onOpenPane: () => {},
          onCloseSettings: () => {},
        }),
      ),
    );
    await act(async () => {
      await new Promise((r) => setTimeout(r, 30));
    });

    const doc = page.container.ownerDocument;
    const expand = async (agent: string) => {
      const btn = doc.querySelector<HTMLElement>(`[data-expand-toggle="${agent}"]`)!;
      await act(async () => {
        btn.click();
        await new Promise((r) => setTimeout(r, 10));
      });
    };

    // 1. kimi: single "环境目录" section, no "third-party-api" section, provider alias + TUI custom suffix + model count
    await expand("kimi");
    const kimiCard = doc.querySelector<HTMLElement>('[data-agent-card="kimi"]')!;
    expect(kimiCard.querySelector('[data-agent-section="third-party-api"]')).toBeNull();
    expect(kimiCard.querySelector('[data-agent-section="official-auth"]')?.textContent ?? "").toContain("环境目录");
    const kimiNativeRow = kimiCard.querySelector<HTMLElement>('[data-profile-row="builtin-host-kimi"]')!;
    expect(kimiNativeRow.textContent ?? "").toContain("已配置");
    expect(kimiNativeRow.textContent ?? "").toContain("公司 Moonshot 池");
    expect(kimiNativeRow.textContent ?? "").toContain("custom-relay（TUI 自配）");
    expect(kimiNativeRow.textContent ?? "").toContain("3 个可用模型");
    expect(kimiNativeRow.querySelector('[data-action="launch-tui"]')?.textContent?.trim()).toBe("启动 TUI");

    const kimiCopyRow = kimiCard.querySelector<HTMLElement>('[data-profile-row="kimi-copy-1"]')!;
    expect(kimiCopyRow.textContent ?? "").toContain("未配置");
    expect(kimiCopyRow.textContent ?? "").toContain("0 个可用模型");

    // Click Refresh on kimi-copy-1 -> POST /agents/kimi/refresh-env { profileId: "kimi-copy-1" } and updates row
    const copyRefreshBtn = kimiCopyRow.querySelector<HTMLButtonElement>('[data-action="refresh-agent-env"]')!;
    await act(async () => {
      copyRefreshBtn.click();
      await new Promise((r) => setTimeout(r, 20));
    });
    expect(refreshCalls).toHaveLength(1);
    expect(refreshCalls[0]!.body).toEqual({ profileId: "kimi-copy-1" });
    expect(kimiCopyRow.textContent ?? "").toContain("已配置");
    expect(kimiCopyRow.textContent ?? "").toContain("moonshot-oauth");
    expect(kimiCopyRow.textContent ?? "").toContain("2 个可用模型");

    // 2. omp: single read-only "供应商" section, "登录 1 · API 1" summary, API pool alias, model count, refresh only
    const ompToggleText = doc.querySelector('[data-expand-toggle="omp"]')?.textContent ?? "";
    expect(ompToggleText).toContain("登录 1 · API 1");
    await expand("omp");
    const ompCard = doc.querySelector<HTMLElement>('[data-agent-card="omp"]')!;
    expect(ompCard.querySelector('[data-agent-section="third-party-api"]')).toBeNull();
    expect(ompCard.textContent ?? "").toContain("OpenAI 企业池");
    expect(ompCard.textContent ?? "").toContain("anthropic");
    expect(ompCard.textContent ?? "").toContain("5 个可用模型");
    const ompButtons = [...ompCard.querySelectorAll<HTMLButtonElement>('[data-agent-section="official-auth"] button')];
    expect(ompButtons.map((b) => b.textContent?.trim())).toEqual(["刷新"]);

    // 3. opencode: single "原生环境" section, no "third-party-api", "启动原生 CLI" + "刷新"
    await expand("opencode");
    const ocCard = doc.querySelector<HTMLElement>('[data-agent-card="opencode"]')!;
    expect(ocCard.querySelector('[data-agent-section="third-party-api"]')).toBeNull();
    expect(ocCard.querySelector('[data-agent-section="official-auth"]')?.textContent ?? "").toContain("原生环境");
    expect(ocCard.textContent ?? "").toContain("openrouter（TUI 自配）");
    expect(ocCard.textContent ?? "").toContain("4 个可用模型");
    expect(ocCard.querySelector('[data-action="opencode-login"]')?.textContent?.trim()).toBe("启动原生 CLI");
    expect(ocCard.querySelector('[data-action="refresh-agent-env"]')?.textContent?.trim()).toBe("刷新");
  });

  it("M4-1: CodingHubModelsPage shows '原生环境未配置' when nativeConfigured=false and availableModels is empty", async () => {
    globalThis.fetch = (async (input: RequestInfo | URL) => {
      const url = typeof input === "string" ? input : input.toString();
      if (url.endsWith("/_panel/api/v1/system/engines")) {
        return jsonResp({ engines: { kimi: { installed: true } } });
      }
      if (url.endsWith("/_panel/api/v1/agents/kimi/default-runtime-settings")) {
        return jsonResp({
          agent: "kimi",
          nativeConfigured: false,
          runtimeSettings: { defaultModel: "", defaultThinkingLevel: "" },
          availableModels: [],
          modelThinkingLevels: {},
          capabilities: {
            supportsDefaultModel: true,
            supportsDefaultThinkingLevel: false,
            supportsSubagentModel: false,
            supportsSubagentThinkingLevel: false,
            supportsCompact: false,
            supportsPerModelThinking: false,
          },
        });
      }
      return jsonResp({
        agent: "other",
        nativeConfigured: true,
        runtimeSettings: {},
        availableModels: [],
        capabilities: {
          supportsDefaultModel: true,
          supportsDefaultThinkingLevel: false,
          supportsSubagentModel: false,
          supportsSubagentThinkingLevel: false,
          supportsCompact: false,
          supportsPerModelThinking: false,
        },
      });
    }) as typeof fetch;

    page = await openPage();
    page.window.localStorage.setItem("ovis:settings", JSON.stringify({ language: "zh" }));
    await page.render(
      createElement(SettingsProvider, null, createElement(CodingHubModelsPage, { watching: false })),
    );
    await act(async () => {
      await new Promise((r) => setTimeout(r, 30));
    });

    const notice = page.container.querySelector('[data-model-native-unconfigured="kimi"]');
    expect(notice).not.toBeNull();
    expect(notice?.textContent ?? "").toContain("原生环境未配置");
  });

  it("T-166-9: fetchLaunchModelCandidates & resolveRotateModelsForProfile return empty list for unconfigured replica without falling back to engine models", async () => {
    const mockFetch = (async (input: RequestInfo | URL) => {
      const url = typeof input === "string" ? input : input.toString();
      if (url.endsWith("/_panel/api/v1/agents/kimi/env-summary")) {
        return jsonResp({
          agent: "kimi",
          envs: [
            {
              profileId: "builtin-host-kimi",
              envDir: "/home/u/.kimi",
              isNative: true,
              configured: true,
              sourceKind: "auth",
              modelCount: 1,
              models: [{ id: "kimi-k2", label: "Kimi K2", efforts: ["low", "high"] }],
              providers: [],
              scannedAt: "2026-12-18T00:00:00Z",
            },
            {
              profileId: "kimi-empty-replica",
              envDir: "/home/u/.codinghub/accounts/kimi/empty",
              isNative: false,
              configured: false,
              sourceKind: "unconfigured",
              modelCount: 0,
              models: [],
              providers: [],
              scannedAt: "2026-12-18T00:00:00Z",
            },
          ],
        });
      }
      if (url.endsWith("/_panel/api/v1/system/rotate-capabilities")) {
        return jsonResp({
          agents: {
            kimi: {
              models: [{ id: "engine-fallback-model", label: "Should Not Appear" }],
            },
          },
        });
      }
      return jsonResp({}, 404);
    }) as typeof fetch;

    // Configured native env gets its own models & efforts
    const nativeRes = await fetchLaunchModelCandidates("kimi", "builtin-host-kimi", mockFetch);
    expect(nativeRes.models).toEqual(["kimi-k2"]);
    expect(nativeRes.efforts).toEqual(["low", "high"]);

    // Unconfigured empty replica MUST return empty list, never falling back to engine-fallback-model
    const emptyRes = await fetchLaunchModelCandidates("kimi", "kimi-empty-replica", mockFetch);
    expect(emptyRes.models).toEqual([]);

    // SessionRow rotate modal helper: profile with explicit empty models[] does NOT fall back to engineCap.models
    const engineCap: RotateCapabilityAgent = {
      engine: "kimi",
      models: [{ id: "engine-fallback-model" }],
      profiles: [
        { profileId: "builtin-host-kimi", models: [{ id: "kimi-k2" }] },
        { profileId: "kimi-empty-replica", models: [] },
      ],
    };
    expect(resolveRotateModelsForProfile(engineCap, "builtin-host-kimi").map((m) => m.id)).toEqual(["kimi-k2"]);
    expect(resolveRotateModelsForProfile(engineCap, "kimi-empty-replica")).toEqual([]);
  });

  it("T-166-10: isRenderableExternalPlugin filters out empty global plugins with zero hardcoded plugin names", () => {
    const emptyGlobalPlugin: ExternalPluginSection = {
      pluginName: "some-global-plugin",
      title: "Global Plugin",
      fields: [],
      seatColumns: [],
      seats: [],
      initialState: { enabled: true, config: {}, seats: [], copyBlocks: [] },
    };
    expect(isRenderableExternalPlugin(emptyGlobalPlugin)).toBe(false);

    const projectPluginWithFields: ExternalPluginSection = {
      pluginName: "project-plugin",
      title: "Project Plugin",
      fields: [{ key: "k", label: "L", type: "text" }],
      seatColumns: [],
      seats: [],
    };
    expect(isRenderableExternalPlugin(projectPluginWithFields)).toBe(true);

    const projectPluginWithCopyBlocks: ExternalPluginSection = {
      pluginName: "copy-plugin",
      title: "Copy Plugin",
      fields: [],
      seatColumns: [],
      seats: [],
      initialState: {
        enabled: true,
        config: {},
        seats: [],
        copyBlocks: [{ id: "copy-1", title: "Prompt", content: "hello" }],
      },
    };
    expect(isRenderableExternalPlugin(projectPluginWithCopyBlocks)).toBe(true);

    // Ensure TeamConfigModal.tsx contains zero hardcoded plugin names
    const teamConfigSrc = readFileSync(
      resolve(import.meta.dir, "../../sidebar/TeamConfigModal.tsx"),
      "utf-8",
    );
    expect(teamConfigSrc.toLowerCase()).not.toContain("ovis");
  });

  it("zh.ts and en.ts contain symmetrical Stage 166 keys", () => {
    const stage166Keys = [
      "agents.envDirsTitle",
      "agents.nativeEnvTitle",
      "agents.launchTui",
      "agents.launchNativeCli",
      "agents.refresh",
      "agents.tuiCustomSuffix",
      "agents.modelCount",
      "agents.envConfigured",
      "agents.envUnconfigured",
      "agents.envProvidersLabel",
      "agents.envNoProviders",
      "agents.summaryEnvDirs",
      "agents.summaryNativeEnv",
      "models.nativeUnconfigured",
    ];
    for (const key of stage166Keys) {
      expect(typeof zh[key], `zh missing ${key}`).toBe("string");
      expect((zh[key] ?? "").trim().length, `zh empty ${key}`).toBeGreaterThan(0);
      expect(typeof en[key], `en missing ${key}`).toBe("string");
      expect((en[key] ?? "").trim().length, `en empty ${key}`).toBeGreaterThan(0);
    }
  });
});
