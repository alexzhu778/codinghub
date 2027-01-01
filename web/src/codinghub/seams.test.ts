import { describe, expect, it } from "bun:test";
import { readFileSync } from "node:fs";
import { join } from "node:path";
import { createElement } from "react";
import { renderToStaticMarkup } from "react-dom/server";
import { BRAND_RENAME_EXCEPTIONS, renameBrandText } from "./brand/rename.ts";
import { HIDE_UPSTREAM } from "./config.ts";
import { lookupCodingHubTranslation } from "./i18n/index.ts";
import { translate } from "../lib/i18n.ts";
import { SettingsProvider } from "../lib/settings.ts";
import { withLanguages } from "../lib/test-helpers.ts";
import { AboutPage } from "../components/SettingsAboutPage.tsx";

const webRoot = join(import.meta.dir, "..", "..");

const SKIPPED_DIRS = new Set(["node_modules", "dist", "dist-shell"]);
const BINARY_SUFFIXES = [".png", ".jpg", ".jpeg", ".gif", ".ico", ".woff", ".woff2", ".ttf", ".otf", ".wasm", ".gz", ".xz", ".deb"];

function seamIdsInCode(): Set<string> {
  const ids = new Set<string>();
  for (const file of new Bun.Glob("**/*").scanSync({ cwd: webRoot })) {
    const parts = file.split("/");
    if (parts.some((part) => SKIPPED_DIRS.has(part))) continue;
    if (file === "UPSTREAM.md") continue;
    if (file.startsWith("src/codinghub/")) continue;
    if (BINARY_SUFFIXES.some((suffix) => file.toLowerCase().endsWith(suffix))) continue;
    let text: string;
    try {
      text = readFileSync(join(webRoot, file), "utf8");
    } catch {
      continue;
    }
    for (const match of text.matchAll(/CODINGHUB-SEAM:\s*(CH-\d{2})/g)) {
      ids.add(match[1]!);
    }
  }
  return ids;
}

function seamIdsInUpstreamDoc(): Set<string> {
  const text = readFileSync(join(webRoot, "UPSTREAM.md"), "utf8");
  const ids = new Set<string>();
  for (const match of text.matchAll(/\|\s*(CH-\d{2})\s*\|/g)) {
    ids.add(match[1]!);
  }
  return ids;
}

export interface RawDialogUsage {
  /** 相对 webRoot 的文件路径（正斜杠）。 */
  file: string;
  /** 1-based 行号。 */
  line: number;
  /** 命中行的修剪后文本。 */
  snippet: string;
}

/**
 * 手写 dialog 白名单（文件级）：共用弹窗外壳本身，以及顶栏用量浮动气泡
 * （无输入框、非遮罩模态框）。其余任何文件出现手写 dialog 属性均视为未换用外壳。
 * 另见下方 PluginChatView 图片灯箱的精确单点例外。
 */
const RAW_DIALOG_ALLOWED_FILES = new Set([
  "src/codinghub/ui/CodingHubModal.tsx",
  "src/codinghub/usage/CodingHubUsageBar.tsx",
]);

/**
 * 唯一允许的手写对话框例外：PluginChatView 的全屏图片灯箱（看图浮层，不是表单弹窗）。
 * 只认该文件中带灯箱标记的同一个 `<div` 开标签；该文件其他位置或任何其他文件
 * 手写 role="dialog" 仍会报红。
 */
const RAW_DIALOG_ALLOWED_LIGHTBOX_FILE = "src/codinghub/sidebar/PluginChatView.tsx";

