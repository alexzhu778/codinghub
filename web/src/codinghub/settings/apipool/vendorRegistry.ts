// 本文件为 agent-panel/web/src/constants/vendorRegistry.ts 的逐项复制（C563 #1）：
// 外部类型依赖 '../types/api' 改为本文件内自洽定义（数值与原文类型逐字一致），
// 其余数据保持不变，由 vendorRegistry.test.ts 与原文比对守护。
// 例外（C676 / C682 / I-331）：6 个 Pi 自带供应商变体的 pi.baseUrl 置空（piNativeBuiltin: true，
// 使用 Pi 自带地址；含 kimi/coding-global，Pi 接 Kimi 不分国内外）；
// 与封箱原文的这 6 处已知差异由 vendorRegistry.test.ts 显式允许并写明原因。

/** Pi 七档思考等级键（三态映射：值 / null 不可用 / 缺省跟随默认） */
export type ThinkingLevelKey =
  | 'off'
  | 'minimal'
  | 'low'
  | 'medium'
  | 'high'
  | 'xhigh'
  | 'max';

/** Pi 模型级 compat 常用开关（透传 pi models.json 模型 compat 节点） */
export interface PiModelCompat {
  thinkingFormat?: 'zai' | 'deepseek' | 'openai' | 'anthropic' | 'google';
  supportsReasoningEffort?: boolean;
  supportsStore?: boolean;
  supportsStrictMode?: boolean;
  maxTokensField?: string;
  reasoningContentField?: string;
  zaiToolStream?: boolean;
  /** DeepSeek/Kimi 官方端点行为：assistant 消息必须携带 reasoning_content 才合法 */
  requiresReasoningContentOnAssistantMessages?: boolean;
  /** Kimi 官方内置目录（048）：会话中段 system 消息是否原位保留（关闭则折叠为首条） */
  supportsMidConvoSystemMessages?: boolean;
  /** Kimi 官方内置目录（048）：会话中段工具追加是否就地声明（关闭则重建顶层工具列表） */
  supportsMidConvoToolAdditions?: boolean;
}

/**
 * 前端统一 6 大供应商注册表（单一事实源）。
 * 智谱 GLM / 月之暗面 Kimi / DeepSeek / OpenCode Go / 火山引擎 / 自定义。
 * `apiPresets.ts` 从本表派生 `RICH_API_PRESETS` 展示卡片与按 Agent 解析值；
 * 模型能力元数据（reasoning/input/contextWindow/maxTokens/thinkingLevelMap/compat）
 * 供 S5 逐模型能力编辑器与 `lookupKnownModelMeta` 拉模自动补全使用。
 */

export type VendorPresetId =
  | 'glm'
  | 'kimi'
  | 'deepseek'
  | 'opencode'
  | 'volcengine' | 'commandcode' | 'custom';

/** 目标 Agent 的协议分组（决定落盘端点与 providerOptions 形态） */
export type VendorProtocolGroup = 'claude' | 'codex' | 'pi' | 'generic';

/** 供应商级模型能力元数据 */
export interface VendorModelMeta {
  id: string;
  name?: string;
  reasoning?: boolean;
  input?: string[];
  contextWindow?: number;
  maxTokens?: number;
  /** 三态思考映射；严禁输出空对象，仅在非空时序列化 */
  thinkingLevelMap?: Partial<Record<ThinkingLevelKey, string | null>>;
  /** Codex 目录思考等级清单；未填时按 thinkingLevelMap 非 null 值自动派生（跳过 'none'） */
  codexReasoningLevels?: string[];
  /** Codex 目录默认思考等级；未填时取 codexReasoningLevels 末位 */
  codexDefaultReasoningLevel?: string;
  compat?: PiModelCompat;
  /** Pi 内置 provider：继承官方内置目录，不覆写 models.json */
  builtinInherit?: boolean;
}

/** 单个套餐/地区变体在某一协议分组下的绑定 */
export interface VendorGroupBinding {
  /** Pi 自带供应商（piNativeBuiltin）可为空：空串 / 缺省均表示使用 Pi 自带地址（C676 / I-331） */
  baseUrl?: string;
  defaultModel: string;
  /** 完整模型清单（默认模型在首位） */
  models?: string[];
  /** 推荐默认子代理轻量模型（按平台下发 claudeSubagentModel / codexSubagentModel / subagentModel / opencode|grokSubagentModel） */
  defaultSubagentModel?: string;
  /** codex / kimi / pi 落盘的原生或自定义 provider id */
  providerId?: string;
  /** Claude 四槽位模型（缺省用 defaultModel） */
  claudeModelSlot?: string;
  /** Claude Sonnet 槽位模型（未填时回落 claudeModelSlot） */
  claudeSonnetModel?: string;
  /** Claude Fable 槽位模型（缺省不写 ANTHROPIC_DEFAULT_FABLE_MODEL） */
  claudeFableModel?: string;
  /** [遗留兼容] 旧数据全局 [1M] 后缀开关（后端 claudeEnable1mSuffix）；新预设不再下发该键，各槽位值显式自带 [1M] */
  claudeEnable1mSuffix?: boolean;
  /** Claude 鉴权模式（OpenCode Go 强制 api_key = ANTHROPIC_API_KEY） */
  claudeAuthMode?: 'auth_token' | 'api_key';
  /** Claude 附加 providerOptions（如 claudeMaxContextTokens） */
  claudeExtraOptions?: Record<string, string>;
  /** Codex wire_api（缺省 responses；Codex 0.173+ 已移除 wire_api = "chat"） */
  codexWireApi?: 'responses' | 'chat';
  /** Pi 原生内置 provider：落盘 piNativeBuiltin = "true" */
  piNativeBuiltin?: boolean;
  /** Pi 严格白名单：切换时清空旧 provider，models.json / auth.json 仅保留本 provider（piExclusiveProvider = "true"） */
  piExclusiveProvider?: boolean;
  /** Pi 模型库展示名（piDisplayName） */
  piDisplayName?: string;
  /** 拉模探测 URL 覆盖（modelsUrlOverride） */
  modelsUrlOverride?: string;
  protocolBadge?: string;
  hint?: string;
  compatNotice?: string;
}

