/**
 * Agent 能力表镜像（Stage 135 S1b / C561 勘误硬门）。
 *
 * 单源为封箱文件 `agent-panel/web/src/constants/agents.ts` 的 `AGENT_ORDER`
 * 与 `AGENTS` 元数据；本表仅镜像该文件明确列出的能力字段，并派生：
 *   - `apiBindMode`：`!supportsApiPreset` → `'none'`；`pi` → `'multi'`；
 *     其余 `supportsApiPreset: true` → `'single'`；
 *   - `ompReadOnly`：仅 `omp` 为 `true`（阶段 088 / D-044 已退出配置体系）。
 * `capabilities.test.ts` 直接读取源文件原文逐项比对，任何漂移即测试失败。
 */

export type AgentAuthStyle = "oauth_first" | "hybrid" | "api_first";

export type ApiBindMode = "none" | "single" | "multi";

/** 可见 Agent 顺序：镜像源文件 `AGENT_ORDER`（12 项，含顺序，不含 `zcode`）。 */
export const AGENT_ORDER: string[] = [
  "antigravity",
  "claude",
  "codex",
  "gemini",
  "copilot",
  "grok",
  "kimi",
  "devin",
  "muse",
  "pi",
  "opencode",
  "omp",
];

export interface AgentCapability {
  id: string;
  label: string;
  shortLabel: string;
  binary: string;
  authStyle: AgentAuthStyle;
  supportsZeroCopyAccountDir: boolean;
  supportsApiPreset: boolean;
  supportsQuota: boolean;
  supportsWebOAuth: boolean;
  supportsOAuthImport: boolean;
  apiBindMode: ApiBindMode;
  ompReadOnly: boolean;
}

type AgentCapabilityBase = Omit<AgentCapability, "apiBindMode" | "ompReadOnly">;

const BASE_CAPABILITIES: Record<string, AgentCapabilityBase> = {
  antigravity: {
    id: "antigravity",
    label: "Antigravity",
    shortLabel: "Agy",
    binary: "agy",
    authStyle: "oauth_first",
    supportsZeroCopyAccountDir: true,
    supportsApiPreset: false,
    supportsQuota: true,
    supportsWebOAuth: false,
    supportsOAuthImport: false,
  },
  claude: {
    id: "claude",
    label: "Claude Code",
    shortLabel: "Claude",
    binary: "claude",
    authStyle: "hybrid",
    supportsZeroCopyAccountDir: true,
    supportsApiPreset: true,
    supportsQuota: true,
    supportsWebOAuth: false,
    supportsOAuthImport: false,
  },
  codex: {
    id: "codex",
    label: "Codex CLI",
    shortLabel: "Codex",
    binary: "codex",
    authStyle: "hybrid",
    supportsZeroCopyAccountDir: true,
    supportsApiPreset: true,
    supportsQuota: true,
    supportsWebOAuth: false,
    supportsOAuthImport: false,
  },
  gemini: {
    id: "gemini",
    label: "Gemini CLI",
    shortLabel: "Gemini",
    binary: "gemini",
    authStyle: "hybrid",
    supportsZeroCopyAccountDir: false,
    supportsApiPreset: false,
    supportsQuota: false,
    supportsWebOAuth: false,
    supportsOAuthImport: true,
  },
  copilot: {
    id: "copilot",
    label: "GitHub Copilot",
    shortLabel: "Copilot",
    binary: "copilot",
    authStyle: "oauth_first",
    supportsZeroCopyAccountDir: false,
    supportsApiPreset: true,
    supportsQuota: true,
    supportsWebOAuth: true,
    supportsOAuthImport: true,
  },
  grok: {
    id: "grok",
    label: "Grok CLI",
    shortLabel: "Grok",
    binary: "grok",
    authStyle: "hybrid",
    supportsZeroCopyAccountDir: true,
    supportsApiPreset: true,
    supportsQuota: true,
    supportsWebOAuth: false,
    supportsOAuthImport: false,
  },
  kimi: {
    id: "kimi",
    label: "Kimi CLI",
    shortLabel: "Kimi",
    binary: "kimi",
    authStyle: "hybrid",
    supportsZeroCopyAccountDir: true,
    supportsApiPreset: true,
    supportsQuota: true,
    supportsWebOAuth: false,
    supportsOAuthImport: false,
  },
  devin: {
    id: "devin",
    label: "Devin CLI",
    shortLabel: "Devin",
    binary: "devin",
    authStyle: "hybrid",
    supportsZeroCopyAccountDir: false,
    supportsApiPreset: false,
    supportsQuota: false,
    supportsWebOAuth: false,
    supportsOAuthImport: true,
  },
  muse: {
    id: "muse",
    label: "Muse Code",
    shortLabel: "Muse",
    binary: "muse",
    authStyle: "hybrid",
    supportsZeroCopyAccountDir: false,
    supportsApiPreset: true,
    supportsQuota: false,
    supportsWebOAuth: false,
    supportsOAuthImport: true,
  },
  pi: {
    id: "pi",
    label: "Pi",
    shortLabel: "Pi",
    binary: "pi",
    authStyle: "api_first",
    supportsZeroCopyAccountDir: false,
    supportsApiPreset: true,
    supportsQuota: false,
    supportsWebOAuth: false,
    supportsOAuthImport: false,
  },
  opencode: {
    id: "opencode",
    label: "OpenCode",
    shortLabel: "OpenCode",
    binary: "opencode",
    authStyle: "api_first",
    supportsZeroCopyAccountDir: false,
    supportsApiPreset: false,
    supportsQuota: false,
    supportsWebOAuth: false,
    supportsOAuthImport: false,
  },
  omp: {
    id: "omp",
    label: "OMP (oh-my-pi)",
    shortLabel: "OMP",
    binary: "omp",
    authStyle: "api_first",
    supportsZeroCopyAccountDir: false,
    supportsApiPreset: false,
    supportsQuota: false,
    supportsWebOAuth: false,
    supportsOAuthImport: false,
  },
};

function deriveApiBindMode(base: AgentCapabilityBase): ApiBindMode {
  if (!base.supportsApiPreset) return "none";
  if (base.id === "pi") return "multi";
  return "single";
}

function withDerived(base: AgentCapabilityBase): AgentCapability {
  return {
    ...base,
    apiBindMode: deriveApiBindMode(base),
    ompReadOnly: base.id === "omp",
  };
}

export const AGENT_CAPABILITIES: Record<string, AgentCapability> = Object.fromEntries(
  AGENT_ORDER.map((id) => {
    const base = BASE_CAPABILITIES[id];
    if (!base) throw new Error(`missing capability base for ${id}`);
    return [id, withDerived(base)];
  }),
);

/** 镜像源文件 `AGENTS` 记录的别名（同源同表，防引用名漂移）。 */
export const AGENTS: Record<string, AgentCapability> = AGENT_CAPABILITIES;

/** 能力表别名（与 `AGENT_CAPABILITIES` 同表）。 */
export const CAPABILITIES: Record<string, AgentCapability> = AGENT_CAPABILITIES;

/** 按 `AGENT_ORDER` 排列的能力数组（`zcode` 不在其中）。 */
export const AGENT_CAPABILITY_LIST: AgentCapability[] = AGENT_ORDER.map(
  (id) => AGENT_CAPABILITIES[id]!,
);

export function getAgentCapability(agentId: string): AgentCapability | null {
  return AGENT_CAPABILITIES[agentId] ?? null;
}

export default AGENT_CAPABILITIES;
