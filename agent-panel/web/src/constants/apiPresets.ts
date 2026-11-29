import type {
  AgentKind,
  CodexCatalogModelConfig,
  PiModelConfig,
  ThinkingLevelKey,
} from '../types/api';
import { CODEX_REASONING_LEVELS } from '../types/api';
import {
  PI_NATIVE_BUILTIN_DEFAULT_BASE_URLS,
  PI_NATIVE_BUILTIN_IDS,
  VENDOR_PRESETS,
  type VendorGroupBinding,
  type VendorModelMeta,
  type VendorPreset,
  type VendorPresetId,
  type VendorProtocolGroup,
  type VendorVariant,
} from './vendorRegistry';

export type PresetVendor = VendorPresetId;

export interface ResolvedPresetValues {
  presetId: string;
  baseUrl: string;
  model: string;
  endpointCandidates: string[];
  endpointLabels?: Record<string, string | undefined>;
  apiKeyPlaceholder: string;
  protocolBadge: string;
  hint: string;
  compatNotice?: string;
  /** 拉模探测 URL 覆盖（透传后端 TestEndpointRequest.modelsUrlOverride） */
  modelsUrlOverride?: string;
  providerOptions: Record<string, string>;
}

export interface RichApiPreset {
  id: VendorPresetId;
  vendor: PresetVendor;
  label: string;
  shortLabel: string;
  pinned: boolean;
  dotClass: string;
  accentClass: string;
  description: string;
  apiKeyPlaceholder: string;
  resolveForAgent: (agent: AgentKind) => ResolvedPresetValues;
}

export interface MaskedConfigPreview {
  targetFile: string;
  secondaryFile?: string;
  format: 'json' | 'toml';
  content: string;
}

export interface MaskedConfigPreviewInput {
  apiKey?: string;
  baseUrl?: string;
  model?: string;
  providerOptions?: Record<string, string>;
  extraEnv?: Record<string, string>;
  hasSavedApiKey?: boolean;
}

/** Claude 1M 长上下文标记（对齐 cc-switch useModelState.ts） */
export const CLAUDE_ONE_M_MARKER = '[1M]';

/** 大小写不敏感匹配模型 id 尾部 `[1m]` 标记 */
export function hasClaudeOneMMarker(model?: string | null): boolean {
  return /\[1m\]$/i.test((model ?? '').trim());
}

/** 剥离模型 id 尾部 `[1m]` 标记（大小写不敏感），返回裸模型名 */
export function stripClaudeOneMMarker(model?: string | null): string {
  return (model ?? '').trim().replace(/\[1m\]$/i, '');
}

/** 追加/移除模型 id 尾部 `[1M]` 标记（供前端逐槽位独立复选框编辑使用） */
export function setClaudeOneMMarker(
  model: string | null | undefined,
  enabled: boolean,
): string {
  const bare = stripClaudeOneMMarker(model);
  return enabled ? `${bare}${CLAUDE_ONE_M_MARKER}` : bare;
}

/** 目标 Agent → 协议分组（决定端点形态与 providerOptions） */
function agentProtocolGroup(agent: AgentKind): VendorProtocolGroup {
  if (agent === 'claude') return 'claude';
  if (agent === 'codex') return 'codex';
  if (agent === 'pi' || agent === 'omp') return 'pi';
  return 'generic';
}

function defaultProtocolBadge(
  group: VendorProtocolGroup,
  binding: VendorGroupBinding,
): string {
  if (group === 'claude') return 'Anthropic 兼容';
  if (group === 'codex') {
    return (binding.codexWireApi ?? 'responses') === 'responses'
      ? 'Responses API'
      : 'Chat API';
  }
  if (group === 'pi') {
    return binding.piNativeBuiltin ? 'Pi 原生内置' : 'OpenAI 兼容';
  }
  return 'OpenAI 兼容';
}

function bindingHint(
  variant: VendorVariant,
  binding: VendorGroupBinding,
  vendor: VendorPreset,
): string {
  if (binding.hint) return binding.hint;
  const parts = [variant.label, variant.billingNote].filter(Boolean);
  return parts.length > 0 ? parts.join(' · ') : vendor.description;
}

/** agent → providerOptions 逐模型能力 JSON 键（与 ModelCapabilitiesEditor.configsKeyForAgent 一致） */
function configsKeyOf(
  agent: AgentKind,
): 'piModelConfigs' | 'opencodeModelConfigs' | 'kimiModelConfigs' | 'copilotModelConfigs' | null {
  if (agent === 'pi' || agent === 'omp') return 'piModelConfigs';
  if (agent === 'opencode') return 'opencodeModelConfigs';
  if (agent === 'kimi') return 'kimiModelConfigs';
  if (agent === 'copilot') return 'copilotModelConfigs';
  return null;
}

/**
 * VendorModelMeta → *ModelConfigs JSON 数组项。
 * 键形与 ModelCapabilitiesEditor.serializeModelConfigs 对齐，保证
 * 预设自带的能力元数据与逐模型编辑器改写后的落盘形态一致。
 */
