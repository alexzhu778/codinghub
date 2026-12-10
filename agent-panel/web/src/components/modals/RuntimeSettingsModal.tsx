import { useEffect, useRef, useState } from 'react';
import {
  AlertTriangle,
  Info,
  Loader2,
  RefreshCw,
  Settings2,
  ShieldCheck,
  Trash2,
  X,
} from 'lucide-react';
import { api, ApiError } from '../../api/client';
import { AGENTS, formatDateTime, MAX_GLOBAL_ENABLED_MODELS } from '../../constants/agents';
import type {
  AgentKind,
  AgentRuntimeCapabilities,
  GlobalRuntimeSettingsResponse,
  ProfileRuntimeSettings,
  ProfileRuntimeSettingsResponse,
  ProfileSummary,
  RuntimeModelOption,
} from '../../types/api';
import { translateText, useT } from '../../i18n';
import { useToast } from '../Toast';

/** S3 契约：独立于 ProfileFormModal 的每卡运行配置编辑弹窗（S4/S5 负责挂载）；
 * 049（T177）：增补全局模式（mode='global' + globalAgent）承载 Pi 唯一全局运行配置弹窗，
 * 单卡 profile 模式（默认）保持 100% 兼容；088（S2-B/D4）：OMP 退出配置体系，全局模式仅剩 pi */
export interface RuntimeSettingsModalProps {
  /** 单卡模式（默认）目标卡；全局模式省略不传 */
  profile?: ProfileSummary;
  open: boolean;
  onClose: () => void;
  /** 保存成功后回调父组件刷新列表（含 toast 已在弹窗内弹出） */
  onSaved?: () => void;
  /** 049：'profile'（默认，单卡弹窗）| 'global'（Pi 唯一全局运行配置弹窗） */
  mode?: 'profile' | 'global';
  /** 全局模式必填：目标 CLI（088/D4：OMP 退出后仅剩 'pi'），数据源 /agents/{agent}/global-runtime-settings */
  globalAgent?: 'pi';
}

/** 契约快捷按钮值：400K / 600K / 700K / 恢复默认 */
const COMPACT_QUICK_PRESETS: { label: string; value: number | null }[] = [
  { label: '400K', value: 400_000 },
  { label: '600K', value: 600_000 },
  { label: '700K', value: 700_000 },
  { label: '恢复默认', value: null },
];
function formatContextWindow(tokens: number): string {
  if (tokens <= 0) return String(tokens);
  if (tokens % 1_000_000 === 0) return `${tokens / 1_000_000}M`;
  if (tokens % 1_000 === 0) return `${tokens / 1_000}K`;
  return String(tokens);
}

type TokenInputParse =
  | { valid: true; value: number | null }
  | { valid: false; reason: string };

/** token 输入解析：空串 = 未设置（null）；否则必须为非负安全整数 */
function parseTokenInput(raw: string, label: string): TokenInputParse {
  const trimmed = raw.trim();
  if (!trimmed) return { valid: true, value: null };
  if (!/^^\d+$/.test(trimmed)) {
    return { valid: false, reason: translateText('{label}需为非负整数', { label }) };
  }
  const parsed = Number(trimmed);
  if (!Number.isSafeInteger(parsed)) {
    return { valid: false, reason: translateText('{label}超出安全整数范围', { label }) };
  }
  return { valid: true, value: parsed };
}

/** 088/S9-B：触发上限语法按平台收窄（tokens / 百分比 / K,M 后缀） */
type CompactTriggerMode = 'tokens' | 'tokens_or_percent' | 'tokens_kmp';

type CompactTriggerParse =
  | { valid: true; tokens: number | null; expr: string | null }
  | { valid: false; reason: string };

/** 百分比表达式：1%-99%（可带小数），合法返回百分数，否则 null */
function parsePercentExpr(raw: string): number | null {
  const number = raw.slice(0, -1);
  if (!/^\d+(?:\.\d+)?$/.test(number)) return null;
  const percent = Number(number);
  if (!Number.isFinite(percent) || percent <= 0 || percent >= 100) return null;
  return percent;
}

/** K/M 后缀表达式折算 tokens（800K / 800k / 0.5M / 0.5m），非法返回 null */
function parseSuffixTokens(raw: string): number | null {
  const match = /^(\d+(?:\.\d+)?)([kKmM])$/.exec(raw);
  if (!match) return null;
  const factor = match[2].toUpperCase() === 'M' ? 1_000_000 : 1_000;
  const tokens = Math.round(Number(match[1]) * factor);
  return Number.isSafeInteger(tokens) ? tokens : null;
}

/**
 * 088/D3/S9-B：Section ④ 触发上限解析：
 * - tokens：仅非负整数（claude / codex / pi / kimi）；
 * - tokens_or_percent：整数或 1%-99% 百分比（opencode `compaction.buffer`）；
 * - tokens_kmp：整数、K/M 后缀或 1%-99% 百分比（Antigravity `.codinghub-env`）。
 * 返回值直接映射线格式：表达式 → autoCompactTriggerExpr；纯整数 → autoCompactTriggerTokens
 *（Antigravity 数值同时写 expr 与 tokens，后端优先 expr 再回落 tokens）。
 */
function parseCompactTriggerInput(
  raw: string,
  label: string,
  mode: CompactTriggerMode,
  minTokens: number | null,
): CompactTriggerParse {
  const trimmed = raw.trim();
  if (!trimmed) return { valid: true, tokens: null, expr: null };
  if (mode !== 'tokens' && trimmed.endsWith('%')) {
    if (parsePercentExpr(trimmed) == null) {
      return {
        valid: false,
        reason: translateText('{label}需为 1%-99% 的百分比', { label }),
      };
    }
    return { valid: true, tokens: null, expr: trimmed };
  }
  const effectiveMin = Math.max(1, minTokens ?? 1);
  if (mode === 'tokens_kmp') {
    const suffixed = parseSuffixTokens(trimmed);
    if (suffixed != null) {
      if (suffixed < effectiveMin) {
        return {
          valid: false,
          reason: translateText('{label}不能低于 {min} tokens', { label, min: effectiveMin }),
        };
      }
      return { valid: true, tokens: suffixed, expr: trimmed };
    }
  }
  const parsed = parseTokenInput(trimmed, label);
  if (!parsed.valid) {
    return {
      valid: false,
      reason:
        mode === 'tokens'
          ? parsed.reason
          : translateText('{label}需为 1%-99% 的百分比或正整数 tokens', { label }),
    };
  }
  if (parsed.value != null && parsed.value < effectiveMin) {
    return {
      valid: false,
      reason: translateText('{label}不能低于 {min} tokens', { label, min: effectiveMin }),
    };
  }
  return { valid: true, tokens: parsed.value, expr: mode === 'tokens_kmp' ? trimmed : null };
}

/** 088/S8/S9-B：后端 settingNotes 内联说明行样式 */
const SETTING_NOTE_CLS =
  'mt-1.5 rounded-lg border border-slate-200/70 bg-white/70 px-2 py-1.5 text-[11px] leading-relaxed text-slate-500 dark:border-slate-700/70 dark:bg-slate-900/50 dark:text-slate-400';

/** 088/S8/S9-B：capabilities.settingNotes[key] 小字提示（空文案零占位） */
function SettingNote({ note }: { note?: string | null }) {
  if (!note) return null;
  return (
    <p className={SETTING_NOTE_CLS}>
      <Info className="mr-1 inline h-3 w-3 shrink-0 align-[-2px]" />
      {note}
    </p>
  );
}

const SECTION_CLS =
  'rounded-xl border border-slate-200/80 bg-slate-50/60 p-4 dark:border-slate-800 dark:bg-slate-950/40';
const SECTION_TITLE_CLS = 'text-xs font-semibold text-slate-700 dark:text-slate-200';
const LABEL_CLS = 'mb-1 block text-[11px] font-medium text-slate-500 dark:text-slate-400';
const HINT_CLS = 'mt-1.5 text-[11px] text-slate-500 dark:text-slate-400';
const FIELD_CLS =
  'w-full rounded-lg border border-slate-200 bg-white px-2.5 py-1.5 font-mono text-xs text-slate-900 outline-none focus:border-indigo-500 disabled:cursor-not-allowed disabled:opacity-50 dark:border-slate-700 dark:bg-slate-950 dark:text-slate-100';
const MODEL_ID_CLS =
  'min-w-0 flex-1 truncate font-mono text-xs text-slate-600 dark:text-slate-300';
const WINDOW_BADGE_CLS =
  'shrink-0 rounded bg-slate-200/70 px-1.5 py-0.5 font-mono text-[10px] text-slate-500 dark:bg-slate-800 dark:text-slate-400';
/** 紧凑定宽下拉：不带 w-full（FIELD_CLS 的 w-full 会把逐模型行的下拉挤成 0px） */
const SELECT_COMPACT_CLS =
  'w-36 shrink-0 rounded-lg border border-slate-200 bg-white px-2.5 py-1.5 font-mono text-xs text-slate-900 outline-none focus:border-indigo-500 disabled:cursor-not-allowed disabled:opacity-50 dark:border-slate-700 dark:bg-slate-950 dark:text-slate-100';
/** 定宽数字输入：例外模型触发上限专用（同理不带 w-full） */
const NUMBER_COMPACT_CLS =
  'w-32 shrink-0 rounded-lg border border-slate-200 bg-white px-2.5 py-1.5 font-mono text-xs text-slate-900 outline-none focus:border-indigo-500 dark:border-slate-700 dark:bg-slate-950 dark:text-slate-100';
/** 例外添加栏下拉的「手动输入模型 ID」哨兵值 */
const COMPACT_CUSTOM = '__custom__';
/** S3：增删模型会同步回写 enabledModels 的 API 预设卡（handleSave 与顶部提示共用） */
const ENABLED_MODELS_SYNC_AGENTS: readonly AgentKind[] = ['pi', 'codex', 'opencode'];
/** 逐模型添加栏下拉的「手动输入模型 ID」哨兵值 */
const ADD_MODEL_CUSTOM = '__add_model_custom__';
/** S2（039）：逐模型添加栏下拉的未选态哨兵（初始/拉模/添加成功后回此态，思考强度下拉随之置灰「请先选模型」） */
const ADD_MODEL_UNSELECTED = '';
/** S2：默认主模型下拉的「手动输入模型 ID」哨兵值 */
const DEFAULT_MODEL_CUSTOM = '__custom__';

/** S3 候选池分离：保序去重合并（主模型下拉 / Subagent / 例外栏共用 activeModels ∪ candidateModels） */
function dedupeModels(...groups: RuntimeModelOption[][]): RuntimeModelOption[] {
  const seen = new Set<string>();
  const merged: RuntimeModelOption[] = [];
  for (const group of groups) {
    for (const m of group) {
      if (!seen.has(m.id)) {
        seen.add(m.id);
        merged.push(m);
      }
    }
  }
  return merged;
}

/** 049 全局模式：候选模型按 <provider_id>/<model_id> 前缀厂商分组（无「/」前缀归「未分组」；
 * 组序按首现顺序保持候选池原序），供「+ 添加模型」下拉 <optgroup label="<provider> (N)"> 陈列 */
