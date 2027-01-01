import { afterEach, beforeEach, describe, expect, test } from "bun:test";
import { act } from "react";

import { openPage, type Page } from "../../lib/page.fixture.ts";
import { SettingsProvider } from "../../lib/settings.ts";
import { SETTINGS_STORAGE_KEY } from "../../lib/themeBoot.ts";
import { translate } from "../../lib/i18n.ts";
import {
  balanceColorTone,
  balanceToneClass,
  extractLegacyBalanceText,
  isBalanceWindow,
  isLowBalanceWindow,
  LOW_BALANCE_THRESHOLD_POLICY,
  resolveBalanceText,
} from "./balance.ts";
import { CodingHubComposerUsage } from "./CodingHubComposerUsage.tsx";
import { CodingHubUsageBar } from "./CodingHubUsageBar.tsx";
import { CodingHubUsagePage } from "./CodingHubUsagePage.tsx";
import {
  formatWindowCell,
  homeWindowPair,
  isLowWindow,
  normalizeQuotaSnapshot,
  quotaStatusLabel,
} from "./model.ts";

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
  localStorage.clear();
});
afterEach(async () => {
  await page.close();
  for (const [key, descriptor] of descriptors) {
    if (descriptor) Object.defineProperty(globalThis, key, descriptor);
    else Reflect.deleteProperty(globalThis, key);
  }
  descriptors.clear();
});

async function renderUsed(node: React.ReactElement) {
  await act(async () => {
    page.render(node);
    await new Promise((r) => setTimeout(r, 40));
  });
}

