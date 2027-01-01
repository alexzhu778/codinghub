/**
 * Agent 五分类终态归类单源（Stage 166 D-105）。
 *
 * 五分类：
 * 1. official_multi (auth_only): antigravity — 纯官方多副本，严禁接 API（既有 UI/逻辑零改动）
 * 2. panel_single_api (single_api): claude, codex — 官方鉴权（原生 + 副本）+ 第三方 API 唯一 account-api/ 挂载
 * 3. panel_multi_api (multi_api): pi — 第三方账号登录 + 第三方 API 多选绑定
 * 4. multi_env_tui: kimi, grok — 单一「环境目录」区块（原生 + 副本 + 新增副本，每行启动 TUI + 刷新）
 * 5. single_env_tui (native_tui): opencode, gemini, copilot, devin, muse — 单一「原生环境」区块（启动原生 CLI + 刷新）
 *    single_env_readonly (readonly): omp — 单一只读原生环境区块（供应商统计 + 刷新，无启动/编辑）
 */
export type AgentAccessGroup =
  | "single_api"
  | "multi_api"
  | "multi_env_tui"
  | "native_tui"
  | "auth_only"
  | "readonly"
  | "simple";

export type AgentFiveCategory =
  | "official_multi"
  | "panel_single_api"
  | "panel_multi_api"
  | "multi_env_tui"
  | "single_env_tui"
  | "single_env_readonly";

export function accessGroupOf(agent: string): AgentAccessGroup {
  switch (agent) {
    case "claude":
    case "codex":
      return "single_api";
    case "pi":
      return "multi_api";
    case "antigravity":
      return "auth_only";
    case "kimi":
    case "grok":
      return "multi_env_tui";
    case "omp":
      return "readonly";
    case "opencode":
    case "copilot":
    case "gemini":
    case "devin":
    case "muse":
      return "native_tui";
    default:
      return "native_tui";
  }
}

export function agentCategoryOf(agent: string): AgentFiveCategory {
  switch (accessGroupOf(agent)) {
    case "auth_only":
      return "official_multi";
    case "single_api":
      return "panel_single_api";
    case "multi_api":
      return "panel_multi_api";
    case "multi_env_tui":
      return "multi_env_tui";
    case "readonly":
      return "single_env_readonly";
    case "native_tui":
    case "simple":
    default:
      return "single_env_tui";
  }
}

/** 是否保留下方第二区块（第三方 API）：仅 antigravity（保持零改动）、claude/codex、pi 保留。 */
export function hasThirdPartyApiSection(agent: string): boolean {
  const group = accessGroupOf(agent);
  return group === "auth_only" || group === "single_api" || group === "multi_api";
}

/** 是否由 env-summary 驱动单一环境区块展示（kimi/grok/omp/opencode/gemini/copilot/devin/muse）。 */
export function usesEnvSummarySection(agent: string): boolean {
  const group = accessGroupOf(agent);
  return group === "multi_env_tui" || group === "native_tui" || group === "readonly";
}
