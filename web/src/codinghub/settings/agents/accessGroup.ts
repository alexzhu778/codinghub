/**
 * Agent 第三方 API 接入归类单源（阶段 137 S4）。
 *
 * 页面一律按 `accessGroupOf(cap.id)` 判断第三方 API 接入行为，
 * 不再用 `capabilities.ts` 的 `apiBindMode` 判断能否接 API。
 */
export type AgentAccessGroup =
  | "single_api"
  | "multi_api"
  | "simple"
  | "auth_only"
  | "readonly";

export function accessGroupOf(agent: string): AgentAccessGroup {
  switch (agent) {
    case "claude":
    case "codex":
      return "single_api";
    case "pi":
      return "multi_api";
    case "kimi":
    case "grok":
    case "opencode":
    case "copilot":
    case "gemini":
    case "devin":
      return "simple";
    case "antigravity":
    case "muse":
      return "auth_only";
    case "omp":
      return "readonly";
    default:
      return "simple";
  }
}