/** 套餐/地区变体（同一供应商下的端点切换） */
export interface VendorVariant {
  id: string;
  label: string;
  labelEn?: string;
  /** 新增条目时隐藏（按量变体）；已有条目仍可编辑/保留选中（C678 / D-068） */
  hidden?: boolean;
  /** 计费口径说明（火山三套端点各自独立计费必须写明） */
  billingNote?: string;
  claude?: VendorGroupBinding;
  codex?: VendorGroupBinding;
  pi?: VendorGroupBinding;
  /** opencode / kimi / copilot / gemini / grok / antigravity 等通用 OpenAI 兼容组 */
  generic?: VendorGroupBinding;
}

export interface VendorPreset {
  id: VendorPresetId;
  label: string;
  labelEn?: string;
  shortLabel: string;
  shortLabelEn?: string;
  description: string;
  descriptionEn?: string;
  apiKeyPlaceholder: string;
  dotClass: string;
  accentClass: string;
  pinned: boolean;
  /** 供应商级模型能力元数据 */
  models: VendorModelMeta[];
  variants: VendorVariant[];
}

/**
 * Pi 1.6.0 原生内置 provider id 全集（与后端 pi.rs NATIVE_BUILTIN_PROVIDERS 同源）。
 * Pi 原生极简表单（ProfileFormModal isPiNativeSimpleMode）与 apiPresets 脱敏预览共用：
 * piNativeBuiltin === 'true' + id 命中本集合 + 默认端点 ⇒ models.json 零写入
 * （只写 auth.json 合并共存 + settings.json 默认值仅当缺失才写）。
 */
export const PI_NATIVE_BUILTIN_IDS: ReadonlySet<string> = new Set([
  'zai-coding-cn',
  'zai',
  'deepseek',
  'moonshotai',
  'moonshotai-cn',
  'kimi-coding',
  'opencode',
  'opencode-go',
]);

/**
 * Pi 原生 provider → 默认端点集合（与后端 pi.rs builtin_default_base_url 及其
 * 多 URL 兼容清单 1:1：opencode 系含 /zen 与 /inference 别名；kimi-coding 国际
 * api.kimi.ai 属非默认端点）。供脱敏预览判定「默认端点」：命中 ⇒ 不渲染 models.json；
 * 未命中 ⇒ models.json 仅 {baseUrl, apiKey, api} 且无 models。
 */
export const PI_NATIVE_BUILTIN_DEFAULT_BASE_URLS: Readonly<
  Record<string, readonly string[]>
> = {
  'zai-coding-cn': ['https://open.bigmodel.cn/api/coding/paas/v4'],
  zai: ['https://api.z.ai/api/coding/paas/v4'],
  deepseek: ['https://api.deepseek.com'],
  moonshotai: ['https://api.moonshot.ai/v1'],
  'moonshotai-cn': ['https://api.moonshot.cn/v1'],
  'kimi-coding': ['https://api.kimi.com/coding/v1'],
  opencode: [
    'https://opencode.ai/zen/v1',
    'https://opencode.ai/zen',
    'https://opencode.ai/inference',
  ],
  'opencode-go': [
    'https://opencode.ai/zen/go/v1',
    'https://opencode.ai/zen/go',
    'https://opencode.ai/inference/go',
  ],
};

/** Pi 思考映射快捷档位：仅 low/high/max 三档可用 */
const LEVELS_LOW_HIGH_MAX: Partial<Record<ThinkingLevelKey, string | null>> = {
  off: null,
  minimal: null,
  low: 'low',
  medium: null,
  high: 'high',
  xhigh: null,
  max: 'max',
};

/** DeepSeek V4.1 Flash 思考映射：low/high/max 三档（v4.1 flash 官方支持 low） */
const LEVELS_DEEPSEEK_FLASH: Partial<Record<ThinkingLevelKey, string | null>> = {
  minimal: null,
  low: 'low',
  medium: null,
  high: 'high',
  max: 'max',
};

/** DeepSeek V4 Pro 思考映射：仅 high/max 两档 */
const LEVELS_DEEPSEEK_PRO: Partial<Record<ThinkingLevelKey, string | null>> = {
  minimal: null,
  low: null,
  medium: null,
  high: 'high',
  max: 'max',
};

/** DeepSeek 官方端点模型级 compat（后端 pi.rs 原样透传 models.json；ModelCapabilitiesEditor COMPAT_PRESETS 同源引用） */
export const DEEPSEEK_COMPAT: PiModelCompat = {
  supportsStore: false,
  maxTokensField: 'max_tokens',
  requiresReasoningContentOnAssistantMessages: true,
  thinkingFormat: 'deepseek',
  supportsStrictMode: true,
};

/** Kimi 官方端点模型级 compat（后端 pi.rs 原样透传 models.json；ModelCapabilitiesEditor COMPAT_PRESETS 同源引用） */
export const KIMI_COMPAT: PiModelCompat = {
  supportsStore: false,
  supportsReasoningEffort: true,
  maxTokensField: 'max_tokens',
  supportsStrictMode: false,
  thinkingFormat: 'openai',
  requiresReasoningContentOnAssistantMessages: true,
  /** Kimi 官方内置目录实证：会话中段 system 消息原位保留 + 工具追加就地声明 */
  supportsMidConvoSystemMessages: true,
  supportsMidConvoToolAdditions: true,
};

/** 豆包（火山）思考映射：none/low/medium/high（zcode-builtin.json 实证） */
const LEVELS_DOUBAO: Partial<Record<ThinkingLevelKey, string | null>> = {
  off: 'none',
  minimal: null,
  low: 'low',
  medium: 'medium',
  high: 'high',
  xhigh: null,
  max: null,
};

/** 智谱 GLM 模型级 compat（zai thinkingFormat + zaiToolStream；ModelCapabilitiesEditor COMPAT_PRESETS 同源引用，转覆写时随元数据带出） */
export const ZAI_GLM_COMPAT: PiModelCompat = {
  supportsStore: false,
  supportsReasoningEffort: true,
  maxTokensField: 'max_tokens',
  thinkingFormat: 'zai',
  supportsStrictMode: true,
  zaiToolStream: true,
};

/** GLM 5.3（权威数值 + 智谱 compat：Pi 严格白名单下完整元数据落盘 models.json，亦供 OpenCode/Kimi/Copilot 使用） */
const GLM_53_META: VendorModelMeta = {
  id: 'glm-5.3',
  name: 'GLM-5.3',
  reasoning: true,
  input: ['text'],
  contextWindow: 1000000,
  maxTokens: 131072,
  thinkingLevelMap: LEVELS_LOW_HIGH_MAX,
  compat: ZAI_GLM_COMPAT,
};

