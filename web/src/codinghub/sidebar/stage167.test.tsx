import { afterEach, beforeEach, describe, expect, it } from "bun:test";
import { act, createElement } from "react";

import type { HerdrPane } from "../../../shared/protocol.ts";
import { openPage, type Page } from "../../lib/page.fixture.ts";
import { SettingsProvider } from "../../lib/settings.ts";
import { SessionRow } from "./SessionRow.tsx";
import { en as enText } from "../i18n/en.ts";
import { zh as zhText } from "../i18n/zh.ts";
import {
  computeSessionMenuState,
  extractRotateLifecycleLabel,
  extractRotateRoleLabel,
  findActiveRotateForPane,
  isRotateBlocked,
} from "./logic.ts";
import type { CodingHubWorkspace, WorkspaceMember } from "./types.ts";

function fakePane(id: string, cwd: string, extra: Record<string, unknown> = {}): HerdrPane {
  return {
    pane_id: id,
    tab_id: `tab-${id}`,
    terminal_id: id,
    workspace_id: "hw-1",
    focused: false,
    revision: 1,
    agent_status: "idle",
    cwd,
    foreground_cwd: cwd,
    agent: "claude",
    display_agent: "claude",
    title: `Title ${id}`,
    label: id,
    ...extra,
  } as HerdrPane;
}

const MEMBER: WorkspaceMember = {
  name: "leader",
  position: "leader",
  hcTerm: "leader",
  terminal: "p-leader",
  nativeId: "nat-leader",
};

const WS: CodingHubWorkspace = {
  id: "ws-167",
  dir: "/tmp/demo/project/codinghub",
  name: "CodingHub",
  kind: "project",
  pinned: true,
  order: 1,
  rosterHash: "hash-167",
  members: [MEMBER],
};

interface RecordedCall {
  method: string;
  url: string;
  body: Record<string, unknown> | null;
}

function response(body: unknown, status = 200): Response {
  return {
    ok: status >= 200 && status < 300,
    status,
    json: async () => body,
  } as unknown as Response;
}

