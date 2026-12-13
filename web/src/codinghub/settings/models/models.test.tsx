import { afterEach, beforeEach, describe, expect, it } from "bun:test";
import { act, createElement } from "react";

import { openPage, reactProps, type Page } from "../../../lib/page.fixture.ts";
import { CodingHubModelsPage } from "./CodingHubModelsPage.tsx";

const BACKUP_NOTE = "将修改该 agent 所有账户的配置文件（含宿主默认目录），修改前自动备份";
const OFFICIAL_BACKUP_NOTE =
  "将修改该 agent 所有官方鉴权账户的配置文件（含宿主默认目录），修改前自动备份";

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

const FULL_CAPS = {
  supportsDefaultModel: true,
  supportsGlobalThinking: true,
  thinkingLevels: ["low", "medium", "high"],
  supportsSubagentModel: true,
  supportsSubagentThinking: true,
  subagentThinkingLevels: ["low", "high"],
  supportsAutoCompactToggle: true,
  supportsAutoCompactTrigger: true,
};

describe("CodingHubModelsPage", () => {
  const descriptors = new Map<string, PropertyDescriptor | undefined>();
  let page: Page;
  let calls: RecordedCall[];
  const OPENCODE_CACHED_UPDATED_AT = "2026-04-01T00:00:00.000Z";
  const OPENCODE_FRESH_UPDATED_AT = "2026-05-02T03:04:05.000Z";
  const OPENCODE_FRESH_MODELS = ["opencode-cached", "opencode-fresh"];
  let opencodeRefreshMode: "success" | "failure" | "fallback200" = "success";
  let opencodeRefreshGate: Promise<void> | null = null;
  let releaseOpencodeRefresh: (() => void) | null = null;
  let claudeGetFailuresRemaining = 0;
  let claudeGetFailureMode: "http500" | "network" = "http500";
  let enginesInstalled: Record<string, boolean> | null = null;
  let putFullResponse = false;
  let savedClaudeDefaultModel: string | null = null;
  let nativeConsistentCopyDiffers = false;
  let claudeGpt6Scenario = false;

  /** claude 保存后的最新 GET 形态：panel 与 disk 均已更新为 model。 */
  const claudeUpdatedPayload = (model: string) => {
    const six = {
      defaultModel: model,
      defaultThinkingLevel: "high",
      subagentModel: "claude-haiku",
      subagentThinkingLevel: "low",
      autoCompactEnabled: true,
      autoCompactTriggerTokens: 80000,
    };
    return {
      runtimeSettings: { ...six },
      capabilities: FULL_CAPS,
      availableModels: [{ id: "claude-sonnet" }, { id: "claude-opus" }],
      accounts: [
        { profileId: "claude-native", name: "Native", isNative: true, panel: { ...six }, disk: { ...six } },
        { profileId: "claude-second", name: "Second", isNative: false, panel: { ...six }, disk: { ...six } },
      ],
    };
  };

  const mockFetch = (async (input: string | URL | Request, init?: RequestInit) => {
    const url = typeof input === "string" ? input : input instanceof URL ? input.href : input.url;
    const method = init?.method ?? "GET";
    const body = init?.body ? (JSON.parse(String(init.body)) as Record<string, unknown>) : null;
    calls.push({ url, method, body });
    if (method === "GET" && url === "/_panel/api/v1/system/engines") {
      if (!enginesInstalled) return jsonResponse({ error: "not found" }, 404);
      return jsonResponse({
        engines: Object.fromEntries(
          Object.entries(enginesInstalled).map(([id, installed]) => [id, { binary: id, installed }]),
        ),
      });
    }
    if (method === "GET" && url === "/_panel/api/v1/api-pool") {
      return jsonResponse({
        entries: [
          { boundAgents: ["claude"], models: ["api-only-claude"] },
          { boundAgents: ["codex"], models: [{ id: "api-codex" }] },
          { boundAgents: ["pi"], models: ["api-pi", "glm-5.4"], vendorId: "custom", endpointId: "manual" },
        ],
      });
    }
    const match = url.match(/^\/_panel\/api\/v1\/agents\/([^/]+)\/default-runtime-settings$/);
    if (match && method === "GET") {
      const agent = decodeURIComponent(match[1]!);
      if (agent === "claude") {
        if (claudeGetFailuresRemaining > 0) {
          claudeGetFailuresRemaining -= 1;
          if (claudeGetFailureMode === "network") throw new Error("network down");
          return jsonResponse({ error: "claude boom" }, 500);
        }
        if (nativeConsistentCopyDiffers) {
          const six = {
            defaultModel: "claude-sonnet",
            defaultThinkingLevel: "high",
            subagentModel: "claude-haiku",
            subagentThinkingLevel: "low",
            autoCompactEnabled: true,
            autoCompactTriggerTokens: 80000,
          };
          return jsonResponse({
            runtimeSettings: { ...six },
            capabilities: FULL_CAPS,
            availableModels: [{ id: "claude-sonnet" }, { id: "claude-opus" }],
            accounts: [
              {
                profileId: "claude-native",
                name: "Native",
                isNative: true,
                panel: { ...six, defaultModel: "native-model" },
                disk: { ...six, defaultModel: "native-model" },
              },
              {
                profileId: "claude-second",
                name: "Second",
                isNative: false,
                panel: { ...six, defaultModel: "copy-panel-model" },
                disk: { ...six, defaultModel: "copy-disk-model" },
              },
            ],
          });
        }
        if (claudeGpt6Scenario) {
          const six = {
            defaultModel: "claude-opus-4-6",
            defaultThinkingLevel: "high",
            subagentModel: "claude-haiku",
            subagentThinkingLevel: "low",
            autoCompactEnabled: true,
            autoCompactTriggerTokens: 80000,
          };
          return jsonResponse({
            runtimeSettings: { ...six },
            capabilities: FULL_CAPS,
            availableModels: [
              { id: "claude-opus-4-6" },
              { id: "gpt-6-sol" },
              { id: "gpt-6-pro" },
            ],
            accounts: [
              {
                profileId: "claude-native",
                name: "Native",
                isNative: true,
                panel: { ...six },
                disk: { ...six },
              },
            ],
          });
        }
        if (savedClaudeDefaultModel) {
          return jsonResponse(claudeUpdatedPayload(savedClaudeDefaultModel));
        }
        return jsonResponse({
          runtimeSettings: {
            defaultModel: "claude-sonnet",
            defaultThinkingLevel: "high",
            subagentModel: "claude-haiku",
            subagentThinkingLevel: "low",
            autoCompactEnabled: true,
            autoCompactTriggerTokens: 80000,
            modelThinkingLevels: { "claude-sonnet": "max" },
            modelCompactOverrides: { "claude-sonnet": 123 },
            autoCompactKeepRecentTokens: 999,
            autoCompactTriggerExpr: "80%",
            enabledModels: ["claude-sonnet"],
          },
          capabilities: FULL_CAPS,
          availableModels: [{ id: "claude-sonnet" }, { id: "claude-opus" }],
          accounts: [
            {
              profileId: "claude-native",
              name: "Native",
              isNative: true,
              panel: {
                defaultModel: "claude-sonnet",
                defaultThinkingLevel: "high",
                subagentModel: "claude-haiku",
                subagentThinkingLevel: "low",
                autoCompactEnabled: true,
                autoCompactTriggerTokens: 80000,
              },
              disk: {
                defaultModel: "disk-model",
                defaultThinkingLevel: "high",
                subagentModel: "claude-haiku",
                subagentThinkingLevel: "low",
                autoCompactEnabled: true,
                autoCompactTriggerTokens: 80000,
              },
            },
            {
              profileId: "claude-second",
              name: "Second",
              isNative: false,
              panel: {
                defaultModel: "other-model",
                defaultThinkingLevel: "high",
                subagentModel: "claude-haiku",
                subagentThinkingLevel: "low",
                autoCompactEnabled: true,
                autoCompactTriggerTokens: 80000,
              },
              disk: null,
            },
          ],
        });
      }
      if (agent === "codex") {
        return jsonResponse({
          runtimeSettings: {
            defaultModel: "codex-1",
            defaultThinkingLevel: "medium",
            subagentModel: "codex-mini",
            autoCompactEnabled: true,
            autoCompactTriggerTokens: 50000,
          },
          capabilities: {
            ...FULL_CAPS,
            supportsSubagentModel: false,
            supportsSubagentThinking: false,
            supportsAutoCompactToggle: false,
            supportsAutoCompactTrigger: false,
          },
          availableModels: ["codex-1", "codex-2"],
        });
      }
      if (agent === "pi") {
        return jsonResponse({
          runtimeSettings: {
            defaultModel: "pi-preferred-model",
            defaultThinkingLevel: "high",
            subagentModel: "pi-preferred-subagent",
            subagentThinkingLevel: "high",
            autoCompactEnabled: true,
            autoCompactTriggerTokens: 60000,
            enabledModels: [
              { id: "pi-preferred-model", provider: "custom", label: "Preferred" },
              { id: "pi-other-model" },
              { id: "gone-model", provider: "old-provider" },
            ],
            modelThinkingLevels: { "pi-preferred-model": "high", "gone-model": "low" },
          },
          capabilities: {
            ...FULL_CAPS,
            maxEnabledModels: 4,
            models: [{ id: "pi-other-model", reasoningLevels: ["medium", "max"] }],
          },
          availableModels: [
            { id: "pi-preferred-model", reasoningLevels: ["low", "high"] },
            { id: "pi-other-model" },
            { id: "pi-third-model" },
            { id: "zai-coding-cn/glm-5.4" },
          ],
          piEffective: {
            preferredDefaultModel: "pi-preferred-model",
            effectiveDefaultModel: "pi-fallback-model",
            defaultModelFallback: true,
            defaultModelNotice: "首选模型不可用，已回落到剩余 API 的模型",
            preferredThinkingLevel: "high",
            effectiveThinkingLevel: "medium",
            thinkingLevelDowngraded: true,
            thinkingLevelNotice: "当前模型不支持首选思考等级，已降档",
            preferredSubagentModel: "pi-preferred-subagent",
            effectiveSubagentModel: "pi-fallback-subagent",
            subagentModelFallback: true,
            subagentModelNotice: "首选 Subagent 模型不可用，已回落",
            preferredSubagentThinkingLevel: "high",
            effectiveSubagentThinkingLevel: "low",
            subagentThinkingLevelDowngraded: true,
            subagentThinkingLevelNotice: "Subagent 思考等级已降档",
          },
        });
      }
      if (agent === "opencode") {
        return jsonResponse({
          runtimeSettings: { defaultModel: "opencode-cached" },
          capabilities: FULL_CAPS,
          availableModels: [{ id: "opencode-cached" }, { id: "opencode-cached-2" }],
          modelsUpdatedAt: OPENCODE_CACHED_UPDATED_AT,
        });
      }
      return jsonResponse({
        runtimeSettings: { defaultModel: `${agent}-model` },
        capabilities: FULL_CAPS,
        availableModels: [{ id: `${agent}-model` }],
      });
    }
    if (method === "POST" && url === "/_panel/api/v1/agents/opencode/refresh-models") {
      if (opencodeRefreshGate) await opencodeRefreshGate;
      if (opencodeRefreshMode === "failure") {
        return jsonResponse({ ok: false, error: "opencode models failed" }, 500);
      }
      if (opencodeRefreshMode === "fallback200") {
        return jsonResponse({
          models: [{ id: "opencode-cached" }, { id: "opencode-cached-2" }],
          fromCache: true,
          updatedAt: OPENCODE_CACHED_UPDATED_AT,
          error: "`opencode models` 探测失败: 退出码 Some(1)",
        }, 200);
      }
      return jsonResponse({
        ok: true,
        models: [...OPENCODE_FRESH_MODELS],
        availableModels: [...OPENCODE_FRESH_MODELS],
        modelsUpdatedAt: OPENCODE_FRESH_UPDATED_AT,
      });
    }
    if (match && method === "PUT") {
      const agent = decodeURIComponent(match[1]!);
      if (agent === "claude" && typeof body?.defaultModel === "string" && body.defaultModel !== "") {
        savedClaudeDefaultModel = body.defaultModel;
      }
      if (putFullResponse && agent === "claude" && savedClaudeDefaultModel) {
        return jsonResponse({ ok: true, ...claudeUpdatedPayload(savedClaudeDefaultModel) });
      }
      return jsonResponse({ ok: true });
    }
    return jsonResponse({ ok: false, error: `unexpected ${method} ${url}` }, 404);
  }) as unknown as typeof fetch;

  beforeEach(() => {
    opencodeRefreshMode = "success";
    opencodeRefreshGate = null;
    releaseOpencodeRefresh = null;
    claudeGetFailuresRemaining = 0;
    claudeGetFailureMode = "http500";
    enginesInstalled = null;
    putFullResponse = false;
    savedClaudeDefaultModel = null;
    nativeConsistentCopyDiffers = false;
    claudeGpt6Scenario = false;
    page = openPage("https://codinghub.example/");
    page.window.localStorage.setItem("ovis:settings", JSON.stringify({ language: "zh" }));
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

  const renderPage = async (watching = false) => {
    await page.render(createElement(CodingHubModelsPage, { watching, fetchImpl: mockFetch }));
    await flush();
  };

  const q = <E extends Element = HTMLElement>(selector: string): E =>
    page.container.querySelector<E>(selector)!;

  // I-311：候选改为共用 ModelCombobox——点击输入框展开后从 Portal 的
  // listbox（在 document.body 下、经 aria-controls 关联）读 role=option。
  const candidateValues = async (agent: string): Promise<string[]> => {
    const input = q<HTMLInputElement>(`[data-model-default-model="${agent}"]`);
    expect(input.getAttribute("role")).toBe("combobox");
    await act(async () => {
      input.click();
    });
    await flush();
    const listId = input.getAttribute("aria-controls")!;
    const list = page.window.document.getElementById(listId)!;
    expect(list).not.toBeNull();
    expect(list.getAttribute("role")).toBe("listbox");
    return [...list.querySelectorAll("[role='option']")].map(
      (o) => o.getAttribute("data-value") ?? (o.textContent ?? ""),
    );
  };

  const comboboxOptionsFor = (input: HTMLInputElement) => {
    const listId = input.getAttribute("aria-controls")!;
    const list = page.window.document.getElementById(listId)!;
    return [...list.querySelectorAll("[role='option']")].map((o) => ({
      value: o.getAttribute("data-value") ?? "",
      text: o.textContent ?? "",
      selected: o.getAttribute("aria-selected"),
      el: o as unknown as HTMLElement,
    }));
  };

  const dispatchKeydown = async (el: HTMLElement, key: string) => {
    await act(async () => {
      el.dispatchEvent(
        new page.window.KeyboardEvent("keydown", { key, bubbles: true, cancelable: true }) as unknown as Event,
      );
    });
    await flush();
  };

  const typeField = async (el: HTMLInputElement, value: string) => {
    const proto = (page.window as unknown as { HTMLInputElement: { prototype: HTMLInputElement } }).HTMLInputElement.prototype;
    await act(async () => {
      Object.getOwnPropertyDescriptor(proto, "value")!.set!.call(el, value);
      (reactProps(el).onChange as ((event: { target: HTMLInputElement }) => void) | undefined)?.({ target: el });
    });
    await flush();
  };

  const selectField = async (el: HTMLSelectElement, value: string) => {
    const proto = (page.window as unknown as { HTMLSelectElement: { prototype: HTMLSelectElement } }).HTMLSelectElement.prototype;
    await act(async () => {
      Object.getOwnPropertyDescriptor(proto, "value")!.set!.call(el, value);
      el.dispatchEvent(new page.window.Event("change", { bubbles: true }) as unknown as Event);
    });
    await flush();
  };

  const putCallsFor = (agent: string) =>
    calls.filter(
      (c) => c.method === "PUT" && c.url === `/_panel/api/v1/agents/${agent}/default-runtime-settings`,
    );

  const getCallsFor = (agent: string) =>
    calls.filter(
      (c) => c.method === "GET" && c.url === `/_panel/api/v1/agents/${agent}/default-runtime-settings`,
    );

  const clickEl = async (el: HTMLElement) => {
    await act(async () => {
      el.click();
    });
    await flush();
  };

  it("loads per-agent defaults; single-API agents use official models only, pi uses only its own availableModels", async () => {
    await renderPage();
    expect(calls.some((c) => c.method === "GET" && c.url === "/_panel/api/v1/agents/claude/default-runtime-settings")).toBe(true);
    // I-324：不再拉 API 池拼接候选（裸名会与后端带前缀模型重复）
    expect(calls.some((c) => c.method === "GET" && c.url === "/_panel/api/v1/api-pool")).toBe(false);

    expect(q<HTMLInputElement>('[data-model-default-model="claude"]').value).toBe("claude-sonnet");
    expect(q<HTMLSelectElement>('[data-model-default-thinking="claude"]').value).toBe("high");
    expect(q<HTMLInputElement>('[data-model-subagent-model="claude"]').value).toBe("claude-haiku");
    expect(q<HTMLInputElement>('[data-model-compact-trigger-tokens="claude"]').value).toBe("80000");
    expect(q<HTMLSelectElement>('[data-model-compact-enabled="claude"]').value).toBe("true");

    const claudeCandidates = await candidateValues("claude");
    expect(claudeCandidates).toContain("claude-opus");
    expect(claudeCandidates).toContain("claude-sonnet");
    // 单一 API agent 只管官方鉴权账户，不混入 API 池（ApiKey 卡）模型
    expect(claudeCandidates).not.toContain("api-only-claude");
    expect(claudeCandidates).not.toContain("api-codex");
    expect(claudeCandidates).not.toContain("api-pi");

    const codexCandidates = await candidateValues("codex");
    expect(codexCandidates).toContain("codex-2");
    expect(codexCandidates).not.toContain("api-codex");
    expect(codexCandidates).not.toContain("api-only-claude");

    // I-324：pi 只用自己报告的 availableModels（含带供应商前缀的完整列表），
    // 不再混入 API 池绑给 pi 的裸模型（glm-5.4/api-pi）造成重复
    const piCandidates = await candidateValues("pi");
    expect(piCandidates).toContain("pi-preferred-model");
    expect(piCandidates).toContain("zai-coding-cn/glm-5.4");
    expect(piCandidates).not.toContain("api-pi");
    expect(piCandidates).not.toContain("glm-5.4");
    expect(piCandidates).not.toContain("api-only-claude");

    // I-311：全页不再有 <datalist>，默认/Subagent 模型框均为 combobox
    expect(page.container.querySelectorAll("datalist").length).toBe(0);
    expect(page.window.document.querySelectorAll("datalist").length).toBe(0);
    for (const sel of ['[data-model-default-model="claude"]', '[data-model-subagent-model="claude"]']) {
      expect(q<HTMLInputElement>(sel).getAttribute("role")).toBe("combobox");
    }

    // pi 才有逐模型思考区块；其他裁剪字段控件不得出现
    const text = page.container.textContent ?? "";
    const claudeCardText = page.container.querySelector('[data-model-agent="claude"]')!.textContent ?? "";
    expect(claudeCardText).not.toContain("逐模型思考");
    const piCardText = page.container.querySelector('[data-model-agent="pi"]')!.textContent ?? "";
    expect(piCardText).toContain("逐模型思考");
    expect(text).not.toContain("保留近期");
    expect(text).not.toContain("触发表达式");
  });

  it("I-324: pi candidates show only prefixed availableModels, not bare api-pool models", async () => {
    await renderPage();
    const piCandidates = await candidateValues("pi");
    // 后端 availableModels 已包含自定义供应商带前缀的完整列表
    expect(piCandidates).toContain("zai-coding-cn/glm-5.4");
    // API 池中绑给 pi 的裸名 glm-5.4 与 api-pi 不再混入，避免同一模型重复出现
    expect(piCandidates).not.toContain("glm-5.4");
    expect(piCandidates).not.toContain("api-pi");
    expect(new Set(piCandidates).size).toBe(piCandidates.length);
    expect(calls.some((c) => c.method === "GET" && c.url === "/_panel/api/v1/api-pool")).toBe(false);
  });

  it("greys out omp card with an explicit unsupported note and no controls", async () => {
    await renderPage();
    const card = page.container.querySelector(`[data-model-agent="omp"]`)!;
    expect(card).not.toBeNull();
    expect(card.textContent ?? "").toContain("omp 不支持默认运行设置");
    expect(card.querySelectorAll("input, select, button").length).toBe(0);
  });

  it("disables fields the agent capabilities do not support", async () => {
    await renderPage();
    // codex caps: subagent 与 compact 不支持
    expect(q<HTMLInputElement>('[data-model-subagent-model="codex"]').disabled).toBe(true);
    expect(q<HTMLSelectElement>('[data-model-subagent-thinking="codex"]').disabled).toBe(true);
    expect(q<HTMLSelectElement>('[data-model-compact-enabled="codex"]').disabled).toBe(true);
    expect(q<HTMLInputElement>('[data-model-compact-trigger-tokens="codex"]').disabled).toBe(true);
    // 默认模型仍可用
    expect(q<HTMLInputElement>('[data-model-default-model="codex"]').disabled).toBe(false);
    const codexCard = page.container.querySelector(`[data-model-agent="codex"]`)!;
    expect(codexCard.textContent ?? "").toContain("不支持");
  });

  it("shows the backup note beside every editable card save button", async () => {
    await renderPage();
    const text = page.container.textContent ?? "";
    // 页首说明为成人话版本（不再含 ApiKey 卡等内部术语），卡片底部备份提示不变
    expect(text).toContain(
      "修改会写入该 agent 的全部登录账户，只改你动过的项，修改前自动备份。API 条目的模型在 Agent 页各条目里设置。",
    );
    expect(text).not.toContain("ApiKey 卡");
    expect(text).toContain(OFFICIAL_BACKUP_NOTE);
    expect(text).toContain("将修改该 agent 所有");
    expect(text).toContain("含宿主默认目录");
    expect(text).toContain("修改前自动备份");
    expect(text).toContain("官方鉴权账户");

    // 单一 API agent 卡：官方鉴权账户提示；pi/opencode 保留所有账户提示
    const officialOccurrences = text.split(OFFICIAL_BACKUP_NOTE).length - 1;
    expect(officialOccurrences).toBeGreaterThanOrEqual(5);
    for (const agent of ["claude", "codex", "antigravity", "kimi", "grok"]) {
      const card = page.container.querySelector(`[data-model-agent="${agent}"]`)!;
      expect(card.textContent ?? "").toContain(OFFICIAL_BACKUP_NOTE);
      expect(card.textContent ?? "").toContain("官方鉴权账户");
      expect(page.container.querySelector(`[data-model-save="${agent}"]`)).not.toBeNull();
    }
    for (const agent of ["opencode", "pi"]) {
      const card = page.container.querySelector(`[data-model-agent="${agent}"]`)!;
      expect(card.textContent ?? "").toContain(BACKUP_NOTE);
      expect(page.container.querySelector(`[data-model-save="${agent}"]`)).not.toBeNull();
    }
  });

  it("renders pi preferred vs effective notices on model fallback and thinking downgrade, keeping preferred values", async () => {
    await renderPage();

    const defaultNotice = page.container.querySelector('[data-pi-effective-notice="default-model"]')!;
    expect(defaultNotice).not.toBeNull();
    expect(defaultNotice.getAttribute("role")).toBe("status");
    expect(defaultNotice.textContent ?? "").toContain("首选：pi-preferred-model");
    expect(defaultNotice.textContent ?? "").toContain("当前实际生效：pi-fallback-model");
    expect(defaultNotice.textContent ?? "").toContain("首选模型不可用，已回落到剩余 API 的模型");

    const thinkingNotice = page.container.querySelector('[data-pi-effective-notice="thinking-level"]')!;
    expect(thinkingNotice).not.toBeNull();
    expect(thinkingNotice.textContent ?? "").toContain("首选思考等级：high");
    expect(thinkingNotice.textContent ?? "").toContain("实际生效：medium");
    expect(thinkingNotice.textContent ?? "").toContain("当前模型不支持首选思考等级，已降档");

    const subagentNotice = page.container.querySelector('[data-pi-effective-notice="subagent-model"]')!;
    expect(subagentNotice).not.toBeNull();
    expect(subagentNotice.textContent ?? "").toContain("首选：pi-preferred-subagent");
    expect(subagentNotice.textContent ?? "").toContain("当前实际生效：pi-fallback-subagent");
    expect(subagentNotice.textContent ?? "").toContain("首选 Subagent 模型不可用，已回落");

    const subagentThinkingNotice = page.container.querySelector(
      '[data-pi-effective-notice="subagent-thinking"]',
    )!;
    expect(subagentThinkingNotice).not.toBeNull();
    expect(subagentThinkingNotice.textContent ?? "").toContain("首选思考等级：high");
    expect(subagentThinkingNotice.textContent ?? "").toContain("实际生效：low");
    expect(subagentThinkingNotice.textContent ?? "").toContain("Subagent 思考等级已降档");

    // 首选值仍保留在输入框中，不被实际生效值覆盖
    expect(q<HTMLInputElement>('[data-model-default-model="pi"]').value).toBe("pi-preferred-model");
    expect(q<HTMLSelectElement>('[data-model-default-thinking="pi"]').value).toBe("high");
    expect(q<HTMLInputElement>('[data-model-subagent-model="pi"]').value).toBe("pi-preferred-subagent");
    expect(q<HTMLSelectElement>('[data-model-subagent-thinking="pi"]').value).toBe("high");

    // 非 pi 卡片不渲染 pi 有效值提示
    const claudeCard = page.container.querySelector(`[data-model-agent="claude"]`)!;
    expect(claudeCard.querySelector('[data-pi-effective-notice="default-model"]')).toBeNull();
  });

  it("saves only the changed trigger field via PUT patch", async () => {
    await renderPage();
    await typeField(q<HTMLInputElement>('[data-model-compact-trigger-tokens="claude"]'), "90000");
    await clickEl(q<HTMLButtonElement>('[data-model-save="claude"]'));
    const puts = putCallsFor("claude");
    expect(puts.length).toBe(1);
    expect(Object.keys(puts[0]!.body ?? {})).toEqual(["autoCompactTriggerTokens"]);
    expect(puts[0]!.body).toEqual({ autoCompactTriggerTokens: 90000 });
    // 保存成功后基线前移：保存按钮回到不可点，再点零新增请求
    expect(q<HTMLButtonElement>('[data-model-save="claude"]').disabled).toBe(true);
    await clickEl(q<HTMLButtonElement>('[data-model-save="claude"]'));
    expect(putCallsFor("claude").length).toBe(1);
  });

  it("submits the default model/thinking pair together when only defaultModel changes", async () => {
    await renderPage();
    await typeField(q<HTMLInputElement>('[data-model-default-model="claude"]'), "claude-opus");
    await clickEl(q<HTMLButtonElement>('[data-model-save="claude"]'));
    const puts = putCallsFor("claude");
    expect(puts.length).toBe(1);
    expect(puts[0]!.body).toEqual({ defaultModel: "claude-opus", defaultThinkingLevel: "high" });
  });

  it("submits the subagent pair together when only subagentThinkingLevel changes", async () => {
    await renderPage();
    await selectField(q<HTMLSelectElement>('[data-model-subagent-thinking="claude"]'), "high");
    await clickEl(q<HTMLButtonElement>('[data-model-save="claude"]'));
    const puts = putCallsFor("claude");
    expect(puts.length).toBe(1);
    expect(puts[0]!.body).toEqual({ subagentModel: "claude-haiku", subagentThinkingLevel: "high" });
  });

  it("sends null when a field is cleared and never sends pi keys for non-pi agents", async () => {
    await renderPage();
    await typeField(q<HTMLInputElement>('[data-model-compact-trigger-tokens="claude"]'), "");
    await clickEl(q<HTMLButtonElement>('[data-model-save="claude"]'));
    const puts = putCallsFor("claude");
    expect(puts.length).toBe(1);
    expect(puts[0]!.body).toEqual({ autoCompactTriggerTokens: null });
    for (const forbidden of [
      "modelThinkingLevels",
      "modelCompactOverrides",
      "autoCompactKeepRecentTokens",
      "autoCompactTriggerExpr",
      "enabledModels",
    ]) {
      expect(Object.prototype.hasOwnProperty.call(puts[0]!.body ?? {}, forbidden)).toBe(false);
    }
  });

  it("keeps save disabled with no changes and after reverting to the original value", async () => {
    await renderPage();
    const saveButton = q<HTMLButtonElement>('[data-model-save="claude"]');
    expect(saveButton.disabled).toBe(true);
    await clickEl(saveButton);
    // 直接调用 disabled 按钮的 handler 也必须零请求（补丁为空时守卫）。
    await act(async () => {
      (reactProps(saveButton).onClick as (() => void) | undefined)?.();
    });
    await flush();
    expect(putCallsFor("claude").length).toBe(0);

    await typeField(q<HTMLInputElement>('[data-model-compact-trigger-tokens="claude"]'), "90000");
    expect(q<HTMLButtonElement>('[data-model-save="claude"]').disabled).toBe(false);
    await typeField(q<HTMLInputElement>('[data-model-compact-trigger-tokens="claude"]'), "80000");
    expect(q<HTMLButtonElement>('[data-model-save="claude"]').disabled).toBe(true);
    await clickEl(q<HTMLButtonElement>('[data-model-save="claude"]'));
    expect(putCallsFor("claude").length).toBe(0);
  });

  it("I-311: expanding the combobox, typing to search and pressing Esc/blur without changing the value is not a change", async () => {
    await renderPage();
    const input = q<HTMLInputElement>('[data-model-default-model="claude"]');
    const saveButton = q<HTMLButtonElement>('[data-model-save="claude"]');
    expect(saveButton.disabled).toBe(true);

    // 点击展开：列出全部模型（不被当前值 claude-sonnet 过滤），仍不算改动
    await clickEl(input);
    expect(comboboxOptionsFor(input).map((o) => o.value)).toContain("claude-opus");
    expect(comboboxOptionsFor(input).map((o) => o.value)).toContain("claude-sonnet");
    expect(saveButton.disabled).toBe(true);

    // 打字搜索（仅过滤）后按 Esc：回滚到打开时的值，保存仍禁用、零 PUT
    await typeField(input, "opus");
    // C645-4：opus 仅部分匹配 claude-opus，末尾追加手填项 "opus"
    expect(comboboxOptionsFor(input).map((o) => o.value)).toEqual(["claude-opus", "opus"]);
    await dispatchKeydown(input, "Escape");
    expect(q<HTMLInputElement>('[data-model-default-model="claude"]').value).toBe("claude-sonnet");
    expect(q<HTMLButtonElement>('[data-model-save="claude"]').disabled).toBe(true);
    await clickEl(q<HTMLButtonElement>('[data-model-save="claude"]'));
    expect(putCallsFor("claude").length).toBe(0);

    // 再展开后直接失焦关闭（没打字没改值）：同样不算改动
    const inputAgain = q<HTMLInputElement>('[data-model-default-model="claude"]');
    await clickEl(inputAgain);
    await act(async () => {
      inputAgain.blur();
    });
    await flush();
    expect(q<HTMLButtonElement>('[data-model-save="claude"]').disabled).toBe(true);
    await clickEl(q<HTMLButtonElement>('[data-model-save="claude"]'));
    expect(putCallsFor("claude").length).toBe(0);
  });

  it("I-311: clearing the default model submits null for the default pair", async () => {
    await renderPage();
    const input = q<HTMLInputElement>('[data-model-default-model="claude"]');
    const wrapper = input.closest(".ch-model-combobox")!;
    expect(wrapper).not.toBeNull();
    const clearButton = wrapper.querySelector<HTMLButtonElement>(".ch-model-combobox-clear")!;
    expect(clearButton).not.toBeNull();
    await clickEl(clearButton);
    expect(q<HTMLInputElement>('[data-model-default-model="claude"]').value).toBe("");
    expect(q<HTMLButtonElement>('[data-model-save="claude"]').disabled).toBe(false);
    await clickEl(q<HTMLButtonElement>('[data-model-save="claude"]'));
    const puts = putCallsFor("claude");
    expect(puts.length).toBe(1);
    expect(puts[0]!.body).toEqual({ defaultModel: null, defaultThinkingLevel: "high" });
  });

  it("shows load error with retry, blocks saving, and recovers after a successful retry (HTTP 500)", async () => {
    claudeGetFailuresRemaining = 1;
    claudeGetFailureMode = "http500";
    await renderPage();
    const card = page.container.querySelector('[data-model-agent="claude"]')!;
    const errorBox = page.container.querySelector('[data-model-load-error="claude"]');
    expect(errorBox).not.toBeNull();
    expect(errorBox!.textContent ?? "").toContain("加载失败");
    expect(errorBox!.textContent ?? "").toContain("claude boom");
    expect(q<HTMLButtonElement>('[data-model-save="claude"]').disabled).toBe(true);
    expect(q<HTMLInputElement>('[data-model-default-model="claude"]').disabled).toBe(true);
    await clickEl(q<HTMLButtonElement>('[data-model-save="claude"]'));
    expect(putCallsFor("claude").length).toBe(0);
    expect(card.textContent ?? "").not.toContain("已保存");

    await clickEl(q<HTMLButtonElement>('[data-model-retry="claude"]'));
    expect(page.container.querySelector('[data-model-load-error="claude"]')).toBeNull();
    expect(q<HTMLInputElement>('[data-model-default-model="claude"]').disabled).toBe(false);
    expect(q<HTMLInputElement>('[data-model-default-model="claude"]').value).toBe("claude-sonnet");
    expect(q<HTMLButtonElement>('[data-model-save="claude"]').disabled).toBe(true);
  });

  it("shows load error on network failure too", async () => {
    claudeGetFailuresRemaining = 1;
    claudeGetFailureMode = "network";
    await renderPage();
    const errorBox = page.container.querySelector('[data-model-load-error="claude"]');
    expect(errorBox).not.toBeNull();
    expect(errorBox!.textContent ?? "").toContain("network down");
    expect(q<HTMLButtonElement>('[data-model-save="claude"]').disabled).toBe(true);
    await clickEl(q<HTMLButtonElement>('[data-model-retry="claude"]'));
    expect(page.container.querySelector('[data-model-load-error="claude"]')).toBeNull();
    expect(q<HTMLInputElement>('[data-model-default-model="claude"]').value).toBe("claude-sonnet");
  });

  it("shows accounts disk-diff and accounts-differ hints under the field", async () => {
    await renderPage();
    const claudeCard = page.container.querySelector('[data-model-agent="claude"]')!;
    expect(claudeCard.textContent ?? "").toContain("终端里直接启动用的是 disk-model");
    expect(claudeCard.textContent ?? "").toContain("2 个账户设置不同，保存这一项会统一");
    expect(page.container.querySelector('[data-model-disk-diff="defaultModel"]')).not.toBeNull();
    expect(page.container.querySelector('[data-model-accounts-differ="defaultModel"]')).not.toBeNull();
    // C635：两条提示收进该项 SettingsRow 的 description 小字位，以 ` · ` 合成一行，不再独立占带分隔线的行
    const diskHint = page.container.querySelector('[data-model-disk-diff="defaultModel"]')!;
    expect(diskHint.tagName).toBe("SPAN");
    expect(diskHint.closest(".settings-row")).not.toBeNull();
    expect(claudeCard.textContent ?? "").toContain(
      "终端里直接启动用的是 disk-model · 2 个账户设置不同，保存这一项会统一",
    );
    // 面板与磁盘一致的字段不展示小字
    expect(page.container.querySelector('[data-model-disk-diff="subagentModel"]')).toBeNull();
    // pi 不返回 accounts，不展示这两类小字
    const piCard = page.container.querySelector('[data-model-agent="pi"]')!;
    expect(piCard.textContent ?? "").not.toContain("终端里直接启动用的是");
    expect(piCard.textContent ?? "").not.toContain("个账户设置不同");
  });

  it("rebuilds card state from the PUT response on save so the disk-diff hint disappears without refetch", async () => {
    putFullResponse = true;
    await renderPage();
    const claudeCard = page.container.querySelector('[data-model-agent="claude"]')!;
    expect(page.container.querySelector('[data-model-disk-diff="defaultModel"]')).not.toBeNull();
    expect(claudeCard.textContent ?? "").toContain("终端里直接启动用的是 disk-model");
    const getsBefore = getCallsFor("claude").length;

    await typeField(q<HTMLInputElement>('[data-model-default-model="claude"]'), "claude-opus");
    await clickEl(q<HTMLButtonElement>('[data-model-save="claude"]'));

    expect(putCallsFor("claude").length).toBe(1);
    // PUT 响应完整时直接以其重建状态，不再额外 GET
    expect(getCallsFor("claude").length).toBe(getsBefore);
    expect(q<HTMLInputElement>('[data-model-default-model="claude"]').value).toBe("claude-opus");
    expect(page.container.querySelector('[data-model-disk-diff="defaultModel"]')).toBeNull();
    expect(claudeCard.textContent ?? "").not.toContain("终端里直接启动用的是");
  });

  it("refetches once after a bare PUT response and clears the disk-diff hint", async () => {
    await renderPage();
    expect(page.container.querySelector('[data-model-disk-diff="defaultModel"]')).not.toBeNull();
    const getsBefore = getCallsFor("claude").length;

    await typeField(q<HTMLInputElement>('[data-model-default-model="claude"]'), "claude-opus");
    await clickEl(q<HTMLButtonElement>('[data-model-save="claude"]'));

    expect(putCallsFor("claude").length).toBe(1);
    // PUT 仅 {ok:true} 缺关键字段时自动重新 GET 一次
    expect(getCallsFor("claude").length).toBe(getsBefore + 1);
    expect(q<HTMLInputElement>('[data-model-default-model="claude"]').value).toBe("claude-opus");
    expect(page.container.querySelector('[data-model-disk-diff="defaultModel"]')).toBeNull();
  });

  it("only reports disk diff from the native account when a native account exists", async () => {
    nativeConsistentCopyDiffers = true;
    await renderPage();
    const claudeCard = page.container.querySelector('[data-model-agent="claude"]')!;
    // 原生账户 panel 与 disk 一致时，即使副本账户不一致也不误报副本磁盘值
    expect(page.container.querySelector('[data-model-disk-diff="defaultModel"]')).toBeNull();
    expect(claudeCard.textContent ?? "").not.toContain("终端里直接启动用的是 copy-disk-model");
    expect(claudeCard.textContent ?? "").not.toContain("copy-disk-model");
  });

  it("compact toggle is a tri-state select: unset shows 默认 and choosing 默认 submits null", async () => {
    await renderPage();
    // 从未设置（opencode GET 无 autoCompactEnabled）时显示「默认」而非「关」
    const opencodeSelect = q<HTMLSelectElement>('[data-model-compact-enabled="opencode"]');
    expect(opencodeSelect.value).toBe("");
    expect(
      [...opencodeSelect.querySelectorAll("option")].map((o) => (o as HTMLOptionElement).textContent),
    ).toEqual(["默认", "开启", "关闭"]);

    // claude 基线为 true，选「默认」后仅提交 autoCompactEnabled: null
    await selectField(q<HTMLSelectElement>('[data-model-compact-enabled="claude"]'), "");
    await clickEl(q<HTMLButtonElement>('[data-model-save="claude"]'));
    const puts = putCallsFor("claude");
    expect(puts.length).toBe(1);
    expect(puts[0]!.body).toEqual({ autoCompactEnabled: null });
  });

  it("pi follow-global first option shows 默认 when the global thinking level is unset", async () => {
    await renderPage();
    await selectField(q<HTMLSelectElement>('[data-model-default-thinking="pi"]'), "");
    expect(
      q<HTMLSelectElement>('[data-pi-model-thinking="pi-other-model"]').querySelector("option")!
        .textContent,
    ).toBe("跟随全局（当前：默认）");
  });

  it("pi per-model thinking: search/add/change/follow-global/remove/max/unavailable", async () => {
    await renderPage();
    const piCard = page.container.querySelector('[data-model-agent="pi"]')!;
    const entryOf = (id: string) =>
      page.container.querySelector(`[data-pi-model-entry="${id}"]`)!;
    // 已录入条目原样带出：等级、当前不可用标记、每模型 reasoningLevels
    expect(entryOf("pi-preferred-model").textContent ?? "").toContain("pi-preferred-model");
    expect(q<HTMLSelectElement>('[data-pi-model-thinking="pi-preferred-model"]').value).toBe("high");
    const preferredOptions = [...q<HTMLSelectElement>('[data-pi-model-thinking="pi-preferred-model"]').querySelectorAll("option")].map((o) => (o as HTMLOptionElement).value);
    expect(preferredOptions).toContain("low");
    expect(preferredOptions).toContain("high");
    expect(preferredOptions).not.toContain("medium");
    // pi-other 的等级来自 capabilities 元数据（medium/max）
    const otherOptions = [...q<HTMLSelectElement>('[data-pi-model-thinking="pi-other-model"]').querySelectorAll("option")].map((o) => (o as HTMLOptionElement).value);
    expect(otherOptions).toContain("medium");
    expect(otherOptions).toContain("max");
    expect(q<HTMLSelectElement>('[data-pi-model-thinking="pi-other-model"]').value).toBe("");
    // 标题为「逐模型思考等级（count / max）」且跟随全局首项显示当前全局等级
    expect(piCard.textContent ?? "").toContain("逐模型思考等级（3 / 4）");
    expect(piCard.textContent ?? "").not.toContain("已启用模型（");
    expect(
      q<HTMLSelectElement>('[data-pi-model-thinking="pi-other-model"]').querySelector("option")!
        .textContent,
    ).toBe("跟随全局（当前：high）");
    // 当前不可用模型保留并可改等级
    expect(entryOf("gone-model").textContent ?? "").toContain("当前不可用");
    expect(q<HTMLSelectElement>('[data-pi-model-thinking="gone-model"]').value).toBe("low");
    expect(piCard.textContent ?? "").toContain("未单独设置的模型跟随全局默认思考等级");
    expect(piCard.textContent ?? "").not.toContain("Ctrl" + "+P");
    expect(piCard.textContent ?? "").not.toContain("轮" + "换");

    // 添加（I-311 合并组件）：同一 combobox 既搜索又选择，已录入的不出现在候选中，
    // 且没有任何原生 <select>「添加」下拉；手填列表外名称不被接受。
    const addInput = q<HTMLInputElement>('[data-pi-model-search="pi"]');
    expect(addInput.tagName).toBe("INPUT");
    expect(addInput.getAttribute("role")).toBe("combobox");
    expect(page.container.querySelector("select[data-pi-model-add-select='pi']")).toBeNull();
    await clickEl(addInput);
    const initialAddValues = comboboxOptionsFor(addInput).map((o) => o.value);
    expect(initialAddValues).toContain("pi-third-model");
    expect(initialAddValues).not.toContain("pi-preferred-model");
    expect(initialAddValues).not.toContain("pi-other-model");

    // 手填列表外名称：不出现自定义项、「添加」保持禁用
    await typeField(addInput, "not-a-real-model");
    expect(comboboxOptionsFor(addInput).map((o) => o.value)).toEqual([]);
    expect(piCard.textContent ?? "").not.toContain("使用“not-a-real-model”");
    expect(q<HTMLButtonElement>('[data-pi-model-add="pi"]').disabled).toBe(true);

    // 搜索过滤后点选候选，再点「添加」
    await typeField(addInput, "third");
    const filteredValues = comboboxOptionsFor(addInput).map((o) => o.value);
    expect(filteredValues).toEqual(["pi-third-model"]);
    await clickEl(comboboxOptionsFor(addInput)[0]!.el);
    expect(q<HTMLInputElement>('[data-pi-model-search="pi"]').value).toBe("pi-third-model");
    expect(q<HTMLButtonElement>('[data-pi-model-add="pi"]').disabled).toBe(false);
    await clickEl(q<HTMLButtonElement>('[data-pi-model-add="pi"]'));
    expect(entryOf("pi-third-model")).not.toBeNull();
    // 无该模型等级数据时按通用等级列出并注明
    expect(entryOf("pi-third-model").textContent ?? "").toContain("供应商未提供，按通用等级列出");
    const thirdOptions = [...q<HTMLSelectElement>('[data-pi-model-thinking="pi-third-model"]').querySelectorAll("option")].map((o) => (o as HTMLOptionElement).value);
    expect(thirdOptions).toContain("medium");
    // 达到上限（capabilities.maxEnabledModels = 4）禁用添加
    expect(piCard.textContent ?? "").toContain("已达到启用模型上限");
    expect(q<HTMLButtonElement>('[data-pi-model-add="pi"]').disabled).toBe(true);
    expect(q<HTMLInputElement>('[data-pi-model-search="pi"]').disabled).toBe(true);

    // 改等级、切跟随全局、移除
    await selectField(q<HTMLSelectElement>('[data-pi-model-thinking="pi-third-model"]'), "medium");
    await selectField(q<HTMLSelectElement>('[data-pi-model-thinking="pi-preferred-model"]'), "");
    await clickEl(q<HTMLButtonElement>('[data-pi-model-remove="pi-other-model"]'));
    expect(page.container.querySelector('[data-pi-model-entry="pi-other-model"]')).toBeNull();
    expect(q<HTMLButtonElement>('[data-model-save="pi"]').disabled).toBe(false);

    await clickEl(q<HTMLButtonElement>('[data-model-save="pi"]'));
    const puts = putCallsFor("pi");
    expect(puts.length).toBe(1);
    const body = puts[0]!.body ?? {};
    expect(Object.prototype.hasOwnProperty.call(body, "defaultModel")).toBe(false);
    expect(body.enabledModels).toEqual([
      { id: "pi-preferred-model", provider: "custom", label: "Preferred" },
      { id: "gone-model", provider: "old-provider" },
      { id: "pi-third-model" },
    ]);
    expect(body.modelThinkingLevels).toEqual({ "gone-model": "low", "pi-third-model": "medium" });
  });

  it("pi changing only the default thinking level does not submit enabledModels/modelThinkingLevels", async () => {
    await renderPage();
    await selectField(q<HTMLSelectElement>('[data-model-default-thinking="pi"]'), "low");
    await clickEl(q<HTMLButtonElement>('[data-model-save="pi"]'));
    const puts = putCallsFor("pi");
    expect(puts.length).toBe(1);
    expect(puts[0]!.body).toEqual({ defaultModel: "pi-preferred-model", defaultThinkingLevel: "low" });
  });

  it("disables editing and saving in watching mode", async () => {
    await renderPage(true);
    expect(q<HTMLInputElement>('[data-model-default-model="claude"]').disabled).toBe(true);
    expect(q<HTMLInputElement>('[data-model-default-model="claude"]').value).toBe("claude-sonnet");
    expect(q<HTMLSelectElement>('[data-model-default-thinking="claude"]').disabled).toBe(true);
    expect(q<HTMLInputElement>('[data-model-subagent-model="claude"]').disabled).toBe(true);
    expect(q<HTMLSelectElement>('[data-model-compact-enabled="claude"]').disabled).toBe(true);
    expect(q<HTMLInputElement>('[data-model-compact-trigger-tokens="claude"]').disabled).toBe(true);
    expect(q<HTMLButtonElement>('[data-model-save="claude"]').disabled).toBe(true);
    expect(q<HTMLButtonElement>('[data-model-refresh="opencode"]').disabled).toBe(true);
  });

  it("opencode renders cached GET models first, auto-refreshes via POST refresh-models, and manual refresh re-triggers it", async () => {
    opencodeRefreshGate = new Promise<void>((resolve) => {
      releaseOpencodeRefresh = resolve;
    });
    await renderPage();

    // GET 缓存先渲染（POST 尚未返回，不阻塞）：候选仍为缓存列表，自动刷新已发起且按钮处于刷新中
    expect(await candidateValues("opencode")).toContain("opencode-cached");
    expect(await candidateValues("opencode")).toContain("opencode-cached-2");
    expect(await candidateValues("opencode")).not.toContain("opencode-fresh");
    const postCalls = () =>
      calls.filter((c) => c.method === "POST" && c.url === "/_panel/api/v1/agents/opencode/refresh-models");
    expect(postCalls().length).toBe(1);
    const refreshButton = q<HTMLButtonElement>('[data-model-refresh="opencode"]');
    expect(refreshButton.disabled).toBe(true);
    expect(refreshButton.textContent ?? "").toContain("刷新中…");

    // POST 返回后更新为最新列表并清除旧列表/失败提示
    releaseOpencodeRefresh!();
    opencodeRefreshGate = null;
    await flush();
    expect(await candidateValues("opencode")).toContain("opencode-fresh");
    expect(await candidateValues("opencode")).toContain("opencode-cached");
    expect(await candidateValues("opencode")).not.toContain("opencode-cached-2");
    expect(page.container.querySelector('[data-opencode-stale-models="1"]')).toBeNull();
    const updatedAtEl = page.container.querySelector('[data-opencode-models-updated-at="1"]')!;
    expect(updatedAtEl).not.toBeNull();
    expect(updatedAtEl.textContent ?? "").toContain(new Date(OPENCODE_FRESH_UPDATED_AT).toLocaleString());
    expect(updatedAtEl.textContent ?? "").not.toContain(OPENCODE_FRESH_UPDATED_AT);

    // 点击「刷新」再次触发 POST refresh-models
    const before = postCalls().length;
    const buttonAgain = q<HTMLButtonElement>('[data-model-refresh="opencode"]');
    expect(buttonAgain.disabled).toBe(false);
    expect(buttonAgain.textContent ?? "").toContain("刷新");
    await act(async () => {
      buttonAgain.click();
    });
    await flush();
    expect(postCalls().length).toBe(before + 1);
    expect(await candidateValues("opencode")).toContain("opencode-fresh");
  });

  it("opencode refresh failure keeps cached models and shows stale notice with local updated-at time", async () => {
    opencodeRefreshMode = "failure";
    await renderPage();

    expect(
      calls.some((c) => c.method === "POST" && c.url === "/_panel/api/v1/agents/opencode/refresh-models"),
    ).toBe(true);
    // 失败时保留缓存列表不清空
    expect(await candidateValues("opencode")).toContain("opencode-cached");
    expect(await candidateValues("opencode")).toContain("opencode-cached-2");
    expect(await candidateValues("opencode")).not.toContain("opencode-fresh");

    const stale = page.container.querySelector('[data-opencode-stale-models="1"]');
    expect(stale).not.toBeNull();
    const text = stale!.textContent ?? "";
    expect(text).toContain("旧列表");
    expect(text).toContain(`更新时间：${new Date(OPENCODE_CACHED_UPDATED_AT).toLocaleString()}`);
    expect(text).not.toContain(OPENCODE_CACHED_UPDATED_AT);
  });

  it("opencode refresh HTTP 200 fallback with fromCache=true keeps cached models and shows stale notice (C604)", async () => {
    opencodeRefreshMode = "fallback200";
    await renderPage();

    expect(await candidateValues("opencode")).toContain("opencode-cached");
    expect(await candidateValues("opencode")).toContain("opencode-cached-2");
    const stale = page.container.querySelector('[data-opencode-stale-models="1"]');
    expect(stale).not.toBeNull();
    const text = stale!.textContent ?? "";
    expect(text).toContain("旧列表");
    expect(text).toContain("探测失败");
  });

  it("S7: cards follow AGENT_DISPLAY_ORDER and hide not-installed agents; probe failure keeps all", async () => {
    await renderPage();
    const all = [...page.container.querySelectorAll("[data-model-agent]")].map((el) =>
      el.getAttribute("data-model-agent"),
    );
    expect(all).toEqual(["claude", "codex", "antigravity", "grok", "kimi", "opencode", "pi", "omp"]);
  });

  it("S7: not-installed agents are not listed on the models page", async () => {
    enginesInstalled = {
      claude: true, codex: true, antigravity: false, grok: true,
      kimi: false, opencode: true, pi: true, omp: true,
    };
    await renderPage();
    const ids = [...page.container.querySelectorAll("[data-model-agent]")].map((el) =>
      el.getAttribute("data-model-agent"),
    );
    expect(ids).toEqual(["claude", "codex", "grok", "opencode", "pi", "omp"]);
  });

  it("C651-4: 模型页搜索不等于改值——部分匹配保存保持禁用，无匹配/自定义项/清空才亮起", async () => {
    claudeGpt6Scenario = true;
    await renderPage();
    const field = () => q<HTMLInputElement>('[data-model-default-model="claude"]');
    const save = () => q<HTMLButtonElement>('[data-model-save="claude"]');
    expect(field().value).toBe("claude-opus-4-6");
    expect(save().disabled).toBe(true);

    // 1. 展开并输入 "gpt-6"（对 gpt-6-sol/gpt-6-pro 部分匹配）：只是搜索，保存保持 disabled
    await clickEl(field());
    await typeField(field(), "gpt-6");
    expect(field().value).toBe("gpt-6");
    expect(comboboxOptionsFor(field()).map((o) => o.value)).toEqual([
      "gpt-6-sol",
      "gpt-6-pro",
      "gpt-6",
    ]);
    expect(save().disabled).toBe(true);

    // 2. 失焦：输入框显示回打开时的原值，保存仍 disabled
    // （happy-dom 未聚焦元素 blur() 为空操作，真实打字必先聚焦，故先 focus 再 blur）
    await act(async () => {
      field().focus();
      field().blur();
    });
    await flush();
    expect(field().value).toBe("claude-opus-4-6");
    expect(save().disabled).toBe(true);

    // 3. 逐字输入到部分匹配仍 disabled → 无匹配 gpt-6x 亮起 → 退格回 gpt-6 恢复 disabled
    for (const prefix of ["g", "gp", "gpt", "gpt-", "gpt-6"]) {
      await typeField(field(), prefix);
      expect(save().disabled).toBe(true);
    }
    await typeField(field(), "gpt-6x");
    expect(field().value).toBe("gpt-6x");
    expect(save().disabled).toBe(false);
    await typeField(field(), "gpt-6");
    expect(field().value).toBe("gpt-6");
    expect(save().disabled).toBe(true);

    // 4. 点击末尾「使用“gpt-6”」明确提交：值变为 gpt-6，保存 enabled
    const custom = comboboxOptionsFor(field()).find((o) => o.value === "gpt-6")!;
    expect(custom.text).toBe("使用“gpt-6”");
    await clickEl(custom.el);
    expect(field().value).toBe("gpt-6");
    expect(save().disabled).toBe(false);

    // 5. 点 × 清空：明确改动，值变为 ""，保存 enabled
    const wrapper = field().closest(".ch-model-combobox")!;
    const clearButton = wrapper.querySelector<HTMLButtonElement>(".ch-model-combobox-clear")!;
    expect(clearButton).not.toBeNull();
    await clickEl(clearButton);
    expect(field().value).toBe("");
    expect(save().disabled).toBe(false);
  });
});