describe("Stage 213 I-665 / C2076 / C2077: direct balance, low-balance tones, and Kimi singular", () => {
  test("single/dual currency, low-balance color thresholds, unreadable, legacy cache, and Kimi singular", () => {
    expect(LOW_BALANCE_THRESHOLD_POLICY).toEqual({ cnyWarn: 10, usdWarn: 2, dangerAtOrBelow: 0 });

    const dual = normalizeQuotaSnapshot({
      supported: true,
      windows: [
        { id: "deepseek_balance", label: "余额 (CNY)", remainingPercent: 100, balanceText: "¥9.99", detail: "总 ¥9.99（充值 ¥8.00 + 赠送 ¥1.99）" },
        { id: "deepseek_balance_USD", label: "余额 (USD)", remainingPercent: 100, balanceText: "$5.60", detail: "总 $5.60" },
      ],
    });
    expect(dual.status).toBe("ok");
    expect(isBalanceWindow(dual.windows[0])).toBe(true);
    expect(resolveBalanceText(dual.windows[0])).toBe("¥9.99");
    expect(resolveBalanceText(dual.windows[1])).toBe("$5.60");
    expect(balanceColorTone(dual.windows[0])).toBe("warn");
    expect(balanceColorTone(dual.windows[1])).toBe("none");
    expect(balanceToneClass(dual.windows[0])).toBe(" ch-usage-balance-warn");
    expect(homeWindowPair(dual.windows).map((w) => w?.balanceText)).toEqual(["¥9.99", "$5.60"]);
    expect(formatWindowCell(dual.windows[0], "left")).toBe("¥9.99");
    expect(formatWindowCell(dual.windows[0], "used")).toBe("¥9.99");

    // C2077 边界用例：9.99 CNY / 10 CNY / 0 / 负数 / 1.99 USD / 2 USD / 其他币种 / 读不到
    expect(balanceColorTone({ id: "deepseek_balance", balanceText: "¥9.99", detail: null })).toBe("warn");
    expect(balanceColorTone({ id: "deepseek_balance", balanceText: "¥10.00", detail: null })).toBe("none");
    expect(balanceColorTone({ id: "moonshot_balance", balanceText: "¥0.00", detail: null })).toBe("danger");
    expect(balanceColorTone({ id: "moonshot_balance", balanceText: "-¥1.50", detail: null })).toBe("danger");
    expect(balanceColorTone({ id: "deepseek_balance_USD", balanceText: "$1.99", detail: null })).toBe("warn");
    expect(balanceColorTone({ id: "deepseek_balance_USD", balanceText: "$2.00", detail: null })).toBe("none");
    expect(balanceColorTone({ id: "deepseek_balance_EUR", balanceText: "EUR 5.00", detail: null })).toBe("none");
    expect(balanceColorTone({ id: "deepseek_balance_EUR", balanceText: "EUR 0.00", detail: null })).toBe("danger");
    expect(balanceColorTone(null)).toBe("none");

    const zero = normalizeQuotaSnapshot({
      supported: true,
      windows: [{ id: "moonshot_balance", label: "余额 (CNY)", remainingPercent: 0, balanceText: "¥0.00", detail: "可用 ¥0.00" }],
    });
    expect(balanceColorTone(zero.windows[0])).toBe("danger");
    expect(isLowBalanceWindow(zero.windows[0])).toBe(false);
    expect(isLowWindow(zero.windows[0])).toBe(false);
    expect(zero.windows[0]?.isLow).toBe(false);
    expect(homeWindowPair(zero.windows)[1]).toBeNull();

    const unreadable = normalizeQuotaSnapshot({
      supported: false,
      windows: [],
      error: "读不到余额（DeepSeek 余额响应缺少有效 total_balance）",
    });
    expect(unreadable.status).toBe("unreadable");
    expect(quotaStatusLabel(unreadable.status)).toBe("读不到");
    expect(quotaStatusLabel(unreadable.status, (k) => translate("en", k))).toBe("Unavailable");
    expect(balanceColorTone(unreadable.windows[0])).toBe("none");

    const legacy = normalizeQuotaSnapshot({
      supported: true,
      windows: [
        { id: "deepseek_balance", label: "余额 (CNY)", remainingPercent: 100, detail: "总 ¥12.34（充值 ¥10.00 + 赠送 ¥2.34）" },
        { id: "moonshot_balance", label: "余额 (CNY)", remainingPercent: 100, detail: "可用 ¥3.00 · 现金 ¥5.00" },
        { id: "deepseek_balance_BAD", label: "余额 (CNY)", remainingPercent: 100, detail: "无法提取" },
      ],
    });
    expect(legacy.windows[0]?.balanceText).toBe("¥12.34");
    expect(legacy.windows[1]?.balanceText).toBe("¥3.00");
    expect(legacy.windows[2]?.balanceText).toBeNull();
    expect(extractLegacyBalanceText("five_hour", "总 ¥12.34")).toBeNull();

    // C2076 Kimi 单数 usage 兜底：label 为「当前额度」，不伪标 5h/7d，且 homeWindowPair 可展示
    const kimiSingular = normalizeQuotaSnapshot({
      supported: true,
      windows: [{ id: "kimi_current", label: "当前额度", remainingPercent: 80, resetAt: "2099-01-01T00:00:00.000Z" }],
    });
    expect(kimiSingular.windows[0]?.bucket).toBe("other");
    expect(homeWindowPair(kimiSingular.windows)[0]?.label).toBe("当前额度");
    expect(homeWindowPair(kimiSingular.windows)[1]).toBeNull();
  });

  test("UsagePage, UsageBar, and ComposerUsage render balance tones and Kimi singular window", async () => {
    const nowIso = new Date(Date.now() - 60_000).toISOString();
    const futureIso = new Date(Date.now() + 3_600_000).toISOString();
    const apiPool = [
      {
        id: "ds-1", name: "DeepSeek", vendorId: "deepseek", provider: "deepseek",
        baseUrl: "https://api.deepseek.com", keyMasked: "sk-test-dummy", models: [],
        createdAt: "2026-12-01T00:00:00.000Z", boundAgents: ["claude"],
        quota: {
          supported: true,
          windows: [
            { id: "deepseek_balance", label: "余额 (CNY)", remainingPercent: 100, balanceText: "¥9.99", detail: "总 ¥9.99（充值 ¥8.00 + 赠送 ¥1.99）" },
            { id: "deepseek_balance_USD", label: "余额 (USD)", remainingPercent: 100, balanceText: "$5.60", detail: "总 $5.60" },
          ],
          updatedAt: nowIso,
        },
      },
      {
        id: "ms-1", name: "Moonshot", vendorId: "moonshotai-cn", provider: "moonshotai-cn",
        baseUrl: "https://api.moonshot.cn/v1", keyMasked: "sk-test-dummy", models: [],
        createdAt: "2026-12-02T00:00:00.000Z", boundAgents: [],
        quota: {
          supported: true,
          windows: [{ id: "moonshot_balance", label: "余额 (CNY)", remainingPercent: 0, balanceText: "¥0.00", detail: "可用 ¥0.00" }],
          updatedAt: nowIso,
        },
      },
      {
        id: "kimi-1", name: "Kimi Code", vendorId: "kimi-coding", provider: "kimi-coding",
        baseUrl: "https://api.kimi.com/coding/v1", keyMasked: "sk-test-dummy", models: [],
        createdAt: "2026-12-03T00:00:00.000Z", boundAgents: ["claude"],
        quota: {
          supported: true,
          windows: [{ id: "kimi_current", label: "当前额度", remainingPercent: 80, resetAt: futureIso }],
          updatedAt: nowIso,
        },
      },
    ];
    const instances = [
      { id: "i1", paneId: "p-ds", agent: "claude", accountProfileId: "ds-1", profileId: "ds-1" },
      { id: "i2", paneId: "p-kimi", agent: "claude", accountProfileId: "kimi-1", profileId: "kimi-1" },
    ];
    const fetchImpl = (async (input: RequestInfo | URL) => {
      const url = String(input);
      if (url.includes("/api-pool")) return new Response(JSON.stringify(apiPool), { status: 200, headers: { "Content-Type": "application/json" } });
      if (url.includes("/instances")) return new Response(JSON.stringify(instances), { status: 200, headers: { "Content-Type": "application/json" } });
      return new Response(JSON.stringify([]), { status: 200, headers: { "Content-Type": "application/json" } });
    }) as unknown as typeof fetch;

    localStorage.setItem(SETTINGS_STORAGE_KEY, JSON.stringify({ showUsage: true, usageCount: "used" }));
    await renderUsed(<CodingHubUsagePage fetchImpl={fetchImpl} />);
    const dsRow = page.container.querySelector('[data-usage-row="api:ds-1"]')!;
    expect(dsRow.textContent).toContain("¥9.99");
    expect(dsRow.textContent).toContain("$5.60");
    expect(dsRow.querySelectorAll('[data-balance-tone="warn"]').length).toBe(1);
    expect(dsRow.querySelectorAll('[data-balance-tone="none"]').length).toBe(1);
    expect(dsRow.querySelector("progress")).toBeNull();

    await renderUsed(
      <SettingsProvider>
        <CodingHubUsageBar selectedMachineId="local" selectedPaneId="p-ds" fetchImpl={fetchImpl} />
      </SettingsProvider>,
    );
    const msBar = page.container.querySelector('[data-usage-pinned-row="api:ms-1"]')!;
    expect(msBar.textContent).toContain("¥0.00");
    expect(msBar.querySelector('[data-balance-tone="danger"]')).not.toBeNull();
    expect(msBar.querySelector(".ch-usage-energy")).toBeNull();
    expect(msBar.classList.contains("is-low")).toBe(false);

    const kimiBar = page.container.querySelector('[data-usage-pinned-row="api:kimi-1"]')!;
    expect(kimiBar.textContent).toContain("20%");
    expect(kimiBar.textContent).toContain("当前额度");

    await renderUsed(
      <SettingsProvider>
        <CodingHubComposerUsage paneId="p-ds" agent="claude" enabled={true} fetchImpl={fetchImpl} />
      </SettingsProvider>,
    );
    const comp = page.container.querySelector('[data-ch-composer-usage="1"]')!;
    expect(comp.textContent).toContain("¥9.99");
    expect(comp.getAttribute("data-balance-tone")).toBe("warn");
    expect(comp.querySelector(".ch-usage-bars")).toBeNull();

    await renderUsed(
      <SettingsProvider>
        <CodingHubComposerUsage paneId="p-kimi" agent="claude" enabled={true} fetchImpl={fetchImpl} />
      </SettingsProvider>,
    );
    const kimiComp = page.container.querySelector('[data-ch-composer-usage="1"]')!;
    expect(kimiComp.textContent).toContain("20%");
    expect(kimiComp.getAttribute("title")).toContain("当前额度");
  });
});