function isAllowedLightboxDialog(file: string, text: string, matchIndex: number): boolean {
  if (file !== RAW_DIALOG_ALLOWED_LIGHTBOX_FILE) return false;
  const tagStart = text.lastIndexOf("<", matchIndex);
  if (tagStart < 0) return false;
  let braceDepth = 0;
  let quote: string | null = null;
  let tagEnd = -1;
  for (let i = tagStart; i < text.length; i += 1) {
    const ch = text[i]!;
    if (quote !== null) {
      if (ch === quote) quote = null;
      continue;
    }
    if (ch === '"' || ch === "'" || ch === "`") {
      quote = ch;
    } else if (ch === "{") {
      braceDepth += 1;
    } else if (ch === "}") {
      braceDepth = Math.max(0, braceDepth - 1);
    } else if (ch === ">" && braceDepth === 0) {
      tagEnd = i;
      break;
    }
  }
  if (tagEnd < matchIndex) return false;
  const openTag = text.slice(tagStart, tagEnd + 1);
  return (
    /^<div\b/.test(openTag) &&
    (openTag.includes('data-plugin-chat-lightbox="1"') || openTag.includes("ch-pchat-lightbox"))
  );
}

/**
 * 全量扫描手写 dialog 用法（阶段 140 S2 静态检查）：默认扫描整个 src/codinghub，
 * 排除 *.test.tsx，并跳过 RAW_DIALOG_ALLOWED_FILES 白名单与灯箱精确例外。
 * 待其余批次合入后即可直接断言全量为空；本批先断言 settings 子树为空。
 */
export function findRawDialogUsages(scanRoot = "src/codinghub"): RawDialogUsage[] {
  const pattern = /\brole\s*=\s*(?:"dialog"|'dialog'|\{\s*"dialog"\s*\}|\{\s*'dialog'\s*\})/g;
  const usages: RawDialogUsage[] = [];
  for (const file of new Bun.Glob(`${scanRoot}/**/*.tsx`).scanSync({ cwd: webRoot })) {
    if (file.endsWith(".test.tsx")) continue;
    if (RAW_DIALOG_ALLOWED_FILES.has(file)) continue;
    let text: string;
    try {
      text = readFileSync(join(webRoot, file), "utf8");
    } catch {
      continue;
    }
    const lines = text.split("\n");
    for (const match of text.matchAll(pattern)) {
      const index = match.index ?? 0;
      if (isAllowedLightboxDialog(file, text, index)) continue;
      const line = text.slice(0, index).split("\n").length;
      usages.push({ file, line, snippet: lines[line - 1]?.trim() ?? "" });
    }
  }
  return usages.sort((a, b) => a.file.localeCompare(b.file) || a.line - b.line);
}

describe("seams", () => {
  it("code and UPSTREAM.md name exactly the same seam ids", () => {
    expect([...seamIdsInCode()].sort()).toEqual([...seamIdsInUpstreamDoc()].sort());
  });

  it("names every seam from CH-01 through CH-36", () => {
    expect([...seamIdsInCode()].sort()).toEqual(["CH-01", "CH-02", "CH-03", "CH-04", "CH-05", "CH-06", "CH-07", "CH-08", "CH-09", "CH-10", "CH-11", "CH-12", "CH-13", "CH-14", "CH-15", "CH-16", "CH-17", "CH-18", "CH-19", "CH-20", "CH-21", "CH-22", "CH-23", "CH-24", "CH-25", "CH-26", "CH-27", "CH-28", "CH-29", "CH-30", "CH-31", "CH-32", "CH-33", "CH-34", "CH-35", "CH-36"]);
  });
});