function presetModelConfigEntry(
  agent: AgentKind,
  id: string,
  meta: VendorModelMeta | undefined,
): Record<string, unknown> {
  const entry: Record<string, unknown> = { id: id.trim() };
  const name = meta?.name?.trim();
  if (name) entry.name = name;
  if (typeof meta?.reasoning === 'boolean') entry.reasoning = meta.reasoning;
  const isPiFamily = agent === 'pi' || agent === 'omp';
  if (meta?.input && meta.input.length > 0) {
    entry.input = [...meta.input];
  } else if (isPiFamily || agent === 'opencode') {
    // pi/omp/opencode 保底 ['text']，绝不省掉 text
    entry.input = ['text'];
  }
  if (typeof meta?.contextWindow === 'number') {
    entry.contextWindow = meta.contextWindow;
  }
  if (typeof meta?.maxTokens === 'number') entry.maxTokens = meta.maxTokens;
  if (isPiFamily) {
    if (meta?.builtinInherit) entry.builtinInherit = true;
    if (meta?.compat && Object.keys(meta.compat).length > 0) {
      entry.compat = { ...meta.compat };
    }
    if (
      meta?.thinkingLevelMap &&
      Object.keys(meta.thinkingLevelMap).length > 0
    ) {
      entry.thinkingLevelMap = { ...meta.thinkingLevelMap };
    }
  }
  if (agent === 'kimi') {
    // kimi.rs 读取 displayName / maxContextSize / capabilities；双写 canonical 键
    if (name) entry.displayName = name;
    if (typeof meta?.contextWindow === 'number') {
      entry.maxContextSize = meta.contextWindow;
    }
    if (meta?.reasoning === true) entry.capabilities = ['reasoning'];
  }
  if (agent === 'copilot') {
    // copilot.rs 读取 maxContextWindowTokens / maxOutputTokens
    if (typeof meta?.contextWindow === 'number') {
      entry.maxContextWindowTokens = meta.contextWindow;
    }
    if (typeof meta?.maxTokens === 'number') {
      entry.maxOutputTokens = meta.maxTokens;
    }
  }
  return entry;
}

/** ThinkingLevelKey 规范顺序（Codex 思考等级派生键序） */
const THINKING_LEVEL_ORDER: ThinkingLevelKey[] = [
  'off',
  'minimal',
  'low',
  'medium',
  'high',
  'xhigh',
  'max',
];

/**
 * VendorModelMeta → Codex 目录思考等级 + 默认档。
 * codexReasoningLevels 未填时按 thinkingLevelMap 非 null 值按规范顺序派生
 * （跳过 'none' 占位档），默认档取末位；codexDefaultReasoningLevel 显式声明时优先。
 */
function codexReasoningSpecOf(meta?: VendorModelMeta): {
  reasoningLevels: string[];
  defaultReasoningLevel: string;
} {
  const explicit = meta?.codexReasoningLevels;
  const levels =
    explicit && explicit.length > 0
      ? [...explicit]
      : THINKING_LEVEL_ORDER.map((key) => meta?.thinkingLevelMap?.[key]).filter(
          (v): v is string => typeof v === 'string' && v !== '' && v !== 'none',
        );
  const defaultLevel =
    meta?.codexDefaultReasoningLevel?.trim() ||
    (levels.length > 0 ? levels[levels.length - 1] : '');
  return { reasoningLevels: levels, defaultReasoningLevel: defaultLevel };
}

/** VendorModelMeta → CodexCatalogModelConfig（codexModelConfigs 数组项形态） */
function codexCatalogConfigEntry(
  models: VendorModelMeta[],
  id: string,
  bareModelId: string,
): CodexCatalogModelConfig {
  const meta = matchModelMeta(models, id, bareModelId);
  const entry: CodexCatalogModelConfig = { id };
  const displayName = meta?.name?.trim();
  if (displayName) entry.displayName = displayName;
  if (typeof meta?.contextWindow === 'number') {
    entry.contextWindow = meta.contextWindow;
  }
  if (meta?.input && meta.input.length > 0) entry.input = [...meta.input];
  const { reasoningLevels, defaultReasoningLevel } = codexReasoningSpecOf(meta);
  if (reasoningLevels.length > 0) entry.reasoningLevels = reasoningLevels;
  if (defaultReasoningLevel) entry.defaultReasoningLevel = defaultReasoningLevel;
  return entry;
}

/** 安全解析 codexModelConfigs JSON（CodexCatalogModelConfig 数组） */
function parseCodexCatalogConfigs(raw?: string): CodexCatalogModelConfig[] {
  if (!raw?.trim()) return [];
  try {
    const parsed: unknown = JSON.parse(raw);
    if (!Array.isArray(parsed)) return [];
    return parsed.filter(
      (item): item is CodexCatalogModelConfig =>
        typeof item === 'object' &&
        item !== null &&
        typeof (item as { id?: unknown }).id === 'string' &&
        (item as { id: string }).id.trim() !== '',
    );
  } catch {
    return [];
  }
}

/**
 * 按绑定端点生成该 agent 的 providerOptions。
 * Pi/OMP/OpenCode/Kimi/Copilot 同时写入对应 *ModelConfigs（含注册表完整
 * 模型能力元数据），保证任何调用路径都自带元数据而非裸 { id }。
 */
