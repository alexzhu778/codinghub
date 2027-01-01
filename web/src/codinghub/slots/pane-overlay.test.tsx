import { afterEach, beforeEach, describe, expect, it } from "bun:test";
import { act, createElement, type ReactNode } from "react";

import { openPage, type Page } from "../../lib/page.fixture.ts";
import { SettingsProvider } from "../../lib/settings.ts";
import {
  CodingHubStatusProvider,
  useCodingHubStatus,
} from "../status/context.tsx";
import type { ActiveRotateEntry, MailPaneState } from "../status/types.ts";
import { CodingHubPaneOverlay } from "./pane-overlay.tsx";

let statusCtx: ReturnType<typeof useCodingHubStatus> | null = null;
function StatusProbe() {
  statusCtx = useCodingHubStatus();
  return null;
}

describe("CodingHubPaneOverlay subcli readonly (阶段 134 S1b)", () => {
  const descriptors = new Map<string, PropertyDescriptor | undefined>();
  let page: Page;
  let rotateEntries: ActiveRotateEntry[] = [];
  let mailPanes: Record<string, MailPaneState> = {};
  const originalFetch = globalThis.fetch;

  const fakeResponse = (payload: unknown, status = 200) =>
    ({
      ok: status >= 200 && status < 300,
      status,
      json: async () => payload,
    }) as unknown as Response;

  beforeEach(() => {
    rotateEntries = [];
    mailPanes = {};
    statusCtx = null;
    page = openPage("https://codinghub.example/");
    page.window.localStorage.setItem(
      "ovis:settings",
      JSON.stringify({ language: "zh" }),
    );
    for (const [key, value] of Object.entries({
      HTMLElement: page.window.HTMLElement,
      Node: page.window.Node,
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
        return fakeResponse({ panes: mailPanes });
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
    expect(banner!.textContent ?? "").toContain("当前会话重生失败，请点击「取消重生」解除阻塞");

    // paneId="leader"（hcTerm 名字）：绝不误显该条目的横幅，且全页恰一张横幅
    expect(bannerFor("leader")).toBeNull();
    expect(page.container.querySelectorAll('[data-ch-rotate-banner="1"]').length).toBe(1);
  });

  it("C1680 #5: 有真实 address 时不按 role 跨窗格误显，无 address 时按 role 兜底仅限同一项目", async () => {
    // 1) Entry WITHOUT real address -> role fallback must require same project
    rotateEntries = [
      {
        lifecycle: "rotating_blocked",
        hcTerm: "t-old",
        role: "leader",
        project: "proj-a",
        dir: "/proj/a",
      },
    ];
    await page.render(
      createElement(SettingsProvider, {
        children: createElement(CodingHubStatusProvider, {
          key: "case-1",
          children: createElement(
            "div",
            null,
            createElement(
              "div",
              { "data-layout-pane": "1", "data-pane-under-test": "proj-a-drifted" },
              createElement(CodingHubPaneOverlay, {
                paneId: "t-a-new",
                view: "terminal" as const,
                active: true,
                hasFrameHead: true,
                labels: { "codinghub.role": "leader", "ovis.workspace": "proj-a" },
              }),
            ),
            createElement(
              "div",
              { "data-layout-pane": "1", "data-pane-under-test": "proj-b-leader" },
              createElement(CodingHubPaneOverlay, {
                paneId: "t-b-leader",
                view: "terminal" as const,
                active: true,
                hasFrameHead: true,
                labels: { "codinghub.role": "leader", "ovis.workspace": "proj-b" },
              }),
            ),
            createElement(
              "div",
              { "data-layout-pane": "1", "data-pane-under-test": "no-proj-leader" },
              createElement(CodingHubPaneOverlay, {
                paneId: "t-anon-leader",
                view: "terminal" as const,
                active: true,
                hasFrameHead: true,
                labels: { "codinghub.role": "leader" },
              }),
            ),
          ),
        }),
      }),
    );
    for (let i = 0; i < 8; i += 1) {
      await act(async () => {
        await new Promise((resolve) => setTimeout(resolve, 15));
      });
    }
    const bannerFor = (key: string) =>
      page.container
        .querySelector(`[data-pane-under-test="${key}"]`)!
        .querySelector('[data-ch-rotate-banner="1"]');
    expect(bannerFor("proj-a-drifted")).not.toBeNull();
    expect(bannerFor("proj-b-leader")).toBeNull();
    expect(bannerFor("no-proj-leader")).toBeNull();

    // 2) Entry WITH real address -> match ONLY by address (never by hcTerm or role on another pane)
    rotateEntries = [
      {
        lifecycle: "rotating_blocked",
        hcTerm: "leader",
        address: "t-a-real",
        role: "leader",
        project: "proj-a",
        dir: "/proj/a",
      },
    ];
    await page.render(
      createElement(SettingsProvider, {
        children: createElement(CodingHubStatusProvider, {
          key: "case-2",
          children: createElement(
            "div",
            null,
            createElement(
              "div",
              { "data-layout-pane": "1", "data-pane-under-test": "real-addr" },
              createElement(CodingHubPaneOverlay, {
                paneId: "t-a-real",
                view: "terminal" as const,
                active: true,
                hasFrameHead: true,
                labels: { "codinghub.role": "leader", "ovis.workspace": "proj-a" },
              }),
            ),
            createElement(
              "div",
              { "data-layout-pane": "1", "data-pane-under-test": "same-proj-other-pane" },
              createElement(CodingHubPaneOverlay, {
                paneId: "t-a-other",
                view: "terminal" as const,
                active: true,
                hasFrameHead: true,
                labels: { "codinghub.role": "leader", "ovis.workspace": "proj-a" },
              }),
            ),
          ),
        }),
      }),
    );
    for (let i = 0; i < 8; i += 1) {
      await act(async () => {
        await new Promise((resolve) => setTimeout(resolve, 15));
      });
    }
    expect(bannerFor("real-addr")).not.toBeNull();
    expect(bannerFor("same-proj-other-pane")).toBeNull();
  });

  const renderGuardedPanes = async (paneIds: string[]) => {
    let ancestorContextMenus = 0;
    const paneFor = (paneId: string) =>
      createElement(
        "div",
        { "data-layout-pane": "1", "data-pane-under-test": paneId },
        createElement(
          "div",
          { "data-pane-body": "1" },
          createElement(CodingHubPaneOverlay, {
            paneId,
            view: "terminal" as const,
            active: true,
            hasFrameHead: true,
          }),
        ),
      );
    await page.render(
      createElement(SettingsProvider, {
        children: createElement(CodingHubStatusProvider, {
          children: createElement(
            "div",
            {
              "data-ancestor-capture": "1",
              onContextMenuCapture: () => {
                ancestorContextMenus += 1;
              },
            },
            createElement(StatusProbe),
            paneIds.map((id) => createElement("div", { key: id }, paneFor(id))),
          ),
        }),
      }),
    );
    for (let i = 0; i < 8; i += 1) {
      await act(async () => {
        await new Promise((resolve) => setTimeout(resolve, 15));
      });
    }
    const paneOf = (id: string) =>
      page.container.querySelector(
        `[data-pane-under-test="${id}"]`,
      ) as unknown as HTMLElement;
    const bodyOf = (id: string) =>
      page.container.querySelector(
        `[data-pane-under-test="${id}"] [data-pane-body="1"]`,
      ) as unknown as HTMLElement;
    return {
      paneOf,
      bodyOf,
      ancestorContextMenus: () => ancestorContextMenus,
    };
  };

  const dispatchLockedEvents = (target: HTMLElement) => {
    const results: Array<[string, boolean]> = [];
    const fire = (type: string, create: () => Event) => {
      const ev = create();
      target.dispatchEvent(ev);
      results.push([type, ev.defaultPrevented]);
    };
    fire("contextmenu", () =>
      new page.window.MouseEvent("contextmenu", {
        bubbles: true,
        cancelable: true,
        button: 2,
      }) as unknown as Event);
    fire("mousedown", () =>
      new page.window.MouseEvent("mousedown", {
        bubbles: true,
        cancelable: true,
        button: 2,
      }) as unknown as Event);
    fire("pointerdown", () =>
      new page.window.PointerEvent("pointerdown", {
        bubbles: true,
        cancelable: true,
        button: 2,
      }) as unknown as Event);
    fire("auxclick", () =>
      new page.window.MouseEvent("auxclick", {
        bubbles: true,
        cancelable: true,
        button: 1,
      }) as unknown as Event);
    fire("paste", () =>
      new page.window.Event("paste", {
        bubbles: true,
        cancelable: true,
      }) as unknown as Event);
    fire("drop", () =>
      new page.window.Event("drop", {
        bubbles: true,
        cancelable: true,
      }) as unknown as Event);
    fire("keydown", () =>
      new page.window.KeyboardEvent("keydown", {
        bubbles: true,
        cancelable: true,
        key: "a",
      }) as unknown as Event);
    return results;
  };

  it("I-362: 重生锁屏在 document 捕获期拦截右键/指针/粘贴/键盘且不触达祖先 React 捕获", async () => {
    rotateEntries = [
      {
        lifecycle: "rotating",
        hcTerm: "leader",
        address: "t1",
        role: "leader",
        project: "codinghub",
      },
    ];
    const { paneOf, bodyOf, ancestorContextMenus } =
      await renderGuardedPanes(["t1"]);

    expect(paneOf("t1").getAttribute("data-ch-pty-locked")).toBe("1");
    expect(
      page.container.querySelector('[data-ch-pty-lock-overlay="1"]'),
    ).not.toBeNull();

    const results = dispatchLockedEvents(bodyOf("t1"));
    for (const [type, prevented] of results) {
      expect(`${type}:${prevented}`).toBe(`${type}:true`);
    }
    expect(ancestorContextMenus()).toBe(0);

    // 解锁后立刻恢复：移除锁监听并允许祖先右键捕获正常触发
    rotateEntries = [];
    await act(async () => {
      await statusCtx!.refreshRotates();
    });
    await act(async () => {
      await new Promise((resolve) => setTimeout(resolve, 0));
    });
    expect(paneOf("t1").hasAttribute("data-ch-pty-locked")).toBe(false);
    const unlocked = new page.window.MouseEvent("contextmenu", {
      bubbles: true,
      cancelable: true,
      button: 2,
    }) as unknown as Event;
    bodyOf("t1").dispatchEvent(unlocked);
    expect(unlocked.defaultPrevented).toBe(false);
    expect(ancestorContextMenus()).toBe(1);
  });

  it("I-362: 邮局投递锁屏（mail locked）同样拦截全部事件且不触达祖先 React 捕获", async () => {
    mailPanes = { t1: { phase: "locked" } };
    const { paneOf, bodyOf, ancestorContextMenus } =
      await renderGuardedPanes(["t1"]);

    expect(paneOf("t1").getAttribute("data-ch-pty-locked")).toBe("1");
    const results = dispatchLockedEvents(bodyOf("t1"));
    for (const [type, prevented] of results) {
      expect(`${type}:${prevented}`).toBe(`${type}:true`);
    }
    expect(ancestorContextMenus()).toBe(0);

    mailPanes = {};
    await act(async () => {
      await statusCtx!.refreshMailState();
    });
    await act(async () => {
      await new Promise((resolve) => setTimeout(resolve, 0));
    });
    expect(paneOf("t1").hasAttribute("data-ch-pty-locked")).toBe(false);
    const unlocked = new page.window.MouseEvent("contextmenu", {
      bubbles: true,
      cancelable: true,
      button: 2,
    }) as unknown as Event;
    bodyOf("t1").dispatchEvent(unlocked);
    expect(unlocked.defaultPrevented).toBe(false);
    expect(ancestorContextMenus()).toBe(1);
  });

  it("I-362: rotating_blocked 不加锁，祖先右键回调正常触发", async () => {
    rotateEntries = [
      {
        lifecycle: "rotating_blocked",
        hcTerm: "leader",
        address: "t1",
        role: "leader",
        project: "codinghub",
      },
    ];
    const { paneOf, bodyOf, ancestorContextMenus } =
      await renderGuardedPanes(["t1"]);

    expect(paneOf("t1").hasAttribute("data-ch-pty-locked")).toBe(false);
    const ev = new page.window.MouseEvent("contextmenu", {
      bubbles: true,
      cancelable: true,
      button: 2,
    }) as unknown as Event;
    bodyOf("t1").dispatchEvent(ev);
    expect(ev.defaultPrevented).toBe(false);
    expect(ancestorContextMenus()).toBe(1);
  });
});
