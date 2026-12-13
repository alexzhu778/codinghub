import { afterEach, beforeEach, describe, expect, it } from "bun:test";
import { readFileSync } from "node:fs";
import { join } from "node:path";
import { act, createElement } from "react";

import { openPage, type Page } from "../../../lib/page.fixture.ts";
import { ActionButton } from "./ActionButton.tsx";
import { AccountRow } from "./AccountRow.tsx";
import { ExpandableAgentRow, agentMarkId } from "./ExpandableAgentRow.tsx";
import { SettingsSection } from "./SettingsSection.tsx";
import { VendorBadge, vendorAbbreviation } from "./VendorBadge.tsx";

describe("settings/ui 通用排版组件", () => {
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

  const click = async (el: Element) => {
    await act(async () => {
      (el as HTMLElement).click();
    });
    await flush();
  };

  it("SettingsSection：标题/图标/说明/右侧 actions + 卡片内部最后一行 footer", async () => {
    await page.render(
      createElement(
        SettingsSection,
        {
          title: "API 池账户",
          icon: createElement(VendorBadge, { vendorId: "glm", label: "智谱 GLM" }),
          description: "每个账户单独保存密钥，生效中的账户会高亮。",
          actions: createElement(ActionButton, { variant: "primary" }, "拉取模型"),
          footer: createElement(ActionButton, null, "添加副本账户"),
          sectionId: "api-pool",
          dataSection: "api-pool",
          dataAgent: "claude",
        },
        createElement(AccountRow, { title: "主账户", subtitle: "a@example.com" }),
      ),
    );
    await flush();

    const section = page.container.querySelector<HTMLElement>('[data-ui-section="api-pool"]')!;
    expect(section).not.toBeNull();
    expect(section.dataset.section).toBe("api-pool");
    expect(section.dataset.uiAgent).toBe("claude");

    const card = section.querySelector(".ch-ui-section-card")!;
    expect(card).not.toBeNull();
    expect(card.textContent).toContain("API 池账户");
    expect(card.querySelector(".ch-ui-section-icon .ch-ui-vendor-badge")?.getAttribute("data-vendor-badge")).toBe("glm");
    expect(card.querySelector(".ch-ui-section-description")?.textContent).toContain("生效中的账户会高亮");
    expect(card.querySelector(".ch-ui-section-actions .ch-ui-action-btn.is-primary")?.textContent).toBe("拉取模型");

    // footer 必须在卡片容器内部、且是最后一行，绝不浮在外面。
    const footer = card.querySelector(".ch-ui-section-footer")!;
    expect(footer).not.toBeNull();
    expect(footer.textContent).toContain("添加副本账户");
    expect(card.contains(footer)).toBe(true);
    expect(card.lastElementChild).toBe(footer);
    expect(page.container.querySelector("[style]")).toBeNull();
  });

  it("SettingsSection：disabled 置灰并展示明确 disabledReason", async () => {
    await page.render(
      createElement(
        SettingsSection,
        {
          title: "Command Code",
          disabled: true,
          disabledReason: "该供应商不支持此 Agent，暂不可配置。",
        },
        createElement("div", null, "内容"),
      ),
    );
    await flush();
    const section = page.container.querySelector(".ch-ui-section")!;
    expect(section.classList.contains("is-disabled")).toBe(true);
    expect(section.querySelector(".ch-ui-section-card.is-disabled")).not.toBeNull();
    const reason = section.querySelector(".ch-ui-section-disabled-reason")!;
    expect(reason).not.toBeNull();
    expect(reason.textContent).toContain("暂不可配置");
  });

  it("AccountRow：leading logo、title+subtitle(title 悬停看全)、多 tone badges、右侧 actions 统一按钮类", async () => {
    const subtitle = "https://api.example.com/v1/very/long/path/to/endpoint";
    await page.render(
      createElement(AccountRow, {
        leading: createElement(VendorBadge, { vendorId: "deepseek" }),
        title: "DeepSeek 主账户",
        subtitle,
        badges: [
          { label: "生效中", tone: "success" },
          { label: "需复核", tone: "warning", dataAttr: { "data-badge-kind": "review" } },
          { label: "已过期", tone: "danger" },
          { label: "主推", tone: "accent" },
          { label: "普通", tone: "neutral" },
        ],
        extraMeta: "警告：该账户密钥将于 3 天后过期。",
        active: true,
        actions: [
          createElement(ActionButton, { key: "edit" }, "编辑"),
          createElement(ActionButton, { key: "activate", variant: "primary" }, "设为生效"),
          createElement(ActionButton, { key: "delete", variant: "danger" }, "删除"),
        ],
      }),
    );
    await flush();

    const row = page.container.querySelector(".ch-ui-account-row")!;
    expect(row.classList.contains("is-active")).toBe(true);
    expect(row.querySelector(".ch-ui-account-leading .ch-ui-vendor-badge")?.getAttribute("data-vendor-badge")).toBe("deepseek");
    expect(row.querySelector(".ch-ui-account-title")?.textContent).toBe("DeepSeek 主账户");

    const subtitleEl = row.querySelector(".ch-ui-account-subtitle")!;
    expect(subtitleEl.textContent).toBe(subtitle);
    expect(subtitleEl.getAttribute("title")).toBe(subtitle);

    const badgeEls = [...row.querySelectorAll(".ch-ui-account-badge")];
    expect(badgeEls.map((el) => el.textContent)).toEqual(["生效中", "需复核", "已过期", "主推", "普通"]);
    expect(badgeEls.map((el) => el.getAttribute("data-tone"))).toEqual(["success", "warning", "danger", "accent", "neutral"]);
    expect(badgeEls[1]!.getAttribute("data-badge-kind")).toBe("review");
    expect(row.querySelector(".ch-ui-account-extra-meta")?.textContent).toContain("将于 3 天后过期");

    const actions = row.querySelector(".ch-ui-account-actions")!;
    const buttons = [...actions.querySelectorAll("button.ch-ui-action-btn")];
    expect(buttons).toHaveLength(3);
    expect(buttons[0]!.classList.contains("is-primary")).toBe(false);
    expect(buttons[0]!.classList.contains("is-danger")).toBe(false);
    expect(buttons[1]!.classList.contains("is-primary")).toBe(true);
    expect(buttons[2]!.classList.contains("is-danger")).toBe(true);
    // 危险操作放最右；默认 type=button。
    expect(buttons[2]!.textContent).toBe("删除");
    for (const button of buttons) expect(button.getAttribute("type")).toBe("button");
  });

  it("ExpandableAgentRow：默认收起 → 点击展开 → localStorage 持久化 → 重挂载恢复（含收起态）", async () => {
    const storageKey = "ch-ui-test-claude-expanded";
    const tree = () =>
      createElement(
        ExpandableAgentRow,
        {
          agentId: "claude",
          name: "Claude Code",
          summary: "鉴权 2 · API 1 · 生效：宿主原生",
          storageKey,
        },
        createElement("div", null, "展开后的内部分区内容"),
      );

    await page.render(tree());
    await flush();
    let toggle = page.container.querySelector<HTMLButtonElement>('[data-expand-toggle="claude"]')!;
    expect(toggle.getAttribute("aria-expanded")).toBe("false");
    expect(page.container.textContent).not.toContain("展开后的内部分区内容");
    expect(toggle.querySelector(".ch-ui-expandable-chevron")).not.toBeNull();
    expect(toggle.textContent).toContain("鉴权 2 · API 1");

    await click(toggle);
    expect(page.container.querySelector('[data-expand-toggle="claude"]')!.getAttribute("aria-expanded")).toBe("true");
    expect(page.container.textContent).toContain("展开后的内部分区内容");
    expect(page.window.localStorage.getItem(storageKey)).toBe("1");

    // 卸载并重新挂载：应从 localStorage 恢复为展开。
    await page.render(createElement("div", null, "placeholder"));
    await flush();
    await page.render(tree());
    await flush();
    toggle = page.container.querySelector<HTMLButtonElement>('[data-expand-toggle="claude"]')!;
    expect(toggle.getAttribute("aria-expanded")).toBe("true");
    expect(page.container.textContent).toContain("展开后的内部分区内容");

    // 收起后写入 "0"，再次重挂载应为收起。
    await click(toggle);
    expect(page.window.localStorage.getItem(storageKey)).toBe("0");
    await page.render(createElement("div", null, "placeholder"));
    await flush();
    await page.render(tree());
    await flush();
    expect(page.container.querySelector('[data-expand-toggle="claude"]')!.getAttribute("aria-expanded")).toBe("false");
    expect(page.container.textContent).not.toContain("展开后的内部分区内容");
  });

  it("ExpandableAgentRow：antigravity 映射 agy、command 映射 cmd、disabled 不可展开、受控模式回调", async () => {
    expect(agentMarkId("antigravity")).toBe("agy");
    expect(agentMarkId("command")).toBe("cmd");
    expect(agentMarkId("claude")).toBe("claude");

    await page.render(
      createElement(
        ExpandableAgentRow,
        { agentId: "antigravity", name: "Antigravity" },
        createElement("div", null, "agy 内部内容"),
      ),
    );
    await flush();
    expect(page.container.querySelector(".agent-mark.agy")).not.toBeNull();

    // disabled：无 chevron、button disabled、点击不展开、不渲染 children。
    await page.render(
      createElement(
        ExpandableAgentRow,
        { agentId: "command", name: "Command Code", disabled: true },
        createElement("div", null, "不应出现的内部内容"),
      ),
    );
    await flush();
    const disabledToggle = page.container.querySelector<HTMLButtonElement>('[data-expand-toggle="command"]')!;
    expect(disabledToggle).not.toBeNull();
    expect(disabledToggle.disabled).toBe(true);
    expect(disabledToggle.getAttribute("aria-expanded")).toBe("false");
    expect(disabledToggle.querySelector(".ch-ui-expandable-chevron")).toBeNull();
    await click(disabledToggle);
    expect(page.container.querySelector('[data-expand-toggle="command"]')!.getAttribute("aria-expanded")).toBe("false");
    expect(page.container.textContent).not.toContain("不应出现的内部内容");

    // 受控模式：expanded=true 时点击只回调 false，视觉仍展开（由父级决定）。
    const changes: boolean[] = [];
    await page.render(
      createElement(
        ExpandableAgentRow,
        { agentId: "kimi", name: "Kimi", expanded: true, onExpandedChange: (next: boolean) => changes.push(next) },
        createElement("div", null, "受控展开内容"),
      ),
    );
    await flush();
    expect(page.container.textContent).toContain("受控展开内容");
    await click(page.container.querySelector('[data-expand-toggle="kimi"]')!);
    expect(changes).toEqual([false]);
    expect(page.container.querySelector('[data-expand-toggle="kimi"]')!.getAttribute("aria-expanded")).toBe("true");
  });

  it("VendorBadge：有现成图标复用 AgentMark，无图标渲染两字母缩写", async () => {
    await page.render(
      createElement("div", null, [
        createElement(VendorBadge, { key: "kimi", vendorId: "kimi" }),
        createElement(VendorBadge, { key: "opencode", vendorId: "opencode", size: "sm" }),
        createElement(VendorBadge, { key: "antigravity", vendorId: "antigravity" }),
        createElement(VendorBadge, { key: "glm", vendorId: "glm" }),
        createElement(VendorBadge, { key: "deepseek", vendorId: "deepseek" }),
        createElement(VendorBadge, { key: "volcengine", vendorId: "volcengine" }),
        createElement(VendorBadge, { key: "custom", vendorId: "custom" }),
        createElement(VendorBadge, { key: "unknown", vendorId: "acme" }),
      ]),
    );
    await flush();

    const badge = (id: string) =>
      page.container.querySelector<HTMLElement>(`.ch-ui-vendor-badge[data-vendor-badge="${id}"]`)!;
    // 有图标：复用 AgentMark，内部含 .agent-mark。
    expect(badge("kimi").querySelector(".agent-mark")).not.toBeNull();
    expect(badge("kimi").dataset.size).toBe("md");
    expect(badge("opencode").querySelector(".agent-mark")).not.toBeNull();
    expect(badge("opencode").dataset.size).toBe("sm");
    expect(badge("antigravity").querySelector(".agent-mark.agy")).not.toBeNull();
    expect(badge("kimi").getAttribute("aria-label")).toBe("kimi");
    // 无图标：两字母缩写且无 AgentMark。
    expect(badge("glm").textContent).toBe("ZP");
    expect(badge("glm").querySelector(".agent-mark")).toBeNull();
    expect(badge("deepseek").textContent).toBe("DS");
    expect(badge("volcengine").textContent).toBe("VE");
    expect(badge("custom").textContent).toBe("CU");
    expect(badge("acme").textContent).toBe("AC");
  });

  it("vendorAbbreviation：中文名称只取 1 字、英文名称取 2 字母（含 trim 与徽章渲染）", async () => {
    expect(vendorAbbreviation("user-vendor-1", "内部测试中转")).toBe("内");
    expect(vendorAbbreviation("myrelay", "MyRelay")).toBe("MY");
    // trim 后再判断首字：前导空白不影响中文单字 / 英文双字母判定
    expect(vendorAbbreviation("user-vendor-2", "  内部测试中转")).toBe("内");
    expect(vendorAbbreviation("user-vendor-3", "  MyRelay")).toBe("MY");
    // 无 label 时以 vendorId 为源
    expect(vendorAbbreviation("内部测试中转")).toBe("内");
    expect(vendorAbbreviation("myrelay-x")).toBe("MY");

    await page.render(
      createElement("div", null, [
        createElement(VendorBadge, { key: "zh", vendorId: "user-vendor-1", label: "内部测试中转", size: "sm" }),
        createElement(VendorBadge, { key: "zh-md", vendorId: "user-vendor-1", label: "内部测试中转", size: "md" }),
        createElement(VendorBadge, { key: "en", vendorId: "myrelay", label: "MyRelay", size: "sm" }),
        createElement(VendorBadge, { key: "en-md", vendorId: "myrelay", label: "MyRelay", size: "md" }),
      ]),
    );
    await flush();
    const badges = [...page.container.querySelectorAll(".ch-ui-vendor-badge")];
    expect(badges.map((el) => el.textContent)).toEqual(["内", "内", "MY", "MY"]);
    expect(badges.map((el) => el.getAttribute("data-size"))).toEqual(["sm", "md", "sm", "md"]);
  });

  it("源码静态断言：组件零内联 style、ui.css 零硬编码颜色", () => {
    const componentFiles = ["ActionButton.tsx", "VendorBadge.tsx", "SettingsSection.tsx", "AccountRow.tsx", "ExpandableAgentRow.tsx", "index.ts"];
    for (const file of componentFiles) {
      const source = readFileSync(join(import.meta.dir, file), "utf8");
      expect(source, `${file} 不得内联 style`).not.toMatch(/\bstyle\s*=\s*\{/);
      expect(source, `${file} 不得内联 style 属性`).not.toMatch(/\bstyle\s*=/);
    }
    const css = readFileSync(join(import.meta.dir, "ui.css"), "utf8");
    expect(css).not.toMatch(/#[0-9a-fA-F]{3,8}\b/);
    expect(css).not.toMatch(/\brgba?\s*\(/);
    // 关键样式锚点在位：窄屏折行 + 嵌套层级 + chevron 旋转。
    expect(css).toContain("@media (max-width: 560px)");
    expect(css).toContain(".ch-ui-section-card.is-nested");
    expect(css).toContain(".ch-ui-expandable-chevron.is-expanded");
    expect(css).toContain(".ch-ui-vendor-badge[data-size=");
  });
});
