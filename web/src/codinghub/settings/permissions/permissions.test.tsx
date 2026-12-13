import { afterEach, beforeEach, describe, expect, it } from "bun:test";
import { act, createElement } from "react";

import { openPage, reactProps, type Page } from "../../../lib/page.fixture.ts";
import { CodingHubPermissionsPage } from "./CodingHubPermissionsPage.tsx";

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

describe("CodingHubPermissionsPage", () => {
  const descriptors = new Map<string, PropertyDescriptor | undefined>();
  let page: Page;
  let calls: RecordedCall[];
  let saveShouldFail: boolean;
  let enginesInstalled: Record<string, boolean> | null = null;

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
    if (method === "GET" && url === "/_portal/api/launch-defaults") {
      return jsonResponse({
        agents: {
          claude: { fullAccess: true, extraArgs: "--verbose" },
          pi: { fullAccess: false, extraArgs: "--pi-flag" },
        },
      });
    }
    if (method === "PUT" && url === "/_portal/api/launch-defaults") {
      if (saveShouldFail) return jsonResponse({ ok: false, error: "cannot save (verbatim)" }, 500);
      return jsonResponse({ ok: true, agents: (body?.agents ?? {}) as Record<string, unknown> });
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
    calls = [];
    saveShouldFail = false;
    enginesInstalled = null;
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
    await act(async () => { await new Promise((r) => setTimeout(r, 0)); });
  };

  const renderPage = async (watching = false) => {
    await page.render(createElement(CodingHubPermissionsPage, { watching, fetchImpl: mockFetch }));
    await flush();
  };

  const fullAccessBox = (agent: string): HTMLInputElement =>
    page.container.querySelector<HTMLInputElement>(`[data-permission-full-access="${agent}"]`)!;
  const extraArgsInput = (agent: string): HTMLInputElement =>
    page.container.querySelector<HTMLInputElement>(`[data-permission-extra-args="${agent}"]`)!;

  const typeField = async (el: HTMLInputElement, value: string) => {
    const proto = (page.window as unknown as { HTMLInputElement: { prototype: HTMLInputElement } }).HTMLInputElement.prototype;
    await act(async () => {
      Object.getOwnPropertyDescriptor(proto, "value")!.set!.call(el, value);
      (reactProps(el).onChange as ((event: { target: HTMLInputElement }) => void) | undefined)?.({ target: el });
    });
    await flush();
  };

  it("loads launch defaults and echoes per-agent fullAccess / extraArgs", async () => {
    await renderPage();
    expect(calls.some((c) => c.method === "GET" && c.url === "/_portal/api/launch-defaults")).toBe(true);
    expect(fullAccessBox("claude").checked).toBe(true);
    expect(extraArgsInput("claude").value).toBe("--verbose");
    expect(fullAccessBox("pi").checked).toBe(false);
    expect(extraArgsInput("pi").value).toBe("--pi-flag");
    expect(fullAccessBox("codex").checked).toBe(false);
    expect(extraArgsInput("codex").value).toBe("");
    // 每个可配置 agent 一行（含 omp），绝不出现逐 agent 档位表
    for (const agent of ["claude", "codex", "antigravity", "kimi", "grok", "opencode", "pi", "omp"]) {
      expect(page.container.querySelector(`[data-permission-agent="${agent}"]`)).not.toBeNull();
    }
    const text = page.container.textContent ?? "";
    expect(text).toContain("默认全权限");
    expect(text).toContain("默认自定义参数");
  });

  it("toggles fullAccess, edits extraArgs and saves via PUT /_portal/api/launch-defaults", async () => {
    await renderPage();
    await act(async () => { fullAccessBox("claude").click(); });
    await flush();
    expect(fullAccessBox("claude").checked).toBe(false);
    await typeField(extraArgsInput("claude"), "--debug --verbose");
    expect(extraArgsInput("claude").value).toBe("--debug --verbose");

    const saveButton = page.container.querySelector<HTMLButtonElement>('[data-permissions-action="save"]')!;
    await act(async () => { saveButton.click(); });
    await flush();

    const put = calls.find((c) => c.method === "PUT" && c.url === "/_portal/api/launch-defaults");
    expect(put).toBeDefined();
    const agents = put!.body?.agents as Record<string, { fullAccess: boolean; extraArgs: string }>;
    expect(agents.claude).toEqual({ fullAccess: false, extraArgs: "--debug --verbose" });
    expect(agents.pi).toEqual({ fullAccess: false, extraArgs: "--pi-flag" });
    const status = page.container.querySelector('[role="status"]');
    expect(status?.textContent ?? "").toContain("已保存");
  });

  it("shows a clear failure alert when saving fails", async () => {
    saveShouldFail = true;
    await renderPage();
    const saveButton = page.container.querySelector<HTMLButtonElement>('[data-permissions-action="save"]')!;
    await act(async () => { saveButton.click(); });
    await flush();
    const alert = page.container.querySelector('[role="alert"]')!;
    expect(alert).not.toBeNull();
    expect(alert.textContent ?? "").toContain("保存失败");
    expect(alert.textContent ?? "").toContain("cannot save (verbatim)");
  });

  it("disables all inputs and save in watching mode but still echoes values", async () => {
    await renderPage(true);
    expect(fullAccessBox("claude").checked).toBe(true);
    expect(fullAccessBox("claude").disabled).toBe(true);
    expect(extraArgsInput("claude").value).toBe("--verbose");
    expect(extraArgsInput("claude").disabled).toBe(true);
    expect(fullAccessBox("omp").disabled).toBe(true);
    expect(extraArgsInput("omp").disabled).toBe(true);
    expect(page.container.querySelector<HTMLButtonElement>('[data-permissions-action="save"]')!.disabled).toBe(true);
  });

  it("S7: rows follow AGENT_DISPLAY_ORDER; probe failure keeps all agents", async () => {
    await renderPage();
    const ids = [...page.container.querySelectorAll("[data-permission-agent]")].map((el) =>
      el.getAttribute("data-permission-agent"),
    );
    expect(ids).toEqual(["claude", "codex", "antigravity", "grok", "kimi", "opencode", "pi", "omp"]);
  });

  it("S7: not-installed agents are not listed on the permissions page", async () => {
    enginesInstalled = {
      claude: true, codex: false, antigravity: true, grok: true,
      kimi: true, opencode: true, pi: false, omp: true,
    };
    await renderPage();
    const ids = [...page.container.querySelectorAll("[data-permission-agent]")].map((el) =>
      el.getAttribute("data-permission-agent"),
    );
    expect(ids).toEqual(["claude", "antigravity", "grok", "kimi", "opencode", "omp"]);
    expect(page.container.querySelector('[data-permission-agent="codex"]')).toBeNull();
    expect(page.container.querySelector('[data-permission-agent="pi"]')).toBeNull();
  });
});
