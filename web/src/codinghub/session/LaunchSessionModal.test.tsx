import { afterEach, beforeEach, describe, expect, it } from "bun:test";
import { readFileSync } from "node:fs";
import { join } from "node:path";
import { act, createElement } from "react";

import { openPage, type Page } from "../../lib/page.fixture.ts";
import { SettingsProvider } from "../../lib/settings.ts";
import type { CodingHubWorkspace } from "../sidebar/types.ts";
import { LaunchSessionModal, type OvisFallbackPayload } from "./LaunchSessionModal.tsx";
import {
  fetchLaunchModelCandidates,
  isNativeEnvAgent,
  NATIVE_ENV_AGENTS,
  nextLaunchInstanceName,
  parseExtraArgsInput,
} from "./api.ts";

const WS_PROJECT: CodingHubWorkspace = {
  id: "ws-proj",
  dir: "/tmp/demo/project/demo",
  name: "Demo Project",
  kind: "project",
  pinned: false,
  order: 0,
};

async function flush(ticks = 6): Promise<void> {
  for (let i = 0; i < ticks; i += 1) {
    await act(async () => {
      await new Promise((r) => setTimeout(r, 0));
    });
  }
}

describe("LaunchSessionModal (Stage 134 S4)", () => {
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

  const setSelectValue = async (sel: HTMLSelectElement, value: string) => {
    const proto = (page.window as unknown as { HTMLSelectElement: { prototype: HTMLSelectElement } }).HTMLSelectElement.prototype;
    await act(async () => {
      Object.getOwnPropertyDescriptor(proto, "value")!.set!.call(sel, value);
      sel.dispatchEvent(new page.window.Event("change", { bubbles: true }) as unknown as Event);
    });
  };

  it("increments instance names cleanly and parses quoted extra args", () => {
    expect(nextLaunchInstanceName("claude", [])).toBe("claude-1");
    expect(nextLaunchInstanceName("claude", ["claude-1", "claude-2"])).toBe("claude-3");
    expect(parseExtraArgsInput(`--verbose --note "hello world" '--flag=1'`)).toEqual([
      "--verbose",
      "--note",
      "hello world",
      "--flag=1",
    ]);
  });

  it("submits full launch payload to /_panel/api/v1/instances/launch and fetches 3-layer candidates", async () => {
    const requestedUrls: string[] = [];
    let launchBody = null as Record<string, unknown> | null;
    let launchedPane = "";

    const mockFetch = (async (input: RequestInfo | URL, init?: RequestInit) => {
      const url = typeof input === "string" ? input : input instanceof URL ? input.toString() : input.url;
      requestedUrls.push(url);
      if (url.includes("/_init/api/project")) {
        return { ok: true, status: 200, json: async () => ({ fullAccess: false }) };
      }
      if (url.includes("/_panel/api/v1/instances/launch")) {
        launchBody = JSON.parse(String(init?.body || "{}"));
        return { ok: true, status: 201, json: async () => ({ name: "claude-2", address: "t-new-42" }) };
      }
      if (url.includes("/_panel/api/v1/instances")) {
        return { ok: true, status: 200, json: async () => ([{ name: "claude-1" }]) };
      }
      if (url.includes("/_panel/api/v1/profiles?agent=claude")) {
        return {
          ok: true,
          status: 200,
          json: async () => ([
            { id: "p-sub", agent: "claude", name: "Work Sub", isHostDefault: false },
            { id: "p-native", agent: "claude", name: "Host Native", isHostDefault: true },
          ]),
        };
      }
      if (url.includes("/_panel/api/v1/profiles/p-native/runtime-settings")) {
        return {
          ok: true,
          status: 200,
          json: async () => ({
            availableModels: [{ id: "claude-haiku-4-5" }, { id: "claude-sonnet-5-5" }],
            capabilities: { supportsThinking: true, thinkingLevels: ["low", "medium", "high"] },
          }),
        };
      }
      if (url.includes("/_panel/api/v1/profiles?agent=pi")) {
        return { ok: true, status: 200, json: async () => ([{ id: "p-pi", agent: "pi", name: "Pi API" }]) };
      }
      if (url.includes("/_panel/api/v1/agents/pi/global-runtime-settings")) {
        return {
          ok: true,
          status: 200,
          json: async () => ({
            availableModels: [{ id: "opencode-go/muse-ember-1.1-free" }],
            capabilities: { supportsThinking: true, thinkingLevels: ["low", "high"] },
          }),
        };
      }
      return { ok: true, status: 200, json: async () => ({}) };
    }) as unknown as typeof fetch;

    // Transition open: false -> true must preserve React hook order
    await page.render(
      createElement(SettingsProvider, {
        children: createElement(LaunchSessionModal, {
          open: false,
          workspace: null,
          fetchImpl: mockFetch,
          onClose: () => {},
          onLaunched: (addr) => { launchedPane = addr; },
        }),
      }),
    );
    await page.render(
      createElement(SettingsProvider, {
        children: createElement(LaunchSessionModal, {
          open: true,
          workspace: WS_PROJECT,
          fetchImpl: mockFetch,
          onClose: () => {},
          onLaunched: (addr) => { launchedPane = addr; },
        }),
      }),
    );
    await flush();

    // Defaults to native profile (p-native), fullAccess=false from project roster, fetches profile runtime-settings
    const profileSel = document.querySelector<HTMLSelectElement>('[data-launch-profile="1"]')!;
    expect(profileSel.value).toBe("p-native");
    expect(requestedUrls.some((u) => u.includes("/_panel/api/v1/profiles/p-native/runtime-settings"))).toBe(true);
    const faCheckbox = document.querySelector<HTMLInputElement>('[data-launch-full-access="1"]')!;
    expect(faCheckbox.checked).toBe(false);

    // Fill temporary model, effort, extraArgs, initialPrompt and toggle fullAccess
    const modelSel = document.querySelector<HTMLSelectElement>('[data-launch-model="1"]')!;
    expect(modelSel.tagName).toBe("SELECT");
    const effortSel = document.querySelector<HTMLSelectElement>('[data-launch-effort="1"]')!;
    const extraInput = document.querySelector<HTMLInputElement>('[data-launch-extra-args="1"]')!;
    const promptInput = document.querySelector<HTMLTextAreaElement>('[data-launch-initial-prompt="1"]')!;

    await setSelectValue(modelSel, "claude-haiku-4-5");
    await setSelectValue(effortSel, "low");
    await act(async () => { faCheckbox.click(); });
    // C551: typing --model in extraArgs shows override hint immediately
    await page.type(extraInput, "--model opus");
    await flush();
    expect(document.querySelector('[data-launch-override-hint="1"]')?.textContent ?? "").toContain("model");
    await page.type(extraInput, "--verbose --foo=bar");
    await flush();
    expect(document.querySelector('[data-launch-override-hint="1"]')).toBeNull();
    await page.type(promptInput, "Hello from S4");
    await flush();

    const submitBtn = document.querySelector<HTMLButtonElement>('[data-launch-submit="1"]')!;
    await act(async () => { submitBtn.click(); });
    await flush();

    const capturedLaunchBody = launchBody as Record<string, unknown> | null;
    expect(capturedLaunchBody).toEqual({
      agent: "claude",
      profileId: "p-native",
      name: "claude-2",
      cwd: WS_PROJECT.dir,
      fullAccess: true,
      model: "claude-haiku-4-5",
      effort: "low",
      extraArgs: ["--verbose", "--foo=bar"],
      initialPrompt: "Hello from S4",
    });
    expect(launchedPane).toBe("t-new-42");

    // Switching to pi uses /agents/pi/global-runtime-settings (Layer 1)
    const agentSel = document.querySelector<HTMLSelectElement>('[data-launch-agent="1"]')!;
    await setSelectValue(agentSel, "pi");
    await flush();
    expect(requestedUrls.some((u) => u.includes("/_panel/api/v1/agents/pi/global-runtime-settings"))).toBe(true);
    // pi 是原生环境四家：账户下拉隐藏并显示原生环境说明
    expect(document.querySelector('[data-launch-profile="1"]')).toBeNull();
    expect(document.querySelector('[data-launch-native-env="1"]')).not.toBeNull();
  });

  it("I-321: model field is a native select with follow-default first option, no combobox, and --model hint in extra args", async () => {
    let launchBody = null as Record<string, unknown> | null;
    const mockFetch = (async (input: RequestInfo | URL, init?: RequestInit) => {
      const url = typeof input === "string" ? input : input instanceof URL ? input.toString() : input.url;
      if (url.includes("/_init/api/project")) {
        return { ok: true, status: 200, json: async () => ({ fullAccess: true }) };
      }
      if (url.includes("/_panel/api/v1/instances/launch")) {
        launchBody = JSON.parse(String(init?.body || "{}"));
        return { ok: true, status: 201, json: async () => ({ name: "claude-1", address: "t-new-1" }) };
      }
      if (url.includes("/_panel/api/v1/instances")) {
        return { ok: true, status: 200, json: async () => ([]) };
      }
      if (url.includes("/_panel/api/v1/profiles?agent=claude")) {
        return {
          ok: true,
          status: 200,
          json: async () => ([
            { id: "p-native", agent: "claude", name: "Host Native", isHostDefault: true },
          ]),
        };
      }
      if (url.includes("/_panel/api/v1/profiles/p-native/runtime-settings")) {
        return {
          ok: true,
          status: 200,
          json: async () => ({
            availableModels: [{ id: "claude-haiku-4-5" }, { id: "claude-sonnet-5-5" }],
            capabilities: { supportsThinking: true, thinkingLevels: ["low", "medium", "high"] },
          }),
        };
      }
      return { ok: true, status: 200, json: async () => ({}) };
    }) as unknown as typeof fetch;

    page.window.localStorage.setItem("ovis:settings", JSON.stringify({ language: "zh" }));
    await page.render(
      createElement(SettingsProvider, {
        children: createElement(LaunchSessionModal, {
          open: true,
          workspace: WS_PROJECT,
          fetchImpl: mockFetch,
          onClose: () => {},
          onLaunched: () => {},
        }),
      }),
    );
    await flush();

    // 纯选择：原生 <select class="select">，无 combobox 角色、无 datalist、不可手填
    const modelSel = document.querySelector<HTMLSelectElement>('[data-launch-model="1"]')!;
    expect(modelSel).not.toBeNull();
    expect(modelSel.tagName).toBe("SELECT");
    expect(modelSel.classList.contains("select")).toBe(true);
    expect(modelSel.getAttribute("role")).not.toBe("combobox");
    expect(document.querySelectorAll('[role="combobox"]').length).toBe(0);
    expect(document.querySelectorAll("datalist").length).toBe(0);

    const modelOptions = [...modelSel.querySelectorAll<HTMLOptionElement>("option")];
    expect(modelOptions.map((o) => o.value)).toEqual(["", "claude-haiku-4-5", "claude-sonnet-5-5"]);
    expect(modelOptions[0]!.textContent ?? "").toContain("跟随默认");
    expect(modelSel.value).toBe("");

    // 自定义参数下方说明文字写明列表外模型用 --model 传（360 宽不截断）
    const extraHint = document.querySelector<HTMLElement>('[data-launch-extra-args-hint="1"]')!;
    expect(extraHint).not.toBeNull();
    expect(extraHint.textContent ?? "").toContain("--model");

    // 默认（跟随默认）提交时不带 model
    const submitBtn = document.querySelector<HTMLButtonElement>('[data-launch-submit="1"]')!;
    await act(async () => { submitBtn.click(); });
    await flush();
    expect((launchBody as Record<string, unknown> | null)?.model).toBeUndefined();
    expect((launchBody as Record<string, unknown> | null)?.profileId).toBe("p-native");

    // 从列表中选择模型后提交该模型（弹窗 mock onClose 不卸载，可再次提交）
    await setSelectValue(modelSel, "claude-sonnet-5-5");
    await flush();
    expect(modelSel.value).toBe("claude-sonnet-5-5");
    await act(async () => { submitBtn.click(); });
    await flush();
    expect((launchBody as Record<string, unknown> | null)?.model).toBe("claude-sonnet-5-5");
  });

  it("falls back to Ovis host launch with notice when selected agent has zero panel profiles (C536)", async () => {
    let fallbackPayload: OvisFallbackPayload | null = null;
    const mockFetch = (async (input: RequestInfo | URL) => {
      const url = typeof input === "string" ? input : input instanceof URL ? input.toString() : input.url;
      if (url.includes("/_panel/api/v1/profiles")) {
        return { ok: true, status: 200, json: async () => ([]) };
      }
      if (url.includes("/_panel/api/v1/instances")) {
        return { ok: true, status: 200, json: async () => ([]) };
      }
      return { ok: true, status: 200, json: async () => ({}) };
    }) as unknown as typeof fetch;

    await page.render(
      createElement(SettingsProvider, {
        children: createElement(LaunchSessionModal, {
          open: true,
          workspace: WS_PROJECT,
          fetchImpl: mockFetch,
          onClose: () => {},
          onLaunched: () => {},
          onFallbackOvisLaunch: (payload) => { fallbackPayload = payload; },
        }),
      }),
    );
    await flush();

    const hint = document.querySelector('[data-launch-host-fallback-hint="1"]');
    expect(hint).not.toBeNull();
    const submitBtn = document.querySelector<HTMLButtonElement>('[data-launch-submit="1"]')!;
    expect(submitBtn.disabled).toBe(false);

    await act(async () => { submitBtn.click(); });
    await flush();
    expect(fallbackPayload).not.toBeNull();
    expect(fallbackPayload!.agent).toBe("claude");
    expect(fallbackPayload!.cwd).toBe(WS_PROJECT.dir);
  });

  it("prefers global launch-defaults over roster full_access and follows agent switching", async () => {
    const mockFetch = (async (input: RequestInfo | URL) => {
      const url = typeof input === "string" ? input : input instanceof URL ? input.toString() : input.url;
      if (url.includes("/_portal/api/launch-defaults")) {
        return {
          ok: true,
          status: 200,
          json: async () => ({
            agents: {
              claude: { fullAccess: false, extraArgs: "--verbose" },
              pi: { fullAccess: true, extraArgs: "--pi-flag" },
            },
          }),
        };
      }
      if (url.includes("/_init/api/project")) {
        // roster 与全局 claude 恰好相反，证明全局优先
        return { ok: true, status: 200, json: async () => ({ fullAccess: true }) };
      }
      if (url.includes("/_panel/api/v1/profiles")) {
        return { ok: true, status: 200, json: async () => ([]) };
      }
      if (url.includes("/_panel/api/v1/instances")) {
        return { ok: true, status: 200, json: async () => ([]) };
      }
      return { ok: true, status: 200, json: async () => ({}) };
    }) as unknown as typeof fetch;

    await page.render(
      createElement(SettingsProvider, {
        children: createElement(LaunchSessionModal, {
          open: true,
          workspace: WS_PROJECT,
          fetchImpl: mockFetch,
          onClose: () => {},
          onLaunched: () => {},
        }),
      }),
    );
    await flush();

    const faCheckbox = document.querySelector<HTMLInputElement>('[data-launch-full-access="1"]')!;
    const extraInput = document.querySelector<HTMLInputElement>('[data-launch-extra-args="1"]')!;
    expect(faCheckbox.checked).toBe(false);
    expect(extraInput.value).toBe("--verbose");

    // 用户单次修改后保留本次修改，不被回填覆盖
    await page.type(extraInput, "--custom");
    await flush();
    expect(extraInput.value).toBe("--custom");

    // 切换 agent 跟随该 agent 的全局默认值
    const agentSel = document.querySelector<HTMLSelectElement>('[data-launch-agent="1"]')!;
    await setSelectValue(agentSel, "pi");
    await flush();
    expect(faCheckbox.checked).toBe(true);
    expect(extraInput.value).toBe("--pi-flag");

    // 无全局设置的 agent 回落 roster full_access（true）+ 空 extraArgs
    await setSelectValue(agentSel, "codex");
    await flush();
    expect(faCheckbox.checked).toBe(true);
    expect(extraInput.value).toBe("");
  });

  it("falls back to roster full_access when no global launch-defaults entry exists", async () => {
    const mockFetch = (async (input: RequestInfo | URL) => {
      const url = typeof input === "string" ? input : input instanceof URL ? input.toString() : input.url;
      if (url.includes("/_portal/api/launch-defaults")) {
        return { ok: false, status: 404, json: async () => ({}) };
      }
      if (url.includes("/_init/api/project")) {
        return { ok: true, status: 200, json: async () => ({ fullAccess: false }) };
      }
      if (url.includes("/_panel/api/v1/profiles")) {
        return { ok: true, status: 200, json: async () => ([]) };
      }
      if (url.includes("/_panel/api/v1/instances")) {
        return { ok: true, status: 200, json: async () => ([]) };
      }
      return { ok: true, status: 200, json: async () => ({}) };
    }) as unknown as typeof fetch;

    await page.render(
      createElement(SettingsProvider, {
        children: createElement(LaunchSessionModal, {
          open: true,
          workspace: WS_PROJECT,
          fetchImpl: mockFetch,
          onClose: () => {},
          onLaunched: () => {},
        }),
      }),
    );
    await flush();

    const faCheckbox = document.querySelector<HTMLInputElement>('[data-launch-full-access="1"]')!;
    const extraInput = document.querySelector<HTMLInputElement>('[data-launch-extra-args="1"]')!;
    expect(faCheckbox.checked).toBe(false);
    expect(extraInput.value).toBe("");
  });

  it("claude account dropdown lists native, replicas and only the mounted API entry; launch uses mountedProfileId", async () => {
    const requestedUrls: string[] = [];
    let launchBody = null as Record<string, unknown> | null;
    const mockFetch = (async (input: RequestInfo | URL, init?: RequestInit) => {
      const url = typeof input === "string" ? input : input instanceof URL ? input.toString() : input.url;
      requestedUrls.push(url);
      if (url.includes("/_panel/api/v1/agents/claude/api-environment")) {
        return {
          ok: true,
          status: 200,
          json: async () => ({
            agent: "claude",
            mountedProfileId: "api-mounted",
            mountedName: "挂载显示名",
            sessions: [],
          }),
        };
      }
      if (url.includes("/_panel/api/v1/instances/launch")) {
        launchBody = JSON.parse(String(init?.body || "{}"));
        return { ok: true, status: 201, json: async () => ({ name: "claude-1", address: "t-api-1" }) };
      }
      if (url.includes("/_panel/api/v1/instances")) {
        return { ok: true, status: 200, json: async () => ([]) };
      }
      if (url.includes("/_panel/api/v1/profiles?agent=claude")) {
        return {
          ok: true,
          status: 200,
          json: async () => ([
            { id: "api-unmounted", agent: "claude", name: "未挂载API卡", authKind: "api_key" },
            { id: "p-sub", agent: "claude", name: "Work Sub", authKind: "oauth" },
            { id: "p-native", agent: "claude", name: "Host Native", isHostDefault: true, authKind: "oauth" },
            { id: "api-mounted", agent: "claude", name: "Mounted Profile Name", authKind: "api_key" },
          ]),
        };
      }
      if (url.includes("/_init/api/project")) {
        return { ok: true, status: 200, json: async () => ({ fullAccess: true }) };
      }
      return { ok: true, status: 200, json: async () => ({}) };
    }) as unknown as typeof fetch;

    page.window.localStorage.setItem("ovis:settings", JSON.stringify({ language: "zh" }));
    await page.render(
      createElement(SettingsProvider, {
        children: createElement(LaunchSessionModal, {
          open: true,
          workspace: WS_PROJECT,
          fetchImpl: mockFetch,
          onClose: () => {},
          onLaunched: () => {},
        }),
      }),
    );
    await flush();

    expect(requestedUrls.some((u) => u.includes("/_panel/api/v1/agents/claude/api-environment"))).toBe(true);
    const profileSel = document.querySelector<HTMLSelectElement>('[data-launch-profile="1"]')!;
    const options = [...profileSel.querySelectorAll<HTMLOptionElement>("option")];
    expect(options.map((o) => o.value)).toEqual(["p-native", "p-sub", "api-mounted"]);
    expect(options.map((o) => o.value)).not.toContain("api-unmounted");
    expect(profileSel.textContent ?? "").not.toContain("未挂载API卡");
    const apiOption = options.find((o) => o.value === "api-mounted")!;
    expect((apiOption.textContent ?? "").trim()).toBe("API（当前：挂载显示名）");
    expect(apiOption.disabled).toBe(false);
    expect(profileSel.value).toBe("p-native");

    await setSelectValue(profileSel, "api-mounted");
    await flush();
    const submitBtn = document.querySelector<HTMLButtonElement>('[data-launch-submit="1"]')!;
    await act(async () => { submitBtn.click(); });
    await flush();
    expect((launchBody as Record<string, unknown> | null)?.profileId).toBe("api-mounted");
    expect((launchBody as Record<string, unknown> | null)?.agent).toBe("claude");
  });

  it("codex account dropdown shows a disabled unmounted API option and hides api_key entries", async () => {
    const requestedUrls: string[] = [];
    const mockFetch = (async (input: RequestInfo | URL) => {
      const url = typeof input === "string" ? input : input instanceof URL ? input.toString() : input.url;
      requestedUrls.push(url);
      if (url.includes("/_panel/api/v1/agents/codex/api-environment")) {
        return { ok: false, status: 404, json: async () => ({ error: "not found" }) };
      }
      if (url.includes("/_panel/api/v1/profiles?agent=codex")) {
        return {
          ok: true,
          status: 200,
          json: async () => ([
            { id: "c-native", agent: "codex", name: "Codex Native", isHostDefault: true, authKind: "oauth" },
            { id: "c-copy", agent: "codex", name: "Codex Copy", authKind: "oauth" },
            { id: "c-api-1", agent: "codex", name: "Codex API 卡", authKind: "api_key" },
          ]),
        };
      }
      if (url.includes("/_panel/api/v1/instances")) {
        return { ok: true, status: 200, json: async () => ([]) };
      }
      if (url.includes("/_init/api/project")) {
        return { ok: true, status: 200, json: async () => ({ fullAccess: true }) };
      }
      return { ok: true, status: 200, json: async () => ({}) };
    }) as unknown as typeof fetch;

    page.window.localStorage.setItem("ovis:settings", JSON.stringify({ language: "zh" }));
    await page.render(
      createElement(SettingsProvider, {
        children: createElement(LaunchSessionModal, {
          open: true,
          workspace: WS_PROJECT,
          initialAgent: "codex",
          fetchImpl: mockFetch,
          onClose: () => {},
          onLaunched: () => {},
        }),
      }),
    );
    await flush();

    expect(requestedUrls.some((u) => u.includes("/_panel/api/v1/agents/codex/api-environment"))).toBe(true);
    const profileSel = document.querySelector<HTMLSelectElement>('[data-launch-profile="1"]')!;
    const options = [...profileSel.querySelectorAll<HTMLOptionElement>("option")];
    expect(options.map((o) => o.value)).toEqual(["c-native", "c-copy", ""]);
    expect(options.map((o) => o.value)).not.toContain("c-api-1");
    const apiOption = options[options.length - 1]!;
    expect((apiOption.textContent ?? "").trim()).toBe("API（未挂载，请先在设置 → Agent 中挂载）");
    expect(apiOption.disabled).toBe(true);
    expect(profileSel.value).toBe("c-native");
  });

  it("S7: launch agents follow display order, hide not-installed, and switch away from a filtered initial agent", async () => {
    const mockFetch = (async (input: RequestInfo | URL, _init?: RequestInit) => {
      const url = typeof input === "string" ? input : input instanceof URL ? input.toString() : input.url;
      if (url.includes("/_panel/api/v1/system/engines")) {
        return {
          ok: true, status: 200,
          json: async () => ({
            engines: {
              claude: { installed: true }, codex: { installed: false },
              antigravity: { installed: true }, kimi: { installed: true },
              opencode: { installed: true }, pi: { installed: true }, omp: { installed: true },
            },
          }),
        };
      }
      if (url.includes("/_panel/api/v1/profiles?agent=claude")) {
        return { ok: true, status: 200, json: async () => ([{ id: "p-claude", agent: "claude", name: "Claude Acct" }]) };
      }
      return { ok: true, status: 200, json: async () => ({}) };
    }) as unknown as typeof fetch;

    await page.render(
      createElement(SettingsProvider, {
        children: createElement(LaunchSessionModal, {
          open: true,
          workspace: WS_PROJECT,
          initialAgent: "codex",
          fetchImpl: mockFetch,
          onClose: () => {},
          onLaunched: () => {},
        }),
      }),
    );
    await flush(12);

    const agentSel = document.querySelector<HTMLSelectElement>('[data-launch-agent="1"]')!;
    const values = [...agentSel.querySelectorAll<HTMLOptionElement>("option")].map((o) => o.value);
    expect(values).toEqual(["claude", "antigravity", "kimi", "opencode", "pi", "omp", "copilot"]);
    expect(agentSel.value).toBe("claude");
  });

  it("S7: launch agents keep full display-ordered list when engines probe fails", async () => {
    const mockFetch = (async (input: RequestInfo | URL, _init?: RequestInit) => {
      const url = typeof input === "string" ? input : input instanceof URL ? input.toString() : input.url;
      if (url.includes("/_panel/api/v1/system/engines")) {
        return { ok: false, status: 500, json: async () => ({ error: "boom" }) };
      }
      return { ok: true, status: 200, json: async () => ({}) };
    }) as unknown as typeof fetch;

    await page.render(
      createElement(SettingsProvider, {
        children: createElement(LaunchSessionModal, {
          open: true,
          workspace: WS_PROJECT,
          initialAgent: "claude",
          fetchImpl: mockFetch,
          onClose: () => {},
          onLaunched: () => {},
        }),
      }),
    );
    await flush(12);

    const agentSel = document.querySelector<HTMLSelectElement>('[data-launch-agent="1"]')!;
    const values = [...agentSel.querySelectorAll<HTMLOptionElement>("option")].map((o) => o.value);
    expect(values).toEqual(["claude", "codex", "antigravity", "kimi", "opencode", "pi", "omp", "copilot"]);
  });

  it("I-321: unlisted partial model gpt-6 goes via --model extra arg, not the pure model select", async () => {
    let launchBody = null as Record<string, unknown> | null;
    const mockFetch = (async (input: RequestInfo | URL, init?: RequestInit) => {
      const url = typeof input === "string" ? input : input instanceof URL ? input.toString() : input.url;
      if (url.includes("/_init/api/project")) {
        return { ok: true, status: 200, json: async () => ({ fullAccess: true }) };
      }
      if (url.includes("/_panel/api/v1/instances/launch")) {
        launchBody = JSON.parse(String(init?.body || "{}"));
        return { ok: true, status: 201, json: async () => ({ name: "claude-1", address: "t-new-1" }) };
      }
      if (url.includes("/_panel/api/v1/instances")) {
        return { ok: true, status: 200, json: async () => ([]) };
      }
      if (url.includes("/_panel/api/v1/profiles?agent=claude")) {
        return {
          ok: true,
          status: 200,
          json: async () => ([
            { id: "p-native", agent: "claude", name: "Host Native", isHostDefault: true },
          ]),
        };
      }
      if (url.includes("/_panel/api/v1/profiles/p-native/runtime-settings")) {
        return {
          ok: true,
          status: 200,
          json: async () => ({
            availableModels: [{ id: "gpt-6-sol" }, { id: "gpt-6-pro" }],
            capabilities: { supportsThinking: true, thinkingLevels: ["low", "medium", "high"] },
          }),
        };
      }
      return { ok: true, status: 200, json: async () => ({}) };
    }) as unknown as typeof fetch;

    await page.render(
      createElement(SettingsProvider, {
        children: createElement(LaunchSessionModal, {
          open: true,
          workspace: WS_PROJECT,
          fetchImpl: mockFetch,
          onClose: () => {},
          onLaunched: () => {},
        }),
      }),
    );
    await flush();

    // 模型框是纯 <select>：只有「跟随默认」与完整候选，没有可手填的部分匹配值
    const modelSel = document.querySelector<HTMLSelectElement>('[data-launch-model="1"]')!;
    expect(modelSel.tagName).toBe("SELECT");
    expect([...modelSel.querySelectorAll<HTMLOptionElement>("option")].map((o) => o.value)).toEqual([
      "",
      "gpt-6-sol",
      "gpt-6-pro",
    ]);
    expect(modelSel.value).toBe("");

    // 列表外模型改走自定义参数 --model <名称>
    const extraInput = document.querySelector<HTMLInputElement>('[data-launch-extra-args="1"]')!;
    await page.type(extraInput, "--model gpt-6");
    await flush();

    const submitBtn = document.querySelector<HTMLButtonElement>('[data-launch-submit="1"]')!;
    await act(async () => {
      submitBtn.click();
    });
    await flush();
    const body = launchBody as Record<string, unknown> | null;
    expect(body?.model).toBeUndefined();
    expect(body?.extraArgs).toEqual(["--model", "gpt-6"]);
  });

  it("C645-1: 窄屏模型/思考行 minmax(0,1fr) 可收缩、480px 以下切单列，combobox 与 Portal 钳制在视口内", () => {
    const launchCss = readFileSync(
      join(import.meta.dir, "LaunchSessionModal.css"),
      "utf8",
    );
    expect(launchCss).toContain("minmax(0, 1fr)");
    expect(launchCss).toContain("@media (max-width: 480px)");
    expect(launchCss).toContain("min-width: 0");
    expect(launchCss).toContain("max-width: 100%");
    expect(launchCss).toContain("box-sizing: border-box");

    const launchTsx = readFileSync(
      join(import.meta.dir, "LaunchSessionModal.tsx"),
      "utf8",
    );
    // 不再用固定 150px/180px 内联 flex 基准把窄屏顶出横向滚动条
    expect(launchTsx).not.toContain('flex: "0 0 150px"');
    expect(launchTsx).not.toContain('flex: "1 1 180px"');

    const uiCss = readFileSync(
      join(import.meta.dir, "..", "settings", "ui", "ui.css"),
      "utf8",
    );
    expect(uiCss).toContain(".ch-combobox-control");
    expect(uiCss).toContain("width: 100%");
    expect(uiCss).toContain("max-width: 100%");
    expect(uiCss).toContain("max-width: calc(100vw - 16px)");

    const comboTsx = readFileSync(
      join(import.meta.dir, "..", "settings", "ui", "ModelCombobox.tsx"),
      "utf8",
    );
    // Portal left/width 严格钳制 [8, viewportWidth - 8]
    expect(comboTsx).toContain("viewportWidth - 16");
    expect(comboTsx).toContain("viewportWidth - 8 - width");
  });

  it("S2: 经 Portal 挂到 document.body（data-ch-modal=1）且 visualViewport 键盘收缩时聚焦输入框滚入可视区", async () => {
    const mockFetch = (async (input: RequestInfo | URL) => {
      const url = typeof input === "string" ? input : input instanceof URL ? input.toString() : input.url;
      if (url.includes("/_panel/api/v1/profiles")) {
        return { ok: true, status: 200, json: async () => ([]) };
      }
      if (url.includes("/_panel/api/v1/instances")) {
        return { ok: true, status: 200, json: async () => ([]) };
      }
      return { ok: true, status: 200, json: async () => ({}) };
    }) as unknown as typeof fetch;

    // 可控 visualViewport：初始 844px 全高，随后收缩到 420px（键盘占下半屏）
    const vvListeners = new Map<string, Set<() => void>>();
    const vv = {
      width: 390, height: 844, offsetTop: 0, offsetLeft: 0, pageTop: 0, pageLeft: 0, scale: 1,
      addEventListener(type: string, cb: () => void) {
        if (!vvListeners.has(type)) vvListeners.set(type, new Set());
        vvListeners.get(type)!.add(cb);
      },
      removeEventListener(type: string, cb: () => void) { vvListeners.get(type)?.delete(cb); },
      dispatch(type: string) { vvListeners.get(type)?.forEach((cb) => cb()); },
    };
    Object.defineProperty(page.window, "innerHeight", { configurable: true, value: 844 });
    Object.defineProperty(page.window, "visualViewport", { configurable: true, value: vv });

    await page.render(
      createElement(SettingsProvider, {
        children: createElement(LaunchSessionModal, {
          open: true,
          workspace: WS_PROJECT,
          fetchImpl: mockFetch,
          onClose: () => {},
          onLaunched: () => {},
        }),
      }),
    );
    await flush();

    const doc = document;
    const dialog = doc.querySelector<HTMLElement>('[data-ch-modal="1"]')!;
    expect(dialog).not.toBeNull();
    expect(doc.body.contains(dialog)).toBe(true);
    expect(page.container.contains(dialog)).toBe(false);
    expect(dialog.getAttribute("role")).toBe("dialog");
    // 原有 className / data-* 保留
    expect(dialog.classList.contains("ch-modal")).toBe(true);
    expect(dialog.getAttribute("data-launch-session-modal")).toBe("1");
    expect(dialog.getAttribute("data-ch-launch-dialog")).toBe("1");
    const scrim = doc.querySelector<HTMLElement>('[data-ch-modal-scrim="1"]')!;
    expect(scrim.classList.contains("ch-modal-shell-scrim")).toBe(true);
    expect(scrim.classList.contains("ch-modal-scrim")).toBe(false);

    const input = doc.querySelector<HTMLInputElement>('[data-launch-extra-args="1"]')!;
    expect(input).not.toBeNull();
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
    // 隔离键盘收缩这一步：先复位滚动，再模拟键盘弹出
    dialog.scrollTop = 0;
    scrolledIntoViewCount = 0;

    await act(async () => {
      document.documentElement.setAttribute("data-keyboard", "");
      document.documentElement.style.setProperty("--app-height", "420px");
      await new Promise((r) => setTimeout(r, 0));
    });
    await flush();

    expect(scrim.getAttribute("data-keyboard-open")).toBe("1");
    expect(scrolledIntoViewCount).toBeGreaterThan(0);
    const rectAfter = input.getBoundingClientRect();
    expect(rectAfter.bottom).toBeLessThanOrEqual(408);
    expect(rectAfter.top).toBeGreaterThanOrEqual(12);
  });

  // I-321：原生环境四家隐藏账户框、显示原生环境说明、走全局模型、提交 profileId=""
  for (const nativeAgent of NATIVE_ENV_AGENTS) {
    it(`I-321 native env ${nativeAgent}: hides account select, uses global models, submits profileId ""`, async () => {
      const requestedUrls: string[] = [];
      let launchBody = null as Record<string, unknown> | null;
      let fallbackPayload: OvisFallbackPayload | null = null;
      const expectedGlobalUrl =
        nativeAgent === "pi" || nativeAgent === "omp"
          ? `/_panel/api/v1/agents/${nativeAgent}/global-runtime-settings`
          : `/_panel/api/v1/agents/${nativeAgent}/default-runtime-settings`;
      const mockFetch = (async (input: RequestInfo | URL, init?: RequestInit) => {
        const url = typeof input === "string" ? input : input instanceof URL ? input.toString() : input.url;
        requestedUrls.push(url);
        if (url.includes("/_init/api/project")) {
          return { ok: true, status: 200, json: async () => ({ fullAccess: true }) };
        }
        if (url.includes("/_panel/api/v1/instances/launch")) {
          launchBody = JSON.parse(String(init?.body || "{}"));
          return { ok: true, status: 201, json: async () => ({ name: `${nativeAgent}-1`, address: "t-native-1" }) };
        }
        if (url.includes(expectedGlobalUrl)) {
          return {
            ok: true,
            status: 200,
            json: async () => ({
              availableModels: [
                { id: `${nativeAgent}-model-a` },
                { id: `${nativeAgent}-model-b` },
                { id: `${nativeAgent.toUpperCase()}-MODEL-A` },
              ],
              capabilities: { supportsThinking: true, thinkingLevels: ["low", "high"] },
            }),
          };
        }
        if (url.includes("/_panel/api/v1/profiles")) {
          // 无账户记录：原生环境四家也不得出现宿主回落警告、不得走 Ovis 回落
          return { ok: true, status: 200, json: async () => ([]) };
        }
        if (url.includes("/_panel/api/v1/instances")) {
          return { ok: true, status: 200, json: async () => ([]) };
        }
        if (url.includes("/_panel/api/v1/system/rotate-capabilities")) {
          return { ok: true, status: 200, json: async () => ({ engines: [] }) };
        }
        return { ok: true, status: 200, json: async () => ({}) };
      }) as unknown as typeof fetch;

      page.window.localStorage.setItem("ovis:settings", JSON.stringify({ language: "zh" }));
      await page.render(
        createElement(SettingsProvider, {
          children: createElement(LaunchSessionModal, {
            open: true,
            workspace: WS_PROJECT,
            initialAgent: nativeAgent,
            fetchImpl: mockFetch,
            onClose: () => {},
            onLaunched: () => {},
            onFallbackOvisLaunch: (payload) => { fallbackPayload = payload; },
          }),
        }),
      );
      await flush();

      // 账户 select 隐藏，改为一行原生环境说明；无宿主回落警告
      expect(document.querySelector('[data-launch-profile="1"]')).toBeNull();
      const nativeHint = document.querySelector('[data-launch-native-env="1"]');
      expect(nativeHint).not.toBeNull();
      expect(nativeHint?.textContent ?? "").toContain("使用原生环境");
      expect(document.querySelector('[data-launch-host-fallback-hint="1"]')).toBeNull();

      // 全局模型来源被请求，且没有走任何 profile runtime-settings
      expect(requestedUrls.some((u) => u.includes(expectedGlobalUrl))).toBe(true);
      expect(requestedUrls.some((u) => u.includes("/_panel/api/v1/profiles/") && u.includes("/runtime-settings"))).toBe(false);

      // 模型为原生 select：首项跟随默认，其后为全局候选（大小写重复已去重）
      const modelSel = document.querySelector<HTMLSelectElement>('[data-launch-model="1"]')!;
      expect(modelSel.tagName).toBe("SELECT");
      const optionValues = [...modelSel.querySelectorAll<HTMLOptionElement>("option")].map((o) => o.value);
      expect(optionValues).toEqual(["", `${nativeAgent}-model-a`, `${nativeAgent}-model-b`]);
      expect(new Set(optionValues.map((v) => v.toLowerCase())).size).toBe(optionValues.length);

      // opencode 模型标志不支持（既有契约），其余四家可选中全局模型
      if (nativeAgent !== "opencode") {
        await setSelectValue(modelSel, `${nativeAgent}-model-a`);
        await flush();
      }
      const submitBtn = document.querySelector<HTMLButtonElement>('[data-launch-submit="1"]')!;
      await act(async () => { submitBtn.click(); });
      await flush();

      expect(fallbackPayload).toBeNull();
      const body = launchBody as Record<string, unknown> | null;
      expect(body?.agent).toBe(nativeAgent);
      expect(body?.profileId).toBe("");
      if (nativeAgent !== "opencode") {
        expect(body?.model).toBe(`${nativeAgent}-model-a`);
      } else {
        expect(body?.model).toBeUndefined();
      }
    });
  }

  // I-321：非四家仍显示账户 select 并传所选 profileId
  for (const regularAgent of ["claude", "codex"] as const) {
    it(`I-321 non-native ${regularAgent}: keeps account select and submits selected profileId`, async () => {
      let launchBody = null as Record<string, unknown> | null;
      const mockFetch = (async (input: RequestInfo | URL, init?: RequestInit) => {
        const url = typeof input === "string" ? input : input instanceof URL ? input.toString() : input.url;
        if (url.includes("/_init/api/project")) {
          return { ok: true, status: 200, json: async () => ({ fullAccess: true }) };
        }
        if (url.includes("/_panel/api/v1/instances/launch")) {
          launchBody = JSON.parse(String(init?.body || "{}"));
          return { ok: true, status: 201, json: async () => ({ name: `${regularAgent}-1`, address: "t-reg-1" }) };
        }
        if (url.includes("/_panel/api/v1/instances")) {
          return { ok: true, status: 200, json: async () => ([]) };
        }
        if (url.includes(`/agents/${regularAgent}/api-environment`)) {
          return { ok: false, status: 404, json: async () => ({ error: "not found" }) };
        }
        if (url.includes(`/profiles?agent=${regularAgent}`)) {
          return {
            ok: true,
            status: 200,
            json: async () => ([
              { id: `p-${regularAgent}-native`, agent: regularAgent, name: "Native Acct", isHostDefault: true, authKind: "oauth" },
              { id: `p-${regularAgent}-second`, agent: regularAgent, name: "Second Acct", isHostDefault: false, authKind: "oauth" },
            ]),
          };
        }
        if (url.includes("/runtime-settings")) {
          return {
            ok: true,
            status: 200,
            json: async () => ({
              availableModels: [{ id: `${regularAgent}-model-a` }],
              capabilities: { supportsThinking: true, thinkingLevels: ["low", "high"] },
            }),
          };
        }
        return { ok: true, status: 200, json: async () => ({}) };
      }) as unknown as typeof fetch;

      page.window.localStorage.setItem("ovis:settings", JSON.stringify({ language: "zh" }));
      await page.render(
        createElement(SettingsProvider, {
          children: createElement(LaunchSessionModal, {
            open: true,
            workspace: WS_PROJECT,
            initialAgent: regularAgent,
            fetchImpl: mockFetch,
            onClose: () => {},
            onLaunched: () => {},
          }),
        }),
      );
      await flush();

      const profileSel = document.querySelector<HTMLSelectElement>('[data-launch-profile="1"]')!;
      expect(profileSel).not.toBeNull();
      expect(document.querySelector('[data-launch-native-env="1"]')).toBeNull();
      expect(profileSel.value).toBe(`p-${regularAgent}-native`);

      await setSelectValue(profileSel, `p-${regularAgent}-second`);
      await flush();
      const submitBtn = document.querySelector<HTMLButtonElement>('[data-launch-submit="1"]')!;
      await act(async () => { submitBtn.click(); });
      await flush();
      expect((launchBody as Record<string, unknown> | null)?.agent).toBe(regularAgent);
      expect((launchBody as Record<string, unknown> | null)?.profileId).toBe(`p-${regularAgent}-second`);
    });
  }

  it("I-321: NATIVE_ENV_AGENTS/isNativeEnvAgent and fetchLaunchModelCandidates dedupe (case + bare/prefixed)", async () => {
    expect([...NATIVE_ENV_AGENTS]).toEqual(["pi", "omp", "opencode", "copilot"]);
    expect(isNativeEnvAgent("pi")).toBe(true);
    expect(isNativeEnvAgent(" OMP ")).toBe(true);
    expect(isNativeEnvAgent("OpenCode".toLowerCase())).toBe(true);
    expect(isNativeEnvAgent("copilot")).toBe(true);
    expect(isNativeEnvAgent("claude")).toBe(false);
    expect(isNativeEnvAgent("codex")).toBe(false);
    expect(isNativeEnvAgent("")).toBe(false);

    const requestedUrls: string[] = [];
    const mockFetch = (async (input: RequestInfo | URL) => {
      const url = typeof input === "string" ? input : input instanceof URL ? input.toString() : input.url;
      requestedUrls.push(url);
      if (url.includes("/agents/pi/global-runtime-settings")) {
        return {
          ok: true,
          status: 200,
          json: async () => ({
            availableModels: [
              { id: "glm-5.4" },
              { id: "zai-coding-cn/GLM-5.4" },
              { id: "ZAI-CODING-CN/glm-5.4" },
              { id: "other-provider/glm-5.4" },
              { id: "Other-Model" },
              { id: "other-model" },
            ],
            capabilities: { supportsThinking: true, thinkingLevels: ["low", "LOW", "high"] },
          }),
        };
      }
      if (url.includes("/agents/opencode/default-runtime-settings")) {
        return {
          ok: true,
          status: 200,
          json: async () => ({
            availableModels: [{ id: "oc-model" }, { id: "OC-MODEL" }, { id: "oc-model-2" }],
            capabilities: { supportsThinking: true, thinkingLevels: ["low", "high"] },
          }),
        };
      }
      if (url.includes("/agents/copilot/default-runtime-settings")) {
        return {
          ok: true,
          status: 200,
          json: async () => ({
            availableModels: ["cp-model", "CP-MODEL", "cp-model-2"],
            capabilities: { supportsThinking: true, thinkingLevels: ["low", "high"] },
          }),
        };
      }
      if (url.includes("/profiles/p-x/runtime-settings")) {
        return {
          ok: true,
          status: 200,
          json: async () => ({
            availableModels: [{ id: "c-model" }, { id: "C-MODEL" }],
            capabilities: { supportsThinking: true, thinkingLevels: ["low", "high"] },
          }),
        };
      }
      return { ok: true, status: 200, json: async () => ({}) };
    }) as unknown as typeof fetch;

    const pi = await fetchLaunchModelCandidates("pi", "should-be-ignored", mockFetch);
    // 裸名被同名带前缀模型替换、大小写重复去掉；不同前缀的同名模型保留
    expect(pi.models).toEqual(["zai-coding-cn/GLM-5.4", "other-provider/glm-5.4", "Other-Model"]);
    expect(pi.efforts).toEqual(["low", "high"]);

    const oc = await fetchLaunchModelCandidates("opencode", "", mockFetch);
    expect(oc.models).toEqual(["oc-model", "oc-model-2"]);

    const cp = await fetchLaunchModelCandidates("copilot", "", mockFetch);
    expect(cp.models).toEqual(["cp-model", "cp-model-2"]);

    const claude = await fetchLaunchModelCandidates("claude", "p-x", mockFetch);
    expect(claude.models).toEqual(["c-model"]);

    expect(requestedUrls.some((u) => u.includes("/agents/pi/global-runtime-settings"))).toBe(true);
    expect(requestedUrls.some((u) => u.includes("/agents/opencode/default-runtime-settings"))).toBe(true);
    expect(requestedUrls.some((u) => u.includes("/agents/copilot/default-runtime-settings"))).toBe(true);
    expect(requestedUrls.some((u) => u.includes("/profiles/p-x/runtime-settings"))).toBe(true);
    expect(requestedUrls.some((u) => u.includes("/profiles/should-be-ignored/runtime-settings"))).toBe(false);
  });

  it("C668 #1: switching profile clears stale model/effort immediately and never submits A's model for B while B loads", async () => {
    let launchBody: Record<string, unknown> | null = null;
    let resolveProfileB: ((res: unknown) => void) | null = null;
    const mockFetch = (async (input: RequestInfo | URL, init?: RequestInit) => {
      const url = typeof input === "string" ? input : input instanceof URL ? input.toString() : input.url;
      if (url.includes("/_init/api/project")) return { ok: true, status: 200, json: async () => ({ fullAccess: true }) };
      if (url.includes("/_panel/api/v1/instances/launch")) {
        launchBody = JSON.parse(String(init?.body || "{}"));
        return { ok: true, status: 201, json: async () => ({ name: "claude-1", address: "t19g" }) };
      }
      if (url.includes("/_panel/api/v1/instances")) return { ok: true, status: 200, json: async () => ([]) };
      if (url.includes("/_panel/api/v1/profiles?agent=claude")) {
        return {
          ok: true,
          status: 200,
          json: async () => ([
            { id: "p-a", agent: "claude", name: "Account A", isHostDefault: true },
            { id: "p-b", agent: "claude", name: "Account B" },
          ]),
        };
      }
      if (url.includes("/_panel/api/v1/profiles/p-a/runtime-settings")) {
        return {
          ok: true,
          status: 200,
          json: async () => ({
            availableModels: [{ id: "model-only-a" }],
            capabilities: { supportsThinking: true, thinkingLevels: ["high"] },
          }),
        };
      }
      if (url.includes("/_panel/api/v1/profiles/p-b/runtime-settings")) {
        return new Promise((resolve) => { resolveProfileB = resolve; });
      }
      return { ok: true, status: 200, json: async () => ({}) };
    }) as unknown as typeof fetch;

    await page.render(
      createElement(SettingsProvider, {
        children: createElement(LaunchSessionModal, {
          open: true,
          workspace: WS_PROJECT,
          fetchImpl: mockFetch,
          onClose: () => {},
          onLaunched: () => {},
        }),
      }),
    );
    await flush();

    const profileSel = document.querySelector<HTMLSelectElement>('[data-launch-profile="1"]')!;
    const modelSel = document.querySelector<HTMLSelectElement>('[data-launch-model="1"]')!;
    const effortSel = document.querySelector<HTMLSelectElement>('[data-launch-effort="1"]')!;

    // 1. Account A selects model-only-a + high
    await act(async () => {
      modelSel.value = "model-only-a";
      modelSel.dispatchEvent(new page.window.Event("change", { bubbles: true }) as unknown as Event);
      effortSel.value = "high";
      effortSel.dispatchEvent(new page.window.Event("change", { bubbles: true }) as unknown as Event);
    });
    expect(modelSel.value).toBe("model-only-a");
    expect(effortSel.value).toBe("high");

    // 2. Switch to Account B while B's candidates are still pending
    await act(async () => {
      profileSel.value = "p-b";
      profileSel.dispatchEvent(new page.window.Event("change", { bubbles: true }) as unknown as Event);
    });
    await flush();

    // Immediately cleared; both dropdowns only show Follow default ("")
    expect(modelSel.value).toBe("");
    expect(effortSel.value).toBe("");
    expect([...modelSel.options].map((o) => o.value)).toEqual([""]);
    expect([...effortSel.options].map((o) => o.value)).toEqual([""]);

    // 3. Submit while B's candidates are still pending → never carries A's model/effort
    const submitBtn = document.querySelector<HTMLButtonElement>('[data-launch-submit="1"]')!;
    await act(async () => { submitBtn.click(); });
    await flush();
    expect(launchBody).not.toBeNull();
    const body = launchBody as unknown as Record<string, unknown>;
    expect(body.profileId).toBe("p-b");
    expect(body.model).toBeUndefined();
    expect(body.effort).toBeUndefined();

    // Clean up pending promise
    await act(async () => {
      resolveProfileB?.({ ok: true, status: 200, json: async () => ({ availableModels: [{ id: "model-only-b" }] }) });
    });
  });

  it("C668 #1: A->B->A rapid switch ignores late out-of-order B response, and agent switch / fetch failure safely submit default", async () => {
    const submitted: Record<string, unknown>[] = [];
    let resolveB: ((res: unknown) => void) | null = null;
    let failCodex = false;
    const mockFetch = (async (input: RequestInfo | URL, init?: RequestInit) => {
      const url = typeof input === "string" ? input : input instanceof URL ? input.toString() : input.url;
      if (url.includes("/_init/api/project")) return { ok: true, status: 200, json: async () => ({ fullAccess: true }) };
      if (url.includes("/_panel/api/v1/instances/launch")) {
        submitted.push(JSON.parse(String(init?.body || "{}")));
        return { ok: true, status: 201, json: async () => ({ name: "inst-1", address: "t1xx" }) };
      }
      if (url.includes("/_panel/api/v1/instances")) return { ok: true, status: 200, json: async () => ([]) };
      if (url.includes("/_panel/api/v1/profiles?agent=claude")) {
        return {
          ok: true,
          status: 200,
          json: async () => ([
            { id: "p-a", agent: "claude", name: "Account A", isHostDefault: true },
            { id: "p-b", agent: "claude", name: "Account B" },
          ]),
        };
      }
      if (url.includes("/_panel/api/v1/profiles?agent=codex")) {
        return { ok: true, status: 200, json: async () => ([{ id: "p-c", agent: "codex", name: "Codex A", isHostDefault: true }]) };
      }
      if (url.includes("/_panel/api/v1/profiles/p-a/runtime-settings")) {
        return {
          ok: true,
          status: 200,
          json: async () => ({
            availableModels: [{ id: "model-a" }],
            capabilities: { supportsThinking: true, thinkingLevels: ["medium"] },
          }),
        };
      }
      if (url.includes("/_panel/api/v1/profiles/p-b/runtime-settings")) {
        return new Promise((resolve) => { resolveB = resolve; });
      }
      if (url.includes("/_panel/api/v1/profiles/p-c/runtime-settings")) {
        if (failCodex) throw new Error("network down");
        return { ok: true, status: 200, json: async () => ({ availableModels: [{ id: "codex-1" }] }) };
      }
      return { ok: true, status: 200, json: async () => ({}) };
    }) as unknown as typeof fetch;

    await page.render(
      createElement(SettingsProvider, {
        children: createElement(LaunchSessionModal, {
          open: true,
          workspace: WS_PROJECT,
          fetchImpl: mockFetch,
          onClose: () => {},
          onLaunched: () => {},
        }),
      }),
    );
    await flush();

    const agentSel = document.querySelector<HTMLSelectElement>('[data-launch-agent="1"]')!;
    const profileSel = document.querySelector<HTMLSelectElement>('[data-launch-profile="1"]')!;
    const modelSel = document.querySelector<HTMLSelectElement>('[data-launch-model="1"]')!;
    const submitBtn = document.querySelector<HTMLButtonElement>('[data-launch-submit="1"]')!;

    // A -> B (pending) -> back to A (resolves immediately)
    await act(async () => {
      profileSel.value = "p-b";
      profileSel.dispatchEvent(new page.window.Event("change", { bubbles: true }) as unknown as Event);
    });
    await act(async () => {
      profileSel.value = "p-a";
      profileSel.dispatchEvent(new page.window.Event("change", { bubbles: true }) as unknown as Event);
    });
    await flush();

    // Late B response resolves now — MUST be ignored and not overwrite A's candidates
    await act(async () => {
      resolveB?.({
        ok: true,
        status: 200,
        json: async () => ({ availableModels: [{ id: "model-b-late" }] }),
      });
    });
    await flush();
    expect([...modelSel.options].map((o) => o.value)).toEqual(["", "model-a"]);

    // Select model-a, then switch agent to codex with failing candidate fetch → clears model, submits default
    await act(async () => {
      modelSel.value = "model-a";
      modelSel.dispatchEvent(new page.window.Event("change", { bubbles: true }) as unknown as Event);
    });
    failCodex = true;
    await act(async () => {
      agentSel.value = "codex";
      agentSel.dispatchEvent(new page.window.Event("change", { bubbles: true }) as unknown as Event);
    });
    await flush();
    expect(modelSel.value).toBe("");
    expect([...modelSel.options].map((o) => o.value)).toEqual([""]);

    await act(async () => { submitBtn.click(); });
    await flush();
    expect(submitted.length).toBe(1);
    expect(submitted[0]!.agent).toBe("codex");
    expect(submitted[0]!.profileId).toBe("p-c");
    expect(submitted[0]!.model).toBeUndefined();
    expect(submitted[0]!.effort).toBeUndefined();
  });
});
