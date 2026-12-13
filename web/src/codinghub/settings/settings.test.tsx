import { afterEach, beforeEach, describe, expect, it } from "bun:test";
import { act, createElement } from "react";

import { openPage, reactProps, type Page } from "../../lib/page.fixture.ts";
import { SettingsProvider } from "../../lib/settings.ts";
import { CodingHubRotateSettings } from "./CodingHubRotateSettings.tsx";
import { fetchSessionPreviews } from "./sessionPreviewApi.ts";

const DEFAULTS = {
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

describe("CodingHubRotateSettings & fetchSessionPreviews (AT4)", () => {
  const descriptors = new Map<string, PropertyDescriptor | undefined>();
  let page: Page;
  let calls: RecordedCall[];
  let saveShouldFail: boolean;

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
    descriptors.set("fetch", Object.getOwnPropertyDescriptor(globalThis, "fetch"));
    globalThis.fetch = (async (input: string | URL | Request, init?: RequestInit) => {
      const url = typeof input === "string" ? input : input instanceof URL ? input.href : input.url;
      const method = init?.method ?? "GET";
      const body = init?.body ? (JSON.parse(String(init.body)) as Record<string, unknown>) : null;
      calls.push({ url, method, body });
      if (method === "GET" && url === "/_init/api/rotate/settings") {
        return jsonResponse({
          ok: true,
          settings: { ...DEFAULTS, agyDbMb: 99 },
          defaults: DEFAULTS,
          path: "/tmp/rotate-settings.json",
        });
      }
      if (method === "POST" && url === "/_init/api/rotate/settings") {
        if (saveShouldFail) {
          return jsonResponse(
            { ok: false, error: "backend says agyDbMb is out of range (verbatim)" },
            400,
          );
        }
        const settings = (body?.settings ?? {}) as Record<string, unknown>;
        return jsonResponse({ ok: true, settings, path: "/tmp/rotate-settings.json" });
      }
      if (method === "POST" && url === "/_init/api/rotate/settings/reset") {
        return jsonResponse({ ok: true, settings: DEFAULTS, path: "/tmp/rotate-settings.json" });
      }
      return jsonResponse({ ok: false, error: `unexpected ${method} ${url}` }, 404);
    }) as unknown as typeof fetch;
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

  const renderSettings = async (watching = false) => {
    await page.render(
      createElement(SettingsProvider, {
        children: createElement(CodingHubRotateSettings, { watching }),
      }),
    );
    await flush();
  };

  const field = (key: string): HTMLInputElement =>
    page.container.querySelector<HTMLInputElement>(`[data-rotate-field="${key}"]`)!;

  // 根目录运行（无 web/bunfig.toml 预加载）时 DOM input 事件不触发 React onChange，
  // 故设置 DOM 值后直接调 onChange 处理器（page.fixture 的 reactProps 既定用法），与在 web/ 下运行等价。
  const typeField = async (el: HTMLInputElement, value: string) => {
    const proto = (page.window as unknown as { HTMLInputElement: { prototype: HTMLInputElement } }).HTMLInputElement.prototype;
    await act(async () => {
      Object.getOwnPropertyDescriptor(proto, "value")!.set!.call(el, value);
      (reactProps(el).onChange as ((event: { target: HTMLInputElement }) => void) | undefined)?.({ target: el });
    });
    await flush();
  };

  it("loads settings from GET /_init/api/rotate/settings", async () => {
    await renderSettings();
    expect(calls[0]?.method).toBe("GET");
    expect(calls[0]?.url).toBe("/_init/api/rotate/settings");
    expect(field("agyDbMb").value).toBe("99");
    expect(field("jsonlMb").value).toBe("16");
    expect(page.container.textContent ?? "").toContain("/tmp/rotate-settings.json");
  });

  it("saves via POST /_init/api/rotate/settings with { settings }", async () => {
    await renderSettings();
    await typeField(field("agyDbMb"), "123");
    const saveButton = page.container.querySelector<HTMLButtonElement>('[data-rotate-action="save"]')!;
    await act(async () => { saveButton.click(); });
    await flush();

    const saveCall = calls.find((c) => c.method === "POST" && c.url === "/_init/api/rotate/settings");
    expect(saveCall).toBeDefined();
    expect(saveCall!.body?.settings).toEqual({ ...DEFAULTS, agyDbMb: 123 });
    expect(field("agyDbMb").value).toBe("123");
    expect(page.container.textContent ?? "").toContain("Saved");
  });

  it("shows the backend error verbatim when saving an illegal value fails", async () => {
    saveShouldFail = true;
    await renderSettings();
    await typeField(field("agyDbMb"), "999999");
    const saveButton = page.container.querySelector<HTMLButtonElement>('[data-rotate-action="save"]')!;
    await act(async () => { saveButton.click(); });
    await flush();

    const alert = page.container.querySelector('[role="alert"]')!;
    expect(alert).not.toBeNull();
    expect(alert.textContent).toBe("backend says agyDbMb is out of range (verbatim)");
  });

  it("resets via POST /_init/api/rotate/settings/reset with {}", async () => {
    await renderSettings();
    expect(field("agyDbMb").value).toBe("99");
    const resetButton = page.container.querySelector<HTMLButtonElement>('[data-rotate-action="reset"]')!;
    await act(async () => { resetButton.click(); });
    await flush();

    const resetCall = calls.find((c) => c.url === "/_init/api/rotate/settings/reset");
    expect(resetCall?.method).toBe("POST");
    expect(resetCall?.body).toEqual({});
    expect(field("agyDbMb").value).toBe("50");
    expect(page.container.textContent ?? "").toContain("Defaults restored");
  });

  it("is read-only in watching mode", async () => {
    await renderSettings(true);
    expect(field("agyDbMb").disabled).toBe(true);
    expect(field("warnEnabled").disabled).toBe(true);
    expect(page.container.querySelector<HTMLButtonElement>('[data-rotate-action="save"]')!.disabled).toBe(true);
    expect(page.container.querySelector<HTMLButtonElement>('[data-rotate-action="reset"]')!.disabled).toBe(true);
    // 仍可读到后台下发的值
    expect(field("agyDbMb").value).toBe("99");
  });

  it("fetchSessionPreviews requests ids and parses previews", async () => {
    const seen: string[] = [];
    const mockFetch = (async (input: string | URL | Request) => {
      const url = typeof input === "string" ? input : input instanceof URL ? input.href : input.url;
      seen.push(url);
      return jsonResponse({
        ok: true,
        previews: {
          "claude::sess-1": { firstLine: "hello first", lastLine: "bye last" },
          "sess-2": { firstLine: "only first" },
        },
      });
    }) as unknown as typeof fetch;

    const result = await fetchSessionPreviews(
      [
        { agent: "claude", sessionId: "sess-1" },
        { sessionId: "sess-2" },
      ],
      mockFetch,
    );

    expect(seen).toHaveLength(1);
    expect(seen[0]!.startsWith("/_portal/api/sessions/preview?ids=")).toBe(true);
    const ids = new URLSearchParams(seen[0]!.split("?")[1] ?? "").get("ids");
    expect(ids).toBe("claude:sess-1,sess-2");
    expect(result["claude::sess-1"]).toEqual({ firstLine: "hello first", lastLine: "bye last" });
    expect(result["sess-1"]).toEqual({ firstLine: "hello first", lastLine: "bye last" });
    expect(result["sess-2"]).toEqual({ firstLine: "only first" });
  });

  it("fetchSessionPreviews accepts a bare record response and skips empty input", async () => {
    const seen: string[] = [];
    const mockFetch = (async (input: string | URL | Request) => {
      const url = typeof input === "string" ? input : input instanceof URL ? input.href : input.url;
      seen.push(url);
      return jsonResponse({ "codex::s9": { lastLine: "tail line" } });
    }) as unknown as typeof fetch;

    expect(await fetchSessionPreviews([], mockFetch)).toEqual({});
    expect(seen).toHaveLength(0);

    const result = await fetchSessionPreviews([{ agent: "codex", sessionId: "s9" }], mockFetch);
    expect(result["codex::s9"]).toEqual({ lastLine: "tail line" });
    expect(result["s9"]).toEqual({ lastLine: "tail line" });
  });
});