/** GLM 5.3 Flash（权威数值 + 智谱 compat，支持图片输入） */
const GLM_53_FLASH_META: VendorModelMeta = {
  id: 'glm-5.3-flash',
  name: 'GLM-5.3 Flash',
  reasoning: true,
  input: ['text', 'image'],
  contextWindow: 1000000,
  maxTokens: 131072,
  thinkingLevelMap: LEVELS_LOW_HIGH_MAX,
  compat: ZAI_GLM_COMPAT,
};

/** GLM 5.4（权威数值 + 智谱 compat；Pi 严格白名单下完整落盘 models.json） */
const GLM_54_META: VendorModelMeta = {
  id: 'glm-5.4',
  name: 'GLM-5.4',
  reasoning: true,
  input: ['text', 'image'],
  contextWindow: 1048576,
  maxTokens: 131072,
  thinkingLevelMap: LEVELS_LOW_HIGH_MAX,
  compat: ZAI_GLM_COMPAT,
};

/** 豆包 Seed 2.1 系列能力（zcode-builtin.json 实证：1,024,000 ctx） */
const DOUBAO_PRO_META: VendorModelMeta = {
  id: 'doubao-seed-2.1-pro',
  name: 'Doubao Seed 2.1 Pro',
  reasoning: true,
  input: ['text', 'image'],
  contextWindow: 1024000,
  maxTokens: 256000,
  thinkingLevelMap: LEVELS_DOUBAO,
};

const DOUBAO_LITE_META: VendorModelMeta = {
  id: 'doubao-seed-2.1-lite',
  name: 'Doubao Seed 2.1 Lite',
  reasoning: true,
  input: ['text', 'image'],
  contextWindow: 1024000,
  maxTokens: 65536,
  thinkingLevelMap: LEVELS_DOUBAO,
};

/** DeepSeek V4.1 Flash（deepseek 官方端点 ID，权威数值 + deepseek compat） */
const DEEPSEEK_FLASH_META: VendorModelMeta = {
  id: 'deepseek-flash',
  name: 'DeepSeek V4.1 Flash',
  reasoning: true,
  input: ['text', 'image'],
  contextWindow: 1000000,
  maxTokens: 384000,
  thinkingLevelMap: LEVELS_DEEPSEEK_FLASH,
  compat: DEEPSEEK_COMPAT,
};

/** DeepSeek V4.1 Flash（OpenCode Go 端点 ID，同 V4.1 Flash 能力） */
const DEEPSEEK_V41_FLASH_META: VendorModelMeta = {
  id: 'deepseek-v4.1-flash',
  name: 'DeepSeek V4.1 Flash',
  reasoning: true,
  input: ['text', 'image'],
  contextWindow: 1000000,
  maxTokens: 384000,
  thinkingLevelMap: LEVELS_DEEPSEEK_FLASH,
  compat: DEEPSEEK_COMPAT,
};

/** DeepSeek V4 Pro（仅 high/max 思考档位，纯文本输入；Codex 目录默认档显式 high） */
const DEEPSEEK_V4_PRO_META: VendorModelMeta = {
  id: 'deepseek-v4-pro',
  name: 'DeepSeek V4 Pro',
  reasoning: true,
  input: ['text'],
  contextWindow: 1000000,
  maxTokens: 384000,
  thinkingLevelMap: LEVELS_DEEPSEEK_PRO,
  codexDefaultReasoningLevel: 'high',
  compat: DEEPSEEK_COMPAT,
};

/** Kimi K3.1 Pro（Moonshot 按量端点旧前缀 ID；仅供 OpenCode Go 内置目录 builtinInherit 副本引用，不挂入 kimi 供应商 models） */
const KIMI_K31_PRO_META: VendorModelMeta = {
  id: 'kimi-k3.1-pro',
  name: 'Kimi K3.1 Pro',
  reasoning: true,
  input: ['text', 'image'],
  contextWindow: 1048576,
  maxTokens: 1048576,
  thinkingLevelMap: LEVELS_LOW_HIGH_MAX,
  compat: KIMI_COMPAT,
};

/** Kimi Coding Plan 官方短 ID k3（kimi-coding.json 权威数值 + kimi compat） */
const KIMI_CODING_K3_META: VendorModelMeta = {
  id: 'k3',
  name: 'Kimi K3',
  reasoning: true,
  input: ['text', 'image'],
  contextWindow: 1048576,
  maxTokens: 1048576,
  thinkingLevelMap: LEVELS_LOW_HIGH_MAX,
  compat: KIMI_COMPAT,
};

/** Kimi Coding Plan 官方短 ID k3-256k（kimi-coding.json 权威数值 + kimi compat） */
const KIMI_CODING_K3_256K_META: VendorModelMeta = {
  id: 'k3-256k',
  name: 'Kimi K3-256K',
  reasoning: true,
  input: ['text', 'image'],
  contextWindow: 262144,
  maxTokens: 262144,
  thinkingLevelMap: LEVELS_LOW_HIGH_MAX,
  compat: KIMI_COMPAT,
};

/** Kimi Coding Plan 官方短 ID k3.1-pro（kimi-coding.json 权威数值 + kimi compat） */
const KIMI_CODING_K31_PRO_META: VendorModelMeta = {
  id: 'k3.1-pro',
  name: 'Kimi K3.1 Pro',
  reasoning: true,
  input: ['text', 'image'],
  contextWindow: 1048576,
  maxTokens: 1048576,
  thinkingLevelMap: LEVELS_LOW_HIGH_MAX,
  compat: KIMI_COMPAT,
};

/** Kimi Coding Plan 官方短 ID k3.1-pro-highspeed（kimi-coding.json 权威数值 + kimi compat） */
const KIMI_CODING_K31_PRO_HS_META: VendorModelMeta = {
  id: 'k3.1-pro-highspeed',
  name: 'Kimi K3.1 Pro Highspeed',
  reasoning: true,
  input: ['text', 'image'],
  contextWindow: 1048576,
  maxTokens: 1048576,
  thinkingLevelMap: LEVELS_LOW_HIGH_MAX,
  compat: KIMI_COMPAT,
};

/** Kimi For Coding（Coding 套餐端点模型，32768 输出上限） */
const KIMI_FOR_CODING_META: VendorModelMeta = {
  id: 'kimi-for-coding',
  name: 'Kimi For Coding',
  reasoning: true,
  input: ['text', 'image'],
  contextWindow: 1048576,
  maxTokens: 32768,
  thinkingLevelMap: LEVELS_LOW_HIGH_MAX,
  compat: KIMI_COMPAT,
};

