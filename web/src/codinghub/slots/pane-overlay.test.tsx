import { afterEach, beforeEach, describe, expect, it } from "bun:test";
import { act, createElement, type ReactNode } from "react";

import { openPage, type Page } from "../../lib/page.fixture.ts";
import { SettingsProvider } from "../../lib/settings.ts";
import { CodingHubStatusProvider } from "../status/context.tsx";
import type { ActiveRotateEntry } from "../status/types.ts";
import { CodingHubPaneOverlay } from "./pane-overlay.tsx";

describe("CodingHubPaneOverlay subcli readonly (阶段 134 S1b)", () => {
  const descriptors = new Map<string, PropertyDescriptor | undefined>();
  let page: Page;
  let rotateEntries: ActiveRotateEntry[] = [];
  const originalFetch = globalThis.fetch;

  const fakeResponse = (payload: unknown, status = 200) =>
    ({
      ok: status >= 200 && status < 300,
      status,
      json: async () => payload,
    }) as unknown as Response;

  beforeEach(() => {
    rotateEntries = [];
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
    installStatusFetch();
  });

  function installStatusFetch() {
    globalThis.fetch = (async (input: unknown) => {
      const url = String(
        typeof input === "string"
          ? input
          : input instanceof URL
            ? input.href
            : (input as { url?: string })?.url ?? "",
      );
      if (url.includes("/_portal/api/rotate/active")) {
        return fakeResponse({ active: rotateEntries, locks: [] });
      }
      if (url.includes("/_portal/api/mail/state")) {
        return fakeResponse({ panes: {} });
      }
      if (url.includes("/_init/api/alerts")) {
        return fakeResponse({ alerts: [] });
      }
      return fakeResponse({}, 404);
    }) as unknown as typeof fetch;
  }

  afterEach(async () => {
    globalThis.fetch = originalFetch;
    await page.close();
    for (const [key, descriptor] of descriptors) {
      if (descriptor) Object.defineProperty(globalThis, key, descriptor);
      else Reflect.deleteProperty(globalThis, key);
    }
    descriptors.clear();
  });

  const renderOverlay = async (labels?: Record<string, string> | null) => {
    const tree: ReactNode = createElement(
      "div",
      { "data-layout-pane": "1" },
      createElement(
        "div",
        { "data-pane-body": "1" },
        createElement(CodingHubPaneOverlay, {
          paneId: "w1:p1",
          view: "terminal" as const,
          active: true,
          hasFrameHead: true,
          labels,
        }),
      ),
    );
    await page.render(
      createElement(SettingsProvider, { children: tree }),
    );
    // 从仓库根跑 bun test 时 web/bunfig 预加载未生效，zh 词典由 SettingsProvider 异步载入——等其落定。
    await act(async () => {
      await new Promise((resolve) => setTimeout(resolve, 30));
    });
    return {
      pane: page.one("[data-layout-pane]"),
      body: page.one("[data-pane-body]"),
    };
  };

  const dispatchKeydown = (target: HTMLElement) => {
    const event = new page.window.KeyboardEvent("keydown", {
      key: "a",
      bubbles: true,
      cancelable: true,
    }) as unknown as Event;
    target.dispatchEvent(event);
    return event;
  };

  it("renders the readonly banner with the job id and blocks keyboard input", async () => {
    const { pane, body } = await renderOverlay({
      kind: "subcli",
      job: "subcli1-20261211-abc",
    });

    const banner = page.one('[data-ch-subcli-readonly-banner="1"]');
    expect(banner.textContent).toBe("只读 · subcli subcli1-20261211-abc");
    expect(pane.getAttribute("data-ch-subcli-readonly")).toBe("1");

    const event = dispatchKeydown(body);
    expect(event.defaultPrevented).toBe(true);
  });

  it("renders the readonly banner without a job id when labels.job is absent", async () => {
    const { pane, body } = await renderOverlay({ kind: "subcli" });

    const banner = page.one('[data-ch-subcli-readonly-banner="1"]');
    expect(banner.textContent).toBe("只读 · subcli");
    expect(pane.getAttribute("data-ch-subcli-readonly")).toBe("1");
    expect(dispatchKeydown(body).defaultPrevented).toBe(true);
  });

  it("renders no readonly banner and does not block keyboard input on a normal pane", async () => {
    const { pane, body } = await renderOverlay(undefined);

    expect(page.container.querySelector('[data-ch-subcli-readonly-banner="1"]')).toBeNull();
    expect(pane.hasAttribute("data-ch-subcli-readonly")).toBe(false);
    expect(dispatchKeydown(body).defaultPrevented).toBe(false);
  });

  const renderRotateOverlays = async () => {
    const paneFor = (paneId: string) =>
      createElement(
        "div",
        { "data-layout-pane": "1", "data-pane-under-test": paneId },
        createElement(CodingHubPaneOverlay, {
          paneId,
          view: "terminal" as const,
          active: true,
          hasFrameHead: true,
        }),
      );
    await page.render(
      createElement(SettingsProvider, {
        children: createElement(CodingHubStatusProvider, {
          children: createElement("div", null, paneFor("t1xm"), paneFor("leader")),
        }),
      }),
    );
    // CodingHubStatusProvider 异步拉取 rotate/active，等待其落定（含 zh 词典）。
    for (let i = 0; i < 8; i += 1) {
      await act(async () => {
        await new Promise((resolve) => setTimeout(resolve, 15));
      });
    }
  };

  it("C651 #6: 按名字登记的 rotating_blocked 席位优先按 address 命中窗格横幅，另一窗格不误显", async () => {
    rotateEntries = [
      {
        lifecycle: "rotating_blocked",
        hcTerm: "leader",
        address: "t1xm",
        role: "leader",
        project: "codinghub",
      },
    ];
    await renderRotateOverlays();

    const bannerFor = (paneId: string) =>
      page.container
        .querySelector(`[data-pane-under-test="${paneId}"]`)!
        .querySelector('[data-ch-rotate-banner="1"]');

    // paneId="t1xm"（真实地址）：必须渲染橙色新生阻塞横幅（rotating_blocked 样式类）
    const banner = bannerFor("t1xm");
    expect(banner).not.toBeNull();
    expect(banner!.classList.contains("rotating_blocked")).toBe(true);
    expect(banner!.textContent ?? "").toContain("重生已阻塞");

    // paneId="leader"（hcTerm 名字）：绝不误显该条目的横幅，且全页恰一张横幅
    expect(bannerFor("leader")).toBeNull();
    expect(page.container.querySelectorAll('[data-ch-rotate-banner="1"]').length).toBe(1);
  });
});
