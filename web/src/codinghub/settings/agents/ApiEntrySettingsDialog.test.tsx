import { afterEach, beforeEach, describe, expect, it } from "bun:test";
import { readFileSync } from "node:fs";
import { join } from "node:path";
import { act, createElement } from "react";

import { openPage, type Page } from "../../../lib/page.fixture.ts";
import { SettingsProvider } from "../../../lib/settings.ts";
import { ApiEntrySettingsDialog } from "./ApiEntrySettingsDialog.tsx";

interface RecordedCall {
  url: string;
  method: string;
  body: Record<string, unknown> | null;
  credentials: string | undefined;
}

interface Scenario {
  profile: Record<string, unknown>;
  runtime: Record<string, unknown>;
  poolEntry: Record<string, unknown> | null;
  refreshBody?: Record<string, unknown>;
  refreshStatus?: number;
  /** 按顺序消耗的 runtime PUT 状态码，耗尽后恒 200。 */
  runtimePutStatuses?: number[];
}

function jsonResponse(payload: unknown, status = 200): Response {
  return new Response(JSON.stringify(payload), {
    status,
    headers: { "Content-Type": "application/json" },
  });
}

function makeFetch(scenario: Scenario, calls: RecordedCall[]) {
  const runtimePutStatuses = [...(scenario.runtimePutStatuses ?? [])];
  return (async (input: string | URL | Request, init?: RequestInit) => {
    const url = typeof input === "string" ? input : input instanceof URL ? input.href : input.url;
    const method = init?.method ?? "GET";
    const body = init?.body ? (JSON.parse(String(init.body)) as Record<string, unknown>) : null;
    calls.push({ url, method, body, credentials: init?.credentials });

    if (method === "GET" && url === "/_panel/api/v1/api-pool") {
      return jsonResponse({ pool: scenario.poolEntry ? [scenario.poolEntry] : [] });
    }
    if (method === "POST" && url.includes("/refresh-models")) {
      return jsonResponse(scenario.refreshBody ?? {}, scenario.refreshStatus ?? 200);
    }
    const runtimeMatch = url.match(/^\/_panel\/api\/v1\/profiles\/[^/]+\/runtime-settings$/);
    if (runtimeMatch && method === "GET") return jsonResponse(scenario.runtime);
    if (runtimeMatch && method === "PUT") {
      const status = runtimePutStatuses.shift() ?? 200;
      return jsonResponse(status === 200 ? { ok: true } : { error: "boom" }, status);
    }
    const profileMatch = url.match(/^\/_panel\/api\/v1\/profiles\/[^/]+$/);
    if (profileMatch && method === "GET") return jsonResponse(scenario.profile);
    if (profileMatch && method === "PUT") return jsonResponse({ ok: true });
    return jsonResponse({ error: `unexpected ${method} ${url}` }, 404);
  }) as unknown as typeof fetch;
}

const BASE_CAPS = {
  supportsThinking: true,
  supportsSubagentModel: true,
  supportsSubagentThinking: true,
  supportsAutoCompact: true,
  thinkingLevels: ["low", "high"],
  subagentThinkingLevels: ["low", "high"],
};

