import { afterEach, beforeEach, describe, expect, it } from "bun:test";
import { readFileSync } from "node:fs";
import { act, createElement } from "react";

import { openPage, reactProps, type Page } from "../../../lib/page.fixture.ts";
import { SettingsProvider } from "../../../lib/settings.ts";
import { CodingHubApiPoolPage } from "./CodingHubApiPoolPage.tsx";
import {
  localizedVendorLabel,
  normalizeApiPoolEntry,
  normalizeVendorPreset,
  parseUserVendor,
  type ApiPoolEntry,
} from "./api.ts";
import { VENDOR_PRESETS } from "./vendorRegistry.ts";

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

function makeEntry(overrides: Partial<ApiPoolEntry> & { id: string }): ApiPoolEntry {
  return {
    name: overrides.id,
    vendorId: "glm",
    endpointId: "coding-cn",
    provider: "glm",
    baseUrl: "https://open.bigmodel.cn/api/anthropic",
    customUrls: null,
    keyMasked: "sk-****0000",
    models: [],
    createdAt: "2026-01-01T00:00:00.000Z",
    updatedAt: "2026-01-01T00:00:00.000Z",
    boundAgents: [],
    ...overrides,
  };
}

describe("CodingHubApiPoolPage", () => {
  const descriptors = new Map<string, PropertyDescriptor | undefined>();
  let page: Page;
  let calls: RecordedCall[];
  let entriesState: ApiPoolEntry[];
  let openedPanes: string[];
  let vendorPresetsShould404: boolean;
  let vendorPresetsGetShouldFail: boolean;
  let vendorPresetsPayload: unknown;
  let createShould409: boolean;
  let saveShouldFail: boolean;
  let saveShouldThrow: boolean;
  let userVendorsState: Array<{
    id: string;
    label: string;
    anthropicUrl?: string;
    openaiUrl?: string;
    inUse?: number;
  }>;

  // 后端真实响应形态（vendors.rs/api_pool.rs 核准）：GET {vendors:[...]} 且每项
  // variants 数组首项 id 为 "default"（用户供应商），合并序为内置 + 用户 + custom 最后。
  const customPresetView = {
    id: "custom",
    label: "自定义兼容端点",
    shortLabel: "自定义",
    description: "",
    apiKeyPlaceholder: "",
    pinned: false,
    userDefined: false,
    inUse: 0,
    variants: [
      {
        id: "manual",
        label: "手动配置",
        claude: { baseUrl: "", defaultModel: "" },
        codex: { baseUrl: "", defaultModel: "", providerId: "custom" },
        pi: { baseUrl: "", defaultModel: "", providerId: "custom" },
        generic: { baseUrl: "", defaultModel: "" },
      },
    ],
  };
  const glmPresetView = {
    id: "glm",
    label: "智谱 GLM",
    shortLabel: "智谱 GLM",
    description: "",
    apiKeyPlaceholder: "",
    pinned: true,
    userDefined: false,
    inUse: 0,
    variants: [
      {
        id: "coding-cn",
        label: "Coding Plan 国内",
        claude: { baseUrl: "https://open.bigmodel.cn/api/anthropic", defaultModel: "glm-5.4" },
      },
    ],
  };
  const userVendorBackendView = (v: {
    id: string;
    label: string;
    anthropicUrl?: string;
    openaiUrl?: string;
    inUse?: number;
  }) => ({
    id: v.id,
    label: v.label,
    shortLabel: v.label,
    description: "",
    apiKeyPlaceholder: "",
    pinned: false,
    userDefined: true,
    inUse: v.inUse ?? 0,
    variants: [
      {
        id: "default",
        label: v.label,
        ...(v.anthropicUrl ? { claude: { baseUrl: v.anthropicUrl, defaultModel: "" } } : {}),
        ...(v.openaiUrl
          ? {
              codex: { baseUrl: v.openaiUrl, defaultModel: "", providerId: v.id, codexWireApi: "responses" },
              pi: { baseUrl: v.openaiUrl, defaultModel: "", providerId: v.id },
              generic: { baseUrl: v.openaiUrl, defaultModel: "" },
            }
          : {}),
      },
    ],
  });

  const mockFetch = (async (input: string | URL | Request, init?: RequestInit) => {
    const url = typeof input === "string" ? input : input instanceof URL ? input.href : input.url;
    const method = init?.method ?? "GET";
    const body = init?.body ? (JSON.parse(String(init.body)) as Record<string, unknown>) : null;
    calls.push({ url, method, body });

    if (method === "GET" && url === "/_panel/api/v1/api-pool") {
      return jsonResponse({ entries: entriesState });
    }
    if (method === "GET" && url === "/_panel/api/v1/system/vendor-presets") {
      if (vendorPresetsGetShouldFail) return jsonResponse({ error: "boom" }, 500);
      const payloadRecord =
        vendorPresetsPayload && typeof vendorPresetsPayload === "object"
          ? (vendorPresetsPayload as { presets?: unknown; vendors?: unknown })
          : {};
      const payloadList = Array.isArray(payloadRecord.presets)
        ? (payloadRecord.presets as Array<Record<string, unknown>>)
        : Array.isArray(payloadRecord.vendors)
          ? (payloadRecord.vendors as Array<Record<string, unknown>>)
          : null;
      if (payloadList) {
        // 合并序同后端 load_merged_vendor_presets：内置（非 custom）+ 用户 + custom 最后。
        const nonCustom = payloadList.filter((p) => p.id !== "custom");
        const custom = payloadList.find((p) => p.id === "custom");
        const merged = [
          ...nonCustom,
          ...userVendorsState.map(userVendorBackendView),
          ...(custom ? [custom] : []),
        ];
        if (merged.length === 0) return jsonResponse({ error: "not found" }, 404);
        return jsonResponse({ vendors: merged });
      }
      if (vendorPresetsShould404 && userVendorsState.length === 0) {
        return jsonResponse({ error: "not found" }, 404);
      }
      if (userVendorsState.length === 0) return jsonResponse({ error: "not found" }, 404);
      return jsonResponse({
        vendors: [glmPresetView, ...userVendorsState.map(userVendorBackendView), customPresetView],
      });
    }
    if (method === "POST" && url === "/_panel/api/v1/system/vendor-presets") {
      const label = String(body?.label ?? "");
      const dup = userVendorsState.find((v) => v.label.toLowerCase() === label.trim().toLowerCase());
      if (dup) {
        return jsonResponse({ error: "duplicate", existingId: dup.id, existingLabel: dup.label }, 409);
      }
      const created = {
        id: `user-${(0xabcd0000 + userVendorsState.length).toString(16).padStart(8, "0")}`,
        label,
        ...(typeof body?.anthropicUrl === "string" && body.anthropicUrl !== "" ? { anthropicUrl: body.anthropicUrl } : {}),
        ...(typeof body?.openaiUrl === "string" && body.openaiUrl !== "" ? { openaiUrl: body.openaiUrl } : {}),
        inUse: 0,
      };
      userVendorsState = [...userVendorsState, created];
      // 后端真实 201 视图：variants[0].id 为 "default"（非前端自造 "manual"）。
      return jsonResponse(userVendorBackendView(created), 201);
    }
    const vendorById = url.match(/^\/_panel\/api\/v1\/system\/vendor-presets\/([^/]+)$/);
    if (vendorById && method === "PUT") {
      const id = decodeURIComponent(vendorById[1]!);
      const target = userVendorsState.find((v) => v.id === id);
      if (!target) return jsonResponse({ error: "not found" }, 404);
      if (typeof body?.label === "string") {
        const dup = userVendorsState.find(
          (v) => v.id !== id && v.label.toLowerCase() === String(body.label).trim().toLowerCase(),
        );
        if (dup) return jsonResponse({ error: "duplicate", existingId: dup.id, existingLabel: dup.label }, 409);
      }
      const updated = {
        ...target,
        ...(typeof body?.label === "string" ? { label: body.label } : {}),
        ...(typeof body?.anthropicUrl === "string"
          ? { anthropicUrl: body.anthropicUrl === "" ? undefined : body.anthropicUrl }
          : {}),
        ...(typeof body?.openaiUrl === "string"
          ? { openaiUrl: body.openaiUrl === "" ? undefined : body.openaiUrl }
          : {}),
      };
      userVendorsState = userVendorsState.map((v) => (v.id === id ? updated : v));
      return jsonResponse(userVendorBackendView(updated));
    }
    if (vendorById && method === "DELETE") {
      const id = decodeURIComponent(vendorById[1]!);
      const target = userVendorsState.find((v) => v.id === id);
      if (!target) return jsonResponse({ error: "not found" }, 404);
      if ((target.inUse ?? 0) > 0) {
        return jsonResponse({ error: "in use", inUse: target.inUse }, 409);
      }
      userVendorsState = userVendorsState.filter((v) => v.id !== id);
      // 后端真实删除成功为 204 无正文。
      return new Response(null, { status: 204 });
    }
    if (method === "POST" && url === "/_panel/api/v1/api-pool/fetch-models") {
      return jsonResponse({ ok: true, models: ["glm-5.4", "glm-5.3-flash", "deepseek-v4.1-flash", "kimi-for-coding"] });
    }
    if (method === "POST" && url === "/_panel/api/v1/api-pool/import-existing") {
      if (body?.dryRun === true) {
        return jsonResponse({
          ok: true,
          entries: [
            { name: "Imported Alpha", provider: "glm", baseUrl: "https://imported.example", models: ["m1"] },
          ],
        });
      }
      entriesState = [
        ...entriesState,
        makeEntry({
          id: "imported-1",
          name: "Imported Alpha",
          vendorId: "glm",
          provider: "glm",
          baseUrl: "https://imported.example",
          keyMasked: "sk-****9999",
          models: ["m1"],
          createdAt: "2026-03-01T00:00:00.000Z",
        }),
      ];
      return jsonResponse({ ok: true, imported: 1 });
    }
    if (method === "POST" && url === "/_panel/api/v1/api-pool") {
      if (saveShouldThrow) throw new Error("network down pool-save");
      if (saveShouldFail) return jsonResponse({ ok: false, error: "pool save boom" }, 500);
      if (createShould409) {
        return jsonResponse(
          { error: "duplicate configuration", existingId: "existing-1", existingName: "Existing Entry" },
          409,
        );
      }
      const created = makeEntry({
        id: "created-1",
        name: String(body?.name ?? "created"),
        vendorId: String(body?.vendorId ?? "glm"),
        endpointId: String(body?.endpointId ?? ""),
        provider: String(body?.provider ?? ""),
        baseUrl: String(body?.baseUrl ?? ""),
        keyMasked: "sk-****created",
        models: Array.isArray(body?.models) ? (body.models as string[]) : [],
        createdAt: "2026-04-01T00:00:00.000Z",
      });
      entriesState = [...entriesState, created];
      return jsonResponse({ ok: true, entry: created });
    }
    const refreshMatch = url.match(/^\/_panel\/api\/v1\/api-pool\/([^/]+)\/refresh-models$/);
    if (refreshMatch && method === "POST") {
      const refreshId = decodeURIComponent(refreshMatch[1]!);
      if (refreshId === "refresh-fail") {
        return jsonResponse({ ok: false, error: "boom refresh" }, 502);
      }
      const refreshedModels = ["glm-5.4", "glm-5.3-flash", "glm-5.2"];
      return jsonResponse({
        ok: true,
        entry: {
          id: refreshId,
          models: refreshedModels,
          modelsUpdatedAt: "2026-05-01T00:00:00.000Z",
          modelsStale: false,
        },
        models: refreshedModels,
        modelsUpdatedAt: "2026-05-01T00:00:00.000Z",
        modelsStale: false,
        syncedProfiles: 2,
      });
    }
    const byId = url.match(/^\/_panel\/api\/v1\/api-pool\/([^/]+)(\/test)?$/);
    if (byId) {
      const id = decodeURIComponent(byId[1]!);
      if (byId[2] === "/test" && method === "POST") {
        return jsonResponse({ ok: true, message: "pong", latencyMs: 12 });
      }
      if (method === "PUT") {
        if (saveShouldThrow) throw new Error("network down pool-save");
        if (saveShouldFail) return jsonResponse({ ok: false, error: "pool save boom" }, 500);
        entriesState = entriesState.map((entry) =>
          entry.id === id
            ? {
                ...entry,
                name: String(body?.name ?? entry.name),
                vendorId: String(body?.vendorId ?? entry.vendorId),
                endpointId: String(body?.endpointId ?? entry.endpointId),
                models: Array.isArray(body?.models) ? (body.models as string[]) : entry.models,
              }
            : entry,
        );
        return jsonResponse({ ok: true });
      }
      if (method === "DELETE") {
        if (id === "backend-blocked") {
          return jsonResponse(
            { ok: false, error: "引用冲突 backend-ref", references: ["backend-agent"] },
            409,
          );
        }
        entriesState = entriesState.filter((entry) => entry.id !== id);
        return jsonResponse({ ok: true });
      }
    }
    return jsonResponse({ ok: false, error: `unexpected ${method} ${url}` }, 404);
  }) as unknown as typeof fetch;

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
    descriptors.set("fetch", Object.getOwnPropertyDescriptor(globalThis, "fetch"));
    globalThis.fetch = mockFetch;
    calls = [];
    entriesState = [];
    openedPanes = [];
    vendorPresetsShould404 = true;
    vendorPresetsGetShouldFail = false;
    vendorPresetsPayload = null;
    createShould409 = false;
    saveShouldFail = false;
    saveShouldThrow = false;
    userVendorsState = [];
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
    await page.render(
      createElement(SettingsProvider, {
        children: createElement(CodingHubApiPoolPage, {
          watching,
          onOpenPane: (paneId: string) => { openedPanes.push(paneId); },
          onCloseSettings: () => {},
        }),
      }),
    );
    await flush();
  };

  const q = <E extends Element = HTMLElement>(selector: string): E =>
    page.container.ownerDocument.querySelector<E>(selector)!;

  const click = async (selector: string) => {
    await act(async () => { q<HTMLButtonElement>(selector).click(); });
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

  const changeSelect = async (el: HTMLSelectElement, value: string) => {
    const proto = (page.window as unknown as { HTMLSelectElement: { prototype: HTMLSelectElement } }).HTMLSelectElement.prototype;
    await act(async () => {
      Object.getOwnPropertyDescriptor(proto, "value")!.set!.call(el, value);
      el.dispatchEvent(new page.window.Event("change", { bubbles: true }) as unknown as Event);
    });
    await flush();
  };

  const toggleCheckbox = async (el: HTMLInputElement, checked: boolean) => {
    await act(async () => {
      if (el.checked !== checked) el.click();
    });
    await flush();
  };

  const field = (name: string): HTMLInputElement => q<HTMLInputElement>(`[data-apipool-field="${name}"]`);
  const selectField = (name: string): HTMLSelectElement =>
    q<HTMLSelectElement>(`[data-apipool-field="${name}"]`);

  it("groups by vendor, sorts by createdAt ascending, shows masked key and bound agents", async () => {
    entriesState = [
      makeEntry({
        id: "g-later",
        name: "GLM Later",
        vendorId: "glm",
        endpointId: "coding-cn",
        keyMasked: "sk-****2222",
        models: ["glm-5.4", "glm-5.3"],
        boundAgents: ["claude"],
        createdAt: "2026-02-01T00:00:00.000Z",
      }),
      makeEntry({
        id: "oc-1",
        name: "OC Entry",
        vendorId: "opencode",
        endpointId: "go",
        provider: "opencode-go",
        keyMasked: "sk-****3333",
        models: ["deepseek-v4.1-flash"],
        createdAt: "2026-01-15T00:00:00.000Z",
      }),
      makeEntry({
        id: "g-earlier",
        name: "GLM Earlier",
        vendorId: "glm",
        endpointId: "paas-cn",
        keyMasked: "sk-****1111",
        models: ["glm-5.4"],
        createdAt: "2026-01-01T00:00:00.000Z",
      }),
      makeEntry({
        id: "c-1",
        name: "Custom Entry",
        vendorId: "custom",
        endpointId: "manual",
        provider: "custom",
        keyMasked: "sk-****4444",
        createdAt: "2026-01-20T00:00:00.000Z",
      }),
    ];
    await renderPage();

    const groupIds = [...page.container.ownerDocument.querySelectorAll("[data-apipool-vendor-group]")].map((el) =>
      el.getAttribute("data-apipool-vendor-group"),
    );
    expect(groupIds).toEqual(["glm", "opencode", "custom"]);

    const glmEntryIds = [
      ...page.container.ownerDocument.querySelectorAll('[data-apipool-vendor-group="glm"] [data-apipool-entry]'),
    ].map((el) => el.getAttribute("data-apipool-entry"));
    expect(glmEntryIds).toEqual(["g-earlier", "g-later"]);

    const text = page.container.ownerDocument.body.textContent ?? "";
    expect(text).toContain("GLM Earlier");
    expect(text).toContain("sk-****1111");
    expect(text).toContain("sk-****2222");
    expect(q('[data-apipool-bound-agent="claude"]')).not.toBeNull();
    expect(page.container.ownerDocument.querySelector("[data-apipool-claude-mapping]")).toBeNull();
    expect(q('[data-apipool-models-count]').textContent).toContain("1");

    await act(async () => { q<HTMLButtonElement>('[data-apipool-bound-agent="claude"]').click(); });
    expect(openedPanes).toEqual(["claude"]);
  });

  it("create dialog has no Claude mapping/default-model/thinking controls and saves without claudeMapping", async () => {
    entriesState = [];
    await renderPage();
    await click('[data-apipool-action="create"]');
    expect(page.container.ownerDocument.querySelector('[data-apipool-dialog="entry-form"]')).not.toBeNull();

    // C678 / D-068：新增模式隐藏按量变体，GLM 只列 Coding 套餐（默认首个可见变体）
    const glmEndpointOptions = [...selectField("endpointId").querySelectorAll("option")].map((o) => o.value);
    expect(glmEndpointOptions).toEqual(["coding-cn", "coding-global"]);
    expect(selectField("endpointId").value).toBe("coding-cn");

    // 切到 OpenCode Go：端点与预设地址照常，但不再预填任何 Claude 分档映射
    await changeSelect(selectField("vendorId"), "opencode");
    expect(selectField("endpointId").value).toBe("go");
    expect(q<HTMLInputElement>('[data-apipool-preset-url="claude"]').value).toBe("https://opencode.ai/zen/go");

    await typeField(field("name"), "OC New");
    await typeField(field("apiKey"), "sk-test-123");
    await click('[data-apipool-action="fetch-models"]');
    expect(calls.some((c) => c.method === "POST" && c.url === "/_panel/api/v1/api-pool/fetch-models")).toBe(true);
    await toggleCheckbox(q<HTMLInputElement>('[data-apipool-model-option="deepseek-v4.1-flash"]'), true);
    await toggleCheckbox(q<HTMLInputElement>('[data-apipool-model-option="glm-5.3-flash"]'), true);

    // 池子表单：不存在 Claude 映射 / 默认模型 / subagent / 思考等级
    expect(page.container.ownerDocument.querySelector('[data-apipool-dialog="entry-form"] [data-apipool-claude-mapping]')).toBeNull();
    for (const fieldName of ["claudeOpus", "claudeSonnet", "claudeHaiku", "claudeFable", "claudeEnable1m"]) {
      expect(page.container.ownerDocument.querySelector(`[data-apipool-field="${fieldName}"]`)).toBeNull();
    }
    const dialogText = page.container.ownerDocument.body.textContent ?? "";
    expect(dialogText).not.toContain("Claude 分档映射");
    expect(dialogText).not.toContain("Opus");
    expect(dialogText).not.toContain("Sonnet");
    expect(dialogText).not.toContain("Haiku");
    expect(dialogText).not.toContain("Fable");
    expect(dialogText).not.toContain("默认模型");
    expect(dialogText).not.toContain("subagent 模型");
    expect(dialogText).not.toContain("Subagent 模型");
    expect(dialogText).not.toContain("思考等级");
    expect(dialogText).not.toContain("思考强度");

    await click('[data-apipool-action="save"]');
    const post = calls.find((c) => c.method === "POST" && c.url === "/_panel/api/v1/api-pool");
    expect(post).toBeDefined();
    expect(post!.body?.vendorId).toBe("opencode");
    expect(post!.body?.endpointId).toBe("go");
    expect(post!.body?.apiKey).toBe("sk-test-123");
    expect(post!.body?.models).toEqual(["deepseek-v4.1-flash", "glm-5.3-flash"]);
    expect(Object.prototype.hasOwnProperty.call(post!.body, "claudeMapping")).toBe(false);
    expect(page.container.ownerDocument.querySelector('[data-apipool-dialog="entry-form"]')).toBeNull();
    expect(page.container.ownerDocument.body.textContent ?? "").toContain("OC New");
  });

  it("prefers server vendor-presets from /system/vendor-presets when available", async () => {
    vendorPresetsShould404 = false;
    vendorPresetsPayload = {
      presets: [
        {
          id: "server-vendor",
          label: "Server Vendor",
          variants: [
            {
              id: "sv-1",
              label: "SV One",
              claude: { baseUrl: "https://sv.example/anthropic", defaultModel: "sv-model" },
            },
          ],
        },
      ],
    };
    entriesState = [];
    await renderPage();
    expect(calls.some((c) => c.method === "GET" && c.url === "/_panel/api/v1/system/vendor-presets")).toBe(true);
    await click('[data-apipool-action="create"]');
    const vendorValues = [...selectField("vendorId").querySelectorAll("option")].map((o) => o.value);
    expect(vendorValues).toContain("server-vendor");
    expect(selectField("endpointId").value).toBe("sv-1");
    expect(q<HTMLInputElement>('[data-apipool-preset-url="claude"]').value).toBe("https://sv.example/anthropic");
    expect(page.container.ownerDocument.body.textContent ?? "").toContain("Server Vendor");
  });

  it("falls back to the local vendor registry when vendor-presets responds 404", async () => {
    vendorPresetsShould404 = true;
    entriesState = [];
    await renderPage();
    expect(calls.some((c) => c.method === "GET" && c.url === "/_panel/api/v1/system/vendor-presets")).toBe(true);
    await click('[data-apipool-action="create"]');
    const vendorValues = [...selectField("vendorId").querySelectorAll("option")].map((o) => o.value);
    expect(vendorValues).toContain("glm");
    expect([...selectField("endpointId").querySelectorAll("option")].map((o) => o.value)).toContain("coding-cn");
  });

  it("custom vendor shows Anthropic-compatible and OpenAI-compatible URL inputs", async () => {
    entriesState = [];
    await renderPage();
    await click('[data-apipool-action="create"]');
    await changeSelect(selectField("vendorId"), "custom");
    expect(page.container.ownerDocument.querySelector('[data-apipool-preset-url="claude"]')).toBeNull();
    const anthropic = field("anthropicUrl");
    const openai = field("openaiUrl");
    expect(anthropic).not.toBeNull();
    expect(openai).not.toBeNull();
    await typeField(anthropic, "https://anth.example/v1");
    await typeField(openai, "https://openai.example/v1");
    expect(anthropic.value).toBe("https://anth.example/v1");
    expect(openai.value).toBe("https://openai.example/v1");
    const text = page.container.ownerDocument.body.textContent ?? "";
    expect(text).toContain("Anthropic");
    expect(text).toContain("OpenAI");
  });

  it("edit with blank API key does not overwrite the secret, and test-connection shows feedback", async () => {
    entriesState = [
      makeEntry({
        id: "e1",
        name: "Original Name",
        keyMasked: "sk-****old1",
        models: ["glm-5.4"],
      }),
    ];
    await renderPage();

    await click('[data-apipool-action="test"][data-apipool-entry-id="e1"]');
    expect(calls.some((c) => c.method === "POST" && c.url === "/_panel/api/v1/api-pool/e1/test")).toBe(true);
    expect(q('[data-apipool-test-result="e1"]').textContent).toContain("12");

    await click('[data-apipool-action="edit"][data-apipool-entry-id="e1"]');
    expect(field("apiKey").value).toBe("");
    expect(field("name").value).toBe("Original Name");
    await typeField(field("name"), "Renamed Entry");
    // apiKey 保持留空 → 不修改
    await click('[data-apipool-action="save"]');

    const put = calls.find((c) => c.method === "PUT" && c.url === "/_panel/api/v1/api-pool/e1");
    expect(put).toBeDefined();
    expect(put!.body?.name).toBe("Renamed Entry");
    expect(Object.prototype.hasOwnProperty.call(put!.body, "apiKey")).toBe(false);
    const text = page.container.ownerDocument.body.textContent ?? "";
    expect(text).toContain("Renamed Entry");
    expect(text).toContain("sk-****old1");
  });

  it("deleting a referenced entry prompts with the referencing agents (local boundAgents and backend 409)", async () => {
    entriesState = [
      makeEntry({ id: "bound-1", name: "Bound Entry", boundAgents: ["claude", "codex"] }),
      makeEntry({ id: "backend-blocked", name: "Backend Blocked", boundAgents: [] }),
    ];
    await renderPage();

    await click('[data-apipool-action="delete"][data-apipool-entry-id="bound-1"]');
    let alertText = q('[data-apipool-error="1"]').textContent ?? "";
    expect(alertText).toContain("claude");
    expect(alertText).toContain("codex");
    expect(calls.some((c) => c.method === "DELETE")).toBe(false);

    await click('[data-apipool-action="delete"][data-apipool-entry-id="backend-blocked"]');
    alertText = q('[data-apipool-error="1"]').textContent ?? "";
    expect(alertText).toContain("backend-agent");
    expect(alertText).toContain("backend-ref");
    expect(calls.some((c) => c.method === "DELETE" && c.url === "/_panel/api/v1/api-pool/backend-blocked")).toBe(true);
    expect(page.container.ownerDocument.body.textContent ?? "").toContain("Backend Blocked");
  });

  it("import-existing previews with dryRun:true first, then confirms with dryRun:false and refreshes", async () => {
    entriesState = [];
    await renderPage();
    await click('[data-apipool-action="import-existing"]');

    const previewCalls = calls.filter((c) => c.url === "/_panel/api/v1/api-pool/import-existing");
    expect(previewCalls).toHaveLength(1);
    expect(previewCalls[0]!.body).toEqual({ dryRun: true });
    const preview = page.container.ownerDocument.querySelector('[data-apipool-dialog="import-preview"]')!;
    expect(preview).not.toBeNull();
    expect(preview.textContent ?? "").toContain("Imported Alpha");

    await click('[data-apipool-action="import-confirm"]');
    const allImportCalls = calls.filter((c) => c.url === "/_panel/api/v1/api-pool/import-existing");
    expect(allImportCalls).toHaveLength(2);
    expect(allImportCalls[1]!.body).toEqual({ dryRun: false });
    expect(page.container.ownerDocument.querySelector('[data-apipool-dialog="import-preview"]')).toBeNull();
    expect(page.container.ownerDocument.body.textContent ?? "").toContain("Imported Alpha");
    const getCount = calls.filter((c) => c.method === "GET" && c.url === "/_panel/api/v1/api-pool").length;
    expect(getCount).toBeGreaterThanOrEqual(2);
  });

  it("watching=true disables all write operations and shows the read-only hint", async () => {
    entriesState = [makeEntry({ id: "w1", name: "Watched Entry", boundAgents: ["claude"] })];
    await renderPage(true);

    expect(page.container.ownerDocument.querySelector('[data-apipool-readonly="1"]')).not.toBeNull();
    expect(q<HTMLButtonElement>('[data-apipool-action="import-existing"]').disabled).toBe(true);
    expect(q<HTMLButtonElement>('[data-apipool-action="create"]').disabled).toBe(true);
    expect(q<HTMLButtonElement>('[data-apipool-action="refresh-models"][data-apipool-entry-id="w1"]').disabled).toBe(true);
    expect(q<HTMLButtonElement>('[data-apipool-action="test"][data-apipool-entry-id="w1"]').disabled).toBe(true);
    expect(q<HTMLButtonElement>('[data-apipool-action="edit"][data-apipool-entry-id="w1"]').disabled).toBe(true);
    expect(q<HTMLButtonElement>('[data-apipool-action="delete"][data-apipool-entry-id="w1"]').disabled).toBe(true);
    expect(page.container.ownerDocument.body.textContent ?? "").toContain("Watched Entry");
  });

  it("warns when switching vendor/endpoint makes bound agents incompatible and displays 409 error on save (C584 #2)", async () => {
    entriesState = [
      makeEntry({
        id: "kimi-custom",
        name: "Kimi Custom Pool",
        vendorId: "custom",
        endpointId: "manual",
        provider: "custom",
        baseUrl: "https://relay.example.test/v1",
        customUrls: { openai: "https://relay.example.test/v1" },
        boundAgents: ["kimi"],
      }),
    ];
    await renderPage();
    await click('[data-apipool-action="edit"][data-apipool-entry-id="kimi-custom"]');

    // 初始 custom 且含 openai URL，无不兼容警告
    expect(page.container.ownerDocument.querySelector('[data-apipool-incompatible-warning="1"]')).toBeNull();

    // 切换为 opencode（无 kimi 预设地址）→ 立刻显示不兼容警告
    await changeSelect(q<HTMLSelectElement>('[data-apipool-field="vendorId"]'), "opencode");
    const warn = page.container.ownerDocument.querySelector('[data-apipool-incompatible-warning="1"]');
    expect(warn).not.toBeNull();
    expect(warn!.textContent ?? "").toContain("以下 agent 的 API 条目不支持该端点");
    expect(warn!.textContent ?? "").toContain("kimi");
    expect(warn!.textContent ?? "").toContain("请先在 Agent 页删除这些条目");
  });

  it("uses SettingsSection/AccountRow/VendorBadge/ActionButton with delete rightmost in the row actions", async () => {
    entriesState = [
      makeEntry({
        id: "ui-1",
        name: "UI Entry",
        models: ["m1"],
        boundAgents: ["claude"],
      }),
    ];
    await renderPage();

    const section = q('[data-section="vendor-glm"]');
    expect(section).not.toBeNull();
    expect(section.getAttribute("data-apipool-vendor-group")).toBe("glm");
    expect(section.querySelector('[data-vendor-badge="glm"]')).not.toBeNull();

    const row = q('[data-apipool-entry="ui-1"]');
    expect(row.classList.contains("ch-ui-account-row")).toBe(true);

    const actionNames = [...row.querySelectorAll(".ch-ui-account-actions [data-apipool-action]")].map(
      (el) => el.getAttribute("data-apipool-action"),
    );
    expect(actionNames).toEqual(["refresh-models", "test", "edit", "delete"]);

    const deleteButton = row.querySelector('[data-apipool-action="delete"]')!;
    expect(deleteButton.getAttribute("data-variant")).toBe("danger");
    expect(deleteButton.classList.contains("ch-ui-action-btn")).toBe(true);

    expect(q('[data-apipool-action="create"]').getAttribute("data-variant")).toBe("primary");
    expect(q('[data-apipool-action="import-existing"]').getAttribute("data-variant")).toBe("default");

    const accentBadge = row.querySelector('[data-tone="accent"]');
    expect(accentBadge?.textContent ?? "").toContain("claude");
  });

  it("shows the stale-models warning badge and modelsUpdatedAt when modelsStale is true", async () => {
    entriesState = [
      makeEntry({
        id: "stale-1",
        name: "Stale Entry",
        models: ["m1"],
        modelsStale: true,
        modelsUpdatedAt: "2026-04-01T00:00:00.000Z",
      }),
    ];
    page.window.localStorage.setItem("ovis:settings", JSON.stringify({ language: "zh" }));
    await renderPage();

    const staleBadge = q('[data-apipool-entry="stale-1"] [data-apipool-stale="1"]');
    expect(staleBadge).not.toBeNull();
    expect(staleBadge.textContent ?? "").toContain("模型列表可能过期，点刷新");
    expect(staleBadge.getAttribute("data-tone")).toBe("warning");

    const updatedAt = page.container.ownerDocument.querySelector('[data-apipool-models-updated-at="1"]');
    expect(updatedAt).not.toBeNull();
    expect(updatedAt?.getAttribute("title")).toBe("2026-04-01T00:00:00.000Z");
    expect(updatedAt?.textContent ?? "").toMatch(/\d{4}-\d{2}-\d{2} \d{2}:\d{2}/);
    expect(updatedAt?.textContent ?? "").not.toContain("T00:00:00.000Z");
  });

  it("refreshes models via POST refresh-models, updates count/updatedAt and clears the stale warning", async () => {
    entriesState = [
      makeEntry({
        id: "refresh-1",
        name: "Refresh Entry",
        models: ["old-model"],
        modelsStale: true,
        modelsUpdatedAt: "2026-04-01T00:00:00.000Z",
      }),
    ];
    await renderPage();
    expect(page.container.ownerDocument.querySelector('[data-apipool-stale="1"]')).not.toBeNull();

    await click('[data-apipool-action="refresh-models"][data-apipool-entry-id="refresh-1"]');

    expect(
      calls.some(
        (c) => c.method === "POST" && c.url === "/_panel/api/v1/api-pool/refresh-1/refresh-models",
      ),
    ).toBe(true);

    const row = q('[data-apipool-entry="refresh-1"]');
    expect(row.querySelector('[data-apipool-models-count="1"]')?.textContent ?? "").toContain("3");
    const updatedNode = row.querySelector('[data-apipool-models-updated-at="1"]');
    expect(updatedNode?.getAttribute("title")).toBe("2026-05-01T00:00:00.000Z");
    expect(updatedNode?.textContent ?? "").toMatch(/\d{4}-\d{2}-\d{2} \d{2}:\d{2}/);
    expect(row.querySelector('[data-apipool-stale="1"]')).toBeNull();
    expect(row.querySelector('[data-apipool-refresh-result="refresh-1"]')?.textContent ?? "").toContain(
      "3",
    );
  });

  it("keeps the original models when refreshing models fails", async () => {
    entriesState = [
      makeEntry({
        id: "refresh-fail",
        name: "Refresh Fail Entry",
        models: ["keep-me"],
        modelsStale: true,
      }),
    ];
    await renderPage();

    await click('[data-apipool-action="refresh-models"][data-apipool-entry-id="refresh-fail"]');

    const row = q('[data-apipool-entry="refresh-fail"]');
    expect(row.querySelector('[data-apipool-models-count="1"]')?.textContent ?? "").toContain("1");
    expect(row.querySelector('[data-apipool-refresh-result="refresh-fail"]')?.textContent ?? "").toContain(
      "boom refresh",
    );
    expect(row.querySelector('[data-apipool-stale="1"]')).not.toBeNull();
  });

  it("create/edit open as a modal dialog (backdrop + ESC close), no inline form when closed, save shows next-session hint", async () => {
    page.window.localStorage.setItem("ovis:settings", JSON.stringify({ language: "zh" }));
    entriesState = [makeEntry({ id: "e-modal", name: "Modal Entry" })];
    await renderPage();

    // 未打开弹窗时页面底部零表单
    expect(page.container.ownerDocument.querySelector('[data-apipool-dialog="entry-form"]')).toBeNull();
    expect(page.container.ownerDocument.querySelector('[data-apipool-field="name"]')).toBeNull();

    await click('[data-apipool-action="create"]');
    const dialog = q('[data-apipool-dialog="entry-form"]');
    expect(dialog).not.toBeNull();
    expect(dialog.getAttribute("role")).toBe("dialog");
    expect(dialog.getAttribute("aria-modal")).toBe("true");
    expect(page.container.ownerDocument.querySelector(".ch-apipool-backdrop")).not.toBeNull();
    expect(q('[data-apipool-action="close-dialog"]')).not.toBeNull();

    // ESC 关闭（经弹窗内元素冒泡，由 CodingHubModal 外壳处理）
    await act(async () => {
      dialog.dispatchEvent(
        new page.window.KeyboardEvent("keydown", { key: "Escape", bubbles: true, cancelable: true }) as unknown as Event,
      );
    });
    await flush();
    expect(page.container.ownerDocument.querySelector('[data-apipool-dialog="entry-form"]')).toBeNull();

    // 编辑同样开模态，遮罩点击关闭（外壳防拖出误关：遮罩上按下再松开）
    await click('[data-apipool-action="edit"][data-apipool-entry-id="e-modal"]');
    expect(page.container.ownerDocument.querySelector('[data-apipool-dialog="entry-form"]')).not.toBeNull();
    await act(async () => {
      const backdrop = q(".ch-apipool-backdrop");
      backdrop.dispatchEvent(new page.window.MouseEvent("mousedown", { bubbles: true }) as unknown as Event);
      backdrop.dispatchEvent(new page.window.MouseEvent("click", { bubbles: true }) as unknown as Event);
    });
    await flush();
    expect(page.container.ownerDocument.querySelector('[data-apipool-dialog="entry-form"]')).toBeNull();

    // 保存成功后提示下次启动的会话生效
    await click('[data-apipool-action="create"]');
    await typeField(field("name"), "Modal New Entry");
    await click('[data-apipool-action="save"]');
    expect(page.container.ownerDocument.querySelector('[data-apipool-dialog="entry-form"]')).toBeNull();
    expect(page.container.ownerDocument.body.textContent ?? "").toContain("下次启动的会话生效");
    expect(page.container.ownerDocument.body.textContent ?? "").toContain("Modal New Entry");
  });

  it("entry-form 可控 visualViewport 模拟键盘：遮罩收缩到键盘上方且聚焦输入框滚入可视区", async () => {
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
      page.window.localStorage.setItem("ovis:settings", JSON.stringify({ language: "zh" }));
      entriesState = [makeEntry({ id: "e-kbd", name: "Keyboard Entry" })];
      await renderPage();

      await click('[data-apipool-action="create"]');
      const dialogEl = q('[data-apipool-dialog="entry-form"]');
      const input = field("name");
      const scrim = dialogEl.parentElement!;
      expect(scrim.getAttribute("data-keyboard-open")).toBeNull();
      expect(scrim.style.getPropertyValue("--ch-modal-viewport-h")).toBe("");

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

      // 键盘弹出：上游 viewport.ts 置上 data-keyboard 与 --app-height，弹窗仍打开且输入值保留
      await typeField(input, "Keyboard Entry");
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
      expect(page.container.ownerDocument.querySelector('[data-apipool-dialog="entry-form"]')).not.toBeNull();
      expect(field("name").value).toBe("Keyboard Entry");
    } finally {
      Object.defineProperty(W, "innerHeight", { configurable: true, value: origInnerHeight });
      Object.defineProperty(W, "visualViewport", { configurable: true, value: origVisualViewport });
    }
  });

  it("create 409 duplicate hints the existing entry name inside the dialog; view-existing closes and highlights the row", async () => {
    page.window.localStorage.setItem("ovis:settings", JSON.stringify({ language: "zh" }));
    createShould409 = true;
    entriesState = [makeEntry({ id: "existing-1", name: "Existing Entry" })];
    await renderPage();

    await click('[data-apipool-action="create"]');
    await typeField(field("name"), "Dup Entry");
    await click('[data-apipool-action="save"]');

    // 弹窗仍打开，内提示已有条目名称（且不回传/展示密钥）
    expect(page.container.ownerDocument.querySelector('[data-apipool-dialog="entry-form"]')).not.toBeNull();
    const duplicate = page.container.ownerDocument.querySelector('[data-apipool-duplicate="1"]')!;
    expect(duplicate).not.toBeNull();
    expect(duplicate.textContent ?? "").toContain("已存在相同配置的条目：Existing Entry");
    const viewBtn = q('[data-apipool-action="view-existing"]');
    expect(viewBtn.textContent ?? "").toContain("查看该条目");

    await click('[data-apipool-action="view-existing"]');
    expect(page.container.ownerDocument.querySelector('[data-apipool-dialog="entry-form"]')).toBeNull();
    const row = page.container.ownerDocument.querySelector('[data-pool-entry="existing-1"]')!;
    expect(row).not.toBeNull();
    expect(row.getAttribute("data-apipool-entry")).toBe("existing-1");
    expect(row.classList.contains("is-highlighted")).toBe(true);
  });

  it("save-as-vendor: custom form with a URL saves vendor, refreshes presets and switches the form vendorId to the created user vendor", async () => {
    page.window.localStorage.setItem("ovis:settings", JSON.stringify({ language: "zh" }));
    entriesState = [];
    await renderPage();
    await click('[data-apipool-action="create"]');
    await changeSelect(selectField("vendorId"), "custom");
    await typeField(field("anthropicUrl"), "https://relay.example/anthropic");
    const saveAsVendorBlock = page.container.ownerDocument.querySelector('[data-apipool-save-as-vendor="1"]')!;
    expect(saveAsVendorBlock).not.toBeNull();
    // 新标签明确「存为供应商」用途，避免与上方「名称」填混；输入框与按钮同在该区块同一行容器内。
    expect(saveAsVendorBlock.textContent ?? "").toContain("存为供应商（可选）：以后新增 API 可直接选");
    expect(saveAsVendorBlock.querySelector('[data-apipool-field="vendorName"]')).not.toBeNull();
    expect(saveAsVendorBlock.querySelector('[data-apipool-action="save-as-vendor"]')).not.toBeNull();
    await typeField(field("vendorName"), "我的中转");
    await click('[data-apipool-action="save-as-vendor"]');

    const post = calls.find((c) => c.method === "POST" && c.url === "/_panel/api/v1/system/vendor-presets");
    expect(post).toBeDefined();
    expect(post!.body).toEqual({ label: "我的中转", anthropicUrl: "https://relay.example/anthropic" });

    const created = userVendorsState[0]!;
    expect(selectField("vendorId").value).toBe(created.id);
    // 端点取后端 variants[0].id（真实响应为 "default"），绝不是前端自造的 "manual"。
    expect(selectField("endpointId").value).toBe("default");
    expect([...selectField("endpointId").querySelectorAll("option")].map((o) => o.value)).toEqual(["default"]);
    expect(q<HTMLInputElement>('[data-apipool-preset-url="claude"]').value).toBe("https://relay.example/anthropic");
    expect(page.container.ownerDocument.querySelector(`[data-apipool-vendor="${created.id}"]`)?.textContent ?? "").toContain("我的中转");

    // 整条流程：自动选中新供应商后填 key 保存 API 条目，endpointId 仍为后端 "default"。
    await typeField(field("name"), "中转条目");
    await typeField(field("apiKey"), "sk-relay-1");
    await click('[data-apipool-action="save"]');
    const entryPost = calls.find((c) => c.method === "POST" && c.url === "/_panel/api/v1/api-pool");
    expect(entryPost).toBeDefined();
    expect(entryPost!.body?.vendorId).toBe(created.id);
    expect(entryPost!.body?.endpointId).toBe("default");
    expect(entryPost!.body?.apiKey).toBe("sk-relay-1");
    expect(page.container.ownerDocument.querySelector('[data-apipool-dialog="entry-form"]')).toBeNull();
  });

  it("parseUserVendor reuses the backend preset view: endpointId comes from variants[0].id verbatim", () => {
    const parsedDefault = parseUserVendor(
      userVendorBackendView({ id: "user-abcd0000", label: "我的中转", anthropicUrl: "https://relay.example/anthropic" }),
    );
    expect(parsedDefault?.endpointId).toBe("default");
    expect(parsedDefault?.preset?.variants[0]?.id).toBe("default");
    expect(parsedDefault?.preset?.variants[0]?.claude?.baseUrl).toBe("https://relay.example/anthropic");

    // 变体 id 不是 "default" 时也原样透传后端值（证明前端没写死任何端点）。
    const parsedCustomId = parseUserVendor({
      id: "user-xyz00001",
      label: "Relay X",
      userDefined: true,
      inUse: 0,
      variants: [{ id: "relay-1", label: "Relay X", generic: { baseUrl: "https://relay.example/v1", defaultModel: "" } }],
    });
    expect(parsedCustomId?.endpointId).toBe("relay-1");
    expect(parsedCustomId?.openaiUrl).toBe("https://relay.example/v1");
  });

  it("save-as-vendor refresh success: new vendor sits before custom in the vendor select and is not duplicated", async () => {
    page.window.localStorage.setItem("ovis:settings", JSON.stringify({ language: "zh" }));
    vendorPresetsShould404 = false;
    vendorPresetsPayload = { vendors: [glmPresetView, customPresetView] };
    entriesState = [];
    await renderPage();
    await click('[data-apipool-action="create"]');
    await changeSelect(selectField("vendorId"), "custom");
    await typeField(field("openaiUrl"), "https://relay.example/v1");
    await typeField(field("vendorName"), "排序供应商");
    await click('[data-apipool-action="save-as-vendor"]');

    const created = userVendorsState[0]!;
    const vendorValues = [...selectField("vendorId").querySelectorAll("option")].map((o) => o.value);
    expect(vendorValues.filter((v) => v === created.id)).toHaveLength(1);
    expect(vendorValues.indexOf(created.id)).toBeGreaterThanOrEqual(0);
    expect(vendorValues.indexOf(created.id)).toBeLessThan(vendorValues.indexOf("custom"));
    expect(selectField("vendorId").value).toBe(created.id);
    expect(selectField("endpointId").value).toBe("default");
  });

  it("save-as-vendor refresh failure falls back to inserting the new vendor before custom (no append after custom, no duplicate)", async () => {
    page.window.localStorage.setItem("ovis:settings", JSON.stringify({ language: "zh" }));
    vendorPresetsShould404 = false;
    vendorPresetsPayload = { vendors: [glmPresetView, customPresetView] };
    entriesState = [];
    await renderPage();
    await click('[data-apipool-action="create"]');
    await changeSelect(selectField("vendorId"), "custom");
    await typeField(field("openaiUrl"), "https://relay.example/v1");
    await typeField(field("vendorName"), "兜底供应商");
    // POST 成功后让随后的 GET 刷新失败，走 upsertPresetView 兜底插入分支。
    vendorPresetsGetShouldFail = true;
    await click('[data-apipool-action="save-as-vendor"]');

    const created = userVendorsState[0]!;
    expect(calls.some((c) => c.method === "GET" && c.url === "/_panel/api/v1/system/vendor-presets")).toBe(true);
    const vendorValues = [...selectField("vendorId").querySelectorAll("option")].map((o) => o.value);
    expect(vendorValues.filter((v) => v === created.id)).toHaveLength(1);
    expect(vendorValues.indexOf(created.id)).toBeLessThan(vendorValues.indexOf("custom"));
    expect(selectField("vendorId").value).toBe(created.id);
    expect(selectField("endpointId").value).toBe("default");
    expect(q<HTMLInputElement>('[data-apipool-preset-url="codex"]').value).toBe("https://relay.example/v1");
  });

  it("save-as-vendor 409 duplicate prompts with the existing label", async () => {
    page.window.localStorage.setItem("ovis:settings", JSON.stringify({ language: "zh" }));
    userVendorsState = [{ id: "user-aaaa0001", label: "已有供应商", anthropicUrl: "https://old.example/a", inUse: 0 }];
    vendorPresetsShould404 = false;
    vendorPresetsPayload = {
      presets: [{ id: "custom", label: "自定义兼容端点", variants: [{ id: "manual", label: "手动配置" }] }],
    };
    entriesState = [];
    await renderPage();
    await click('[data-apipool-action="create"]');
    await changeSelect(selectField("vendorId"), "custom");
    await typeField(field("openaiUrl"), "https://relay.example/v1");
    await typeField(field("vendorName"), "已有供应商");
    await click('[data-apipool-action="save-as-vendor"]');
    const alert = page.container.ownerDocument.querySelector('[data-apipool-form-error="1"]')!;
    expect(alert.textContent ?? "").toContain("与已有供应商 已有供应商 重复");
  });

  it("my vendors: rename, edit addresses, delete, inUse>0 disables delete with count text", async () => {
    page.window.localStorage.setItem("ovis:settings", JSON.stringify({ language: "zh" }));
    userVendorsState = [
      { id: "user-busy0001", label: "忙碌供应商", anthropicUrl: "https://busy.example/a", openaiUrl: "https://busy.example/v1", inUse: 2 },
      { id: "user-free0002", label: "空闲供应商", anthropicUrl: "https://free.example/a", inUse: 0 },
    ];
    entriesState = [];
    await renderPage();

    expect(page.container.ownerDocument.querySelector("[data-apipool-my-vendors]")?.textContent ?? "").toContain("我的供应商");
    const busyDelete = q<HTMLButtonElement>('[data-apipool-vendor-action="delete"][data-user-vendor-id="user-busy0001"]');
    expect(busyDelete.disabled).toBe(true);
    expect(page.container.ownerDocument.querySelector('[data-apipool-vendor="user-busy0001"]')?.textContent ?? "").toContain("2 条在用");

    // 改名：PUT 只带 label。
    await click('[data-apipool-vendor-action="rename"][data-user-vendor-id="user-free0002"]');
    await typeField(q<HTMLInputElement>('[data-apipool-vendor-field="label"]'), "空闲改名号");
    await click('[data-apipool-vendor-action="save"][data-user-vendor-id="user-free0002"]');
    const renamePut = calls.find((c) => c.method === "PUT" && c.url === "/_panel/api/v1/system/vendor-presets/user-free0002");
    expect(renamePut?.body).toEqual({ label: "空闲改名号" });
    expect(page.container.ownerDocument.querySelector('[data-apipool-vendor="user-free0002"]')?.textContent ?? "").toContain("空闲改名号");

    // 改地址：PUT 带两个地址键。
    await click('[data-apipool-vendor-action="edit-address"][data-user-vendor-id="user-free0002"]');
    await typeField(q<HTMLInputElement>('[data-apipool-vendor-field="openaiUrl"]'), "https://free.example/v1");
    await click('[data-apipool-vendor-action="save"][data-user-vendor-id="user-free0002"]');
    const addrPut = calls.filter((c) => c.method === "PUT" && c.url === "/_panel/api/v1/system/vendor-presets/user-free0002").at(-1);
    expect(addrPut?.body).toEqual({ anthropicUrl: "https://free.example/a", openaiUrl: "https://free.example/v1" });

    // 删除空闲供应商：先弹二次确认（此时未发 DELETE），点确认后才发 DELETE 且行消失。
    await click('[data-apipool-vendor-action="delete"][data-user-vendor-id="user-free0002"]');
    expect(page.container.ownerDocument.querySelector('[data-apipool-vendor-delete-confirm="user-free0002"]')).not.toBeNull();
    expect(calls.some((c) => c.method === "DELETE")).toBe(false);
    await click('[data-apipool-vendor-action="delete-confirm"][data-user-vendor-id="user-free0002"]');
    expect(calls.some((c) => c.method === "DELETE" && c.url === "/_panel/api/v1/system/vendor-presets/user-free0002")).toBe(true);
    expect(page.container.ownerDocument.querySelector('[data-apipool-vendor="user-free0002"]')).toBeNull();
  });

  it("delete vendor requires confirmation: cancel sends no DELETE, confirm sends DELETE and refreshes the list", async () => {
    page.window.localStorage.setItem("ovis:settings", JSON.stringify({ language: "zh" }));
    userVendorsState = [
      { id: "user-del00001", label: "待删供应商", anthropicUrl: "https://del.example/a", inUse: 0 },
    ];
    entriesState = [];
    await renderPage();
    expect(page.container.ownerDocument.querySelector('[data-apipool-vendor="user-del00001"]')?.textContent ?? "").toContain("待删供应商");

    // 点删除先展开二次确认（文案含供应商名称），此时绝不发 DELETE。
    await click('[data-apipool-vendor-action="delete"][data-user-vendor-id="user-del00001"]');
    const confirmText = page.container.ownerDocument.querySelector('[data-apipool-vendor-delete-confirm="user-del00001"]')!;
    expect(confirmText).not.toBeNull();
    expect(confirmText.textContent ?? "").toContain("待删供应商");
    expect(calls.some((c) => c.method === "DELETE")).toBe(false);

    // 点取消：关闭确认且不发请求，供应商仍在列表中。
    await click('[data-apipool-vendor-action="delete-cancel"][data-user-vendor-id="user-del00001"]');
    expect(page.container.ownerDocument.querySelector('[data-apipool-vendor-delete-confirm="user-del00001"]')).toBeNull();
    expect(calls.some((c) => c.method === "DELETE")).toBe(false);
    expect(page.container.ownerDocument.querySelector('[data-apipool-vendor="user-del00001"]')).not.toBeNull();

    // 再次点删除 → 确认：才发 DELETE 并刷新列表（行消失）。
    await click('[data-apipool-vendor-action="delete"][data-user-vendor-id="user-del00001"]');
    expect(calls.some((c) => c.method === "DELETE")).toBe(false);
    const getsBefore = calls.filter((c) => c.method === "GET" && c.url === "/_panel/api/v1/system/vendor-presets").length;
    await click('[data-apipool-vendor-action="delete-confirm"][data-user-vendor-id="user-del00001"]');
    expect(calls.some((c) => c.method === "DELETE" && c.url === "/_panel/api/v1/system/vendor-presets/user-del00001")).toBe(true);
    expect(
      calls.filter((c) => c.method === "GET" && c.url === "/_panel/api/v1/system/vendor-presets").length,
    ).toBeGreaterThan(getsBefore);
    expect(page.container.ownerDocument.querySelector('[data-apipool-vendor="user-del00001"]')).toBeNull();
  });

  it("IME composing Enter/Escape on vendor name inputs does not submit or exit editing (save-as-vendor and my-vendor rename)", async () => {
    page.window.localStorage.setItem("ovis:settings", JSON.stringify({ language: "zh" }));
    userVendorsState = [
      { id: "user-ime00001", label: "IME供应商", anthropicUrl: "https://ime.example/a", inUse: 0 },
    ];
    entriesState = [];
    await renderPage();

    const composingKeyDown = async (input: HTMLInputElement, key: string, extra?: { keyCode?: number }) => {
      const onKeyDown = reactProps(input).onKeyDown as ((event: unknown) => void) | undefined;
      expect(onKeyDown).toBeDefined();
      await act(async () => {
        onKeyDown!({
          key,
          keyCode: extra?.keyCode,
          nativeEvent: { isComposing: true },
          isComposing: true,
          preventDefault: () => {},
          stopPropagation: () => {},
          currentTarget: input,
          target: input,
        });
      });
      await flush();
    };

    // 「保存为供应商」名称框：拼音组合中按 Enter/Esc 不保存供应商、也不关闭弹窗。
    await click('[data-apipool-action="create"]');
    await changeSelect(selectField("vendorId"), "custom");
    await typeField(field("anthropicUrl"), "https://relay.example/anthropic");
    await typeField(field("vendorName"), "组合中供应商");
    const vendorNameInput = q<HTMLInputElement>('[data-apipool-field="vendorName"]');
    await composingKeyDown(vendorNameInput, "Enter");
    await composingKeyDown(vendorNameInput, "Escape");
    await composingKeyDown(q<HTMLInputElement>('[data-apipool-field="vendorName"]'), "Enter", { keyCode: 229 });
    expect(calls.some((c) => c.method === "POST" && c.url === "/_panel/api/v1/system/vendor-presets")).toBe(false);
    expect(page.container.ownerDocument.querySelector('[data-apipool-dialog="entry-form"]')).not.toBeNull();
    expect(field("vendorName").value).toBe("组合中供应商");

    // 非组合 Enter 正常触发保存为供应商（证明守卫只拦组合态）。
    await act(async () => {
      (reactProps(field("vendorName")).onKeyDown as (event: unknown) => void)({
        key: "Enter",
        keyCode: 13,
        nativeEvent: { isComposing: false },
        preventDefault: () => {},
        stopPropagation: () => {},
        currentTarget: field("vendorName"),
        target: field("vendorName"),
      });
    });
    await flush();
    expect(calls.some((c) => c.method === "POST" && c.url === "/_panel/api/v1/system/vendor-presets")).toBe(true);
    await click('[data-apipool-action="cancel"]:not([data-apipool-vendor-action])').catch(() => {});
    // 弹窗在保存成功后仍打开（切到新供应商表单），用 close-dialog 收尾进入下一段。
    if (page.container.ownerDocument.querySelector('[data-apipool-dialog="entry-form"]')) {
      await click('[data-apipool-action="close-dialog"]');
    }

    // 「我的供应商」改名框：组合中 Enter 不 PUT、Esc 不退出编辑态。
    await click('[data-apipool-vendor-action="rename"][data-user-vendor-id="user-ime00001"]');
    const labelInput = q<HTMLInputElement>('[data-apipool-vendor-field="label"]');
    await typeField(labelInput, "IME改名组合中");
    await composingKeyDown(q<HTMLInputElement>('[data-apipool-vendor-field="label"]'), "Enter");
    await composingKeyDown(q<HTMLInputElement>('[data-apipool-vendor-field="label"]'), "Escape");
    expect(
      calls.some((c) => c.method === "PUT" && c.url === "/_panel/api/v1/system/vendor-presets/user-ime00001"),
    ).toBe(false);
    expect(page.container.ownerDocument.querySelector('[data-apipool-vendor-field="label"]')).not.toBeNull();

    // 非组合 Esc 取消退出编辑态（不发 PUT）；再进入改名后非组合 Enter 正常保存。
    await act(async () => {
      (reactProps(q<HTMLInputElement>('[data-apipool-vendor-field="label"]')).onKeyDown as (event: unknown) => void)({
        key: "Escape",
        keyCode: 27,
        nativeEvent: { isComposing: false },
        preventDefault: () => {},
        stopPropagation: () => {},
        currentTarget: q<HTMLInputElement>('[data-apipool-vendor-field="label"]'),
        target: q<HTMLInputElement>('[data-apipool-vendor-field="label"]'),
      });
    });
    await flush();
    expect(page.container.ownerDocument.querySelector('[data-apipool-vendor-field="label"]')).toBeNull();
    expect(
      calls.some((c) => c.method === "PUT" && c.url === "/_panel/api/v1/system/vendor-presets/user-ime00001"),
    ).toBe(false);

    await click('[data-apipool-vendor-action="rename"][data-user-vendor-id="user-ime00001"]');
    await typeField(q<HTMLInputElement>('[data-apipool-vendor-field="label"]'), "IME改名完成");
    await act(async () => {
      (reactProps(q<HTMLInputElement>('[data-apipool-vendor-field="label"]')).onKeyDown as (event: unknown) => void)({
        key: "Enter",
        keyCode: 13,
        nativeEvent: { isComposing: false },
        preventDefault: () => {},
        stopPropagation: () => {},
        currentTarget: q<HTMLInputElement>('[data-apipool-vendor-field="label"]'),
        target: q<HTMLInputElement>('[data-apipool-vendor-field="label"]'),
      });
    });
    await flush();
    const renamePut = calls.find(
      (c) => c.method === "PUT" && c.url === "/_panel/api/v1/system/vendor-presets/user-ime00001",
    );
    expect(renamePut?.body).toEqual({ label: "IME改名完成" });
  });

  it("apiKey is retained on save failure (HTTP 500 and network throw) with an alert, so a long key need not be retyped", async () => {
    entriesState = [];
    await renderPage();
    await click('[data-apipool-action="create"]');
    await typeField(field("name"), "Retained Key Entry");
    await typeField(field("apiKey"), "sk-long-retained-key-1234");

    saveShouldFail = true;
    await click('[data-apipool-action="save"]');
    expect(page.container.ownerDocument.querySelector('[data-apipool-dialog="entry-form"]')).not.toBeNull();
    expect(field("apiKey").value).toBe("sk-long-retained-key-1234");
    const alert500 = page.container.ownerDocument.querySelector('[data-apipool-form-error="1"][role="alert"]');
    expect(alert500).not.toBeNull();
    expect(alert500!.textContent).toContain("pool save boom");

    saveShouldFail = false;
    saveShouldThrow = true;
    await click('[data-apipool-action="save"]');
    expect(page.container.ownerDocument.querySelector('[data-apipool-dialog="entry-form"]')).not.toBeNull();
    expect(field("apiKey").value).toBe("sk-long-retained-key-1234");
    const alertNet = page.container.ownerDocument.querySelector('[data-apipool-form-error="1"][role="alert"]');
    expect(alertNet).not.toBeNull();
    expect(alertNet!.textContent).toContain("network down pool-save");
  });

  it("apiKey is empty after closing the dialog (cancel/close-dialog) and reopening create or edit", async () => {
    entriesState = [
      makeEntry({ id: "pool-a", name: "Pool A" }),
      makeEntry({ id: "pool-b", name: "Pool B" }),
    ];
    await renderPage();

    // 新建中填 key 后点「取消」关闭 → 再开新建必须为空
    await click('[data-apipool-action="create"]');
    await typeField(field("apiKey"), "sk-cancelled-create-key");
    await click('[data-apipool-action="cancel"]');
    expect(page.container.ownerDocument.querySelector('[data-apipool-dialog="entry-form"]')).toBeNull();
    await click('[data-apipool-action="create"]');
    expect(field("apiKey").value).toBe("");

    // 新建中填 key 后点「关闭」关闭 → 改开编辑必须为空
    await typeField(field("apiKey"), "sk-closed-create-key");
    await click('[data-apipool-action="close-dialog"]');
    expect(page.container.ownerDocument.querySelector('[data-apipool-dialog="entry-form"]')).toBeNull();
    await click('[data-apipool-action="edit"][data-apipool-entry-id="pool-a"]');
    expect(field("apiKey").value).toBe("");

    // 编辑中填 key 后点「关闭」关闭 → 再开同一编辑必须为空
    await typeField(field("apiKey"), "sk-edit-a-key");
    await click('[data-apipool-action="close-dialog"]');
    expect(page.container.ownerDocument.querySelector('[data-apipool-dialog="entry-form"]')).toBeNull();
    await click('[data-apipool-action="edit"][data-apipool-entry-id="pool-a"]');
    expect(field("apiKey").value).toBe("");

    // 编辑中填 key 后点「取消」关闭 → 再开新建必须为空
    await typeField(field("apiKey"), "sk-edit-cancel-key");
    await click('[data-apipool-action="cancel"]');
    expect(page.container.ownerDocument.querySelector('[data-apipool-dialog="entry-form"]')).toBeNull();
    await click('[data-apipool-action="create"]');
    expect(field("apiKey").value).toBe("");
  });

  it("apiKey is empty when switching entries (edit A -> edit B, create after edit, edit after create)", async () => {
    entriesState = [
      makeEntry({ id: "pool-a", name: "Pool A" }),
      makeEntry({ id: "pool-b", name: "Pool B" }),
    ];
    await renderPage();

    // 编辑 A 填 key → 关闭切到编辑 B：key 必须为空且名称为 B
    await click('[data-apipool-action="edit"][data-apipool-entry-id="pool-a"]');
    expect(field("name").value).toBe("Pool A");
    await typeField(field("apiKey"), "sk-a-secret-key");
    await click('[data-apipool-action="close-dialog"]');
    await click('[data-apipool-action="edit"][data-apipool-entry-id="pool-b"]');
    expect(field("name").value).toBe("Pool B");
    expect(field("apiKey").value).toBe("");

    // 编辑 B 填 key → 关闭切到新建：key 必须为空且名称为空
    await typeField(field("apiKey"), "sk-b-secret-key");
    await click('[data-apipool-action="cancel"]');
    await click('[data-apipool-action="create"]');
    expect(field("name").value).toBe("");
    expect(field("apiKey").value).toBe("");

    // 新建填 key → 关闭切到编辑 A：key 必须为空
    await typeField(field("apiKey"), "sk-create-secret-key");
    await click('[data-apipool-action="close-dialog"]');
    await click('[data-apipool-action="edit"][data-apipool-entry-id="pool-a"]');
    expect(field("name").value).toBe("Pool A");
    expect(field("apiKey").value).toBe("");
  });

  it("pi builtin variants show Pi built-in endpoint in the form, allow a custom pi url, and save without a missing-url error (C676/C677/I-331)", async () => {
    page.window.localStorage.setItem("ovis:settings", JSON.stringify({ language: "zh" }));
    entriesState = [];
    await renderPage();

    const cases = [
      { vendorId: "opencode", endpointId: "go", name: "OC Pi Builtin" },
      { vendorId: "glm", endpointId: "coding-cn", name: "GLM Pi Builtin" },
      { vendorId: "kimi", endpointId: "coding-cn", name: "Kimi Pi Builtin" },
      { vendorId: "deepseek", endpointId: "official", name: "DeepSeek Pi Builtin" },
    ] as const;

    for (const [index, c] of cases.entries()) {
      await click('[data-apipool-action="create"]');
      await changeSelect(selectField("vendorId"), c.vendorId);
      expect(selectField("endpointId").value).toBe(c.endpointId);

      // pi 预设预览：自带地址文案可见（非空白），pi 地址输入为空且可填写自定义地址，
      // 且不出现缺失接入地址类拦截（新建表单本无不兼容警告）。
      const builtin = page.container.ownerDocument.querySelector('[data-apipool-pi-builtin="1"]')!;
      expect(builtin).not.toBeNull();
      expect(builtin.textContent ?? "").toContain("使用 pi 自带地址");
      const piInput = q<HTMLInputElement>('[data-apipool-preset-url="pi"]');
      expect(piInput.value).toBe("");
      expect(piInput.readOnly).toBe(false);
      expect(page.container.ownerDocument.querySelector('[data-apipool-incompatible-warning="1"]')).toBeNull();

      if (index === 0) {
        // 自定义 pi 地址（中转/代理）：填写后以自定义地址为准（自带地址文案隐藏），并随保存提交。
        await typeField(piInput, "https://relay.example.test/pi/v1");
        expect(q<HTMLInputElement>('[data-apipool-preset-url="pi"]').value).toBe(
          "https://relay.example.test/pi/v1",
        );
        expect(page.container.ownerDocument.querySelector('[data-apipool-pi-builtin="1"]')).toBeNull();
      }

      await typeField(field("name"), c.name);
      await typeField(field("apiKey"), `sk-${c.vendorId}-builtin`);
      await click('[data-apipool-action="save"]');

      const post = calls.filter((call) => call.method === "POST" && call.url === "/_panel/api/v1/api-pool").at(-1)!;
      expect(post).toBeDefined();
      expect(post.body?.vendorId).toBe(c.vendorId);
      expect(post.body?.endpointId).toBe(c.endpointId);
      if (index === 0) {
        expect(post.body?.customUrls).toEqual({ openai: "https://relay.example.test/pi/v1" });
      } else {
        expect(post.body?.customUrls).toBeNull();
      }
      expect(page.container.ownerDocument.querySelector('[data-apipool-dialog="entry-form"]')).toBeNull();
      expect(page.container.ownerDocument.body.textContent ?? "").toContain(c.name);
      // 列表条目同样显示「使用 pi 自带地址」。
      expect(page.container.ownerDocument.body.textContent ?? "").toContain("使用 pi 自带地址");
    }

    // 后端下发的 piNativeBuiltin / providerId 在条目归一化时透传保留（自带地址判定用）。
    const normalized = normalizeApiPoolEntry({
      id: "pool-pi-1",
      vendorId: "opencode",
      endpointId: "go",
      provider: "opencode-go",
      provider_id: "opencode-go",
      pi_native_builtin: true,
    });
    expect(normalized?.providerId).toBe("opencode-go");
    expect(normalized?.piNativeBuiltin).toBe(true);
  });

  it("editing a pi-bound entry to a Pi-builtin variant shows no missing-url warning and saves (C676/I-331)", async () => {
    page.window.localStorage.setItem("ovis:settings", JSON.stringify({ language: "zh" }));
    entriesState = [
      makeEntry({
        id: "pi-bound-1",
        name: "Pi Bound Entry",
        vendorId: "custom",
        endpointId: "manual",
        provider: "custom",
        baseUrl: "https://relay.example.test/v1",
        customUrls: { openai: "https://relay.example.test/v1" },
        boundAgents: ["pi"],
      }),
    ];
    await renderPage();
    await click('[data-apipool-action="edit"][data-apipool-entry-id="pi-bound-1"]');
    // 初始 custom 且含 openai 地址，无不兼容警告。
    expect(page.container.ownerDocument.querySelector('[data-apipool-incompatible-warning="1"]')).toBeNull();

    // 切换到四个 Pi 自带变体：pi 绑定虽无地址但 piNativeBuiltin 为真，不得判为不兼容，
    // 且预置预览显示「使用 pi 自带地址」而非空白输入框。
    for (const [vendorId, endpointId] of [
      ["opencode", "go"],
      ["glm", "coding-cn"],
      ["kimi", "coding-cn"],
      ["deepseek", "official"],
    ] as const) {
      await changeSelect(selectField("vendorId"), vendorId);
      expect(selectField("endpointId").value).toBe(endpointId);
      expect(page.container.ownerDocument.querySelector('[data-apipool-incompatible-warning="1"]')).toBeNull();
      expect(
        page.container.ownerDocument.querySelector('[data-apipool-pi-builtin="1"]')?.textContent ?? "",
      ).toContain("使用 pi 自带地址");
      expect(q<HTMLInputElement>('[data-apipool-preset-url="pi"]').value).toBe("");
    }

    await typeField(field("name"), "Pi Bound Renamed");
    await click('[data-apipool-action="save"]');
    const put = calls.find((call) => call.method === "PUT" && call.url === "/_panel/api/v1/api-pool/pi-bound-1");
    expect(put).toBeDefined();
    expect(page.container.ownerDocument.querySelector('[data-apipool-dialog="entry-form"]')).toBeNull();
  });

  it("create mode hides hidden pay-as-you-go variants for glm/volcengine and keeps deepseek official (C678/D-068)", async () => {
    entriesState = [];
    await renderPage();
    await click('[data-apipool-action="create"]');

    // glm：只列 Coding 套餐，默认选中首个可见变体
    expect([...selectField("endpointId").querySelectorAll("option")].map((o) => o.value)).toEqual([
      "coding-cn",
      "coding-global",
    ]);
    expect(selectField("endpointId").value).toBe("coding-cn");

    // volcengine：只列 agent-plan/coding-plan（不含 payg），默认首个可见
    await changeSelect(selectField("vendorId"), "volcengine");
    expect([...selectField("endpointId").querySelectorAll("option")].map((o) => o.value)).toEqual([
      "agent-plan",
      "coding-plan",
    ]);
    expect(selectField("endpointId").value).toBe("agent-plan");

    // deepseek 例外：只有按量 official，仍列出
    await changeSelect(selectField("vendorId"), "deepseek");
    expect([...selectField("endpointId").querySelectorAll("option")].map((o) => o.value)).toEqual(["official"]);
    expect(selectField("endpointId").value).toBe("official");

    // C683：kimi 新增只留唯一可见选项 coding-cn（标签 Coding Plan），隐藏 coding-global
    await changeSelect(selectField("vendorId"), "kimi");
    expect([...selectField("endpointId").querySelectorAll("option")].map((o) => o.value)).toEqual(["coding-cn"]);
    expect(selectField("endpointId").value).toBe("coding-cn");
    expect(selectField("endpointId").querySelector('option[value="coding-cn"]')?.textContent).toBe("Coding Plan");

    // 切回 glm 默认仍为首个可见变体
    await changeSelect(selectField("vendorId"), "glm");
    expect(selectField("endpointId").value).toBe("coding-cn");
    expect([...selectField("endpointId").querySelectorAll("option")].map((o) => o.value)).toEqual([
      "coding-cn",
      "coding-global",
    ]);
  });

  it("normalizeVendorPreset passes through hidden as Boolean(raw.hidden) with default false (C678)", () => {
    const preset = normalizeVendorPreset({
      id: "glm",
      label: "智谱 GLM",
      variants: [
        { id: "paas-cn", label: "按量 PaaS 国内", hidden: true },
        { id: "coding-cn", label: "Coding Plan 国内" },
      ],
    });
    expect(preset?.variants.map((v) => [v.id, v.hidden])).toEqual([
      ["paas-cn", true],
      ["coding-cn", false],
    ]);
  });

  it("editing an existing glm/paas-cn entry shows it in the list, keeps it selected in edit (incl. switch away/back) and saves (C678/D-068)", async () => {
    entriesState = [
      makeEntry({
        id: "glm-payg-1",
        name: "GLM PAAS Entry",
        vendorId: "glm",
        endpointId: "paas-cn",
        provider: "glm",
        models: ["glm-5.4"],
      }),
    ];
    await renderPage();

    // 列表照常展示（含端点标签）
    const listText = page.container.ownerDocument.body.textContent ?? "";
    expect(listText).toContain("GLM PAAS Entry");
    expect(listText).toContain("PaaS Pay-as-you-go (China)");

    await click('[data-apipool-action="edit"][data-apipool-entry-id="glm-payg-1"]');
    expect(selectField("endpointId").value).toBe("paas-cn");
    // 原 hidden 变体保留在下拉框中（另一 hidden paas-global 仍隐藏）；billingNote 照常
    expect([...selectField("endpointId").querySelectorAll("option")].map((o) => o.value)).toEqual([
      "coding-cn",
      "coding-global",
      "paas-cn",
    ]);
    expect(page.container.ownerDocument.body.textContent ?? "").toContain("标准按量计费（非 Coding Plan 套餐）");

    // 从原按量变体切走：原 endpointId 仍可见，可切回
    await changeSelect(selectField("endpointId"), "coding-cn");
    expect([...selectField("endpointId").querySelectorAll("option")].map((o) => o.value)).toContain("paas-cn");
    await changeSelect(selectField("endpointId"), "paas-cn");
    expect(selectField("endpointId").value).toBe("paas-cn");

    // 切供应商离开再切回：原 hidden 变体仍不丢（默认选首个可见变体，可再选回原变体）
    await changeSelect(selectField("vendorId"), "deepseek");
    expect(selectField("endpointId").value).toBe("official");
    await changeSelect(selectField("vendorId"), "glm");
    expect(selectField("endpointId").value).toBe("coding-cn");
    expect([...selectField("endpointId").querySelectorAll("option")].map((o) => o.value)).toContain("paas-cn");
    await changeSelect(selectField("endpointId"), "paas-cn");

    await typeField(field("name"), "GLM PAAS Renamed");
    await click('[data-apipool-action="save"]');
    const put = calls.find((c) => c.method === "PUT" && c.url === "/_panel/api/v1/api-pool/glm-payg-1");
    expect(put).toBeDefined();
    expect(put!.body?.vendorId).toBe("glm");
    expect(put!.body?.endpointId).toBe("paas-cn");
    expect(put!.body?.name).toBe("GLM PAAS Renamed");
    expect(page.container.ownerDocument.querySelector('[data-apipool-dialog="entry-form"]')).toBeNull();
    expect(page.container.ownerDocument.body.textContent ?? "").toContain("GLM PAAS Renamed");
  });

  it("editing an existing volcengine/payg entry shows it in the list, keeps it selected in edit and saves (C678/D-068)", async () => {
    entriesState = [
      makeEntry({
        id: "vol-payg-1",
        name: "Volc PAYG Entry",
        vendorId: "volcengine",
        endpointId: "payg",
        provider: "volcengine",
        baseUrl: "https://ark.cn-beijing.volces.com/api/v3",
        models: ["doubao-seed-2-1-pro-260915"],
      }),
    ];
    await renderPage();

    const listText = page.container.ownerDocument.body.textContent ?? "";
    expect(listText).toContain("Volc PAYG Entry");
    expect(listText).toContain("Ark Pay-as-you-go");

    await click('[data-apipool-action="edit"][data-apipool-entry-id="vol-payg-1"]');
    expect(selectField("endpointId").value).toBe("payg");
    expect([...selectField("endpointId").querySelectorAll("option")].map((o) => o.value)).toEqual([
      "agent-plan",
      "coding-plan",
      "payg",
    ]);

    // 切走再切回仍保留原 hidden 变体（当前选中/原 endpointId 保活）
    await changeSelect(selectField("endpointId"), "agent-plan");
    expect([...selectField("endpointId").querySelectorAll("option")].map((o) => o.value)).toContain("payg");
    await changeSelect(selectField("endpointId"), "payg");
    expect(selectField("endpointId").value).toBe("payg");

    await typeField(field("name"), "Volc PAYG Renamed");
    await click('[data-apipool-action="save"]');
    const put = calls.find((c) => c.method === "PUT" && c.url === "/_panel/api/v1/api-pool/vol-payg-1");
    expect(put).toBeDefined();
    expect(put!.body?.vendorId).toBe("volcengine");
    expect(put!.body?.endpointId).toBe("payg");
    expect(put!.body?.name).toBe("Volc PAYG Renamed");
    expect(page.container.ownerDocument.querySelector('[data-apipool-dialog="entry-form"]')).toBeNull();
    expect(page.container.ownerDocument.body.textContent ?? "").toContain("Volc PAYG Renamed");
  });

  it("localizes built-in vendor and variant names in English vs Chinese without Domestic/Overseas (I-335)", async () => {
    // 1. Unit check across all built-in presets
    for (const preset of VENDOR_PRESETS) {
      const enVendor = localizedVendorLabel(preset, "en-US");
      const zhVendor = localizedVendorLabel(preset, "zh-CN");
      expect(enVendor).not.toMatch(/Domestic|Overseas/i);
      expect(enVendor).not.toMatch(/[\u4e00-\u9fff]/);
      expect(zhVendor).toBe(preset.label);
      for (const variant of preset.variants) {
        const enVariant = localizedVendorLabel(variant, "en-US", preset.id);
        const zhVariant = localizedVendorLabel(variant, "zh-CN", preset.id);
        expect(enVariant).not.toMatch(/Domestic|Overseas/i);
        expect(enVariant).not.toMatch(/[\u4e00-\u9fff]/);
        expect(zhVariant).toBe(variant.label);
      }
    }
    expect(localizedVendorLabel({ id: "glm", label: "智谱 GLM" }, "en-US")).toBe("Zhipu GLM");
    expect(localizedVendorLabel({ id: "coding-cn", label: "Coding Plan 国内" }, "en-US", "glm")).toBe("Coding Plan (China)");
    expect(localizedVendorLabel({ id: "coding-global", label: "Coding Plan 国际" }, "en-US", "glm")).toBe("Coding Plan (Global)");
    expect(localizedVendorLabel({ id: "volcengine", label: "火山引擎" }, "en-US")).toBe("Volcengine"); expect(localizedVendorLabel({ id: "commandcode", label: "Command Code" }, "en-US")).toBe("Command Code"); expect(localizedVendorLabel({ id: "goat", label: "GOAT 及以上" }, "en-US", "commandcode")).toBe("GOAT & above"); expect(localizedVendorLabel({ id: "goat", label: "GOAT 及以上" }, "zh-CN", "commandcode")).toBe("GOAT 及以上");
    expect(localizedVendorLabel({ id: "glm", label: "智谱 GLM" }, "zh-CN")).toBe("智谱 GLM");
    expect(localizedVendorLabel({ id: "coding-cn", label: "Coding Plan 国内" }, "zh-CN", "glm")).toBe("Coding Plan 国内");

    // 2. Backend labelEn override respected via normalizeVendorPreset
    const parsed = normalizeVendorPreset({
      id: "glm",
      label: "智谱 GLM",
      labelEn: "Zhipu GLM Custom",
      shortLabel: "智谱 GLM",
      shortLabelEn: "Zhipu GLM",
      variants: [
        { id: "coding-cn", label: "Coding Plan 国内", labelEn: "Coding Plan (China)" },
      ],
    });
    expect(parsed?.labelEn).toBe("Zhipu GLM Custom");
    expect(parsed?.variants[0]?.labelEn).toBe("Coding Plan (China)");

    // 3. UI renders English names in default en-US locale (no Chinese vendor/variant names)
    entriesState = [
      makeEntry({ id: "en-glm", name: "My GLM Key", vendorId: "glm", endpointId: "coding-cn" }),
    ];
    await renderPage();
    const text = page.container.ownerDocument.body.textContent ?? "";
    expect(text).toContain("Zhipu GLM");
    expect(text).toContain("Coding Plan (China)");
    expect(text).not.toContain("智谱 GLM");
    expect(text).not.toContain("Coding Plan 国内");
    expect(text).not.toMatch(/Domestic|Overseas/i);
  });

  it("has zero inline style attributes in the page tsx and zero hard-coded colors in apipool.css", () => {
    const tsxSource = readFileSync(new URL("./CodingHubApiPoolPage.tsx", import.meta.url), "utf8");
    expect(tsxSource).not.toMatch(/\bstyle\s*=/);

    const cssSource = readFileSync(new URL("./apipool.css", import.meta.url), "utf8");
    expect(cssSource).not.toMatch(/#[0-9a-fA-F]{3,8}\b|rgba?\s*\(/);
  });
});