describe("Stage 167 W0-6 / D-109 pure logic", () => {
  it("C971/C972 keeps the active-seat close refusal actionable in both locales", () => {
    expect(zhText["session.close.seatActiveHint"]).toBe("请先在团队配置中移除该席位，再关闭会话");
    expect(enText["session.close.seatActiveHint"]).toBe(
      "Remove this seat in Team config before closing the session",
    );
  });

  it("detects rotating / rotating_blocked from specialState and residual lifecycle labels", () => {
    expect(isRotateBlocked({ specialState: "rotating" })).toBe(true);
    expect(isRotateBlocked({ specialState: "rotating_blocked" })).toBe(true);
    expect(isRotateBlocked({ specialState: "none", pane: { state_labels: { "codinghub.lifecycle": "rotating" } } })).toBe(true);
    expect(
      isRotateBlocked({
        specialState: "none",
        pane: { labels: ["codinghub.lifecycle=rotating_blocked", "codinghub.role=leader"] },
      }),
    ).toBe(true);
    expect(isRotateBlocked({ specialState: "none", pane: { labels: { "codinghub.lifecycle": "idle" } } })).toBe(false);
    expect(isRotateBlocked({ specialState: "none", pane: { labels: {} } })).toBe(false);
    expect(isRotateBlocked({ specialState: "reviving" })).toBe(false);
  });

  it("extracts lifecycle and role labels from object / array label shapes", () => {
    expect(extractRotateLifecycleLabel({ lifecycle: "Rotating_Blocked" })).toBe("rotating_blocked");
    expect(extractRotateLifecycleLabel({ state_labels: { "codinghub.lifecycle": "rotating" } })).toBe("rotating");
    expect(extractRotateLifecycleLabel({ labels: ["lifecycle=rotating", "x=1"] })).toBe("rotating");
    expect(extractRotateLifecycleLabel({ labels: ["x=1"] })).toBe("");
    expect(extractRotateLifecycleLabel(null)).toBe("");

    expect(extractRotateRoleLabel({ labels: { "codinghub.role": "leader" } })).toBe("leader");
    expect(extractRotateRoleLabel({ state_labels: ["codinghub.seat=supervisor"] })).toBe("supervisor");
    expect(extractRotateRoleLabel({ labels: { unrelated: "1" } })).toBe("");
    expect(extractRotateRoleLabel(undefined)).toBe("");
  });

  it("matches a pane without a roster member to its active rotate entry", () => {
    const rot = { dir: WS.dir, role: "leader", hcTerm: "leader", lifecycle: "rotating_blocked" };
    expect(
      findActiveRotateForPane({
        activeRotates: [rot],
        workspaceDir: WS.dir,
        member: null,
        pane: { pane_id: "p-leader", terminal_id: "t1", label: "leader" },
      }),
    ).toBe(rot);
    expect(
      findActiveRotateForPane({
        activeRotates: [rot],
        workspaceDir: "/tmp/other",
        member: null,
        pane: { pane_id: "p-x" },
      }),
    ).toBeNull();
  });

  it("unblocks human-seat close/rotate under rotating state while idle seats keep seat_active protection", () => {
    const idle = computeSessionMenuState({
      member: MEMBER,
      isProject: true,
      specialState: "none",
    });
    expect(idle.canClose).toBe(false);
    expect(idle.closeDisabledReason).toBe("seat_active");
    expect(idle.rotateActionsDisabled).toBe(false);
    expect(idle.showCancelRotate).toBe(false);

    for (const specialState of ["rotating", "rotating_blocked"] as const) {
      const rotating = computeSessionMenuState({
        member: MEMBER,
        isProject: true,
        specialState,
      });
      expect(rotating.canClose).toBe(true);
      expect(rotating.closeDisabledReason).toBeNull();
      expect(rotating.rotateActionsDisabled).toBe(true); // 仅原 agent 重生保留禁用（W0-6 五类之外）
      expect(rotating.showCancelRotate).toBe(true);
    }

    const labelBlocked = computeSessionMenuState({
      member: MEMBER,
      isProject: true,
      specialState: "none",
      rotateBlocked: true,
    });
    expect(labelBlocked.canClose).toBe(true);
    expect(labelBlocked.showCancelRotate).toBe(true);
  });
});

