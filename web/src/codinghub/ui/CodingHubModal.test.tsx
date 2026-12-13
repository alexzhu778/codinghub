import { afterEach, beforeEach, describe, expect, it } from "bun:test";
import { act, useState } from "react";

import { openPage, type Page } from "../../lib/page.fixture.ts";
import { CodingHubModal } from "./CodingHubModal.tsx";

interface MockVisualViewport extends EventTarget {
  width: number;
  height: number;
  offsetTop: number;
  offsetLeft: number;
  pageTop: number;
  pageLeft: number;
  scale: number;
}

function createMockVisualViewport(width: number, height: number): MockVisualViewport {
  const target = new EventTarget() as MockVisualViewport;
  target.width = width;
  target.height = height;
  target.offsetTop = 0;
  target.offsetLeft = 0;
  target.pageTop = 0;
  target.pageLeft = 0;
  target.scale = 1;
  return target;
}

function fire(el: EventTarget, event: unknown): void {
  el.dispatchEvent(event as Event);
}

describe("CodingHubModal（阶段 140 S2 共用弹窗外壳）", () => {
  let page: Page | null = null;
  let origInnerHeight: number;
  let origVisualViewport: VisualViewport | null;

  beforeEach(() => {
    page = openPage("https://codinghub.example/");
    origInnerHeight = window.innerHeight;
    origVisualViewport = window.visualViewport;
    document.documentElement.removeAttribute("data-keyboard");
    document.documentElement.style.removeProperty("--app-height");
  });

  afterEach(async () => {
    Object.defineProperty(window, "innerHeight", { configurable: true, value: origInnerHeight });
    Object.defineProperty(window, "visualViewport", { configurable: true, value: origVisualViewport });
    document.documentElement.removeAttribute("data-keyboard");
    document.documentElement.style.removeProperty("--app-height");
    await page?.close();
    page = null;
  });

  it("通过 Portal 挂到 document.body，脱离侧栏容器且阻断 React 事件冒泡", async () => {
    let parentClicks = 0;
    let parentPointerDowns = 0;
    let parentTouchStarts = 0;
    let parentKeyDowns = 0;

    await page!.render(
      <div
        data-testid="sidebar-drawer"
        onClick={() => { parentClicks += 1; }}
        onPointerDown={() => { parentPointerDowns += 1; }}
        onTouchStart={() => { parentTouchStarts += 1; }}
        onKeyDown={() => { parentKeyDowns += 1; }}
      >
        <CodingHubModal ariaLabel="测试弹窗" onClose={() => {}}>
          <button type="button" data-testid="inner-btn">内部按钮</button>
        </CodingHubModal>
      </div>,
    );

    const sidebar = document.querySelector<HTMLElement>('[data-testid="sidebar-drawer"]')!;
    const dialog = document.querySelector<HTMLElement>('[role="dialog"][aria-label="测试弹窗"]')!;
    expect(dialog).not.toBeNull();
    expect(dialog.getAttribute("data-ch-modal")).toBe("1");
    expect(sidebar.contains(dialog)).toBe(false);
    expect(document.body.contains(dialog)).toBe(true);

    const innerBtn = document.querySelector<HTMLButtonElement>('[data-testid="inner-btn"]')!;
    const W = page!.window;
    await act(async () => {
      fire(innerBtn, new W.Event("pointerdown", { bubbles: true }));
      fire(innerBtn, new W.Event("touchstart", { bubbles: true }));
      innerBtn.click();
      fire(innerBtn, new W.KeyboardEvent("keydown", { key: "a", bubbles: true }));
    });

    expect(parentClicks).toBe(0);
    expect(parentPointerDowns).toBe(0);
    expect(parentTouchStarts).toBe(0);
    expect(parentKeyDowns).toBe(0);
  });

  it("遮罩点击关闭、按住拖出不误关、Esc 关闭、busy 锁定", async () => {
    let closed = 0;
    let setBusyFn: ((v: boolean) => void) | null = null;
    function Harness() {
      const [busy, setBusy] = useState(false);
      setBusyFn = setBusy;
      return (
        <CodingHubModal ariaLabel="关闭测试" busy={busy} onClose={() => { closed += 1; }}>
          <input aria-label="输入框" data-testid="modal-input" />
        </CodingHubModal>
      );
    }

    await page!.render(<Harness />);
    const scrim = document.querySelector<HTMLElement>('[data-ch-modal-scrim="1"]')!;
    const input = document.querySelector<HTMLInputElement>('[data-testid="modal-input"]')!;

    const W = page!.window;
    // 从内部按下拖到遮罩松开 → 不应关闭
    await act(async () => {
      fire(input, new W.MouseEvent("mousedown", { bubbles: true }));
      fire(scrim, new W.MouseEvent("click", { bubbles: true }));
    });
    expect(closed).toBe(0);

    // 直接在遮罩按下并点击 → 关闭
    await act(async () => {
      fire(scrim, new W.MouseEvent("mousedown", { bubbles: true }));
      fire(scrim, new W.MouseEvent("click", { bubbles: true }));
    });
    expect(closed).toBe(1);

    // Esc 关闭
    await act(async () => {
      fire(input, new W.KeyboardEvent("keydown", { key: "Escape", bubbles: true, cancelable: true }));
    });
    expect(closed).toBe(2);

    // busy=true 时遮罩与 Esc 均不可关闭
    await act(async () => {
      setBusyFn!(true);
    });
    await act(async () => {
      fire(scrim, new W.MouseEvent("mousedown", { bubbles: true }));
      fire(scrim, new W.MouseEvent("click", { bubbles: true }));
      fire(input, new W.KeyboardEvent("keydown", { key: "Escape", bubbles: true, cancelable: true }));
    });
    expect(closed).toBe(2);
  });

  it("焦点圈定（Tab / Shift+Tab 循环）与关闭后焦点归还", async () => {
    function Harness() {
      const [open, setOpen] = useState(false);
      return (
        <div>
          <button type="button" data-testid="trigger" onClick={() => setOpen(true)}>打开弹窗</button>
          <CodingHubModal open={open} ariaLabel="焦点弹窗" onClose={() => setOpen(false)}>
            <button type="button" data-testid="first-btn">首控件</button>
            <button type="button" data-testid="last-btn">末控件</button>
          </CodingHubModal>
        </div>
      );
    }

    await page!.render(<Harness />);
    const trigger = document.querySelector<HTMLButtonElement>('[data-testid="trigger"]')!;
    trigger.focus();
    expect(document.activeElement).toBe(trigger);

    await act(async () => {
      trigger.click();
    });
    const first = document.querySelector<HTMLButtonElement>('[data-testid="first-btn"]')!;
    const last = document.querySelector<HTMLButtonElement>('[data-testid="last-btn"]')!;
    expect(document.activeElement).toBe(first);

    const W = page!.window;
    // Shift+Tab 从首控件回到末控件
    await act(async () => {
      fire(first, new W.KeyboardEvent("keydown", { key: "Tab", shiftKey: true, bubbles: true, cancelable: true }));
    });
    expect(document.activeElement).toBe(last);

    // Tab 从末控件回到首控件
    await act(async () => {
      fire(last, new W.KeyboardEvent("keydown", { key: "Tab", bubbles: true, cancelable: true }));
    });
    expect(document.activeElement).toBe(first);

    // Esc 关闭并归还焦点给触发按钮
    await act(async () => {
      fire(first, new W.KeyboardEvent("keydown", { key: "Escape", bubbles: true, cancelable: true }));
    });
    expect(document.querySelector('[role="dialog"]')).toBeNull();
    expect(document.activeElement).toBe(trigger);
  });

  it("C663 #2/#3: 只认上游 data-keyboard + --app-height；无 data-keyboard 不误缩；键盘开着滚动后不被拉回", async () => {
    Object.defineProperty(window, "innerHeight", { configurable: true, value: 844 });
    const vv = createMockVisualViewport(390, 844);
    Object.defineProperty(window, "visualViewport", { configurable: true, value: vv });

    await page!.render(
      <CodingHubModal ariaLabel="键盘弹窗" onClose={() => {}}>
        <input aria-label="顶部输入" data-testid="top-input" />
        <input aria-label="底部输入" data-testid="bottom-input" />
      </CodingHubModal>,
    );

    const scrim = document.querySelector<HTMLElement>('[data-ch-modal-scrim="1"]')!;
    const dialog = document.querySelector<HTMLElement>('[role="dialog"][aria-label="键盘弹窗"]')!;
    const bottomInput = document.querySelector<HTMLInputElement>('[data-testid="bottom-input"]')!;

    // 1. 无 data-keyboard 时，即使 visualViewport 偏小（如 iPhone 主屏幕状态栏或双指缩放），弹窗绝不误缩
    await act(async () => {
      vv.height = 600;
      vv.dispatchEvent(new Event("resize"));
    });
    expect(scrim.getAttribute("data-keyboard-open")).toBeNull();

    // 2. 模拟弹窗容器在 420px 可视高度内，底部输入框初始落在 520px（被键盘遮挡）
    dialog.getBoundingClientRect = () =>
      ({ top: 12, bottom: 408, left: 12, right: 378, width: 366, height: 396, x: 12, y: 12, toJSON() {} }) as DOMRect;
    let scrolledIntoViewCount = 0;
    bottomInput.scrollIntoView = () => { scrolledIntoViewCount += 1; };
    bottomInput.getBoundingClientRect = () => {
      const top = 520 - dialog.scrollTop;
      return { top, bottom: top + 40, left: 24, right: 354, width: 330, height: 40, x: 24, y: top, toJSON() {} } as DOMRect;
    };

    const W = page!.window;
    await act(async () => {
      bottomInput.focus();
      fire(bottomInput, new W.FocusEvent("focusin", { bubbles: true }));
    });
    dialog.scrollTop = 0;
    scrolledIntoViewCount = 0;

    // 3. 上游 viewport.ts 置上 data-keyboard 与 --app-height → 弹窗响应并滚一次让聚焦输入框可见
    await act(async () => {
      document.documentElement.setAttribute("data-keyboard", "");
      document.documentElement.style.setProperty("--app-height", "420px");
      await new Promise((r) => setTimeout(r, 0));
    });

    expect(scrim.getAttribute("data-keyboard-open")).toBe("1");
    expect(scrolledIntoViewCount).toBeGreaterThan(0);
    const rectAfter = bottomInput.getBoundingClientRect();
    expect(rectAfter.bottom).toBeLessThanOrEqual(408);
    expect(rectAfter.top).toBeGreaterThanOrEqual(12);

    // 4. C663 #3: 键盘保持开启时，用户滚到底部后再派发 visualViewport scroll 或无关 style 变化，绝不拉回
    const countAfterKeyboard = scrolledIntoViewCount;
    dialog.scrollTop = 300;
    await act(async () => {
      vv.dispatchEvent(new Event("scroll"));
      document.documentElement.style.setProperty("--unrelated-var", "1");
      await new Promise((r) => setTimeout(r, 0));
    });
    expect(dialog.scrollTop).toBe(300);
    expect(scrolledIntoViewCount).toBe(countAfterKeyboard);
  });

  it("C663 #4: 弹窗 z-index（10100）高于会话区浮层（9996-10002），低于 ModelCombobox（10200）与 LoginToast（10300）", async () => {
    const { readFileSync } = await import("node:fs");
    const { join } = await import("node:path");
    const webRoot = join(import.meta.dir, "..", "..", "..");
    const modalCss = readFileSync(join(webRoot, "src/codinghub/ui/CodingHubModal.css"), "utf8");
    const statusStyles = readFileSync(join(webRoot, "src/codinghub/status/styles.ts"), "utf8");
    const uiCss = readFileSync(join(webRoot, "src/codinghub/settings/ui/ui.css"), "utf8");
    const loginToast = readFileSync(join(webRoot, "src/codinghub/login/LoginToast.tsx"), "utf8");

    const modalZ = Number(modalCss.match(/z-index:\s*var\(--ch-modal-z,\s*(\d+)\)/)?.[1] ?? 0);
    const floatingZs = [...statusStyles.matchAll(/z-index:\s*(\d+)/g)].map((m) => Number(m[1]));
    const comboZ = Number(uiCss.match(/\.ch-model-combobox-list[\s\S]*?z-index:\s*(\d+)/)?.[1] ?? 0);
    const toastZ = Number(loginToast.match(/zIndex:\s*(\d+)/)?.[1] ?? 0);

    expect(modalZ).toBe(10100);
    expect(floatingZs.length).toBeGreaterThan(0);
    for (const z of floatingZs) expect(modalZ).toBeGreaterThan(z);
    expect(comboZ).toBeGreaterThan(modalZ);
    expect(toastZ).toBeGreaterThan(modalZ);
  });
});
