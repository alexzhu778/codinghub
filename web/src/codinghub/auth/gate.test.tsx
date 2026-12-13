import { afterEach, beforeEach, describe, expect, it } from "bun:test";
import { readFileSync } from "node:fs";
import { join } from "node:path";
import { createElement } from "react";
import { act } from "react";

import { openPage, type Page } from "../../lib/page.fixture.ts";
import { SettingsProvider } from "../../lib/settings.ts";
import { CodingHubGate } from "../slots/gate.tsx";

interface FetchCall {
  url: string;
  init: RequestInit | undefined;
}

function jsonResponse(body: Record<string, unknown>, ok = true, status = 200): Response {
  return {
    ok,
    status,
    json: async () => body,
  } as unknown as Response;
}

function bodyOf(call: FetchCall): Record<string, unknown> {
  return typeof call.init?.body === "string" ? (JSON.parse(call.init.body) as Record<string, unknown>) : {};
}

describe("CodingHubGate", () => {
  const descriptors = new Map<string, PropertyDescriptor | undefined>();
  let page: Page;
  let calls: FetchCall[];
  let handler: (url: string, init: RequestInit | undefined) => Response;
  let unlocked: number;

  beforeEach(() => {
    calls = [];
    unlocked = 0;
    handler = () => jsonResponse({ ok: true });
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
    globalThis.fetch = (async (input: string | URL | Request, init?: RequestInit) => {
      const url = typeof input === "string" ? input : input instanceof URL ? input.href : input.url;
      calls.push({ url, init });
      return handler(url, init);
    }) as typeof fetch;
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
    await act(async () => {
      await new Promise((resolve) => setTimeout(resolve, 0));
    });
    await act(async () => {
      await new Promise((resolve) => setTimeout(resolve, 0));
    });
  };

  const mount = async () => {
    await page.render(
      createElement(SettingsProvider, {
        children: createElement(CodingHubGate, { onUnlocked: () => { unlocked += 1; } }),
      }),
    );
    await flush();
  };

  const field = (name: string) => page.one<HTMLInputElement>(`input[name="${name}"]`);

  const submitForm = async (form: HTMLFormElement) => {
    await act(async () => {
      form.dispatchEvent(new page.window.Event("submit", { bubbles: true, cancelable: true }) as unknown as Event);
    });
    await flush();
  };

  const callsTo = (url: string) => calls.filter((call) => call.url === url);
  const bodyText = () => page.container.textContent ?? "";

  it("unlocks immediately when already authenticated", async () => {
    handler = (url) => {
      if (url === "/_portal/api/auth/status") return jsonResponse({ ok: true, authenticated: true });
      return jsonResponse({ ok: true });
    };
    await mount();
    expect(unlocked).toBe(1);
    expect(callsTo("/_portal/api/auth/status").length).toBe(1);
    // 已鉴权时不渲染任何登录表单（父级收到回调后会卸载本组件）。
    expect(page.container.querySelector('input[name="username"]')).toBeNull();
    expect(page.container.querySelector('input[name="password"]')).toBeNull();
  });

  it("forces a new password on the first device and rejects the default, short and mismatched passwords before unlocking", async () => {
    const expiresAt = new Date(Date.now() + 600_000).toISOString();
    void expiresAt;
    handler = (url) => {
      if (url === "/_portal/api/auth/status") {
        return jsonResponse({ ok: true, authenticated: false, passwordStepPassed: false, firstBootstrapAvailable: true });
      }
      if (url === "/_portal/api/auth/login-password") {
        return jsonResponse({ ok: true, step: "bootstrap_change_password_required", bootstrap: true });
      }
      if (url === "/_portal/api/auth/bootstrap-complete") {
        return jsonResponse({ ok: true, step: "done", whitelisted: true, bootstrap: true });
      }
      return jsonResponse({ ok: true });
    };
    await mount();
    // 首机免配对码引导提示可见；默认账号为 admin。
    expect(bodyText()).toContain("First device on a fresh install");
    expect(field("username").value).toBe("admin");

    await page.type(field("password"), "111111");
    await submitForm(field("password").closest("form") as HTMLFormElement);
    expect(field("newPassword")).toBeTruthy();

    const bootstrapCalls = () => callsTo("/_portal/api/auth/bootstrap-complete").length;

    // 长度校验（<6）
    await page.type(field("newPassword"), "12345");
    await page.type(field("confirmNewPassword"), "12345");
    await submitForm(field("newPassword").closest("form") as HTMLFormElement);
    expect(bodyText()).toContain("6 to 128");
    expect(bootstrapCalls()).toBe(0);

    // 拒绝仍为默认初始密码
    await page.type(field("newPassword"), "111111");
    await page.type(field("confirmNewPassword"), "111111");
    await submitForm(field("newPassword").closest("form") as HTMLFormElement);
    expect(bodyText()).toContain("default initial password");
    expect(bootstrapCalls()).toBe(0);

    // 两次不一致
    await page.type(field("newPassword"), "newpass1");
    await page.type(field("confirmNewPassword"), "newpass2");
    await submitForm(field("newPassword").closest("form") as HTMLFormElement);
    expect(bodyText()).toContain("do not match");
    expect(bootstrapCalls()).toBe(0);

    // 合法新密码提交成功后解锁
    await page.type(field("confirmNewPassword"), "newpass1");
    await page.type(field("label"), "Desk");
    await submitForm(field("newPassword").closest("form") as HTMLFormElement);
    expect(bootstrapCalls()).toBe(1);
    expect(bodyOf(callsTo("/_portal/api/auth/bootstrap-complete")[0]!)).toEqual({ newPassword: "newpass1", label: "Desk" });
    expect(unlocked).toBe(1);
  });

  it("stays on the forced password-change step when the page reloads mid-bootstrap", async () => {
    handler = (url) => {
      if (url === "/_portal/api/auth/status") {
        return jsonResponse({
          ok: true,
          authenticated: false,
          passwordStepPassed: true,
          firstBootstrapAvailable: true,
          bootstrapPasswordChangeRequired: true,
        });
      }
      return jsonResponse({ ok: true });
    };
    await mount();
    expect(bodyText()).toContain("Set a new password");
    expect(page.container.querySelector('input[name="username"]')).toBeNull();
    expect(page.container.querySelector('input[name="token"]')).toBeNull();
    expect(unlocked).toBe(0);
  });

  it("returns to the standard two-step login when the bootstrap window is already claimed", async () => {
    let statusCalls = 0;
    handler = (url) => {
      if (url === "/_portal/api/auth/status") {
        statusCalls += 1;
        if (statusCalls === 1) {
          return jsonResponse({
            ok: true,
            authenticated: false,
            passwordStepPassed: true,
            firstBootstrapAvailable: true,
            bootstrapPasswordChangeRequired: true,
          });
        }
        return jsonResponse({ ok: true, authenticated: false, passwordStepPassed: false, firstBootstrapAvailable: false });
      }
      if (url === "/_portal/api/auth/bootstrap-complete") {
        return jsonResponse({ error: "首机免配对码引导已关闭", code: "bootstrap_already_claimed" }, false, 409);
      }
      return jsonResponse({ ok: true });
    };
    await mount();
    await page.type(field("newPassword"), "newpass1");
    await page.type(field("confirmNewPassword"), "newpass1");
    await submitForm(field("newPassword").closest("form") as HTMLFormElement);
    expect(statusCalls).toBe(2);
    expect(field("username")).toBeTruthy();
    expect(unlocked).toBe(0);
  });

  it("lets a first device with a non-default password straight through in one step", async () => {
    handler = (url) => {
      if (url === "/_portal/api/auth/status") {
        return jsonResponse({ ok: true, authenticated: false, passwordStepPassed: false, firstBootstrapAvailable: true });
      }
      if (url === "/_portal/api/auth/login-password") {
        return jsonResponse({ ok: true, step: "done", whitelisted: true, bootstrap: true });
      }
      return jsonResponse({ ok: true });
    };
    await mount();
    await page.type(field("password"), "correct-horse");
    await submitForm(field("password").closest("form") as HTMLFormElement);
    expect(callsTo("/_portal/api/auth/login-password").length).toBe(1);
    expect(bodyOf(callsTo("/_portal/api/auth/login-password")[0]!)).toEqual({ username: "admin", password: "correct-horse" });
    expect(unlocked).toBe(1);
  });

  it("runs the two-step password plus one-time token login and falls back when the password step expired", async () => {
    const expiresAt = new Date(Date.now() + 300_000).toISOString();
    let verifyCalls = 0;
    handler = (url) => {
      if (url === "/_portal/api/auth/status") {
        return jsonResponse({ ok: true, authenticated: false, passwordStepPassed: false, firstBootstrapAvailable: false });
      }
      if (url === "/_portal/api/auth/login-password") {
        return jsonResponse({
          ok: true,
          step: "token_required",
          tokenWindowOpen: true,
          tokenExpiresAt: expiresAt,
          tokenRemainingSeconds: 300,
        });
      }
      if (url === "/_portal/api/auth/verify-token") {
        verifyCalls += 1;
        if (verifyCalls === 1) {
          return jsonResponse({ error: "请先完成第一步账号密码验证", code: "password_step_required" }, false, 401);
        }
        return jsonResponse({ ok: true, whitelisted: true });
      }
      return jsonResponse({ ok: true });
    };
    await mount();

    await page.type(field("password"), "correct-horse");
    await submitForm(field("password").closest("form") as HTMLFormElement);
    // 第二步显示通道开启与剩余秒数。
    expect(bodyText()).toContain("Pairing channel open (one use)");
    expect(bodyText()).toContain("5:00");

    await page.type(field("token"), "AAAA-BBBB-CCCC-DDDD");
    await submitForm(field("token").closest("form") as HTMLFormElement);
    // password_step_required 时回退第一步，不解锁。
    expect(field("username")).toBeTruthy();
    expect(unlocked).toBe(0);

    await page.type(field("password"), "correct-horse");
    await submitForm(field("password").closest("form") as HTMLFormElement);
    await page.type(field("token"), "AAAA-BBBB-CCCC-DDDD");
    await submitForm(field("token").closest("form") as HTMLFormElement);
    expect(verifyCalls).toBe(2);
    expect(unlocked).toBe(1);
  });

  it("S2: 登录页非弹窗整页且键盘弹出时聚焦密码框滚入可视区，auth.css 提供可滚动规则", async () => {
    handler = (url) => {
      if (url === "/_portal/api/auth/status") {
        return jsonResponse({ ok: true, authenticated: false, passwordStepPassed: false, firstBootstrapAvailable: false });
      }
      return jsonResponse({ ok: true });
    };
    await mount();

    // 登录页是整页 <main>，不是 Portal 弹窗
    const main = document.querySelector<HTMLElement>(".access-gate-screen")!;
    expect(main).not.toBeNull();
    expect(main.tagName).toBe("MAIN");
    expect(main.getAttribute("role")).toBeNull();
    expect(document.querySelector('[data-ch-modal="1"]')).toBeNull();

    // auth.css 键盘可滚动规则
    const authCss = readFileSync(join(import.meta.dir, "auth.css"), "utf8");
    expect(authCss).toContain("[data-keyboard] .access-gate-screen");
    expect(authCss).toContain("max-height: var(--app-height, 100dvh)");
    expect(authCss).toContain("overflow-y: auto");
    expect(authCss).toContain("align-content: start");

    // 模拟键盘弹出后主区域收缩（可视底边 408px），密码框初始落在 520px 被遮挡
    const input = field("password");
    main.getBoundingClientRect = () =>
      ({ top: 12, bottom: 408, left: 12, right: 378, width: 366, height: 396, x: 12, y: 12, toJSON() {} }) as DOMRect;
    let scrolledIntoViewCount = 0;
    input.scrollIntoView = () => { scrolledIntoViewCount += 1; };
    input.getBoundingClientRect = () => {
      const top = 520 - main.scrollTop;
      return { top, bottom: top + 40, left: 24, right: 354, width: 330, height: 40, x: 24, y: top, toJSON() {} } as DOMRect;
    };

    await act(async () => {
      input.focus();
      input.dispatchEvent(new page.window.FocusEvent("focusin", { bubbles: true }) as unknown as Event);
    });
    await flush();

    expect(scrolledIntoViewCount).toBeGreaterThan(0);
    expect(main.scrollTop).toBeGreaterThan(0);
    const rectAfter = input.getBoundingClientRect();
    expect(rectAfter.bottom).toBeLessThanOrEqual(408);
    expect(rectAfter.top).toBeGreaterThanOrEqual(12);
  });
});
