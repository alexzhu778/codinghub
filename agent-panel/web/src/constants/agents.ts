import type { AgentKind } from '../types/api';

export type AgentAuthStyle = 'oauth_first' | 'hybrid' | 'api_first';

export interface AgentMeta {
  id: AgentKind;
  label: string;
  shortLabel: string;
  binary: string;
  description: string;
  defaultAuthPaths: string;
  isolationEnv: string;
  badgeClass: string;
  accentDotClass: string;
  supportsWebOAuth: boolean;
  supportsOAuthImport: boolean;
  supportsQuota: boolean;
  /** S4：是否支持「续期」按钮（缺省视为支持；antigravity 走原版 agy 官方登录自动续期，面板不再代发 → false） */
  supportsTokenRefresh?: boolean;
  /** S4（060/D-017）：是否支持零拷贝独立账号目录向导（antigravity/claude/codex/kimi/grok → true） */
  supportsZeroCopyAccountDir?: boolean;
  authStyle: AgentAuthStyle;
  /** 是否支持第三方 API 预设注入（false = 仅官方鉴权/快照登录） */
  supportsApiPreset: boolean;
}

// 049（T177/D-016）：ZCode 收口——可见平台列表移除 zcode（AGENTS.zcode 记录保留以维持
// Record<AgentKind, …> 完整性；任何可见列表不得再出现 zcode）
// 088（S2-B/D4）：OMP 退出配置体系——移到最后一位，仅保留历史档案展示与已有实例启动
//（AGENTS.omp 记录保留以维持 Record<AgentKind, …> 完整性，任何配置入口不得再出现 omp）
export const AGENT_ORDER: AgentKind[] = [
  'antigravity',
  'claude',
  'codex',
  'gemini',
  'copilot',
  'grok',
  'kimi',
  'devin',
  'muse',
  'pi',
  'opencode',
  'omp',
];

/** 049：Pi 全局运行配置「已启用模型」硬上限（与后端 MAX_GLOBAL_ENABLED_MODELS 同源；超限前端拦截 + 后端 400） */
export const MAX_GLOBAL_ENABLED_MODELS = 10;

// 053（T191/I-076）：单卡隔离换号 / 选鉴权恢复「前后端同源双表」防呆（Deny 绝对优先于 Allow）。
// Deny：多厂商并存客户端（Pi/OMP/OpenCode 多厂商共享同一运行时与全局配置，单卡隔离换号
// 会污染其它厂商配置）——架构性不可用，仅保留运行中「重启会话」与未运行「恢复会话」（+ 删除）；
// Allow：AGENT_ORDER 中除 Deny 表外支持多账号/鉴权独立隔离目录换号的平台（与后端
// instances.rs ISOLATED_SWITCH_ALLOW_AGENTS 同源；zcode 已于 049 收口移出可见平台列表，
// 不在任何可见列表/白名单中）。
export const ISOLATED_SWITCH_DENY_AGENTS: readonly AgentKind[] = [
  'pi',
  'omp',
  'opencode',
];
export const ISOLATED_SWITCH_ALLOW_AGENTS: readonly AgentKind[] = [
  'antigravity',
  'claude',
  'codex',
  'gemini',
  'copilot',
  'grok',
  'kimi',
  'devin',
  'muse',
];

/** 053（T191/I-076）：Deny > Allow 判定——命中硬禁表直接无效（即使被误写入白名单也强制拒绝）。 */
export function supportsIsolatedProfileSwitch(agent: AgentKind): boolean {
  return (
    !ISOLATED_SWITCH_DENY_AGENTS.includes(agent) &&
    ISOLATED_SWITCH_ALLOW_AGENTS.includes(agent)
  );
}

