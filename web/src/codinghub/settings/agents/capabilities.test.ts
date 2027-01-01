import { describe, expect, it } from "bun:test";

import { AGENT_CAPABILITIES, AGENT_ORDER } from "./capabilities.ts";

/**
 * C561 硬门（本地自检部分）：封箱旧单源 `agent-panel/web/src/constants/agents.ts`
 * 已随封箱移除，不再读取原文逐项比对；仅保留不依赖旧原文的自检：
 *  - `AGENT_CAPABILITIES` 恰好覆盖 `AGENT_ORDER` 的全部 agent（无额外项、无 zcode）；
 *  - `apiBindMode` / `ompReadOnly` 派生规则。
 */
describe("capabilities self-check (C561)", () => {
  it("covers exactly the ordered agents (no extra, no zcode) and derives apiBindMode/ompReadOnly", () => {
    expect(Object.keys(AGENT_CAPABILITIES).sort()).toEqual([...AGENT_ORDER].sort());
    expect(AGENT_CAPABILITIES.zcode).toBeUndefined();
    for (const id of AGENT_ORDER) {
      const cap = AGENT_CAPABILITIES[id]!;
      const expectedMode = !cap.supportsApiPreset ? "none" : id === "pi" ? "multi" : "single";
      expect(cap.apiBindMode).toBe(expectedMode);
      expect(cap.ompReadOnly).toBe(id === "omp");
    }
    expect(AGENT_CAPABILITIES.pi!.apiBindMode).toBe("multi");
    expect(AGENT_CAPABILITIES.claude!.apiBindMode).toBe("single");
    expect(AGENT_CAPABILITIES.codex!.apiBindMode).toBe("single");
    expect(AGENT_CAPABILITIES.antigravity!.apiBindMode).toBe("none");
    expect(AGENT_CAPABILITIES.omp!.apiBindMode).toBe("none");
    expect(AGENT_CAPABILITIES.omp!.ompReadOnly).toBe(true);
  });
});