export function buildPresetProviderOptions(
  agent: AgentKind,
  vendor: VendorPreset,
  binding: VendorGroupBinding,
): Record<string, string> {
  const group = agentProtocolGroup(agent);
  const opts: Record<string, string> = { presetId: vendor.id };
  const models = binding.models ?? [];

  if (group === 'claude') {
    const slot = binding.claudeModelSlot ?? binding.defaultModel;
    const light = binding.defaultSubagentModel?.trim();
    const sonnet = binding.claudeSonnetModel?.trim() || slot;
    opts.claudeAuthMode = binding.claudeAuthMode ?? 'auth_token';
    if (sonnet) {
      opts.claudeSonnetModel = sonnet;
    }
    if (slot) {
      opts.claudeOpusModel = slot;
    }
    if (binding.claudeFableModel?.trim()) {
      opts.claudeFableModel = binding.claudeFableModel.trim();
    }
    if (light) {
      // Haiku/SmallFast/Subagent 统一走轻量档（defaultSubagentModel）
      opts.claudeHaikuModel = light;
      opts.claudeSmallFastModel = light;
      opts.claudeSubagentModel = light;
    }
    // 不再下发全局 claudeEnable1mSuffix；各槽位值显式自带 [1M]，后端原样透传
    opts.claudeDisableTelemetry = 'true';
    Object.assign(opts, binding.claudeExtraOptions ?? {});
  } else if (group === 'codex') {
    opts.codexModelProvider = binding.providerId ?? vendor.id;
    opts.codexWireApi = binding.codexWireApi ?? 'responses';
    if (binding.defaultSubagentModel?.trim()) {
      opts.codexSubagentModel = binding.defaultSubagentModel.trim();
    }
    // 自动生成 codexModelConfigs 目录 JSON（codex.rs 解析后写入
    // ~/.codex/agent-panel-model-catalog.json 并落盘 model_catalog_json）
    const explicitCodex = models.map((id) => id.trim()).filter(Boolean);
    const fallbackCodex = binding.defaultModel.trim()
      ? [binding.defaultModel.trim()]
      : [];
    const codexIds = explicitCodex.length > 0 ? explicitCodex : fallbackCodex;
    if (codexIds.length > 0) {
      opts.codexModelConfigs = JSON.stringify(
        Array.from(new Set(codexIds)).map((id) =>
          codexCatalogConfigEntry(vendor.models, id, id.replace(/\[[^\]]*\]$/, '')),
        ),
      );
    }
  } else if (group === 'pi') {
    opts.piProviderId = binding.providerId ?? vendor.id;
    opts.piApiProtocol = 'openai-completions';
    if (binding.piNativeBuiltin) {
      opts.piNativeBuiltin = 'true';
    }
    if (binding.piExclusiveProvider === true) {
      opts.piExclusiveProvider = 'true';
    } else if (binding.piNativeBuiltin) {
      // 048：原生内置预设显式落 piExclusiveProvider='false'（多厂商共存，
      // 绝不清理其他厂商键；后端仅认 'true' 才启用白名单清理）
      opts.piExclusiveProvider = 'false';
    }
    if (binding.piDisplayName) {
      opts.piDisplayName = binding.piDisplayName;
    }
    // 048：Pi 原生内置预设绝不产出 piExtraModels——后端把该键条目当本地覆写
    // 模型推入 explicit_models，会击穿原生内置 models.json 零写不变式；
    // 模型清单仅供 UI 展示（piModelConfigs 内一律带 builtinInherit）。
    if (models.length > 0 && !binding.piNativeBuiltin) {
      opts.piExtraModels = models.join(', ');
    }
    if (binding.defaultSubagentModel?.trim()) {
      opts.subagentModel = binding.defaultSubagentModel.trim();
    }
  } else if (agent === 'kimi') {
    opts.kimiProviderId = binding.providerId ?? 'moonshot';
    opts.kimiProviderType = 'openai_legacy';
  }
  if (agent === 'opencode' || agent === 'grok') {
    const light = binding.defaultSubagentModel?.trim();
    if (light) {
      if (agent === 'opencode') opts.opencodeSubagentModel = light;
      else opts.grokSubagentModel = light;
    }
  }

  if (binding.modelsUrlOverride) {
    opts.modelsUrlOverride = binding.modelsUrlOverride;
  }
  const configsKey = configsKeyOf(agent);
  if (configsKey) {
    const explicit = models.map((id) => id.trim()).filter(Boolean);
    const fallback = binding.defaultModel.trim() ? [binding.defaultModel.trim()] : [];
    const ids = explicit.length > 0 ? explicit : fallback;
    if (ids.length > 0) {
      opts[configsKey] = JSON.stringify(
        Array.from(new Set(ids)).map((id) => {
          const entry = presetModelConfigEntry(
            agent,
            id,
            matchModelMeta(vendor.models, id, id.replace(/\[[^\]]*\]$/, '')),
          );
          // 048：Pi 原生内置预设的模型清单一律继承官方内置目录（builtinInherit），
          // 绝不产出非继承条目把本地模型写进 models.json（与后端 pi.rs 零写门禁 1:1）
          if (group === 'pi' && binding.piNativeBuiltin) {
            entry.builtinInherit = true;
          }
          return entry;
        }),
      );
    }
  }
  return opts;
}

function deriveRichPreset(vendor: VendorPreset): RichApiPreset {
  return {
    id: vendor.id,
    vendor: vendor.id,
    label: vendor.label,
    shortLabel: vendor.shortLabel,
    pinned: vendor.pinned,
    dotClass: vendor.dotClass,
    accentClass: vendor.accentClass,
    description: vendor.description,
    apiKeyPlaceholder: vendor.apiKeyPlaceholder,
    resolveForAgent(agent): ResolvedPresetValues {
      const group = agentProtocolGroup(agent);
      const entries = vendor.variants
        .map((variant) => ({ variant, binding: variant[group] }))
        .filter(
          (entry): entry is { variant: VendorVariant; binding: VendorGroupBinding } =>
            Boolean(entry.binding),
        );
      const primary = entries[0];
      const binding =
        primary?.binding ??
        ({
          baseUrl: '',
          defaultModel: '',
        } as VendorGroupBinding);

      const endpointCandidates: string[] = [];
      const endpointLabels: Record<string, string> = {};
      for (const entry of entries) {
        const url = entry.binding.baseUrl.trim();
        if (!url || endpointCandidates.includes(url)) continue;
        endpointCandidates.push(url);
        endpointLabels[url] = entry.variant.label;
      }

      return {
        presetId: vendor.id,
        baseUrl: binding.baseUrl,
        model: binding.defaultModel,
        endpointCandidates,
        endpointLabels,
        apiKeyPlaceholder: vendor.apiKeyPlaceholder,
        protocolBadge:
          binding.protocolBadge ?? defaultProtocolBadge(group, binding),
        hint: bindingHint(primary?.variant ?? vendor.variants[0], binding, vendor),
        compatNotice: binding.compatNotice,
        modelsUrlOverride: binding.modelsUrlOverride,
        providerOptions: buildPresetProviderOptions(agent, vendor, binding),
      };
    },
  };
}

/** 前端统一 6 大预设卡片（智谱 GLM / Kimi / DeepSeek / OpenCode Go / 火山引擎 / 自定义） */
export const RICH_API_PRESETS: RichApiPreset[] = VENDOR_PRESETS.map(deriveRichPreset);

export const PINNED_API_PRESETS = RICH_API_PRESETS.filter((p) => p.pinned);
export const EXTENDED_API_PRESETS = RICH_API_PRESETS.filter((p) => !p.pinned);

export function findRichPreset(presetId?: string | null): RichApiPreset | undefined {
  if (!presetId) return undefined;
  return RICH_API_PRESETS.find((p) => p.id === presetId);
}

