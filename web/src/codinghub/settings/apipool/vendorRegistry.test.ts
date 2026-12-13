import { describe, expect, it } from "bun:test";
import { readFileSync } from "node:fs";
import { resolve } from "node:path";
import { fileURLToPath } from "node:url";

import { VENDOR_PRESETS, type VendorGroupBinding, type VendorProtocolGroup } from "./vendorRegistry.ts";

/**
 * C563 #1 硬门：本文件直接读取封箱原文
 * `agent-panel/web/src/constants/vendorRegistry.ts` 全文，逐行按原文缩进结构
 * 解析出「供应商 → variant → claude/codex/pi/generic 绑定」的
 * baseUrl / claudeAuthMode / codexWireApi / providerId / piNativeBuiltin 字段，
 * 再与本目录复制版 `VENDOR_PRESETS` 逐项深比较。任何漂移（增删供应商、
 * 变体改名、任一端点地址或鉴权/wire/providerId 改动）即 fail。
 *
 * 例外（C676 / C682 / I-331，封箱原文一字不动）：复制版与封箱原文允许且仅允许
 * 6 处 pi 已知差异——6 个 Pi 自带供应商变体（glm/coding-cn、glm/coding-global、
 * kimi/coding-cn、kimi/coding-global、deepseek/official、opencode/go）的
 * pi.baseUrl 置空（使用 Pi 自带地址，piNativeBuiltin 仍为 true；C682 确定 Pi 接
 * Kimi 不分国内外）。测试先逐字锁定这 6 处两端实际值，再把复制版对应字段归一化回
 * 封箱旧值后做严格深比较，其余字段不得漂移。
 * 与 config/vendors/*.toml 的对照同理：TOML 侧这 6 处允许同步前旧值或同步后新值
 * （opencode/go pi 另含 C674 旧 /v1 值），归一化后仍与封箱原文严格深比较。
 */

const GROUP_KEYS: readonly VendorProtocolGroup[] = ["claude", "codex", "pi", "generic"];
const BOUND_FIELDS = [
  "baseUrl",
  "claudeAuthMode",
  "codexWireApi",
  "providerId",
  "piNativeBuiltin",
] as const;
type BoundField = (typeof BOUND_FIELDS)[number];
type BoundSnapshot = Partial<Record<BoundField, string>>;

interface VariantSnapshot {
  id: string;
  groups: Partial<Record<VendorProtocolGroup, BoundSnapshot>>;
}

interface VendorSnapshot {
  id: string;
  variants: VariantSnapshot[];
}

const ORIGINAL_URL = new URL("../../../../../agent-panel/web/src/constants/vendorRegistry.ts", import.meta.url);

function parseOriginalRegistry(text: string): VendorSnapshot[] {
  const vendors: VendorSnapshot[] = [];
  let vendor: VendorSnapshot | null = null;
  let variant: VariantSnapshot | null = null;
  let group: VendorProtocolGroup | null = null;
  let groupSnapshot: BoundSnapshot | null = null;
  // 仅 `variants: [` 之后、下一供应商之前的 8 空格 id 才是变体 id
  //（供应商 models 内联对象同样是 8 空格 id，必须排除）。
  let inVariants = false;

  const flushGroup = () => {
    if (variant && group && groupSnapshot) variant.groups[group] = groupSnapshot;
    group = null;
    groupSnapshot = null;
  };

  for (const line of text.split("\n")) {
    // 供应商级 id：4 空格缩进 `    id: 'glm',`
    const vendorMatch = /^ {4}id: '([^']+)',$/.exec(line);
    if (vendorMatch) {
      flushGroup();
      vendor = { id: vendorMatch[1]!, variants: [] };
      vendors.push(vendor);
      variant = null;
      inVariants = false;
      continue;
    }
    if (/^ {4}variants: \[$/.test(line)) {
      inVariants = true;
      continue;
    }
    // 变体级 id：8 空格缩进 `        id: 'coding-cn',`
    const variantMatch = inVariants ? /^ {8}id: '([^']+)',$/.exec(line) : null;
    if (variantMatch && vendor) {
      flushGroup();
      variant = { id: variantMatch[1]!, groups: {} };
      vendor.variants.push(variant);
      continue;
    }
    // 协议分组：8 空格缩进 `        claude: {`
    const groupMatch = /^ {8}(claude|codex|pi|generic): \{$/.exec(line);
    if (groupMatch && variant) {
      flushGroup();
      group = groupMatch[1] as VendorProtocolGroup;
      groupSnapshot = {};
      continue;
    }
    // 绑定字段：10 空格缩进 `          baseUrl: '...',`
    const fieldMatch = /^ {10}(baseUrl|claudeAuthMode|codexWireApi|providerId): '([^']*)',$/.exec(line);
    if (fieldMatch && groupSnapshot) {
      groupSnapshot[fieldMatch[1] as BoundField] = fieldMatch[2]!;
    }
    // 布尔绑定字段：10 空格缩进 `          piNativeBuiltin: true,`
    const boolFieldMatch = /^ {10}piNativeBuiltin: (true|false),$/.exec(line);
    if (boolFieldMatch && groupSnapshot) {
      groupSnapshot.piNativeBuiltin = boolFieldMatch[1]!;
    }
  }
  flushGroup();
  return vendors;
}

