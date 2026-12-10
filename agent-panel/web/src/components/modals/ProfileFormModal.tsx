import React, { useEffect, useMemo, useRef, useState } from 'react';
import {
  Activity,
  AlertTriangle,
  Bot,
  Check,
  CheckCircle2,
  ChevronDown,
  ChevronUp,
  Copy,
  CopyPlus,
  Download,
  Eye,
  EyeOff,
  FileCode2,
  KeyRound,
  Loader2,
  Plus,
  SlidersHorizontal,
  Sparkles,
  Trash2,
  X,
  XCircle,
} from 'lucide-react';
import { api, ApiError } from '../../api/client';
import { AGENT_ORDER, AGENTS } from '../../constants/agents';
import {
  buildMaskedConfigPreview,
  buildPresetProviderOptions,
  CLAUDE_ONE_M_MARKER,
  EXTENDED_API_PRESETS,
  findRichPreset,
  hasClaudeOneMMarker,
  PINNED_API_PRESETS,
  setClaudeOneMMarker,
  stripClaudeOneMMarker,
  type RichApiPreset,
} from '../../constants/apiPresets';
import type {
  AgentKind,
  FetchedModelDetail,
  PiModelConfig,
  ProfileDetail,
  ProfileSummary,
  TestEndpointResponse,
} from '../../types/api';
import { CODEX_REASONING_LEVELS } from '../../types/api';
import {
  PI_NATIVE_BUILTIN_IDS,
  VENDOR_PRESETS,
  type VendorGroupBinding,
  type VendorPreset,
  type VendorProtocolGroup,
  type VendorVariant,
} from '../../constants/vendorRegistry';
import {
  buildModelConfig,
  configsKeyForAgent,
  ModelCapabilitiesEditor,
  parseModelConfigsJson,
  serializeModelConfigs,
} from './ModelCapabilitiesEditor';
import {
  CodexCatalogEditor,
  parseCodexCatalogConfigs,
} from './CodexCatalogEditor';
import { copyTextToClipboard } from '../../utils/clipboard';
import { AgentBrandIcon } from '../AgentIcons';
import { useToast } from '../Toast';
import { useT } from '../../i18n';

interface EnvPair {
  key: string;
  value: string;
}

interface ProfileFormModalProps {
  open: boolean;
  editingProfile?: ProfileSummary | null;
  cloneFrom?: ProfileSummary | null;
  initialAgent?: AgentKind;
  onClose: () => void;
  onSaved: (profile: ProfileSummary) => void;
}

function sanitizeRecord(
  input: Record<string, string>,
): Record<string, string> {
  const out: Record<string, string> = {};
  for (const [key, val] of Object.entries(input)) {
    const k = key.trim();
    const v = val.trim();
    if (k && v !== '') {
      out[k] = v;
    }
  }
  return out;
}

function normalizeUrlForMatch(url?: string | null): string {
  return (url ?? '').trim().replace(/\/+$/, '');
}

function protocolGroupOf(agent: AgentKind): VendorProtocolGroup {
  if (agent === 'claude') return 'claude';
  if (agent === 'codex') return 'codex';
  if (agent === 'pi') return 'pi';
  return 'generic';
}

interface PresetBinding {
  vendor: VendorPreset;
  binding: VendorGroupBinding;
}

/** 在 6 大预设中定位某 agent 协议分组下的套餐/地区绑定（按 baseUrl 匹配，缺省首个） */
function findPresetBinding(
  presetId: string,
  agent: AgentKind,
  baseUrl?: string | null,
): PresetBinding | null {
  if (presetId === 'custom') return null;
  const vendor = VENDOR_PRESETS.find((v) => v.id === presetId);
  if (!vendor) return null;
  const group = protocolGroupOf(agent);
  const entries = vendor.variants
    .map((variant) => ({ variant, binding: variant[group] }))
    .filter(
      (entry): entry is { variant: VendorVariant; binding: VendorGroupBinding } =>
        Boolean(entry.binding),
    );
  if (entries.length === 0) return null;
  const target = normalizeUrlForMatch(baseUrl);
  const matched = entries.find(
    (entry) => normalizeUrlForMatch(entry.binding.baseUrl) === target,
  );
  return { vendor, binding: (matched ?? entries[0]).binding };
}

/** 从预设绑定的模型清单生成逐模型能力列表（上游注册表元数据自动补全） */
function seedModelConfigsForBinding(
  agent: AgentKind,
  binding: VendorGroupBinding,
): PiModelConfig[] {
  const explicit = (binding.models ?? []).map((id) => id.trim()).filter(Boolean);
  const fallback = binding.defaultModel.trim()
    ? [binding.defaultModel.trim()]
    : [];
  const ids = explicit.length > 0 ? explicit : fallback;
  // 052/I-072：Pi 原生内置绑定重种时逐条补回 builtinInherit——否则 handleSelectAgent /
  // applyPreset / handleSelectCandidateEndpoint 三条路径都会把继承标记擦成普通本地模型，
  // 后端据此把继承模型当本地覆写推入 models.json，击穿原生内置零写不变式。
  const nativeBuiltin = agent === 'pi' && binding.piNativeBuiltin === true;
  return ids.map((id) => {
    const cfg = buildModelConfig(id, { agent, baseUrl: binding.baseUrl });
    if (nativeBuiltin) cfg.builtinInherit = true;
    return cfg;
  });
}

function seedModelConfigsForPreset(
  agent: AgentKind,
  presetId: string,
  baseUrl?: string | null,
): PiModelConfig[] {
  const found = findPresetBinding(presetId, agent, baseUrl);
  return found ? seedModelConfigsForBinding(agent, found.binding) : [];
}

interface SubagentFieldSpec {
  /** providerOptions 写入键（与各后端 provider 读取键一致：claude/codex/pi/opencode/grok 事实源） */
  optionKey: string;
  /** 一键「清空/恢复默认」写入的清除键；null = 后端每次保存自动剥离槽位，清值即可 */
  clearKey: string | null;
  /** 实际落盘位置提示 */
  persistedHint: string;
}

/** agent → 默认 Subagent 模型字段映射（kimi/copilot/muse 无配置级键 → null，仅展示继承提示） */
function subagentFieldFor(agent: AgentKind): SubagentFieldSpec | null {
  switch (agent) {
    case 'claude':
      return {
        optionKey: 'claudeSubagentModel',
        clearKey: null,
        persistedHint:
          '落盘 ~/.claude/settings.json → env.CLAUDE_CODE_SUBAGENT_MODEL',
      };
    case 'codex':
      return {
        optionKey: 'codexSubagentModel',
        clearKey: 'codexSubagentModelClear',
        persistedHint:
          '落盘 ~/.codex/config.toml → [agents].default_subagent_model',
      };
    case 'pi':
      return {
        optionKey: 'subagentModel',
        clearKey: 'subagentModelClear',
        persistedHint:
          '落盘 ~/.pi/agent/settings.json → subagents.defaultModel（自动仅写纯模型名，不绑定 providerId）',
      };
    case 'opencode':
      return {
        optionKey: 'opencodeSubagentModel',
        clearKey: 'subagentModelClear',
        persistedHint:
          '落盘 ~/.config/opencode/opencode.json → small_model + agent.explore/general',
      };
    case 'grok':
      return {
        optionKey: 'grokSubagentModel',
        clearKey: 'subagentModelClear',
        persistedHint:
          '落盘 ~/.grok/config.toml → [subagents.models].explore',
      };
    default:
      return null;
  }
}

/**
 * 旧 profile 无缝迁移：`claudeEnable1mSuffix === 'true'` 时把 `[1M]` 展开到各非空
 * 槽位值并移除全局键。追加规则与后端 claude.rs apply_1m_suffix_if_enabled 一致：
 * 值已含 '[' 视为自带标记，不动。
 */
function migrateClaudeEnable1mOptions(
  opts: Record<string, string>,
): Record<string, string> {
  if (opts.claudeEnable1mSuffix?.trim().toLowerCase() !== 'true') return opts;
  const next = { ...opts };
  delete next.claudeEnable1mSuffix;
  for (const key of [
    'claudeHaikuModel',
    'claudeSonnetModel',
    'claudeOpusModel',
    'claudeFableModel',
    'claudeSmallFastModel',
    'claudeSubagentModel',
    'subagentModel',
  ]) {
    const value = next[key]?.trim();
    if (value && !value.includes('[')) {
      next[key] = `${value}${CLAUDE_ONE_M_MARKER}`;
    }
  }
  return next;
}

/** Claude 角色表行（顺序对齐 cc-switch）：实际请求模型键 +（可空）菜单显示名键 */
const CLAUDE_ROLE_ROWS: Array<{
  label: string;
  modelKey: string;
  nameKey: string | null;
}> = [
  { label: 'Sonnet', modelKey: 'claudeSonnetModel', nameKey: 'claudeSonnetModelName' },
  { label: 'Opus', modelKey: 'claudeOpusModel', nameKey: 'claudeOpusModelName' },
  { label: 'Fable', modelKey: 'claudeFableModel', nameKey: 'claudeFableModelName' },
  { label: 'Haiku', modelKey: 'claudeHaikuModel', nameKey: 'claudeHaikuModelName' },
  { label: 'Subagent', modelKey: 'claudeSubagentModel', nameKey: null },
];

interface ModelInputWithDropdownProps {
  value: string;
  onChange: (next: string) => void;
  options: string[];
  placeholder?: string;
  inputClassName: string;
}

function ModelInputWithDropdown({
  value,
  onChange,
  options,
  placeholder,
  inputClassName,
}: ModelInputWithDropdownProps) {
  const t = useT();
  const [open, setOpen] = useState(false);
  const [filter, setFilter] = useState('');
  const wrapRef = useRef<HTMLDivElement>(null);

  useEffect(() => {
    if (!open) return;
    const onDocClick = (e: MouseEvent) => {
      if (wrapRef.current && !wrapRef.current.contains(e.target as Node)) {
        setOpen(false);
      }
    };
    document.addEventListener('mousedown', onDocClick);
    return () => document.removeEventListener('mousedown', onDocClick);
  }, [open]);

  const filtered = useMemo(() => {
    const q = filter.trim().toLowerCase();
    if (!q) return options;
    return options.filter((m) => m.toLowerCase().includes(q));
  }, [options, filter]);

  return (
    <div ref={wrapRef} className="relative flex items-center gap-1">
      <input
        type="text"
        value={value}
        onChange={(e) => onChange(e.target.value)}
        placeholder={placeholder}
        className={inputClassName}
      />
      {options.length > 0 ? (
        <button
          type="button"
          onClick={() => {
            setOpen((prev) => !prev);
            setFilter('');
          }}
          title={t('从已获取的 {count} 个模型中选择', { count: options.length })}
          className="inline-flex h-[34px] shrink-0 items-center justify-center rounded-lg border border-slate-200 bg-white px-2 text-slate-500 transition-colors hover:border-indigo-400 hover:text-indigo-600 dark:border-slate-700 dark:bg-slate-900 dark:text-slate-400 dark:hover:text-indigo-300"
        >
          <ChevronDown
            className={`h-3.5 w-3.5 transition-transform ${open ? 'rotate-180' : ''}`}
          />
        </button>
      ) : null}
      {open && options.length > 0 ? (
        <div className="absolute right-0 top-full z-40 mt-1 w-full min-w-[220px] rounded-xl border border-slate-200 bg-white p-1.5 shadow-xl dark:border-slate-700 dark:bg-slate-900">
          {options.length > 8 ? (
            <input
              type="text"
              value={filter}
              onChange={(e) => setFilter(e.target.value)}
              placeholder={t('筛选模型 ({count})...', { count: options.length })}
              autoFocus
              className="mb-1.5 w-full rounded-lg border border-slate-200 bg-slate-50 px-2 py-1 font-mono text-xs text-slate-900 outline-none focus:border-indigo-500 dark:border-slate-700 dark:bg-slate-950 dark:text-slate-100"
            />
          ) : null}
          <div className="max-h-52 overflow-y-auto">
            {filtered.length === 0 ? (
              <div className="px-2 py-2 text-center text-[11px] text-slate-400">
                {t('无匹配模型')}
              </div>
            ) : (
              filtered.map((m) => {
                const selected = value.trim() === m;
                return (
                  <button
                    key={m}
                    type="button"
                    onClick={() => {
                      onChange(m);
                      setOpen(false);
                    }}
                    className={`flex w-full items-center justify-between gap-2 rounded-lg px-2 py-1.5 text-left font-mono text-xs transition-colors ${
                      selected
                        ? 'bg-indigo-500/15 font-semibold text-indigo-700 dark:text-indigo-300'
                        : 'text-slate-700 hover:bg-slate-100 dark:text-slate-200 dark:hover:bg-slate-800'
                    }`}
                  >
                    <span className="truncate">{m}</span>
                    {selected ? (
                      <Check className="h-3.5 w-3.5 shrink-0 text-indigo-500" />
                    ) : null}
                  </button>
                );
              })
            )}
          </div>
        </div>
      ) : null}
    </div>
  );
}