/** Kimi For Coding Highspeed 专用 compat（kimi-coding.json 权威数值：无 reasoning effort、deepseek thinkingFormat；官方目录仅声明中段 system 消息保留） */
const KIMI_HIGHSPEED_COMPAT: PiModelCompat = {
  supportsReasoningEffort: false,
  supportsStore: false,
  supportsStrictMode: false,
  maxTokensField: 'max_tokens',
  thinkingFormat: 'deepseek',
  supportsMidConvoSystemMessages: true,
};

/** Kimi For Coding Highspeed（Coding 套餐高速端点模型，262144 上下文 + 32768 输出上限） */
const KIMI_FOR_CODING_HS_META: VendorModelMeta = {
  id: 'kimi-for-coding-highspeed',
  name: 'Kimi For Coding Highspeed',
  reasoning: true,
  input: ['text', 'image'],
  contextWindow: 262144,
  maxTokens: 32768,
  thinkingLevelMap: { off: null },
  compat: KIMI_HIGHSPEED_COMPAT,
};

/** 火山方舟 Ark Code Latest（Agent/Coding Plan 默认模型） */
const ARK_CODE_LATEST_META: VendorModelMeta = {
  id: 'ark-code-latest',
  name: 'Ark Code Latest',
  reasoning: true,
  input: ['text'],
  contextWindow: 256000,
  maxTokens: 32768,
};