function normalizeBaseUrl(url?: string | null): string {
  return (url ?? '').trim().replace(/\/+$/, '');
}

function matchModelMeta(
  models: VendorModelMeta[],
  modelId: string,
  bareModelId: string,
): VendorModelMeta | undefined {
  return (
    models.find((m) => m.id === modelId) ??
    models.find((m) => m.id === bareModelId)
  );
}

/**
 * 按 (baseUrl, modelId) 在 6 大供应商注册表中查找已知模型能力元数据。
 * 供 S5 拉模自动补全使用：上游 modelDetails 一手元数据 > 本表 > 安全默认值。
 */
export function lookupKnownModelMeta(
  baseUrl?: string | null,
  modelId?: string | null,
): VendorModelMeta | undefined {
  const id = (modelId ?? '').trim();
  if (!id) return undefined;
  const bare = id.replace(/\[[^\]]*\]$/, '');
  const url = normalizeBaseUrl(baseUrl);

  if (url) {
    for (const vendor of VENDOR_PRESETS) {
      const matched = vendor.variants.some((variant) =>
        [
          variant.claude?.baseUrl,
          variant.codex?.baseUrl,
          variant.pi?.baseUrl,
          variant.generic?.baseUrl,
        ].some((candidate) => normalizeBaseUrl(candidate) === url),
      );
      if (matched) {
        const meta = matchModelMeta(vendor.models, id, bare);
        if (meta) return meta;
      }
    }
  }

  // 兜底：跨注册表按模型 id 唯一命中
  const hits = VENDOR_PRESETS.map((vendor) =>
    matchModelMeta(vendor.models, id, bare),
  ).filter((m): m is VendorModelMeta => Boolean(m));
  return hits.length === 1 ? hits[0] : undefined;
}

export function maskApiKey(apiKey?: string, hasSavedApiKey?: boolean): string {
  const trimmed = (apiKey ?? '').trim();
  if (!trimmed) {
    return hasSavedApiKey ? '<已保存加密密钥>' : '<未填写 API Key>';
  }
  if (trimmed.length <= 8) {
    const head = trimmed.slice(0, Math.min(2, trimmed.length));
    const tail = trimmed.length > 4 ? trimmed.slice(-2) : '';
    return `${head}****${tail}`;
  }
  return `${trimmed.slice(0, 5)}****${trimmed.slice(-4)}`;
}

