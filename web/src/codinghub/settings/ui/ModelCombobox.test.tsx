import { afterEach, beforeEach, describe, expect, it } from "bun:test";
import { act, createElement, useState } from "react";

import { openPage, reactProps, type Page } from "../../../lib/page.fixture.ts";
import { SettingsProvider } from "../../../lib/settings.ts";
import { ModelCombobox } from "./ModelCombobox.tsx";

const OPTIONS = ["claude-sonnet", "Claude-Opus", "codex-1"];

function Harness(props: {
  initial: string;
  options: readonly string[];
  allowCustom?: boolean;
  commitPolicy?: "strict" | "live";
  disabled?: boolean;
  changes?: string[];
}) {
  const [value, setValue] = useState(props.initial);
  return createElement(ModelCombobox, {
    id: "test-model-combobox",
    value,
    options: props.options,
    allowCustom: props.allowCustom,
    commitPolicy: props.commitPolicy,
    disabled: props.disabled,
    className: "ch-settings-text-input",
    placeholder: "选择或输入模型",
    onChange: (next: string) => {
      setValue(next);
      props.changes?.push(next);
    },
  });
}

describe("ModelCombobox 可搜索模型下拉（I-311）", () => {
  const descriptors = new Map<string, PropertyDescriptor | undefined>();
  let page: Page;
  let changes: string[];
  let outerKeydowns = 0;

  beforeEach(() => {
    changes = [];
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
      await new Promise((r) => setTimeout(r, 0));
    });
  };

  const renderCombo = async (props: {
    initial?: string;
    options?: readonly string[];
    allowCustom?: boolean;
    commitPolicy?: "strict" | "live";
    disabled?: boolean;
    wrapped?: boolean;
  } = {}) => {
    const combo = createElement(Harness, {
      initial: props.initial ?? "",
      options: props.options ?? OPTIONS,
      allowCustom: props.allowCustom,
      commitPolicy: props.commitPolicy,
      disabled: props.disabled,
      changes,
    });
    await page.render(
      createElement(SettingsProvider, {
        children: props.wrapped
          ? createElement("div", { onKeyDown: () => { outerKeydowns += 1; } }, combo)
          : combo,
      }),
    );
    await flush();
  };

  const input = () => page.container.querySelector<HTMLInputElement>("input[role='combobox']")!;
  const doc = () => page.window.document as unknown as Document;
  const listbox = () => doc().querySelector<HTMLElement>("[role='listbox']");
  const options = () =>
    [...doc().querySelectorAll<HTMLElement>("[role='option']")].map((el) => ({
      value: el.getAttribute("data-value") ?? "",
      text: el.textContent ?? "",
      selected: el.getAttribute("aria-selected"),
      el,
    }));

  const clickEl = async (el: Element) => {
    await act(async () => {
      (el as HTMLElement).click();
    });
    await flush();
  };

  const keydown = async (
    el: HTMLElement,
    init: { key: string; keyCode?: number; isComposing?: boolean },
  ) => {
    let event: Event | null = null;
    await act(async () => {
      event = new page.window.KeyboardEvent("keydown", {
        key: init.key,
        bubbles: true,
        cancelable: true,
      }) as unknown as Event;
      if (init.isComposing !== undefined) {
        Object.defineProperty(event, "isComposing", { configurable: true, value: init.isComposing });
      }
      if (init.keyCode !== undefined) {
        Object.defineProperty(event, "keyCode", { configurable: true, value: init.keyCode });
      }
      el.dispatchEvent(event);
    });
    await flush();
    return event!;
  };

  it("点击输入框展开全部模型（不受当前值过滤）、当前值 aria-selected，门户渲染不被裁切", async () => {
    await renderCombo({ initial: "claude-sonnet" });
    const el = input();
    expect(el.getAttribute("role")).toBe("combobox");
    expect(el.getAttribute("aria-expanded")).toBe("false");
    expect(el.getAttribute("aria-autocomplete")).toBe("list");
    expect(listbox()).toBeNull();

    await clickEl(el);
    expect(el.getAttribute("aria-expanded")).toBe("true");
    expect(el.getAttribute("aria-controls")).toBeTruthy();
    const list = listbox()!;
    expect(list).not.toBeNull();
    // Portal 到 body：不在渲染容器内，但仍可按 aria-controls 找到
    expect(page.container.contains(list)).toBe(false);
    expect(doc().body.contains(list)).toBe(true);
    expect(doc().getElementById(el.getAttribute("aria-controls")!)).toBe(list);

    const opts = options();
    expect(opts.map((o) => o.value)).toEqual(OPTIONS);
    const selected = opts.filter((o) => o.selected === "true");
    expect(selected.map((o) => o.value)).toEqual(["claude-sonnet"]);
    expect(el.getAttribute("aria-activedescendant")).toBeTruthy();
  });

  it("点击右侧箭头立即展开全部模型", async () => {
    await renderCombo({ initial: "codex-1" });
    const toggle = page.container.querySelector<HTMLButtonElement>(".ch-model-combobox-toggle")!;
    expect(toggle).not.toBeNull();
    expect(toggle.disabled).toBe(false);
    expect(toggle.querySelector("svg.ch-model-combobox-chevron")).not.toBeNull();
    await clickEl(toggle);
    expect(input().getAttribute("aria-expanded")).toBe("true");
    expect(options().map((o) => o.value)).toEqual(OPTIONS);
  });

  it("C645-5: input/清空/箭头同处 .ch-combobox-control 边框内，箭头为 chevron SVG，disabled 时整体在框内灰显", async () => {
    await renderCombo({ initial: "claude-sonnet", disabled: true });
    const control = page.container.querySelector(".ch-combobox-control")!;
    expect(control).not.toBeNull();
    expect(control.classList.contains("is-disabled")).toBe(true);
    expect(control.contains(input())).toBe(true);
    const clear = control.querySelector<HTMLButtonElement>(".ch-model-combobox-clear")!;
    expect(clear).not.toBeNull();
    expect(clear.disabled).toBe(true);
    const toggle = control.querySelector<HTMLButtonElement>(".ch-model-combobox-toggle")!;
    expect(toggle).not.toBeNull();
    expect(toggle.disabled).toBe(true);
    expect(toggle.querySelector("svg.ch-model-combobox-chevron")).not.toBeNull();
  });

  it("开始打字后按不区分大小写包含过滤；无匹配显示「使用“xxx”」且失焦保留手填", async () => {
    await renderCombo({ initial: "" });
    await page.type(input(), "OPUS");
    await flush();
    // C645-4：部分匹配时末尾仍追加手填项（OPUS 无完全相同项）
    expect(options().map((o) => o.value)).toEqual(["Claude-Opus", "OPUS"]);

    await page.type(input(), "my-custom-model");
    await flush();
    const opts = options();
    expect(opts.map((o) => o.value)).toEqual(["my-custom-model"]);
    expect(opts[0]!.text).toBe("使用“my-custom-model”");

    // 失焦保留手填内容（不强制还原）
    await act(async () => {
      input().blur();
    });
    await flush();
    expect(input().value).toBe("my-custom-model");
    expect(changes).toContain("my-custom-model");
  });

  it("allowCustom=false：打字仅搜索、不接受手填、已录入候选由调用方排除、无自定义项", async () => {
    await renderCombo({ initial: "", allowCustom: false });
    await page.type(input(), "custom-x");
    await flush();
    expect(options()).toEqual([]);
    expect(page.window.document.body.textContent ?? "").not.toContain("使用“custom-x”");
    // 没有回传自定义值（选中值仍为空；输入框显示搜索文本供继续筛选）
    expect(changes).not.toContain("custom-x");
    expect(input().value).toBe("custom-x");

    await page.type(input(), "opus");
    await flush();
    expect(options().map((o) => o.value)).toEqual(["Claude-Opus"]);
    await clickEl(options()[0]!.el);
    expect(changes).toContain("Claude-Opus");
    expect(input().value).toBe("Claude-Opus");
  });

  it("allowCustom=false 且 disabled 时不可展开", async () => {
    await renderCombo({ initial: "", allowCustom: false, disabled: true });
    const el = input();
    expect(el.disabled).toBe(true);
    const toggle = page.container.querySelector<HTMLButtonElement>(".ch-model-combobox-toggle")!;
    expect(toggle.disabled).toBe(true);
    await clickEl(el);
    await clickEl(toggle);
    expect(el.getAttribute("aria-expanded")).toBe("false");
    expect(listbox()).toBeNull();
  });

  it("清空按钮回到空值", async () => {
    await renderCombo({ initial: "claude-sonnet" });
    const clear = page.container.querySelector<HTMLButtonElement>(".ch-model-combobox-clear")!;
    expect(clear).not.toBeNull();
    expect(clear.textContent).toContain("×");
    await clickEl(clear);
    expect(input().value).toBe("");
    expect(changes[changes.length - 1]).toBe("");
  });

  it("键盘 ArrowDown/ArrowUp 移动高亮、Enter 选中", async () => {
    await renderCombo({ initial: "claude-sonnet" });
    await clickEl(input());
    // 打开时高亮为当前值 claude-sonnet（index 0）
    expect(input().getAttribute("aria-activedescendant")).toBe(
      options()[0]!.el.id,
    );
    await keydown(input(), { key: "ArrowDown" });
    expect(input().getAttribute("aria-activedescendant")).toBe(options()[1]!.el.id);
    await keydown(input(), { key: "ArrowDown" });
    expect(input().getAttribute("aria-activedescendant")).toBe(options()[2]!.el.id);
    await keydown(input(), { key: "ArrowUp" });
    expect(input().getAttribute("aria-activedescendant")).toBe(options()[1]!.el.id);
    await keydown(input(), { key: "Enter" });
    expect(input().value).toBe("Claude-Opus");
    expect(changes).toContain("Claude-Opus");
    expect(listbox()).toBeNull();
  });

  it("Escape 只关下拉、阻止冒泡到外层并回滚搜索打字（不算改值）", async () => {
    outerKeydowns = 0;
    await renderCombo({ initial: "claude-sonnet", wrapped: true });
    await clickEl(input());
    await page.type(input(), "opus");
    await flush();
    expect(input().value).toBe("opus");
    outerKeydowns = 0;
    const ev = (await keydown(input(), { key: "Escape" })) as unknown as Event & {
      defaultPrevented: boolean;
    };
    expect(ev.defaultPrevented).toBe(true);
    expect(outerKeydowns).toBe(0);
    expect(listbox()).toBeNull();
    expect(input().getAttribute("aria-expanded")).toBe("false");
    // 打字搜索未选中即 Escape：回滚到打开时值
    expect(input().value).toBe("claude-sonnet");
  });

  it("IME 组字期间 Enter/Escape 不选中、不关闭（isComposing 与 keyCode 229）", async () => {
    await renderCombo({ initial: "claude-sonnet" });
    await clickEl(input());
    await keydown(input(), { key: "ArrowDown" });
    const before = input().value;
    // 直接以合成事件调用 handler，覆盖 happy-dom KeyboardEvent 未必透传的字段
    const onKeyDown = reactProps(input()).onKeyDown as (e: unknown) => void;
    const mk = (key: string, extra: Record<string, unknown>) => ({
      key,
      preventDefault() { (this as { prevented?: boolean }).prevented = true; },
      stopPropagation() { (this as { stopped?: boolean }).stopped = true; },
      nativeEvent: { isComposing: false, keyCode: 0, ...extra },
      ...extra,
    });
    await act(async () => {
      onKeyDown(mk("Enter", { isComposing: true }));
      onKeyDown(mk("Escape", { isComposing: true }));
      onKeyDown(mk("Enter", { keyCode: 229 }));
      onKeyDown(mk("Escape", { keyCode: 229 }));
    });
    await flush();
    expect(input().value).toBe(before);
    expect(listbox()).not.toBeNull();
    expect(input().getAttribute("aria-expanded")).toBe("true");
  });

  it("C645-4: 部分匹配时末尾追加手填项、完全匹配不重复、allowCustom=false 不追加", async () => {
    await renderCombo({ initial: "", options: ["gpt-6-sol", "gpt-6-pro"] });
    await page.type(input(), "gpt-6");
    await flush();
    let opts = options();
    expect(opts.map((o) => o.value)).toEqual(["gpt-6-sol", "gpt-6-pro", "gpt-6"]);
    expect(opts[opts.length - 1]!.text).toBe("使用“gpt-6”");
    await clickEl(opts[opts.length - 1]!.el);
    expect(input().value).toBe("gpt-6");
    expect(changes).toContain("gpt-6");
    expect(listbox()).toBeNull();

    // 完全匹配时不重复给出
    await page.type(input(), "gpt-6-sol");
    await flush();
    opts = options();
    expect(opts.map((o) => o.value)).toEqual(["gpt-6-sol"]);
    await act(async () => {
      input().blur();
    });
    await flush();

    // allowCustom=false：部分匹配也不出现手填项
    await renderCombo({ initial: "", options: ["gpt-6-sol", "gpt-6-pro"], allowCustom: false });
    await page.type(input(), "gpt-6");
    await flush();
    opts = options();
    expect(opts.map((o) => o.value)).toEqual(["gpt-6-sol", "gpt-6-pro"]);
    expect(doc().body.textContent ?? "").not.toContain("使用“gpt-6”");
  });

  it("C645-2: 25 项长列表展开滚当前值、键盘移动滚进可视区、滚动条 mousedown 不关列表且可拖、点选末项写入", async () => {
    const many = Array.from({ length: 25 }, (_, i) => `model-${i}`);
    const scrollCalls: Array<{ value: string | null; block: unknown }> = [];
    const proto = page.window.HTMLElement.prototype as unknown as Record<string, unknown>;
    const originalScroll = proto.scrollIntoView;
    proto.scrollIntoView = function (this: HTMLElement, opts?: { block?: unknown }) {
      scrollCalls.push({ value: this.getAttribute?.("data-value"), block: opts?.block });
    };
    try {
      // 展开时当前值在末尾应滚进可视区
      await renderCombo({ initial: "model-24", options: many });
      await clickEl(input());
      expect(options().length).toBe(25);
      expect(scrollCalls.some((c) => c.value === "model-24" && c.block === "nearest")).toBe(true);

      // 键盘移动滚进可视区
      scrollCalls.length = 0;
      await act(async () => {
        input().blur();
      });
      await flush();
      // 同一 Harness 状态保留 model-24：先点清空回到空值再展开（active 从首项起）
      await clickEl(page.container.querySelector<HTMLButtonElement>(".ch-model-combobox-clear")!);
      expect(input().value).toBe("");
      await clickEl(input());
      scrollCalls.length = 0;
      await keydown(input(), { key: "ArrowDown" });
      await keydown(input(), { key: "ArrowDown" });
      expect(input().getAttribute("aria-activedescendant")).toBe(options()[2]!.el.id);
      expect(scrollCalls.some((c) => c.value === "model-2" && c.block === "nearest")).toBe(true);

      // 滚动条按下（listbox 容器 mousedown）不 preventDefault、不因随后 blur 关列表
      const list = listbox()!;
      expect(list).not.toBeNull();
      let downEvent: Event | null = null;
      await act(async () => {
        downEvent = new page.window.MouseEvent("mousedown", { bubbles: true, cancelable: true }) as unknown as Event;
        list.dispatchEvent(downEvent);
      });
      await flush();
      expect((downEvent as unknown as Event).defaultPrevented).toBe(false);
      await act(async () => {
        input().blur();
      });
      await flush();
      expect(listbox()).not.toBeNull();
      expect(input().getAttribute("aria-expanded")).toBe("true");

      // mouseup 后焦点拉回 input 且列表仍开；点选最后一项写入并关闭
      await act(async () => {
        page.window.dispatchEvent(
          new page.window.MouseEvent("mouseup", { bubbles: true, cancelable: true }),
        );
      });
      await flush();
      expect(listbox()).not.toBeNull();
      await clickEl(options()[24]!.el);
      expect(input().value).toBe("model-24");
      expect(changes).toContain("model-24");
      expect(listbox()).toBeNull();
    } finally {
      if (originalScroll === undefined) delete proto.scrollIntoView;
      else proto.scrollIntoView = originalScroll;
    }
  });

  it("空列表时显示友好说明且仍可手填", async () => {
    await renderCombo({ initial: "", options: [] });
    await clickEl(input());
    const empty = doc().querySelector("[data-model-combobox-empty='1']")!;
    expect(empty).not.toBeNull();
    expect(empty.textContent).toContain("暂无可用模型，可直接输入模型名");
    await page.type(input(), "hand-model");
    await flush();
    expect(input().value).toBe("hand-model");
    expect(options().map((o) => o.text)).toEqual(["使用“hand-model”"]);
  });

  it("C651-4 strict: 部分匹配只是搜索不改值，无匹配提交、退格回部分匹配恢复原值，自定义项/清空才明确提交", async () => {
    await renderCombo({
      initial: "claude-opus-4-6",
      options: ["claude-opus-4-6", "gpt-6-sol", "gpt-6-pro"],
      commitPolicy: "strict",
    });
    await clickEl(input());

    // 1. 部分匹配：仍是搜索，值未改（输入框显示搜索文本，但从未回传 gpt-6）
    await page.type(input(), "gpt-6");
    await flush();
    expect(input().value).toBe("gpt-6");
    expect(changes).not.toContain("gpt-6");
    expect(options().map((o) => o.value)).toEqual(["gpt-6-sol", "gpt-6-pro", "gpt-6"]);

    // 2. 失焦：显示恢复为打开时的原值，不触发改值
    // （happy-dom 未聚焦元素 blur() 为空操作，真实打字必先聚焦，故先 focus 再 blur）
    await act(async () => {
      input().focus();
      input().blur();
    });
    await flush();
    expect(input().value).toBe("claude-opus-4-6");
    expect(changes).not.toContain("gpt-6");

    // 3. 部分匹配不提交 → 无匹配(gpt-6x)立即提交 → 退格回部分匹配必须立刻恢复原值
    await page.type(input(), "gpt-6");
    await flush();
    expect(changes).not.toContain("gpt-6");
    await page.type(input(), "gpt-6x");
    await flush();
    expect(changes).toContain("gpt-6x");
    expect(input().value).toBe("gpt-6x");
    await page.type(input(), "gpt-6");
    await flush();
    expect(input().value).toBe("gpt-6");
    expect(changes[changes.length - 1]).toBe("claude-opus-4-6");

    // 4. 点击末尾「使用“gpt-6”」明确提交
    const custom = options().find((o) => o.value === "gpt-6")!;
    expect(custom).not.toBeUndefined();
    expect(custom.text).toBe("使用“gpt-6”");
    await clickEl(custom.el);
    expect(input().value).toBe("gpt-6");
    expect(changes[changes.length - 1]).toBe("gpt-6");

    // 删为空串只是搜索全部（列表有项时保持当前值），失焦恢复当前值
    await page.type(input(), "");
    await flush();
    expect(options().map((o) => o.value)).toEqual(["claude-opus-4-6", "gpt-6-sol", "gpt-6-pro"]);
    expect(changes[changes.length - 1]).toBe("gpt-6");
    await act(async () => {
      input().focus();
      input().blur();
    });
    await flush();
    expect(input().value).toBe("gpt-6");

    // 5. 点击 × 清空仍是明确改动，立即回传空串
    await clickEl(page.container.querySelector<HTMLButtonElement>(".ch-model-combobox-clear")!);
    expect(input().value).toBe("");
    expect(changes[changes.length - 1]).toBe("");

    // 与候选完全相同的输入立即提交（如输入完整模型名）
    await page.type(input(), "gpt-6-sol");
    await flush();
    expect(changes[changes.length - 1]).toBe("gpt-6-sol");
    await act(async () => {
      input().focus();
      input().blur();
    });
    await flush();
    expect(input().value).toBe("gpt-6-sol");
  });

  it("C651-4 live: 打字即提交、部分匹配也提交、失焦不回退（新建会话弹窗模式）", async () => {
    await renderCombo({
      initial: "",
      options: ["gpt-6-sol", "gpt-6-pro"],
      commitPolicy: "live",
    });
    await page.type(input(), "gpt-6");
    await flush();
    expect(changes).toContain("gpt-6");
    await act(async () => {
      input().focus();
      input().blur();
    });
    await flush();
    expect(input().value).toBe("gpt-6");
    expect(changes[changes.length - 1]).toBe("gpt-6");
  });
});
