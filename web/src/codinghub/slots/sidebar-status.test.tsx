import { afterEach, beforeEach, describe, expect, it } from "bun:test";
import { readFileSync } from "node:fs";
import { join } from "node:path";
import { act, createElement, Fragment } from "react";

import { openPage, type Page } from "../../lib/page.fixture.ts";
import { SettingsProvider } from "../../lib/settings.ts";
import { CodingHubStatusProvider, useCodingHubStatus } from "../status/context.tsx";
import type { ActiveRotateEntry } from "../status/types.ts";
import {
  CodingHubSidebarStatus,
  findPaneIdForRotate,
  pickRotateTarget,
  type SidebarStatusMachineLike,
  type SidebarStatusPaneLike,
} from "./sidebar-status.tsx";

const webRoot = join(import.meta.dir, "..", "..", "..");

function machineWithPanes(
  panes: readonly SidebarStatusPaneLike[],
): SidebarStatusMachineLike[] {
  return [{ id: "local", snapshot: { panes: [...panes] } }];
}

describe("CodingHubSidebarStatus 新生徽标定位（I-313 ②）", () => {
  const descriptors = new Map<string, PropertyDescriptor | undefined>();
  let page: Page;
  let activeRotates: ActiveRotateEntry[] = [];
  let openedUrls: string[] = [];
  const originalFetch = globalThis.fetch;

  const fakeResponse = (payload: unknown, status = 200) =>
    ({
      ok: status >= 200 && status < 300,
      status,
      json: async () => payload,
    }) as unknown as Response;

  beforeEach(() => {
    activeRotates = [];
    openedUrls = [];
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
    (page.window as unknown as { open: (...args: unknown[]) => null }).open = (...args: unknown[]) => {
      openedUrls.push(String(args[0] ?? ""));
      return null;
    };
    globalThis.fetch = (async (input: unknown) => {
      const url = String(
        typeof input === "string"
          ? input
          : input instanceof URL
            ? input.href
            : (input as { url?: string })?.url ?? "",
      );
      if (url.includes("/_portal/api/rotate/active")) {
        return fakeResponse({ active: activeRotates, locks: [] });
      }
      if (url.includes("/_portal/api/mail/state")) {
        return fakeResponse({ panes: {} });
      }
      if (url.includes("/_init/api/alerts")) {
        return fakeResponse({ alerts: [] });
      }
      return fakeResponse({}, 404);
    }) as unknown as typeof fetch;
  });

  afterEach(async () => {
    globalThis.fetch = originalFetch;
    await page.close();
    for (const [key, descriptor] of descriptors) {
      if (descriptor) Object.defineProperty(globalThis, key, descriptor);
      else Reflect.deleteProperty(globalThis, key);
    }
    descriptors.clear();
  });

  const flush = async () => {
    for (let i = 0; i < 6; i += 1) {
      await act(async () => {
        await new Promise((r) => setTimeout(r, 10));
      });
    }
  };

  let refreshRotatesFn: (() => Promise<void>) | null = null;
  function RefreshProbe() {
    refreshRotatesFn = useCodingHubStatus().refreshRotates;
    return null;
  }

  const renderStatus = async (
    machines: SidebarStatusMachineLike[],
    onFocusRotateTarget: (paneId: string) => void,
  ) => {
    await page.render(
      createElement(
        SettingsProvider,
        {
          children: createElement(
            CodingHubStatusProvider,
            {
              children: createElement(Fragment, {
                children: [
                  createElement(CodingHubSidebarStatus, {
                    key: "status",
                    machines,
                    onFocusRotateTarget,
                  }),
                  createElement(RefreshProbe, { key: "probe" }),
                ],
              }),
            },
          ),
        },
      ),
    );
    await flush();
  };

  const refreshRotates = async () => {
    expect(refreshRotatesFn).not.toBeNull();
    await act(async () => {
      await refreshRotatesFn!();
    });
    await flush();
  };

  const clickBadge = async () => {
    const badge = page.container.querySelector<HTMLButtonElement>(
      ".ch-sidebar-rotate-badge",
    )!;
    expect(badge).not.toBeNull();
    await act(async () => {
      badge.click();
    });
    await flush();
  };

  it("纯函数：blocked 优先于第一个；只按 address/hcTerm 精确命中（C645-3 无 role 回落）", () => {
    const running: ActiveRotateEntry = {
      role: "leader",
      lifecycle: "rotating",
      address: "t-running",
      project: "codinghub",
    };
    const blocked: ActiveRotateEntry = {
      role: "supervisor",
      lifecycle: "rotating_blocked",
      hcTerm: "term-blocked",
      project: "codinghub",
    };
    expect(pickRotateTarget([running, blocked])).toBe(blocked);
    expect(pickRotateTarget([running])).toBe(running);
    expect(pickRotateTarget([])).toBeNull();

    const machines = machineWithPanes([
      { pane_id: "pane-running", terminal_id: "t-running", label: "leader", cwd: "/tmp/demo/project/codinghub" },
      { pane_id: "pane-blocked", terminal_id: "term-blocked", label: "supervisor", cwd: "/tmp/demo/project/codinghub" },
    ]);
    expect(findPaneIdForRotate(machines, blocked)).toBe("pane-blocked");
    expect(findPaneIdForRotate(machines, running)).toBe("pane-running");
    // C645-3：无 address/hcTerm 时绝不按 role 回落（即便同项目同名 leader/supervisor）
    expect(
      findPaneIdForRotate(machines, {
        role: "supervisor",
        lifecycle: "rotating",
        project: "codinghub",
        dir: "/tmp/demo/project/codinghub",
      }),
    ).toBeNull();
    // 另一项目存在同名 leader 窗格但 address/hcTerm 不匹配：返回 null，绝不跨项目选中
    expect(
      findPaneIdForRotate(machines, {
        role: "leader",
        lifecycle: "rotating",
        address: "t-other-project-leader",
        hcTerm: "term-other-project-leader",
        project: "other-project",
        dir: "/tmp/other-project",
      }),
    ).toBeNull();
    expect(findPaneIdForRotate(machines, { role: "nobody", lifecycle: "rotating" })).toBeNull();
    expect(findPaneIdForRotate(undefined, running)).toBeNull();
  });

  it("点击徽标优先定位 rotating_blocked 窗格并触发回调，绝不 window.open", async () => {
    activeRotates = [
      { role: "leader", lifecycle: "rotating", address: "t-running", project: "codinghub" },
      { role: "supervisor", lifecycle: "rotating_blocked", hcTerm: "term-blocked", project: "codinghub" },
    ];
    const focused: string[] = [];
    await renderStatus(
      machineWithPanes([
        { pane_id: "pane-running", terminal_id: "t-running", label: "leader", cwd: "/tmp/demo/project/codinghub" },
        { pane_id: "pane-blocked", terminal_id: "term-blocked", label: "supervisor", cwd: "/tmp/demo/project/codinghub" },
      ]),
      (paneId) => focused.push(paneId),
    );
    await clickBadge();
    expect(focused).toEqual(["pane-blocked"]);
    expect(openedUrls).toEqual([]);
    expect(page.container.querySelector("[data-ch-sidebar-rotate-not-found='1']")).toBeNull();
  });

  it("无 blocked 时定位第一个条目（按 address 命中）", async () => {
    activeRotates = [
      { role: "leader", lifecycle: "rotating", address: "t-running", project: "codinghub" },
    ];
    const focused: string[] = [];
    await renderStatus(
      machineWithPanes([
        { pane_id: "pane-running", terminal_id: "t-running", label: "leader", cwd: "/tmp/demo/project/codinghub" },
      ]),
      (paneId) => focused.push(paneId),
    );
    await clickBadge();
    expect(focused).toEqual(["pane-running"]);
    expect(openedUrls).toEqual([]);
  });

  it("找不到窗格时内联 role=status 提示，不跳转不报错", async () => {
    activeRotates = [
      { role: "leader", lifecycle: "rotating_blocked", hcTerm: "t-missing", project: "codinghub" },
    ];
    const focused: string[] = [];
    await renderStatus(
      machineWithPanes([
        { pane_id: "pane-other", terminal_id: "t-other", label: "someone-else", cwd: "/tmp/other" },
      ]),
      (paneId) => focused.push(paneId),
    );
    await clickBadge();
    expect(focused).toEqual([]);
    expect(openedUrls).toEqual([]);
    const hint = page.container.querySelector("[data-ch-sidebar-rotate-not-found='1']")!;
    expect(hint).not.toBeNull();
    expect(hint.getAttribute("role")).toBe("status");
    expect(hint.textContent ?? "").toContain("未在当前页面找到正在新生的会话");
  });

  it("C645-3: 同名 leader 跨项目不选中；未找到提示在目标变化/清空时自动消失", async () => {
    // 另一项目同名 leader 窗格存在，但当前目标 address/hcTerm 均不匹配 → 未找到
    activeRotates = [
      {
        role: "leader",
        lifecycle: "rotating",
        address: "t-mine",
        hcTerm: "term-mine",
        project: "codinghub",
        phase: "phase1",
      },
    ];
    const focused: string[] = [];
    await renderStatus(
      machineWithPanes([
        {
          pane_id: "pane-other-leader",
          terminal_id: "t-other",
          hcTerm: "term-other",
          label: "leader",
          cwd: "/tmp/other-project",
        },
      ]),
      (paneId) => focused.push(paneId),
    );
    await clickBadge();
    expect(focused).toEqual([]);
    expect(
      page.container.querySelector("[data-ch-sidebar-rotate-not-found='1']"),
    ).not.toBeNull();

    // 目标条目变化（address/hcTerm/role/lifecycle 变化）→ 提示自动消失（无需再次点击）
    activeRotates = [
      {
        role: "leader",
        lifecycle: "rotating",
        address: "t-other-target",
        hcTerm: "term-other-target",
        project: "codinghub",
        phase: "phase1",
      },
    ];
    await refreshRotates();
    expect(page.container.querySelector(".ch-sidebar-rotate-badge")).not.toBeNull();
    expect(page.container.querySelector("[data-ch-sidebar-rotate-not-found='1']")).toBeNull();

    // 再次触发未找到后，activeRotates 清空（新生结束）→ 徽标与提示一并消失
    await clickBadge();
    expect(
      page.container.querySelector("[data-ch-sidebar-rotate-not-found='1']"),
    ).not.toBeNull();
    activeRotates = [];
    await refreshRotates();
    expect(page.container.querySelector("[data-ch-sidebar-rotate-not-found='1']")).toBeNull();
    expect(page.container.querySelector(".ch-sidebar-rotate-badge")).toBeNull();

    // 清空后若出现新目标，未点击前不得复现旧提示
    activeRotates = [
      {
        role: "leader",
        lifecycle: "rotating",
        address: "t-new-target",
        hcTerm: "term-new-target",
        project: "codinghub",
        phase: "phase1",
      },
    ];
    await refreshRotates();
    expect(page.container.querySelector(".ch-sidebar-rotate-badge")).not.toBeNull();
    expect(page.container.querySelector("[data-ch-sidebar-rotate-not-found='1']")).toBeNull();
    expect(focused).toEqual([]);
    expect(openedUrls).toEqual([]);
  });

  it("I-314 纯函数：双项目同名 leader 只按 address 窗格编号精确定位；address null/缺失绝不按 label/name 命中", () => {
    const machines = machineWithPanes([
      { pane_id: "t2ab", label: "leader", name: "leader", cwd: "/tmp/project-b" },
      { pane_id: "t1xm", label: "leader", name: "leader", cwd: "/tmp/project-a" },
    ]);
    // address 为真实窗格地址：精准跳到 t1xm，不被先出现的同名 leader 窗格误导
    expect(
      findPaneIdForRotate(machines, {
        role: "leader",
        lifecycle: "rotating",
        address: "t1xm",
        hcTerm: "leader",
        project: "project-a",
      }),
    ).toBe("t1xm");
    // address 非空但不匹配时不得回落 hcTerm 去命中别的窗格编号
    expect(
      findPaneIdForRotate(machines, {
        role: "leader",
        lifecycle: "rotating",
        address: "t-missing",
        hcTerm: "t1xm",
        project: "project-a",
      }),
    ).toBeNull();
    // address 显式 null（后端解析不出真实地址）：直接 null，即使 hcTerm 能命中窗格编号也不命中
    expect(
      findPaneIdForRotate(machines, {
        role: "leader",
        lifecycle: "rotating",
        address: null as unknown as string,
        hcTerm: "leader",
        project: "project-a",
      }),
    ).toBeNull();
    expect(
      findPaneIdForRotate(machines, {
        role: "leader",
        lifecycle: "rotating",
        address: null as unknown as string,
        hcTerm: "t1xm",
        project: "project-a",
      }),
    ).toBeNull();
    // address 缺失（undefined）才回落 hcTerm 比对窗格编号——但绝不比对 label/name
    expect(
      findPaneIdForRotate(machines, {
        role: "leader",
        lifecycle: "rotating",
        hcTerm: "leader",
        project: "project-a",
      }),
    ).toBeNull();
    expect(
      findPaneIdForRotate(machines, {
        role: "leader",
        lifecycle: "rotating",
        hcTerm: "t1xm",
        project: "project-a",
      }),
    ).toBe("t1xm");
  });

  it("I-314: address 为 null 时点击徽标展示未找到提示、不按 label/name 跳转", async () => {
    activeRotates = [
      {
        role: "leader",
        lifecycle: "rotating",
        address: null as unknown as string,
        hcTerm: "leader",
        project: "project-a",
      },
    ];
    const focused: string[] = [];
    await renderStatus(
      machineWithPanes([
        { pane_id: "t2ab", label: "leader", name: "leader", cwd: "/tmp/project-b" },
        { pane_id: "t1xm", label: "leader", name: "leader", cwd: "/tmp/project-a" },
      ]),
      (paneId) => focused.push(paneId),
    );
    await clickBadge();
    expect(focused).toEqual([]);
    expect(openedUrls).toEqual([]);
    const hint = page.container.querySelector("[data-ch-sidebar-rotate-not-found='1']")!;
    expect(hint).not.toBeNull();
    expect(hint.getAttribute("role")).toBe("status");
    expect(hint.textContent ?? "").toContain("未在当前页面找到正在新生的会话");
  });

  it("静态断言：FALLBACK_PORT 与 openFallbackTitle 已彻底删除、新提示键在位", () => {
    const config = readFileSync(join(webRoot, "src/codinghub/config.ts"), "utf8");
    expect(config).not.toContain("FALLBACK_PORT");
    expect(config).not.toContain("7318");
    for (const lang of ["en", "zh"] as const) {
      const dict = readFileSync(join(webRoot, `src/codinghub/i18n/${lang}.ts`), "utf8");
      expect(dict).not.toContain("status.rotate.openFallbackTitle");
      expect(dict).toContain("status.rotate.notFound");
      expect(dict).toContain("status.rotate.focusTitle");
    }
    const sidebarSource = readFileSync(
      join(webRoot, "src/codinghub/slots/sidebar-status.tsx"),
      "utf8",
    );
    expect(sidebarSource).not.toContain("window.open");
    expect(sidebarSource).not.toContain("FALLBACK_PORT");
    // C645-3：按 role 回落整段删除，源码不得残留回落标识
    expect(sidebarSource).not.toContain("roleHits");
    expect(sidebarSource).not.toContain("paneTitles");
    expect(sidebarSource).not.toContain("paneMatchesProject");
  });
});