function snapshotOfPresets(): VendorSnapshot[] {
  return VENDOR_PRESETS.map((preset) => ({
    id: preset.id,
    variants: preset.variants.map((entry) => {
      const groups: VariantSnapshot["groups"] = {};
      for (const key of GROUP_KEYS) {
        const binding: VendorGroupBinding | undefined = entry[key];
        if (!binding) continue;
        const snapshot: BoundSnapshot = {};
        for (const field of BOUND_FIELDS) {
          if (field === "piNativeBuiltin") {
            if (typeof binding.piNativeBuiltin === "boolean") {
              snapshot[field] = String(binding.piNativeBuiltin);
            }
            continue;
          }
          const value = binding[field];
          if (typeof value === "string") snapshot[field] = value;
        }
        groups[key] = snapshot;
      }
      return { id: entry.id, groups };
    }),
  }));
}

/**
 * C676 / C677 / I-331 允许差异之五：Pi 自带供应商 pi.baseUrl 置空（封箱旧值逐字锁定）。
 * opencode/go 封箱旧值为无 /v1 的 https://opencode.ai/zen/go（C674 前值），复制版现为 ""。
 */
const PI_BUILTIN_EMPTY_DIFFS = [
  { vendorId: "glm", variantId: "coding-cn", sealedBaseUrl: "https://open.bigmodel.cn/api/coding/paas/v4" },
  { vendorId: "glm", variantId: "coding-global", sealedBaseUrl: "https://api.z.ai/api/coding/paas/v4" },
  { vendorId: "kimi", variantId: "coding-cn", sealedBaseUrl: "https://api.kimi.com/coding/v1" },
  { vendorId: "kimi", variantId: "coding-global", sealedBaseUrl: "https://api.kimi.ai/coding/v1" },
  { vendorId: "deepseek", variantId: "official", sealedBaseUrl: "https://api.deepseek.com" },
  { vendorId: "opencode", variantId: "go", sealedBaseUrl: "https://opencode.ai/zen/go" },
] as const;

function groupSnapshotOf(
  list: readonly VendorSnapshot[],
  vendorId: string,
  variantId: string,
  groupKey: VendorProtocolGroup,
): BoundSnapshot | undefined {
  return list
    .find((v) => v.id === vendorId)
    ?.variants.find((variant) => variant.id === variantId)?.groups[groupKey];
}