describe("Stage 167 W0-6 / D-109 SessionRow interactions", () => {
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
    descriptors.set("fetch", Object.getOwnPropertyDescriptor(globalThis, "fetch"));
    descriptors.set("Headers", Object.getOwnPropertyDescriptor(globalThis, "Headers"));
    descriptors.set("AbortController", Object.getOwnPropertyDescriptor(globalThis, "AbortController"));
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

  const flush = async () => {
    await act(async () => { await new Promise((r) => setTimeout(r, 0)); });
    await act(async () => { await new Promise((r) => setTimeout(r, 0)); });
  };

  const bodyEl = () => page.window.document.body as unknown as HTMLElement;

  const installFetchMock = (opts: {
    cancelStatus?: number;
    cancelError?: string;
    cancelGate?: Promise<void>;
    killStatus?: number;
    killBody?: unknown;
  } = {}) => {
    const calls: RecordedCall[] = [];
    globalThis.fetch = (async (input: string | URL | Request, init?: RequestInit) => {
      const url = typeof input === "string" ? input : input instanceof URL ? input.href : input.url;
      const method = String(init?.method ?? "GET").toUpperCase();
      let body: Record<string, unknown> | null = null;
      if (typeof init?.body === "string") {
        try {
          const parsed: unknown = JSON.parse(init.body);
          body = parsed && typeof parsed === "object" ? (parsed as Record<string, unknown>) : null;
        } catch {
          body = null;
        }
      }
      calls.push({ method, url, body });
      if (url.startsWith("/_portal/api/rotate/cancel")) {
        if (opts.cancelGate) await opts.cancelGate;
        if (opts.cancelStatus && opts.cancelStatus >= 400) {
          return response({ error: opts.cancelError ?? "cancel_failed" }, opts.cancelStatus);
        }
        return response({ ok: true });
      }
      if (url.startsWith("/_init/api/rotate/capabilities")) {
        return response({
          ok: true,
          agents: [
            {
              engine: "claude",
              label: "Claude",
              models: [{ id: "claude-sonnet", label: "Sonnet", efforts: ["low", "high"] }],
              efforts: ["low", "high"],
            },
            { engine: "codex", label: "Codex", models: [{ id: "gpt-5", label: "GPT-5", efforts: [] }], efforts: [] },
          ],
        });
      }
      if (url.startsWith("/_panel/api/v1/profiles")) {
        return response([{ id: "prof-1", agent: "claude", name: "Profile One", authKind: "oauth" }]);
      }
      if (url.includes("/switch-options")) {
        return response({
          agent: "claude",
          allowed: true,
          currentProfileId: "prof-1",
          currentProfileName: "Profile One",
          options: [
            { profileId: "prof-1", name: "Profile One", isNative: false, isCurrent: true, selectable: true },
            { profileId: "builtin-host-claude", name: "原生鉴权", isNative: true, isCurrent: false, selectable: true },
          ],
        });
      }
      if (url.startsWith("/_init/api/rotate/trigger")) {
        return response({ ok: true, message: "rotate started" });
      }
      if (url.includes("/kill")) {
        if (opts.killStatus && opts.killStatus >= 400) {
          return response(opts.killBody ?? { error: "kill_failed" }, opts.killStatus);
        }
        return response({ ok: true });
      }
      if (url.includes("/switch-profile") || url.includes("/restart") || method === "DELETE") {
        return response({ ok: true, deleted: true });
      }
      return response({ ok: true });
    }) as unknown as typeof fetch;
    return calls;
  };

  const renderRow = async (opts: {
    specialState?: "none" | "rotating" | "rotating_blocked";
    member?: WorkspaceMember | null;
    paneExtra?: Record<string, unknown>;
    onChanged?: () => void;
  } = {}) => {
    const pane = fakePane("p-leader", WS.dir, opts.paneExtra ?? {});
    await page.render(
      createElement(SettingsProvider, {
        children: createElement(SessionRow, {
          pane,
          workspace: WS,
          member: opts.member === undefined ? MEMBER : opts.member,
          specialState: opts.specialState ?? "none",
          selected: false,
          onSelect: () => {},
          onChanged: opts.onChanged ?? (() => {}),
        }),
      }),
    );
    await flush();
  };

  const menuItem = (label: string): HTMLButtonElement => {
    const items = [...bodyEl().querySelectorAll<HTMLButtonElement>('[role="menuitem"]')];
    const found = items.find((b) => (b.textContent ?? "") === label);
    if (!found) throw new Error(`menu item not found: ${label}`);
    return found;
  };

  const openRowMenu = async () => {
    const trigger = bodyEl().querySelector<HTMLButtonElement>('button[aria-expanded="false"]')!;
    await act(async () => { trigger.click(); });
    await flush();
  };

  const clickMenuItem = async (label: string) => {
    const item = menuItem(label);
    await act(async () => { item.click(); });
    await flush();
  };

  const cancelIndex = (calls: readonly RecordedCall[]) =>
    calls.findIndex((c) => c.method === "POST" && c.url === "/_portal/api/rotate/cancel");

  const actionIndex = (calls: readonly RecordedCall[], predicate: (c: RecordedCall) => boolean) =>
    calls.findIndex((c) => predicate(c));

  it("does not disable the human actions under rotating / rotating_blocked; Switch account follows M19/M20", async () => {
    for (const specialState of ["rotating", "rotating_blocked"] as const) {
      installFetchMock();
      await renderRow({ specialState });
      await openRowMenu();
      expect(menuItem("Force rotate").disabled).toBe(false);
      expect(menuItem("Rotate (switch agent)").disabled).toBe(false);
      // D-112 M19：rotating 整体置灰锁定；M20：rotating_blocked 可点开（候选由后端限定原环境）
      expect(menuItem("Switch account").disabled).toBe(specialState === "rotating");
      expect(menuItem("Close session").disabled).toBe(false);
      const items = [...bodyEl().querySelectorAll<HTMLButtonElement>('[role="menuitem"]')];
      expect(items.find((b) => (b.textContent ?? "") === "Restart session")).toBeUndefined();
      await page.close();
      page = openPage("https://codinghub.example/");
      // Re-bind globals for the fresh page (happy-dom classes stay shared, but document changed).
      for (const [key, value] of Object.entries({
        HTMLElement: page.window.HTMLElement,
        Event: page.window.Event,
        localStorage: page.window.localStorage,
        sessionStorage: page.window.sessionStorage,
        matchMedia: page.window.matchMedia.bind(page.window),
      })) {
        Object.defineProperty(globalThis, key, { configurable: true, value });
      }
      Object.assign(page.window, { setTimeout, clearTimeout });
    }
  });

  it("Force rotate: cancelRotate precedes triggerRotate under rotating", async () => {
    const calls = installFetchMock();
    await renderRow({ specialState: "rotating" });
    await openRowMenu();
    await clickMenuItem("Force rotate");
    const confirm = bodyEl().querySelector<HTMLButtonElement>('[data-rotate-confirm="1"]')!;
    expect(confirm.disabled).toBe(false);
    await act(async () => { confirm.click(); });
    await flush();
    await flush();
    const ci = cancelIndex(calls);
    const ti = actionIndex(calls, (c) => c.url === "/_init/api/rotate/trigger");
    expect(ci).toBeGreaterThanOrEqual(0);
    expect(ti).toBeGreaterThan(ci);
    expect(calls[ci]!.body).toEqual({ workspaceId: WS.id, name: "leader" });
    expect(calls[ti]!.body).toMatchObject({ dir: WS.dir, role: "leader", mode: "force" });
  });

  it("Switch-agent rotate: cancelRotate precedes triggerRotate (mode auto) under rotating_blocked", async () => {
    const calls = installFetchMock();
    await renderRow({ specialState: "rotating_blocked" });
    await openRowMenu();
    await clickMenuItem("Rotate (switch agent)");
    const confirm = bodyEl().querySelector<HTMLButtonElement>('[data-rotate-confirm="1"]')!;
    expect(confirm.disabled).toBe(false);
    await act(async () => { confirm.click(); });
    await flush();
    await flush();
    const ci = cancelIndex(calls);
    const ti = actionIndex(calls, (c) => c.url === "/_init/api/rotate/trigger");
    expect(ci).toBeGreaterThanOrEqual(0);
    expect(ti).toBeGreaterThan(ci);
    expect(calls[ti]!.body).toMatchObject({ dir: WS.dir, role: "leader", mode: "auto", targetEngine: "claude" });
  });

  it("Switch account: cancelRotate precedes switch-profile under rotating_blocked (M20 in-place recovery)", async () => {
    const calls = installFetchMock();
    await renderRow({ specialState: "rotating_blocked" });
    await openRowMenu();
    await clickMenuItem("Switch account");
    const confirm = bodyEl().querySelector<HTMLButtonElement>('[data-switch-profile-confirm="1"]');
    expect(confirm).not.toBeNull();
    expect(confirm!.disabled).toBe(false);
    await act(async () => { confirm!.click(); });
    await flush();
    const ci = cancelIndex(calls);
    const si = actionIndex(calls, (c) => c.url.includes("/instances/p-leader/switch-profile"));
    expect(ci).toBeGreaterThanOrEqual(0);
    expect(si).toBeGreaterThan(ci);
    expect(calls[si]!.body).toMatchObject({ profileId: "prof-1", sessionId: "nat-leader" });
  });

  it("Close session: active seat cancels first, then shows actionable seat_active refusal without DELETE", async () => {
    const calls = installFetchMock({
      killStatus: 409,
      killBody: {
        error: "该终端为项目在职席位，请先在团队配置中移除该席位",
        code: "seat_active",
      },
    });
    let changed = 0;
    await renderRow({ specialState: "rotating", onChanged: () => { changed += 1; } });
    await openRowMenu();
    await clickMenuItem("Close session");
    await flush();
    const ci = cancelIndex(calls);
    const ki = actionIndex(calls, (c) => c.url.includes("/instances/p-leader/kill"));
    expect(ci).toBeGreaterThanOrEqual(0);
    expect(ki).toBeGreaterThan(ci);
    expect(calls.some((c) => c.method === "DELETE" && c.url.includes("/instances/p-leader"))).toBe(false);
    expect(changed).toBe(0);
    const alert = bodyEl().querySelector<HTMLElement>('[role="alert"]');
    expect(alert?.textContent ?? "").toBe("Remove this seat in Team config before closing the session");
    // Refusal must not leave the row spinning: the menu is usable again.
    await openRowMenu();
    expect(menuItem("Close session").disabled).toBe(false);
  });

  it("Close session: non-seat temporary session cancels first, then kill and DELETE succeed", async () => {
    const calls = installFetchMock();
    let changed = 0;
    await renderRow({
      specialState: "rotating",
      member: null,
      paneExtra: { labels: ["codinghub.role=leader"] },
      onChanged: () => { changed += 1; },
    });
    await openRowMenu();
    await clickMenuItem("Close session");
    await flush();
    const ci = cancelIndex(calls);
    const ki = actionIndex(calls, (c) => c.url.includes("/instances/p-leader/kill"));
    const di = actionIndex(calls, (c) => c.method === "DELETE" && c.url.includes("/instances/p-leader"));
    expect(ci).toBeGreaterThanOrEqual(0);
    expect(ki).toBeGreaterThan(ci);
    expect(di).toBeGreaterThan(ki);
    expect(changed).toBe(1);
    expect(bodyEl().querySelector('[data-session-row="p-leader"]')).toBeNull();
  });

  it("visible residual lifecycle label triggers cancel even when specialState is none", async () => {
    const calls = installFetchMock();
    await renderRow({
      specialState: "none",
      paneExtra: { labels: ["codinghub.lifecycle=rotating_blocked", "codinghub.role=leader"] },
    });
    await openRowMenu();
    await clickMenuItem("Close session");
    await flush();
    const ci = cancelIndex(calls);
    const ki = actionIndex(calls, (c) => c.url.includes("/instances/p-leader/kill"));
    expect(ci).toBeGreaterThanOrEqual(0);
    expect(ki).toBeGreaterThan(ci);
  });

  it("cancel failure aborts the original action and surfaces a visible alert, then recovers", async () => {
    const calls = installFetchMock({ cancelStatus: 502, cancelError: "cancel_unblock_failed" });
    await renderRow({ specialState: "rotating_blocked" });
    await openRowMenu();
    await clickMenuItem("Close session");
    await flush();
    expect(calls.some((c) => c.url.includes("/instances/p-leader/kill"))).toBe(false);
    const alert = bodyEl().querySelector<HTMLElement>('[role="alert"]');
    expect(alert?.textContent ?? "").toContain("cancel_unblock_failed");
    // busy must not stay stuck after cancel failure: menu reopens and the action is clickable again.
    await openRowMenu();
    expect(menuItem("Close session").disabled).toBe(false);
  });

  it("cancel failure in a modal confirmation aborts Force rotate and shows the alert", async () => {
    const calls = installFetchMock({ cancelStatus: 502, cancelError: "cancel_modal_failed" });
    await renderRow({ specialState: "rotating" });
    await openRowMenu();
    await clickMenuItem("Force rotate");
    const confirm = bodyEl().querySelector<HTMLButtonElement>('[data-rotate-confirm="1"]')!;
    await act(async () => { confirm.click(); });
    await flush();
    await flush();
    expect(calls.some((c) => c.url === "/_init/api/rotate/trigger")).toBe(false);
    const alert = bodyEl().querySelector<HTMLElement>('[role="alert"]');
    expect(alert?.textContent ?? "").toContain("cancel_modal_failed");
  });

  it("idle active seat never calls cancelRotate for Force rotate / Switch account (Close stays seat-protected)", async () => {
    const calls = installFetchMock();
    await renderRow({ specialState: "none" });
    await openRowMenu();
    expect(menuItem("Close session").disabled).toBe(true);
    await clickMenuItem("Force rotate");
    const confirm = bodyEl().querySelector<HTMLButtonElement>('[data-rotate-confirm="1"]')!;
    await act(async () => { confirm.click(); });
    await flush();
    await flush();
    await openRowMenu();
    await clickMenuItem("Switch account");
    const switchConfirm = bodyEl().querySelector<HTMLButtonElement>('[data-switch-profile-confirm="1"]')!;
    expect(switchConfirm.disabled).toBe(false);
    await act(async () => { switchConfirm.click(); });
    await flush();
    expect(cancelIndex(calls)).toBe(-1);
    expect(calls.some((c) => c.url === "/_init/api/rotate/trigger")).toBe(true);
    expect(calls.some((c) => c.url.includes("/instances/p-leader/switch-profile"))).toBe(true);
  });

  it("idle non-seat session can Close without calling cancelRotate", async () => {
    const calls = installFetchMock();
    await renderRow({ specialState: "none", member: null });
    await openRowMenu();
    expect(menuItem("Close session").disabled).toBe(false);
    await clickMenuItem("Close session");
    await flush();
    expect(cancelIndex(calls)).toBe(-1);
    expect(calls.some((c) => c.url.includes("/instances/p-leader/kill"))).toBe(true);
    expect(calls.some((c) => c.method === "DELETE" && c.url.includes("/instances/p-leader"))).toBe(true);
  });

  it("rapid double click on a blocked action cancels once and sends the original request once", async () => {
    let release: () => void = () => {};
    const gate = new Promise<void>((resolve) => { release = resolve; });
    const calls = installFetchMock({ cancelGate: gate });
    await renderRow({ specialState: "rotating" });
    await openRowMenu();
    const closeItem = menuItem("Close session");
    await act(async () => {
      closeItem.click();
      closeItem.click();
    });
    release();
    await flush();
    await flush();
    expect(calls.filter((c) => c.url === "/_portal/api/rotate/cancel").length).toBe(1);
    expect(calls.filter((c) => c.url.includes("/instances/p-leader/kill")).length).toBe(1);
  });

  it("T855 I-564: drifted member=null pane still resolves rotating_blocked and allows cancel from menu & pane-overlay banner", async () => {
    const { resolveSpecialSeatState } = await import("./logic.ts");
    const { CodingHubStatusProvider } = await import("../status/context.tsx");
    const { CodingHubPaneOverlay } = await import("../slots/pane-overlay.tsx");

    const rot = {
      dir: WS.dir,
      project: WS.name,
      role: "leader",
      hcTerm: "leader",
      address: "p-leader",
      lifecycle: "rotating_blocked",
      engine: "claude",
      phase: "switching",
    };

    expect(
      resolveSpecialSeatState({
        workspace: WS,
        member: null,
        pane: fakePane("p-leader", WS.dir, { labels: { "codinghub.role": "leader" } }),
        activeRotates: [rot],
        alerts: [],
      }),
    ).toBe("rotating_blocked");

    const menu = computeSessionMenuState({
      member: null,
      isProject: true,
      specialState: "rotating_blocked",
      rotateBlocked: true,
    });
    expect(menu.showCancelRotate).toBe(true);

    const calls: RecordedCall[] = [];
    globalThis.fetch = (async (input: string | URL | Request, init?: RequestInit) => {
      const url = typeof input === "string" ? input : input instanceof URL ? input.href : input.url;
      const method = String(init?.method ?? "GET").toUpperCase();
      let body: Record<string, unknown> | null = null;
      if (typeof init?.body === "string") {
        try { body = JSON.parse(init.body) as Record<string, unknown>; } catch { body = null; }
      }
      calls.push({ method, url, body });
      if (url.includes("/_portal/api/rotate/active")) {
        return response({ ok: true, active: [rot], locks: [], overThresholds: [] });
      }
      if (url.includes("/_portal/api/workspaces")) {
        return response({ workspaces: [WS] });
      }
      if (url.startsWith("/_portal/api/rotate/cancel")) {
        return response({ ok: true });
      }
      return response({ ok: true, panes: {}, alerts: [] });
    }) as typeof fetch;

    await act(async () => {
      page.render(
        createElement(
          SettingsProvider,
          null,
          createElement(
            CodingHubStatusProvider,
            null,
            createElement(CodingHubPaneOverlay, {
              paneId: "p-leader",
              view: "terminal",
              active: true,
              hasFrameHead: true,
              labels: { "codinghub.role": "leader" },
            }),
          ),
        ),
      );
    });
    await flush();
    await flush();

    const cancelBtn = bodyEl().querySelector<HTMLButtonElement>('[data-ch-rotate-cancel-btn="1"]');
    expect(cancelBtn).not.toBeNull();
    await act(async () => { cancelBtn!.click(); });
    await flush();
    await flush();
    const cancelCall = calls.find((c) => c.url === "/_portal/api/rotate/cancel");
    expect(cancelCall).toBeDefined();
    expect(cancelCall?.body).toEqual({ workspaceId: WS.id, name: "leader" });
  });

  it("T855r3 #1+#2: banner cancel button restores pointer-events & contrast while overlay stays none, and i18n instructs cancel", async () => {
    const { ensureCodingHubStatusStyles } = await import("../status/styles.ts");
    const { zh } = await import("../i18n/zh.ts");
    const { en } = await import("../i18n/en.ts");

    ensureCodingHubStatusStyles();
    const styleEl = page.window.document.getElementById("ch-status-styles");
    expect(styleEl).not.toBeNull();
    const css = styleEl!.textContent || "";

    expect(css).toMatch(/\.ch-rotate-stage-overlay\s*\{[^}]*pointer-events:\s*none;/);
    expect(css).toMatch(/\.ch-rotate-stage-overlay\s+\.ch-rotate-cancel-btn\s*\{[^}]*pointer-events:\s*auto;/);
    expect(css).toMatch(/\.ch-rotate-stage-overlay\s+\.ch-rotate-cancel-btn\s*\{[^}]*background:/);
    expect(css).toMatch(/\.ch-rotate-stage-overlay\s+\.ch-rotate-cancel-btn\s*\{[^}]*color:/);
    expect(css).toMatch(/\.ch-rotate-stage-overlay\s+\.ch-rotate-cancel-btn\s*\{[^}]*white-space:\s*nowrap;/);

    expect(zh["status.rotate.bannerBlocked"]).not.toContain("项目配置面板");
    expect(zh["status.rotate.bannerBlocked"]).toContain("取消重生");
    expect(en["status.rotate.bannerBlocked"]).not.toContain("project panel");
    expect(en["status.rotate.bannerBlocked"]).toContain("Cancel rotation");
  });

  it("T855r3 #3: sidebar menu cancelRotate displays visible error alert on HTTP failure or network exception", async () => {
    installFetchMock({ cancelStatus: 500, cancelError: "rotate.cancel 需要存活的 caller.pid" });
    await renderRow({ specialState: "rotating_blocked" });
    await openRowMenu();
    await clickMenuItem("Cancel rotation");
    await flush();
    await flush();
    const alert = bodyEl().querySelector<HTMLElement>('[role="alert"]');
    expect(alert).not.toBeNull();
    expect(alert!.textContent).toContain("rotate.cancel 需要存活的 caller.pid");

    globalThis.fetch = (async (input: string | URL | Request) => {
      const url = typeof input === "string" ? input : input instanceof URL ? input.href : input.url;
      if (url === "/_portal/api/rotate/cancel") {
        throw new Error("network down");
      }
      return response({ ok: true, active: [], locks: [], panes: {}, alerts: [] });
    }) as typeof fetch;
    await openRowMenu();
    await clickMenuItem("Cancel rotation");
    await flush();
    await flush();
    const alert2 = bodyEl().querySelector<HTMLElement>('[role="alert"]');
    expect(alert2).not.toBeNull();
    expect(alert2!.textContent).toContain("network down");
  });

  it("C1699: same-name workspaces at different paths match strictly by dir in banner cancel and sidebar logic", async () => {
    const { findActiveRotateForPane } = await import("./logic.ts");
    const rotB = {
      project: "app",
      dir: "/tmp/b/app",
      role: "leader",
      engine: "claude",
      hcTerm: "t-b-lead",
      address: "t-b-lead",
      lifecycle: "rotating_blocked" as const,
      phase: "switching",
      blocked: true,
    };
    // Same basename /tmp/a/app must NOT match /tmp/b/app rotate entry via roleHit.
    expect(
      findActiveRotateForPane({
        activeRotates: [rotB],
        workspaceDir: "/tmp/a/app",
        member: { name: "leader", terminal: "t-a-lead", hcTerm: "t-a-lead" } as never,
        pane: { pane_id: "t-a-lead", labels: { "codinghub.role": "leader" } },
      }),
    ).toBeNull();
    // Unlabeled rotate entry (no dir, no project) must NEVER match by default.
    expect(
      findActiveRotateForPane({
        activeRotates: [{ ...rotB, dir: "", project: "" }],
        workspaceDir: "/tmp/a/app",
        member: { name: "leader", terminal: "t-a-lead", hcTerm: "t-a-lead" } as never,
        pane: { pane_id: "t-a-lead", labels: { "codinghub.role": "leader" } },
      }),
    ).toBeNull();

    // Banner cancel with 2 same-name workspaces (/tmp/a/app vs /tmp/b/app): MUST cancel ws-b by exact dir, never ws-a by name.
    const { CodingHubPaneOverlay } = await import("../slots/pane-overlay.tsx");
    const { CodingHubStatusProvider } = await import("../status/context.tsx");
    const { SettingsProvider } = await import("../../lib/settings.ts");
    const calls: Array<{ url: string; body: Record<string, unknown> | null }> = [];
    globalThis.fetch = (async (input: string | URL | Request, init?: RequestInit) => {
      const url = typeof input === "string" ? input : input instanceof URL ? input.href : input.url;
      let body: Record<string, unknown> | null = null;
      if (typeof init?.body === "string") {
        try { body = JSON.parse(init.body) as Record<string, unknown>; } catch { body = null; }
      }
      calls.push({ url, body });
      if (url.includes("/_portal/api/rotate/active")) {
        return response({ ok: true, active: [rotB], locks: [], overThresholds: [] });
      }
      if (url.includes("/_portal/api/workspaces")) {
        return response({
          workspaces: [
            { ...WS, id: "ws-a", name: "app", dir: "/tmp/a/app" },
            { ...WS, id: "ws-b", name: "app", dir: "/tmp/b/app" },
          ],
        });
      }
      return response({ ok: true, panes: {}, alerts: [] });
    }) as typeof fetch;
    await act(async () => {
      page.render(
        createElement(
          SettingsProvider,
          null,
          createElement(
            CodingHubStatusProvider,
            null,
            createElement(CodingHubPaneOverlay, {
              paneId: "t-b-lead",
              view: "terminal",
              active: true,
              hasFrameHead: true,
              labels: { "codinghub.role": "leader", "codinghub.project": "app" },
            }),
          ),
        ),
      );
    });
    await flush();
    await flush();
    const cancelBtn = bodyEl().querySelector<HTMLButtonElement>('[data-ch-rotate-cancel-btn="1"]');
    expect(cancelBtn).not.toBeNull();
    await act(async () => { cancelBtn!.click(); });
    await flush();
    await flush();
    const cancelCall = calls.find((c) => c.url === "/_portal/api/rotate/cancel");
    expect(cancelCall?.body).toEqual({ workspaceId: "ws-b", name: "leader" });
  });
});