describe("brand rename", () => {
  it("replaces user-facing brand text", () => {
    expect(renameBrandText("Ovis")).toBe("CodingHub");
    expect(renameBrandText("Welcome to Ovis")).toBe("Welcome to CodingHub");
    expect(renameBrandText("Ovis relay")).toBe("CodingHub relay");
    expect(renameBrandText("Your Ovis, on any screen.")).toBe("Your CodingHub, on any screen.");
    expect(renameBrandText("Ovis' panes")).toBe("CodingHub' panes");
  });

  it("keeps documented exceptions verbatim", () => {
    expect(BRAND_RENAME_EXCEPTIONS.map((entry) => entry.token)).toContain("ovis-server");
    expect(BRAND_RENAME_EXCEPTIONS.map((entry) => entry.token)).toContain("https://ovis.sh/");
    expect(renameBrandText("Run ovis-server --help")).toBe("Run ovis-server --help");
    expect(renameBrandText("See https://ovis.sh/docs about Ovis")).toBe("See https://ovis.sh/docs about CodingHub");
    expect(renameBrandText("Use the `ovis` command")).toBe("Use the `ovis` command");
    expect(renameBrandText("Edit ~/.config/ovis/config.toml for Ovis")).toBe("Edit ~/.config/ovis/config.toml for CodingHub");
  });

  it("CH-35/CH-36/S230: ovisUpdate hidden — App gates notices and useUpdates, About shows CodingHub version without Ovis or update controls", () => {
    expect(HIDE_UPSTREAM.ovisUpdate).toBe(true);
    const appSource = readFileSync(join(webRoot, "src/App.tsx"), "utf8");
    expect(appSource).toContain("useUpdates(locked === false && !HIDE_UPSTREAM.ovisUpdate)");
    expect(appSource).toContain("!HIDE_UPSTREAM.ovisUpdate && <UpdateNotice");
    expect(appSource).toContain("!HIDE_UPSTREAM.ovisUpdate && <DesktopUpdateNotice");

    const prevAppVersion = (globalThis as Record<string, unknown>).__APP_VERSION__;
    (globalThis as Record<string, unknown>).__APP_VERSION__ = "0.5.16";
    let htmlEn = "";
    let htmlZh = "";
    try {
      htmlEn = withLanguages(["en"], () =>
        renderToStaticMarkup(
          createElement(SettingsProvider, {
            children: createElement(AboutPage),
          }),
        ),
      );
      htmlZh = withLanguages(["zh"], () =>
        renderToStaticMarkup(
          createElement(SettingsProvider, {
            children: createElement(AboutPage),
          }),
        ),
      );
    } finally {
      if (prevAppVersion === undefined) delete (globalThis as Record<string, unknown>).__APP_VERSION__;
      else (globalThis as Record<string, unknown>).__APP_VERSION__ = prevAppVersion;
    }
    expect(htmlEn).toContain("CodingHub 0.5.16");
    expect(htmlEn).not.toContain("Ovis");
    expect(htmlEn).not.toContain("Check for updates");
    expect(htmlEn).not.toContain("Running 0.5.16");
    expect(htmlZh).toContain("CodingHub 版本 0.5.16");
    expect(htmlZh).not.toContain("Ovis");
  });

  it("applies through translate and the CodingHub dictionary lookup", () => {
    expect(translate("en", "Connecting to Ovis\u2026")).toBe("Connecting to CodingHub\u2026");
    expect(translate("en", "Ovis relay")).toBe("CodingHub relay");
    expect(lookupCodingHubTranslation("zh", "no-such-key-for-seams-test")).toBeUndefined();
    expect(lookupCodingHubTranslation("en", "no-such-key-for-seams-test")).toBeUndefined();
  });
});

describe("raw dialog usage（阶段 140 S2 静态检查）", () => {
  it("settings 下全部 tsx（排除测试）无任何手写 dialog，均已换用 CodingHubModal", () => {
    expect(findRawDialogUsages("src/codinghub/settings")).toEqual([]);
  });

  it("全量 src/codinghub/**（排除测试与白名单）无任何手写 role=dialog，全部已换用 CodingHubModal", () => {
    expect(findRawDialogUsages()).toEqual([]);
  });

  it("设置页直放输入框在键盘弹出时有滚动边距（ui.css scroll-margin）", () => {
    const css = readFileSync(join(webRoot, "src/codinghub/settings/ui/ui.css"), "utf8");
    expect(css).toContain(".ch-settings-page input");
    expect(css).toContain(".ch-settings-page select");
    expect(css).toContain(".ch-settings-page textarea");
    expect(css).toContain("scroll-margin-bottom: 96px;");
    expect(css).toContain("scroll-margin-top: 24px;");
  });
});