function escapeTomlString(value: string): string {
  return value.replace(/\\/g, '\\\\').replace(/"/g, '\\"');
}

/** 与后端 claude.rs apply_1m_suffix_if_enabled 一致：claudeEnable1mSuffix 开启且未带 `[...]` 时追加 `[1M]`（旧数据兼容） */
function apply1mSuffixIfEnabled(raw: string, enabled: boolean): string {
  return enabled && !raw.includes('[') ? `${raw}[1M]` : raw;
}

/** Pi subagents.defaultModel 纯模型名（与 pi.rs rsplit_once('/') 一致：剥离 `<provider>/` 前缀） */
function piBareSubagentModel(raw: string): string {
  return raw.slice(raw.lastIndexOf('/') + 1).trim();
}

/** 安全解析逐模型能力 JSON（piModelConfigs / opencodeModelConfigs / kimiModelConfigs / copilotModelConfigs） */
function parseModelConfigs(raw?: string): PiModelConfig[] {
  if (!raw?.trim()) return [];
  try {
    const parsed: unknown = JSON.parse(raw);
    if (!Array.isArray(parsed)) return [];
    return parsed.filter(
      (item): item is PiModelConfig =>
        typeof item === 'object' &&
        item !== null &&
        typeof (item as { id?: unknown }).id === 'string' &&
        (item as { id: string }).id.trim() !== '',
    );
  } catch {
    return [];
  }
}

function hasThinkingLevelMap(
  map: PiModelConfig['thinkingLevelMap'],
): map is NonNullable<PiModelConfig['thinkingLevelMap']> {
  return Boolean(map) && Object.keys(map ?? {}).length > 0;
}

/** 逐模型能力 → Pi models.json 模型条目（严禁输出空 thinkingLevelMap；input 保底 ['text'] 绝不省掉 text） */
function piModelEntry(config: PiModelConfig): Record<string, unknown> {
  const entry: Record<string, unknown> = { id: config.id.trim() };
  if (config.name?.trim()) entry.name = config.name.trim();
  if (typeof config.reasoning === 'boolean') entry.reasoning = config.reasoning;
  entry.input = config.input && config.input.length > 0 ? config.input : ['text'];
  if (typeof config.contextWindow === 'number') {
    entry.contextWindow = config.contextWindow;
  }
  if (typeof config.maxTokens === 'number') entry.maxTokens = config.maxTokens;
  if (config.cost) entry.cost = config.cost;
  if (config.compat && Object.keys(config.compat).length > 0) {
    entry.compat = config.compat;
  }
  if (hasThinkingLevelMap(config.thinkingLevelMap)) {
    entry.thinkingLevelMap = config.thinkingLevelMap;
  }
  return entry;
}

/**
 * Pi 原生内置 provider（与 vendorRegistry PI_NATIVE_BUILTIN_IDS 同源引用）：
 * piNativeBuiltin === 'true' 且无非 builtinInherit 自定义模型时按端点分治——
 * 默认端点 ⇒ models.json 零写入（只预览 auth.json + settings.json，与后端
 * pi.rs 零写门禁 1:1）；非默认端点 ⇒ models.json 仅 {baseUrl, apiKey, api} 且无 models。
 * 智谱按量 PaaS（zhipu）/火山/自定义等非原生路径仍走完整 models.json 渲染。
 */

export function buildMaskedConfigPreview(
  agent: AgentKind,
  input: MaskedConfigPreviewInput,
): MaskedConfigPreview {
  const maskedKey = maskApiKey(input.apiKey, input.hasSavedApiKey);
  const hasCredential = Boolean(input.apiKey?.trim()) || Boolean(input.hasSavedApiKey);
  const baseUrl = (input.baseUrl ?? '').trim();
  const model = (input.model ?? '').trim();
  const opts = input.providerOptions ?? {};
  const extraEnv = input.extraEnv ?? {};

  if (agent === 'claude') {
    // 与 claude.rs collect_claude_env_pairs 100% 对齐：各槽位原样保留自身 [1M]
    // （旧数据 claudeEnable1mSuffix==="true" 仍兼容追加），四槽位 ANTHROPIC_DEFAULT_*_MODEL +
    // *_MODEL_NAME（优先自定义 claude<Slot>ModelName，否则去 [1m] 标记）、
    // ANTHROPIC_SMALL_FAST_MODEL 与 CLAUDE_CODE_SUBAGENT_MODEL。
    const enable1m = opts.claudeEnable1mSuffix?.trim().toLowerCase() === 'true';
    const env: Record<string, string> = {};
    if (opts.claudeAuthMode === 'api_key') {
      env.ANTHROPIC_API_KEY = maskedKey;
    } else {
      env.ANTHROPIC_AUTH_TOKEN = maskedKey;
    }
    if (baseUrl) env.ANTHROPIC_BASE_URL = baseUrl;
    if (model) env.ANTHROPIC_MODEL = apply1mSuffixIfEnabled(model, enable1m);
    const slotRows: Array<[string, string, string, string]> = [
      [
        'claudeHaikuModel',
        'claudeHaikuModelName',
        'ANTHROPIC_DEFAULT_HAIKU_MODEL',
        'ANTHROPIC_DEFAULT_HAIKU_MODEL_NAME',
      ],
      [
        'claudeSonnetModel',
        'claudeSonnetModelName',
        'ANTHROPIC_DEFAULT_SONNET_MODEL',
        'ANTHROPIC_DEFAULT_SONNET_MODEL_NAME',
      ],
      [
        'claudeOpusModel',
        'claudeOpusModelName',
        'ANTHROPIC_DEFAULT_OPUS_MODEL',
        'ANTHROPIC_DEFAULT_OPUS_MODEL_NAME',
      ],
      [
        'claudeFableModel',
        'claudeFableModelName',
        'ANTHROPIC_DEFAULT_FABLE_MODEL',
        'ANTHROPIC_DEFAULT_FABLE_MODEL_NAME',
      ],
    ];
    for (const [optKey, nameOptKey, slotEnv, nameEnv] of slotRows) {
      const slot = opts[optKey]?.trim();
      if (slot) {
        env[slotEnv] = apply1mSuffixIfEnabled(slot, enable1m);
        env[nameEnv] = opts[nameOptKey]?.trim() || stripClaudeOneMMarker(slot);
      }
    }
    if (opts.claudeSmallFastModel?.trim()) {
      env.ANTHROPIC_SMALL_FAST_MODEL = apply1mSuffixIfEnabled(
        opts.claudeSmallFastModel.trim(),
        enable1m,
      );
    }
    if (opts.claudeTimeoutMs?.trim()) {
      env.API_TIMEOUT_MS = opts.claudeTimeoutMs.trim();
    }
    if (opts.claudeMaxContextTokens?.trim()) {
      env.CLAUDE_CODE_MAX_CONTEXT_TOKENS = opts.claudeMaxContextTokens.trim();
    }
    if (opts.claudeAutoCompactWindow?.trim()) {
      env.CLAUDE_CODE_AUTO_COMPACT_WINDOW = opts.claudeAutoCompactWindow.trim();
    }
    // 子代理模型：claudeSubagentModel 优先，回退通用键 subagentModel（与 claude.rs 一致）
    const claudeSubagent =
      opts.claudeSubagentModel?.trim() || opts.subagentModel?.trim();
    if (claudeSubagent) {
      env.CLAUDE_CODE_SUBAGENT_MODEL = apply1mSuffixIfEnabled(claudeSubagent, enable1m);
    }
    if (opts.claudeDisableTelemetry === 'true') {
      env.CLAUDE_CODE_DISABLE_NONESSENTIAL_TRAFFIC = '1';
    }
    for (const [k, v] of Object.entries(extraEnv)) {
      if (k.trim()) env[k.trim()] = v;
    }
    return {
      targetFile: '~/.claude/settings.json',
      format: 'json',
      content: JSON.stringify({ env }, null, 2),
    };
  }

  if (agent === 'codex') {
    const providerId = opts.codexModelProvider?.trim() || 'custom';
    const wireApi = opts.codexWireApi?.trim() || 'responses';
    const envKey = opts.codexEnvKey?.trim() || 'OPENAI_API_KEY';
    const catalogConfigs = parseCodexCatalogConfigs(opts.codexModelConfigs);
    const lines: string[] = [];
    // Codex 模型目录文件指针（与后端 codex.rs 落盘条件一致：有目录配置才写）
    if (catalogConfigs.length > 0) {
      lines.push('model_catalog_json = "~/.codex/agent-panel-model-catalog.json"');
    }
    lines.push(`model_provider = "${escapeTomlString(providerId)}"`);
    if (model) {
      lines.push(`model = "${escapeTomlString(model)}"`);
    }
    if (opts.codexReasoningEffort?.trim()) {
      lines.push(
        `model_reasoning_effort = "${escapeTomlString(opts.codexReasoningEffort.trim())}"`,
      );
    }
    if (opts.codexDisableResponseStorage === 'true') {
      lines.push('disable_response_storage = true');
    }
    // GLM 主机/模型自动 web_search = disabled（与后端 codex.rs 落盘对齐）
    const glmLike =
      /bigmodel\.cn|\.z\.ai/i.test(baseUrl) || /^glm/i.test(model);
    if (glmLike && opts.codexWebSearch !== 'enabled') {
      lines.push('web_search = "disabled"');
    }
    // 子代理路由（与 codex.rs 一致）：codexSubagentModel 优先，回退通用键 subagentModel；
    // default_subagent_reasoning_effort 仅接受 8 档白名单（与 codex.rs 一致）
    const codexSubagent =
      opts.codexSubagentModel?.trim() || opts.subagentModel?.trim();
    const subagentEffortRaw = opts.codexSubagentReasoningEffort?.trim() ?? '';
    const subagentEffort = (CODEX_REASONING_LEVELS as readonly string[]).includes(
      subagentEffortRaw,
    )
      ? subagentEffortRaw
      : '';
    if (codexSubagent || subagentEffort) {
      lines.push('');
      lines.push('[agents]');
      if (codexSubagent) {
        lines.push(`default_subagent_model = "${escapeTomlString(codexSubagent)}"`);
      }
      if (subagentEffort) {
        lines.push(
          `default_subagent_reasoning_effort = "${escapeTomlString(subagentEffort)}"`,
        );
      }
    }
    lines.push('');
    lines.push(`[model_providers.${providerId}]`);
    lines.push(`name = "${escapeTomlString(providerId)}"`);
    if (baseUrl) {
      lines.push(`base_url = "${escapeTomlString(baseUrl)}"`);
    }
    lines.push(`wire_api = "${escapeTomlString(wireApi)}"`);
    if (opts.codexEnvKey?.trim()) {
      lines.push(`env_key = "${escapeTomlString(opts.codexEnvKey.trim())}"`);
    }
    if (opts.codexRequiresOpenaiAuth === 'true') {
      lines.push('requires_openai_auth = true');
    } else if (opts.codexRequiresOpenaiAuth === 'false') {
      lines.push('requires_openai_auth = false');
    } else if (!opts.codexEnvKey?.trim() && hasCredential) {
      // 未显式指定时：无 codexEnvKey 且有 api_key → 默认 requires_openai_auth = false，
      // 且不输出 env_key（与 codex.rs 落盘 1:1）
      lines.push('requires_openai_auth = false');
    }
    if (hasCredential) {
      // Codex 0.149+ 第三方 provider 必需 experimental_bearer_token
      lines.push(`experimental_bearer_token = "${escapeTomlString(maskedKey)}"`);
    }
    lines.push('');
    lines.push('# ~/.codex/auth.json');
    lines.push(JSON.stringify({ [envKey]: maskedKey }, null, 2));

    if (Object.keys(extraEnv).length > 0) {
      lines.push('');
      lines.push('# 注入环境变量');
      for (const [k, v] of Object.entries(extraEnv)) {
        lines.push(`${k}=${v}`);
      }
    }

    // 预览尾部附加目录 JSON 摘要（与 codex.rs 生成字段对齐：slug/context_window/
    // supported_reasoning_levels/default_reasoning_level）
    if (catalogConfigs.length > 0) {
      lines.push('');
      lines.push('# ~/.codex/agent-panel-model-catalog.json');
      const catalogSummary = catalogConfigs.map((c) => {
        const node: Record<string, unknown> = { slug: c.id.trim() };
        if (typeof c.contextWindow === 'number') {
          node.context_window = c.contextWindow;
        }
        if (c.reasoningLevels) {
          node.supported_reasoning_levels = c.reasoningLevels;
        }
        if (c.defaultReasoningLevel?.trim()) {
          node.default_reasoning_level = c.defaultReasoningLevel.trim();
        }
        return node;
      });
      for (const line of JSON.stringify(catalogSummary, null, 2).split('\n')) {
        lines.push(`# ${line}`);
      }
    }

    return {
      targetFile: '~/.codex/config.toml',
      secondaryFile: '~/.codex/auth.json',
      format: 'toml',
      content: lines.join('\n'),
    };
  }

  if (agent === 'pi' || agent === 'omp') {
    const isOmp = agent === 'omp';
    const providerId = opts.piProviderId?.trim() || 'custom';
    const agentDir = isOmp ? '~/.omp/agent' : '~/.pi/agent';

    // 与 pi.rs merge_settings_json 对齐：subagents.defaultModel 写纯模型名
    // （剥 `<provider>/` 前缀）并删除 defaultProvider；严格白名单同步反映。
    const piSubagentRaw = opts.subagentModel?.trim() ?? '';
    const piSubagentBare = piSubagentRaw ? piBareSubagentModel(piSubagentRaw) : '';
    const piExclusive = opts.piExclusiveProvider === 'true';
    const piNotes: string[] = [];
    if (piSubagentBare) {
      piNotes.push(
        `${agentDir}/settings.json → subagents.defaultModel = "${piSubagentBare}"（纯模型名，defaultProvider 已删除）`,
      );
    }
    if (piExclusive) {
      piNotes.push(
        `严格白名单 provider：${providerId}（piExclusiveProvider）→ models.json / auth.json 仅保留该 provider`,
      );
    }
    const withPiNotes = (content: string): string =>
      piNotes.length > 0
        ? `${content}\n\n# Pi 写入摘要\n# ${piNotes.join('\n# ')}`
        : content;

    const modelConfigs = parseModelConfigs(opts.piModelConfigs);
    const hasCustomModelEntries = modelConfigs.some((c) => !c.builtinInherit);
    const piNativeBuiltin =
      opts.piNativeBuiltin === 'true' && PI_NATIVE_BUILTIN_IDS.has(providerId);

    // 048：Pi 原生内置 provider 零写门禁（与后端 pi.rs merge_models_json 1:1）：
    // piNativeBuiltin === 'true' + id 属 NATIVE_BUILTIN_PROVIDERS + 默认端点 +
    // 无非 builtinInherit 自定义模型 ⇒ 只写 auth.json（合并共存）+ settings.json
    //（defaultProvider/defaultModel 仅当原本缺失才写），models.json 零写入。
    if (piNativeBuiltin && !hasCustomModelEntries) {
      const defaultBaseUrl = baseUrl
        ? (PI_NATIVE_BUILTIN_DEFAULT_BASE_URLS[providerId] ?? []).some(
            (candidate) =>
              normalizeBaseUrl(candidate).toLowerCase() ===
              normalizeBaseUrl(baseUrl).toLowerCase(),
          )
        : true;
      if (defaultBaseUrl) {
        const settingsNode: Record<string, unknown> = {
          defaultProvider: providerId,
        };
        if (model) settingsNode.defaultModel = model;
        piNotes.push(
          'models.json：不写入（模型/compat 由 Pi 内置目录与云端 models-store.json 维护）',
        );
        return {
          targetFile: `${agentDir}/auth.json`,
          secondaryFile: `${agentDir}/settings.json`,
          format: 'json',
          content: withPiNotes(
            [
              JSON.stringify(
                { [providerId]: { type: 'api_key', key: maskedKey } },
                null,
                2,
              ),
              '',
              `# ${agentDir}/settings.json（仅当原本缺失 defaultProvider/defaultModel 时写入，绝不覆盖既有值）`,
              JSON.stringify(settingsNode, null, 2),
            ].join('\n'),
          ),
        };
      }
      // 非默认端点：models.json 仅 {baseUrl, apiKey, api} 且无 models 键
      //（模型清单仍由 Pi 内置目录维护）；auth.json 键合并共存，不动其他厂商。
      piNotes.push(
        `auth.json：合并写入 ${providerId} 键（多厂商共存，不动其他厂商键）`,
      );
      piNotes.push(
        'models.json：仅覆写端点与密钥，无 models 键（模型/compat 由 Pi 内置目录维护）',
      );
      return {
        targetFile: `${agentDir}/models.json`,
        secondaryFile: `${agentDir}/auth.json`,
        format: 'json',
        content: withPiNotes(
          JSON.stringify(
            {
              providers: {
                [providerId]: {
                  baseUrl,
                  apiKey: maskedKey,
                  api: opts.piApiProtocol?.trim() || 'openai-completions',
                },
              },
            },
            null,
            2,
          ),
        ),
      };
    }

    const apiProtocol = opts.piApiProtocol?.trim() || 'openai-completions';
    const extraModelIds = (opts.piExtraModels ?? '')
      .split(',')
      .map((s) => s.trim())
      .filter(Boolean);
    let modelEntries: Record<string, unknown>[];
    if (modelConfigs.length > 0) {
      // builtinInherit 模型继承 Pi 内置目录，不塞进 models.json 覆写
      modelEntries = modelConfigs
        .filter((c) => !c.builtinInherit)
        .map(piModelEntry);
    } else {
      modelEntries = Array.from(
        new Set([model, ...extraModelIds].filter(Boolean)),
      ).map((id) => ({ id }));
    }

    const providerNode: Record<string, unknown> = {
      baseUrl: baseUrl || undefined,
      apiKey: maskedKey,
      api: apiProtocol,
    };
    if (opts.piDisplayName?.trim()) {
      providerNode.name = opts.piDisplayName.trim();
    }
    if (modelEntries.length > 0) {
      providerNode.models = modelEntries;
    }
    const payload = {
      providers: { [providerId]: providerNode },
      ...(Object.keys(extraEnv).length > 0 ? { extraEnv } : {}),
    };
    return {
      targetFile: `${agentDir}/models.json`,
      secondaryFile: `${agentDir}/auth.json`,
      format: 'json',
      content: withPiNotes(JSON.stringify(payload, null, 2)),
    };
  }

  if (agent === 'opencode') {
    const providerId = opts.opencodeProviderId?.trim() || 'custom';
    const providerNode: Record<string, unknown> = {
      npm: opts.opencodeNpm?.trim() || '@ai-sdk/openai-compatible',
      name: opts.opencodeDisplayName?.trim() || providerId,
      options: {
        ...(baseUrl ? { baseURL: baseUrl } : {}),
        apiKey: maskedKey,
        ...(opts.opencodeSetCacheKey !== 'false' ? { setCacheKey: true } : {}),
      },
    };
    const modelConfigs = parseModelConfigs(opts.opencodeModelConfigs);
    if (modelConfigs.length > 0) {
      providerNode.models = Object.fromEntries(
        modelConfigs.map((c) => {
          const node: Record<string, unknown> = {};
          if (c.name?.trim()) node.name = c.name.trim();
          if (typeof c.reasoning === 'boolean') node.reasoning = c.reasoning;
          // input 为空时保底 ['text']，绝不省掉 text
          node.modalities = {
            input: c.input && c.input.length > 0 ? c.input : ['text'],
            output: ['text'],
          };
          if (
            typeof c.contextWindow === 'number' ||
            typeof c.maxTokens === 'number'
          ) {
            node.limit = {
              ...(typeof c.contextWindow === 'number'
                ? { context: c.contextWindow }
                : {}),
              ...(typeof c.maxTokens === 'number' ? { output: c.maxTokens } : {}),
            };
          }
          return [c.id.trim(), node];
        }),
      );
    } else if (model) {
      providerNode.models = { [model]: {} };
    }
    const payload: Record<string, unknown> = {
      provider: { [providerId]: providerNode },
    };
    // 子代理路由（与 opencode.rs 一致）：opencodeSubagentModel 优先，回退通用键
    // subagentModel；无 provider 前缀时以本 provider id 限定，写顶层 small_model
    // 与 agent.explore / agent.general 的 model 槽位。
    const opencodeSubagent = (
      opts.opencodeSubagentModel ??
      opts.subagentModel ??
      ''
    ).trim();
    if (opencodeSubagent) {
      const qualified = opencodeSubagent.includes('/')
        ? opencodeSubagent
        : `${providerId}/${opencodeSubagent}`;
      payload.small_model = qualified;
      payload.agent = {
        explore: { model: qualified },
        general: { model: qualified },
      };
    }
    return {
      targetFile: '~/.config/opencode/opencode.json',
      format: 'json',
      content: JSON.stringify(payload, null, 2),
    };
  }

  if (agent === 'kimi') {
    const providerId = opts.kimiProviderId?.trim() || 'moonshot';
    const providerType = opts.kimiProviderType?.trim() || 'kimi';
    const lines: string[] = [];
    if (model) {
      lines.push(`default_model = "${escapeTomlString(model)}"`);
    }
    lines.push('');
    lines.push(`[providers.${providerId}]`);
    lines.push(`type = "${escapeTomlString(providerType)}"`);
    if (baseUrl) {
      lines.push(`base_url = "${escapeTomlString(baseUrl)}"`);
    }
    lines.push(`api_key = "${escapeTomlString(maskedKey)}"`);
    const modelConfigs = parseModelConfigs(opts.kimiModelConfigs);
    for (const c of modelConfigs) {
      const key = `${providerId}/${c.id.trim()}`;
      lines.push('');
      lines.push(`[models."${escapeTomlString(key)}"]`);
      lines.push(`provider = "${escapeTomlString(providerId)}"`);
      lines.push(`model = "${escapeTomlString(c.id.trim())}"`);
      if (c.name?.trim()) {
        lines.push(`display_name = "${escapeTomlString(c.name.trim())}"`);
      }
      if (typeof c.contextWindow === 'number') {
        lines.push(`max_context_size = ${c.contextWindow}`);
      }
      if (c.reasoning === true) {
        lines.push('capabilities = ["reasoning"]');
      }
    }
    if (Object.keys(extraEnv).length > 0) {
      lines.push('');
      lines.push('# 注入环境变量');
      for (const [k, v] of Object.entries(extraEnv)) {
        lines.push(`${k}=${v}`);
      }
    }
    return {
      targetFile: '~/.kimi/config.toml',
      format: 'toml',
      content: lines.join('\n'),
    };
  }

  if (agent === 'grok') {
    // C004 裁决 B：与 src/providers/grok.rs merge_config_toml 严格一致（合法 TOML v1.0）。
    // 顶层字符串 model 与 [model."<key>"] 表同键冲突，有 base_url 时只写多 profile 表。
    const sanitizeKey = (s?: string) => (s ?? '').replace(/[^A-Za-z0-9_-]/g, '');
    const profileKey = sanitizeKey(opts.grokProfileKey) || sanitizeKey(opts.grokProfileName) || 'custom';
    const displayName = opts.grokProfileName?.trim() || profileKey;
    const lines: string[] = [];
    if (baseUrl) {
      lines.push(`base_url = "${escapeTomlString(baseUrl)}"`);
      lines.push('');
      lines.push('[models]');
      lines.push(`default = "${escapeTomlString(profileKey)}"`);
      lines.push('');
      lines.push(`[model."${escapeTomlString(profileKey)}"]`);
      lines.push(`model = "${escapeTomlString(model || 'grok-4.7')}"`);
      lines.push(`base_url = "${escapeTomlString(baseUrl)}"`);
      lines.push(`name = "${escapeTomlString(displayName)}"`);
      lines.push(`api_key = "${escapeTomlString(maskedKey)}"`);
      lines.push('api_backend = "responses"');
      lines.push('context_window = 500000');
    lines.push('');
    lines.push('[model_providers.custom]');
    lines.push(`base_url = "${escapeTomlString(baseUrl)}"`);
    if (model) lines.push(`model = "${escapeTomlString(model)}"`);
    lines.push('env_key = "XAI_API_KEY"');
    } else if (model) {
      // 无自定义 base_url：仅写顶层字符串 model（单 profile 兼容）。
      lines.push(`model = "${escapeTomlString(model)}"`);
    }
    // 子代理路由（与 grok.rs 一致）：grokSubagentModel 优先，回退通用键 subagentModel，
    // 写 [subagents.models].explore；[subagents] 下既有键原样保留。
    const grokSubagent = (
      opts.grokSubagentModel ??
      opts.subagentModel ??
      ''
    ).trim();
    if (grokSubagent) {
      lines.push('');
      lines.push('[subagents.models]');
      lines.push(`explore = "${escapeTomlString(grokSubagent)}"`);
    }
    if (Object.keys(extraEnv).length > 0) {
      lines.push('');
      lines.push('# 注入环境变量');
      for (const [k, v] of Object.entries(extraEnv)) {
        lines.push(`${k}=${v}`);
      }
    }
    return {
      targetFile: '~/.grok/config.toml',
      format: 'toml',
      content: lines.join('\n'),
    };
  }

  if (agent === 'copilot') {
    const byokProviderId = opts.copilotProviderId?.trim();
    if (baseUrl || byokProviderId) {
      const providerNode: Record<string, unknown> = {
        name: byokProviderId || 'custom',
        type: opts.copilotProviderType?.trim() || 'openai',
        wireApi: opts.copilotWireApi?.trim() || 'chat',
        ...(baseUrl ? { baseUrl } : {}),
        apiKey: maskedKey,
      };
      const payload: Record<string, unknown> = { providers: [providerNode] };
      const modelConfigs = parseModelConfigs(opts.copilotModelConfigs);
      if (modelConfigs.length > 0) {
        payload.models = modelConfigs.map((c) => ({
          id: c.id.trim(),
          provider: byokProviderId || 'custom',
          ...(c.name?.trim() ? { name: c.name.trim() } : {}),
          ...(typeof c.contextWindow === 'number'
            ? { maxContextWindowTokens: c.contextWindow }
            : {}),
          ...(typeof c.maxTokens === 'number'
            ? { maxOutputTokens: c.maxTokens }
            : {}),
        }));
      }
      return {
        targetFile: '~/.copilot/providers.json',
        format: 'json',
        content: JSON.stringify(payload, null, 2),
      };
    }
  }

  const fileMap: Record<string, string> = {
    zcode: '~/.zcode/v2/config.json',
    gemini: '~/.gemini/settings.json',
    antigravity: '~/.gemini/antigravity-cli/settings.json',
    copilot: '~/.copilot/config.json',
    devin: '~/.config/devin/config.json',
    muse: '~/.config/muse/auth.json',
  };

  const jsonPreview: Record<string, unknown> = {
    apiKey: maskedKey,
    ...(baseUrl ? { baseUrl } : {}),
    ...(model ? { model } : {}),
    ...(Object.keys(opts).length > 0 ? { providerOptions: opts } : {}),
    ...(Object.keys(extraEnv).length > 0 ? { env: extraEnv } : {}),
  };

  return {
    targetFile: fileMap[agent] ?? `~/.${agent}/config.json`,
    format: 'json',
    content: JSON.stringify(jsonPreview, null, 2),
  };
}