export const AGENTS: Record<AgentKind, AgentMeta> = {
  antigravity: {
    id: 'antigravity',
    label: 'Antigravity',
    shortLabel: 'Agy',
    binary: 'agy',
    description:
      'Antigravity CLI (agy)，每账号独立 HOME + 原版 agy 官方登录（零 token 拷贝、零伪造 OAuth），不支持第三方 API 接入',
    defaultAuthPaths: '~/.gemini/antigravity-cli/settings.json',
    isolationEnv: '独立账号 HOME',
    badgeClass:
      'bg-violet-500/10 text-violet-700 border-violet-500/25 dark:bg-violet-500/15 dark:text-violet-300 dark:border-violet-500/30',
    accentDotClass: 'bg-violet-500',
    // 063/D-017（T218）：五平台统一纯零拷贝向导——Antigravity 旧面板代发 Web OAuth / 粘贴导入
    // 彻底下线，唯一入口为「新建 / 绑定账号」零拷贝账号向导
    supportsWebOAuth: false,
    supportsOAuthImport: false,
    /** S3（035）：Antigravity 解锁配额查询（额度数据来自 tmux 隐藏守护对应账号的官方配额接口） */
    supportsQuota: true,
    supportsTokenRefresh: false,
    supportsZeroCopyAccountDir: true,
    authStyle: 'oauth_first',
    supportsApiPreset: false,
  },
  claude: {
    id: 'claude',
    label: 'Claude Code',
    shortLabel: 'Claude',
    binary: 'claude',
    description:
      'Anthropic 官方 CLI（060/D-017 + I-094 合规化：官方订阅走零拷贝独立账号目录 + 原版 claude 原生登录自管续期，面板不再代发 OAuth；062：官方订阅额度走原生 statusLine rate_limits 纯本地只读，零网络/零风控；第三方 API Key 卡不受影响）',
    defaultAuthPaths: '~/.claude/.credentials.json · settings.json',
    isolationEnv: 'CLAUDE_CONFIG_DIR',
    badgeClass:
      'bg-amber-500/10 text-amber-600 border-amber-500/25 dark:bg-amber-500/15 dark:text-amber-300 dark:border-amber-500/30',
    accentDotClass: 'bg-amber-500',
    supportsWebOAuth: false,
    supportsOAuthImport: false,
    // 062：解锁额度查询 —— Claude Code 原生 statusLine rate_limits 纯本地只读
    // （配额钩子落盘 <account_dir>/codinghub-rate-limits.json），零网络/零风控；
    // I-094 红线保持：supportsWebOAuth / supportsOAuthImport / supportsTokenRefresh
    // 严格维持 false（绝不伪造 OAuth、绝不代发刷新）。
    supportsQuota: true,
    supportsTokenRefresh: false,
    supportsZeroCopyAccountDir: true,
    authStyle: 'hybrid',
    supportsApiPreset: true,
  },
  codex: {
    id: 'codex',
    label: 'Codex CLI',
    shortLabel: 'Codex',
    binary: 'codex',
    // 063/D-017（T218）：官方订阅统一切换 D-017 零拷贝独立账号目录 + 原版 codex 原生登录
    description:
      'OpenAI Codex CLI（063/D-017 统一：官方订阅走零拷贝独立账号目录 + 原版 codex 原生登录自管续期，面板不再代发 OAuth / 粘贴导入 / 快照拷贝入库；第三方 API Key 卡与自定义 provider/base_url 不受影响）',
    defaultAuthPaths: '~/.codex/auth.json · config.toml',
    isolationEnv: 'CODEX_HOME',
    badgeClass:
      'bg-emerald-500/10 text-emerald-700 border-emerald-500/25 dark:bg-emerald-500/15 dark:text-emerald-300 dark:border-emerald-500/30',
    accentDotClass: 'bg-emerald-500',
    supportsWebOAuth: false,
    supportsOAuthImport: false,
    supportsQuota: true,
    supportsZeroCopyAccountDir: true,
    authStyle: 'hybrid',
    supportsApiPreset: true,
  },
  gemini: {
    id: 'gemini',
    label: 'Gemini CLI',
    shortLabel: 'Gemini',
    binary: 'gemini',
    description: 'Google Gemini CLI，仅支持官方 OAuth / 本地登录快照，不支持第三方 API 接入',
    defaultAuthPaths: '~/.gemini/oauth_creds.json · settings.json',
    isolationEnv: 'GEMINI_CLI_HOME',
    badgeClass:
      'bg-sky-500/10 text-sky-700 border-sky-500/25 dark:bg-sky-500/15 dark:text-sky-300 dark:border-sky-500/30',
    accentDotClass: 'bg-sky-500',
    supportsWebOAuth: false,
    supportsOAuthImport: true,
    supportsQuota: false,
    authStyle: 'hybrid',
    supportsApiPreset: false,
  },
  copilot: {
    id: 'copilot',
    label: 'GitHub Copilot',
    shortLabel: 'Copilot',
    binary: 'copilot',
    description: 'GitHub Copilot CLI，支持 GitHub Device Flow 登录与配额查询',
    defaultAuthPaths: '~/.copilot/config.json · oauth_token.json',
    isolationEnv: 'COPILOT_HOME',
    badgeClass:
      'bg-blue-500/10 text-blue-700 border-blue-500/25 dark:bg-blue-500/15 dark:text-blue-300 dark:border-blue-500/30',
    accentDotClass: 'bg-blue-500',
    supportsWebOAuth: true,
    supportsOAuthImport: true,
    supportsQuota: true,
    authStyle: 'oauth_first',
    supportsApiPreset: true,
  },
  grok: {
    id: 'grok',
    label: 'Grok CLI',
    shortLabel: 'Grok',
    binary: 'grok',
    // 063/D-017（T218）：官方订阅统一切换 D-017 零拷贝独立账号目录 + 原版 grok 原生登录
    description:
      'xAI Grok CLI（063/D-017 统一：官方订阅走零拷贝独立账号目录 + 原版 grok 原生登录自管续期，面板不再代发 OAuth / 粘贴导入 / 快照拷贝入库；第三方 XAI_API_KEY 预设不受影响）',
    defaultAuthPaths: '~/.grok/auth.json · config.toml',
    isolationEnv: 'GROK_HOME',
    badgeClass:
      'bg-slate-600/10 text-slate-800 border-slate-600/25 dark:bg-zinc-500/15 dark:text-zinc-200 dark:border-zinc-500/30',
    accentDotClass: 'bg-slate-700 dark:bg-zinc-400',
    supportsWebOAuth: false,
    supportsOAuthImport: false,
    supportsQuota: true,
    supportsZeroCopyAccountDir: true,
    authStyle: 'hybrid',
    supportsApiPreset: true,
  },
  zcode: {
    id: 'zcode',
    label: 'ZCode',
    shortLabel: 'ZCode',
    binary: 'zcode',
    description:
      'ZCode Desktop/CLI（共享 ~/.zcode/v2 凭据，仅支持官方鉴权/快照登录，不支持第三方 API 注入）',
    defaultAuthPaths: '~/.zcode/v2/credentials.json · config.json',
    isolationEnv: 'ZCODE_DATA_BASE_DIR',
    badgeClass:
      'bg-indigo-500/10 text-indigo-700 border-indigo-500/25 dark:bg-indigo-500/15 dark:text-indigo-300 dark:border-indigo-500/30',
    accentDotClass: 'bg-indigo-500',
    supportsWebOAuth: false,
    supportsOAuthImport: true,
    supportsQuota: true,
    authStyle: 'hybrid',
    supportsApiPreset: false,
  },
  kimi: {
    id: 'kimi',
    label: 'Kimi CLI',
    shortLabel: 'Kimi',
    binary: 'kimi',
    // 063/D-017（T218）：官方订阅统一切换 D-017 零拷贝独立账号目录 + 原版 kimi 原生登录
    description:
      'Moonshot Kimi CLI（063/D-017 统一：官方订阅走零拷贝独立账号目录 + 原版 kimi 原生登录自管续期，面板不再代发 OAuth / 粘贴导入 / 快照拷贝入库；第三方 API Key 预设不受影响）',
    defaultAuthPaths: '~/.kimi-code/config.toml · credentials/kimi-code.json',
    isolationEnv: 'KIMI_CODE_HOME',
    badgeClass:
      'bg-cyan-500/10 text-cyan-700 border-cyan-500/25 dark:bg-cyan-500/15 dark:text-cyan-300 dark:border-cyan-500/30',
    accentDotClass: 'bg-cyan-500',
    supportsWebOAuth: false,
    supportsOAuthImport: false,
    /** 042/S2：解锁 Kimi v2 配额查询（官方 /coding/v1/usages，与后端 providers/kimi.rs + quota.rs 接入配套） */
    supportsQuota: true,
    supportsZeroCopyAccountDir: true,
    authStyle: 'hybrid',
    supportsApiPreset: true,
  },
  devin: {
    id: 'devin',
    label: 'Devin CLI',
    shortLabel: 'Devin',
    binary: 'devin',
    description:
      'Cognition Devin CLI，支持 XDG 目录隔离与凭据导入（仅官方鉴权/快照登录，不支持第三方 API 注入）',
    defaultAuthPaths:
      '~/.local/share/devin/credentials.toml · ~/.config/devin/config.json',
    isolationEnv: 'XDG_DATA_HOME + XDG_CONFIG_HOME',
    badgeClass:
      'bg-teal-500/10 text-teal-700 border-teal-500/25 dark:bg-teal-500/15 dark:text-teal-300 dark:border-teal-500/30',
    accentDotClass: 'bg-teal-500',
    supportsWebOAuth: false,
    supportsOAuthImport: true,
    supportsQuota: false,
    authStyle: 'hybrid',
    supportsApiPreset: false,
  },
  muse: {
    id: 'muse',
    label: 'Muse Code',
    shortLabel: 'Muse',
    binary: 'muse',
    description: 'Meta Muse Code CLI，支持 XDG 配置隔离、凭据导入与 META_API_KEY',
    defaultAuthPaths: '~/.config/muse/auth.json',
    isolationEnv: 'XDG_CONFIG_HOME + META_API_KEY',
    badgeClass:
      'bg-blue-400/15 text-sky-700 border-sky-400/30 dark:bg-sky-500/15 dark:text-sky-300 dark:border-sky-400/30',
    accentDotClass: 'bg-sky-400',
    supportsWebOAuth: false,
    supportsOAuthImport: true,
    supportsQuota: false,
    authStyle: 'hybrid',
    supportsApiPreset: true,
  },
  pi: {
    id: 'pi',
    label: 'Pi',
    shortLabel: 'Pi',
    binary: 'pi',
    description: '@mariozechner/pi-coding-agent，以多厂商 API 预设与本机快照为主',
    defaultAuthPaths: '~/.pi/agent/models.json · auth.json · settings.json',
    isolationEnv: 'PI_CODING_AGENT_DIR',
    badgeClass:
      'bg-rose-500/10 text-rose-700 border-rose-500/25 dark:bg-rose-500/15 dark:text-rose-300 dark:border-rose-500/30',
    accentDotClass: 'bg-rose-500',
    supportsWebOAuth: false,
    supportsOAuthImport: false,
    supportsQuota: false,
    authStyle: 'api_first',
    supportsApiPreset: true,
  },
  omp: {
    id: 'omp',
    label: 'OMP (oh-my-pi)',
    shortLabel: 'OMP',
    binary: 'omp',
    // 088（S2-B/D4）：OMP 退出配置体系——仅保留历史档案展示与已有实例启动，
    // 已存在的 omp 档案行与用户 ~/.omp/ 文件一律不删不改。
    description:
      'oh-my-pi 增强版 CLI（已退出配置体系：仅保留历史档案展示与已有实例启动，已有 ~/.omp/ 文件不做任何改动）',
    defaultAuthPaths: '~/.omp/agent/models.json · auth.json · config.yml',
    isolationEnv: 'PI_CODING_AGENT_DIR + OMP_CONFIG_DIR',
    badgeClass:
      'bg-orange-500/10 text-orange-700 border-orange-500/25 dark:bg-orange-500/15 dark:text-orange-300 dark:border-orange-500/30',
    accentDotClass: 'bg-orange-500',
    supportsWebOAuth: false,
    supportsOAuthImport: false,
    supportsQuota: false,
    supportsTokenRefresh: false,
    authStyle: 'api_first',
    supportsApiPreset: false,
  },
  opencode: {
    id: 'opencode',
    label: 'OpenCode',
    shortLabel: 'OpenCode',
    binary: 'opencode',
    // 049（T177/D-016）：OpenCode 收口——不再提供第三方 API 预设注入，仅保留官方鉴权/快照登录
    //（vendorRegistry 的 OpenCode Go 供应商预设数据 100% 保留不动，仅不再作为面板注入入口）
    description:
      'SST OpenCode CLI，仅保留官方鉴权/快照登录（OpenCode Go 供应商预设不受影响，~/.config/opencode/opencode.json(c)）',
    defaultAuthPaths: '~/.config/opencode/opencode.json(c)',
    isolationEnv: 'XDG_CONFIG_HOME / OPENCODE_CONFIG',
    badgeClass:
      'bg-orange-500/10 text-orange-700 border-orange-500/25 dark:bg-orange-500/15 dark:text-orange-300 dark:border-orange-500/30',
    accentDotClass: 'bg-orange-400',
    supportsWebOAuth: false,
    supportsOAuthImport: false,
    supportsQuota: false,
    authStyle: 'api_first',
    supportsApiPreset: false,
  },
};

export function getAgentMeta(agent?: string | null): AgentMeta | null {
  if (!agent) return null;
  if (agent in AGENTS) {
    return AGENTS[agent as AgentKind];
  }
  return null;
}

export function formatDateTime(iso?: string | null): string {
  if (!iso) return '—';
  const date = new Date(iso);
  if (Number.isNaN(date.getTime())) return iso;
  return date.toLocaleString('zh-CN', {
    month: '2-digit',
    day: '2-digit',
    hour: '2-digit',
    minute: '2-digit',
    second: '2-digit',
    hour12: false,
  });
}
