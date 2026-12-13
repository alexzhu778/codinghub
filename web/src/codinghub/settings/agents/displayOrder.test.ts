import { describe, expect, it } from "bun:test";

import {
  AGENT_DISPLAY_ORDER,
  agentDisplayRank,
  canonicalAgentId,
  isUserVendorId,
  orderAgentIds,
  parseInstalledEngines,
  sortByAgentDisplayOrder,
  visibleAgentIds,
} from "./displayOrder.ts";

describe("AGENT_DISPLAY_ORDER (阶段 138 S7 单源)", () => {
  it("is the fixed 12-agent order", () => {
    expect([...AGENT_DISPLAY_ORDER]).toEqual([
      "claude", "codex", "antigravity", "grok", "muse", "kimi",
      "opencode", "pi", "omp", "copilot", "gemini", "devin",
    ]);
  });

  it("sorts ids and items by display order, unknown last, agy canonicalized", () => {
    expect(orderAgentIds(["devin", "pi", "claude", "agy", "unknown-x"])).toEqual([
      "claude", "agy", "pi", "devin", "unknown-x",
    ]);
    expect(canonicalAgentId("AGY")).toBe("antigravity");
    expect(agentDisplayRank("agy")).toBe(agentDisplayRank("antigravity"));
    const items = [{ id: "omp" }, { id: "codex" }];
    expect(sortByAgentDisplayOrder(items, (i) => i.id).map((i) => i.id)).toEqual(["codex", "omp"]);
    expect(items.map((i) => i.id)).toEqual(["omp", "codex"]);
  });

  it("visibleAgentIds filters installed===false only when probe succeeded, falls back when all filtered or probe failed", () => {
    const ids = ["pi", "claude", "codex"];
    expect(visibleAgentIds(ids, null)).toEqual(["claude", "codex", "pi"]);
    expect(visibleAgentIds(ids, { claude: true, codex: false, pi: true })).toEqual(["claude", "pi"]);
    // 未知 agent（映射无该键）保留。
    expect(visibleAgentIds(ids, { codex: false })).toEqual(["claude", "pi"]);
    // 全部未安装时降级原列表，避免全空。
    expect(visibleAgentIds(ids, { claude: false, codex: false, pi: false })).toEqual([
      "claude", "codex", "pi",
    ]);
  });

  it("parseInstalledEngines handles shapes, mirrors agy, and returns null without boolean fields", () => {
    expect(parseInstalledEngines({ engines: { claude: { installed: true }, pi: { installed: false } } })).toEqual({
      claude: true, pi: false,
    });
    expect(parseInstalledEngines([{ id: "agy", installed: false }])).toEqual({
      antigravity: false, agy: false,
    });
    expect(parseInstalledEngines({ engines: [{ agent: "codex", installed: true }] })).toEqual({ codex: true });
    expect(parseInstalledEngines({ engines: { claude: { binary: "claude" } } })).toBeNull();
    expect(parseInstalledEngines(null)).toBeNull();
    expect(parseInstalledEngines({})).toBeNull();
  });

  it("isUserVendorId recognizes user-* vendor ids only", () => {
    expect(isUserVendorId("user-ab12cd34")).toBe(true);
    expect(isUserVendorId("custom")).toBe(false);
    expect(isUserVendorId("glm")).toBe(false);
    expect(isUserVendorId(undefined)).toBe(false);
  });
});
