import { afterEach, beforeEach, describe, expect, it } from "bun:test";
import { act, createElement } from "react";

import { openPage, type Page } from "../../lib/page.fixture.ts";
import { SettingsProvider } from "../../lib/settings.ts";
import { CodingHubPairingSheet } from "./devices.tsx";

function jsonResponse(payload: unknown, status = 200): Response {
  return new Response(JSON.stringify(payload), {
    status,
    headers: { "Content-Type": "application/json" },
  });
}

describe("CodingHubPairingSheet copy (copyText 成功/失败分支)", () => {
  const descriptors = new Map<string, PropertyDescriptor | undefined>();
  let page: Page;
  let copiedTexts: string[];

  const mockFetch = (async (input: string | URL | Request, init?: RequestInit) => {
    const url = typeof input === "string" ? input : input instanceof URL ? input.href : input.url;
    const method = init?.method ?? "GET";
    if (method === "GET" && url === "/_portal/api/auth/status") {
      return jsonResponse({
        devices: [], deviceId: "dev-1", tokenWindowOpen: false, tokenExpiresAt: null, isDefaultPassword: false,
      });
    }
    if (method === "POST" && url === "/_portal/api/auth/token/generate") {
      return jsonResponse({
        ok: true, token: "tok-123456", expiresAt: new Date(Date.now() + 600_000).toISOString(),
      });
    }
    return jsonResponse({ ok: true, devices: [] });
  }) as unknown as typeof fetch;

  const flush = async () => {
    await act(async () => {
      await new Promise((r) => setTimeout(r, 0));
    });
    await act(async () => {
      await new Promise((r) => setTimeout(r, 0));
    });
  };

  const renderSheet = async () => {
    await page.render(
      createElement(SettingsProvider, {
        children: createElement(CodingHubPairingSheet, { open: true, onClose: () => {} }),
      }),
    );
    await flush();
  };

  const generateAndCopy = async () => {
    const buttons = [...document.querySelectorAll<HTMLButtonElement>("button")];
    const generate = buttons.find((b) => (b.textContent ?? "").includes("生成"))!;
    expect(generate).toBeDefined();
    await act(async () => {
      generate.click();
    });
    await flush();
    expect(document.body!.textContent ?? "").toContain("tok-123456");
    const copy = [...document.querySelectorAll<HTMLButtonElement>("button")].find((b) =>
      (b.textContent ?? "").includes("复制"),
    )!;
    expect(copy).toBeDefined();
    await act(async () => {
      copy.click();
    });
    await flush();
  };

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
    descriptors.set("fetch", Object.getOwnPropertyDescriptor(globalThis, "fetch"));
    globalThis.fetch = mockFetch;
    copiedTexts = [];
  });

  afterEach(async () => {
    await page.close();
    for (const [key, descriptor] of descriptors) {
      if (descriptor) Object.defineProperty(globalThis, key, descriptor);
      else Reflect.deleteProperty(globalThis, key);
    }
    descriptors.clear();
  });

  it("copyText 成功（true）才提示已复制", async () => {
    const originalNavigator = globalThis.navigator;
    Object.defineProperty(globalThis, "navigator", {
      configurable: true,
      value: {
        clipboard: {
          writeText: async (text: string) => {
            copiedTexts.push(text);
          },
        },
      },
    });
    try {
      await renderSheet();
      await generateAndCopy();
    } finally {
      Object.defineProperty(globalThis, "navigator", { configurable: true, value: originalNavigator });
    }
    expect(copiedTexts).toEqual(["tok-123456"]);
    const spans = [...document.querySelectorAll("span")].map((s) => (s.textContent ?? "").trim());
    expect(spans).toContain("已复制");
    expect(document.querySelector("[data-copy-manual]")).toBeNull();
  });

  it("非安全上下文 copyText 失败（false）时提示手动复制且不提示已复制", async () => {
    const originalNavigator = globalThis.navigator;
    const doc = globalThis.document as unknown as { execCommand?: unknown };
    const originalExec = doc.execCommand;
    Object.defineProperty(globalThis, "navigator", {
      configurable: true,
      value: { clipboard: undefined },
    });
    doc.execCommand = () => false;
    try {
      await renderSheet();
      await generateAndCopy();
    } finally {
      Object.defineProperty(globalThis, "navigator", { configurable: true, value: originalNavigator });
      doc.execCommand = originalExec;
    }
    const manual = document.querySelector("[data-copy-manual]")!;
    expect(manual).not.toBeNull();
    expect(manual.textContent ?? "").toContain("手动复制");
    const spans = [...document.querySelectorAll("span")].map((s) => (s.textContent ?? "").trim());
    expect(spans).not.toContain("已复制");
  });

  it("S2: 经 Portal 挂到 document.body（data-ch-modal=1）且 visualViewport 键盘收缩时聚焦密码框滚入可视区", async () => {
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

    await renderSheet();

    const doc = document;
    const dialog = doc.querySelector<HTMLElement>('[data-ch-modal="1"]')!;
    expect(dialog).not.toBeNull();
    expect(doc.body.contains(dialog)).toBe(true);
    expect(page.container.contains(dialog)).toBe(false);
    expect(dialog.getAttribute("role")).toBe("dialog");
    expect(dialog.classList.contains("ch-auth-sheet")).toBe(true);
    const scrim = doc.querySelector<HTMLElement>('[data-ch-modal-scrim="1"]')!;
    expect(scrim.classList.contains("ch-auth-overlay")).toBe(true);

    const input = doc.querySelector<HTMLInputElement>("#ch-devices-confirm-password")!;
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
});