describe("ApiEntrySettingsDialog (Stage 135 S1b)", () => {
  const descriptors = new Map<string, PropertyDescriptor | undefined>();
  let page: Page;

  beforeEach(() => {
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
  });

  afterEach(async () => {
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

  const renderDialog = async (
    scenario: Scenario,
    calls: RecordedCall[],
    events: string[],
    agent: string,
    profileId = "profile-1",
  ) => {
    await page.render(
      createElement(SettingsProvider, {
        children: createElement(ApiEntrySettingsDialog, {
          profileId,
          agent,
          poolEntryId: "pool-1",
          fetchImpl: makeFetch(scenario, calls),
          onSaved: () => events.push("saved"),
          onClose: () => events.push("close"),
        }),
      }),
    );
    await flush();
  };

  const dialog = (): HTMLElement =>
    page.container.ownerDocument.querySelector<HTMLElement>('[data-api-entry-settings-dialog="1"]')!;

  const click = async (el: Element) => {
    await act(async () => {
      (el as HTMLElement).click();
    });
    await flush();
  };

  const setSelectValue = async (sel: HTMLSelectElement, value: string) => {
    const proto = (page.window as unknown as { HTMLSelectElement: { prototype: HTMLSelectElement } })
      .HTMLSelectElement.prototype;
    await act(async () => {
      Object.getOwnPropertyDescriptor(proto, "value")!.set!.call(sel, value);
      sel.dispatchEvent(new page.window.Event("change", { bubbles: true }) as unknown as Event);
    });
    await flush();
  };

  const field = (name: string): HTMLInputElement | HTMLSelectElement =>
    dialog().querySelector<HTMLInputElement | HTMLSelectElement>(`[data-field="${name}"]`)!;

  const selectOptionValues = (name: string): string[] =>
    [...(field(name) as HTMLSelectElement).querySelectorAll("option")].map((option) => option.value);

  /** Claude 分档：先在真下拉里选「手动输入」，再往切出的文本框输值。 */
  const setClaudeTierManual = async (modelKey: string, value: string) => {
    const sel = field(modelKey) as HTMLSelectElement;
    const manual = [...sel.querySelectorAll("option")].find((option) => option.textContent === "手动输入")!;
    expect(manual, "应有「手动输入」选项").toBeDefined();
    await setSelectValue(sel, manual.value);
    await page.type(field(modelKey) as HTMLInputElement, value);
  };

  const saveButton = (): HTMLButtonElement =>
    dialog().querySelector<HTMLButtonElement>('[data-api-dialog-action="save"]')!;

  const puts = (calls: RecordedCall[], suffix: string) =>
    calls.filter((c) => c.method === "PUT" && c.url.endsWith(suffix));

  const claudeScenario = (overrides: Partial<Scenario> = {}): Scenario => ({
    profile: {
      id: "profile-1",
      agent: "claude",
      name: "Claude API 卡",
      authKind: "api_key",
      notes: "managed-by: api-pool:pool-1",
      providerOptions: {
        claudeOpusModel: "glm-opus[1M]",
        claudeOpusModelName: "Opus 显示名",
        claudeSonnetModel: "glm-sonnet",
        claudeHaikuModel: "glm-haiku",
        claudeFableModel: "glm-fable",
        claudeSmallFastModel: "glm-fast",
        claudeAuthMode: "auth_token",
        "managed-by": "api-pool:pool-1",
        keepToken: "keep",
      },
    },
    runtime: {
      runtimeSettings: {
        defaultModel: "glm-opus",
        defaultThinkingLevel: "high",
        subagentModel: "glm-fast",
        subagentThinkingLevel: "low",
        autoCompactEnabled: true,
        autoCompactTriggerTokens: 800000,
        enabledModels: null,
      },
      capabilities: BASE_CAPS,
      availableModels: ["glm-opus", "glm-sonnet", "glm-haiku", "glm-fable", "glm-fast"],
    },
    poolEntry: {
      id: "pool-1",
      name: "Pool One",
      vendorId: "glm",
      models: ["glm-opus", "glm-sonnet", "glm-haiku", "glm-fable", "glm-fast"],
      modelsUpdatedAt: "2026-01-01T00:00:00Z",
      modelsStale: false,
    },
    ...overrides,
  });

  it("Claude：五档映射 + 独立 [1M] + claudeAuthMode，两步保存顺序与载荷", async () => {
    const calls: RecordedCall[] = [];
    const events: string[] = [];
    await renderDialog(claudeScenario(), calls, events, "claude");

    const root = dialog();
    expect(root.getAttribute("role")).toBe("dialog");
    expect(root.getAttribute("aria-modal")).toBe("true");
    expect(root.querySelector('[data-section="available-models"]')).not.toBeNull();
    expect(root.querySelector('[data-section="enabled-models"]')).not.toBeNull();
    expect(root.querySelector('[data-section="default-model"]')).not.toBeNull();
    expect(root.querySelector('[data-section="subagent-model"]')).not.toBeNull();
    expect(root.querySelector('[data-section="auto-compact"]')).not.toBeNull();
    // 来源池信息 + VendorBadge 消费（更新时间按本地时间格式渲染，title 保留原始 ISO）
    expect(root.textContent ?? "").toContain("Pool One");
    expect(root.querySelector('[title="2026-01-01T00:00:00Z"]')?.textContent ?? "").toMatch(
      /\d{4}-\d{2}-\d{2} \d{2}:\d{2}/,
    );
    expect(root.textContent ?? "").not.toContain("2026-01-01T00:00:00Z");
    expect(root.querySelector('.ch-ui-vendor-badge[data-vendor-badge="glm"]')).not.toBeNull();

    // 五档：真下拉值均为剥除 [1M] 后的裸模型名，Opus 的 [1M] 默认勾选、其余不勾。
    expect((field("claudeOpusModel") as HTMLSelectElement).value).toBe("glm-opus");
    expect((field("claudeOpusModelName") as HTMLInputElement).value).toBe("Opus 显示名");
    expect((field("claudeSonnetModel") as HTMLSelectElement).value).toBe("glm-sonnet");
    expect((field("claudeHaikuModel") as HTMLSelectElement).value).toBe("glm-haiku");
    expect((field("claudeFableModel") as HTMLSelectElement).value).toBe("glm-fable");
    expect((field("claudeSmallFastModel") as HTMLSelectElement).value).toBe("glm-fast");
    expect((field("claudeOpusModel1m") as HTMLInputElement).checked).toBe(true);
    expect((field("claudeSonnetModel1m") as HTMLInputElement).checked).toBe(false);
    expect((field("claudeSmallFastModel1m") as HTMLInputElement).checked).toBe(false);
    expect((field("claudeAuthMode") as HTMLSelectElement).value).toBe("auth_token");
    // 下游默认/子代理候选 = 已映射模型
    expect((field("defaultModel") as HTMLSelectElement).value).toBe("glm-opus");
    expect((field("subagentModel") as HTMLSelectElement).value).toBe("glm-fast");

    // 改 Opus 为自定义模型（下拉选「手动输入」后切出文本框）、给 Sonnet 打开独立 [1M]。
    await setClaudeTierManual("claudeOpusModel", "custom-opus");
    await click(field("claudeSonnetModel1m"));
    await click(saveButton());

    const step1Idx = calls.findIndex((c) => c.method === "PUT" && c.url === "/_panel/api/v1/profiles/profile-1");
    const step2Idx = calls.findIndex(
      (c) => c.method === "PUT" && c.url === "/_panel/api/v1/profiles/profile-1/runtime-settings",
    );
    expect(step1Idx).toBeGreaterThanOrEqual(0);
    expect(step2Idx).toBeGreaterThan(step1Idx);

    const step1 = calls[step1Idx]!;
    expect(step1.body?.model).toBe("glm-opus");
    const providerOptions = step1.body?.providerOptions as Record<string, string>;
    expect(providerOptions.claudeOpusModel).toBe("custom-opus[1M]");
    expect(providerOptions.claudeSonnetModel).toBe("glm-sonnet[1M]");
    expect(providerOptions.claudeHaikuModel).toBe("glm-haiku");
    expect(providerOptions.claudeFableModel).toBe("glm-fable");
    expect(providerOptions.claudeSmallFastModel).toBe("glm-fast");
    expect(providerOptions.claudeOpusModelName).toBe("Opus 显示名");
    expect(providerOptions.claudeAuthMode).toBe("auth_token");
    // 无关 providerOptions 键原样保留
    expect(providerOptions["managed-by"]).toBe("api-pool:pool-1");
    expect(providerOptions.keepToken).toBe("keep");

    const step2 = calls[step2Idx]!;
    expect(step2.body?.enabledModels).toBeNull();
    expect(step2.body?.defaultModel).toBe("glm-opus");
    expect(step2.body?.defaultThinkingLevel).toBe("high");
    expect(step2.body?.subagentModel).toBe("glm-fast");
    expect(step2.body?.autoCompactEnabled).toBe(true);
    expect(step2.body?.autoCompactTriggerTokens).toBe(800000);
    expect(events).toEqual(["saved", "close"]);
  });

  it("Codex：codexModelProvider/codexWireApi + codexModelConfigs 与 enabledModels 双写；均空拦截", async () => {
    const calls: RecordedCall[] = [];
    const events: string[] = [];
    const scenario: Scenario = {
      profile: {
        id: "profile-1",
        agent: "codex",
        name: "Codex API 卡",
        providerOptions: {
          codexModelProvider: "custom-prov",
          codexWireApi: "responses",
          codexModelConfigs: JSON.stringify([
            { id: "gpt-a", name: "A", extra: "x" },
            { id: "gpt-b" },
          ]),
          keepToken: "keep",
        },
      },
      runtime: {
        runtimeSettings: {
          defaultModel: "gpt-a",
          defaultThinkingLevel: "",
          subagentModel: "",
          subagentThinkingLevel: "",
          autoCompactEnabled: false,
          autoCompactTriggerTokens: null,
          enabledModels: [
            { id: "gpt-a", label: "A" },
            { id: "gpt-b" },
          ],
        },
        capabilities: { ...BASE_CAPS, supportsSubagentModel: false },
        availableModels: ["gpt-a", "gpt-b", "gpt-c"],
      },
      poolEntry: {
        id: "pool-1",
        name: "Pool One",
        vendorId: "openai",
        models: ["gpt-a", "gpt-b", "gpt-c"],
        modelsStale: false,
      },
    };
    await renderDialog(scenario, calls, events, "codex");

    expect((field("codexModelProvider") as HTMLInputElement).value).toBe("custom-prov");
    expect((field("codexWireApi") as HTMLSelectElement).value).toBe("responses");
    // supportsSubagentModel === false 时隐藏段 4
    expect(dialog().querySelector('[data-section="subagent-model"]')).toBeNull();

    await setSelectValue(field("codexWireApi") as HTMLSelectElement, "chat");
    // 取消 gpt-b、勾选 gpt-c
    await click(dialog().querySelector<HTMLInputElement>('input[data-model-id="gpt-b"]')!);
    await click(dialog().querySelector<HTMLInputElement>('input[data-model-id="gpt-c"]')!);
    await click(saveButton());

    const step1 = puts(calls, "/profiles/profile-1")[0]!;
    expect(step1).toBeDefined();
    expect(step1.body?.model).toBe("gpt-a");
    const providerOptions = step1.body?.providerOptions as Record<string, string>;
    expect(providerOptions.codexModelProvider).toBe("custom-prov");
    expect(providerOptions.codexWireApi).toBe("chat");
    expect(providerOptions.keepToken).toBe("keep");
    // 已有同 id 配置保留附加字段
    expect(JSON.parse(providerOptions.codexModelConfigs ?? "[]")).toEqual([
      { id: "gpt-a", name: "A", extra: "x" },
      { id: "gpt-c" },
    ]);

    const step2 = puts(calls, "/runtime-settings")[0]!;
    expect(step2.body?.enabledModels).toEqual([
      { id: "gpt-a", label: "A" },
      { id: "gpt-c" },
    ]);
    expect(events).toEqual(["saved", "close"]);
  });

  it("Codex 校验：enabledModels 与 defaultModel 均空时拦截保存且不发请求", async () => {
    const calls: RecordedCall[] = [];
    const events: string[] = [];
    const scenario: Scenario = {
      profile: { id: "profile-1", agent: "codex", name: "Codex API 卡", providerOptions: {} },
      runtime: {
        runtimeSettings: { defaultModel: "", enabledModels: [] },
        capabilities: BASE_CAPS,
        availableModels: ["gpt-a"],
      },
      poolEntry: { id: "pool-1", name: "Pool One", vendorId: "openai", models: ["gpt-a"] },
    };
    await renderDialog(scenario, calls, events, "codex");
    await click(saveButton());
    const error = dialog().querySelector('[data-api-dialog-validation-error="1"]')!;
    expect(error).not.toBeNull();
    expect(error.textContent ?? "").toContain("至少启用一个模型");
    expect(puts(calls, "/profiles/profile-1")).toHaveLength(0);
    expect(puts(calls, "/runtime-settings")).toHaveLength(0);
    expect(events).toEqual([]);
  });

  it("Kimi：kimiProviderId/kimiProviderType + enabledModels 多选", async () => {
    const calls: RecordedCall[] = [];
    const events: string[] = [];
    const scenario: Scenario = {
      profile: {
        id: "profile-1",
        agent: "kimi",
        name: "Kimi API 卡",
        providerOptions: { kimiProviderId: "moonshot", kimiProviderType: "kimi", keepToken: "keep" },
      },
      runtime: {
        runtimeSettings: {
          defaultModel: "kimi-k2",
          enabledModels: [{ id: "kimi-k2" }],
        },
        capabilities: BASE_CAPS,
        availableModels: ["kimi-k2", "kimi-k3"],
      },
      poolEntry: {
        id: "pool-1",
        name: "Kimi Pool",
        vendorId: "custom",
        models: ["kimi-k2", "kimi-k3"],
      },
    };
    await renderDialog(scenario, calls, events, "kimi");

    expect((field("kimiProviderId") as HTMLInputElement).value).toBe("moonshot");
    expect((field("kimiProviderType") as HTMLSelectElement).value).toBe("kimi");

    await setSelectValue(field("kimiProviderType") as HTMLSelectElement, "anthropic");
    await click(dialog().querySelector<HTMLInputElement>('input[data-model-id="kimi-k3"]')!);
    await click(saveButton());

    const step1 = puts(calls, "/profiles/profile-1")[0]!;
    const providerOptions = step1.body?.providerOptions as Record<string, string>;
    expect(providerOptions.kimiProviderId).toBe("moonshot");
    expect(providerOptions.kimiProviderType).toBe("anthropic");
    expect(providerOptions.keepToken).toBe("keep");

    const step2 = puts(calls, "/runtime-settings")[0]!;
    expect(step2.body?.enabledModels).toEqual([{ id: "kimi-k2" }, { id: "kimi-k3" }]);
    expect(events).toEqual(["saved", "close"]);
  });

  it("刷新可用模型：POST refresh-models 更新列表并清除过期提示，已启用模型不清空、上游移除保留黄徽标", async () => {
    const calls: RecordedCall[] = [];
    const events: string[] = [];
    const scenario: Scenario = {
      profile: { id: "profile-1", agent: "grok", name: "Grok API 卡", providerOptions: {} },
      runtime: {
        runtimeSettings: {
          defaultModel: "m-a",
          enabledModels: [{ id: "m-a" }, { id: "removed-model" }],
        },
        capabilities: BASE_CAPS,
        availableModels: ["m-a", "m-b"],
      },
      poolEntry: {
        id: "pool-1",
        name: "Pool One",
        vendorId: "custom",
        models: ["m-a", "m-b"],
        modelsUpdatedAt: "2026-01-01T00:00:00Z",
        modelsStale: true,
      },
      refreshBody: {
        models: ["m-a", "m-c"],
        modelsUpdatedAt: "2026-02-02T00:00:00Z",
        modelsStale: false,
      },
    };
    await renderDialog(scenario, calls, events, "grok");

    // 初始过期提示在位
    const staleBefore = dialog().querySelector('[data-api-dialog-stale="1"]')!;
    expect(staleBefore).not.toBeNull();
    expect(staleBefore.textContent ?? "").toContain("模型列表可能过期，点刷新");

    await click(dialog().querySelector('[data-api-dialog-action="refresh-models"]')!);

    const refreshCall = calls.find((c) => c.method === "POST" && c.url.includes("/refresh-models"));
    expect(refreshCall?.url).toBe("/_panel/api/v1/api-pool/pool-1/refresh-models");
    expect(refreshCall?.credentials).toBe("same-origin");

    // 过期提示清除、更新时间刷新（本地时间格式，title 保留原始 ISO）
    expect(dialog().querySelector('[data-api-dialog-stale="1"]')).toBeNull();
    expect(dialog().querySelector('[title="2026-02-02T00:00:00Z"]')?.textContent ?? "").toMatch(
      /\d{4}-\d{2}-\d{2} \d{2}:\d{2}/,
    );
    expect(dialog().textContent ?? "").not.toContain("2026-02-02T00:00:00Z");
    expect(dialog().textContent ?? "").toContain("2 个模型");

    // 原已启用 m-a 仍勾选；上游移除的 removed-model 保留并带黄色警告徽标；新模型 m-c 出现
    const rowA = dialog().querySelector<HTMLElement>('[data-enabled-model="m-a"]')!;
    expect(rowA.querySelector<HTMLInputElement>("input[data-field='enabledModels']")!.checked).toBe(true);
    const rowRemoved = dialog().querySelector<HTMLElement>('[data-enabled-model="removed-model"]')!;
    expect(rowRemoved.querySelector<HTMLInputElement>("input[data-field='enabledModels']")!.checked).toBe(true);
    const vanished = rowRemoved.querySelector('[data-model-vanished="1"]')!;
    expect(vanished).not.toBeNull();
    expect(vanished.textContent ?? "").toBe("已从上游移除");
    expect(dialog().querySelector('[data-enabled-model="m-c"]')).not.toBeNull();
  });

  it("部分失败恢复：Step1 成功 Step2 500 保持打开，重试只重发 Step2", async () => {
    const calls: RecordedCall[] = [];
    const events: string[] = [];
    await renderDialog(claudeScenario({ runtimePutStatuses: [500, 200] }), calls, events, "claude");

    await click(saveButton());
    expect(dialog()).not.toBeNull();
    const partial = dialog().querySelector('[data-api-dialog-partial-error="1"]')!;
    expect(partial).not.toBeNull();
    expect(partial.getAttribute("role")).toBe("alert");
    expect(partial.textContent ?? "").toBe("部分已保存：账户与映射配置已写入，运行设置未写入，请重试");
    expect(puts(calls, "/profiles/profile-1")).toHaveLength(1);
    expect(puts(calls, "/runtime-settings")).toHaveLength(1);
    expect(events).toEqual([]);

    await click(saveButton());
    expect(puts(calls, "/profiles/profile-1")).toHaveLength(1);
    expect(puts(calls, "/runtime-settings")).toHaveLength(2);
    expect(events).toEqual(["saved", "close"]);
  });

  it("部分失败后修改 Step1 字段会重置 step1Completed，下次保存重发 Step1", async () => {
    const calls: RecordedCall[] = [];
    const events: string[] = [];
    await renderDialog(claudeScenario({ runtimePutStatuses: [500, 200] }), calls, events, "claude");

    await click(saveButton());
    expect(dialog().querySelector('[data-api-dialog-partial-error="1"]')).not.toBeNull();

    await setClaudeTierManual("claudeOpusModel", "changed-opus");
    await click(saveButton());

    expect(puts(calls, "/profiles/profile-1")).toHaveLength(2);
    expect(puts(calls, "/runtime-settings")).toHaveLength(2);
    const secondStep1 = puts(calls, "/profiles/profile-1")[1]!;
    const providerOptions = secondStep1.body?.providerOptions as Record<string, string>;
    expect(providerOptions.claudeOpusModel).toBe("changed-opus[1M]");
    expect(events).toEqual(["saved", "close"]);
  });

  it("ESC 关闭与遮罩点击关闭", async () => {
    const calls: RecordedCall[] = [];
    const events: string[] = [];
    await renderDialog(claudeScenario(), calls, events, "claude");

    // CodingHubModal 的 Esc 经弹窗内焦点元素冒泡处理（焦点在弹窗内时）关闭。
    await act(async () => {
      dialog().dispatchEvent(
        new page.window.KeyboardEvent("keydown", { key: "Escape", bubbles: true, cancelable: true }) as unknown as Event,
      );
    });
    expect(events).toEqual(["close"]);

    events.length = 0;
    const backdrop = dialog().parentElement!;
    // 外壳防「按住拖出」误关：须在遮罩上按下再松开点击才算遮罩点击。
    await act(async () => {
      backdrop.dispatchEvent(new page.window.MouseEvent("mousedown", { bubbles: true }) as unknown as Event);
      backdrop.dispatchEvent(new page.window.MouseEvent("click", { bubbles: true }) as unknown as Event);
    });
    await flush();
    expect(events).toEqual(["close"]);
  });

  it("可控 visualViewport 模拟键盘：遮罩收缩到键盘上方且聚焦输入框滚入可视区", async () => {
    const W = page.window;
    const origInnerHeight = W.innerHeight;
    const origVisualViewport = (W as unknown as Window).visualViewport;
    interface MockVisualViewport extends EventTarget {
      width: number;
      height: number;
      offsetTop: number;
      offsetLeft: number;
      pageTop: number;
      pageLeft: number;
      scale: number;
    }
    const MockEventTarget = (W as unknown as { EventTarget: typeof EventTarget }).EventTarget;
    const vv = new MockEventTarget() as MockVisualViewport;
    vv.width = 390;
    vv.height = 844;
    vv.offsetTop = 0;
    vv.offsetLeft = 0;
    vv.pageTop = 0;
    vv.pageLeft = 0;
    vv.scale = 1;
    Object.defineProperty(W, "innerHeight", { configurable: true, value: 844 });
    Object.defineProperty(W, "visualViewport", { configurable: true, value: vv });
    try {
      const calls: RecordedCall[] = [];
      const events: string[] = [];
      await renderDialog(claudeScenario(), calls, events, "claude");
      const dialogEl = dialog();
      const input = dialogEl.querySelector<HTMLInputElement>('[data-field="claudeOpusModelName"]')!;
      expect(input).not.toBeNull();
      const scrim = dialogEl.parentElement!;
      expect(scrim.getAttribute("data-keyboard-open")).toBeNull();
      expect(scrim.style.getPropertyValue("--ch-modal-viewport-h")).toBe("");

      // 弹窗容器在 420px 可视高度内，聚焦输入框初始落在 520px（被键盘遮挡）
      dialogEl.getBoundingClientRect = () =>
        ({ top: 12, bottom: 408, left: 12, right: 378, width: 366, height: 396, x: 12, y: 12, toJSON() {} }) as DOMRect;
      let scrolledIntoViewCount = 0;
      input.scrollIntoView = () => {
        scrolledIntoViewCount += 1;
      };
      input.getBoundingClientRect = () => {
        const top = 520 - dialogEl.scrollTop;
        return { top, bottom: top + 40, left: 24, right: 354, width: 330, height: 40, x: 24, y: top, toJSON() {} } as DOMRect;
      };

      await act(async () => {
        input.focus();
        input.dispatchEvent(new W.FocusEvent("focusin", { bubbles: true }) as unknown as Event);
      });

      // 键盘弹出：上游 viewport.ts 置上 data-keyboard 与 --app-height
      await act(async () => {
        W.document.documentElement.setAttribute("data-keyboard", "");
        W.document.documentElement.style.setProperty("--app-height", "420px");
        await new Promise((r) => setTimeout(r, 0));
      });
      await flush();

      expect(scrim.getAttribute("data-keyboard-open")).toBe("1");
      expect(scrolledIntoViewCount).toBeGreaterThan(0);
      const rectAfter = input.getBoundingClientRect();
      expect(rectAfter.bottom).toBeLessThanOrEqual(408);
      expect(rectAfter.top).toBeGreaterThanOrEqual(12);
    } finally {
      Object.defineProperty(W, "innerHeight", { configurable: true, value: origInnerHeight });
      Object.defineProperty(W, "visualViewport", { configurable: true, value: origVisualViewport });
    }
  });

  it("源码静态断言：tsx 零内联样式属性、css 零硬编码色值", () => {
    const tsx = readFileSync(join(import.meta.dir, "ApiEntrySettingsDialog.tsx"), "utf8");
    expect(tsx, "tsx 不得内联样式属性").not.toMatch(/\bstyle\s*=/);
    const css = readFileSync(join(import.meta.dir, "ApiEntrySettingsDialog.css"), "utf8");
    expect(css).not.toMatch(/#[0-9a-fA-F]{3,8}\b/);
    expect(css).not.toMatch(/\brgba?\s*\(/);
  });

  it("R1 #2：弹窗初次打开（API 池已刷新移除映射模型）即展示黄标，无需弹窗内再次刷新", async () => {
    const calls: RecordedCall[] = [];
    const events: string[] = [];
    await renderDialog(
      {
        profile: {
          id: "profile-1",
          agent: "claude",
          name: "GLM Claude",
          model: "glm-5.3",
          providerOptions: {
            claudeOpusModel: "glm-opus[1M]",
            claudeSonnetModel: "glm-5.3",
            claudeAuthMode: "auth_token",
          },
        },
        runtime: {
          runtimeSettings: {
            defaultModel: "glm-5.3",
            defaultThinkingLevel: "high",
          },
          capabilities: {
            supportsThinking: true,
            thinkingLevels: ["low", "medium", "high"],
          },
          availableModels: ["glm-5.3"],
        },
        poolEntry: {
          id: "pool-1",
          name: "GLM Pool",
          vendorId: "glm",
          models: ["glm-5.3"],
          modelsUpdatedAt: "2026-12-12T05:17:12.396Z",
          modelsStale: false,
        },
      },
      calls,
      events,
      "claude",
    );

    const vanished = dialog().querySelectorAll('[data-model-vanished="1"]');
    expect(vanished.length).toBeGreaterThan(0);
    expect((field("claudeOpusModel") as HTMLSelectElement).value).toBe("glm-opus");
  });

  it("R1 #3：旧 Codex 卡（codexModelConfigs 两项 + enabledModels=null）直接保存保留两项目录，缺失项保留并标黄", async () => {
    const calls: RecordedCall[] = [];
    const events: string[] = [];
    await renderDialog(
      {
        profile: {
          id: "profile-1",
          agent: "codex",
          name: "Legacy Codex",
          model: "primary-model",
          providerOptions: {
            codexModelProvider: "legacy_prov",
            codexWireApi: "responses",
            codexModelConfigs: JSON.stringify([
              { id: "primary-model", name: "Primary" },
              { id: "secondary-model", name: "Secondary" },
            ]),
          },
        },
        runtime: {
          runtimeSettings: {
            defaultModel: "primary-model",
            enabledModels: null,
          },
          capabilities: { supportsThinking: true, thinkingLevels: ["medium", "high"] },
          availableModels: ["primary-model"],
        },
        poolEntry: {
          id: "pool-1",
          name: "Codex Pool",
          vendorId: "custom",
          models: ["primary-model"],
          modelsUpdatedAt: "2026-12-12T05:17:12.396Z",
          modelsStale: false,
        },
      },
      calls,
      events,
      "codex",
    );

    const primaryBox = dialog().querySelector(
      'input[data-field="enabledModels"][data-model-id="primary-model"]',
    ) as HTMLInputElement;
    const secondaryBox = dialog().querySelector(
      'input[data-field="enabledModels"][data-model-id="secondary-model"]',
    ) as HTMLInputElement;
    expect(primaryBox?.checked).toBe(true);
    expect(secondaryBox?.checked).toBe(true);
    const secondaryRow = dialog().querySelector('[data-enabled-model="secondary-model"]');
    expect(secondaryRow?.querySelector('[data-model-vanished="1"]')).not.toBeNull();

    await click(saveButton());
    const step1 = puts(calls, "/profiles/profile-1")[0]!;
    const providerOptions = step1.body?.providerOptions as Record<string, string>;
    const savedCatalog = JSON.parse(providerOptions.codexModelConfigs ?? "[]") as Array<{ id: string }>;
    expect(savedCatalog.map((m) => m.id)).toEqual(["primary-model", "secondary-model"]);
  });

  it("R2：池刷新返回空列表（models=[] 且有 modelsUpdatedAt）后打开 Claude 弹窗，可用候选为空、Opus 行标黄、展示「上游未返回任何模型」、保存不删除映射", async () => {
    const calls: RecordedCall[] = [];
    const events: string[] = [];
    await renderDialog(
      {
        profile: {
          id: "profile-1",
          agent: "claude",
          name: "GLM Claude",
          model: "glm-opus[1M]",
          providerOptions: {
            claudeOpusModel: "glm-opus[1M]",
            claudeSonnetModel: "glm-sonnet",
            claudeAuthMode: "auth_token",
          },
        },
        runtime: {
          runtimeSettings: {
            defaultModel: "glm-opus[1M]",
            defaultThinkingLevel: "high",
          },
          capabilities: {
            supportsThinking: true,
            thinkingLevels: ["low", "medium", "high"],
          },
          // 模拟运行设置里仍残留旧模型列表
          availableModels: ["glm-opus", "glm-sonnet"],
        },
        poolEntry: {
          id: "pool-1",
          name: "GLM Pool",
          vendorId: "glm",
          models: [],
          modelsUpdatedAt: "2026-12-12T05:50:00Z",
          modelsStale: false,
        },
      },
      calls,
      events,
      "claude",
    );

    // 不再有 datalist；真下拉的可用候选必须为空，不得回落到 runtime 的旧模型（仅保留已消失的当前值选项）
    expect(dialog().querySelector("datalist")).toBeNull();
    const opusSelect = field("claudeOpusModel") as HTMLSelectElement;
    expect([...opusSelect.querySelectorAll("option")].map((option) => option.value)).not.toContain("glm-sonnet");
    expect(opusSelect.value).toBe("glm-opus");
    // 可用模型段明确提示「上游未返回任何模型」
    expect(dialog().textContent ?? "").toContain("上游未返回任何模型");
    // Opus 行标黄且保留原映射值
    const opusRow = field("claudeOpusModel")?.closest(".ch-api-entry-dialog-tier-row");
    expect(opusRow?.querySelector('[data-model-vanished="1"]')).not.toBeNull();
    expect((field("claudeOpusModel") as HTMLSelectElement).value).toBe("glm-opus");

    // 直接保存不得删除既有映射
    await click(saveButton());
    const step1 = puts(calls, "/profiles/profile-1")[0]!;
    const providerOptions = step1.body?.providerOptions as Record<string, string>;
    expect(providerOptions.claudeOpusModel).toBe("glm-opus[1M]");
    expect(providerOptions.claudeSonnetModel).toBe("glm-sonnet");
  });

  it("S3：Claude 分档为真下拉——列出全部可用模型（不止当前值）+「手动输入」切出输入框，[1M] 不判缺失且保存保留，刷新显示「已获取 N 个模型」", async () => {
    const calls: RecordedCall[] = [];
    const events: string[] = [];
    await renderDialog(
      claudeScenario({
        refreshBody: {
          models: ["glm-opus", "glm-sonnet", "glm-haiku"],
          modelsUpdatedAt: "2026-02-02T00:00:00Z",
          modelsStale: false,
        },
      }),
      calls,
      events,
      "claude",
    );

    expect(dialog().querySelector("datalist")).toBeNull();
    const opusSelect = field("claudeOpusModel") as HTMLSelectElement;
    const optionValues = [...opusSelect.querySelectorAll("option")].map((option) => option.value);
    for (const model of ["glm-opus", "glm-sonnet", "glm-haiku", "glm-fable", "glm-fast"]) {
      expect(optionValues).toContain(model);
    }
    expect([...opusSelect.querySelectorAll("option")].some((option) => option.textContent === "手动输入")).toBe(true);
    expect(opusSelect.value).toBe("glm-opus");
    // 已存值带 [1M] 后缀：去掉后缀后在可用列表内，不判缺失、不标黄
    const opusRowBefore = opusSelect.closest(".ch-api-entry-dialog-tier-row");
    expect(opusRowBefore?.querySelector('[data-model-vanished="1"]')).toBeNull();

    await click(dialog().querySelector('[data-api-dialog-action="refresh-models"]')!);
    const fetched = dialog().querySelector('[data-api-dialog-refresh-success="1"]')!;
    expect(fetched).not.toBeNull();
    expect(fetched.textContent ?? "").toBe("已获取 3 个模型");

    // 手动输入切出文本框，输入带 [1M] 的自定义名：裸名入库、勾选的 [1M] 后缀保存时原样拼回
    await setClaudeTierManual("claudeOpusModel", "my-custom[1M]");
    expect((field("claudeOpusModel") as HTMLInputElement).value).toBe("my-custom");
    expect((field("claudeOpusModel1m") as HTMLInputElement).checked).toBe(true);
    await click(saveButton());
    const providerOptions = puts(calls, "/profiles/profile-1")[0]!.body?.providerOptions as Record<string, string>;
    expect(providerOptions.claudeOpusModel).toBe("my-custom[1M]");
    expect(events).toEqual(["saved", "close"]);
  });

  it("S3：逐模型思考等级跟随所选模型（DeepSeek 只出 low/high/max），换模型后不支持标黄且不静默改写", async () => {
    const calls: RecordedCall[] = [];
    const events: string[] = [];
    await renderDialog(
      {
        profile: {
          id: "profile-1",
          agent: "claude",
          name: "DeepSeek Claude",
          providerOptions: {
            claudeOpusModel: "deepseek-x",
            claudeSonnetModel: "glm-opus",
            claudeHaikuModel: "plain-x",
            claudeFableModel: "glm-fable",
            claudeSmallFastModel: "glm-fast",
            claudeAuthMode: "auth_token",
          },
        },
        runtime: {
          runtimeSettings: {
            defaultModel: "deepseek-x",
            defaultThinkingLevel: "high",
            subagentModel: "glm-fast",
            subagentThinkingLevel: "low",
            enabledModels: null,
          },
          capabilities: BASE_CAPS,
          // 受管卡 runtimeSettings.availableModels 的逐模型 reasoningLevels（plain-x 用 snake 形态）
          availableModels: [
            { id: "deepseek-x", reasoningLevels: ["low", "high", "max"] },
            { id: "glm-opus", reasoningLevels: ["low", "medium", "high", "xhigh", "max"] },
            { id: "plain-x", reasoning_levels: ["low", "high"] },
          ],
        },
        poolEntry: {
          id: "pool-1",
          name: "DS Pool",
          vendorId: "deepseek",
          models: ["deepseek-x", "glm-opus", "plain-x", "glm-fable", "glm-fast"],
          modelsUpdatedAt: "2026-01-01T00:00:00Z",
          modelsStale: false,
        },
      },
      calls,
      events,
      "claude",
    );

    expect(selectOptionValues("defaultThinkingLevel")).toEqual(["", "low", "high", "max"]);
    expect(dialog().querySelector('[data-thinking-generic="1"]')).toBeNull();

    await setSelectValue(field("defaultThinkingLevel") as HTMLSelectElement, "max");
    expect(dialog().querySelector('[data-thinking-unsupported="1"]')).toBeNull();

    // 换到仅支持 low/high 的模型：max 不被支持 → 标黄提示，选中值不被静默改写/清空
    await setSelectValue(field("defaultModel") as HTMLSelectElement, "plain-x");
    const unsupported = dialog().querySelector('[data-thinking-unsupported="1"]')!;
    expect(unsupported).not.toBeNull();
    expect(unsupported.textContent ?? "").toContain("当前思考等级不被所选模型支持");
    expect((field("defaultThinkingLevel") as HTMLSelectElement).value).toBe("max");

    await click(saveButton());
    const step2 = puts(calls, "/runtime-settings")[0]!;
    expect(step2.body?.defaultModel).toBe("plain-x");
    expect(step2.body?.defaultThinkingLevel).toBe("max");
  });

  it("S3：无 modelDetails 时按通用档位列出并注明「供应商未提供，按通用档位列出」（Claude 含 max/xhigh）", async () => {
    const calls: RecordedCall[] = [];
    const events: string[] = [];
    await renderDialog(claudeScenario(), calls, events, "claude");

    const generic = dialog().querySelector('[data-thinking-generic="1"]')!;
    expect(generic).not.toBeNull();
    expect(generic.textContent ?? "").toBe("供应商未提供，按通用档位列出");
    expect(selectOptionValues("defaultThinkingLevel")).toEqual(["", "low", "medium", "high", "xhigh", "max"]);
    const subGeneric = dialog().querySelector('[data-subagent-thinking-generic="1"]')!;
    expect(subGeneric).not.toBeNull();
    expect(subGeneric.textContent ?? "").toBe("供应商未提供，按通用档位列出");
  });

  it("S3：Codex 仅列模型明确支持的等级，不列 none/minimal/ultra/persistent（除非模型显式支持 ultra）", async () => {
    const calls: RecordedCall[] = [];
    const events: string[] = [];
    await renderDialog(
      {
        profile: {
          id: "profile-1",
          agent: "codex",
          name: "Codex Pool Card",
          providerOptions: {
            codexModelProvider: "custom",
            codexWireApi: "responses",
            codexModelConfigs: JSON.stringify([{ id: "gpt-a" }, { id: "gpt-b" }]),
          },
        },
        runtime: {
          runtimeSettings: {
            defaultModel: "gpt-a",
            defaultThinkingLevel: "high",
            enabledModels: [{ id: "gpt-a" }, { id: "gpt-b" }],
          },
          capabilities: { ...BASE_CAPS, supportsSubagentModel: false },
          availableModels: ["gpt-a", "gpt-b"],
        },
        poolEntry: {
          id: "pool-1",
          name: "Codex Pool",
          vendorId: "openai",
          models: ["gpt-a", "gpt-b"],
          modelsUpdatedAt: "2026-01-01T00:00:00Z",
          modelsStale: false,
          modelDetails: [
            { id: "gpt-a", reasoningLevels: ["low", "medium", "high"] },
            { id: "gpt-b", reasoningLevels: ["low", "high", "xhigh", "ultra"] },
          ],
        },
      },
      calls,
      events,
      "codex",
    );

    const aLevels = selectOptionValues("defaultThinkingLevel");
    expect(aLevels).toEqual(["", "low", "medium", "high"]);
    for (const banned of ["none", "minimal", "ultra", "persistent"]) {
      expect(aLevels).not.toContain(banned);
    }

    await setSelectValue(field("defaultModel") as HTMLSelectElement, "gpt-b");
    const bLevels = selectOptionValues("defaultThinkingLevel");
    expect(bLevels).toEqual(["", "low", "high", "xhigh", "ultra"]);
    for (const banned of ["none", "minimal", "persistent"]) {
      expect(bLevels).not.toContain(banned);
    }

    await click(saveButton());
    const step2 = puts(calls, "/runtime-settings")[0]!;
    expect(step2.body?.defaultModel).toBe("gpt-b");
    expect(step2.body?.defaultThinkingLevel).toBe("high");
  });

  it("S3：Subagent 思考等级同理跟随 subagentModel 过滤，不支持标黄且不静默改", async () => {
    const calls: RecordedCall[] = [];
    const events: string[] = [];
    await renderDialog(
      {
        profile: {
          id: "profile-1",
          agent: "claude",
          name: "Sub Claude",
          providerOptions: {
            claudeOpusModel: "glm-opus",
            claudeSonnetModel: "plain-x",
            claudeAuthMode: "auth_token",
          },
        },
        runtime: {
          runtimeSettings: {
            defaultModel: "glm-opus",
            defaultThinkingLevel: "high",
            subagentModel: "plain-x",
            subagentThinkingLevel: "max",
            enabledModels: null,
          },
          capabilities: BASE_CAPS,
          availableModels: ["glm-opus", "plain-x"],
        },
        poolEntry: {
          id: "pool-1",
          name: "Sub Pool",
          vendorId: "custom",
          models: ["glm-opus", "plain-x"],
          modelsUpdatedAt: "2026-01-01T00:00:00Z",
          modelsStale: false,
          modelDetails: [
            { id: "glm-opus", reasoningLevels: ["low", "medium", "high", "xhigh", "max"] },
            { id: "plain-x", reasoningLevels: ["low", "high"] },
          ],
        },
      },
      calls,
      events,
      "claude",
    );

    expect(selectOptionValues("defaultThinkingLevel")).toEqual(["", "low", "medium", "high", "xhigh", "max"]);
    // 当前 subagent 等级 max 不在 plain-x 支持内：以当前值选项保留显示，并标黄
    const subUnsupported = dialog().querySelector('[data-subagent-thinking-unsupported="1"]')!;
    expect(subUnsupported).not.toBeNull();
    expect(subUnsupported.textContent ?? "").toContain("当前思考等级不被所选模型支持");
    expect((field("subagentThinkingLevel") as HTMLSelectElement).value).toBe("max");
    expect(dialog().querySelector('[data-subagent-thinking-generic="1"]')).toBeNull();

    await click(saveButton());
    const step2 = puts(calls, "/runtime-settings")[0]!;
    expect(step2.body?.subagentModel).toBe("plain-x");
    expect(step2.body?.subagentThinkingLevel).toBe("max");
  });

  it("S3：Claude 选 max 时显示「该会话会固定在 max，不能用 /effort 调低」（默认与 subagent 各自）", async () => {
    const calls: RecordedCall[] = [];
    const events: string[] = [];
    const scenario = claudeScenario();
    scenario.runtime = {
      ...(scenario.runtime as Record<string, unknown>),
      runtimeSettings: {
        defaultModel: "glm-opus",
        defaultThinkingLevel: "max",
        subagentModel: "glm-fast",
        subagentThinkingLevel: "max",
        autoCompactEnabled: true,
        autoCompactTriggerTokens: 800000,
        enabledModels: null,
      },
    };
    await renderDialog(scenario, calls, events, "claude");

    const defaultNote = dialog().querySelector('[data-claude-max-note="1"]')!;
    expect(defaultNote).not.toBeNull();
    expect(defaultNote.textContent ?? "").toBe("该会话会固定在 max，不能用 /effort 调低");
    const subNote = dialog().querySelector('[data-claude-max-note="subagent"]')!;
    expect(subNote).not.toBeNull();
    expect(subNote.textContent ?? "").toBe("该会话会固定在 max，不能用 /effort 调低");
  });

  it("C599 #7：Claude 五档全空（跟随默认）时默认/subagent 候选为全部可用模型，带 [1M] 的可用模型不标黄", async () => {
    const calls: RecordedCall[] = [];
    const events: string[] = [];
    await renderDialog(
      {
        profile: {
          id: "profile-1",
          agent: "claude",
          name: "Claude API 卡",
          providerOptions: { claudeAuthMode: "auth_token" },
        },
        runtime: {
          runtimeSettings: {
            defaultModel: "glm-5.4[1M]",
            defaultThinkingLevel: "high",
            subagentModel: "glm-5.3-flash[1M]",
            subagentThinkingLevel: "low",
            enabledModels: null,
          },
          capabilities: BASE_CAPS,
          availableModels: ["glm-5.4", "glm-5.3-flash", "other-model"],
        },
        poolEntry: {
          id: "pool-1",
          name: "Pool One",
          vendorId: "glm",
          models: ["glm-5.4", "glm-5.3-flash", "other-model"],
          modelsUpdatedAt: "2026-01-01T00:00:00Z",
          modelsStale: false,
        },
      },
      calls,
      events,
      "claude",
    );

    // 五档全空：均为「跟随默认」。
    for (const key of [
      "claudeOpusModel",
      "claudeSonnetModel",
      "claudeHaikuModel",
      "claudeFableModel",
      "claudeSmallFastModel",
    ]) {
      expect((field(key) as HTMLSelectElement).value).toBe("");
    }
    // 默认模型下拉包含全部可用模型，且 glm-5.4[1M]（去 [1M] 后等于 glm-5.4）不标黄。
    expect((field("defaultModel") as HTMLSelectElement).value).toBe("glm-5.4[1M]");
    for (const model of ["glm-5.4", "glm-5.3-flash", "other-model"]) {
      expect(selectOptionValues("defaultModel")).toContain(model);
      expect(selectOptionValues("subagentModel")).toContain(model);
    }
    expect(dialog().querySelector('[data-model-not-enabled="1"]')).toBeNull();
    expect(dialog().querySelector('[data-subagent-not-enabled="1"]')).toBeNull();
  });

  it("C599 #7：Claude 五档全空但默认/subagent 模型不在可用列表时才标黄", async () => {
    const calls: RecordedCall[] = [];
    const events: string[] = [];
    await renderDialog(
      {
        profile: {
          id: "profile-1",
          agent: "claude",
          name: "Claude API 卡",
          providerOptions: { claudeAuthMode: "auth_token" },
        },
        runtime: {
          runtimeSettings: {
            defaultModel: "non-existent[1M]",
            defaultThinkingLevel: "high",
            subagentModel: "also-missing[1M]",
            subagentThinkingLevel: "low",
            enabledModels: null,
          },
          capabilities: BASE_CAPS,
          availableModels: ["glm-5.4"],
        },
        poolEntry: {
          id: "pool-1",
          name: "Pool One",
          vendorId: "glm",
          models: ["glm-5.4"],
          modelsUpdatedAt: "2026-01-01T00:00:00Z",
          modelsStale: false,
        },
      },
      calls,
      events,
      "claude",
    );

    expect(selectOptionValues("defaultModel")).toContain("glm-5.4");
    const defaultWarning = dialog().querySelector('[data-model-not-enabled="1"]')!;
    expect(defaultWarning).not.toBeNull();
    expect(defaultWarning.textContent ?? "").toContain("该模型不在已启用列表中");
    const subagentWarning = dialog().querySelector('[data-subagent-not-enabled="1"]')!;
    expect(subagentWarning).not.toBeNull();
    expect(subagentWarning.textContent ?? "").toContain("该模型不在已启用列表中");
  });

  it("C599 #7：Claude 至少一档已映射时仍以已映射模型为候选（可用但未映射的默认模型标黄）", async () => {
    const calls: RecordedCall[] = [];
    const events: string[] = [];
    await renderDialog(
      {
        profile: {
          id: "profile-1",
          agent: "claude",
          name: "Claude API 卡",
          providerOptions: {
            claudeOpusModel: "glm-5.4",
            claudeAuthMode: "auth_token",
          },
        },
        runtime: {
          runtimeSettings: {
            defaultModel: "other-model[1M]",
            defaultThinkingLevel: "high",
            subagentModel: "glm-5.4[1M]",
            subagentThinkingLevel: "low",
            enabledModels: null,
          },
          capabilities: BASE_CAPS,
          availableModels: ["glm-5.4", "other-model"],
        },
        poolEntry: {
          id: "pool-1",
          name: "Pool One",
          vendorId: "glm",
          models: ["glm-5.4", "other-model"],
          modelsUpdatedAt: "2026-01-01T00:00:00Z",
          modelsStale: false,
        },
      },
      calls,
      events,
      "claude",
    );

    // 候选只含已映射的 glm-5.4（去 [1M] 比较：subagent glm-5.4[1M] 不标黄）。
    expect(selectOptionValues("defaultModel")).toContain("glm-5.4");
    expect(selectOptionValues("defaultModel")).not.toContain("other-model");
    expect(dialog().querySelector('[data-model-not-enabled="1"]')).not.toBeNull();
    expect(dialog().querySelector('[data-subagent-not-enabled="1"]')).toBeNull();
  });
});
