import { afterEach, beforeEach, describe, expect, test } from "bun:test";
import { act, createElement } from "react";

import { openPage, type Page } from "../../lib/page.fixture.ts";
import { SettingsProvider } from "../../lib/settings.ts";
import { MailWidgets, computePreviewSeconds, getVisibleMailWidgets } from "./MailWidgets.tsx";

describe("mail 4-piece widget state machine", () => {
  test("locked phase hides all 4 mail widgets", () => {
    const vis = getVisibleMailWidgets({
      phase: "locked",
      until: Date.now() + 5_000,
      manualClear: true,
      manualClearStashIds: ["s1"],
      cards: [{ stashId: "c1", text: "draft" }],
      stuckCards: [{ id: "m1", reason: "timeout" }],
    });
    expect(vis.showPreview).toBe(false);
    expect(vis.showBanner).toBe(false);
    expect(vis.showCards).toBe(false);
    expect(vis.showStuckCards).toBe(false);
  });

  test("preview, manualClear, copy cards, and stuck cards render independently when unlocked", () => {
    const vis = getVisibleMailWidgets({
      phase: "preview",
      until: 1_700_000_007_000,
      manualClear: true,
      manualClearStashIds: ["st-1", ""],
      cards: [{ stashId: "c-1", text: "unsent text" }],
      stuckCards: [{ id: "mail-1", reason: "clear_failed" }],
    });
    expect(vis.showPreview).toBe(true);
    expect(vis.showBanner).toBe(true);
    expect(vis.showCards).toBe(true);
    expect(vis.showStuckCards).toBe(true);
    expect(vis.manualClearStashIds).toEqual(["st-1"]);
  });

  test("computePreviewSeconds clamps to 0 and defaults to 10 when until missing", () => {
    expect(computePreviewSeconds(undefined, 1000)).toBe(10);
    expect(computePreviewSeconds(6200, 1000)).toBe(6);
    expect(computePreviewSeconds(500, 1000)).toBe(0);
  });
});

describe("MailWidgets copy card (copyText 成功/失败分支)", () => {
  const descriptors = new Map<string, PropertyDescriptor | undefined>();
  let page: Page;
  let copiedTexts: string[];

  const fetchImpl = (async () =>
    ({ ok: true, status: 200, json: async () => ({ ok: true }) })) as unknown as typeof fetch;

  const renderWidgets = async () => {
    await page.render(
      createElement(SettingsProvider, {
        children: createElement(MailWidgets, {
          paneId: "p1",
          mailState: { phase: "idle", cards: [{ stashId: "c1", text: "hello draft" }] },
          onRefresh: () => {},
          fetchImpl,
        }),
      }),
    );
    await act(async () => {
      await new Promise((r) => setTimeout(r, 0));
    });
  };

  const clickCopy = async () => {
    const btn = page.container.querySelector<HTMLButtonElement>(".ch-mail-copy-btn")!;
    expect(btn).not.toBeNull();
    await act(async () => {
      btn.click();
    });
    await act(async () => {
      await new Promise((r) => setTimeout(r, 0));
    });
  };

  beforeEach(() => {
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
    copiedTexts = [];
  });

  afterEach(async () => {
    await page.close();
    for (const [key, descriptor] of descriptors) {
      if (descriptor) Object.defineProperty(globalThis, key, descriptor);
      else Reflect.deleteProperty(globalThis, key);
    }
    descriptors.clear();
  });

  test("copyText 成功（true）才提示已复制", async () => {
    const originalNavigator = globalThis.navigator;
    Object.defineProperty(globalThis, "navigator", {
      configurable: true,
      value: {
        clipboard: {
          writeText: async (text: string) => {
            copiedTexts.push(text);
          },
        },
      },
    });
    try {
      await renderWidgets();
      await clickCopy();
    } finally {
      Object.defineProperty(globalThis, "navigator", { configurable: true, value: originalNavigator });
    }
    expect(copiedTexts).toEqual(["hello draft"]);
    expect(page.container.querySelector(".ch-mail-copy-btn")?.textContent ?? "").toContain("已复制");
    expect(page.container.querySelector("[data-mail-copy-manual]")).toBeNull();
  });

  test("非安全上下文 copyText 失败（false）时选中文字并提示手动复制，不提示已复制", async () => {
    const originalNavigator = globalThis.navigator;
    const doc = globalThis.document as unknown as { execCommand?: unknown };
    const originalExec = doc.execCommand;
    Object.defineProperty(globalThis, "navigator", {
      configurable: true,
      value: { clipboard: undefined },
    });
    doc.execCommand = () => false;
    try {
      await renderWidgets();
      await clickCopy();
    } finally {
      Object.defineProperty(globalThis, "navigator", { configurable: true, value: originalNavigator });
      doc.execCommand = originalExec;
    }
    const manual = page.container.querySelector("[data-mail-copy-manual]")!;
    expect(manual).not.toBeNull();
    expect(manual.textContent ?? "").toContain("手动复制");
    expect(page.container.querySelector(".ch-mail-copy-btn")?.textContent ?? "").not.toContain("已复制");
  });
});
