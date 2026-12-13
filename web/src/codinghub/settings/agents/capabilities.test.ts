import { describe, expect, it } from "bun:test";
import { existsSync, readFileSync } from "node:fs";
import { join } from "node:path";

import {
  AGENT_CAPABILITIES,
  AGENT_ORDER,
  type AgentAuthStyle,
} from "./capabilities.ts";

/**
 * C561 勘误硬门：直接读取封箱单源 `agent-panel/web/src/constants/agents.ts`
 * 原文，解析 `AGENT_ORDER` 及每个 agent 块的能力字段，逐项与
 * `capabilities.ts` 镜像比对；任何一项不一致即 fail（防日后漂移）。
 */
function readSourceAgentsTs(): string {
  const candidates = [
    // 任务单原文相对路径（以 web/ 为基准时该写法亦可达，由 existsSync 逐级兜底）。
    "../../../../agent-panel/web/src/constants/agents.ts",
    // 本文件位于 web/src/codinghub/settings/agents，上溯 5 级到仓库根。
    "../../../../../agent-panel/web/src/constants/agents.ts",
  ];
  const fromFileDir = candidates.map((rel) => join(import.meta.dir, rel));
  const fromCwd = [
    join(process.cwd(), "agent-panel/web/src/constants/agents.ts"),
    join(process.cwd(), "../agent-panel/web/src/constants/agents.ts"),
    join(process.cwd(), "../../agent-panel/web/src/constants/agents.ts"),
  ];
  for (const path of [...fromFileDir, ...fromCwd]) {
    if (existsSync(path)) return readFileSync(path, "utf8");
  }
  throw new Error(
    `agent-panel AGENTS source not found; tried: ${[...fromFileDir, ...fromCwd].join(", ")}`,
  );
}

interface SourceAgent {
  id: string;
  label: string;
  shortLabel: string;
  binary: string;
  authStyle: string;
  supportsZeroCopyAccountDir: boolean;
  supportsApiPreset: boolean;
  supportsQuota: boolean;
  supportsWebOAuth: boolean;
  supportsOAuthImport: boolean;
}

function parseSource(text: string): { order: string[]; agents: Map<string, SourceAgent> } {
  const orderMatch = text.match(/export const AGENT_ORDER[^=]*=\s*\[([\s\S]*?)\];/);
  expect(orderMatch, "AGENT_ORDER not found in source").not.toBeNull();
  const order = [...(orderMatch![1]!.matchAll(/'([^']+)'/g))].map((m) => m[1]!);

  const agentsStart = text.indexOf("export const AGENTS");
  expect(agentsStart).toBeGreaterThanOrEqual(0);
  const agentsText = text.slice(agentsStart);

  const blockStarts = [...agentsText.matchAll(/\n {2}(\w+): \{\n/g)].map((m) => ({
    id: m[1]!,
    index: m.index!,
  }));
  expect(blockStarts.length).toBeGreaterThan(0);

  const stringField = (block: string, name: string): string => {
    const m = block.match(new RegExp(`${name}:\\s*'([^']*)'`));
    expect(m, `${name} missing in source block`).not.toBeNull();
    return m![1]!;
  };
  const boolField = (block: string, name: string): boolean => {
    // 字段可缺省（缺省即 false，如 supportsZeroCopyAccountDir）；注释行无 `name:` 形态不会误命中。
    const m = block.match(new RegExp(`${name}:\\s*(true|false)`));
    return m ? m[1] === "true" : false;
  };

  const agents = new Map<string, SourceAgent>();
  blockStarts.forEach((start, i) => {
    const end = i + 1 < blockStarts.length ? blockStarts[i + 1]!.index : agentsText.length;
    const block = agentsText.slice(start.index, end);
    agents.set(start.id, {
      id: stringField(block, "id"),
      label: stringField(block, "label"),
      shortLabel: stringField(block, "shortLabel"),
      binary: stringField(block, "binary"),
      authStyle: stringField(block, "authStyle"),
      supportsZeroCopyAccountDir: boolField(block, "supportsZeroCopyAccountDir"),
      supportsApiPreset: boolField(block, "supportsApiPreset"),
      supportsQuota: boolField(block, "supportsQuota"),
      supportsWebOAuth: boolField(block, "supportsWebOAuth"),
      supportsOAuthImport: boolField(block, "supportsOAuthImport"),
    });
  });

  return { order, agents };
}

describe("capabilities mirror vs agent-panel AGENTS source (C561)", () => {
  const source = parseSource(readSourceAgentsTs());

  it("mirrors AGENT_ORDER exactly (12 items, same order, no zcode)", () => {
    expect(source.order).toHaveLength(12);
    expect(source.order).not.toContain("zcode");
    expect([...AGENT_ORDER]).toEqual(source.order);
    expect(AGENT_ORDER).not.toContain("zcode");
  });

  it("mirrors every capability field of every ordered agent with zero drift", () => {
    for (const id of source.order) {
      const expected = source.agents.get(id)!;
      const actual = AGENT_CAPABILITIES[id];
      expect(actual, `capability missing for ${id}`).toBeDefined();
      expect(actual!.id).toBe(expected.id);
      expect(actual!.label).toBe(expected.label);
      expect(actual!.shortLabel).toBe(expected.shortLabel);
      expect(actual!.binary).toBe(expected.binary);
      expect(actual!.authStyle).toBe(expected.authStyle as AgentAuthStyle);
      expect(actual!.supportsZeroCopyAccountDir).toBe(expected.supportsZeroCopyAccountDir);
      expect(actual!.supportsApiPreset).toBe(expected.supportsApiPreset);
      expect(actual!.supportsQuota).toBe(expected.supportsQuota);
      expect(actual!.supportsWebOAuth).toBe(expected.supportsWebOAuth);
      expect(actual!.supportsOAuthImport).toBe(expected.supportsOAuthImport);
    }
  });

  it("covers exactly the ordered agents (no extra, no zcode) and derives apiBindMode/ompReadOnly", () => {
    expect(Object.keys(AGENT_CAPABILITIES).sort()).toEqual([...source.order].sort());
    expect(AGENT_CAPABILITIES.zcode).toBeUndefined();
    for (const id of source.order) {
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