function groupAddableModelsByProvider(
  models: RuntimeModelOption[],
): { provider: string; items: RuntimeModelOption[] }[] {
  const groups = new Map<string, RuntimeModelOption[]>();
  for (const model of models) {
    const slashIndex = model.id.indexOf('/');
    const provider = slashIndex > 0 ? model.id.slice(0, slashIndex) : translateText('未分组');
    const bucket = groups.get(provider);
    if (bucket) bucket.push(model);
    else groups.set(provider, [model]);
  }
  return Array.from(groups.entries()).map(([provider, items]) => ({
    provider,
    items,
  }));
}

export function RuntimeSettingsModal({
  profile: profileProp,
  open,
  onClose,
  onSaved,
  mode = 'profile',
  globalAgent,
}: RuntimeSettingsModalProps) {
  const toast = useToast();
  const t = useT();
  /** 049：全局模式 = Pi 唯一全局运行配置弹窗（数据源 /agents/{agent}/global-runtime-settings） */
  const isGlobalMode = mode === 'global';
  const [loading, setLoading] = useState(false);
  const [loadError, setLoadError] = useState<string | null>(null);
  const [reloadNonce, setReloadNonce] = useState(0);
  const [capabilities, setCapabilities] = useState<AgentRuntimeCapabilities | null>(null);
  /** S3 候选池分离：activeModels = 本卡已启用模型（逐模型行数据源）；candidateModels = 候选下拉池（拉模只进这里） */
  const [activeModels, setActiveModels] = useState<RuntimeModelOption[]>([]);
  const [candidateModels, setCandidateModels] = useState<RuntimeModelOption[]>([]);
  /** 089/R1-1：记录真正配置过的模型 ID（enabledModels / modelThinkingLevels / defaultModel / subagentModel / 手动添加）；
   * 空白卡初始自动灌入 availableModels 的兜底占位项不进此集合，实时刷新成功时随候选池整体清除 */
  const configuredModelIdsRef = useRef<Set<string>>(new Set());
  /** 049 全局模式：当前已接入供应商（auth.json 生效厂商；空 = 未接入任何厂商 → 空态引导） */
  const [activeProviders, setActiveProviders] = useState<string[]>([]);
  /** 049 全局模式：已启用模型硬上限（后端响应 maxEnabledModels，缺省回落常量 10） */
  const [maxEnabledModels, setMaxEnabledModels] = useState(MAX_GLOBAL_ENABLED_MODELS);

  // 草稿态：数字/布尔均以原始输入或三态字符串承载，保存时统一收敛为线格式
  const [defaultModel, setDefaultModel] = useState('');
  /** S2：默认主模型「手动输入模型 ID」展开态（下拉选中哨兵 DEFAULT_MODEL_CUSTOM 时展开手输框） */
  const [defaultModelCustomMode, setDefaultModelCustomMode] = useState(false);
  const [defaultThinkingLevel, setDefaultThinkingLevel] = useState('');
  const [modelThinkingLevels, setModelThinkingLevels] = useState<Record<string, string>>({});
  const [subagentModel, setSubagentModel] = useState('');
  const [subagentThinkingLevel, setSubagentThinkingLevel] = useState('');
  /** 088/S9-B：Claude 内置子代理开关（null/undefined 加载态 = 默认开启） */
  const [subagentModelForce, setSubagentModelForce] = useState(true);
  /** 088/S9-B：三态自动 Compact 开关草稿（'' = 跟随 CLI 默认 → 线格式 null） */
  const [autoCompactToggle, setAutoCompactToggle] = useState<'' | 'true' | 'false'>('');
  const [compactTriggerInput, setCompactTriggerInput] = useState('');
  const [keepRecentInput, setKeepRecentInput] = useState('');
  const [modelCompactInputs, setModelCompactInputs] = useState<Record<string, string>>({});
  /** 088/S9-B（Pi）：逐模型 keepRecentTokens 覆盖草稿（modelKeepRecentOverrides） */
  const [modelKeepRecentInputs, setModelKeepRecentInputs] = useState<Record<string, string>>({});
  const [refreshingModels, setRefreshingModels] = useState(false);
  /** I-135：Antigravity 模型缓存元信息（兜底列表标识 / 缓存时间 / 过时模型告警与推荐切换） */
  const [isFallbackModels, setIsFallbackModels] = useState(false);
  const [cachedAt, setCachedAt] = useState<string | null>(null);
  const [staleModelWarning, setStaleModelWarning] = useState<string | null>(null);
  const [suggestedModels, setSuggestedModels] = useState<string[]>([]);
  // 「例外模型上限」按需添加栏草稿：下拉选已有模型或手输自定义 ID + 触发上限
  const [exceptionModelId, setExceptionModelId] = useState<string>(COMPACT_CUSTOM);
  const [exceptionCustomId, setExceptionCustomId] = useState('');
  const [exceptionTrigger, setExceptionTrigger] = useState('');
  /** 088/S9-B（Pi）：例外行 keepRecentTokens 草稿 */
  const [exceptionKeepRecent, setExceptionKeepRecent] = useState('');
  // 「+ 添加模型」栏草稿（逐模型思考增删列表）：候选下拉（初始未选态）/ 手输 ID / 思考等级
  const [addModelId, setAddModelId] = useState<string>(ADD_MODEL_UNSELECTED);
  const [addCustomId, setAddCustomId] = useState('');
  const [addModelLevel, setAddModelLevel] = useState('');
  const [saving, setSaving] = useState(false);

  useEffect(() => {
    if (!open) return;
    // 049：单卡/全局双模式目标守卫（全局必传 globalAgent；单卡必传 profile）
    if (mode === 'global' ? !globalAgent : !profileProp) return;
    let cancelled = false;
    setLoading(true);
    setLoadError(null);
    let requestPromise: Promise<
      ProfileRuntimeSettingsResponse | GlobalRuntimeSettingsResponse
    >;
    if (mode === 'global') {
      requestPromise = api.getGlobalRuntimeSettings(globalAgent!);
    } else {
      requestPromise = api.getProfileRuntimeSettings(profileProp!.id);
    }
    requestPromise
      .then((res) => {
        if (cancelled) return;
        setCapabilities(res.capabilities);
        const s = res.runtimeSettings ?? {};
        const listed = res.availableModels ?? [];
        let active: RuntimeModelOption[];
        if ('maxEnabledModels' in res) {
          // 049 全局模式契约（GlobalRuntimeSettingsResponse）：activeModels = 已保存
          // enabledModels 原样回显（?? []），绝不把 availableModels 自动灌入——「不加就空」
          active = s.enabledModels ? [...s.enabledModels] : [];
          setActiveProviders(res.activeProviders ?? []);
          setMaxEnabledModels(res.maxEnabledModels ?? MAX_GLOBAL_ENABLED_MODELS);
          setIsFallbackModels(false);
          setCachedAt(null);
          setStaleModelWarning(null);
          setSuggestedModels([]);
        } else if (profileProp?.agent === 'antigravity') {
          // S2（039）：Antigravity 已配置行 = 仅 modelThinkingLevels 中配置过的模型
          //（优先用 listed 完整元数据补齐 name/reasoningLevels/contextWindow）；
          // 未配置基座全部留在「+ 添加模型」候选（Section ① allModels 仍含全部可用基座模型）
          active = Object.keys(s.modelThinkingLevels ?? {}).map(
            (id) => listed.find((m) => m.id === id) ?? { id },
          );
          setIsFallbackModels(Boolean(res.isFallback));
          setCachedAt(res.cachedAt ?? null);
          setStaleModelWarning(res.staleModelWarning ?? null);
          setSuggestedModels(res.suggestedModels ?? []);
        } else {
          // S3 契约初始化：activeModels 优先 enabledModels（后端落地前容错 undefined/空），回落 availableModels；
          // 并把 modelThinkingLevels 里不在列表中的历史模型 ID 合并进 activeModels 防丢失
          active = s.enabledModels?.length ? [...s.enabledModels] : [...listed];
          for (const id of Object.keys(s.modelThinkingLevels ?? {})) {
            if (!active.some((m) => m.id === id)) active.push({ id });
          }
          setIsFallbackModels(Boolean(res.isFallback));
          setCachedAt(res.cachedAt ?? null);
          setStaleModelWarning(res.staleModelWarning ?? null);
          setSuggestedModels(res.suggestedModels ?? []);
        }
        setActiveModels(active);
        const initialConfigured = new Set<string>();
        for (const m of s.enabledModels ?? []) {
          const trimmedId = m.id.trim();
          if (trimmedId) initialConfigured.add(trimmedId);
        }
        for (const id of Object.keys(s.modelThinkingLevels ?? {})) {
          const trimmedId = id.trim();
          if (trimmedId) initialConfigured.add(trimmedId);
        }
        if (s.defaultModel?.trim()) initialConfigured.add(s.defaultModel.trim());
        if (s.subagentModel?.trim()) initialConfigured.add(s.subagentModel.trim());
        configuredModelIdsRef.current = initialConfigured;
        // candidateModels = activeModels ∪ availableModels 保序去重（listed 元数据优先）
        setCandidateModels([
          ...listed,
          ...active.filter((m) => !listed.some((l) => l.id === m.id)),
        ]);
        setDefaultModel(s.defaultModel ?? '');
        setDefaultModelCustomMode(false);
        setDefaultThinkingLevel(s.defaultThinkingLevel ?? '');
        setModelThinkingLevels(s.modelThinkingLevels ?? {});
        setSubagentModel(s.subagentModel ?? '');
        setSubagentThinkingLevel(s.subagentThinkingLevel ?? '');
        setSubagentModelForce(s.subagentModelForce ?? true);
        setAutoCompactToggle(
          s.autoCompactEnabled === true ? 'true' : s.autoCompactEnabled === false ? 'false' : '',
        );
        // 088/D3：opencode / Antigravity 优先回显符号化表达式，其余平台只看 tokens
        const loadAgent = mode === 'global' ? globalAgent : profileProp?.agent;
        const loadExpr =
          loadAgent === 'opencode' || loadAgent === 'antigravity'
            ? (s.autoCompactTriggerExpr?.trim() ?? '')
            : '';
        setCompactTriggerInput(
          loadExpr ||
            (s.autoCompactTriggerTokens != null ? String(s.autoCompactTriggerTokens) : ''),
        );
        setKeepRecentInput(
          s.autoCompactKeepRecentTokens != null ? String(s.autoCompactKeepRecentTokens) : '',
        );
        const overrides = s.modelCompactOverrides ?? {};
        setModelCompactInputs(
          Object.fromEntries(Object.entries(overrides).map(([k, v]) => [k, String(v)])),
        );
        setModelKeepRecentInputs(
          Object.fromEntries(
            Object.entries(s.modelKeepRecentOverrides ?? {}).map(([k, v]) => [k, String(v)]),
          ),
        );
      })
      .catch((err) => {
        if (cancelled) return;
        setLoadError(err instanceof ApiError ? err.message : t('拉取运行配置失败'));
      })
      .finally(() => {
        if (!cancelled) setLoading(false);
      });
    return () => {
      cancelled = true;
    };
  }, [open, mode, profileProp?.id, globalAgent, reloadNonce]);

  if (!open) return null;
  // 049：单卡/全局目标二次守卫（渲染期）：单卡模式 profile 必在，全局模式 globalAgent 必在
  if (mode === 'global') {
    if (!globalAgent) return null;
  } else if (!profileProp) {
    return null;
  }
  /** 049：全局模式目标 CLI（守卫后必非空；088/D4：OMP 退出后仅剩 'pi'） */
  const globalAgentKind = globalAgent as 'pi';
  /** 049：守卫后渲染目标——全局模式给最小占位对象（渲染路径派生值安全锚点，
   * 防止对 undefined 解引用崩溃；id='__global__' 仅为占位，任何 /profiles/{id}/… 调用
   * 均在 !isGlobalMode 分支内不可达：加载/刷新/保存三处已按 isGlobalMode 分流）；
   * 单卡模式为真实目标卡 */
  const profile: ProfileSummary = isGlobalMode
    ? {
        id: '__global__',
        agent: globalAgentKind,
        name: t('全局运行配置'),
        authKind: 'api_key',
        credentialHint: '',
        tags: [],
        isActiveDefault: false,
        createdAt: '',
        updatedAt: '',
      }
    : (profileProp as ProfileSummary);

  const minCompactTokens = capabilities?.minCompactTokens ?? null;
  /** Pi 运行核（088/D4：OMP 退出配置体系后仅 pi 走 Pi 专属档位/换算） */
  const piMode = profile.agent === 'pi';
  /** 088/S9-B：Section ④ 触发上限语法按平台收窄 */
  const compactTriggerMode: CompactTriggerMode =
    profile.agent === 'opencode'
      ? 'tokens_or_percent'
      : profile.agent === 'antigravity'
        ? 'tokens_kmp'
        : 'tokens';
  /** 088/S9-B：agy/kimi 的默认思考档位编码在默认模型展示名里（未选模型不可设档） */
  const defaultThinkingModelScoped =
    profile.agent === 'antigravity' || profile.agent === 'kimi';
  /** 088/S9-B：Claude 内置子代理开关仅在 Claude 卡 + 后端声明支持 Subagent 模型时展示 */
  const claudeSubagentForceVisible =
    !isGlobalMode && profile.agent === 'claude' && capabilities?.supportsSubagentModel === true;
  /** 088/S9-B（Pi）：逐模型 keepRecentTokens 与 modelCompactOverrides 同行展示 */
  const perModelKeepRecent =
    piMode &&
    capabilities?.supportsPerModelCompact === true &&
    capabilities?.supportsKeepRecentTokens === true;
  /** 088/S9-B：Codex 第三方 API 卡的全局/逐模型思考档位互斥 */
  const codexThirdParty =
    !isGlobalMode && profile.agent === 'codex' && profile.authKind === 'api_key';
  const triggerPreview = parseTokenInput(compactTriggerInput, '');
  /** S3：本卡保存时是否回写 enabledModels（api_key 的 pi/codex/opencode 卡；
   * 049：全局模式恒 false——启用列表允许清空（「不加就空」），不受占位 authKind 影响） */
  const isApiPreset = profile.authKind === 'api_key';
  const syncsEnabledModels =
    !isGlobalMode && isApiPreset && ENABLED_MODELS_SYNC_AGENTS.includes(profile.agent);
  /** 049 全局模式：已启用模型是否达硬上限（满额禁用「+ 添加模型」并拦截保存） */
  const maxModelsReached = activeModels.length >= maxEnabledModels;
  /** S3 顶部小字提示：按模式/卡类型区分「全局启用列表」/「增删即同步启用列表」/「不改动 API 映射」语义 */
  const perModelHint = isGlobalMode
    ? t('在此增删模型将写入 {label} 全局启用模型列表（仅手动添加，不自动灌入可用模型）', { label: AGENTS[globalAgentKind].shortLabel })
    : syncsEnabledModels
      ? t('在此增删模型将同步更新该卡 API 配置中的启用模型列表')
      : isApiPreset && profile.agent === 'claude'
        ? t('默认带出 API 映射槽位模型；可按需添加其他模型单独设思考等级（不改动 API 映射）')
        : t('增删仅影响本弹窗逐模型思考等级行，保存不回写启用模型列表');

  /**
   * S3 契约逐模型档位；088/S9-B：前端零硬编码阶梯——严格以模型 declared 档位
   *（按后端 perModelThinkingLevels 排序）或后端能力矩阵为准，绝不前端补 `max`。
   */
  const levelOptionsFor = (model: RuntimeModelOption): string[] => {
    const declared = model.reasoningLevels;
    if (Array.isArray(declared)) {
      if (declared.length === 0) return [];
      const platform = capabilities?.perModelThinkingLevels ?? [];
      const options: string[] = [];
      for (const lv of platform) {
        if (declared.includes(lv) && !options.includes(lv)) options.push(lv);
      }
      for (const lv of declared) {
        if (!options.includes(lv)) options.push(lv);
      }
      return options;
    }
    return capabilities?.perModelThinkingLevels ?? [];
  };

  /** S3 候选池分离：已知模型全集 = activeModels ∪ candidateModels（去重，active 元数据优先） */
  const allModels = dedupeModels(activeModels, candidateModels);
  /** 「+ 添加模型」栏候选 = candidateModels 中尚未启用的模型 */
  const addableModels = candidateModels.filter((m) => !activeModels.some((a) => a.id === m.id));
  /** 添加栏下拉防陈旧：未选态/手输态原样保留；所选候选已加入 activeModels 时回退到手输模式 */
  const effectiveAddModelId =
    addModelId === ADD_MODEL_UNSELECTED || addModelId === ADD_MODEL_CUSTOM
      ? addModelId
      : !addableModels.some((m) => m.id === addModelId)
        ? ADD_MODEL_CUSTOM
        : addModelId;
  /**
   * Y5（030·S3）：添加栏思考档位按所选候选模型动态计算（levelOptionsFor）。
   * 手输自定义 ID 无元数据 → 回落全局档位；非思考模型（reasoningLevels: []）返回空 → 禁用下拉显示「无可用档位」。
   */
  const addModelLevelOptions = (() => {
    if (effectiveAddModelId === ADD_MODEL_CUSTOM) {
      return capabilities?.perModelThinkingLevels ?? [];
    }
    const selectedMeta = candidateModels.find((m) => m.id === effectiveAddModelId);
    return selectedMeta
      ? levelOptionsFor(selectedMeta)
      : (capabilities?.perModelThinkingLevels ?? []);
  })();
  /** 例外添加栏下拉候选 = 已知模型（active ∪ candidate）中尚未添加任何例外项的模型 */
  const unaddedCompactModels = allModels.filter(
    (m) => !(m.id in modelCompactInputs) && !(m.id in modelKeepRecentInputs),
  );
  /** 例外行全集 = 触发上限覆盖 ∪ keepRecentTokens 覆盖（Pi 可单独设 keepRecent） */
  const exceptionModelIds = Array.from(
    new Set([...Object.keys(modelCompactInputs), ...Object.keys(modelKeepRecentInputs)]),
  );
  /** 添加栏下拉防陈旧：所选模型已不在未添加列表时回退到手输模式 */
  const effectiveExceptionModelId =
    exceptionModelId !== COMPACT_CUSTOM &&
    !unaddedCompactModels.some((m) => m.id === exceptionModelId)
      ? COMPACT_CUSTOM
      : exceptionModelId;

  /** 088/R1-3：模型查找兼容 exact 与 provider/bare 互配（opencode.json 常存 bare，opencode models 输出 provider/bare） */
  const findModelMeta = (id: string): RuntimeModelOption | null => {
    const trimmed = id.trim().toLowerCase();
    if (!trimmed) return null;
    const exact = allModels.find((m) => m.id.toLowerCase() === trimmed);
    if (exact) return exact;
    if (profile.agent === 'opencode') {
      if (trimmed.includes('/')) {
        const bare = trimmed.slice(trimmed.indexOf('/') + 1);
        return allModels.find((m) => m.id.toLowerCase() === bare) ?? null;
      }
      return allModels.find((m) => m.id.toLowerCase().endsWith(`/${trimmed}`)) ?? null;
    }
    return null;
  };

  /**
   * 088/S9-B：默认主模型元数据（忽略大小写；手输未知 ID → null）。
   * 比默认档位下拉与 opencode subagent 回落档位共用。
   */
  const defaultModelMeta = findModelMeta(defaultModel);

  /**
   * 088/S9-B：Section ① 默认思考档位：
   * - 所选模型声明 reasoningLevels，或 antigravity/kimi/codex 按模型联动 → levelOptionsFor(meta)；
   * - antigravity/kimi 未选模型 → 空（渲染「请先选模型」），手输未知模型回落全局阶梯；
   * - 其余回落 capabilities.thinkingLevels；Claude 额外保留 max（env-only 全局档位）。
   */
  const defaultModelLevelOptions = (() => {
    const modelScoped = profile.agent === 'antigravity' || profile.agent === 'kimi';
    const dynamicByAgent = modelScoped || profile.agent === 'codex';
    let options: string[];
    if (
      defaultModelMeta &&
      (Array.isArray(defaultModelMeta.reasoningLevels) || dynamicByAgent)
    ) {
      options = levelOptionsFor(defaultModelMeta);
    } else if (modelScoped) {
      options = defaultModel.trim() ? (capabilities?.thinkingLevels ?? []) : [];
    } else {
      options = [...(capabilities?.thinkingLevels ?? [])];
    }
    // D3 Claude：max 只能经 env.CLAUDE_CODE_EFFORT_LEVEL，后端仍接受为全局档位
    if (profile.agent === 'claude' && !options.includes('max')) options.push('max');
    return options;
  })();

  /**
   * 088/S9-B/R1-3：Section ③ Subagent 思考档位按目标模型收窄：
   * - opencode：完全按 subagentModel（未选时跟随 defaultModel）声明的 variant 启用，未声明或空则灰（[]）；
   * - codex：按 subagentModel.reasoningLevels 过滤；
   * - 其余回落 capabilities.subagentThinkingLevels。
   */
  const resolveSubagentLevels = (modelId: string, overrideDefaultId?: string): string[] => {
    const base = capabilities?.subagentThinkingLevels ?? [];
    if (profile.agent === 'opencode') {
      const trimmed = modelId.trim();
      const meta = trimmed
        ? findModelMeta(trimmed)
        : overrideDefaultId !== undefined
          ? findModelMeta(overrideDefaultId)
          : defaultModelMeta;
      const declared = meta?.reasoningLevels;
      if (!Array.isArray(declared) || declared.length === 0) return [];
      return [...declared];
    }
    if (profile.agent !== 'codex') return base;
    const trimmed = modelId.trim();
    const meta = trimmed ? findModelMeta(trimmed) : null;
    const declared = meta?.reasoningLevels;
    if (!Array.isArray(declared)) return base;
    if (declared.length === 0) return [];
    const filtered = base.filter((lv) => declared.includes(lv));
    if (filtered.length > 0) return filtered;
    return base.length === 0 ? [...declared] : [];
  };
  const subagentLevelOptions = resolveSubagentLevels(subagentModel);

  /** Section ① 联动：agy/kimi（模型展示名档位）、codex（逐模型目录）及 opencode（自动跟随主模型时清理不兼容 subagent variant） */
  const applyDefaultModelChange = (nextModel: string) => {
    setDefaultModel(nextModel);
    const trimmed = nextModel.trim();
    if (
      staleModelWarning &&
      (!trimmed ||
        suggestedModels.some((s) => s.toLowerCase() === trimmed.toLowerCase()) ||
        allModels.some((m) => m.id.toLowerCase() === trimmed.toLowerCase()))
    ) {
      setStaleModelWarning(null);
    }
    if (profile.agent === 'opencode' && !subagentModel.trim() && subagentThinkingLevel) {
      if (!resolveSubagentLevels('', nextModel).includes(subagentThinkingLevel)) {
        setSubagentThinkingLevel('');
      }
    }
    const dynamicAgents =
      profile.agent === 'antigravity' || profile.agent === 'kimi' || codexThirdParty;
    if (!dynamicAgents) return;
    if (!trimmed) {
      // agy/kimi 的档位编码在默认模型展示名里，清空模型即清空档位；codex 全局档位仍有效
      if (profile.agent !== 'codex') setDefaultThinkingLevel('');
      return;
    }
    const meta = findModelMeta(trimmed);
    const nextOptions = meta
      ? levelOptionsFor(meta)
      : (capabilities?.thinkingLevels ?? []);
    if (defaultThinkingLevel && !nextOptions.includes(defaultThinkingLevel)) {
      setDefaultThinkingLevel('');
    }
  };

  /** 088/S9-B：默认思考档位写入；codex 第三方卡设全局档位即清空逐模型设定（互斥） */
  const applyDefaultThinkingLevel = (level: string) => {
    setDefaultThinkingLevel(level);
    if (codexThirdParty && level) setModelThinkingLevels({});
  };

  /** 088/S9-B：切换 Subagent 模型后，当前思考档位不再被目标模型支持则自动清空 */
  const applySubagentModelChange = (next: string) => {
    setSubagentModel(next);
    if (!subagentThinkingLevel) return;
    if (!resolveSubagentLevels(next).includes(subagentThinkingLevel)) {
      setSubagentThinkingLevel('');
    }
  };

  const setModelThinkingLevel = (modelId: string, level: string) => {
    setModelThinkingLevels((prev) => {
      const next = { ...prev };
      if (level) next[modelId] = level;
      else delete next[modelId];
      return next;
    });
    // 088/S9-B：codex 第三方卡设逐模型档位即清空全局档位（互斥）
    if (codexThirdParty && level) setDefaultThinkingLevel('');
  };

  const clearSubagentDefaults = () => {
    setSubagentModel('');
    setSubagentThinkingLevel('');
  };

  /** 「+ 添加模型」：从候选（带元数据）或手输 ID 追加进 activeModels，可选同时写入逐模型思考等级 */
  const addActiveModel = () => {
    // 049 全局模式：硬上限拦截（后端 PUT >10 返 400，前端先拦）
    if (isGlobalMode && activeModels.length >= maxEnabledModels) {
      toast.warning(
        t('已达启用模型上限'),
        t('最多启用 {max} 个模型，请先移除再添加', { max: maxEnabledModels }),
      );
      return;
    }
    const modelId = (
      effectiveAddModelId === ADD_MODEL_CUSTOM ? addCustomId : effectiveAddModelId
    ).trim();
    if (!modelId) {
      toast.error(t('添加模型失败'), t('请先选择或输入模型 ID'));
      return;
    }
    if (activeModels.some((m) => m.id === modelId)) {
      toast.error(t('添加模型失败'), t('「{model}」已在启用列表中', { model: modelId }));
      return;
    }
    const meta = candidateModels.find((m) => m.id === modelId);
    configuredModelIdsRef.current.add(modelId);
    setActiveModels((prev) => [...prev, meta ?? { id: modelId }]);
    // Y5：档位随所选候选动态变化，仅应用当前下拉仍可选的档位（防跨候选残留档位误写非思考模型）
    if (addModelLevel && addModelLevelOptions.includes(addModelLevel)) {
      setModelThinkingLevels((prev) => ({ ...prev, [modelId]: addModelLevel }));
      if (codexThirdParty) setDefaultThinkingLevel('');
    }
    setAddModelId(ADD_MODEL_UNSELECTED);
    setAddCustomId('');
    setAddModelLevel('');
  };

  /**
   * 删除已启用模型：同时清理其逐模型思考等级键。
   * Y1（030·S3）：同步类 API 卡禁止删空全部启用模型（后端 enabledModels: [] 且无主模型 = 400）。
   * R4（030·S3）：删除的模型恰为当前主模型时，同步回落到剩余第一个模型（无剩余则回 CLI 默认）。
   */
  const removeActiveModel = (modelId: string) => {
    if (syncsEnabledModels && activeModels.length <= 1) {
      toast.warning(t('至少保留一个启用模型'), t('同步类 API 卡片不能清空全部启用模型'));
      return;
    }
    if (defaultModel.trim() === modelId) {
      const remaining = activeModels.filter((m) => m.id !== modelId);
      applyDefaultModelChange(remaining[0]?.id ?? '');
      setDefaultModelCustomMode(false);
    }
    configuredModelIdsRef.current.delete(modelId);
    setActiveModels((prev) => prev.filter((m) => m.id !== modelId));
    setModelThinkingLevels((prev) => {
      const next = { ...prev };
      delete next[modelId];
      return next;
    });
  };

  /**
   * 「读取可用模型」：后端实时拉取。S2（039）：同 ID 元数据覆盖刷新候选池与已配置行；
   * 089/S2：任意引擎实时源成功（isFallback === false）时，候选池整体替换为
   * res.models + 当前已配置 activeModels（清旧兜底残留项）；兜底 / 全局模式 /
   * 未声明 isFallback 维持「只并入候选池」追加行为；拉模后重置添加栏回未选态。
   */
  const handleRefreshModels = async () => {
    if (refreshingModels) return;
    setRefreshingModels(true);
    try {
      // 049：全局模式走 /agents/{agent}/global-runtime-settings/refresh-models（仅已接入厂商模型）；
      // 单卡模式沿用 /profiles/{id}/runtime-settings/refresh-models（端点零改动）
      const res = isGlobalMode
        ? await api.refreshGlobalRuntimeModels(globalAgentKind)
        : await api.refreshProfileRuntimeModels(profile.id);
      const fresh = res.models ?? [];
      const profileRes = !isGlobalMode
        ? (res as Awaited<ReturnType<typeof api.refreshProfileRuntimeModels>>)
        : null;
      if (profileRes?.isFallback === false) {
        // 089/R1-1：实时源成功 → 仅保留真正配置过的行（enabledModels / modelThinkingLevels /
        // defaultModel / subagentModel / 手动添加），其余初始化自动填入的占位行随旧候选一并清除
        const configuredIds = new Set<string>(configuredModelIdsRef.current);
        if (defaultModel.trim()) configuredIds.add(defaultModel.trim());
        if (subagentModel.trim()) configuredIds.add(subagentModel.trim());
        for (const id of Object.keys(modelThinkingLevels)) {
          const trimmedId = id.trim();
          if (trimmedId) configuredIds.add(trimmedId);
        }
        const refreshMeta = (m: RuntimeModelOption) => {
          const meta = fresh.find((f) => f.id === m.id);
          return meta ? { ...m, ...meta } : m;
        };
        const keptActive = activeModels
          .filter((m) => configuredIds.has(m.id))
          .map(refreshMeta);
        setActiveModels(keptActive);
        setCandidateModels([
          ...fresh,
          ...keptActive.filter((m) => !fresh.some((f) => f.id === m.id)),
        ]);
      } else {
        // 兜底 / 全局模式 / 未声明 isFallback：同 ID 元数据覆盖更新 + 新模型追加（原候选池行为零回归）
        setActiveModels((prev) =>
          prev.map((m) => {
            const meta = fresh.find((f) => f.id === m.id);
            return meta ? { ...m, ...meta } : m;
          }),
        );
        setCandidateModels((prev) => {
          const refreshed = prev.map((m) => {
            const meta = fresh.find((f) => f.id === m.id);
            return meta ? { ...m, ...meta } : m;
          });
          const ids = new Set(refreshed.map((m) => m.id));
          return [...refreshed, ...fresh.filter((m) => !ids.has(m.id))];
        });
      }
      if (profileRes) {
        setIsFallbackModels(Boolean(profileRes.isFallback));
        setCachedAt(profileRes.cachedAt ?? null);
        if (!profileRes.isFallback && fresh.length > 0) {
          const cur = defaultModel.trim();
          if (cur && !fresh.some((m) => m.id.toLowerCase() === cur.toLowerCase())) {
            setStaleModelWarning(
              t('当前设置的默认模型「{model}」不在最新可用模型列表中，请切换推荐模型。', {
                model: cur,
              }),
            );
            setSuggestedModels(fresh.slice(0, 5).map((m) => m.id));
          } else {
            setStaleModelWarning(null);
            setSuggestedModels([]);
          }
        }
      }
      setExceptionModelId(COMPACT_CUSTOM);
      setAddModelId(ADD_MODEL_UNSELECTED);
      setAddCustomId('');
      setAddModelLevel('');
      toast.success(
        t('可用模型已读取'),
        t('已读取 {count} 个可用模型到候选下拉池（可在下方按需添加）', { count: res.models?.length ?? 0 }),
      );
      if (res.warning) toast.warning(t('模型列表告警'), res.warning);
    } catch (err) {
      const msg = err instanceof ApiError ? err.message : t('读取失败，请检查该卡 CLI 环境');
      toast.error(t('读取可用模型失败'), msg);
    } finally {
      setRefreshingModels(false);
    }
  };

  /**
   * 「+ 添加例外」：校验后写入 modelCompactInputs / modelKeepRecentInputs 草稿
   *（088/S9-B：Pi 可单填 keepRecentTokens；保存时统一收敛到两份 overrides map）。
   */
  const addCompactException = () => {
    const modelId = (
      effectiveExceptionModelId === COMPACT_CUSTOM ? exceptionCustomId : effectiveExceptionModelId
    ).trim();
    if (!modelId) {
      toast.error(t('添加例外失败'), t('请先选择或输入模型 ID'));
      return;
    }
    if (modelId in modelCompactInputs || modelId in modelKeepRecentInputs) {
      toast.error(t('添加例外失败'), t('「{model}」已在例外列表中', { model: modelId }));
      return;
    }
    const triggerRaw = exceptionTrigger.trim();
    const keepRaw = perModelKeepRecent ? exceptionKeepRecent.trim() : '';
    if (!triggerRaw && !keepRaw) {
      toast.error(t('添加例外失败'), t('请填写该模型的触发上限（tokens）或 keepRecentTokens'));
      return;
    }
    if (triggerRaw) {
      const parsed = parseTokenInput(triggerRaw, t('「{model}」触发上限', { model: modelId }));
      if (!parsed.valid) {
        toast.error(t('添加例外失败'), parsed.reason);
        return;
      }
      if (parsed.value == null) {
        toast.error(t('添加例外失败'), t('请填写该模型的触发上限（tokens）或 keepRecentTokens'));
        return;
      }
      if (minCompactTokens != null && parsed.value < minCompactTokens) {
        toast.error(
          t('添加例外失败'),
          t('触发上限不能低于 {min} tokens', { min: minCompactTokens }),
        );
        return;
      }
    }
    if (keepRaw) {
      const keep = parseTokenInput(keepRaw, t('「{model}」keepRecentTokens', { model: modelId }));
      if (!keep.valid) {
        toast.error(t('添加例外失败'), keep.reason);
        return;
      }
    }
    if (triggerRaw) {
      setModelCompactInputs((prev) => ({ ...prev, [modelId]: triggerRaw }));
    }
    if (keepRaw) {
      setModelKeepRecentInputs((prev) => ({ ...prev, [modelId]: keepRaw }));
    }
    setExceptionModelId(COMPACT_CUSTOM);
    setExceptionCustomId('');
    setExceptionTrigger('');
    setExceptionKeepRecent('');
  };

  const removeCompactException = (modelId: string) => {
    setModelCompactInputs((prev) => {
      const next = { ...prev };
      delete next[modelId];
      return next;
    });
    setModelKeepRecentInputs((prev) => {
      const next = { ...prev };
      delete next[modelId];
      return next;
    });
  };

  const handleSave = async () => {
    if (!capabilities?.supported) return;
    const trigger = parseCompactTriggerInput(
      compactTriggerInput,
      t('触发上限'),
      compactTriggerMode,
      minCompactTokens,
    );
    if (!trigger.valid) {
      toast.error(t('保存失败'), trigger.reason);
      return;
    }
    const keepRecent = parseTokenInput(keepRecentInput, 'keepRecentTokens');
    if (!keepRecent.valid) {
      toast.error(t('保存失败'), keepRecent.reason);
      return;
    }
    const overrides: Record<string, number> = {};
    for (const [modelId, raw] of Object.entries(modelCompactInputs)) {
      const parsed = parseTokenInput(raw, t('「{model}」触发上限', { model: modelId }));
      if (!parsed.valid) {
        toast.error(t('保存失败'), parsed.reason);
        return;
      }
      if (parsed.value != null) {
        const effectiveOverrideMin = Math.max(1, minCompactTokens ?? 1);
        if (parsed.value < effectiveOverrideMin) {
          toast.error(t('保存失败'), t('「{model}」触发上限不能低于 {min} tokens', { model: modelId, min: effectiveOverrideMin }));
          return;
        }
        overrides[modelId] = parsed.value;
      }
    }
    // 088/S9-B（Pi）：逐模型 keepRecentTokens 覆盖（无 min 限制）
    const keepOverrides: Record<string, number> = {};
    for (const [modelId, raw] of Object.entries(modelKeepRecentInputs)) {
      const parsed = parseTokenInput(raw, t('「{model}」keepRecentTokens', { model: modelId }));
      if (!parsed.valid) {
        toast.error(t('保存失败'), parsed.reason);
        return;
      }
      if (parsed.value != null) keepOverrides[modelId] = parsed.value;
    }

    // 049 全局模式：保存同步拦截超限（后端 PUT enabledModels > 10 返 400，前端先拦）
    if (isGlobalMode && activeModels.length > maxEnabledModels) {
      toast.error(
        t('保存失败'),
        t('已启用模型 {count} 个超出上限 {max}，请先移除再保存', { count: activeModels.length, max: maxEnabledModels }),
      );
      return;
    }

    // Y1 兜底（030·S3）：同步类卡启用列表最终为空且无主模型可补齐时阻止保存（先于后端 400；全局模式恒 false 不拦）
    const trimmedDefaultModel = defaultModel.trim();
    if (syncsEnabledModels && activeModels.length === 0 && !trimmedDefaultModel) {
      toast.warning(t('至少保留一个启用模型'), t('同步类 API 卡片不能清空全部启用模型'));
      return;
    }

    // S3 契约：api_key 的 pi/codex/opencode 卡回写 enabledModels（带完整元数据，历史裸 ID 用候选元数据补全）；
    // claude 与所有官方鉴权卡恒为 null，Claude 映射槽位零改动。
    // R4（030·S3）：主模型不在启用列表时自动补齐（优先候选池完整元数据，兜底裸 ID），避免后端 400；
    // 049 全局模式：启用模型 = 手动添加项原样入库（候选元数据补全；主模型不强制入列，
    // 也绝不自动补齐以防超上限），「不加就空」语义由初始化与保存两端共同兑现。
    let enabledModels: RuntimeModelOption[] | null = null;
    if (isGlobalMode) {
      enabledModels = activeModels.map(
        (m) => candidateModels.find((c) => c.id === m.id) ?? m,
      );
    } else if (syncsEnabledModels) {
      const merged = activeModels.map(
        (m) => candidateModels.find((c) => c.id === m.id) ?? m,
      );
      if (trimmedDefaultModel && !activeModels.some((m) => m.id === trimmedDefaultModel)) {
        merged.push(
          candidateModels.find((c) => c.id === trimmedDefaultModel) ?? {
            id: trimmedDefaultModel,
          },
        );
      }
      enabledModels = merged;
    }

    // 线格式全量覆盖：null = 清除回 CLI 默认（后端 Option 语义）
    const nextSettings: ProfileRuntimeSettings = {
      defaultModel: trimmedDefaultModel || null,
      defaultThinkingLevel: defaultThinkingLevel || null,
      modelThinkingLevels,
      subagentModel: subagentModel.trim() || null,
      subagentThinkingLevel: subagentThinkingLevel || null,
      // 088/S9-B：三态开关仅在后端声明支持时提交；不支持平台恒 null 跟随 CLI 默认
      autoCompactEnabled: capabilities.supportsAutoCompactToggle
        ? autoCompactToggle === 'true'
          ? true
          : autoCompactToggle === 'false'
            ? false
            : null
        : null,
      autoCompactTriggerTokens: trigger.tokens,
      autoCompactTriggerExpr: trigger.expr,
      autoCompactKeepRecentTokens: keepRecent.value,
      modelCompactOverrides: overrides,
      modelKeepRecentOverrides: perModelKeepRecent ? keepOverrides : {},
      // 088/S9-B：Claude 内置子代理开关（其余平台不写无意义字段）
      subagentModelForce: claudeSubagentForceVisible ? subagentModelForce : null,
      enabledModels,
    };

    setSaving(true);
    try {
      if (isGlobalMode) {
        // 049：全局模式保存（PUT /agents/{agent}/global-runtime-settings；绝不调任何 /profiles/{id}/…）
        await api.updateGlobalRuntimeSettings(globalAgentKind, nextSettings);
        toast.success(
          t('全局运行配置已保存'),
          t('{label} · 启用模型 {count}/{max}', { label: AGENTS[globalAgentKind].shortLabel, count: activeModels.length, max: maxEnabledModels }),
        );
        onSaved?.();
        onClose();
      } else {
        await api.updateProfileRuntimeSettings(profile.id, nextSettings);
        toast.success(t('运行配置已保存'), `${AGENTS[profile.agent].label} · ${profile.name}`);
        onSaved?.();
        onClose();
      }
    } catch (err) {
      const msg = err instanceof ApiError
        ? err.message
        : isGlobalMode
          ? t('保存全局运行配置失败')
          : t('保存运行配置失败');
      toast.error(t('保存失败'), msg);
    } finally {
      setSaving(false);
    }
  };

  return (
    <div className="fixed inset-0 z-50 flex items-center justify-center bg-slate-950/75 p-4 backdrop-blur-sm">
      <div className="max-h-[90vh] w-full max-w-2xl overflow-y-auto rounded-2xl border border-slate-200 bg-white p-6 shadow-2xl dark:border-slate-800 dark:bg-slate-900">
        <div className="flex items-start justify-between gap-3">
          <div className="flex items-center gap-3">
            <div className="flex h-9 w-9 items-center justify-center rounded-xl bg-indigo-500/10 text-indigo-500">
              <Settings2 className="h-5 w-5" />
            </div>
            <div>
              <h3 className="text-base font-semibold text-slate-900 dark:text-slate-100">
                {isGlobalMode
                  ? t('{label} 全局运行配置', { label: AGENTS[globalAgentKind].shortLabel })
                  : t('独立运行配置')}
              </h3>
              <p className="mt-0.5 text-xs text-slate-500 dark:text-slate-400">
                {isGlobalMode
                  ? t('该 CLI 唯一全局运行配置入口 · 保存后写入全局 settings 生效')
                  : `${AGENTS[profile.agent].label} · ${profile.name}`}
              </p>
            </div>
          </div>
          <button
            type="button"
            disabled={saving}
            onClick={onClose}
            className="rounded-lg p-1 text-slate-400 hover:bg-slate-100 hover:text-slate-600 dark:hover:bg-slate-800 dark:hover:text-slate-200"
          >
            <X className="h-4 w-4" />
          </button>
        </div>

        {/* 顶部安全提示条（契约原文；049 增补全局模式文案） */}
        <div className="mt-4 rounded-xl border border-emerald-500/30 bg-emerald-500/10 px-3.5 py-2.5">
          <div className="flex items-start gap-2">
            <ShieldCheck className="mt-0.5 h-4 w-4 shrink-0 text-emerald-500" />
            <div>
              <p className="text-xs font-medium text-emerald-700 dark:text-emerald-300">
                {isGlobalMode
                  ? t('全局运行配置通道：仅读写该 CLI 全局运行参数文件，物理零触碰 API Key 与 auth.json/models.json')
                  : t('独立运行配置通道：仅读写 CLI 运行参数文件，物理零触碰 OAuth 凭据与 API Key')}
              </p>
              {isGlobalMode ? (
                <p className="mt-1 text-[11px] text-emerald-600/80 dark:text-emerald-400/80">
                  {t('已启用模型（{current} / {max}）仅含手动添加项，不自动灌入可用模型；保存后对该 CLI 全局生效。', { current: activeModels.length, max: maxEnabledModels })}
                </p>
              ) : (
                !profile.isActiveDefault && (
                  <p className="mt-1 text-[11px] text-emerald-600/80 dark:text-emerald-400/80">
                    {t('当前卡片未启用：保存后仅存入本卡，点击「启用(设为默认)」或多开隔离实例时自动套用')}
                  </p>
                )
              )}
            </div>
          </div>
        </div>

        {loading && (
          <div className="flex items-center justify-center gap-2 py-12 text-sm text-slate-500 dark:text-slate-400">
            <Loader2 className="h-4 w-4 animate-spin" />
            {isGlobalMode ? t('正在拉取全局运行配置…') : t('正在拉取该卡运行配置…')}
          </div>
        )}

        {!loading && loadError && (
          <div className="mt-4 flex items-center justify-between gap-3 rounded-xl border border-rose-500/30 bg-rose-500/10 px-3.5 py-2.5">
            <p className="text-xs text-rose-600 dark:text-rose-300">{loadError}</p>
            <button
              type="button"
              onClick={() => setReloadNonce((n) => n + 1)}
              className="shrink-0 rounded-lg border border-rose-500/40 px-2.5 py-1 text-[11px] font-medium text-rose-600 hover:bg-rose-500/10 dark:text-rose-300"
            >
              {t('重试')}
            </button>
          </div>
        )}

        {!loading && !loadError && capabilities && !capabilities.supported && (
          <div className="mt-4 flex items-start gap-2 rounded-xl border border-amber-500/30 bg-amber-500/10 px-3.5 py-2.5">
            <AlertTriangle className="mt-0.5 h-4 w-4 shrink-0 text-amber-500" />
            <p className="text-xs text-amber-700 dark:text-amber-300">
              {t('该平台/模式不支持独立运行配置覆写')}{capabilities.note ? `：${capabilities.note}` : ''}
            </p>
          </div>
        )}

        {!loading && !loadError && capabilities?.supported && (
          <>
            <div className="mt-4 space-y-3.5">
              {/* ① 默认主模型与思考等级：一行两框 + 右上「读取可用模型」实时拉模 */}
              <section className={SECTION_CLS}>
                <div className="flex flex-wrap items-center justify-between gap-2">
                  <div className="flex flex-wrap items-center gap-2">
                    <h4 className={SECTION_TITLE_CLS}>{t('① 默认主模型与思考等级')}</h4>
                    {!isGlobalMode && profile.agent === 'antigravity' && isFallbackModels && (
                      <span
                        data-testid="agy-fallback-badge"
                        className="inline-flex items-center gap-1 rounded-full border border-amber-500/40 bg-amber-500/10 px-2 py-0.5 text-[11px] font-medium text-amber-700 dark:text-amber-300"
                      >
                        <AlertTriangle className="h-3 w-3 shrink-0" />
                        {t('兜底列表，可能过时')}
                      </span>
                    )}
                    {!isGlobalMode &&
                      profile.agent === 'antigravity' &&
                      !isFallbackModels &&
                      cachedAt && (
                        <span className="text-[11px] text-slate-400 dark:text-slate-500">
                          {t('缓存时间：{time}', { time: formatDateTime(cachedAt) })}
                        </span>
                      )}
                  </div>
                  <button
                    type="button"
                    onClick={handleRefreshModels}
                    disabled={refreshingModels}
                    className="inline-flex shrink-0 items-center gap-1.5 rounded-lg border border-slate-200 bg-white px-2 py-1 text-[11px] font-medium text-slate-600 hover:bg-slate-100 disabled:cursor-not-allowed disabled:opacity-60 dark:border-slate-700 dark:bg-slate-950 dark:text-slate-300 dark:hover:bg-slate-800"
                  >
                    <RefreshCw
                      className={`h-3.5 w-3.5 ${refreshingModels ? 'animate-spin' : ''}`}
                    />
                    {t('读取可用模型')}
                  </button>
                </div>
                {!isGlobalMode && staleModelWarning && (
                  <div
                    data-testid="agy-stale-model-banner"
                    className="mt-2.5 rounded-xl border border-amber-500/40 bg-amber-500/10 px-3 py-2.5"
                  >
                    <div className="flex items-start gap-2">
                      <AlertTriangle className="mt-0.5 h-3.5 w-3.5 shrink-0 text-amber-500" />
                      <div className="min-w-0 flex-1">
                        <p className="text-[11px] leading-relaxed text-amber-700 dark:text-amber-300">
                          {staleModelWarning}
                        </p>
                        {suggestedModels.length > 0 && (
                          <div className="mt-2 flex flex-wrap items-center gap-1.5">
                            <span className="text-[11px] text-amber-700/80 dark:text-amber-300/80">
                              {t('快速切换：')}
                            </span>
                            {suggestedModels.map((s) => (
                              <button
                                key={s}
                                type="button"
                                onClick={() => {
                                  setDefaultModelCustomMode(false);
                                  applyDefaultModelChange(s);
                                }}
                                className="rounded-md border border-amber-500/40 bg-white px-2 py-0.5 font-mono text-[11px] font-medium text-amber-800 hover:bg-amber-50 dark:bg-slate-950 dark:text-amber-200 dark:hover:bg-amber-950/60"
                              >
                                {s}
                              </button>
                            ))}
                          </div>
                        )}
                      </div>
                    </div>
                  </div>
                )}
                <div className="mt-2.5 grid grid-cols-1 gap-3 sm:grid-cols-2">
                  <div>
                    <label className={LABEL_CLS}>{t('默认主模型')}</label>
                    <select
                      value={defaultModelCustomMode ? DEFAULT_MODEL_CUSTOM : defaultModel}
                      disabled={!capabilities.supportsDefaultModel}
                      onChange={(e) => {
                        const next = e.target.value;
                        if (next === DEFAULT_MODEL_CUSTOM) {
                          setDefaultModelCustomMode(true);
                        } else {
                          setDefaultModelCustomMode(false);
                          // S2（039）：Antigravity 切主模型时自动清不兼容的默认思考等级（043 起 Kimi 同步；其余平台等价 setDefaultModel）
                          applyDefaultModelChange(next);
                        }
                      }}
                      className={FIELD_CLS}
                    >
                      <option value="">{t('跟随 CLI 默认（未设置）')}</option>
                      {defaultModel &&
                        !defaultModelCustomMode &&
                        !allModels.some((m) => m.id === defaultModel) && (
                          <option value={defaultModel}>{defaultModel}</option>
                        )}
                      {allModels.map((m) => (
                        <option key={m.id} value={m.id}>
                          {profile.agent === 'antigravity'
                            ? m.name && m.name !== m.id
                              ? `${m.name} (${m.id})`
                              : m.id
                            : [
                                m.id,
                                m.name && m.name !== m.id ? m.name : null,
                                m.contextWindow != null
                                  ? formatContextWindow(m.contextWindow)
                                  : null,
                              ]
                                .filter(Boolean)
                                .join(' · ')}
                        </option>
                      ))}
                      <option value={DEFAULT_MODEL_CUSTOM}>{t('手动输入模型 ID…')}</option>
                    </select>
                    {defaultModelCustomMode && (
                      <input
                        value={defaultModel}
                        placeholder={t('输入模型 ID')}
                        disabled={!capabilities.supportsDefaultModel}
                        onChange={(e) => applyDefaultModelChange(e.target.value)}
                        className={`${FIELD_CLS} mt-1.5`}
                      />
                    )}
                    <p className={HINT_CLS}>
                      {capabilities.supportsDefaultModel
                        ? isGlobalMode
                          ? t('候选优先列已启用手动添加模型，可跨厂商选择；保存后写入全局默认模型。')
                          : t('候选来自该卡已启用与拉取的模型列表；修改保存后同步更新 API 配置。')
                        : t('该平台/模式不支持覆写默认模型（已置灰）。')}
                    </p>
                    <SettingNote note={capabilities.settingNotes?.default_model} />
                  </div>
                  <div>
                    <label className={LABEL_CLS}>{t('默认思考等级')}</label>
                    {/* 088/S9-B：统一档位选择——agy/kimi 未选模型置灰；其余平台用能力矩阵 + 模型 declared */}
                    <select
                      value={defaultThinkingLevel}
                      disabled={
                        !capabilities.supportsGlobalThinking ||
                        (defaultThinkingModelScoped &&
                          (!defaultModel.trim() || defaultModelLevelOptions.length === 0))
                      }
                      onChange={(e) => applyDefaultThinkingLevel(e.target.value)}
                      className={FIELD_CLS}
                    >
                      {defaultThinkingModelScoped && !defaultModel.trim() ? (
                        <option value="">{t('请先选模型')}</option>
                      ) : defaultModelLevelOptions.length === 0 ? (
                        <option value="">{t('无可用档位')}</option>
                      ) : (
                        <>
                          <option value="">{t('跟随默认（未设置）')}</option>
                          {defaultThinkingLevel &&
                            !defaultModelLevelOptions.includes(defaultThinkingLevel) && (
                              <option value={defaultThinkingLevel}>
                                {defaultThinkingLevel}
                              </option>
                            )}
                          {defaultModelLevelOptions.map((lv) => (
                            <option key={lv} value={lv}>
                              {lv}
                            </option>
                          ))}
                        </>
                      )}
                    </select>
                    {!capabilities.supportsGlobalThinking && (
                      <p className={HINT_CLS}>{t('该平台/模式不支持全局思考等级覆写（已置灰）。')}</p>
                    )}
                    <SettingNote note={capabilities.settingNotes?.default_thinking} />
                    {profile.agent === 'claude' && defaultThinkingLevel === 'max' && (
                      <p className="mt-1.5 rounded-lg border border-amber-500/40 bg-amber-500/10 px-2 py-1.5 text-[11px] leading-relaxed text-amber-700 dark:text-amber-300">
                        {t('max 档位会写入 env.CLAUDE_CODE_EFFORT_LEVEL 并覆盖所有模型，保存前请确认。')}
                      </p>
                    )}
                    {codexThirdParty && (
                      <p className="mt-1.5 rounded-lg border border-amber-500/40 bg-amber-500/10 px-2 py-1.5 text-[11px] leading-relaxed text-amber-700 dark:text-amber-300">
                        {t('设全局思考档位会清空逐模型设定，反之亦然')}
                      </p>
                    )}
                  </div>
                </div>
              </section>

              {/* ② 逐模型独立思考等级：可增删列表（S3 方案 A）+ 底部候选池按需添加栏；
                  049 全局模式：标题行展示「已启用模型（X / 上限）」硬上限计数 */}
              <section className={SECTION_CLS}>
                <div className="flex items-center justify-between gap-2">
                  <h4 className={SECTION_TITLE_CLS}>{t('② 逐模型独立思考等级')}</h4>
                  {isGlobalMode ? (
                    <span
                      className={`shrink-0 rounded-full border px-2 py-0.5 font-mono text-[11px] font-medium ${
                        maxModelsReached
                          ? 'border-amber-500/40 bg-amber-500/10 text-amber-700 dark:text-amber-300'
                          : 'border-sky-200/70 bg-sky-50/70 text-slate-600 dark:border-slate-700 dark:bg-slate-950 dark:text-slate-300'
                      }`}
                    >
                      {t('已启用模型（{current} / {max}）', { current: activeModels.length, max: maxEnabledModels })}
                    </span>
                  ) : null}
                </div>
                <SettingNote note={capabilities.settingNotes?.per_model_thinking} />
                {capabilities.supportsPerModelThinking ? (
                  <>
                    <p className="mt-1.5 text-[11px] text-slate-500 dark:text-slate-400">
                      {perModelHint}
                    </p>
                    {/* 049 全局模式：未接入任何厂商时展示空态引导（候选池必空，先去账号库接入） */}
                    {isGlobalMode && activeProviders.length === 0 ? (
                      <div className="mt-2.5 flex items-start gap-2 rounded-xl border border-dashed border-amber-500/40 bg-amber-500/10 px-3 py-2.5">
                        <AlertTriangle className="mt-0.5 h-3.5 w-3.5 shrink-0 text-amber-500" />
                        <span className="text-[11px] leading-relaxed text-amber-700 dark:text-amber-300">
                          {t('尚未接入任何供应商：请先到「账号库」为 {label} 新建 API Key 卡并点击「接入」生效，再回到此处添加模型。', { label: AGENTS[globalAgentKind].shortLabel })}
                        </span>
                      </div>
                    ) : null}
                    {isGlobalMode && activeProviders.length > 0 ? (
                      <div className="mt-2.5 flex items-start gap-2 rounded-xl border border-sky-200/80 bg-sky-50/70 px-3 py-2 text-[11px] leading-relaxed text-sky-900 dark:border-sky-500/30 dark:bg-sky-500/10 dark:text-sky-200">
                        <Info className="mt-0.5 h-3.5 w-3.5 shrink-0 text-sky-500 dark:text-sky-400" />
                        <span>
                          {t('厂商网页端（如 OpenCode Go）开关模型不会自动同步至 Pi；请在对应 API 卡片维护启用的模型清单，保存即同步生效，全局配置将严格按生效卡片限定的模型展示。')}
                        </span>
                      </div>
                    ) : null}
                    {activeModels.length > 0 ? (
                      <div className="mt-2.5 space-y-1.5">
                        {activeModels.map((m) => {
                          const options = levelOptionsFor(m);
                          const savedLevel = modelThinkingLevels[m.id] ?? '';
                          return (
                            <div key={m.id} className="flex items-center justify-between gap-3">
                              <span className="flex min-w-0 flex-1 items-center gap-1.5">
                                {/* S2（039）：有更友好名称时展示 name (id)，否则裸 ID */}
                                <span className={MODEL_ID_CLS}>
                                  {m.name && m.name !== m.id ? `${m.name} (${m.id})` : m.id}
                                </span>
                                {m.contextWindow != null && (
                                  <span className={WINDOW_BADGE_CLS}>
                                    {formatContextWindow(m.contextWindow)}
                                  </span>
                                )}
                              </span>
                              {options.length > 0 ? (
                                <select
                                  value={savedLevel}
                                  onChange={(e) => setModelThinkingLevel(m.id, e.target.value)}
                                  className={SELECT_COMPACT_CLS}
                                  aria-label={t('模型 {id} 思考等级', { id: m.id })}
                                >
                                  <option value="">{t('跟随全局')}</option>
                                  {savedLevel && !options.includes(savedLevel) && (
                                    <option value={savedLevel}>{savedLevel}</option>
                                  )}
                                  {options.map((lv) => (
                                    <option key={lv} value={lv}>
                                      {lv}
                                    </option>
                                  ))}
                                </select>
                              ) : (
                                <span className="shrink-0 text-[11px] text-slate-400 dark:text-slate-500">
                                  {t('无可用档位')}
                                </span>
                              )}
                              <button
                                type="button"
                                aria-label={t('删除模型 {id}', { id: m.id })}
                                onClick={() => removeActiveModel(m.id)}
                                className="shrink-0 rounded-lg p-1.5 text-slate-400 hover:bg-rose-500/10 hover:text-rose-500"
                              >
                                <Trash2 className="h-3.5 w-3.5" />
                              </button>
                            </div>
                          );
                        })}
                      </div>
                    ) : (
                      <p className="mt-2.5 text-[11px] text-slate-500 dark:text-slate-400">
                        {t('暂无已启用模型，可在下方按需添加，或点上方「读取可用模型」拉取候选池。')}
                      </p>
                    )}
                    <div className="mt-2.5 border-t border-slate-200/80 pt-2.5 dark:border-slate-800">
                      <div className="flex flex-wrap items-center gap-2">
                        <select
                          value={effectiveAddModelId}
                          disabled={maxModelsReached}
                          onChange={(e) => {
                            if (maxModelsReached) return;
                            const nextId = e.target.value;
                            setAddModelId(nextId);
                            // S2（039）二级联动：切模型/切回未选态时，原 addModelLevel 不在新模型可用档位内则清空
                            if (nextId === ADD_MODEL_UNSELECTED) {
                              setAddModelLevel('');
                              return;
                            }
                            const meta = candidateModels.find((m) => m.id === nextId);
                            const nextOptions = meta
                              ? levelOptionsFor(meta)
                              : (capabilities?.perModelThinkingLevels ?? []);
                            if (addModelLevel && !nextOptions.includes(addModelLevel)) {
                              setAddModelLevel('');
                            }
                          }}
                          className={SELECT_COMPACT_CLS}
                          aria-label={t('选择要添加的模型')}
                        >
                          <option value={ADD_MODEL_UNSELECTED}>{t('请选择模型…')}</option>
                          {/* 049 全局模式：候选按 <provider>/<model> 前缀厂商用 <optgroup label="<provider> (N)"> 分组；
                              单卡模式保持原平铺列表零回归 */}
                          {isGlobalMode
                            ? groupAddableModelsByProvider(addableModels).map((group) => (
                                <optgroup
                                  key={group.provider}
                                  label={`${group.provider} (${group.items.length})`}
                                >
                                  {group.items.map((m) => (
                                    <option key={m.id} value={m.id}>
                                      {m.name && m.name !== m.id ? `${m.name} (${m.id})` : m.id}
                                    </option>
                                  ))}
                                </optgroup>
                              ))
                            : addableModels.map((m) => (
                                <option key={m.id} value={m.id}>
                                  {m.name && m.name !== m.id ? `${m.name} (${m.id})` : m.id}
                                </option>
                              ))}
                          <option value={ADD_MODEL_CUSTOM}>手动输入模型 ID…</option>
                        </select>
                        {effectiveAddModelId === ADD_MODEL_CUSTOM && (
                          <input
                            value={addCustomId}
                            placeholder={t('输入模型 ID')}
                            onChange={(e) => setAddCustomId(e.target.value)}
                            className="min-w-0 flex-1 rounded-lg border border-slate-200 bg-white px-2.5 py-1.5 font-mono text-xs text-slate-900 outline-none focus:border-indigo-500 dark:border-slate-700 dark:bg-slate-950 dark:text-slate-100"
                          />
                        )}
                        {effectiveAddModelId === ADD_MODEL_UNSELECTED ||
                        (effectiveAddModelId === ADD_MODEL_CUSTOM &&
                          !addCustomId.trim()) ? (
                          /* S2（039）三态 1：未选模型（含手输框为空）→ 置灰「请先选模型」 */
                          <select
                            value=""
                            disabled
                            className={SELECT_COMPACT_CLS}
                            aria-label={t('添加模型的思考等级')}
                          >
                            <option value="">{t('请先选模型')}</option>
                          </select>
                        ) : addModelLevelOptions.length === 0 ? (
                          /* 三态 2：已选模型但无可用档位（非思考模型）→ 置灰「无可用档位」 */
                          <select
                            value=""
                            disabled
                            className={SELECT_COMPACT_CLS}
                            aria-label={t('添加模型的思考等级')}
                          >
                            <option value="">{t('无可用档位')}</option>
                          </select>
                        ) : (
                          /* 三态 3：已选模型且有档位 → 启用，「跟随全局」+ 档位 */
                          <select
                            value={addModelLevel}
                            onChange={(e) => setAddModelLevel(e.target.value)}
                            className={SELECT_COMPACT_CLS}
                            aria-label={t('添加模型的思考等级')}
                          >
                            <option value="">{t('跟随全局')}</option>
                            {addModelLevelOptions.map((lv) => (
                              <option key={lv} value={lv}>
                                {lv}
                              </option>
                            ))}
                          </select>
                        )}
                        <button
                          type="button"
                          disabled={maxModelsReached}
                          title={
                            maxModelsReached
                              ? t('已启用模型已达上限（{current} / {max}），请先移除再添加', { current: activeModels.length, max: maxEnabledModels })
                              : undefined
                          }
                          onClick={addActiveModel}
                          className="shrink-0 rounded-lg border border-indigo-500/40 bg-indigo-500/10 px-2.5 py-1.5 text-[11px] font-medium text-indigo-600 hover:bg-indigo-500/20 disabled:cursor-not-allowed disabled:opacity-50 dark:text-indigo-300"
                        >
                          + {t('添加模型')}
                        </button>
                      </div>
                      <p className="mt-1.5 text-[11px] text-slate-500 dark:text-slate-400">
                        {maxModelsReached
                          ? t('已启用模型已达上限（{current} / {max}），请先移除模型再添加。', { current: activeModels.length, max: maxEnabledModels })
                          : isGlobalMode
                            ? t('候选按厂商分组陈列（<provider>/<model>）；「跟随全局」= 只加入列表不单独设档。')
                            : t('从候选池选择或手动输入模型 ID 追加；「跟随全局」= 只加入列表不单独设档。')}
                      </p>
                    </div>
                  </>
                ) : (
                  <p className="mt-2.5 text-[11px] text-slate-500 dark:text-slate-400">
                    {t('该平台/模式仅支持上方全局档位。')}
                  </p>
                )}
              </section>

              {/* ③ Subagent 配置：模型 + 思考等级 + 恢复默认（自动选择） */}
              <section className={SECTION_CLS}>
                <div className="flex items-center justify-between gap-2">
                  <h4 className={SECTION_TITLE_CLS}>{t('③ Subagent 配置')}</h4>
                  <button
                    type="button"
                    onClick={clearSubagentDefaults}
                    className="shrink-0 rounded-lg border border-slate-200 bg-white px-2 py-1 text-[11px] font-medium text-slate-600 hover:bg-slate-100 dark:border-slate-700 dark:bg-slate-950 dark:text-slate-300 dark:hover:bg-slate-800"
                  >
                    {t('恢复默认（自动选择）')}
                  </button>
                </div>
                <div className="mt-2.5 grid grid-cols-1 gap-3 sm:grid-cols-2">
                  <div>
                    <label className={LABEL_CLS}>{t('默认 Subagent 模型')}</label>
                    <select
                      value={subagentModel}
                      disabled={!capabilities.supportsSubagentModel}
                      onChange={(e) => applySubagentModelChange(e.target.value)}
                      className={FIELD_CLS}
                    >
                      <option value="">{t('自动选择（跟随主模型）')}</option>
                      {subagentModel && !allModels.some((m) => m.id === subagentModel) && (
                        <option value={subagentModel}>{subagentModel}</option>
                      )}
                      {allModels.map((m) => (
                        <option key={m.id} value={m.id}>
                          {m.name && m.name !== m.id ? `${m.name} (${m.id})` : m.id}
                        </option>
                      ))}
                    </select>
                    <SettingNote note={capabilities.settingNotes?.subagent_model} />
                  </div>
                  <div>
                    <label className={LABEL_CLS}>{t('默认 Subagent 思考等级')}</label>
                    {/* 088/S9-B：codex/opencode 按目标 subagent 模型的 declared 档位收窄 */}
                    <select
                      value={subagentThinkingLevel}
                      disabled={
                        !capabilities.supportsSubagentThinking ||
                        subagentLevelOptions.length === 0
                      }
                      onChange={(e) => setSubagentThinkingLevel(e.target.value)}
                      className={FIELD_CLS}
                    >
                      {subagentLevelOptions.length === 0 ? (
                        <option value="">{t('无可用档位')}</option>
                      ) : (
                        <>
                          <option value="">{t('跟随默认（未设置）')}</option>
                          {subagentThinkingLevel &&
                            !subagentLevelOptions.includes(subagentThinkingLevel) && (
                              <option value={subagentThinkingLevel}>{subagentThinkingLevel}</option>
                            )}
                          {subagentLevelOptions.map((lv) => (
                            <option key={lv} value={lv}>
                              {lv}
                            </option>
                          ))}
                        </>
                      )}
                    </select>
                    <SettingNote note={capabilities.settingNotes?.subagent_thinking} />
                  </div>
                </div>
                {claudeSubagentForceVisible && (
                  <label className="mt-2.5 flex items-start gap-2 rounded-xl border border-slate-200 bg-white/70 px-3 py-2 text-[11px] text-slate-600 dark:border-slate-700 dark:bg-slate-950/50 dark:text-slate-300">
                    <input
                      type="checkbox"
                      checked={subagentModelForce}
                      onChange={(e) => setSubagentModelForce(e.target.checked)}
                      className="mt-0.5 h-3.5 w-3.5 shrink-0 accent-indigo-600"
                    />
                    <span>
                      <span className="font-medium">{t('包括内置子代理（Explore/Plan）')}</span>
                      <span className="mt-0.5 block text-slate-500 dark:text-slate-400">
                        {t('开启后写入 env.CLAUDE_CODE_SUBAGENT_MODEL_FORCE=1，让内置 Explore / Plan 等子代理也套用所选 Subagent 模型（fork / teammate 不受管）。')}
                      </span>
                    </span>
                  </label>
                )}
                {(!capabilities.supportsSubagentModel ||
                  !capabilities.supportsSubagentThinking) && (
                  <p className={HINT_CLS}>
                    {t('该平台/模式不支持 Subagent 模型/思考等级覆写（已置灰，走自动选择）。')}
                  </p>
                )}
              </section>

              {/* ④ 自动 Compact：三态开关 + 触发上限 + 快捷按钮 + Pi 换算 + 可选覆盖 */}
              <section className={SECTION_CLS}>
                <h4 className={SECTION_TITLE_CLS}>{t('④ 自动 Compact 触发上限')}</h4>
                {capabilities.supportsAutoCompactToggle && (
                  <div className="mt-2.5">
                    <label className={LABEL_CLS}>{t('自动 Compact 开关')}</label>
                    <select
                      value={autoCompactToggle}
                      onChange={(e) =>
                        setAutoCompactToggle(e.target.value as '' | 'true' | 'false')
                      }
                      className={FIELD_CLS}
                    >
                      <option value="">{t('自动跟随 CLI 默认')}</option>
                      <option value="true">{t('开启')}</option>
                      <option value="false">{t('关闭')}</option>
                    </select>
                  </div>
                )}
                <SettingNote note={capabilities.settingNotes?.compact_toggle} />
                <div className="mt-2.5">
                  <label className={LABEL_CLS}>
                    {profile.agent === 'antigravity'
                      ? t('触发上限（tokens、K/M 或百分比）')
                      : profile.agent === 'opencode'
                        ? t('触发上限（tokens 或百分比）')
                        : t('触发上限（tokens）')}
                  </label>
                  <input
                    type={compactTriggerMode === 'tokens' ? 'number' : 'text'}
                    min={compactTriggerMode === 'tokens' ? 0 : undefined}
                    value={compactTriggerInput}
                    placeholder={
                      profile.agent === 'antigravity'
                        ? t('如 800K、0.5M、15% 或 200000')
                        : profile.agent === 'opencode'
                          ? t('如 15% 或 200000')
                          : t('留空走 CLI 默认')
                    }
                    disabled={!capabilities.supportsAutoCompactTrigger}
                    onChange={(e) => setCompactTriggerInput(e.target.value)}
                    className={FIELD_CLS}
                  />
                  <SettingNote note={capabilities.settingNotes?.compact_trigger} />
                  {profile.agent === 'claude' && minCompactTokens != null && (
                    <p className={HINT_CLS}>
                      {t('Claude 实际触发约为 autoCompactWindow − 33k（100K 窗口约 67K 触发）。')}
                    </p>
                  )}
                </div>
                <div className="mt-2 flex flex-wrap items-center gap-1.5">
                  {COMPACT_QUICK_PRESETS.map((preset) => {
                    const presetRaw = preset.value != null ? String(preset.value) : '';
                    const active = compactTriggerInput === presetRaw;
                    return (
                      <button
                        key={preset.label}
                        type="button"
                        disabled={!capabilities.supportsAutoCompactTrigger}
                        onClick={() => setCompactTriggerInput(presetRaw)}
                        className={`rounded-lg border px-2 py-1 text-[11px] font-medium transition-colors disabled:cursor-not-allowed disabled:opacity-50 ${
                          active
                            ? 'border-indigo-500 bg-indigo-500/10 text-indigo-600 dark:text-indigo-300'
                            : 'border-slate-200 bg-white text-slate-600 hover:bg-slate-100 dark:border-slate-700 dark:bg-slate-950 dark:text-slate-300 dark:hover:bg-slate-800'
                        }`}
                      >
                        {t(preset.label)}
                      </button>
                    );
                  })}
                </div>
                {piMode &&
                  (() => {
                    const piWindow =
                      defaultModelMeta?.contextWindow && defaultModelMeta.contextWindow > 0
                        ? defaultModelMeta.contextWindow
                        : 1_000_000;
                    const piWindowLabel = formatContextWindow(piWindow);
                    if (triggerPreview.valid && triggerPreview.value != null && triggerPreview.value > 0) {
                      return triggerPreview.value > piWindow ? (
                        <p className="mt-2 rounded-lg border border-amber-500/30 bg-amber-500/10 px-2.5 py-1.5 text-[11px] text-amber-700 dark:text-amber-300">
                          {t('触发上限超过 {ctx} 窗口（换算 reserveTokens 将归零，请确认模型实际窗口）', { ctx: piWindowLabel })}
                        </p>
                      ) : (
                        <p className="mt-2 rounded-lg bg-slate-100 px-2.5 py-1.5 font-mono text-[11px] text-slate-500 dark:bg-slate-900 dark:text-slate-400">
                          {t('按 {ctx} 窗口换算 ≈ reserveTokens: {remain}（触发上限 {window}）', {
                            ctx: piWindowLabel,
                            remain: piWindow - triggerPreview.value,
                            window: formatContextWindow(triggerPreview.value),
                          })}
                        </p>
                      );
                    }
                    return (
                      <p className="mt-2 rounded-lg bg-slate-100 px-2.5 py-1.5 font-mono text-[11px] text-slate-500 dark:bg-slate-900 dark:text-slate-400">
                        {t('未设置时跟随 Pi 默认 compaction.reserveTokens')}
                      </p>
                    );
                  })()}
                <div className="mt-2.5">
                  <label className={LABEL_CLS}>{t('keepRecentTokens（保留最近上下文，可选）')}</label>
                  <input
                    type="number"
                    min={0}
                    value={keepRecentInput}
                    placeholder={t('留空走 CLI 默认')}
                    disabled={!capabilities.supportsKeepRecentTokens}
                    onChange={(e) => setKeepRecentInput(e.target.value)}
                    className={FIELD_CLS}
                  />
                  <SettingNote note={capabilities.settingNotes?.compact_keep_recent} />
                </div>
                {capabilities.supportsPerModelCompact && (
                  <div className="mt-3 border-t border-slate-200/80 pt-3 dark:border-slate-800">
                    <p className={SECTION_TITLE_CLS}>
                      {t('例外模型上限（未设定的模型均跟随上方全局设定）')}
                    </p>
                    <SettingNote note={capabilities.settingNotes?.compact_per_model} />
                    {exceptionModelIds.length > 0 && (
                      <div className="mt-2 space-y-1.5">
                        {exceptionModelIds.map((modelId) => {
                          const meta = allModels.find((m) => m.id === modelId);
                          return (
                            <div key={modelId} className="flex flex-wrap items-center gap-2">
                              <span className="flex min-w-0 flex-1 items-center gap-1.5">
                                <span className={MODEL_ID_CLS}>{modelId}</span>
                                {meta?.contextWindow != null && (
                                  <span className={WINDOW_BADGE_CLS}>
                                    {formatContextWindow(meta.contextWindow)}
                                  </span>
                                )}
                              </span>
                              <input
                                type="number"
                                min={0}
                                value={modelCompactInputs[modelId] ?? ''}
                                placeholder={perModelKeepRecent ? t('触发上限') : t('如 200000')}
                                onChange={(e) =>
                                  setModelCompactInputs((prev) => ({
                                    ...prev,
                                    [modelId]: e.target.value,
                                  }))
                                }
                                className={NUMBER_COMPACT_CLS}
                              />
                              {perModelKeepRecent && (
                                <input
                                  type="number"
                                  min={0}
                                  value={modelKeepRecentInputs[modelId] ?? ''}
                                  placeholder="keepRecent"
                                  onChange={(e) =>
                                    setModelKeepRecentInputs((prev) => ({
                                      ...prev,
                                      [modelId]: e.target.value,
                                    }))
                                  }
                                  className={NUMBER_COMPACT_CLS}
                                />
                              )}
                              <button
                                type="button"
                                aria-label={t('删除例外 {id}', { id: modelId })}
                                onClick={() => removeCompactException(modelId)}
                                className="shrink-0 rounded-lg p-1.5 text-slate-400 hover:bg-rose-500/10 hover:text-rose-500"
                              >
                                <Trash2 className="h-3.5 w-3.5" />
                              </button>
                            </div>
                          );
                        })}
                      </div>
                    )}
                    <div className="mt-2 flex flex-wrap items-center gap-2">
                      <select
                        value={effectiveExceptionModelId}
                        onChange={(e) => setExceptionModelId(e.target.value)}
                        className={SELECT_COMPACT_CLS}
                      >
                        {unaddedCompactModels.map((m) => (
                          <option key={m.id} value={m.id}>
                            {m.name && m.name !== m.id ? `${m.name} (${m.id})` : m.id}
                          </option>
                        ))}
                        <option value={COMPACT_CUSTOM}>{t('手动输入模型 ID…')}</option>
                      </select>
                      {effectiveExceptionModelId === COMPACT_CUSTOM && (
                        <input
                          value={exceptionCustomId}
                          placeholder={t('输入模型 ID')}
                          onChange={(e) => setExceptionCustomId(e.target.value)}
                          className="min-w-0 flex-1 rounded-lg border border-slate-200 bg-white px-2.5 py-1.5 font-mono text-xs text-slate-900 outline-none focus:border-indigo-500 dark:border-slate-700 dark:bg-slate-950 dark:text-slate-100"
                        />
                      )}
                      <input
                        type="number"
                        min={0}
                        value={exceptionTrigger}
                        placeholder={t('如 200000')}
                        onChange={(e) => setExceptionTrigger(e.target.value)}
                        className={NUMBER_COMPACT_CLS}
                      />
                      {perModelKeepRecent && (
                        <input
                          type="number"
                          min={0}
                          value={exceptionKeepRecent}
                          placeholder={t('如 20000')}
                          onChange={(e) => setExceptionKeepRecent(e.target.value)}
                          className={NUMBER_COMPACT_CLS}
                        />
                      )}
                      <button
                        type="button"
                        onClick={addCompactException}
                        className="shrink-0 rounded-lg border border-indigo-500/40 bg-indigo-500/10 px-2.5 py-1.5 text-[11px] font-medium text-indigo-600 hover:bg-indigo-500/20 dark:text-indigo-300"
                      >
                        + {t('添加例外')}
                      </button>
                    </div>
                    <p className="mt-1.5 text-[11px] text-slate-500 dark:text-slate-400">
                      {perModelKeepRecent
                        ? t('左框为触发上限（tokens），右框为 keepRecentTokens；未填写的项跟随上方全局设定。')
                        : t('为个别模型单独设定更早/更晚的触发上限；未添加的模型跟随上方全局设定。')}
                    </p>
                  </div>
                )}
              </section>
            </div>

            <div className="mt-5 flex items-center justify-between gap-3">
              <p className="text-[11px] text-slate-400 dark:text-slate-500">
                {[
                  minCompactTokens != null ? t('触发上限最低 {min} tokens', { min: minCompactTokens }) : null,
                  capabilities.note ?? null,
                ]
                  .filter(Boolean)
                  .join(' · ')}
              </p>
              <div className="flex shrink-0 items-center gap-2.5">
                <button
                  type="button"
                  disabled={saving}
                  onClick={onClose}
                  className="rounded-lg border border-slate-200 px-3.5 py-2 text-sm font-medium text-slate-600 hover:bg-slate-50 dark:border-slate-700 dark:text-slate-300 dark:hover:bg-slate-800"
                >
                  {t('取消')}
                </button>
                <button
                  type="button"
                  disabled={saving}
                  onClick={handleSave}
                  className="inline-flex items-center gap-2 rounded-lg bg-indigo-600 px-4 py-2 text-sm font-medium text-white transition-colors hover:bg-indigo-500 disabled:opacity-60"
                >
                  {saving ? <Loader2 className="h-4 w-4 animate-spin" /> : null}
                  {t('保存运行配置')}
                </button>
              </div>
            </div>
          </>
        )}
      </div>
    </div>
  );
}
