import { afterEach, beforeEach, describe, expect, it } from "bun:test";
import { act, createElement } from "react";

import { openPage, type Page } from "../../lib/page.fixture.ts";
import { SettingsProvider } from "../../lib/settings.ts";
import { CodingHubDeviceList } from "../slots/device-list.tsx";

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

const CURRENT_DEVICE = {
  id: "dev-self",
  label: "Work Laptop",
  source: "codinghub",
  role: "drive",
  created_at: "2026-12-10T08:00:00.000Z",
  last_seen_at: "2026-12-11T01:00:00.000Z",
};

const OTHER_DEVICE = {
  id: "dev-other",
  label: "Home Firefox",
  source: "codinghub-web",
  role: "drive",
  created_at: "2026-12-10T12:30:00.000Z",
  last_seen_at: null,
};

describe("CodingHubDeviceList", () => {
  const descriptors = new Map<string, PropertyDescriptor | undefined>();
  let page: Page;
  let calls: FetchCall[];
  let handler: (url: string, init: RequestInit | undefined) => Response;

  beforeEach(() => {
    calls = [];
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

  const mountSelfFetching = async () => {
    await page.render(
      createElement(SettingsProvider, {
        children: createElement(CodingHubDeviceList, { variant: "section" }),
      }),
    );
    await flush();
  };

  const callsTo = (url: string) => calls.filter((call) => call.url === url);
  const bodyText = () => page.container.textContent ?? "";

  it("fetches /_portal/api/auth/status and renders devices, added time, and current-device badge", async () => {
    handler = (url) => {
      if (url === "/_portal/api/auth/status") {
        return jsonResponse({
          ok: true,
          authenticated: true,
          deviceId: "dev-self",
          devices: [CURRENT_DEVICE, OTHER_DEVICE],
        });
      }
      return jsonResponse({ ok: true });
    };

    await mountSelfFetching();
    expect(callsTo("/_portal/api/auth/status").length).toBe(1);
    expect(bodyText()).toContain("Allowlisted devices");
    expect(bodyText()).toContain("Work Laptop");
    expect(bodyText()).toContain("Home Firefox");
    expect(bodyText()).toContain("codinghub-web");
    expect(bodyText()).toContain("Added 2026-12-10T08:00:00.000Z");
    expect(bodyText()).toContain("Added 2026-12-10T12:30:00.000Z");

    const badges = [...page.container.querySelectorAll('[data-current-device="1"]')];
    expect(badges.length).toBe(1);
    expect(badges[0]!.textContent).toBe("This device");
    expect(badges[0]!.closest('[data-device-id="dev-self"]')).not.toBeNull();
  });

  it("revokes another device directly and updates the rendered list", async () => {
    handler = (url) => {
      if (url === "/_portal/api/auth/status") {
        return jsonResponse({
          ok: true,
          authenticated: true,
          deviceId: "dev-self",
          devices: [CURRENT_DEVICE, OTHER_DEVICE],
        });
      }
      if (url === "/_portal/api/auth/devices/revoke") {
        return jsonResponse({ ok: true, devices: [CURRENT_DEVICE] });
      }
      return jsonResponse({ ok: true });
    };

    await mountSelfFetching();
    const otherRow = page.container.querySelector('[data-device-id="dev-other"]') as HTMLElement;
    const revokeBtn = otherRow.querySelector("button") as HTMLButtonElement;
    await act(async () => {
      revokeBtn.click();
    });
    await flush();

    expect(callsTo("/_portal/api/auth/devices/revoke").length).toBe(1);
    expect(bodyOf(callsTo("/_portal/api/auth/devices/revoke")[0]!)).toEqual({ id: "dev-other" });
    expect(bodyText()).not.toContain("Home Firefox");
    expect(bodyText()).toContain("Work Laptop");
  });

  it("requires inline confirmation before revoking the current device", async () => {
    handler = (url) => {
      if (url === "/_portal/api/auth/status") {
        return jsonResponse({
          ok: true,
          authenticated: true,
          deviceId: "dev-self",
          devices: [CURRENT_DEVICE, OTHER_DEVICE],
        });
      }
      if (url === "/_portal/api/auth/devices/revoke") {
        return jsonResponse({ ok: true, devices: [OTHER_DEVICE] });
      }
      return jsonResponse({ ok: true });
    };

    await mountSelfFetching();
    const selfRow = page.container.querySelector('[data-device-id="dev-self"]') as HTMLElement;
    const revokeBtn = selfRow.querySelector("button") as HTMLButtonElement;

    // First click opens inline confirmation without calling revoke API.
    await act(async () => {
      revokeBtn.click();
    });
    await flush();
    expect(callsTo("/_portal/api/auth/devices/revoke").length).toBe(0);
    expect(selfRow.textContent ?? "").toContain("sign this browser out");

    // Cancel closes confirmation without calling revoke API.
    const cancelBtn = [...selfRow.querySelectorAll("button")].find((b) => b.textContent === "Cancel")!;
    await act(async () => {
      cancelBtn.click();
    });
    await flush();
    expect(callsTo("/_portal/api/auth/devices/revoke").length).toBe(0);
    expect(selfRow.textContent ?? "").not.toContain("sign this browser out");

    // Click revoke again, then confirm.
    const revokeAgain = selfRow.querySelector("button") as HTMLButtonElement;
    await act(async () => {
      revokeAgain.click();
    });
    await flush();
    const confirmBtn = [...selfRow.querySelectorAll("button")].find((b) => b.textContent === "Confirm revoke")!;
    await act(async () => {
      confirmBtn.click();
    });
    await flush();

    expect(callsTo("/_portal/api/auth/devices/revoke").length).toBe(1);
    expect(bodyOf(callsTo("/_portal/api/auth/devices/revoke")[0]!)).toEqual({ id: "dev-self" });
    expect(bodyText()).not.toContain("Work Laptop");
  });
});