const MASKED_KEY_SENTINEL = '••••••••••••••••••••••••';

export function ProfileFormModal({
  open,
  editingProfile,
  cloneFrom,
  initialAgent = 'claude',
  onClose,
  onSaved,
}: ProfileFormModalProps) {
  const toast = useToast();
  const t = useT();
  const isEdit = Boolean(editingProfile);
  const isClone = Boolean(!editingProfile && cloneFrom);
  const sourceProfile = editingProfile ?? cloneFrom ?? null;

  const [agent, setAgent] = useState<AgentKind>(initialAgent);
  const [name, setName] = useState('');
  const [apiKey, setApiKey] = useState('');
  const [apiKeyDirty, setApiKeyDirty] = useState(false);
  const [clearApiKey, setClearApiKey] = useState(false);
  const [revealedKey, setRevealedKey] = useState<string | null>(null);
  const [revealingKey, setRevealingKey] = useState(false);
  const [showKey, setShowKey] = useState(false);
  const [baseUrl, setBaseUrl] = useState('');
  const [initialBaseUrl, setInitialBaseUrl] = useState('');
  const [initialModelsUrlOverride, setInitialModelsUrlOverride] = useState('');
  const [model, setModel] = useState('');
  const [tagsInput, setTagsInput] = useState('');
  const [notes, setNotes] = useState('');
  const [envPairs, setEnvPairs] = useState<EnvPair[]>([]);
  const [initialExtraEnvKeys, setInitialExtraEnvKeys] = useState<string[]>([]);
  const [providerOptions, setProviderOptions] = useState<Record<string, string>>(
    {},
  );
  /** R3（030·S3）：打开编辑时该卡是否原本带非空 claudeAutoCompactWindow（保存时判断「现被清空」用） */
  const [hadClaudeCompactWindow, setHadClaudeCompactWindow] = useState(false);
  const [activePresetId, setActivePresetId] = useState<string>('');
  const [showMorePresets, setShowMorePresets] = useState(false);
  const [showPreview, setShowPreview] = useState(false);
  const [copiedPreview, setCopiedPreview] = useState(false);
  /** 048：Pi 原生极简模式高级折叠区展开态（默认折叠；切到非原生预设/其他 Agent 后不再约束主视区） */
  const [showAdvancedOverrides, setShowAdvancedOverrides] = useState(false);

  const [detail, setDetail] = useState<ProfileDetail | null>(null);
  const [loadingDetail, setLoadingDetail] = useState(false);
  const [testingEndpoint, setTestingEndpoint] = useState(false);
  const [testResult, setTestResult] = useState<TestEndpointResponse | null>(
    null,
  );
  const [fetchingModels, setFetchingModels] = useState(false);
  const [fetchedModels, setFetchedModels] = useState<string[]>([]);
  const [fetchedModelDetails, setFetchedModelDetails] = useState<
    FetchedModelDetail[]
  >([]);
  const [submitting, setSubmitting] = useState(false);

  useEffect(() => {
    if (!open) return;

    setTestResult(null);
    setFetchedModels([]);
    setFetchedModelDetails([]);
    setShowPreview(false);
    setCopiedPreview(false);
    setShowMorePresets(false);
    setShowAdvancedOverrides(false);
    setHadClaudeCompactWindow(false);

    if (sourceProfile) {
      // 克隆到不支持 API 预设的平台（zcode/devin）时回落到首个支持平台
      const fallbackAgent =
        AGENT_ORDER.find((kind) => AGENTS[kind].supportsApiPreset) ?? initialAgent;
      const startAgent =
        isClone && !AGENTS[sourceProfile.agent].supportsApiPreset
          ? fallbackAgent
          : sourceProfile.agent;
      setAgent(startAgent);
      setName(isClone ? `${sourceProfile.name}-copy` : sourceProfile.name);
      setApiKey('');
      setApiKeyDirty(false);
      setClearApiKey(false);
      setRevealedKey(null);
      setRevealingKey(false);
      setShowKey(false);
      setBaseUrl(sourceProfile.baseUrl ?? '');
      setInitialBaseUrl(sourceProfile.baseUrl ?? '');
      setInitialModelsUrlOverride('');
      setModel(sourceProfile.model ?? '');
      setTagsInput(sourceProfile.tags.join(', '));
      setNotes(sourceProfile.notes ?? '');
      setEnvPairs([]);
      setInitialExtraEnvKeys([]);
      setProviderOptions({});
      setActivePresetId('');
      setDetail(null);

      let cancelled = false;
      setLoadingDetail(true);
      api
        .getProfile(sourceProfile.id)
        .then((res) => {
          if (cancelled) return;
          setDetail(res);
          // S3 单源同步：后端投影后的最新 summary.model（可能已被运行配置 default_model
          // 投影改写，列表行 sourceProfile.model 是旧值）回显主模型槽位
          const projectedModel = res.model ?? '';
          setModel(projectedModel);
          setInitialBaseUrl((res.baseUrl ?? sourceProfile.baseUrl ?? '').trim());
          setInitialModelsUrlOverride(
            (res.providerOptions?.modelsUrlOverride ?? '').trim(),
          );
          setInitialExtraEnvKeys(res.extraEnvKeys);
          if (res.extraEnvKeys.length > 0) {
            setEnvPairs(res.extraEnvKeys.map((k) => ({ key: k, value: '' })));
          }
          if (res.providerOptions) {
            const migrated = migrateClaudeEnable1mOptions(res.providerOptions);
            setProviderOptions(migrated);
            // R3：记录打开编辑时的原始 Compact 窗口有无，供保存时判断「原有现被清空」
            setHadClaudeCompactWindow(Boolean(migrated.claudeAutoCompactWindow?.trim()));
            if (migrated !== res.providerOptions) {
              // 旧全局开关同样作用于主模型槽位（ANTHROPIC_MODEL）：同步展开 [1M]
              const summaryModel = projectedModel || (sourceProfile.model ?? '');
              if (summaryModel && !summaryModel.includes('[')) {
                setModel((prev) =>
                  prev === summaryModel
                    ? `${summaryModel}${CLAUDE_ONE_M_MARKER}`
                    : prev,
                );
              }
            }
            if (res.providerOptions.presetId) {
              setActivePresetId(res.providerOptions.presetId);
              if (
                EXTENDED_API_PRESETS.some(
                  (p) => p.id === res.providerOptions?.presetId,
                )
              ) {
                setShowMorePresets(true);
              }
            }
          }
        })
        .catch(() => {
          // summary fields remain usable
        })
        .finally(() => {
          if (!cancelled) setLoadingDetail(false);
        });

      return () => {
        cancelled = true;
      };
    }

    const capableInitial = AGENTS[initialAgent].supportsApiPreset
      ? initialAgent
      : (AGENT_ORDER.find((kind) => AGENTS[kind].supportsApiPreset) ?? initialAgent);
    setAgent(capableInitial);
    setName('');
    setApiKey('');
    setApiKeyDirty(false);
    setClearApiKey(false);
    setRevealedKey(null);
    setRevealingKey(false);
    setShowKey(false);
    setBaseUrl('');
    setInitialBaseUrl('');
    setInitialModelsUrlOverride('');
    setModel('');
    setTagsInput('');
    setNotes('');
    setEnvPairs([]);
    setInitialExtraEnvKeys([]);
    setProviderOptions({});
    setActivePresetId('');
    setDetail(null);
    return undefined;
  }, [open, sourceProfile, isClone, initialAgent]);

  const activePreset = useMemo(
    () => findRichPreset(activePresetId),
    [activePresetId],
  );
  const resolvedActivePreset = useMemo(
    () => (activePreset ? activePreset.resolveForAgent(agent) : null),
    [activePreset, agent],
  );

  const modelConfigs = useMemo(() => {
    const key = configsKeyForAgent(agent);
    if (!key) return [];
    const parsed = parseModelConfigsJson(providerOptions[key]);
    if (parsed.length > 0) return parsed;
    // 历史旧 profile（providerOptions 无 *ModelConfigs）：从 model / piExtraModels
    // 经 buildModelConfig 还原初始模型列表（自动带出已知模型元数据而非裸 { id }）
    const extras = (providerOptions.piExtraModels ?? '')
      .split(/[,\n\r]+/)
      .map((s) => s.trim())
      .filter(Boolean);
    const ids = Array.from(new Set([model.trim(), ...extras].filter(Boolean)));
    return ids.map((id) => buildModelConfig(id, { agent, baseUrl }));
  }, [agent, providerOptions, model, baseUrl]);

  // Codex 模型目录（codexModelConfigs JSON）：驱动目录编辑器与主模型/子代理模型候选项
  const codexCatalogConfigs = useMemo(
    () => parseCodexCatalogConfigs(providerOptions.codexModelConfigs),
    [providerOptions.codexModelConfigs],
  );
  const codexCatalogModelOptions = useMemo(
    () =>
      Array.from(
        new Set(codexCatalogConfigs.map((c) => c.id.trim()).filter(Boolean)),
      ),
    [codexCatalogConfigs],
  );
  // 主模型候选项：Codex 自动联动当前目录已选模型
  const mainModelOptions = useMemo(
    () =>
      agent === 'codex'
        ? Array.from(new Set([...codexCatalogModelOptions, ...fetchedModels]))
        : fetchedModels,
    [agent, codexCatalogModelOptions, fetchedModels],
  );

  const handleModelConfigsChange = (next: PiModelConfig[]) => {
    const key = configsKeyForAgent(agent);
    if (!key) return;
    setProviderOptions((prev) => {
      const opts = { ...prev };
      if (next.length > 0) {
        opts[key] = serializeModelConfigs(next, agent);
      } else {
        delete opts[key];
      }
      if (key === 'piModelConfigs') {
        // piExtraModels 与 piModelConfigs 双向同步（兼容旧版读取）；048：
        // builtinInherit 继承条目绝不灌入 piExtraModels（后端会把继承模型当本地
        // 覆写推入 explicit_models，击穿原生内置 models.json 零写不变式）
        const ids = next
          .filter((c) => !c.builtinInherit)
          .map((c) => c.id.trim())
          .filter(Boolean);
        if (ids.length > 0) {
          opts.piExtraModels = ids.join(', ');
        } else {
          delete opts.piExtraModels;
        }
      }
      return opts;
    });
  };

  const extraEnvRecord = useMemo(() => {
    const out: Record<string, string> = {};
    for (const pair of envPairs) {
      const k = pair.key.trim();
      if (k && pair.value !== '') {
        out[k] = pair.value;
      }
    }
    return out;
  }, [envPairs]);

  const configPreview = useMemo(
    () =>
      buildMaskedConfigPreview(agent, {
        apiKey,
        baseUrl,
        model,
        providerOptions,
        extraEnv: extraEnvRecord,
        hasSavedApiKey: isEdit ? detail?.hasApiKey : false,
      }),
    [
      agent,
      apiKey,
      baseUrl,
      model,
      providerOptions,
      extraEnvRecord,
      isEdit,
      detail?.hasApiKey,
    ],
  );

  const subagentSpec = useMemo(
    () => (AGENTS[agent].supportsApiPreset ? subagentFieldFor(agent) : null),
    [agent],
  );
  // 统一「默认 Subagent 模型」候选项：主模型 + 已选逐模型 + Claude 槽位 + 拉模结果
  const subagentModelOptions = useMemo(() => {
    const ids: string[] = [];
    const main = model.trim();
    if (main) ids.push(main);
    if (agent === 'codex') {
      // Codex 目录联动：候选项自动包含 codexModelConfigs 已选模型
      for (const config of codexCatalogConfigs) {
        const id = config.id.trim();
        if (id) ids.push(id);
      }
    }
    for (const config of modelConfigs) {
      const id = config.id.trim();
      if (id) ids.push(id);
    }
    if (agent === 'claude') {
      for (const slotKey of [
        'claudeHaikuModel',
        'claudeSonnetModel',
        'claudeOpusModel',
        'claudeSmallFastModel',
        'claudeFableModel',
      ] as const) {
        const slot = providerOptions[slotKey]?.trim();
        if (slot) ids.push(slot);
      }
    }
    return Array.from(new Set([...ids, ...fetchedModels]));
  }, [agent, model, modelConfigs, codexCatalogConfigs, providerOptions, fetchedModels]);
  // 显示值带通用回退键（与各后端 *SubagentModel → subagentModel 回退顺序一致）
  const subagentValue = useMemo(() => {
    if (!subagentSpec) return '';
    return (
      providerOptions[subagentSpec.optionKey]?.trim() ||
      providerOptions.subagentModel?.trim() ||
      ''
    );
  }, [subagentSpec, providerOptions]);

  if (!open) return null;

  /** 088（S2-B/D4）：OMP 已退出配置体系——意外传入历史 omp 卡时禁止新建/保存。 */
  const isRetiredOmpAgent = agent === 'omp';

  const isOAuth = editingProfile?.authKind === 'oauth';
  const isLiveSnapshot =
    editingProfile?.authKind === 'live_snapshot' || isOAuth;

  // 048：Pi 原生极简模式——非快照 + pi + piNativeBuiltin === 'true' 且
  // provider id 属 Pi 原生内置集合（与后端 NATIVE_BUILTIN_PROVIDERS 同源）。
  // 088（S2-B/D4）：OMP 退出配置体系，不再走本分支。
  // 命中时主视区只留供应商卡（含变体切换）+ Profile 名称 + API Key + 绿色提示条；
  // 其余表单段全部默认折叠进「高级设置与自定义覆写」。切到非原生预设/其他 Agent
  // 即自动回完整表单（零回归）。
  const isPiNativeSimpleMode =
    !isLiveSnapshot &&
    agent === 'pi' &&
    providerOptions.piNativeBuiltin === 'true' &&
    PI_NATIVE_BUILTIN_IDS.has((providerOptions.piProviderId ?? '').trim());

  const setOption = (key: string, value: string) => {
    setProviderOptions((prev) => {
      const next = { ...prev };
      if (value === '') {
        delete next[key];
      } else {
        next[key] = value;
      }
      return next;
    });
  };

  const handleSubagentModelChange = (next: string) => {
    if (!subagentSpec) return;
    setProviderOptions((prev) => {
      const opts = { ...prev };
      if (next.trim() !== '') {
        opts[subagentSpec.optionKey] = next;
        // 后端 clear 标记优先于值：重填模型时必须撤除清除键
        if (subagentSpec.clearKey) delete opts[subagentSpec.clearKey];
        // Codex 推理强度清除键同在后端 subagent_clear 全局清除范围，残留会连带
        // 抹掉刚写入的 default_subagent_model
        delete opts.codexSubagentReasoningEffortClear;
      } else {
        delete opts[subagentSpec.optionKey];
      }
      // 通用回退键不与平台专属键并存，保证唯一写入口
      if (subagentSpec.optionKey !== 'subagentModel') delete opts.subagentModel;
      return opts;
    });
  };

  const handleClearSubagentModel = () => {
    if (!subagentSpec) return;
    setProviderOptions((prev) => {
      const opts = { ...prev };
      delete opts[subagentSpec.optionKey];
      if (subagentSpec.optionKey !== 'subagentModel') delete opts.subagentModel;
      // claude 无清除键：后端每次保存自动剥离 CLAUDE_CODE_SUBAGENT_MODEL，清值即可
      if (subagentSpec.clearKey) opts[subagentSpec.clearKey] = 'true';
      // Codex：清空子代理模型时同步清除推理强度（后端 codex.rs 任一 subagent_clear
      // 命中即全局抹掉 default_subagent_reasoning_effort）
      if (agent === 'codex') {
        delete opts.codexSubagentReasoningEffort;
        opts.codexSubagentReasoningEffortClear = 'true';
      }
      return opts;
    });
  };

  // Codex 子代理推理强度（[agents].default_subagent_reasoning_effort）：
  // 「默认强度」与清空都同步设 codexSubagentReasoningEffortClear = 'true'
  const handleSubagentEffortChange = (next: string) => {
    setProviderOptions((prev) => {
      const opts = { ...prev };
      if (next) {
        opts.codexSubagentReasoningEffort = next;
        // 重填时撤除全部子代理清除键（后端 subagent_clear 优先于写入）
        delete opts.codexSubagentReasoningEffortClear;
        delete opts.codexSubagentModelClear;
        delete opts.subagentModelClear;
      } else {
        delete opts.codexSubagentReasoningEffort;
        opts.codexSubagentReasoningEffortClear = 'true';
      }
      return opts;
    });
  };

  const handleCodexCatalogChange = (raw: string | undefined) => {
    setProviderOptions((prev) => {
      const opts = { ...prev };
      if (raw) opts.codexModelConfigs = raw;
      else delete opts.codexModelConfigs;
      return opts;
    });
  };

  // Claude 角色表行：实际请求模型剥 [1M] 展示，写回时按该行勾选态还原标记
  const claudeRoleValue = (modelKey: string): string => {
    const direct = providerOptions[modelKey]?.trim();
    if (direct) return direct;
    // Subagent 行回退通用键（与后端 claude.rs claudeSubagentModel || subagentModel 一致）
    if (modelKey === 'claudeSubagentModel') {
      return providerOptions.subagentModel?.trim() ?? '';
    }
    return '';
  };

  const writeClaudeRoleModel = (
    modelKey: string,
    bareNext: string,
    oneM: boolean,
  ) => {
    setProviderOptions((prev) => {
      const opts = { ...prev };
      const bare = bareNext.trim();
      const stored = bare === '' ? '' : setClaudeOneMMarker(bare, oneM);
      if (stored === '') {
        delete opts[modelKey];
      } else {
        opts[modelKey] = stored;
      }
      // 写入平台专属键后移除通用回退键，保证唯一写入口（与 handleSubagentModelChange 一致）
      if (modelKey === 'claudeSubagentModel') delete opts.subagentModel;
      return opts;
    });
  };

  const handleSelectAgent = (nextAgent: AgentKind) => {
    if (isEdit || nextAgent === agent) return;
    if (!AGENTS[nextAgent].supportsApiPreset) return;
    setTestResult(null);

    if (activePreset && activePreset.id !== 'custom') {
      const prevResolved = activePreset.resolveForAgent(agent);
      const nextResolved = activePreset.resolveForAgent(nextAgent);
      const currentUrl = baseUrl.trim();
      const currentModel = model.trim();
      if (!currentUrl || currentUrl === prevResolved.baseUrl) {
        setBaseUrl(nextResolved.baseUrl);
        if (!currentModel || currentModel === prevResolved.model) {
          setModel(nextResolved.model);
        }
        const nextOptions = { ...nextResolved.providerOptions };
        const key = configsKeyForAgent(nextAgent);
        if (key) {
          // 预设随平台协议切换时，模型能力列表同步重种
          const configs = seedModelConfigsForPreset(
            nextAgent,
            activePreset.id,
            nextResolved.baseUrl,
          );
          if (configs.length > 0) {
            nextOptions[key] = serializeModelConfigs(configs, nextAgent);
          }
        }
        setProviderOptions(nextOptions);
      }
    }

    if (
      !isClone &&
      activePreset &&
      activePreset.id !== 'custom' &&
      name.trim() ===
        `${AGENTS[agent].shortLabel.toLowerCase()}-${activePreset.id}`
    ) {
      setName(
        `${AGENTS[nextAgent].shortLabel.toLowerCase()}-${activePreset.id}`,
      );
    }

    setAgent(nextAgent);
  };

  const applyPreset = (preset: RichApiPreset) => {
    const resolved = preset.resolveForAgent(agent);
    const nextOptions = { ...resolved.providerOptions };
    const key = configsKeyForAgent(agent);
    if (key) {
      // 预设切换时，模型能力列表联动重置为新预设的清单
      const configs = seedModelConfigsForPreset(agent, preset.id, resolved.baseUrl);
      if (configs.length > 0) {
        nextOptions[key] = serializeModelConfigs(configs, agent);
      }
    }
    setActivePresetId(preset.id);
    setBaseUrl(resolved.baseUrl);
    setModel(resolved.model);
    setProviderOptions(nextOptions);
    setTestResult(null);
    setFetchedModels([]);
    setFetchedModelDetails([]);

    const isAutoName =
      !name.trim() ||
      /^[a-z0-9]+-[a-z0-9-]+$/i.test(name.trim());
    if (!isEdit && !isClone && isAutoName) {
      setName(
        preset.id === 'custom'
          ? ''
          : `${AGENTS[agent].shortLabel.toLowerCase()}-${preset.id}`,
      );
    }
  };

  const handleSelectCandidateEndpoint = (url: string) => {
    setBaseUrl(url);
    setTestResult(null);
    setFetchedModels([]);
    setFetchedModelDetails([]);
    if (!activePreset) return;
    const found = findPresetBinding(activePreset.id, agent, url);
    if (
      !found ||
      normalizeUrlForMatch(found.binding.baseUrl) !== normalizeUrlForMatch(url)
    ) {
      return;
    }
    // 套餐/地区端点切换：联动 provider id、鉴权模式、默认模型与模型能力列表
    const nextOptions = buildPresetProviderOptions(agent, found.vendor, found.binding);
    const key = configsKeyForAgent(agent);
    if (key) {
      const configs = seedModelConfigsForBinding(agent, found.binding);
      if (configs.length > 0) {
        nextOptions[key] = serializeModelConfigs(configs, agent);
      }
    }
    setModel(found.binding.defaultModel);
    setProviderOptions(nextOptions);
  };

  const effectiveApiKeyForProbe =
    isEdit && (!apiKeyDirty || clearApiKey) ? undefined : apiKey.trim() || undefined;

  const isShowingMaskedPlaceholder =
    isEdit &&
    Boolean(detail?.hasApiKey) &&
    !apiKeyDirty &&
    !clearApiKey &&
    revealedKey === null;

  /**
   * B7-03（防密钥定向探测外泄）：仅当表单未修改 API Key、未勾选清除密钥，且 baseUrl 与
   * modelsUrlOverride 与原档案完全一致时，才允许向后端透传 fallbackProfileId 复用已存密钥。
   */
  const resolveProbeProfileId = (
    trimmedUrl: string,
    currentModelsUrlOverride: string | undefined,
  ): { profileId?: string; blockedByUrlChange: boolean } => {
    const candidateId =
      editingProfile?.id ??
      (cloneFrom && !apiKey.trim() && agent === cloneFrom.agent
        ? cloneFrom.id
        : undefined);
    if (!candidateId || clearApiKey) {
      return { profileId: undefined, blockedByUrlChange: false };
    }
    const baseUnchanged = trimmedUrl === initialBaseUrl.trim();
    const overrideUnchanged =
      (currentModelsUrlOverride?.trim() ?? '') === initialModelsUrlOverride.trim();
    if (isEdit && apiKeyDirty) {
      return { profileId: undefined, blockedByUrlChange: false };
    }
    if (!baseUnchanged || !overrideUnchanged) {
      return {
        profileId: undefined,
        blockedByUrlChange: !effectiveApiKeyForProbe,
      };
    }
    return { profileId: candidateId, blockedByUrlChange: false };
  };

  const handleToggleShowKey = async () => {
    if (showKey) {
      setShowKey(false);
      return;
    }
    if (isShowingMaskedPlaceholder && editingProfile) {
      setRevealingKey(true);
      try {
        const res = await api.revealProfileKey(editingProfile.id);
        if (res.apiKey) {
          setRevealedKey(res.apiKey);
          setApiKey(res.apiKey);
          setShowKey(true);
        } else {
          toast.info(t('该 Profile 未存储 API Key'));
        }
      } catch (err) {
        const msg = err instanceof ApiError ? err.message : t('读取 API Key 失败');
        toast.error(t('无法显示密钥'), msg);
      } finally {
        setRevealingKey(false);
      }
      return;
    }
    setShowKey(true);
  };

  const handleTestEndpoint = async () => {
    const trimmedUrl = baseUrl.trim();
    if (!trimmedUrl) {
      toast.warning(t('请先填写 Base URL 再测试连接'));
      return;
    }

    const cleanedOptions = sanitizeRecord(providerOptions);
    const modelsUrlOverride =
      cleanedOptions.modelsUrlOverride?.trim() ||
      resolvedActivePreset?.modelsUrlOverride?.trim() ||
      undefined;
    const { profileId: fallbackProfileId, blockedByUrlChange } =
      resolveProbeProfileId(trimmedUrl, cleanedOptions.modelsUrlOverride?.trim());
    if (blockedByUrlChange) {
      toast.warning(
        t('端点 URL 已变更，请先输入新端点的 API Key 再测试连接（不会自动复用旧档案密钥）'),
      );
      return;
    }

    setTestingEndpoint(true);
    setTestResult(null);
    try {
      const res = await api.testEndpoint({
        agent,
        baseUrl: trimmedUrl,
        apiKey: effectiveApiKeyForProbe,
        profileId: fallbackProfileId,
        modelsUrlOverride,
        providerOptions:
          Object.keys(cleanedOptions).length > 0 ? cleanedOptions : undefined,
      });
      setTestResult(res);
      const list =
        res.models && res.models.length > 0 ? res.models : res.modelsSample;
      if (list.length > 0) {
        setFetchedModels(list);
      }
      if (res.ok) {
        toast.success(t('端点连通性测试通过'), `${res.latencyMs}ms · ${res.message}`);
      } else {
        toast.warning(t('端点响应异常'), res.message);
      }
    } catch (err) {
      const msg = err instanceof ApiError ? err.message : t('端点连通性测试失败');
      setTestResult({
        ok: false,
        statusCode: err instanceof ApiError ? err.status : null,
        latencyMs: 0,
        endpointUrl: trimmedUrl,
        message: msg,
        modelsSample: [],
      });
      toast.error(t('测试连接失败'), msg);
    } finally {
      setTestingEndpoint(false);
    }
  };

  const handleFetchModels = async () => {
    const trimmedUrl = baseUrl.trim();
    const cleanedOptions = sanitizeRecord(providerOptions);
    const modelsUrlOverride =
      cleanedOptions.modelsUrlOverride?.trim() ||
      resolvedActivePreset?.modelsUrlOverride?.trim() ||
      undefined;
    const { profileId: fallbackProfileId, blockedByUrlChange } =
      resolveProbeProfileId(trimmedUrl, cleanedOptions.modelsUrlOverride?.trim());
    if (blockedByUrlChange) {
      toast.warning(
        t('端点 URL 已变更，请先输入新端点的 API Key 再拉取模型（不会自动复用旧档案密钥）'),
      );
      return;
    }

    setFetchingModels(true);
    try {
      const res = await api.fetchModels({
        agent,
        baseUrl: trimmedUrl || undefined,
        apiKey: effectiveApiKeyForProbe,
        profileId: fallbackProfileId,
        modelsUrlOverride,
        providerOptions:
          Object.keys(cleanedOptions).length > 0 ? cleanedOptions : undefined,
      });
      if (res.ok && res.models.length > 0) {
        setFetchedModels(res.models);
        setFetchedModelDetails(res.modelDetails ?? []);
        toast.success(
          t('已获取 {count} 个模型', { count: res.models.length }),
          t('可在模型输入框右侧下拉选择'),
        );
      } else {
        toast.warning(t('未能获取模型列表'), res.message);
      }
    } catch (err) {
      const msg = err instanceof ApiError ? err.message : t('获取模型列表失败');
      toast.error(t('获取模型列表失败'), msg);
    } finally {
      setFetchingModels(false);
    }
  };

  const handleCopyPreview = async () => {
    const ok = await copyTextToClipboard(configPreview.content);
    if (ok) {
      setCopiedPreview(true);
      toast.success(t('已复制脱敏配置预览'));
      window.setTimeout(() => setCopiedPreview(false), 1800);
    } else {
      toast.error(t('复制失败，请手动选中复制'));
    }
  };

  const handleAddEnvRow = () => {
    setEnvPairs((prev) => [...prev, { key: '', value: '' }]);
  };

  const handleRemoveEnvRow = (index: number) => {
    setEnvPairs((prev) => prev.filter((_, i) => i !== index));
  };

  const handleSubmit = async (e: React.FormEvent) => {
    e.preventDefault();
    // 088（S2-B/D4）：OMP 退出配置体系，任何历史 omp 卡都不允许新建/保存配置
    if (isRetiredOmpAgent) {
      toast.warning(t('OMP 已退出配置体系，仅保留历史档案展示与已有实例启动，不支持新建或保存配置。'));
      return;
    }
    if (!name.trim()) {
      toast.warning(t('请填写 Profile 名称'));
      return;
    }

    const tags = tagsInput
      .split(',')
      .map((s) => s.trim())
      .filter(Boolean);

    const cleanedOptions = sanitizeRecord(providerOptions);
    // R3（030·S3）：编辑态原有非空 claudeAutoCompactWindow 而当前表单已清空时，注入清除标记
    //（与 subagentModelClear 同构），否则后端保留旧值导致表单侧清不掉 Claude Compact 窗口；
    // 仅编辑更新路径需要（新建/克隆无旧值可清），重填新值时不注入
    if (
      isEdit &&
      editingProfile?.agent === 'claude' &&
      hadClaudeCompactWindow &&
      !cleanedOptions.claudeAutoCompactWindow?.trim()
    ) {
      cleanedOptions.claudeAutoCompactWindowClear = 'true';
    }

    setSubmitting(true);
    try {
      let saved: ProfileSummary;
      if (isEdit && editingProfile) {
        let extraEnvPatch: Record<string, string | null> | undefined;
        if (!isLiveSnapshot) {
          const patch: Record<string, string | null> = {};
          const currentKeys = new Set(
            envPairs.map((pair) => pair.key.trim()).filter(Boolean),
          );
          for (const origKey of initialExtraEnvKeys) {
            if (!currentKeys.has(origKey)) {
              patch[origKey] = null;
            }
          }
          for (const pair of envPairs) {
            const k = pair.key.trim();
            if (k && pair.value !== '') {
              patch[k] = pair.value;
            }
          }
          if (Object.keys(patch).length > 0) {
            extraEnvPatch = patch;
          }
        }
        saved = await api.updateProfile(editingProfile.id, {
          name: name.trim(),
          apiKey:
            !isLiveSnapshot && !clearApiKey && apiKeyDirty && apiKey.trim()
              ? apiKey.trim()
              : undefined,
          clearApiKey: !isLiveSnapshot && clearApiKey ? true : undefined,
          baseUrl: !isLiveSnapshot ? baseUrl.trim() : undefined,
          model: !isLiveSnapshot ? model.trim() : undefined,
          extraEnvPatch,
          providerOptions: !isLiveSnapshot ? cleanedOptions : undefined,
          tags,
          notes: notes.trim(),
        });
        toast.success(t('Profile 已更新'), saved.name);
      } else {
        saved = await api.createProfile({
          agent,
          name: name.trim(),
          authKind: 'api_key',
          apiKey: apiKey.trim() || undefined,
          baseUrl: baseUrl.trim() || undefined,
          model: model.trim() || undefined,
          extraEnv:
            Object.keys(extraEnvRecord).length > 0 ? extraEnvRecord : undefined,
          providerOptions:
            Object.keys(cleanedOptions).length > 0 ? cleanedOptions : undefined,
          tags: tags.length > 0 ? tags : undefined,
          notes: notes.trim() || undefined,
        });
        toast.success(
          isClone ? t('已复制并创建 API 预设') : t('已创建 API 预设'),
          `${AGENTS[agent].label} · ${saved.name}`,
        );
      }
      onSaved(saved);
      onClose();
    } catch (err) {
      const msg = err instanceof ApiError ? err.message : t('保存 Profile 失败');
      toast.error(t('保存失败'), msg);
    } finally {
      setSubmitting(false);
    }
  };

  const endpointCandidates = resolvedActivePreset?.endpointCandidates ?? [];
  const endpointLabels = resolvedActivePreset?.endpointLabels ?? {};
  const isPiFamily = agent === 'pi';

  return (
    <div className="fixed inset-0 z-50 flex items-center justify-center bg-slate-950/75 p-4 backdrop-blur-sm">
      <div className="max-h-[92vh] w-full max-w-3xl overflow-y-auto rounded-2xl border border-sky-200/80 bg-white/95 p-6 shadow-2xl shadow-sky-950/15 backdrop-blur-md dark:border-slate-800 dark:bg-slate-900">
        {/* Header */}
        <div className="flex items-start justify-between gap-3">
          <div className="flex items-center gap-3">
            <div className="flex h-10 w-10 items-center justify-center rounded-xl bg-indigo-500/10 text-indigo-600 dark:text-indigo-400">
              {isClone ? (
                <CopyPlus className="h-5 w-5" />
              ) : (
                <KeyRound className="h-5 w-5" />
              )}
            </div>
            <div>
              <h3 className="text-base font-semibold text-slate-900 dark:text-slate-100">
                {isEdit
                  ? isOAuth
                    ? t('编辑 OAuth 账号元数据')
                    : isLiveSnapshot
                      ? t('编辑本机快照元数据')
                      : t('编辑 API 预设')
                  : isClone
                    ? t('复制预设到目标平台 · 源：{label}', { label: AGENTS[cloneFrom!.agent].shortLabel })
                    : t('新建 API 预设')}
              </h3>
              <p className="mt-0.5 text-xs text-slate-500 dark:text-slate-400">
                {isOAuth
                  ? t('OAuth 账号凭据受 AES-256-GCM 保护，支持更新名称、标签与备注')
                  : isLiveSnapshot
                    ? t('原生快照凭据受 AES-256-GCM 保护，支持更新名称、标签与备注')
                    : isClone
                      ? t('已预填源预设的端点、模型与协议参数；切换目标平台并填入 API Key 即可快速复用')
                      : t('支持置顶常用厂商快填、分平台协议配置、连通性检测与脱敏配置预览')}
              </p>
            </div>
          </div>
          <button
            type="button"
            disabled={submitting}
            onClick={onClose}
            className="rounded-lg p-1.5 text-slate-400 transition-colors hover:bg-slate-100 hover:text-slate-600 dark:hover:bg-slate-800 dark:hover:text-slate-200"
          >
            <X className="h-4 w-4" />
          </button>
        </div>

        <form onSubmit={handleSubmit} className="mt-5 space-y-5">
          {/* 1. Agent Platform Selection */}
          <div>
            <div className="mb-2 flex items-center justify-between">
              <label className="text-xs font-semibold text-slate-700 dark:text-slate-300">
                {t('所属 Agent 平台')}
              </label>
              {isClone ? (
                <span className="text-[11px] text-indigo-600 dark:text-indigo-400">
                  {t('可切换任意目标平台，自动适配兼容协议')}
                </span>
              ) : null}
            </div>
            <div className="grid grid-cols-3 gap-2 sm:grid-cols-4 lg:grid-cols-6">
              {AGENT_ORDER.filter(
                (kind) =>
                  kind !== 'omp' &&
                  (isEdit || AGENTS[kind].supportsApiPreset),
              ).map((kind) => {
                const meta = AGENTS[kind];
                const selected = agent === kind;
                return (
                  <button
                    key={kind}
                    type="button"
                    disabled={isEdit}
                    onClick={() => handleSelectAgent(kind)}
                    className={`flex items-center justify-center gap-1.5 rounded-xl border px-2.5 py-2 text-xs font-medium transition-all disabled:cursor-not-allowed disabled:opacity-65 ${
                      selected
                        ? 'border-indigo-500 bg-indigo-500/15 text-indigo-700 shadow-sm shadow-indigo-500/10 ring-1 ring-indigo-500/25 dark:text-indigo-300'
                        : 'border-sky-200/70 bg-sky-50/45 text-slate-700 hover:border-sky-300 hover:bg-sky-50 dark:border-slate-800 dark:bg-slate-950 dark:text-slate-400 dark:hover:bg-slate-800'
                    }`}
                  >
                    <AgentBrandIcon agent={kind} size={14} />
                    <span className="truncate">
                      {meta.shortLabel === 'Agy' ? 'Antigravity' : meta.shortLabel}
                    </span>
                  </button>
                );
              })}
            </div>
          </div>

          {/* 088（S2-B/D4）：OMP 已退出配置体系——历史 omp 卡只读展示，禁止新建/保存 */}
          {isRetiredOmpAgent ? (
            <div className="flex items-start gap-2 rounded-xl border border-amber-500/30 bg-amber-500/10 px-3 py-2.5 text-xs text-amber-800 dark:text-amber-200">
              <AlertTriangle className="mt-0.5 h-4 w-4 shrink-0 text-amber-500" />
              <span>
                {t('OMP 已退出配置体系，仅保留历史档案展示与已有实例启动，不支持新建或保存配置。')}
              </span>
            </div>
          ) : null}

          {/* 历史兼容提示：zcode / devin 不再支持新建 API 预设，旧 API profile 仍可编辑保存 */}
          {!isRetiredOmpAgent && isEdit && !isLiveSnapshot && !AGENTS[agent].supportsApiPreset ? (
            <div className="flex items-start gap-2 rounded-xl border border-amber-500/30 bg-amber-500/10 px-3 py-2.5 text-xs text-amber-800 dark:text-amber-200">
              <AlertTriangle className="mt-0.5 h-4 w-4 shrink-0 text-amber-500" />
              <span>
                {AGENTS[agent].label}
                {t('仅支持官方鉴权/快照登录，不支持第三方 API 注入。当前打开的是历史 API 预设：仍可保存更新或在 Profile 列表中删除；新建入口已对该平台关闭。')}
              </span>
            </div>
          ) : null}

          {/* 2. Quick Preset Templates */}
          {!isLiveSnapshot ? (
            <div className="rounded-2xl border border-sky-200/70 bg-sky-50/55 p-3.5 dark:border-slate-800 dark:bg-slate-950/60">
              <div className="mb-2.5 flex flex-wrap items-center justify-between gap-2">
                <div className="flex items-center gap-1.5 text-xs font-semibold text-slate-800 dark:text-slate-200">
                  <Sparkles className="h-3.5 w-3.5 text-indigo-500" />
                  {t('常用置顶 · 智谱 GLM / Kimi / DeepSeek / OpenCode Go')}
                </div>
                <span className="text-[11px] text-slate-500 dark:text-slate-400">
                  {t('自动按 {label} 适配协议与模型槽位', { label: AGENTS[agent].shortLabel })}
                </span>
              </div>

              <div className="grid grid-cols-2 gap-2 sm:grid-cols-4">
                {PINNED_API_PRESETS.map((preset) => {
                  const resolved = preset.resolveForAgent(agent);
                  const selected = activePresetId === preset.id;
                  return (
                    <button
                      key={preset.id}
                      type="button"
                      onClick={() => applyPreset(preset)}
                      title={resolved.hint}
                      className={`group flex flex-col items-start gap-1 rounded-xl border p-2.5 text-left transition-all ${
                        selected
                          ? 'border-indigo-500 bg-white shadow-sm shadow-indigo-500/10 ring-1 ring-indigo-500/30 dark:bg-slate-900'
                          : `bg-white/85 hover:bg-white dark:bg-slate-900/75 dark:hover:bg-slate-900 ${preset.accentClass}`
                      }`}
                    >
                      <div className="flex w-full items-center justify-between gap-1.5">
                        <span className="inline-flex items-center gap-1.5 text-xs font-semibold text-slate-900 dark:text-slate-100">
                          <span
                            className={`h-2 w-2 rounded-full ${preset.dotClass}`}
                          />
                          {preset.shortLabel}
                        </span>
                        {selected ? (
                          <Check className="h-3.5 w-3.5 text-indigo-500" />
                        ) : null}
                      </div>
                      <span className="rounded bg-slate-100 px-1.5 py-0.5 text-[10px] font-medium text-slate-600 dark:bg-slate-800 dark:text-slate-300">
                        {resolved.protocolBadge}
                      </span>
                    </button>
                  );
                })}
              </div>

              {/* Expandable Extended Presets */}
              <div className="mt-2.5 border-t border-sky-200/60 pt-2.5 dark:border-slate-800">
                <button
                  type="button"
                  onClick={() => setShowMorePresets((v) => !v)}
                  className="inline-flex items-center gap-1.5 text-xs font-medium text-slate-600 transition-colors hover:text-indigo-600 dark:text-slate-400 dark:hover:text-indigo-300"
                >
                  {showMorePresets ? (
                    <ChevronUp className="h-3.5 w-3.5" />
                  ) : (
                    <ChevronDown className="h-3.5 w-3.5" />
                  )}
                  {t('更多模板 · 自定义兼容端点（Gemini / Grok / Antigravity 等自填）')}
                </button>

                {showMorePresets ? (
                  <div className="mt-2.5 flex flex-wrap gap-1.5">
                    {EXTENDED_API_PRESETS.map((preset) => {
                      const resolved = preset.resolveForAgent(agent);
                      const selected = activePresetId === preset.id;
                      return (
                        <button
                          key={preset.id}
                          type="button"
                          onClick={() => applyPreset(preset)}
                          title={resolved.hint}
                          className={`inline-flex items-center gap-1.5 rounded-lg border px-2.5 py-1 text-xs font-medium transition-colors ${
                            selected
                              ? 'border-indigo-500 bg-indigo-500/15 text-indigo-700 dark:text-indigo-300'
                              : 'border-sky-200/80 bg-white/85 text-slate-700 hover:border-indigo-400 hover:text-indigo-600 dark:border-slate-700 dark:bg-slate-900 dark:text-slate-300 dark:hover:border-indigo-500/60 dark:hover:text-indigo-300'
                          }`}
                        >
                          <span
                            className={`h-1.5 w-1.5 rounded-full ${preset.dotClass}`}
                          />
                          {preset.label}
                        </button>
                      );
                    })}
                  </div>
                ) : null}
              </div>

              {resolvedActivePreset?.compatNotice ? (
                <div className="mt-2.5 flex items-start gap-2 rounded-lg border border-amber-500/30 bg-amber-500/10 px-3 py-2 text-[11px] text-amber-800 dark:text-amber-200">
                  <AlertTriangle className="mt-0.5 h-3.5 w-3.5 shrink-0 text-amber-500" />
                  <span>{resolvedActivePreset.compatNotice}</span>
                </div>
              ) : resolvedActivePreset?.hint ? (
                <p className="mt-2 text-[11px] text-slate-500 dark:text-slate-400">
                  {resolvedActivePreset.hint}
                </p>
              ) : null}
            </div>
          ) : null}

          {/* Snapshot files info for live_snapshot / oauth */}
          {isLiveSnapshot ? (
            <div className="rounded-xl border border-sky-200/70 bg-sky-50/55 p-3.5 dark:border-slate-800 dark:bg-slate-950">
              <div className="text-xs font-medium text-slate-700 dark:text-slate-300">
                {t('快照包含文件')}
              </div>
              {loadingDetail ? (
                <div className="mt-1.5 flex items-center gap-2 text-xs text-slate-400">
                  <Loader2 className="h-3.5 w-3.5 animate-spin" />
                  {t('加载详情中...')}
                </div>
              ) : detail?.snapshotFiles?.length ? (
                <div className="mt-2 flex flex-wrap gap-1.5">
                  {detail.snapshotFiles.map((file) => (
                    <span
                      key={file}
                      className="rounded border border-slate-200 bg-white px-2 py-0.5 font-mono text-[11px] text-slate-600 dark:border-slate-800 dark:bg-slate-900 dark:text-slate-400"
                    >
                      {file}
                    </span>
                  ))}
                </div>
              ) : (
                <p className="mt-1 font-mono text-xs text-slate-500">
                  {editingProfile?.credentialHint}
                </p>
              )}
            </div>
          ) : null}

          {/* 3. Basic Auth Fields */}
          <div className="grid gap-4 sm:grid-cols-2">
            <div>
              <label className="mb-1.5 block text-xs font-medium text-slate-700 dark:text-slate-300">
                Profile 名称 <span className="text-rose-500">*</span>
              </label>
              <input
                type="text"
                value={name}
                onChange={(e) => setName(e.target.value)}
                placeholder={t('例如：claude-deepseek-work')}
                required
                className="w-full rounded-lg border border-slate-200 bg-slate-50 px-3 py-2 text-sm text-slate-900 outline-none focus:border-indigo-500 focus:ring-2 focus:ring-indigo-500/20 dark:border-slate-700 dark:bg-slate-950 dark:text-slate-100"
              />
            </div>

            {!isLiveSnapshot ? (
              <div>
                <label className="mb-1.5 block text-xs font-medium text-slate-700 dark:text-slate-300">
                  API Key{' '}
                  {isEdit ? (
                    <span className="font-normal text-slate-400">
                      {t('（留空不变{extra}）', { extra: detail?.hasApiKey ? t(' · 已存密钥') : '' })}
                    </span>
                  ) : isClone ? (
                    <span className="font-normal text-slate-400">
                      {t('（请填入目标密钥）')}
                    </span>
                  ) : null}
                </label>
                <div className="relative">
                  <input
                    type={showKey ? 'text' : 'password'}
                    value={
                      isShowingMaskedPlaceholder ? MASKED_KEY_SENTINEL : apiKey
                    }
                    onFocus={(e) => {
                      if (isShowingMaskedPlaceholder) {
                        e.currentTarget.select();
                      }
                    }}
                    onChange={(e) => {
                      const next = e.target.value;
                      if (clearApiKey) setClearApiKey(false);
                      if (isShowingMaskedPlaceholder) {
                        const stripped = next
                          .replaceAll('•', '')
                          .trim();
                        setApiKeyDirty(true);
                        setApiKey(stripped);
                      } else {
                        setApiKeyDirty(true);
                        setApiKey(next);
                      }
                    }}
                    disabled={clearApiKey}
                    placeholder={
                      clearApiKey
                        ? t('保存后将清除已存 API Key')
                        : isEdit
                          ? t('输入新密钥以替换（留空不改）')
                          : resolvedActivePreset?.apiKeyPlaceholder ?? 'sk-...'
                    }
                    className="w-full rounded-lg border border-slate-200 bg-slate-50 py-2 pl-3 pr-10 font-mono text-sm text-slate-900 outline-none focus:border-indigo-500 focus:ring-2 focus:ring-indigo-500/20 disabled:cursor-not-allowed disabled:opacity-60 dark:border-slate-700 dark:bg-slate-950 dark:text-slate-100"
                  />
                  <button
                    type="button"
                    disabled={revealingKey || clearApiKey}
                    onClick={handleToggleShowKey}
                    className="absolute right-2.5 top-2 rounded p-0.5 text-slate-400 hover:text-slate-600 disabled:opacity-50 dark:hover:text-slate-200"
                    title={showKey ? t('隐藏密钥') : t('显示密钥')}
                  >
                    {revealingKey ? (
                      <Loader2 className="h-4 w-4 animate-spin" />
                    ) : showKey ? (
                      <EyeOff className="h-4 w-4" />
                    ) : (
                      <Eye className="h-4 w-4" />
                    )}
                  </button>
                </div>
                {isEdit && detail?.hasApiKey ? (
                  <label className="mt-1.5 inline-flex cursor-pointer items-center gap-1.5 text-[11px] text-rose-600 select-none dark:text-rose-400">
                    <input
                      type="checkbox"
                      checked={clearApiKey}
                      onChange={(e) => {
                        const checked = e.target.checked;
                        setClearApiKey(checked);
                        if (checked) {
                          setApiKey('');
                          setApiKeyDirty(false);
                          setShowKey(false);
                        }
                      }}
                      className="h-3.5 w-3.5 rounded border-slate-300 text-rose-600 focus:ring-rose-500"
                    />
                    <span>{t('清除已存 API Key')}</span>
                  </label>
                ) : null}
              </div>
            ) : null}
          </div>

          {/* 048：Pi 原生极简模式主视区（① 供应商卡含套餐/地区变体切换 ② 绿色提示条 ③ 高级折叠开关） */}
          {isPiNativeSimpleMode ? (
            <>
              {activePreset ? (
                <div className="rounded-2xl border border-sky-200/70 bg-sky-50/55 p-3.5 dark:border-slate-800 dark:bg-slate-950/60">
                  <div className="flex flex-wrap items-center gap-2">
                    <span
                      className={`h-2 w-2 rounded-full ${activePreset.dotClass}`}
                    />
                    <span className="text-xs font-semibold text-slate-900 dark:text-slate-100">
                      {activePreset.shortLabel}
                    </span>
                    <span className="rounded bg-slate-100 px-1.5 py-0.5 text-[10px] font-medium text-slate-600 dark:bg-slate-800 dark:text-slate-300">
                      {t('原生内置 · {id}', { id: providerOptions.piProviderId })}
                    </span>
                  </div>
                  {endpointCandidates.length > 1 ? (
                    <div className="mt-2 flex flex-wrap items-center gap-1.5">
                      <span className="text-[11px] text-slate-500 dark:text-slate-400">
                        {t('套餐/地区:')}
                      </span>
                      {endpointCandidates.map((candidate) => {
                        const active = baseUrl.trim() === candidate;
                        const label = endpointLabels[candidate];
                        return (
                          <button
                            key={candidate}
                            type="button"
                            onClick={() =>
                              handleSelectCandidateEndpoint(candidate)
                            }
                            className={`inline-flex items-center gap-1 rounded-md border px-2 py-0.5 font-mono text-[11px] transition-colors ${
                              active
                                ? 'border-indigo-500 bg-indigo-500/15 text-indigo-700 dark:text-indigo-300'
                                : 'border-slate-200 bg-white text-slate-600 hover:border-indigo-400 hover:text-indigo-600 dark:border-slate-700 dark:bg-slate-950 dark:text-slate-400 dark:hover:text-indigo-300'
                            }`}
                          >
                            {label ? (
                              <span className="font-sans font-medium">{label} ·</span>
                            ) : null}
                            <span className="max-w-[220px] truncate">{candidate}</span>
                          </button>
                        );
                      })}
                    </div>
                  ) : null}
                </div>
              ) : null}
              <div className="flex items-start gap-2 rounded-xl border border-emerald-500/30 bg-emerald-500/10 px-3 py-2.5 text-xs text-emerald-800 dark:border-emerald-500/25 dark:bg-emerald-500/10 dark:text-emerald-200">
                <CheckCircle2 className="mt-0.5 h-4 w-4 shrink-0 text-emerald-500" />
                <span>
                  {t('只需填 API Key，保存后自动生效（不动老模型），选用模型请到顶部『全局运行配置』手动添加')}
                </span>
              </div>
              <button
                type="button"
                onClick={() => setShowAdvancedOverrides((v) => !v)}
                className="inline-flex w-fit items-center gap-1.5 text-xs font-medium text-slate-600 transition-colors hover:text-indigo-600 dark:text-slate-400 dark:hover:text-indigo-300"
              >
                {showAdvancedOverrides ? (
                  <ChevronUp className="h-3.5 w-3.5" />
                ) : (
                  <ChevronDown className="h-3.5 w-3.5" />
                )}
                {t('高级设置与自定义覆写（一般无需修改）')}
              </button>
            </>
          ) : null}

          {!isLiveSnapshot && (!isPiNativeSimpleMode || showAdvancedOverrides) ? (
            <>
              <div className="grid gap-4 sm:grid-cols-12">
                <div className="sm:col-span-7">
                  <div className="mb-1.5 flex items-center justify-between gap-2">
                    <label className="text-xs font-medium text-slate-700 dark:text-slate-300">
                      {t('Base URL（可选）')}
                    </label>
                    <button
                      type="button"
                      disabled={testingEndpoint || !baseUrl.trim()}
                      onClick={handleTestEndpoint}
                      className="inline-flex items-center gap-1.5 rounded-lg border border-indigo-500/35 bg-indigo-500/10 px-2.5 py-1 text-[11px] font-medium text-indigo-600 transition-colors hover:bg-indigo-500/20 disabled:cursor-not-allowed disabled:opacity-50 dark:text-indigo-300"
                    >
                      {testingEndpoint ? (
                        <Loader2 className="h-3 w-3 animate-spin" />
                      ) : (
                        <Activity className="h-3 w-3" />
                      )}
                      {testingEndpoint ? t('测试中...') : t('测试连接')}
                    </button>
                  </div>
                  <input
                    type="text"
                    value={baseUrl}
                    onChange={(e) => {
                      setBaseUrl(e.target.value);
                      setTestResult(null);
                    }}
                    placeholder="https://api.anthropic.com"
                    className="w-full rounded-lg border border-slate-200 bg-slate-50 px-3 py-2 font-mono text-sm text-slate-900 outline-none focus:border-indigo-500 focus:ring-2 focus:ring-indigo-500/20 dark:border-slate-700 dark:bg-slate-950 dark:text-slate-100"
                  />

                  {/* Candidate Endpoints Quick Switch Pills */}
                  {endpointCandidates.length > 1 ? (
                    <div className="mt-2 flex flex-wrap items-center gap-1.5">
                      <span className="text-[11px] text-slate-500 dark:text-slate-400">
                        {t('候选端点:')}
                      </span>
                      {endpointCandidates.map((candidate) => {
                        const active = baseUrl.trim() === candidate;
                        const label = endpointLabels[candidate];
                        return (
                          <button
                            key={candidate}
                            type="button"
                            onClick={() => handleSelectCandidateEndpoint(candidate)}
                            className={`inline-flex items-center gap-1 rounded-md border px-2 py-0.5 font-mono text-[11px] transition-colors ${
                              active
                                ? 'border-indigo-500 bg-indigo-500/15 text-indigo-700 dark:text-indigo-300'
                                : 'border-slate-200 bg-white text-slate-600 hover:border-indigo-400 hover:text-indigo-600 dark:border-slate-700 dark:bg-slate-950 dark:text-slate-400 dark:hover:text-indigo-300'
                            }`}
                          >
                            {label ? (
                              <span className="font-sans font-medium">
                                {label} ·
                              </span>
                            ) : null}
                            <span className="max-w-[220px] truncate">
                              {candidate}
                            </span>
                          </button>
                        );
                      })}
                    </div>
                  ) : null}
                </div>

                <div className="sm:col-span-5">
                  <div className="mb-1.5 flex items-center justify-between gap-2">
                    <label className="text-xs font-medium text-slate-700 dark:text-slate-300">
                      {t('默认 Model（可选）')}
                    </label>
                    <div className="flex items-center gap-2">
                      {agent === 'claude' ? (
                        <label
                          className="inline-flex cursor-pointer items-center gap-1 text-[11px] font-medium text-slate-600 dark:text-slate-300"
                          title={t('ANTHROPIC_MODEL 独立追加 [1M] 长上下文标记（与下方角色表各行完全独立）')}
                        >
                          <input
                            type="checkbox"
                            disabled={!model.trim()}
                            checked={hasClaudeOneMMarker(model)}
                            onChange={(e) =>
                              setModel(setClaudeOneMMarker(model, e.target.checked))
                            }
                            className="h-3.5 w-3.5 rounded accent-indigo-600 disabled:cursor-not-allowed disabled:opacity-50"
                          />
                          1M
                        </label>
                      ) : null}
                      <button
                        type="button"
                        disabled={fetchingModels || (!baseUrl.trim() && !apiKey.trim() && !editingProfile)}
                        onClick={handleFetchModels}
                        className="inline-flex items-center gap-1 rounded-lg border border-emerald-500/35 bg-emerald-500/10 px-2 py-1 text-[11px] font-medium text-emerald-700 transition-colors hover:bg-emerald-500/20 disabled:cursor-not-allowed disabled:opacity-50 dark:text-emerald-300"
                        title={t('调用端点 /models 获取可用模型并填充下拉菜单')}
                      >
                        {fetchingModels ? (
                          <Loader2 className="h-3 w-3 animate-spin" />
                        ) : (
                          <Download className="h-3 w-3" />
                        )}
                        {fetchingModels
                          ? t('获取中...')
                          : fetchedModels.length > 0
                            ? t('已获取 {count} 个', { count: fetchedModels.length })
                            : t('获取模型')}
                      </button>
                    </div>
                  </div>
                  <ModelInputWithDropdown
                    value={model}
                    onChange={setModel}
                    options={mainModelOptions}
                    placeholder={t('例如：claude-sonnet-4-6')}
                    inputClassName="w-full rounded-lg border border-slate-200 bg-slate-50 px-3 py-2 font-mono text-sm text-slate-900 outline-none focus:border-indigo-500 focus:ring-2 focus:ring-indigo-500/20 dark:border-slate-700 dark:bg-slate-950 dark:text-slate-100"
                  />
                </div>
              </div>

              {/* Endpoint Test Inline Result Badge */}
              {testResult ? (
                <div
                  className={`rounded-xl border p-3 text-xs ${
                    testResult.ok
                      ? 'border-emerald-500/35 bg-emerald-500/10 text-emerald-900 dark:text-emerald-200'
                      : 'border-rose-500/35 bg-rose-500/10 text-rose-900 dark:text-rose-200'
                  }`}
                >
                  <div className="flex flex-wrap items-center justify-between gap-2">
                    <div className="flex items-center gap-2 font-medium">
                      {testResult.ok ? (
                        <CheckCircle2 className="h-4 w-4 shrink-0 text-emerald-500" />
                      ) : (
                        <XCircle className="h-4 w-4 shrink-0 text-rose-500" />
                      )}
                      <span>{testResult.message}</span>
                    </div>
                    <div className="flex items-center gap-2 font-mono text-[11px]">
                      {testResult.statusCode ? (
                        <span className="rounded bg-white/75 px-1.5 py-0.5 dark:bg-slate-950/60">
                          HTTP {testResult.statusCode}
                        </span>
                      ) : null}
                      <span className="rounded bg-white/75 px-1.5 py-0.5 dark:bg-slate-950/60">
                        {testResult.latencyMs}ms
                      </span>
                    </div>
                  </div>

                  <div className="mt-1 truncate font-mono text-[11px] opacity-80">
                    {t('探测地址: {url}', { url: testResult.endpointUrl })}
                  </div>

                  {testResult.modelsSample.length > 0 ? (
                    <div className="mt-2 flex flex-wrap items-center gap-1.5">
                      <span className="text-[11px] opacity-85">
                        {t('可用模型样例（点击填入）:')}
                      </span>
                      {testResult.modelsSample.slice(0, 8).map((m) => (
                        <button
                          key={m}
                          type="button"
                          onClick={() => setModel(m)}
                          className="rounded border border-emerald-500/30 bg-white/85 px-1.5 py-0.5 font-mono text-[11px] text-emerald-800 transition-colors hover:bg-emerald-500/20 dark:bg-slate-950/70 dark:text-emerald-200"
                        >
                          {m}
                        </button>
                      ))}
                    </div>
                  ) : null}
                </div>
              ) : null}

              {/* 4. Platform-specific Provider Options */}
              {agent === 'claude' ? (
                <div className="space-y-3 rounded-2xl border border-amber-500/25 bg-amber-500/[0.04] p-3.5 dark:border-amber-500/20 dark:bg-amber-500/[0.03]">
                  <div className="flex items-center gap-1.5 text-xs font-semibold text-slate-800 dark:text-slate-200">
                    <SlidersHorizontal className="h-3.5 w-3.5 text-amber-500" />
                    {t('Claude Code 专属槽位与鉴权方式')}
                  </div>

                  <div className="flex flex-wrap items-center gap-3">
                    <span className="text-xs text-slate-600 dark:text-slate-400">
                      {t('鉴权变量:')}
                    </span>
                    <label className="inline-flex cursor-pointer items-center gap-1.5 text-xs text-slate-700 dark:text-slate-300">
                      <input
                        type="radio"
                        name="claudeAuthMode"
                        checked={
                          (providerOptions.claudeAuthMode ?? 'auth_token') ===
                          'auth_token'
                        }
                        onChange={() =>
                          setOption('claudeAuthMode', 'auth_token')
                        }
                        className="accent-indigo-600"
                      />
                      <span className="font-mono">ANTHROPIC_AUTH_TOKEN</span>
                      <span className="text-[11px] text-slate-400">
                        {t('(第三方常用)')}
                      </span>
                    </label>
                    <label className="inline-flex cursor-pointer items-center gap-1.5 text-xs text-slate-700 dark:text-slate-300">
                      <input
                        type="radio"
                        name="claudeAuthMode"
                        checked={providerOptions.claudeAuthMode === 'api_key'}
                        onChange={() => setOption('claudeAuthMode', 'api_key')}
                        className="accent-indigo-600"
                      />
                      <span className="font-mono">ANTHROPIC_API_KEY</span>
                      <span className="text-[11px] text-slate-400">
                        {t('(官方/聚合)')}
                      </span>
                    </label>
                  </div>

                  {/* 角色表（4 列 × 5 行，对齐 cc-switch）：角色 / 菜单显示名 / 实际请求模型 / 行独立 1M */}
                  <div className="space-y-1.5">
                    <div className="grid grid-cols-[64px_minmax(0,1fr)_minmax(0,1.35fr)_56px] items-center gap-2 px-1 text-[10px] font-medium uppercase tracking-wide text-slate-400 dark:text-slate-500">
                      <span>{t('角色')}</span>
                      <span>{t('菜单显示名')}</span>
                      <span>{t('实际请求模型')}</span>
                      <span className="text-center">1M</span>
                    </div>
                    {CLAUDE_ROLE_ROWS.map((row) => {
                      const nameKey = row.nameKey;
                      const current = claudeRoleValue(row.modelKey);
                      const bare = stripClaudeOneMMarker(current);
                      const oneM = hasClaudeOneMMarker(current);
                      return (
                        <div
                          key={row.modelKey}
                          className="grid grid-cols-[64px_minmax(0,1fr)_minmax(0,1.35fr)_56px] items-center gap-2 rounded-lg border border-slate-200/70 bg-white/70 px-2 py-1.5 dark:border-slate-700/70 dark:bg-slate-900/60"
                        >
                          <span className="truncate text-xs font-semibold text-slate-700 dark:text-slate-200">
                            {row.label}
                          </span>
                          {nameKey ? (
                            <input
                              type="text"
                              value={providerOptions[nameKey] ?? ''}
                              onChange={(e) => setOption(nameKey, e.target.value)}
                              placeholder={bare || t('自动 = 实际模型名')}
                              title={t('claude<Slot>ModelName 菜单显示名槽位（缺省回退去 [1M] 纯模型名）')}
                              className="w-full rounded-lg border border-slate-200 bg-white px-2 py-1.5 text-xs text-slate-900 outline-none focus:border-indigo-500 dark:border-slate-700 dark:bg-slate-950 dark:text-slate-100"
                            />
                          ) : (
                            <span className="truncate text-[11px] italic text-slate-400 dark:text-slate-500">
                              {t('不显示在 /model 菜单')}
                            </span>
                          )}
                          <ModelInputWithDropdown
                            value={bare}
                            onChange={(next) =>
                              writeClaudeRoleModel(row.modelKey, next, oneM)
                            }
                            options={fetchedModels}
                            placeholder={t('留空 = 继承主模型')}
                            inputClassName="w-full rounded-lg border border-slate-200 bg-white px-2 py-1.5 font-mono text-xs text-slate-900 outline-none focus:border-indigo-500 dark:border-slate-700 dark:bg-slate-950 dark:text-slate-100"
                          />
                          <label
                            className="inline-flex cursor-pointer items-center justify-center gap-1"
                            title={t('该行独立追加 [1M] 标记（{key}）', { key: row.modelKey })}
                          >
                            <input
                              type="checkbox"
                              checked={oneM}
                              onChange={(e) =>
                                writeClaudeRoleModel(row.modelKey, bare, e.target.checked)
                              }
                              className="h-3.5 w-3.5 rounded accent-indigo-600"
                            />
                            <span className="text-[10px] font-medium text-slate-500 dark:text-slate-400">
                              1M
                            </span>
                          </label>
                        </div>
                      );
                    })}
                  </div>

                  <div className="flex flex-wrap items-center justify-between gap-3 pt-1">
                    <div className="flex items-center gap-2">
                      <label className="text-[11px] font-medium text-slate-600 dark:text-slate-400">
                        API_TIMEOUT_MS
                      </label>
                      <input
                        type="text"
                        value={providerOptions.claudeTimeoutMs ?? ''}
                        onChange={(e) =>
                          setOption('claudeTimeoutMs', e.target.value)
                        }
                        placeholder="3000000"
                        className="w-28 rounded-lg border border-slate-200 bg-white px-2.5 py-1 font-mono text-xs text-slate-900 outline-none focus:border-indigo-500 dark:border-slate-700 dark:bg-slate-950 dark:text-slate-100"
                      />
                    </div>
                    <div className="flex flex-wrap items-center gap-4">
                      <label className="inline-flex cursor-pointer items-center gap-2 text-xs text-slate-700 dark:text-slate-300">
                        <input
                          type="checkbox"
                          checked={
                            providerOptions.claudeDisableTelemetry === 'true'
                          }
                          onChange={(e) =>
                            setOption(
                              'claudeDisableTelemetry',
                              e.target.checked ? 'true' : 'false',
                            )
                          }
                          className="h-3.5 w-3.5 rounded accent-indigo-600"
                        />
                        <span className="font-mono text-[11px]">
                          CLAUDE_CODE_DISABLE_NONESSENTIAL_TRAFFIC
                        </span>
                      </label>
                    </div>
                  </div>
                </div>
              ) : null}

              {agent === 'codex' ? (
                <div className="space-y-3 rounded-2xl border border-emerald-500/25 bg-emerald-500/[0.04] p-3.5 dark:border-emerald-500/20 dark:bg-emerald-500/[0.03]">
                  <div className="flex items-center gap-1.5 text-xs font-semibold text-slate-800 dark:text-slate-200">
                    <SlidersHorizontal className="h-3.5 w-3.5 text-emerald-500" />
                    {t('Codex CLI 专属 `config.toml` 协议配置')}
                  </div>

                  <div className="grid gap-3 sm:grid-cols-2 lg:grid-cols-4">
                    <div>
                      <label className="mb-1 block text-[11px] font-medium text-slate-600 dark:text-slate-400">
                        `model_provider` ID
                      </label>
                      <input
                        type="text"
                        value={providerOptions.codexModelProvider ?? ''}
                        onChange={(e) =>
                          setOption('codexModelProvider', e.target.value)
                        }
                        placeholder="openai / deepseek"
                        className="w-full rounded-lg border border-slate-200 bg-white px-2.5 py-1.5 font-mono text-xs text-slate-900 outline-none focus:border-indigo-500 dark:border-slate-700 dark:bg-slate-950 dark:text-slate-100"
                      />
                    </div>
                    <div>
                      <label className="mb-1 block text-[11px] font-medium text-slate-600 dark:text-slate-400">
                        {t('`wire_api` 协议')}
                      </label>
                      <select
                        value={providerOptions.codexWireApi ?? 'responses'}
                        onChange={(e) =>
                          setOption('codexWireApi', e.target.value)
                        }
                        className="w-full rounded-lg border border-slate-200 bg-white px-2.5 py-1.5 font-mono text-xs text-slate-900 outline-none focus:border-indigo-500 dark:border-slate-700 dark:bg-slate-950 dark:text-slate-100"
                      >
                        <option value="responses">responses</option>
                        <option value="chat">chat</option>
                      </select>
                    </div>
                    <div>
                      <label className="mb-1 block text-[11px] font-medium text-slate-600 dark:text-slate-400">
                        `model_reasoning_effort`
                      </label>
                      <select
                        value={providerOptions.codexReasoningEffort ?? ''}
                        onChange={(e) =>
                          setOption('codexReasoningEffort', e.target.value)
                        }
                        className="w-full rounded-lg border border-slate-200 bg-white px-2.5 py-1.5 font-mono text-xs text-slate-900 outline-none focus:border-indigo-500 dark:border-slate-700 dark:bg-slate-950 dark:text-slate-100"
                      >
                        <option value="">{t('默认')}</option>
                        <option value="minimal">minimal</option>
                        <option value="low">low</option>
                        <option value="medium">medium</option>
                        <option value="high">high</option>
                        <option value="xhigh">xhigh</option>
                        <option value="max">max</option>
                      </select>
                    </div>
                    <div>
                      <label className="mb-1 block text-[11px] font-medium text-slate-600 dark:text-slate-400">
                        {t('`env_key`（可选）')}
                      </label>
                      <input
                        type="text"
                        value={providerOptions.codexEnvKey ?? ''}
                        onChange={(e) =>
                          setOption('codexEnvKey', e.target.value)
                        }
                        placeholder="OPENAI_API_KEY"
                        className="w-full rounded-lg border border-slate-200 bg-white px-2.5 py-1.5 font-mono text-xs text-slate-900 outline-none focus:border-indigo-500 dark:border-slate-700 dark:bg-slate-950 dark:text-slate-100"
                      />
                    </div>
                  </div>

                  <div className="flex flex-wrap items-center gap-5 pt-1">
                    <label className="inline-flex cursor-pointer items-center gap-2 text-xs text-slate-700 dark:text-slate-300">
                      <input
                        type="checkbox"
                        checked={
                          providerOptions.codexDisableResponseStorage === 'true'
                        }
                        onChange={(e) =>
                          setOption(
                            'codexDisableResponseStorage',
                            e.target.checked ? 'true' : 'false',
                          )
                        }
                        className="h-3.5 w-3.5 rounded accent-indigo-600"
                      />
                      <span className="font-mono text-[11px]">
                        disable_response_storage
                      </span>
                    </label>
                    <label className="inline-flex cursor-pointer items-center gap-2 text-xs text-slate-700 dark:text-slate-300">
                      <input
                        type="checkbox"
                        checked={
                          providerOptions.codexRequiresOpenaiAuth === 'true'
                        }
                        onChange={(e) =>
                          setOption(
                            'codexRequiresOpenaiAuth',
                            e.target.checked ? 'true' : '',
                          )
                        }
                        className="h-3.5 w-3.5 rounded accent-indigo-600"
                      />
                      <span className="font-mono text-[11px]">
                        requires_openai_auth
                      </span>
                    </label>
                  </div>

                  <CodexCatalogEditor
                    configsRaw={providerOptions.codexModelConfigs}
                    onChange={handleCodexCatalogChange}
                    baseUrl={baseUrl}
                    availableModels={fetchedModels}
                    modelDetails={fetchedModelDetails}
                  />
                </div>
              ) : null}

              {isPiFamily ? (
                <div className="space-y-3 rounded-2xl border border-rose-500/25 bg-rose-500/[0.04] p-3.5 dark:border-rose-500/20 dark:bg-rose-500/[0.03]">
                  <div className="flex items-center gap-1.5 text-xs font-semibold text-slate-800 dark:text-slate-200">
                    <SlidersHorizontal className="h-3.5 w-3.5 text-rose-500" />
                    {t('{label} 专属 `models.json` 配置', { label: AGENTS[agent].shortLabel })}
                  </div>
                  <div className="grid gap-3 sm:grid-cols-2">
                    <div>
                      <label className="mb-1 block text-[11px] font-medium text-slate-600 dark:text-slate-400">
                        Provider ID
                      </label>
                      <input
                        type="text"
                        value={providerOptions.piProviderId ?? ''}
                        onChange={(e) =>
                          setOption('piProviderId', e.target.value)
                        }
                        placeholder="deepseek / openai"
                        className="w-full rounded-lg border border-slate-200 bg-white px-2.5 py-1.5 font-mono text-xs text-slate-900 outline-none focus:border-indigo-500 dark:border-slate-700 dark:bg-slate-950 dark:text-slate-100"
                      />
                    </div>
                    <div>
                      <label className="mb-1 block text-[11px] font-medium text-slate-600 dark:text-slate-400">
                        {t('API 协议')}
                      </label>
                      <select
                        value={
                          providerOptions.piApiProtocol ?? 'openai-completions'
                        }
                        onChange={(e) =>
                          setOption('piApiProtocol', e.target.value)
                        }
                        className="w-full rounded-lg border border-slate-200 bg-white px-2.5 py-1.5 font-mono text-xs text-slate-900 outline-none focus:border-indigo-500 dark:border-slate-700 dark:bg-slate-950 dark:text-slate-100"
                      >
                        <option value="openai-completions">
                          openai-completions
                        </option>
                        <option value="openai-responses">
                          openai-responses
                        </option>
                        <option value="anthropic-messages">
                          anthropic-messages
                        </option>
                        <option value="google-generative-ai">
                          google-generative-ai
                        </option>
                      </select>
                    </div>
                  </div>
                  <label
                    className="inline-flex w-fit cursor-pointer items-center gap-2 text-xs text-slate-700 dark:text-slate-300"
                    title={t('开启后切换 provider 时清空旧 provider 残留，models.json / auth.json 仅保留当前 provider（piExclusiveProvider）')}
                  >
                    <input
                      type="checkbox"
                      checked={providerOptions.piExclusiveProvider === 'true'}
                      onChange={(e) =>
                        setOption(
                          'piExclusiveProvider',
                          e.target.checked ? 'true' : 'false',
                        )
                      }
                      className="h-3.5 w-3.5 rounded accent-indigo-600"
                    />
                    <span>{t('严格白名单模式（清理旧 provider 残留）')}</span>
                    <span className="font-mono text-[11px] text-slate-400">
                      piExclusiveProvider
                    </span>
                  </label>
                  <ModelCapabilitiesEditor
                    agent={agent}
                    configs={modelConfigs}
                    onChange={handleModelConfigsChange}
                    baseUrl={baseUrl}
                    availableModels={fetchedModels}
                    modelDetails={fetchedModelDetails}
                  />
                </div>
              ) : null}

              {agent === 'kimi' ? (
                <div className="space-y-3 rounded-2xl border border-cyan-500/25 bg-cyan-500/[0.04] p-3.5 dark:border-cyan-500/20 dark:bg-cyan-500/[0.03]">
                  <div className="flex items-center gap-1.5 text-xs font-semibold text-slate-800 dark:text-slate-200">
                    <SlidersHorizontal className="h-3.5 w-3.5 text-cyan-500" />
                    {t('Kimi CLI 专属 Provider 配置')}
                  </div>
                  <div className="grid gap-3 sm:grid-cols-2">
                    <div>
                      <label className="mb-1 block text-[11px] font-medium text-slate-600 dark:text-slate-400">
                        Provider ID
                      </label>
                      <input
                        type="text"
                        value={providerOptions.kimiProviderId ?? ''}
                        onChange={(e) =>
                          setOption('kimiProviderId', e.target.value)
                        }
                        placeholder="moonshot"
                        className="w-full rounded-lg border border-slate-200 bg-white px-2.5 py-1.5 font-mono text-xs text-slate-900 outline-none focus:border-indigo-500 dark:border-slate-700 dark:bg-slate-950 dark:text-slate-100"
                      />
                    </div>
                    <div>
                      <label className="mb-1 block text-[11px] font-medium text-slate-600 dark:text-slate-400">
                        {t('Provider 类型')}
                      </label>
                      <select
                        value={providerOptions.kimiProviderType ?? 'kimi'}
                        onChange={(e) =>
                          setOption('kimiProviderType', e.target.value)
                        }
                        className="w-full rounded-lg border border-slate-200 bg-white px-2.5 py-1.5 font-mono text-xs text-slate-900 outline-none focus:border-indigo-500 dark:border-slate-700 dark:bg-slate-950 dark:text-slate-100"
                      >
                        <option value="kimi">kimi</option>
                        <option value="openai_legacy">openai_legacy</option>
                        <option value="anthropic">anthropic</option>
                      </select>
                    </div>
                  </div>
                  <ModelCapabilitiesEditor
                    agent={agent}
                    configs={modelConfigs}
                    onChange={handleModelConfigsChange}
                    baseUrl={baseUrl}
                    availableModels={fetchedModels}
                    modelDetails={fetchedModelDetails}
                  />
                </div>
              ) : null}

              {agent === 'opencode' || agent === 'copilot' ? (
                <div className="space-y-3 rounded-2xl border border-sky-500/25 bg-sky-500/[0.04] p-3.5 dark:border-sky-500/20 dark:bg-sky-500/[0.03]">
                  <div className="flex items-center gap-1.5 text-xs font-semibold text-slate-800 dark:text-slate-200">
                    <SlidersHorizontal className="h-3.5 w-3.5 text-sky-500" />
                    {t('{label} 逐模型能力配置', { label: AGENTS[agent].shortLabel })}
                  </div>
                  <ModelCapabilitiesEditor
                    agent={agent}
                    configs={modelConfigs}
                    onChange={handleModelConfigsChange}
                    baseUrl={baseUrl}
                    availableModels={fetchedModels}
                    modelDetails={fetchedModelDetails}
                  />
                </div>
              ) : null}

              {/* 4b. 统一「默认 Subagent 模型」设置栏（所有支持第三方 API 的 Agent；
                  claude 已由上方 5 行角色表承载，隐藏该通用块） */}
              {AGENTS[agent].supportsApiPreset && agent !== 'claude' ? (
                subagentSpec ? (
                  <div className="space-y-2.5 rounded-2xl border border-violet-500/25 bg-violet-500/[0.04] p-3.5 dark:border-violet-500/20 dark:bg-violet-500/[0.03]">
                    <div className="flex items-center gap-1.5 text-xs font-semibold text-slate-800 dark:text-slate-200">
                      <Bot className="h-3.5 w-3.5 text-violet-500" />
                      {t('默认 Subagent 模型（子代理路由）')}
                    </div>
                    <div className="flex flex-wrap items-center gap-2">
                      <div className="min-w-[220px] flex-1">
                        <ModelInputWithDropdown
                          value={subagentValue}
                          onChange={handleSubagentModelChange}
                          options={subagentModelOptions}
                          placeholder={t('留空 = 使用 CLI 自身默认，如 glm-5.3-flash')}
                          inputClassName="w-full rounded-lg border border-slate-200 bg-white px-2.5 py-1.5 font-mono text-xs text-slate-900 outline-none focus:border-indigo-500 dark:border-slate-700 dark:bg-slate-950 dark:text-slate-100"
                        />
                      </div>
                      <button
                        type="button"
                        onClick={handleClearSubagentModel}
                        title={t('清空该 Profile 的 subagent 模型，恢复 CLI 自身默认')}
                        className="inline-flex items-center gap-1 rounded-lg border border-slate-200 bg-white px-2.5 py-1.5 text-[11px] font-medium text-slate-600 transition-colors hover:border-rose-400 hover:text-rose-500 dark:border-slate-700 dark:bg-slate-900 dark:text-slate-300 dark:hover:text-rose-300"
                      >
                        <X className="h-3 w-3" />
                        {t('清空 / 恢复默认')}
                      </button>
                      {agent === 'codex' ? (
                        <div className="flex items-center gap-1.5">
                          <label
                            className="whitespace-nowrap text-[11px] font-medium text-slate-600 dark:text-slate-400"
                            title="[agents].default_subagent_reasoning_effort（codexSubagentReasoningEffort）"
                          >
                            {t('子代理推理强度')}
                          </label>
                          <select
                            value={providerOptions.codexSubagentReasoningEffort ?? ''}
                            onChange={(e) =>
                              handleSubagentEffortChange(e.target.value)
                            }
                            className="rounded-lg border border-slate-200 bg-white px-2 py-1.5 font-mono text-xs text-slate-900 outline-none focus:border-indigo-500 dark:border-slate-700 dark:bg-slate-900 dark:text-slate-100"
                          >
                            <option value="">{t('默认强度')}</option>
                            {CODEX_REASONING_LEVELS.map((level) => (
                              <option key={level} value={level}>
                                {level}
                              </option>
                            ))}
                          </select>
                        </div>
                      ) : null}
                    </div>
                    <p className="font-mono text-[11px] text-slate-500 dark:text-slate-400">
                      {t('键 {key} · {hint}', { key: subagentSpec.optionKey, hint: t(subagentSpec.persistedHint) })}
                    </p>
                  </div>
                ) : (
                  <div className="flex items-start gap-2 rounded-xl border border-slate-200 bg-slate-50/70 px-3 py-2.5 text-[11px] text-slate-500 dark:border-slate-800 dark:bg-slate-950/60 dark:text-slate-400">
                    <Bot className="mt-0.5 h-3.5 w-3.5 shrink-0" />
                    <span>
                      {AGENTS[agent].label}
                      {t('子 agent 自动继承主模型，无需单独配置。')}
                    </span>
                  </div>
                )
              ) : null}

              {/* 5. Collapsible Masked Config Preview */}
              <div className="rounded-2xl border border-sky-200/70 bg-sky-50/40 dark:border-slate-800 dark:bg-slate-950/60">
                <div className="flex flex-wrap items-center justify-between gap-2 px-3.5 py-2.5">
                  <button
                    type="button"
                    onClick={() => setShowPreview((v) => !v)}
                    className="inline-flex items-center gap-2 text-xs font-semibold text-slate-700 transition-colors hover:text-indigo-600 dark:text-slate-200 dark:hover:text-indigo-300"
                  >
                    <FileCode2 className="h-4 w-4 text-indigo-500" />
                    <span>{t('写入配置实时预览（自动脱敏）')}</span>
                    <span className="rounded border border-sky-200/80 bg-white/80 px-1.5 py-0.5 font-mono text-[10px] font-normal text-slate-600 dark:border-slate-700 dark:bg-slate-900 dark:text-slate-400">
                      {configPreview.targetFile}
                    </span>
                    {showPreview ? (
                      <ChevronUp className="h-3.5 w-3.5 text-slate-400" />
                    ) : (
                      <ChevronDown className="h-3.5 w-3.5 text-slate-400" />
                    )}
                  </button>

                  {showPreview ? (
                    <button
                      type="button"
                      onClick={handleCopyPreview}
                      className="inline-flex items-center gap-1 rounded-md border border-slate-200 bg-white px-2 py-1 text-[11px] font-medium text-slate-600 transition-colors hover:text-indigo-600 dark:border-slate-700 dark:bg-slate-900 dark:text-slate-300"
                    >
                      {copiedPreview ? (
                        <Check className="h-3 w-3 text-emerald-500" />
                      ) : (
                        <Copy className="h-3 w-3" />
                      )}
                      {copiedPreview ? t('已复制') : t('复制脱敏预览')}
                    </button>
                  ) : null}
                </div>

                {showPreview ? (
                  <div className="border-t border-sky-200/60 px-3.5 pb-3.5 pt-2.5 dark:border-slate-800">
                    {configPreview.secondaryFile ? (
                      <div className="mb-2 flex items-center gap-1.5 text-[11px] text-slate-500 dark:text-slate-400">
                        <span>{t('联动写入:')}</span>
                        <span className="rounded bg-white/80 px-1.5 py-0.5 font-mono text-[10px] dark:bg-slate-900">
                          {configPreview.secondaryFile}
                        </span>
                      </div>
                    ) : null}
                    <pre className="max-h-56 overflow-auto rounded-xl border border-slate-200/80 bg-slate-950 p-3 font-mono text-[11px] leading-relaxed text-slate-100 dark:border-slate-800">
                      {configPreview.content}
                    </pre>
                  </div>
                ) : null}
              </div>

              {/* 6. Extra Env Key-Values */}
              <div>
                <div className="mb-1.5 flex items-center justify-between">
                  <label className="text-xs font-medium text-slate-700 dark:text-slate-300">
                    {t('额外环境变量（可选）')}
                  </label>
                  <button
                    type="button"
                    onClick={handleAddEnvRow}
                    className="inline-flex items-center gap-1 rounded-md px-2 py-0.5 text-xs font-medium text-indigo-600 hover:bg-indigo-500/10 dark:text-indigo-400"
                  >
                    <Plus className="h-3.5 w-3.5" />
                    {t('添加变量')}
                  </button>
                </div>
                {envPairs.length > 0 ? (
                  <div className="space-y-2">
                    {envPairs.map((pair, idx) => (
                      <div key={idx} className="flex items-center gap-2">
                        <input
                          type="text"
                          value={pair.key}
                          onChange={(e) => {
                            const next = [...envPairs];
                            next[idx] = { ...next[idx], key: e.target.value };
                            setEnvPairs(next);
                          }}
                          placeholder="ENV_KEY"
                          className="w-2/5 rounded-lg border border-slate-200 bg-slate-50 px-2.5 py-1.5 font-mono text-xs text-slate-900 outline-none focus:border-indigo-500 dark:border-slate-700 dark:bg-slate-950 dark:text-slate-100"
                        />
                        <input
                          type="text"
                          value={pair.value}
                          onChange={(e) => {
                            const next = [...envPairs];
                            next[idx] = { ...next[idx], value: e.target.value };
                            setEnvPairs(next);
                          }}
                          placeholder={
                            isEdit ? t('输入新值以覆盖（留空不改）') : 'VALUE'
                          }
                          className="flex-1 rounded-lg border border-slate-200 bg-slate-50 px-2.5 py-1.5 font-mono text-xs text-slate-900 outline-none focus:border-indigo-500 dark:border-slate-700 dark:bg-slate-950 dark:text-slate-100"
                        />
                        <button
                          type="button"
                          onClick={() => handleRemoveEnvRow(idx)}
                          className="rounded-lg p-1.5 text-slate-400 hover:bg-rose-500/10 hover:text-rose-500"
                          title={t('移除')}
                        >
                          <Trash2 className="h-3.5 w-3.5" />
                        </button>
                      </div>
                    ))}
                  </div>
                ) : (
                  <p className="text-xs text-slate-400">
                    {t('仅在多开或切换默认配置时注入（例如自定义端点所需的额外 Header/参数）。')}
                  </p>
                )}
              </div>
            </>
          ) : null}

          {/* Tags & Notes */}
          <div className="grid gap-4 sm:grid-cols-2">
            <div>
              <label className="mb-1.5 block text-xs font-medium text-slate-700 dark:text-slate-300">
                {t('标签（逗号分隔）')}
              </label>
              <input
                type="text"
                value={tagsInput}
                onChange={(e) => setTagsInput(e.target.value)}
                placeholder={t('例如：work, deepseek')}
                className="w-full rounded-lg border border-slate-200 bg-slate-50 px-3 py-2 text-sm text-slate-900 outline-none focus:border-indigo-500 focus:ring-2 focus:ring-indigo-500/20 dark:border-slate-700 dark:bg-slate-950 dark:text-slate-100"
              />
            </div>
            <div>
              <label className="mb-1.5 block text-xs font-medium text-slate-700 dark:text-slate-300">
                {t('备注')}
              </label>
              <input
                type="text"
                value={notes}
                onChange={(e) => setNotes(e.target.value)}
                placeholder={t('可选用途说明')}
                className="w-full rounded-lg border border-slate-200 bg-slate-50 px-3 py-2 text-sm text-slate-900 outline-none focus:border-indigo-500 focus:ring-2 focus:ring-indigo-500/20 dark:border-slate-700 dark:bg-slate-950 dark:text-slate-100"
              />
            </div>
          </div>

          {/* Actions */}
          <div className="flex items-center justify-end gap-2.5 border-t border-sky-200/60 pt-4 dark:border-slate-800">
            <button
              type="button"
              disabled={submitting}
              onClick={onClose}
              className="rounded-lg border border-slate-200 px-3.5 py-2 text-sm font-medium text-slate-600 hover:bg-slate-50 dark:border-slate-700 dark:text-slate-300 dark:hover:bg-slate-800"
            >
              {t('取消')}
            </button>
            <button
              type="submit"
              disabled={submitting || isRetiredOmpAgent}
              className="inline-flex items-center gap-2 rounded-lg bg-indigo-600 px-4 py-2 text-sm font-medium text-white shadow-sm transition-colors hover:bg-indigo-500 disabled:opacity-60"
            >
              {submitting ? <Loader2 className="h-4 w-4 animate-spin" /> : null}
              {isEdit ? t('保存更改') : isClone ? t('创建复制预设') : t('创建预设')}
            </button>
          </div>
        </form>
      </div>
    </div>
  );
}
