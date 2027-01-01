import { describe, expect, it } from "bun:test";

import { VENDOR_PRESETS, type VendorGroupBinding, type VendorProtocolGroup } from "./vendorRegistry.ts";

/**
 * C563 #1 硬门（本地自检部分）：封箱旧原文
 * `agent-panel/web/src/constants/vendorRegistry.ts` 已随封箱移除，不再读取比对；
 * 这里仅保留不依赖旧原文的本地断言：
 *  - 代表性协议分组的端点/鉴权/providerId 锚点；
 *  - C676/C677/I-331 允许的 6 处 Pi 自带变体 pi.baseUrl 置空与 Pi 端点形态。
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

describe("vendorRegistry local endpoint pins (C563 #1)", () => {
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

    // Command Code：GOAT 及以上，claude (/provider) + codex (/provider/v1)，无 pi
    expect(groupOf("commandcode", "goat", "claude")).toEqual({
      baseUrl: "https://api.commandcode.ai/provider",
      claudeAuthMode: "auth_token",
    });
    expect(groupOf("commandcode", "goat", "codex")).toEqual({
      baseUrl: "https://api.commandcode.ai/provider/v1",
      codexWireApi: "responses",
      providerId: "commandcode",
    });
    expect(groupOf("commandcode", "goat", "pi")).toEqual({});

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
      "commandcode",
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
    // 其余非 custom 变体的 pi 空地址只能是上面 6 个自带变体；commandcode 无 pi 变体。
    let checked = 0;
    for (const preset of VENDOR_PRESETS) {
      for (const variant of preset.variants) {
        if (preset.id === "commandcode") {
          expect(variant.pi).toBeUndefined();
          continue;
        }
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
});
