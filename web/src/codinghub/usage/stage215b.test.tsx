import { afterEach, beforeEach, describe, expect, test } from "bun:test";
import { act, type ReactNode } from "react";

import { openPage, type Page } from "../../lib/page.fixture.ts";
import { SettingsProvider } from "../../lib/settings.ts";
import { SETTINGS_STORAGE_KEY } from "../../lib/themeBoot.ts";
import { CodingHubComposerUsage } from "./CodingHubComposerUsage.tsx";
import { CodingHubUsageBar } from "./CodingHubUsageBar.tsx";
import { CodingHubUsagePage } from "./CodingHubUsagePage.tsx";
import { formatLocalTime, normalizeQuotaSnapshot, quotaStatusLabel } from "./model.ts";

const HOUR = 3_600_000;
const iso = (offsetMs: number) => new Date(Date.now() + offsetMs).toISOString();

function okResponse(data: unknown): Response {
  return new Response(JSON.stringify(data), { status: 200, headers: { "content-type": "application/json" } });
}

describe("Stage 215b: error status recognition, stale indicator, and I-671 composer badge red threshold", () => {
  const descriptors = new Map<string, PropertyDescriptor | undefined>();
  let page: Page;

  beforeEach(() => {
    page = openPage("https://codinghub.example/");
    for (const [key, value] of Object.entries({
      HTMLElement: page.window.HTMLElement,
      Event: page.window.Event,
      MouseEvent: (page.window as unknown as { MouseEvent: unknown }).MouseEvent,
      localStorage: page.window.localStorage,
      sessionStorage: page.window.sessionStorage,
      matchMedia: page.window.matchMedia.bind(page.window),
    })) {
      descriptors.set(key, Object.getOwnPropertyDescriptor(globalThis, key));
      Object.defineProperty(globalThis, key, { configurable: true, value });
    }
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
    for (let i = 0; i < 4; i += 1) {
      await act(async () => { await new Promise((r) => setTimeout(r, 0)); });
    }
  };

  const renderWithSettings = async (node: ReactNode, patch: Record<string, unknown> = {}, providerKey?: string) => {
    page.window.localStorage.setItem(
      SETTINGS_STORAGE_KEY,
      JSON.stringify({ showUsage: true, usageCount: "left", usageGlance: "session", language: "zh", ...patch }),
    );
    await page.render(<SettingsProvider key={providerKey}>{node}</SettingsProvider>);
    await flush();
  };

  test("model.ts recognizes sanitized 401/403 as expired, 500/302/connect/parse as failed, and unreadable", () => {
    const now = Date.now();
    const s401 = normalizeQuotaSnapshot({ supported: true, error: "查额度失败（HTTP 401）", windows: [] }, now);
    expect(s401.status).toBe("expired");
    expect(quotaStatusLabel(s401.status)).toBe("已过期");

    const s403 = normalizeQuotaSnapshot({ supported: true, isForbidden: true, error: "查额度失败（HTTP 403）", windows: [] }, now);
    expect(s403.status).toBe("expired");

    for (const msg of ["查额度失败（HTTP 500）", "查额度失败（HTTP 302）", "查额度失败（连不上）", "查额度失败（返回看不懂）"]) {
      const snap = normalizeQuotaSnapshot({ supported: true, error: msg, windows: [] }, now);
      expect(snap.status).toBe("failed");
    }

    const unreadable = normalizeQuotaSnapshot({ supported: false, error: "读不到额度（HTTP 401）", windows: [] }, now);
    expect(unreadable.status).toBe("unreadable");
    expect(quotaStatusLabel(unreadable.status)).toBe("读不到");

    const noPlan = normalizeQuotaSnapshot({ supported: true, error: "没有可查的套餐", windows: [] }, now);
    expect(noPlan.status).toBe("no-plan");
    expect(quotaStatusLabel(noPlan.status)).toBe("没有可查的套餐");
    expect(quotaStatusLabel(noPlan.status, (key) => (key === "usage.statusNoPlan" ? "No coding plan" : key))).toBe("No coding plan");
  });

  test("stale old data shows 数据较旧 + local time on page, usage bar, and composer badge, then recovers on success", async () => {
    const staleAt = "2026-12-28T10:15:00.000Z";
    const expectedTime = formatLocalTime(staleAt);
    const staleProfile = {
      id: "claude-1",
      agent: "claude",
      name: "Claude Main",
      authKind: "oauth",
      createdAt: "2026-01-01T00:00:00.000Z",
      quota: {
        supported: true,
        error: "查额度失败（连不上）",
        updatedAt: staleAt,
        windows: [
          { id: "five_hour", label: "5 小时窗口", remainingPercent: 60, resetAt: iso(2 * HOUR) },
          { id: "seven_day", label: "7 天窗口", remainingPercent: 75, resetAt: iso(48 * HOUR) },
        ],
      },
    };
    const freshProfile = {
      ...staleProfile,
      quota: {
        supported: true,
        error: null,
        updatedAt: iso(0),
        windows: [
          { id: "five_hour", label: "5 小时窗口", remainingPercent: 55, resetAt: iso(2 * HOUR) },
          { id: "seven_day", label: "7 天窗口", remainingPercent: 70, resetAt: iso(48 * HOUR) },
        ],
      },
    };
    const instances = [{ id: "inst-1", paneId: "p1", agent: "claude", profileId: "claude-1" }];
    let profCalls = 0;
    const fetchImpl = (async (input: string | URL | Request, init?: RequestInit) => {
      const url = typeof input === "string" ? input : input instanceof URL ? input.toString() : input.url;
      if (url.includes("/api/v1/profiles/claude-1/quota") && (init?.method ?? "GET") === "POST") {
        return okResponse(freshProfile.quota);
      }
      if (url.includes("/api/v1/profiles")) {
        profCalls += 1;
        return okResponse({ profiles: [profCalls === 1 ? staleProfile : freshProfile] });
      }
      if (url.includes("/api/v1/api-pool")) return okResponse({ items: [] });
      if (url.includes("/api/v1/instances")) return okResponse({ instances });
      return okResponse({});
    }) as typeof fetch;

    await renderWithSettings(<CodingHubUsagePage fetchImpl={fetchImpl} />);
    const statusEl = page.container.querySelector('[data-usage-row="auth:claude-1"] .ch-usage-line-status')!;
    expect(statusEl.getAttribute("data-usage-status")).toBe("stale");
    expect(statusEl.textContent).toContain("数据较旧");
    expect(statusEl.textContent).toContain(expectedTime);
    expect(statusEl.textContent).not.toContain("正常");

    await act(async () => {
      page.container.querySelector<HTMLButtonElement>('[data-usage-refresh="auth:claude-1"]')!.click();
    });
    await flush();
    const recoveredStatus = page.container.querySelector('[data-usage-row="auth:claude-1"] .ch-usage-line-status')!;
    expect(recoveredStatus.getAttribute("data-usage-status")).toBe("ok");
    expect(recoveredStatus.textContent).toContain("正常");
    expect(recoveredStatus.textContent).not.toContain("数据较旧");

    const staleOnlyFetch = (async (input: string | URL | Request) => {
      const url = typeof input === "string" ? input : input instanceof URL ? input.toString() : input.url;
      if (url.includes("/api/v1/profiles")) return okResponse({ profiles: [staleProfile] });
      if (url.includes("/api/v1/api-pool")) return okResponse({ items: [] });
      if (url.includes("/api/v1/instances")) return okResponse({ instances });
      return okResponse({});
    }) as typeof fetch;

    await renderWithSettings(
      <>
        <CodingHubUsageBar
          selectedMachineId="local"
          selectedPaneId={null}
          selectedPaneAgent={null}
          selectedPaneHerdrAddress={null}
          fetchImpl={staleOnlyFetch}
        />
        <CodingHubComposerUsage paneId="p1" agent="claude" enabled={true} fetchImpl={staleOnlyFetch} />
      </>,
      { usageCount: "used" },
      "bar-composer",
    );
    const barRow = page.container.querySelector('[data-usage-pinned-row="auth:claude-1"]')!;
    expect(barRow.getAttribute("title")).toContain("数据较旧");
    expect(barRow.getAttribute("title")).toContain(expectedTime);

    const badge = page.container.querySelector('[data-ch-composer-usage="1"]')!;
    expect(badge.classList.contains("is-stale")).toBe(true);
    expect(badge.getAttribute("title")).toContain("数据较旧");
    expect(badge.getAttribute("title")).toContain(expectedTime);
    expect(badge.getAttribute("title")).not.toContain("正常");
  });

  test("I-671: composer badge turns red (is-high) iff used >= 80% in both left and used modes", async () => {
    const cases: Array<{ usageCount: "left" | "used"; remaining: number; expectHigh: boolean }> = [
      { usageCount: "left", remaining: 90, expectHigh: false },
      { usageCount: "left", remaining: 21, expectHigh: false },
      { usageCount: "left", remaining: 20, expectHigh: true },
      { usageCount: "left", remaining: 10, expectHigh: true },
      { usageCount: "used", remaining: 90, expectHigh: false },
      { usageCount: "used", remaining: 21, expectHigh: false },
      { usageCount: "used", remaining: 20, expectHigh: true },
      { usageCount: "used", remaining: 10, expectHigh: true },
    ];

    for (const c of cases) {
      const fetchImpl = (async (input: string | URL | Request) => {
        const url = typeof input === "string" ? input : input instanceof URL ? input.toString() : input.url;
        if (url.includes("/api/v1/profiles")) {
          return okResponse({
            profiles: [{
              id: "claude-1",
              agent: "claude",
              name: "Claude Main",
              authKind: "oauth",
              createdAt: "2026-01-01T00:00:00.000Z",
              quota: {
                supported: true,
                updatedAt: iso(0),
                windows: [{ id: "five_hour", label: "5 小时窗口", remainingPercent: c.remaining, resetAt: iso(2 * HOUR) }],
              },
            }],
          });
        }
        if (url.includes("/api/v1/api-pool")) return okResponse({ items: [] });
        if (url.includes("/api/v1/instances")) {
          return okResponse({ instances: [{ id: "inst-1", paneId: "p1", agent: "claude", profileId: "claude-1" }] });
        }
        return okResponse({});
      }) as typeof fetch;

      await renderWithSettings(
        <CodingHubComposerUsage paneId="p1" agent="claude" enabled={true} fetchImpl={fetchImpl} />,
        { usageCount: c.usageCount },
        `${c.usageCount}-${c.remaining}`,
      );
      const badge = page.container.querySelector('[data-ch-composer-usage="1"]')!;
      expect(badge.classList.contains("is-high")).toBe(c.expectHigh);
    }
  });

  test("I-674 ③: 403/auth-expired with stale windows keeps old percent, marks stale, and shows 登录过期 on badge title & page; reset wins; empty windows fall back", async () => {
    const staleAt = "2026-12-28T10:15:00.000Z";
    const expectedTime = formatLocalTime(staleAt);
    const stale403Profile = {
      id: "claude-403",
      agent: "claude",
      name: "Claude 403",
      authKind: "oauth",
      createdAt: "2026-01-01T00:00:00.000Z",
      quota: {
        supported: true,
        isForbidden: true,
        error: "查额度失败（HTTP 403）",
        updatedAt: staleAt,
        windows: [
          { id: "five_hour", label: "5 小时窗口", remainingPercent: 15, resetAt: iso(2 * HOUR) },
          { id: "seven_day", label: "7 天窗口", remainingPercent: 50, resetAt: iso(48 * HOUR) },
        ],
      },
    };
    const fetch403 = (async (input: string | URL | Request) => {
      const url = typeof input === "string" ? input : input instanceof URL ? input.toString() : input.url;
      if (url.includes("/api/v1/profiles")) return okResponse({ profiles: [stale403Profile] });
      if (url.includes("/api/v1/api-pool")) return okResponse({ items: [] });
      if (url.includes("/api/v1/instances")) {
        return okResponse({ instances: [{ id: "i1", paneId: "p1", agent: "claude", profileId: "claude-403" }] });
      }
      return okResponse({});
    }) as typeof fetch;

    await renderWithSettings(
      <>
        <CodingHubUsagePage fetchImpl={fetch403} />
        <CodingHubComposerUsage paneId="p1" agent="claude" enabled={true} fetchImpl={fetch403} />
      </>,
      { usageCount: "left" },
      "i674-403-stale",
    );
    const rowEl = page.container.querySelector('[data-usage-row="auth:claude-403"]')!;
    const statusEl = rowEl.querySelector('.ch-usage-line-status')!;
    expect(statusEl.getAttribute("data-usage-status")).toBe("stale");
    expect(statusEl.textContent).toContain("数据较旧");
    expect(statusEl.textContent).toContain("登录过期");
    expect(statusEl.textContent).toContain(expectedTime);
    expect(rowEl.getAttribute("title")).toContain("登录过期");

    const badge = page.container.querySelector('[data-ch-composer-usage="1"]')!;
    expect(badge.getAttribute("data-usage-status")).toBe("stale");
    expect(badge.classList.contains("is-stale")).toBe(true);
    expect(badge.classList.contains("is-high")).toBe(true);
    expect(badge.textContent).toContain("15%");
    const fill = badge.querySelector<HTMLElement>(".ch-usage-bar-fill")!;
    expect(fill.style.width).toBe("15%");
    expect(badge.getAttribute("title")).toContain("数据较旧");
    expect(badge.getAttribute("title")).toContain("登录过期");
    expect(badge.getAttribute("title")).toContain(expectedTime);

    const reset403Profile = {
      ...stale403Profile,
      id: "claude-403-reset",
      quota: {
        ...stale403Profile.quota,
        windows: [{ id: "five_hour", label: "5 小时窗口", remainingPercent: 15, resetAt: iso(-HOUR) }],
      },
    };
    const fetchReset = (async (input: string | URL | Request) => {
      const url = typeof input === "string" ? input : input instanceof URL ? input.toString() : input.url;
      if (url.includes("/api/v1/profiles")) return okResponse({ profiles: [reset403Profile] });
      if (url.includes("/api/v1/api-pool")) return okResponse({ items: [] });
      if (url.includes("/api/v1/instances")) {
        return okResponse({ instances: [{ id: "i2", paneId: "p2", agent: "claude", profileId: "claude-403-reset" }] });
      }
      return okResponse({});
    }) as typeof fetch;

    await renderWithSettings(
      <CodingHubComposerUsage paneId="p2" agent="claude" enabled={true} fetchImpl={fetchReset} />,
      { usageCount: "left" },
      "i674-403-reset",
    );
    const resetBadge = page.container.querySelector('[data-ch-composer-usage="1"]')!;
    expect(resetBadge.getAttribute("data-usage-status")).toBe("reset");
    expect(resetBadge.textContent).toContain("已重置");

    const fallthroughCases = [
      { id: "ft-exp", quota: { supported: true, isForbidden: true, error: "查额度失败（HTTP 403）", windows: [] }, expectedStatus: "expired", expectedText: "已过期" },
      { id: "ft-fail", quota: { supported: true, error: "查额度失败（HTTP 500）", windows: [] }, expectedStatus: "failed", expectedText: "失败" },
    ];
    for (const fc of fallthroughCases) {
      const ftFetch = (async (input: string | URL | Request) => {
        const url = typeof input === "string" ? input : input instanceof URL ? input.toString() : input.url;
        if (url.includes("/api/v1/profiles")) {
          return okResponse({ profiles: [{ id: fc.id, agent: "claude", name: fc.id, authKind: "oauth", createdAt: "2026-01-01T00:00:00.000Z", quota: fc.quota }] });
        }
        if (url.includes("/api/v1/api-pool")) return okResponse({ items: [] });
        if (url.includes("/api/v1/instances")) {
          return okResponse({ instances: [{ id: "ift", paneId: "pft", agent: "claude", profileId: fc.id }] });
        }
        return okResponse({});
      }) as typeof fetch;
      await renderWithSettings(
        <CodingHubComposerUsage paneId="pft" agent="claude" enabled={true} fetchImpl={ftFetch} />,
        { usageCount: "left" },
        fc.id,
      );
      const ftBadge = page.container.querySelector('[data-ch-composer-usage="1"]')!;
      expect(ftBadge.getAttribute("data-usage-status")).toBe(fc.expectedStatus);
      expect(ftBadge.textContent).toContain(fc.expectedText);
      expect(ftBadge.classList.contains("is-stale")).toBe(false);
    }
  });

  test("C2112: no-plan renders 没有可查的套餐 on CodingHubUsagePage and CodingHubComposerUsage (en: No coding plan on UsagePage)", async () => {
    const noPlanProfile = {
      id: "glm-no-plan",
      agent: "claude",
      name: "GLM Account",
      authKind: "oauth",
      createdAt: "2026-01-01T00:00:00.000Z",
      quota: {
        supported: true,
        error: "没有可查的套餐",
        windows: [],
      },
    };
    const fetchNoPlan = (async (input: string | URL | Request) => {
      const url = typeof input === "string" ? input : input instanceof URL ? input.toString() : input.url;
      if (url.includes("/api/v1/profiles")) return okResponse({ profiles: [noPlanProfile] });
      if (url.includes("/api/v1/api-pool")) return okResponse({ items: [] });
      if (url.includes("/api/v1/instances")) {
        return okResponse({ instances: [{ id: "i-np", paneId: "p-np", agent: "claude", profileId: "glm-no-plan" }] });
      }
      return okResponse({});
    }) as typeof fetch;

    await renderWithSettings(
      <>
        <CodingHubUsagePage fetchImpl={fetchNoPlan} />
        <CodingHubComposerUsage paneId="p-np" agent="claude" enabled={true} fetchImpl={fetchNoPlan} />
      </>,
      { language: "zh" },
      "c2112-no-plan-zh",
    );
    const statusEl = page.container.querySelector('[data-usage-row="auth:glm-no-plan"] .ch-usage-line-status')!;
    expect(statusEl.getAttribute("data-usage-status")).toBe("no-plan");
    expect(statusEl.textContent).toBe("没有可查的套餐");

    const badge = page.container.querySelector('[data-ch-composer-usage="1"]')!;
    expect(badge.getAttribute("data-usage-status")).toBe("no-plan");
    expect(badge.textContent).toBe("没有可查的套餐");
    expect(badge.textContent).not.toBe("—");
    expect(badge.classList.contains("is-high")).toBe(false);

    await renderWithSettings(
      <CodingHubUsagePage fetchImpl={fetchNoPlan} />,
      { language: "en" },
      "c2112-no-plan-en",
    );
    const enStatusEl = page.container.querySelector('[data-usage-row="auth:glm-no-plan"] .ch-usage-line-status')!;
    expect(enStatusEl.getAttribute("data-usage-status")).toBe("no-plan");
    expect(enStatusEl.textContent).toBe("No coding plan");
  });

  test("I-679 ③: CodingHubComposerUsage is fully English under en and keeps exact zh text", async () => {
    const mkFetch = (quota: Record<string, unknown>) => (async (input: string | URL | Request) => {
      const url = typeof input === "string" ? input : input instanceof URL ? input.toString() : input.url;
      if (url.includes("/api/v1/profiles")) {
        return okResponse({ profiles: [{ id: "p-i18n", agent: "claude", name: "Claude EN", authKind: "oauth", createdAt: "2026-01-01T00:00:00.000Z", quota }] });
      }
      if (url.includes("/api/v1/api-pool")) return okResponse({ items: [] });
      if (url.includes("/api/v1/instances")) {
        return okResponse({ instances: [{ id: "i-i18n", paneId: "p1", agent: "claude", profileId: "p-i18n" }] });
      }
      return okResponse({});
    }) as typeof fetch;

    const okQuota = {
      supported: true,
      updatedAt: "2026-12-28T10:15:00.000Z",
      windows: [
        { id: "five_hour", label: "5 小时窗口", remainingPercent: 60, resetAt: iso(2 * HOUR) },
        { id: "seven_day", label: "7 天窗口", remainingPercent: 75, resetAt: iso(48 * HOUR) },
      ],
    };
    await renderWithSettings(<CodingHubComposerUsage paneId="p1" agent="claude" enabled={true} fetchImpl={mkFetch(okQuota)} />, { language: "en" }, "i679-3-en-ok");
    const okBadge = page.container.querySelector('[data-ch-composer-usage="1"]')!;
    const okTitle = okBadge.getAttribute("title") ?? "";
    expect(okTitle).toContain("5 hours");
    expect(okTitle).toContain("7 days");
    expect(okTitle).toContain("Normal");
    expect(/[\u4e00-\u9fff]/.test(okTitle)).toBe(false);

    await renderWithSettings(<CodingHubComposerUsage paneId="p1" agent="claude" enabled={true} fetchImpl={mkFetch(okQuota)} />, { language: "zh" }, "i679-3-zh-ok");
    const zhOkTitle = page.container.querySelector('[data-ch-composer-usage="1"]')!.getAttribute("title") ?? "";
    expect(zhOkTitle).toContain("5 小时");
    expect(zhOkTitle).toContain("7 天");
    expect(zhOkTitle).toContain("重置 ");
    expect(zhOkTitle).toContain("正常");

    const cases: Array<{ key: string; quota: Record<string, unknown>; enText: string; zhText: string }> = [
      { key: "exp", quota: { supported: true, isForbidden: true, error: "查额度失败（HTTP 403）", windows: [] }, enText: "Expired", zhText: "已过期" },
      { key: "fail", quota: { supported: true, error: "查额度失败（HTTP 500）", windows: [] }, enText: "Failed", zhText: "失败" },
      { key: "noplan", quota: { supported: true, error: "没有可查的套餐", windows: [] }, enText: "No coding plan", zhText: "没有可查的套餐" },
      { key: "reset", quota: { supported: true, updatedAt: iso(0), windows: [{ id: "five_hour", label: "5 小时窗口", remainingPercent: 10, resetAt: iso(-HOUR) }] }, enText: "Reset", zhText: "已重置" },
    ];
    for (const c of cases) {
      await renderWithSettings(<CodingHubComposerUsage paneId="p1" agent="claude" enabled={true} fetchImpl={mkFetch(c.quota)} />, { language: "en" }, `i679-3-en-${c.key}`);
      const enBadge = page.container.querySelector('[data-ch-composer-usage="1"]')!;
      expect(enBadge.textContent).toBe(c.enText);
      expect(/[\u4e00-\u9fff]/.test(enBadge.getAttribute("title") ?? "")).toBe(false);

      await renderWithSettings(<CodingHubComposerUsage paneId="p1" agent="claude" enabled={true} fetchImpl={mkFetch(c.quota)} />, { language: "zh" }, `i679-3-zh-${c.key}`);
      expect(page.container.querySelector('[data-ch-composer-usage="1"]')!.textContent).toBe(c.zhText);
    }

    const stale403 = {
      supported: true,
      isForbidden: true,
      error: "查额度失败（HTTP 403）",
      updatedAt: "2026-12-28T10:15:00.000Z",
      windows: [{ id: "five_hour", label: "5 小时窗口", remainingPercent: 40, resetAt: iso(2 * HOUR) }],
    };
    await renderWithSettings(<CodingHubComposerUsage paneId="p1" agent="claude" enabled={true} fetchImpl={mkFetch(stale403)} />, { language: "en" }, "i679-3-en-stale");
    const staleTitle = page.container.querySelector('[data-ch-composer-usage="1"]')!.getAttribute("title") ?? "";
    expect(staleTitle).toContain("Stale data");
    expect(staleTitle).toContain("Sign-in expired");
    expect(/[\u4e00-\u9fff]/.test(staleTitle)).toBe(false);
  });

  test("I-679 ④: staleTitle avoids duplicating 登录过期 when quota.error already includes it, and keeps it for HTTP 403", async () => {
    const staleAt = "2026-12-28T10:15:00.000Z";
    const mkFetch = (error: string) => (async (input: string | URL | Request) => {
      const url = typeof input === "string" ? input : input instanceof URL ? input.toString() : input.url;
      if (url.includes("/api/v1/profiles")) {
        return okResponse({
          profiles: [{
            id: "c-dup",
            agent: "claude",
            name: "Claude Dup",
            authKind: "oauth",
            createdAt: "2026-01-01T00:00:00.000Z",
            quota: {
              supported: true,
              isForbidden: true,
              error,
              updatedAt: staleAt,
              windows: [{ id: "five_hour", label: "5 小时窗口", remainingPercent: 50, resetAt: iso(2 * HOUR) }],
            },
          }],
        });
      }
      if (url.includes("/api/v1/api-pool")) return okResponse({ items: [] });
      if (url.includes("/api/v1/instances")) return okResponse({ instances: [] });
      return okResponse({});
    }) as typeof fetch;

    await renderWithSettings(<CodingHubUsagePage fetchImpl={mkFetch("查额度失败（登录过期）")} />, { language: "zh" }, "i679-4-dup");
    const dupTitle = page.container.querySelector('[data-usage-row="auth:c-dup"]')!.getAttribute("title") ?? "";
    expect(dupTitle.split("登录过期").length - 1).toBe(1);

    await renderWithSettings(<CodingHubUsagePage fetchImpl={mkFetch("查额度失败（HTTP 403）")} />, { language: "zh" }, "i679-4-403");
    const httpTitle = page.container.querySelector('[data-usage-row="auth:c-dup"]')!.getAttribute("title") ?? "";
    expect(httpTitle).toContain("登录过期");
    expect(httpTitle).toContain("HTTP 403");
  });
});