describe("vendorRegistry copy matches sealed original (C563 #1)", () => {
  const originalText = readFileSync(fileURLToPath(ORIGINAL_URL), "utf8");
  const original = parseOriginalRegistry(originalText);

  it("reads the sealed original file directly", () => {
    expect(originalText).toContain("export const VENDOR_PRESETS");
    expect(ORIGINAL_URL.pathname.endsWith("agent-panel/web/src/constants/vendorRegistry.ts")).toBe(true);
  });

  it("contains exactly the 6 vendors in order", () => {
    expect(original.map((v) => v.id)).toEqual(["glm", "kimi", "deepseek", "opencode", "volcengine", "custom"]);
    expect(VENDOR_PRESETS.map((v) => v.id)).toEqual(["glm", "kimi", "deepseek", "opencode", "volcengine", "custom"]);
  });

  it("matches every variant id, group baseUrl/claudeAuthMode/codexWireApi/providerId/piNativeBuiltin against the original text (allowing the six C676/C677/I-331 pi differences)", () => {
    const copy = snapshotOfPresets();
    // C676 / C677 / I-331：封箱原文一字不动，复制版允许 6 处 pi 已知差异，先逐字确认
    // 两端实际值，再把复制版对应字段归一化回封箱旧值后做严格深比较（其余字段不得漂移）。
    // 其一：5 个自带 pi 变体去掉 baseUrl（""）、piNativeBuiltin 仍为 true（使用 Pi 自带地址）。
    for (const diff of PI_BUILTIN_EMPTY_DIFFS) {
      const originalPi = groupSnapshotOf(original, diff.vendorId, diff.variantId, "pi");
      const copyPi = groupSnapshotOf(copy, diff.vendorId, diff.variantId, "pi");
      if (!originalPi || !copyPi) {
        throw new Error(`${diff.vendorId}/${diff.variantId}/pi missing in vendorRegistry snapshot`);
      }
      expect(originalPi.baseUrl).toBe(diff.sealedBaseUrl);
      expect(copyPi.baseUrl).toBe("");
      expect(originalPi.piNativeBuiltin).toBe("true");
      expect(copyPi.piNativeBuiltin).toBe("true");
      copyPi.baseUrl = diff.sealedBaseUrl;
    }
    expect(copy).toEqual(original);

    // 变体清单逐供应商锁定（解析结果与复制版一致之外的显式锚点）
    const variantIds = (list: VendorSnapshot[], vendorId: string): string[] =>
      list.find((v) => v.id === vendorId)?.variants.map((variant) => variant.id) ?? [];
    for (const vendorId of ["glm", "kimi", "deepseek", "opencode", "volcengine", "custom"]) {
      expect(variantIds(copy, vendorId)).toEqual(variantIds(original, vendorId));
      expect(variantIds(copy, vendorId).length).toBeGreaterThan(0);
    }
    expect(variantIds(copy, "glm")).toEqual(["coding-cn", "coding-global", "paas-cn", "paas-global"]);
    expect(variantIds(copy, "kimi")).toEqual(["coding-cn", "coding-global"]);
    expect(variantIds(copy, "volcengine")).toEqual(["agent-plan", "coding-plan", "payg"]);
    expect(variantIds(copy, "custom")).toEqual(["manual"]);
  });

  it("pins representative endpoints of every protocol group", () => {
    const copy = snapshotOfPresets();
    const groupOf = (vendorId: string, variantId: string, groupKey: VendorProtocolGroup): BoundSnapshot =>
      copy
        .find((v) => v.id === vendorId)
        ?.variants.find((variant) => variant.id === variantId)?.groups[groupKey] ?? {};

    // OpenCode Go：claude 强制 api_key，codex providerId=opencode-go
    expect(groupOf("opencode", "go", "claude")).toEqual({
      baseUrl: "https://opencode.ai/zen/go",
      claudeAuthMode: "api_key",
    });
    expect(groupOf("opencode", "go", "codex")).toEqual({
      baseUrl: "https://opencode.ai/zen/go/v1",
      codexWireApi: "responses",
      providerId: "opencode-go",
    });
    // C676 / I-331：opencode/go pi 使用 Pi 自带地址，baseUrl 为空、piNativeBuiltin 为真。
    expect(groupOf("opencode", "go", "pi").baseUrl).toBe("");
    expect(groupOf("opencode", "go", "pi").piNativeBuiltin).toBe("true");
    expect(groupOf("opencode", "go", "pi").providerId).toBe("opencode-go");
    expect(groupOf("opencode", "go", "generic").baseUrl).toBe("https://opencode.ai/zen/go/v1");

    // 智谱 GLM 国内 Coding Plan 四组端点
    expect(groupOf("glm", "coding-cn", "claude").baseUrl).toBe("https://open.bigmodel.cn/api/anthropic");
    expect(groupOf("glm", "coding-cn", "claude").claudeAuthMode).toBe("auth_token");
    expect(groupOf("glm", "coding-cn", "codex").providerId).toBe("glm");
    expect(groupOf("glm", "coding-cn", "pi").providerId).toBe("zai-coding-cn");
    expect(groupOf("glm", "coding-cn", "pi").baseUrl).toBe("");
    expect(groupOf("glm", "coding-cn", "pi").piNativeBuiltin).toBe("true");
    // C682：kimi/coding-global 与 coding-cn 一致，pi.baseUrl 为空、piNativeBuiltin 为 true。
    expect(groupOf("kimi", "coding-global", "pi").baseUrl).toBe("");
    expect(groupOf("kimi", "coding-global", "pi").piNativeBuiltin).toBe("true");
    expect(groupOf("glm", "coding-cn", "generic").baseUrl).toBe("https://open.bigmodel.cn/api/coding/paas/v4");

    // Kimi / DeepSeek / 火山关键端点
    expect(groupOf("kimi", "coding-global", "claude").baseUrl).toBe("https://api.kimi.ai/coding/");
    expect(groupOf("deepseek", "official", "claude").baseUrl).toBe("https://api.deepseek.com/anthropic");
    expect(groupOf("deepseek", "official", "generic").baseUrl).toBe("https://api.deepseek.com/v1");
    expect(groupOf("volcengine", "payg", "claude").baseUrl).toBe("https://ark.cn-beijing.volces.com/api/compatible");
    expect(groupOf("volcengine", "agent-plan", "codex").providerId).toBe("volcengine");

    // 自定义：空 baseUrl 手填模板
    expect(groupOf("custom", "manual", "claude")).toEqual({ baseUrl: "", claudeAuthMode: "auth_token" });
    expect(groupOf("custom", "manual", "codex")).toEqual({
      baseUrl: "",
      codexWireApi: "responses",
      providerId: "custom",
    });
  });

  it("pins pi openai-completions endpoints for retained-address variants and empty Pi-builtin variants (C676 / C677 / I-331)", () => {
    expect(VENDOR_PRESETS.map((v) => v.id)).toEqual([
      "glm",
      "kimi",
      "deepseek",
      "opencode",
      "volcengine",
      "custom",
    ]);
    const piBindingOf = (vendorId: string, variantId: string) =>
      VENDOR_PRESETS.find((p) => p.id === vendorId)?.variants.find((v) => v.id === variantId)?.pi;

    // C676 / C682 / I-331：6 个自带 pi 变体 baseUrl 为空（"" / undefined）且 piNativeBuiltin === true，
    // 使用 Pi 自带地址，不再拼接 openai-completions 端点。
    let builtinEmptyChecked = 0;
    for (const diff of PI_BUILTIN_EMPTY_DIFFS) {
      const pi = piBindingOf(diff.vendorId, diff.variantId);
      expect(pi).toBeDefined();
      expect(pi?.baseUrl ?? "").toBe("");
      expect(pi?.piNativeBuiltin).toBe(true);
      builtinEmptyChecked += 1;
    }
    expect(builtinEmptyChecked).toBe(6);

    // 保留地址变体（glm 按量 2 个、volcengine 3 个）拼 /chat/completions 合法；
    // 其余非 custom 变体的 pi 空地址只能是上面 6 个自带变体。
    let checked = 0;
    for (const preset of VENDOR_PRESETS) {
      for (const variant of preset.variants) {
        if (preset.id === "custom") {
          expect(variant.pi?.baseUrl ?? "").toBe("");
          continue;
        }
        const rawBaseUrl = variant.pi?.baseUrl ?? "";
        const baseUrl = rawBaseUrl.replace(/\/+$/, "");
        if (!baseUrl) {
          expect(variant.pi?.piNativeBuiltin).toBe(true);
          continue;
        }
        const endpoint = `${baseUrl}/chat/completions`;
        checked += 1;
        switch (preset.id) {
          case "glm":
            // 仅按量 PaaS 保留 pi 地址（coding-cn / coding-global 已改 Pi 自带）。
            expect(endpoint.endsWith("/api/paas/v4/chat/completions")).toBe(true);
            break;
          case "volcengine":
            expect(
              endpoint.endsWith("/api/plan/v3/chat/completions") ||
                endpoint.endsWith("/api/coding/v3/chat/completions") ||
                endpoint.endsWith("/api/v3/chat/completions"),
            ).toBe(true);
            break;
          case "kimi":
          case "deepseek":
          case "opencode":
            throw new Error(`${preset.id}/${variant.id} pi should use the Pi built-in endpoint (empty baseUrl)`);
          default:
            throw new Error(`unexpected builtin vendor ${preset.id}`);
        }
      }
    }
    // glm 按量 2 + volcengine 3，保留地址的 pi 共 5 个。
    expect(checked).toBe(5);
  });

  it("matches repo/config/vendors/*.toml field-by-field against sealed vendorRegistry.ts (C568 #3)", () => {
    const vendorsDir = resolve(import.meta.dir, "../../../../../config/vendors");
    const expectedIds = ["glm", "kimi", "deepseek", "opencode", "volcengine", "custom"];

    const tomlSnapshots = expectedIds.map((vid) => {
      const raw = readFileSync(resolve(vendorsDir, `${vid}.toml`), "utf8");
      const parsed = Bun.TOML.parse(raw) as {
        id: string;
        variants?: Array<{
          id: string;
          claude?: Record<string, unknown>;
          codex?: Record<string, unknown>;
          pi?: Record<string, unknown>;
          generic?: Record<string, unknown>;
        }>;
      };
      expect(parsed.id).toBe(vid);
      const variants = (parsed.variants ?? []).map((variant) => {
        const groups: Partial<Record<VendorProtocolGroup, BoundSnapshot>> = {};
        for (const groupKey of ["claude", "codex", "pi", "generic"] as const) {
          const g = variant[groupKey];
          if (!g) continue;
          const snap: BoundSnapshot = {};
          if (typeof g.base_url === "string") snap.baseUrl = g.base_url;
          if (typeof g.claude_auth_mode === "string") snap.claudeAuthMode = g.claude_auth_mode;
          if (typeof g.codex_wire_api === "string") snap.codexWireApi = g.codex_wire_api;
          if (typeof g.provider_id === "string") snap.providerId = g.provider_id;
          if (typeof g.pi_native_builtin === "boolean") snap.piNativeBuiltin = String(g.pi_native_builtin);
          groups[groupKey] = snap;
        }
        return { id: variant.id, groups };
      });
      return { id: parsed.id, variants };
    });

    // C676 / C677 / I-331（承接 C674 / D-066 的 opencode /v1 旧差异口径）：与封箱原文
    // 对照允许且仅允许 6 处 pi 已知差异。TOML 侧这 6 处在后端同步完成前后均为已知值：
    // 5 个自带变体同步前为封箱旧地址（opencode/go 另含 C674 的 /zen/go/v1），同步后为空
    // （"" 或缺省）；kimi/coding-global 同步前 piNativeBuiltin 为 true、同步后为 false，
    // baseUrl 始终保留国际端点。先逐字确认 TOML 侧值落在已知集合内，再归一化回封箱
    // 旧值后做严格深比较，其余字段不得漂移。
    for (const diff of PI_BUILTIN_EMPTY_DIFFS) {
      const originalPi = groupSnapshotOf(original, diff.vendorId, diff.variantId, "pi");
      const tomlPi = groupSnapshotOf(tomlSnapshots, diff.vendorId, diff.variantId, "pi");
      if (!originalPi || !tomlPi) {
        throw new Error(`${diff.vendorId}/${diff.variantId}/pi missing in config/vendors snapshot`);
      }
      expect(originalPi.baseUrl).toBe(diff.sealedBaseUrl);
      const allowedTomlBaseUrls: Array<string | undefined> =
        diff.vendorId === "opencode"
          ? [diff.sealedBaseUrl, "https://opencode.ai/zen/go/v1", "", undefined]
          : [diff.sealedBaseUrl, "", undefined];
      expect(allowedTomlBaseUrls.includes(tomlPi.baseUrl)).toBe(true);
      expect(tomlPi.piNativeBuiltin).toBe("true");
      tomlPi.baseUrl = diff.sealedBaseUrl;
    }
    expect(tomlSnapshots).toEqual(original);
  });
});
