import { afterEach, beforeEach, describe, expect, it } from "bun:test";
import { createElement } from "react";
import { act } from "react";

import { openPage, type Page } from "../../lib/page.fixture.ts";
import { SettingsProvider } from "../../lib/settings.ts";
import { CodingHubPairingSheet } from "../slots/devices.tsx";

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

const DEVICE_ONE = { id: "dev-1", label: "Desk Browser", source: "codinghub", role: "drive", last_seen_at: "2026-12-11T00:00:00.000Z" };
const DEVICE_TWO = { id: "dev-2", label: "Phone Browser", source: "codinghub", role: "watch", last_seen_at: null };

describe("CodingHubPairingSheet", () => {
  const descriptors = new Map<string, PropertyDescriptor | undefined>();
  let page: Page;
  let calls: FetchCall[];
  let handler: (url: string, init: RequestInit | undefined) => Response;
  let closed: number;
  let copied: string[];

  beforeEach(() => {
    calls = [];
    closed = 0;
    copied = [];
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
    try {
      Object.defineProperty(page.window.navigator, "clipboard", {
        configurable: true,
        value: { writeText: async (text: string) => { copied.push(text); } },
      });
    } catch { /* clipboard 不可定义的窗口按无剪贴板处理 */ }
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

  const mount = async (open: boolean) => {
    await page.render(
      createElement(SettingsProvider, {
        children: createElement(CodingHubPairingSheet, { open, onClose: () => { closed += 1; } }),
      }),
    );
    await flush();
  };

  const field = (name: string) => document.querySelector<HTMLInputElement>(`input[name="${name}"]`)!;
  const submitForm = async (form: HTMLFormElement) => {
    await act(async () => {
      form.dispatchEvent(new page.window.Event("submit", { bubbles: true, cancelable: true }) as unknown as Event);
    });
    await flush();
  };
  const clickButton = async (label: string) => {
    const buttons = [...document.querySelectorAll<HTMLButtonElement>("button")].filter((button) => (button.textContent ?? "") === label);
    expect(buttons.length).toBe(1);
    await act(async () => { buttons[0]!.click(); });
    await flush();
  };
  const callsTo = (url: string) => calls.filter((call) => call.url === url);
  const bodyText = () => document.body!.textContent ?? "";

  const statusHandler = (overrides: Record<string, unknown> = {}) => (url: string): Response => {
    if (url === "/_portal/api/auth/status") {
      return jsonResponse({
        ok: true,
        authenticated: true,
        isDefaultPassword: true,
        tokenWindowOpen: false,
        tokenExpiresAt: null,
        devices: [DEVICE_ONE, DEVICE_TWO],
        ...overrides,
      });
    }
    return jsonResponse({ ok: true });
  };

  it("renders nothing and fetches nothing while closed", async () => {
    handler = statusHandler();
    await mount(false);
    expect(document.body!.textContent ?? "").toBe("");
    expect(calls.length).toBe(0);
  });

  it("loads status, devices and the default-password warning when opened", async () => {
    handler = statusHandler();
    await mount(true);
    expect(callsTo("/_portal/api/auth/status").length).toBe(1);
    expect(bodyText()).toContain("Devices & pairing");
    expect(bodyText()).toContain("Desk Browser");
    expect(bodyText()).toContain("Phone Browser");
    expect(bodyText()).toContain("codinghub");
    expect(bodyText()).toContain("drive");
    expect(bodyText()).toContain("Last seen 2026-12-11T00:00:00.000Z");
    expect(bodyText()).toContain("still uses the initial default password");
    expect(bodyText()).toContain("Pairing channel closed");
  });

  it("generates a one-time token with countdown and copy, then closes the channel", async () => {
    let generatedExpiresAt = "";
    handler = (url) => {
      if (url === "/_portal/api/auth/status") {
        return jsonResponse({ ok: true, authenticated: true, isDefaultPassword: false, tokenWindowOpen: false, tokenExpiresAt: null, devices: [] });
      }
      if (url === "/_portal/api/auth/token/generate") {
        generatedExpiresAt = new Date(Date.now() + 600_000).toISOString();
        return jsonResponse({ ok: true, token: "ABCD-EFGH-JKLM-NPQR", expiresAt: generatedExpiresAt, ttlSeconds: 600 });
      }
      if (url === "/_portal/api/auth/token/close") {
        return jsonResponse({ ok: true, closed: true, wasOpen: true });
      }
      return jsonResponse({ ok: true });
    };
    await mount(true);

    await clickButton("Generate a 10-minute one-time pairing token");
    expect(callsTo("/_portal/api/auth/token/generate").length).toBe(1);
    expect(bodyText()).toContain("ABCD-EFGH-JKLM-NPQR");
    expect(bodyText()).toContain("Pairing channel open (one use)");
    expect(bodyText()).toContain("10:00");

    await clickButton("Copy token");
    expect(copied).toEqual(["ABCD-EFGH-JKLM-NPQR"]);
    expect(bodyText()).toContain("Copied");

    await clickButton("Close pairing channel");
    expect(callsTo("/_portal/api/auth/token/close").length).toBe(1);
    expect(bodyText()).toContain("Pairing channel closed");
    expect(bodyText()).not.toContain("ABCD-EFGH-JKLM-NPQR");
  });

  it("counts down from the server expiry and closes at zero", async () => {
    const expiresAt = new Date(Date.now() + 2_500).toISOString();
    handler = statusHandler({ tokenWindowOpen: true, tokenExpiresAt: expiresAt });
    await mount(true);
    expect(bodyText()).toContain("0:03");

    await act(async () => {
      await new Promise((resolve) => setTimeout(resolve, 1_150));
    });
    await flush();
    expect(bodyText()).toContain("0:02");
    expect(bodyText()).not.toContain("0:03");
  });

  it("revokes a device and renders the refreshed list", async () => {
    handler = (url) => {
      if (url === "/_portal/api/auth/status") {
        return jsonResponse({ ok: true, authenticated: true, isDefaultPassword: false, tokenWindowOpen: false, tokenExpiresAt: null, devices: [DEVICE_ONE, DEVICE_TWO] });
      }
      if (url === "/_portal/api/auth/devices/revoke") {
        return jsonResponse({ ok: true, devices: [DEVICE_TWO] });
      }
      return jsonResponse({ ok: true });
    };
    await mount(true);
    const revokeButtons = [...document.querySelectorAll<HTMLButtonElement>("button")].filter((button) => (button.textContent ?? "") === "Revoke");
    expect(revokeButtons.length).toBe(2);
    await act(async () => { revokeButtons[0]!.click(); });
    await flush();
    expect(callsTo("/_portal/api/auth/devices/revoke").length).toBe(1);
    expect(bodyOf(callsTo("/_portal/api/auth/devices/revoke")[0]!)).toEqual({ id: "dev-1" });
    expect(bodyText()).not.toContain("Desk Browser");
    expect(bodyText()).toContain("Phone Browser");
  });

  it("validates the password change locally, then submits and clears the fields", async () => {
    handler = (url) => {
      if (url === "/_portal/api/auth/status") {
        return jsonResponse({ ok: true, authenticated: true, isDefaultPassword: false, tokenWindowOpen: false, tokenExpiresAt: null, devices: [] });
      }
      if (url === "/_portal/api/auth/change-password") {
        return jsonResponse({ ok: true, isDefaultPassword: false });
      }
      return jsonResponse({ ok: true });
    };
    await mount(true);

    await page.type(field("currentPassword"), "old-pass");
    await page.type(field("newPassword"), "new-pass-1");
    await page.type(field("confirmNewPassword"), "new-pass-2");
    await submitForm(field("currentPassword").closest("form") as HTMLFormElement);
    expect(bodyText()).toContain("do not match");
    expect(callsTo("/_portal/api/auth/change-password").length).toBe(0);

    await page.type(field("confirmNewPassword"), "new-pass-1");
    await submitForm(field("currentPassword").closest("form") as HTMLFormElement);
    expect(callsTo("/_portal/api/auth/change-password").length).toBe(1);
    expect(bodyOf(callsTo("/_portal/api/auth/change-password")[0]!)).toEqual({ currentPassword: "old-pass", newPassword: "new-pass-1" });
    expect(bodyText()).toContain("Password updated.");
    expect(field("currentPassword").value).toBe("");
    expect(field("newPassword").value).toBe("");
  });

  it("closes on Escape and never calls the upstream pairing endpoint", async () => {
    handler = statusHandler();
    await mount(true);
    await act(async () => {
      // Esc 由共用弹窗外壳在弹窗内控件上接住（Portal 到 body 后不再监听 window keydown）
      field("currentPassword").dispatchEvent(new page.window.KeyboardEvent("keydown", { key: "Escape", bubbles: true, cancelable: true }) as unknown as Event);
    });
    expect(closed).toBe(1);
    expect(calls.some((call) => call.url.includes("/_init/api/pair"))).toBe(false);
    expect(calls.some((call) => call.url.includes("/pair/start"))).toBe(false);
  });
});