export const VENDOR_PRESETS: VendorPreset[] = [
  // ==========================================================================
  // 1. 智谱 GLM（Coding Plan 国内/国际 + 标准按量 PaaS 国内/国际）
  // ==========================================================================
  {
    id: 'glm',
    label: '智谱 GLM',
    shortLabel: '智谱 GLM',
    description: '智谱 Coding Plan 与按量 PaaS，BigModel 国内 / Z.ai 国际一键切换',
    apiKeyPlaceholder: 'zhipu-api-key...',
    dotClass: 'bg-teal-500',
    accentClass:
      'border-teal-500/30 hover:border-teal-500/60 dark:border-teal-400/25 dark:hover:border-teal-400/55',
    pinned: true,
    models: [GLM_53_META, GLM_53_FLASH_META, GLM_54_META],
    variants: [
      {
        id: 'coding-cn',
        label: 'Coding Plan 国内',
        claude: {
          baseUrl: 'https://open.bigmodel.cn/api/anthropic',
          defaultModel: 'glm-5.4[1M]',
          claudeModelSlot: 'glm-5.4[1M]',
          claudeSonnetModel: 'glm-5.3-flash[1M]',
          claudeFableModel: 'glm-5.4[1M]',
          defaultSubagentModel: 'glm-5.3-flash[1M]',
          claudeAuthMode: 'auth_token',
          claudeExtraOptions: { claudeTimeoutMs: '3000000' },
          hint: '智谱 Coding Plan 国内 · ANTHROPIC_AUTH_TOKEN · 主/Fable/Opus glm-5.4[1M] · Sonnet/Haiku/SmallFast/Subagent glm-5.3-flash[1M]',
        },
        codex: {
          baseUrl: 'https://open.bigmodel.cn/api/v1',
          defaultModel: 'glm-5.4',
          models: ['glm-5.4', 'glm-5.3', 'glm-5.3-flash'],
          providerId: 'glm',
          codexWireApi: 'responses',
          defaultSubagentModel: 'glm-5.3-flash',
          hint: '智谱 Coding Plan 国内 · wire_api=responses · GLM 主机自动 web_search=disabled',
        },
        pi: {
          baseUrl: '',
          defaultModel: 'glm-5.4',
          models: ['glm-5.4', 'glm-5.3', 'glm-5.3-flash'],
          providerId: 'zai-coding-cn',
          piNativeBuiltin: true,
          piExclusiveProvider: false,
          defaultSubagentModel: 'glm-5.3-flash',
          hint: 'Pi 原生内置 zai-coding-cn（智谱 Coding 国内默认端点）· 只写 auth.json + settings.json，models.json 零写入（模型/思考档位由 Pi 内置目录维护）',
        },
        generic: {
          baseUrl: 'https://open.bigmodel.cn/api/coding/paas/v4',
          defaultModel: 'glm-5.3',
          models: ['glm-5.3', 'glm-5.3-flash', 'glm-5.4'],
          defaultSubagentModel: 'glm-5.3-flash',
        },
      },
      {
        id: 'coding-global',
        label: 'Coding Plan 国际',
        claude: {
          baseUrl: 'https://api.z.ai/api/anthropic',
          defaultModel: 'glm-5.4[1M]',
          claudeModelSlot: 'glm-5.4[1M]',
          claudeSonnetModel: 'glm-5.3-flash[1M]',
          claudeFableModel: 'glm-5.4[1M]',
          defaultSubagentModel: 'glm-5.3-flash[1M]',
          claudeAuthMode: 'auth_token',
          claudeExtraOptions: { claudeTimeoutMs: '3000000' },
          hint: '智谱 Coding Plan 国际 (Z.ai) · ANTHROPIC_AUTH_TOKEN · 主/Fable/Opus glm-5.4[1M] · Sonnet/Haiku/SmallFast/Subagent glm-5.3-flash[1M]',
        },
        codex: {
          baseUrl: 'https://api.z.ai/api/v1',
          defaultModel: 'glm-5.4',
          models: ['glm-5.4', 'glm-5.3', 'glm-5.3-flash'],
          providerId: 'glm',
          codexWireApi: 'responses',
          defaultSubagentModel: 'glm-5.3-flash',
          hint: '智谱 Coding Plan 国际 · wire_api=responses · Z.ai 主机自动 web_search=disabled',
        },
        pi: {
          baseUrl: '',
          defaultModel: 'glm-5.4',
          models: ['glm-5.4', 'glm-5.3', 'glm-5.3-flash'],
          providerId: 'zai',
          piNativeBuiltin: true,
          piExclusiveProvider: false,
          defaultSubagentModel: 'glm-5.3-flash',
          hint: 'Pi 原生内置 zai（智谱 Coding 国际 Z.ai 默认端点）· 只写 auth.json + settings.json，models.json 零写入（模型/思考档位由 Pi 内置目录维护）',
        },
        generic: {
          baseUrl: 'https://api.z.ai/api/coding/paas/v4',
          defaultModel: 'glm-5.3',
          models: ['glm-5.3', 'glm-5.3-flash', 'glm-5.4'],
          defaultSubagentModel: 'glm-5.3-flash',
        },
      },
      {
        id: 'paas-cn',
        label: '按量 PaaS 国内',
        hidden: true,
        billingNote: '标准按量计费（非 Coding Plan 套餐）',
        claude: {
          baseUrl: 'https://open.bigmodel.cn/api/anthropic',
          defaultModel: 'glm-5.4[1M]',
          claudeModelSlot: 'glm-5.4[1M]',
          claudeSonnetModel: 'glm-5.3-flash[1M]',
          claudeFableModel: 'glm-5.4[1M]',
          defaultSubagentModel: 'glm-5.3-flash[1M]',
          claudeAuthMode: 'auth_token',
          claudeExtraOptions: { claudeTimeoutMs: '3000000' },
          hint: '智谱按量 PaaS 国内 · ANTHROPIC_AUTH_TOKEN · 主/Fable/Opus glm-5.4[1M] · Sonnet/Haiku/SmallFast/Subagent glm-5.3-flash[1M]',
        },
        codex: {
          baseUrl: 'https://open.bigmodel.cn/api/v1',
          defaultModel: 'glm-5.4',
          models: ['glm-5.4', 'glm-5.3', 'glm-5.3-flash'],
          providerId: 'glm',
          codexWireApi: 'responses',
          defaultSubagentModel: 'glm-5.3-flash',
          hint: '智谱按量 PaaS 国内 · wire_api=responses · GLM 主机自动 web_search=disabled',
        },
        pi: {
          baseUrl: 'https://open.bigmodel.cn/api/paas/v4',
          defaultModel: 'glm-5.4',
          models: ['glm-5.4', 'glm-5.3', 'glm-5.3-flash'],
          providerId: 'zhipu',
          piNativeBuiltin: false,
          piExclusiveProvider: false,
          piDisplayName: 'Zhipu GLM',
          defaultSubagentModel: 'glm-5.3-flash',
          hint: 'Pi 自定义 provider zhipu（按量 PaaS 端点）· 与其他厂商 auth.json 键共存，模型能力随卡落盘 models.json',
        },
        generic: {
          baseUrl: 'https://open.bigmodel.cn/api/paas/v4',
          defaultModel: 'glm-5.3',
          models: ['glm-5.3', 'glm-5.3-flash', 'glm-5.4'],
          defaultSubagentModel: 'glm-5.3-flash',
        },
      },
      {
        id: 'paas-global',
        label: '按量 PaaS 国际',
        hidden: true,
        billingNote: '标准按量计费（非 Coding Plan 套餐）',
        claude: {
          baseUrl: 'https://api.z.ai/api/anthropic',
          defaultModel: 'glm-5.4[1M]',
          claudeModelSlot: 'glm-5.4[1M]',
          claudeSonnetModel: 'glm-5.3-flash[1M]',
          claudeFableModel: 'glm-5.4[1M]',
          defaultSubagentModel: 'glm-5.3-flash[1M]',
          claudeAuthMode: 'auth_token',
          claudeExtraOptions: { claudeTimeoutMs: '3000000' },
          hint: '智谱按量 PaaS 国际 (Z.ai) · ANTHROPIC_AUTH_TOKEN · 主/Fable/Opus glm-5.4[1M] · Sonnet/Haiku/SmallFast/Subagent glm-5.3-flash[1M]',
        },
        codex: {
          baseUrl: 'https://api.z.ai/api/v1',
          defaultModel: 'glm-5.4',
          models: ['glm-5.4', 'glm-5.3', 'glm-5.3-flash'],
          providerId: 'glm',
          codexWireApi: 'responses',
          defaultSubagentModel: 'glm-5.3-flash',
          hint: '智谱按量 PaaS 国际 · wire_api=responses · Z.ai 主机自动 web_search=disabled',
        },
        pi: {
          baseUrl: 'https://api.z.ai/api/paas/v4',
          defaultModel: 'glm-5.4',
          models: ['glm-5.4', 'glm-5.3', 'glm-5.3-flash'],
          providerId: 'zhipu',
          piNativeBuiltin: false,
          piExclusiveProvider: false,
          piDisplayName: 'Zhipu GLM',
          defaultSubagentModel: 'glm-5.3-flash',
          hint: 'Pi 自定义 provider zhipu（按量 PaaS 端点）· 与其他厂商 auth.json 键共存，模型能力随卡落盘 models.json',
        },
        generic: {
          baseUrl: 'https://api.z.ai/api/paas/v4',
          defaultModel: 'glm-5.3',
          models: ['glm-5.3', 'glm-5.3-flash', 'glm-5.4'],
          defaultSubagentModel: 'glm-5.3-flash',
        },
      },
    ],
  },

  // ==========================================================================
  // 2. 月之暗面 Kimi（Coding Plan 纯净套餐：国内/国际，不含按量 PAYG）
  // ==========================================================================
  {
    id: 'kimi',
    label: '月之暗面 Kimi',
    shortLabel: 'Kimi',
    description: 'Kimi Coding Plan 套餐直连（国内/国际一键切换；默认内置真实短模型 ID 与兼容参数，如需试用按量可在预设内自行改 Base URL）',
    apiKeyPlaceholder: 'sk-kimi-...',
    dotClass: 'bg-cyan-500',
    accentClass:
      'border-cyan-500/30 hover:border-cyan-500/60 dark:border-cyan-400/25 dark:hover:border-cyan-400/55',
    pinned: true,
    models: [
      KIMI_CODING_K3_META,
      KIMI_CODING_K3_256K_META,
      KIMI_CODING_K31_PRO_META,
      KIMI_CODING_K31_PRO_HS_META,
      KIMI_FOR_CODING_META,
      KIMI_FOR_CODING_HS_META,
    ],
    variants: [
      {
        id: 'coding-cn',
        label: 'Coding Plan',
        claude: {
          baseUrl: 'https://api.kimi.com/coding/',
          defaultModel: 'kimi-for-coding',
          defaultSubagentModel: 'k3',
          claudeAuthMode: 'auth_token',
          claudeExtraOptions: {
            claudeMaxContextTokens: '262144',
            claudeAutoCompactWindow: '262144',
          },
          hint: 'Kimi Coding 国内 · 四槽 kimi-for-coding · 262144 上下文/自动压缩窗口',
        },
        codex: {
          baseUrl: 'https://api.kimi.com/coding/v1',
          defaultModel: 'kimi-for-coding',
          models: ['kimi-for-coding', 'k3.1-pro', 'k3'],
          providerId: 'kimi',
          codexWireApi: 'responses',
          defaultSubagentModel: 'k3',
          hint: 'Kimi Coding 国内 · wire_api=responses · kimi-for-coding / k3.1-pro / k3',
        },
        pi: {
          baseUrl: '',
          defaultModel: 'kimi-for-coding',
          models: ['kimi-for-coding', 'kimi-for-coding-highspeed', 'k3.1-pro', 'k3.1-pro-highspeed', 'k3', 'k3-256k'],
          providerId: 'kimi-coding',
          piNativeBuiltin: true,
          piExclusiveProvider: false,
          defaultSubagentModel: 'k3',
          hint: 'Pi 原生内置 kimi-coding（Coding 国内默认端点）· 只写 auth.json + settings.json，models.json 零写入（模型/compat 由 Pi 内置目录维护）',
        },
        generic: {
          baseUrl: 'https://api.kimi.com/coding/v1',
          providerId: 'kimi',
          defaultModel: 'kimi-for-coding',
          models: ['kimi-for-coding', 'kimi-for-coding-highspeed', 'k3.1-pro', 'k3.1-pro-highspeed', 'k3', 'k3-256k'],
          defaultSubagentModel: 'k3',
        },
      },
      {
        id: 'coding-global',
        label: 'Coding Plan 国际',
        hidden: true,
        claude: {
          baseUrl: 'https://api.kimi.ai/coding/',
          defaultModel: 'kimi-for-coding',
          defaultSubagentModel: 'k3',
          claudeAuthMode: 'auth_token',
          claudeExtraOptions: {
            claudeMaxContextTokens: '262144',
            claudeAutoCompactWindow: '262144',
          },
          hint: 'Kimi Coding 国际 · 四槽 kimi-for-coding · 262144 上下文/自动压缩窗口',
        },
        codex: {
          baseUrl: 'https://api.kimi.ai/coding/v1',
          defaultModel: 'kimi-for-coding',
          models: ['kimi-for-coding', 'k3.1-pro', 'k3'],
          providerId: 'kimi',
          codexWireApi: 'responses',
          defaultSubagentModel: 'k3',
          hint: 'Kimi Coding 国际 · wire_api=responses · kimi-for-coding / k3.1-pro / k3',
        },
        pi: {
          baseUrl: '',
          defaultModel: 'kimi-for-coding',
          models: ['kimi-for-coding', 'kimi-for-coding-highspeed', 'k3.1-pro', 'k3.1-pro-highspeed', 'k3', 'k3-256k'],
          providerId: 'kimi-coding',
          piNativeBuiltin: true,
          piExclusiveProvider: false,
          defaultSubagentModel: 'k3',
          hint: 'Pi 原生内置 kimi-coding（Coding 国内默认端点）· 只写 auth.json + settings.json，models.json 零写入（模型/compat 由 Pi 内置目录维护）',
        },
        generic: {
          baseUrl: 'https://api.kimi.ai/coding/v1',
          providerId: 'kimi',
          defaultModel: 'kimi-for-coding',
          models: ['kimi-for-coding', 'kimi-for-coding-highspeed', 'k3.1-pro', 'k3.1-pro-highspeed', 'k3', 'k3-256k'],
          defaultSubagentModel: 'k3',
        },
      },
    ],
  },

  // ==========================================================================
  // 3. DeepSeek（官方直连：Anthropic 兼容 / Responses / OpenAI 兼容 / Pi 原生）
  // ==========================================================================
  {
    id: 'deepseek',
    label: 'DeepSeek',
    shortLabel: 'DeepSeek',
    description: 'DeepSeek 官方端点，自动按平台适配 Anthropic / Responses / OpenAI 协议',
    apiKeyPlaceholder: 'sk-...',
    dotClass: 'bg-blue-500',
    accentClass:
      'border-blue-500/30 hover:border-blue-500/60 dark:border-blue-400/25 dark:hover:border-blue-400/55',
    pinned: true,
    models: [DEEPSEEK_FLASH_META, DEEPSEEK_V4_PRO_META],
    variants: [
      {
        id: 'official',
        label: '官方直连',
        claude: {
          baseUrl: 'https://api.deepseek.com/anthropic',
          defaultModel: 'deepseek-flash[1m]',
          defaultSubagentModel: 'deepseek-flash',
          claudeAuthMode: 'auth_token',
          modelsUrlOverride: 'https://api.deepseek.com/models',
          hint: 'DeepSeek Anthropic 兼容端点 · 四槽 deepseek-flash[1m] · 拉模走 /models 覆盖',
        },
        codex: {
          baseUrl: 'https://api.deepseek.com',
          defaultModel: 'deepseek-flash',
          providerId: 'deepseek',
          codexWireApi: 'responses',
          defaultSubagentModel: 'deepseek-flash',
          hint: 'DeepSeek 官方根端点 · wire_api=responses · deepseek-flash',
        },
        pi: {
          baseUrl: '',
          defaultModel: 'deepseek-flash',
          models: ['deepseek-flash', 'deepseek-v4-pro'],
          providerId: 'deepseek',
          piNativeBuiltin: true,
          piExclusiveProvider: false,
          defaultSubagentModel: 'deepseek-flash',
          hint: 'Pi 原生内置 deepseek（官方根端点即默认端点）· 只写 auth.json + settings.json，models.json 零写入（模型/思考档位由 Pi 内置目录维护）',
        },
        generic: {
          baseUrl: 'https://api.deepseek.com/v1',
          defaultModel: 'deepseek-flash',
          models: ['deepseek-flash', 'deepseek-v4-pro'],
          defaultSubagentModel: 'deepseek-flash',
          hint: 'DeepSeek OpenAI /v1 兼容端点 · deepseek-flash',
        },
      },
    ],
  },

  // ==========================================================================
  // 4. OpenCode Go（仅 Go 订阅套餐，不收按量 Zen）
  // ==========================================================================
  {
    id: 'opencode',
    label: 'OpenCode Go',
    shortLabel: 'OpenCode Go',
    description: 'OpenCode Zen Go 订阅直连（仅订阅套餐，不提供按量 Zen）',
    apiKeyPlaceholder: 'OpenCode Zen 订阅密钥',
    dotClass: 'bg-orange-500',
    accentClass:
      'border-orange-500/30 hover:border-orange-500/60 dark:border-orange-400/25 dark:hover:border-orange-400/55',
    pinned: true,
    models: [
      // OpenCode Go Pi 保持多协议原生（piNativeBuiltin）：pi.rs 的 models.json
      // 跳过门禁要求 builtinInherit 标记条目过滤后 explicit_models 为空，故此处
      // 保留继承标记副本；智谱 Coding / Kimi Coding / DeepSeek 的 Pi 侧 provider
      // 亦已改为原生内置（apiPresets 对原生绑定统一补 builtinInherit）。
      { ...GLM_53_META, builtinInherit: true },
      { ...GLM_53_FLASH_META, builtinInherit: true },
      { ...KIMI_K31_PRO_META, builtinInherit: true },
      { ...DEEPSEEK_V41_FLASH_META, builtinInherit: true },
    ],
    variants: [
      {
        id: 'go',
        label: 'OpenCode Go 订阅',
        billingNote: '仅 OpenCode Go 订阅套餐（不提供按量 Zen）',
        claude: {
          baseUrl: 'https://opencode.ai/zen/go',
          defaultModel: 'deepseek-v4.1-flash[1m]',
          defaultSubagentModel: 'glm-5.3-flash',
          claudeAuthMode: 'api_key',
          hint: 'OpenCode Go · 强制 ANTHROPIC_API_KEY（claudeAuthMode=api_key）· 四槽 deepseek-v4.1-flash[1m]',
          compatNotice:
            'OpenCode Go 端点走 /zen/go 强制 ANTHROPIC_API_KEY 鉴权（claudeAuthMode=api_key），请填入 Zen 订阅密钥。',
        },
        codex: {
          baseUrl: 'https://opencode.ai/zen/go/v1',
          defaultModel: 'deepseek-v4.1-flash',
          providerId: 'opencode-go',
          codexWireApi: 'responses',
          defaultSubagentModel: 'glm-5.3-flash',
          hint: 'OpenCode Go /zen/go/v1 · wire_api=responses · deepseek-v4.1-flash',
          compatNotice:
            'Codex 0.173+ 已移除 wire_api = "chat"；OpenCode Go 支持 /zen/go/v1/responses（wire_api = "responses"）。',
        },
        pi: {
          baseUrl: '',
          defaultModel: 'deepseek-v4.1-flash',
          models: ['glm-5.3', 'glm-5.3-flash', 'kimi-k3.1-pro', 'deepseek-v4.1-flash'],
          providerId: 'opencode-go',
          piNativeBuiltin: true,
          piExclusiveProvider: false,
          defaultSubagentModel: 'glm-5.3-flash',
          hint: 'Pi 原生内置 opencode-go（默认端点含 /zen/go/v1、/zen/go、/inference/go 兼容）· 只写 auth.json + settings.json 保全多协议路由',
        },
        generic: {
          baseUrl: 'https://opencode.ai/zen/go/v1',
          defaultModel: 'deepseek-v4.1-flash',
          models: ['glm-5.3', 'glm-5.3-flash', 'kimi-k3.1-pro', 'deepseek-v4.1-flash'],
          defaultSubagentModel: 'glm-5.3-flash',
          hint: 'OpenCode Go /zen/go/v1（OpenAI 兼容）',
        },
      },
    ],
  },

  // ==========================================================================
  // 5. 火山引擎（Agent Plan / Coding Plan / 方舟按量 三套端点独立计费）
  // ==========================================================================
  {
    id: 'volcengine',
    label: '火山引擎',
    shortLabel: '火山引擎',
    description: '火山方舟 Agent Plan / Coding Plan / 按量 PAYG 三套独立计费端点',
    apiKeyPlaceholder: 'ark-...',
    dotClass: 'bg-indigo-500',
    accentClass:
      'border-indigo-500/30 hover:border-indigo-500/60 dark:border-indigo-400/25 dark:hover:border-indigo-400/55',
    pinned: true,
    models: [
      DOUBAO_PRO_META,
      DOUBAO_LITE_META,
      {
        id: 'doubao-seed-2-1-pro-260915',
        reasoning: true,
        input: ['text', 'image'],
        contextWindow: 1024000,
        maxTokens: 256000,
        thinkingLevelMap: LEVELS_DOUBAO,
      },
      {
        id: 'doubao-seed-2-1-lite-260915',
        reasoning: true,
        input: ['text', 'image'],
        contextWindow: 1024000,
        maxTokens: 65536,
        thinkingLevelMap: LEVELS_DOUBAO,
      },
      ARK_CODE_LATEST_META,
    ],
    variants: [
      {
        id: 'agent-plan',
        label: 'Agent Plan',
        billingNote:
          'Agent Plan (/api/plan) 与 Coding Plan、方舟按量 (/api/v3) 各自独立计费，请勿混用套餐额度',
        claude: {
          baseUrl: 'https://ark.cn-beijing.volces.com/api/plan',
          defaultModel: 'ark-code-latest',
          defaultSubagentModel: 'doubao-seed-2.1-lite',
          claudeAuthMode: 'auth_token',
          hint: '火山 Agent Plan (/api/plan) · 独立计费 · 四槽 ark-code-latest',
        },
        codex: {
          baseUrl: 'https://ark.cn-beijing.volces.com/api/plan/v3',
          defaultModel: 'ark-code-latest',
          models: ['ark-code-latest', 'doubao-seed-2.1-pro', 'doubao-seed-2.1-lite'],
          providerId: 'volcengine',
          codexWireApi: 'responses',
          defaultSubagentModel: 'doubao-seed-2.1-lite',
          hint: '火山 Agent Plan /api/plan/v3 · wire_api=responses · 独立计费',
        },
        pi: {
          baseUrl: 'https://ark.cn-beijing.volces.com/api/plan/v3',
          defaultModel: 'ark-code-latest',
          models: ['ark-code-latest', 'doubao-seed-2.1-pro', 'doubao-seed-2.1-lite'],
          providerId: 'volcengine',
          defaultSubagentModel: 'doubao-seed-2.1-lite',
          hint: 'Pi 原生 volcengine provider (/api/plan/v3) · 模型能力完整落盘 models.json',
        },
        generic: {
          baseUrl: 'https://ark.cn-beijing.volces.com/api/plan/v3',
          defaultModel: 'ark-code-latest',
          models: ['ark-code-latest', 'doubao-seed-2.1-pro', 'doubao-seed-2.1-lite'],
          defaultSubagentModel: 'doubao-seed-2.1-lite',
          hint: '火山 Agent Plan /api/plan/v3 · 独立计费',
        },
      },
      {
        id: 'coding-plan',
        label: 'Coding Plan',
        billingNote:
          'Coding Plan (/api/coding) 与 Agent Plan、方舟按量 (/api/v3) 各自独立计费，请勿混用套餐额度',
        claude: {
          baseUrl: 'https://ark.cn-beijing.volces.com/api/coding',
          defaultModel: 'ark-code-latest',
          defaultSubagentModel: 'doubao-seed-2.1-lite',
          claudeAuthMode: 'auth_token',
          hint: '火山 Coding Plan (/api/coding) · 独立计费 · 四槽 ark-code-latest',
        },
        codex: {
          baseUrl: 'https://ark.cn-beijing.volces.com/api/coding/v3',
          defaultModel: 'ark-code-latest',
          models: ['ark-code-latest', 'doubao-seed-2.1-pro', 'doubao-seed-2.1-lite'],
          providerId: 'volcengine',
          codexWireApi: 'responses',
          defaultSubagentModel: 'doubao-seed-2.1-lite',
          hint: '火山 Coding Plan /api/coding/v3 · wire_api=responses · 独立计费',
        },
        pi: {
          baseUrl: 'https://ark.cn-beijing.volces.com/api/coding/v3',
          defaultModel: 'ark-code-latest',
          models: ['ark-code-latest', 'doubao-seed-2.1-pro', 'doubao-seed-2.1-lite'],
          providerId: 'volcengine',
          defaultSubagentModel: 'doubao-seed-2.1-lite',
          hint: 'Pi 原生 volcengine provider (/api/coding/v3) · 模型能力完整落盘 models.json',
        },
        generic: {
          baseUrl: 'https://ark.cn-beijing.volces.com/api/coding/v3',
          defaultModel: 'ark-code-latest',
          models: ['ark-code-latest', 'doubao-seed-2.1-pro', 'doubao-seed-2.1-lite'],
          defaultSubagentModel: 'doubao-seed-2.1-lite',
          hint: '火山 Coding Plan /api/coding/v3 · 独立计费',
        },
      },
      {
        id: 'payg',
        label: '方舟按量 PAYG',
        hidden: true,
        billingNote:
          '方舟按量 (/api/v3, /api/compatible) 与 Agent Plan、Coding Plan 各自独立计费，请勿混用套餐额度',
        claude: {
          baseUrl: 'https://ark.cn-beijing.volces.com/api/compatible',
          defaultModel: 'doubao-seed-2-1-pro-260915',
          defaultSubagentModel: 'doubao-seed-2-1-lite-260915',
          claudeAuthMode: 'auth_token',
          hint: '火山方舟按量 (/api/compatible) · 独立计费 · doubao-seed-2-1-pro-260915',
        },
        codex: {
          baseUrl: 'https://ark.cn-beijing.volces.com/api/v3',
          defaultModel: 'doubao-seed-2-1-pro-260915',
          models: ['doubao-seed-2-1-pro-260915', 'doubao-seed-2-1-lite-260915'],
          providerId: 'volcengine',
          codexWireApi: 'responses',
          defaultSubagentModel: 'doubao-seed-2-1-lite-260915',
          hint: '火山方舟按量 /api/v3 · wire_api=responses · 独立计费',
        },
        pi: {
          baseUrl: 'https://ark.cn-beijing.volces.com/api/v3',
          defaultModel: 'doubao-seed-2-1-pro-260915',
          models: ['doubao-seed-2-1-pro-260915', 'doubao-seed-2-1-lite-260915'],
          providerId: 'volcengine',
          defaultSubagentModel: 'doubao-seed-2-1-lite-260915',
          hint: 'Pi 原生 volcengine provider (/api/v3) · 模型能力完整落盘 models.json',
        },
        generic: {
          baseUrl: 'https://ark.cn-beijing.volces.com/api/v3',
          defaultModel: 'doubao-seed-2-1-pro-260915',
          models: ['doubao-seed-2-1-pro-260915', 'doubao-seed-2-1-lite-260915'],
          defaultSubagentModel: 'doubao-seed-2-1-lite-260915',
          hint: '火山方舟按量 /api/v3 · 独立计费',
        },
      },
    ],
  },

  // ==========================================================================
  // 6. Command Code（GOAT 及以上套餐，仅支持 Claude / Codex）
  // ==========================================================================
  { id: 'commandcode', label: 'Command Code', shortLabel: 'Command Code', description: 'Command Code 供应商端点（GOAT 及以上套餐，仅支持 Claude / Codex）', apiKeyPlaceholder: 'user_...', dotClass: 'bg-sky-500', accentClass: 'border-sky-300 dark:border-sky-700', pinned: true, models: [{ id: 'deepseek/deepseek-v4.1-flash' }], variants: [{ id: 'goat', label: 'GOAT 及以上', claude: { baseUrl: 'https://api.commandcode.ai/provider', defaultModel: 'deepseek/deepseek-v4.1-flash', defaultSubagentModel: 'deepseek/deepseek-v4.1-flash', models: ['deepseek/deepseek-v4.1-flash'], claudeAuthMode: 'auth_token', hint: 'Command Code Anthropic 端点 (/provider) · GOAT 及以上 · 全槽位默认 deepseek/deepseek-v4.1-flash' }, codex: { baseUrl: 'https://api.commandcode.ai/provider/v1', defaultModel: 'deepseek/deepseek-v4.1-flash', defaultSubagentModel: 'deepseek/deepseek-v4.1-flash', models: ['deepseek/deepseek-v4.1-flash'], providerId: 'commandcode', codexWireApi: 'responses', hint: 'Command Code Responses 端点 (/provider/v1) · wire_api=responses · GOAT 及以上' } }] },

  // ==========================================================================
  // 7. 自定义（空模板手填，兼容所有 supportsApiPreset 平台）
  // ==========================================================================
  {
    id: 'custom',
    label: '自定义兼容端点',
    shortLabel: '自定义',
    description: '清空预设，手动配置自定义 Base URL 与协议参数（含 Gemini / Grok / Antigravity）',
    apiKeyPlaceholder: '输入对应平台 API Key',
    dotClass: 'bg-slate-400',
    accentClass: 'border-slate-300 dark:border-slate-700',
    pinned: false,
    models: [],
    variants: [
      {
        id: 'manual',
        label: '手动配置',
        claude: {
          baseUrl: '',
          defaultModel: '',
          claudeAuthMode: 'auth_token',
        },
        codex: {
          baseUrl: '',
          defaultModel: '',
          providerId: 'custom',
          codexWireApi: 'responses',
        },
        pi: {
          baseUrl: '',
          defaultModel: '',
          providerId: 'custom',
        },
        generic: {
          baseUrl: '',
          defaultModel: '',
        },
      },
    ],
  },
];
