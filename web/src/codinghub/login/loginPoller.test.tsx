import { afterEach, beforeEach, describe, expect, it, jest } from "bun:test";
import { act, createElement } from "react";

import { openPage, type Page } from "../../lib/page.fixture.ts";
import { SettingsProvider } from "../../lib/settings.ts";
import { LoginToast } from "./LoginToast.tsx";
import {
  LOGIN_POLL_INTERVAL_MS,
  LOGIN_TIMEOUT_MS,
  loginPoller,
} from "./loginPoller.ts";

function jsonResponse(payload: unknown, status = 200): Response {
  return new Response(JSON.stringify(payload), {
    status,
    headers: { "Content-Type": "application/json" },
  });
}

const sleep = async (ms: number) => {
  await act(async () => {
    await new Promise((r) => setTimeout(r, ms));
  });
};

describe("loginPoller global polling (Stage 135 S1b)", () => {
  const descriptors = new Map<string, PropertyDescriptor | undefined>();
  let page: Page;
  let checkCalls: string[];
  let checkStatuses: string[];

  beforeEach(async () => {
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
    checkCalls = [];
    checkStatuses = [];
    descriptors.set("fetch", Object.getOwnPropertyDescriptor(globalThis, "fetch"));
    globalThis.fetch = (async (input: string | URL | Request, init?: RequestInit) => {
      const url = typeof input === "string" ? input : input instanceof URL ? input.href : input.url;
      const method = init?.method ?? "GET";
      if (url.startsWith("/_panel/api/v1/profiles/") && url.endsWith("/check")) {
        checkCalls.push(url);
        const status = checkStatuses.length > 0 ? checkStatuses.shift()! : "warning";
        return jsonResponse({ ok: status === "valid", status, message: status });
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

  const renderToast = async (onClosePane?: (paneId: string) => void) => {
    const toastProps: { onClosePane?: (paneId: string) => void } = onClosePane
      ? { onClosePane }
      : {};
    await page.render(
      createElement(
        SettingsProvider,
        {
          children: createElement(LoginToast, toastProps),
        },
      ),
    );
    await sleep(10);
  };

  it("uses the 3s interval and 15 minute timeout by default", () => {
    expect(LOGIN_POLL_INTERVAL_MS).toBe(3000);
    expect(LOGIN_TIMEOUT_MS).toBe(900_000);
  });

  it("polls on the default 3 second cadence (fake timers)", async () => {
    jest.useFakeTimers();
    try {
      checkStatuses = ["valid"];
      loginPoller.start({ profileId: "p-fake", label: "Fake", paneId: "pane-fake" });
      jest.advanceTimersByTime(2999);
      expect(checkCalls).toHaveLength(0);
      await act(async () => {
        jest.advanceTimersByTime(1);
      });
      expect(checkCalls).toHaveLength(1);
      await act(async () => {
        for (let i = 0; i < 10; i += 1) await Promise.resolve();
      });
      expect(loginPoller.getSnapshot().status).toBe("succeeded");
    } finally {
      jest.useRealTimers();
      loginPoller.resetForTests();
    }
  });

  it("polls every interval and stops with succeeded + toast hint when valid", async () => {
    checkStatuses = ["warning", "valid"];
    loginPoller.start({
      profileId: "p1",
      label: "Alice",
      paneId: "pane-1",
      intervalMs: 5,
      timeoutMs: 10_000,
    });
    expect(loginPoller.getSnapshot().status).toBe("polling");

    await sleep(60);
    expect(loginPoller.getSnapshot().status).toBe("succeeded");
    expect(loginPoller.getSnapshot().label).toBe("Alice");
    expect(checkCalls.length).toBeGreaterThanOrEqual(2);

    const stoppedAt = checkCalls.length;
    await sleep(30);
    expect(checkCalls.length).toBe(stoppedAt);

    await renderToast();
    const text = page.container.textContent ?? "";
    expect(text).toContain("已登录 · Alice");
    const closeBtn = [...page.container.querySelectorAll<HTMLButtonElement>("button")].find(
      (b) => (b.textContent ?? "").trim() === "关闭登录终端",
    );
    expect(closeBtn).toBeDefined();

    await act(async () => {
      closeBtn!.click();
    });
    await sleep(5);
    expect(loginPoller.getSnapshot().status).toBe("idle");
  });

  it("closing the login terminal reports the pane id to the parent", async () => {
    checkStatuses = ["valid"];
    loginPoller.start({
      profileId: "p2",
      label: "Bob",
      paneId: "pane-9",
      intervalMs: 5,
      timeoutMs: 10_000,
    });
    await sleep(40);
    expect(loginPoller.getSnapshot().status).toBe("succeeded");

    let closedPane = "";
    await renderToast((paneId) => {
      closedPane = paneId;
    });
    const closeBtn = [...page.container.querySelectorAll<HTMLButtonElement>("button")].find(
      (b) => (b.textContent ?? "").trim() === "关闭登录终端",
    )!;
    await act(async () => {
      closeBtn.click();
    });
    expect(closedPane).toBe("pane-9");
    expect(loginPoller.getSnapshot().status).toBe("idle");
  });

  it("times out after timeoutMs, shows the manual-check hint and stops", async () => {
    checkStatuses = [];
    loginPoller.start({
      profileId: "p3",
      label: "Carol",
      paneId: "pane-3",
      intervalMs: 5,
      timeoutMs: 25,
    });
    await sleep(90);
    expect(loginPoller.getSnapshot().status).toBe("timeout");
    expect(checkCalls.length).toBeGreaterThan(0);

    const stoppedAt = checkCalls.length;
    await sleep(30);
    expect(checkCalls.length).toBe(stoppedAt);

    await renderToast();
    expect(page.container.textContent ?? "").toContain("可在设置 → Agent 里手动检测");
  });

  it("notifyPaneClosed stops polling immediately and cleans up", async () => {
    checkStatuses = [];
    loginPoller.start({
      profileId: "p4",
      label: "Dave",
      paneId: "pane-4",
      intervalMs: 5,
      timeoutMs: 10_000,
    });
    await sleep(25);
    expect(loginPoller.getSnapshot().status).toBe("polling");
    expect(checkCalls.length).toBeGreaterThan(0);

    // 不匹配的 pane 不应误停工作中的轮询。
    loginPoller.notifyPaneClosed("pane-other");
    expect(loginPoller.getSnapshot().status).toBe("polling");

    loginPoller.notifyPaneClosed("pane-4");
    expect(loginPoller.getSnapshot().status).toBe("idle");
    const stoppedAt = checkCalls.length;
    await sleep(30);
    expect(checkCalls.length).toBe(stoppedAt);
  });

  it("dismiss clears a succeeded state", async () => {
    checkStatuses = ["valid"];
    loginPoller.start({
      profileId: "p5",
      label: "Eve",
      paneId: "pane-5",
      intervalMs: 5,
      timeoutMs: 10_000,
    });
    await sleep(40);
    expect(loginPoller.getSnapshot().status).toBe("succeeded");
    loginPoller.dismiss();
    expect(loginPoller.getSnapshot().status).toBe("idle");
    expect(loginPoller.getSnapshot().profileId).toBeNull();
  });
});
