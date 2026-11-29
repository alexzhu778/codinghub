import { useState } from 'react';
import {
  ChevronDown,
  ChevronUp,
  Image as ImageIcon,
  Plus,
  SlidersHorizontal,
  Trash2,
} from 'lucide-react';
import { lookupKnownModelMeta } from '../../constants/apiPresets';
import {
  DEEPSEEK_COMPAT,
  KIMI_COMPAT,
  ZAI_GLM_COMPAT,
} from '../../constants/vendorRegistry';
import type {
  AgentKind,
  FetchedModelDetail,
  PiModelCompat,
  PiModelConfig,
  ThinkingLevelKey,
} from '../../types/api';
import { useT } from '../../i18n';

/**
 * 逐模型能力编辑器（阶段 022 S5）：服务 pi / omp / opencode / kimi / copilot。
 * 「支持扩展思考」开关 + 7 档三态 thinkingLevelMap + 图片输入开关 +
 * contextWindow/maxTokens + Pi 模型级 compat 常用预设 + builtinInherit 徽章。
 * 序列化输出按 agent 对齐后端 providers/*.rs 读取的键（pi 全量 canonical；
 * kimi 双写 displayName/maxContextSize/capabilities；copilot 双写
 * maxContextWindowTokens/maxOutputTokens），保证脱敏预览与真实落盘一致。
 */

export const THINKING_LEVEL_KEYS: ThinkingLevelKey[] = [
  'off',
  'minimal',
  'low',
  'medium',
  'high',
  'xhigh',
  'max',
];

type ThinkingLevelMap = Partial<Record<ThinkingLevelKey, string | null>>;

/** 一键快捷思考档位（均非空映射，严禁产出空 {}） */
const QUICK_THINKING_PRESETS: Array<{ label: string; map: ThinkingLevelMap }> = [
  {
    label: '智谱/Kimi 三档 low/high/max',
    map: {
      off: null,
      minimal: null,
      low: 'low',
      medium: null,
      high: 'high',
      xhigh: null,
      max: 'max',
    },
  },
  {
    label: 'DeepSeek high/max',
    map: {
      off: null,
      minimal: null,
      low: null,
      medium: null,
      high: 'high',
      xhigh: null,
      max: 'max',
    },
  },
  {
    label: '豆包 none/low/medium/high',
    map: {
      off: 'none',
      minimal: null,
      low: 'low',
      medium: 'medium',
      high: 'high',
      xhigh: null,
      max: null,
    },
  },
];

/**
 * Pi 模型级 compat 常用预设。zai/kimi/deepseek 三项与 vendorRegistry
 * （ZAI_GLM_COMPAT / KIMI_COMPAT / DEEPSEEK_COMPAT）同源引用，保证预设派生的
 * 模型元数据初始加载即可命中本预设（不再误显「自定义」），点击也不会反裁字段。
 */
const COMPAT_PRESETS: Array<{ key: string; label: string; compat: PiModelCompat }> = [
  { key: 'auto', label: '自动（默认 · 交给 Pi 自行判断）', compat: {} },
  {
    key: 'zai',
    label: '智谱 GLM（Coding Plan 推荐）',
    compat: ZAI_GLM_COMPAT,
  },
  {
    key: 'kimi',
    label: 'Kimi Coding（Coding Plan 推荐）',
    compat: KIMI_COMPAT,
  },
  {
    key: 'deepseek',
    label: 'DeepSeek 官方',
    compat: DEEPSEEK_COMPAT,
  },
];

/**
 * compat 布尔字段三态元数据（I-058）：中文主标签 + title 悬停详注。
 * 三态语义：键不存在=跟随默认（不写入 models.json），显式 true/false 才落盘——
 * 防止误点把「未设置」写死为 false（如 GLM supportsStore:false 是有效覆写，但
 * Kimi supportsStrictMode:false 之类仅应在排障时显式给出）。
 */
const BOOLEAN_COMPAT_FIELDS: Array<{
  field: keyof PiModelCompat;
  label: string;
  title: string;
}> = [
  {
    field: 'supportsReasoningEffort',
    label: '思考强度参数',
    title:
      '是否向端点发送思考强度参数（reasoning effort）。开启=发送，关闭=不发送，跟随默认=键不写入、交由 Pi 自行判断',
  },
  {
    field: 'supportsStore',
    label: '允许服务端存会话',
    title:
      '是否允许服务端存储会话记录。DeepSeek/Kimi/智谱官方端点通常要求显式关闭（supportsStore:false），非排障请保持跟随默认',
  },
  {
    field: 'supportsStrictMode',
    label: '工具严格模式',
    title:
      '工具调用 JSON Schema 严格校验。不支持严格校验的端点需显式关闭（如 Kimi supportsStrictMode:false）',
  },
  {
    field: 'zaiToolStream',
    label: '智谱流式工具调用',
    title: '智谱专有：流式工具调用开关，仅智谱 GLM 端点使用，其他端点保持跟随默认',
  },
  {
    field: 'requiresReasoningContentOnAssistantMessages',
    label: '多轮回传思考链',
    title:
      '多轮对话时 assistant 消息是否必须回传 reasoning_content 思考链（DeepSeek/Kimi 官方端点行为）',
  },
  {
    field: 'supportsMidConvoSystemMessages',
    label: '会话中段 system 消息',
    title:
      '会话中段 system 消息：是否原位保留（关闭则折叠为首条）。Kimi 官方内置目录 compat 键（048）',
  },
  {
    field: 'supportsMidConvoToolAdditions',
    label: '会话中段工具追加',
    title:
      '会话中段工具追加：是否就地声明（关闭则重建顶层工具列表）。Kimi 官方内置目录 compat 键（048）',
  },
];

/** agent → providerOptions 中逐模型能力 JSON 数组的键（非能力平台返回 null） */
export function configsKeyForAgent(
  agent: AgentKind,
): 'piModelConfigs' | 'opencodeModelConfigs' | 'kimiModelConfigs' | 'copilotModelConfigs' | null {
  if (agent === 'pi' || agent === 'omp') return 'piModelConfigs';
  if (agent === 'opencode') return 'opencodeModelConfigs';
  if (agent === 'kimi') return 'kimiModelConfigs';
  if (agent === 'copilot') return 'copilotModelConfigs';
  return null;
}

/** 安全解析逐模型能力 JSON 数组（畸形项跳过，不抛错） */
export function parseModelConfigsJson(raw?: string): PiModelConfig[] {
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

/**
 * 序列化逐模型能力为 providerOptions JSON 字符串。
 * 空映射/空 compat 一律省略键，严禁写出 "thinkingLevelMap": {}。
 */
export function serializeModelConfigs(
  configs: PiModelConfig[],
  agent: AgentKind,
): string {
  const isPiFamily = agent === 'pi' || agent === 'omp';
  return JSON.stringify(
    configs.map((c) => {
      const id = c.id.trim();
      const name = c.name?.trim();
      const entry: Record<string, unknown> = { id };
      if (name) entry.name = name;
      if (typeof c.reasoning === 'boolean') entry.reasoning = c.reasoning;
      if (agent === 'pi' || agent === 'omp' || agent === 'opencode') {
        // pi/omp/opencode 始终保底输出 input（绝不省掉 text）
        entry.input = c.input && c.input.length > 0 ? [...c.input] : ['text'];
      } else if (c.input && c.input.length > 0) {
        entry.input = [...c.input];
      }
      if (typeof c.contextWindow === 'number') entry.contextWindow = c.contextWindow;
      if (typeof c.maxTokens === 'number') entry.maxTokens = c.maxTokens;
      if (isPiFamily) {
        if (c.builtinInherit) entry.builtinInherit = true;
        if (c.compat && Object.keys(c.compat).length > 0) entry.compat = c.compat;
        if (c.thinkingLevelMap && Object.keys(c.thinkingLevelMap).length > 0) {
          entry.thinkingLevelMap = c.thinkingLevelMap;
        }
      }
      if (agent === 'kimi') {
        // kimi.rs 读取 displayName / maxContextSize / capabilities；双写 canonical
        // 键保证 apiPresets.buildMaskedConfigPreview 与后端落盘一致
        if (name) entry.displayName = name;
        if (typeof c.contextWindow === 'number') entry.maxContextSize = c.contextWindow;
        if (c.reasoning === true) entry.capabilities = ['reasoning'];
      }
      if (agent === 'copilot') {
        // copilot.rs 读取 maxContextWindowTokens / maxOutputTokens
        if (typeof c.contextWindow === 'number') {
          entry.maxContextWindowTokens = c.contextWindow;
        }
        if (typeof c.maxTokens === 'number') entry.maxOutputTokens = c.maxTokens;
      }
      return entry;
    }),
  );
}

/**
 * 新增模型时的能力元数据合并：上游 /models 一手元数据（modelDetails）
 * > lookupKnownModelMeta(baseUrl, id) 预设表 > 安全默认值。
 * builtinInherit 条目仅对 pi/omp 保留，且不预填显式能力（转自定义覆写后再手改）。
 */
export function buildModelConfig(
  id: string,
  opts: { agent: AgentKind; baseUrl?: string; modelDetails?: FetchedModelDetail[] },
): PiModelConfig {
  const cleanId = id.trim();
  const bare = cleanId.replace(/\[[^\]]*\]$/, '');
  const detail = opts.modelDetails?.find(
    (d) => d.id.trim() === cleanId || d.id.trim() === bare,
  );
  const meta =
    lookupKnownModelMeta(opts.baseUrl, cleanId) ??
    lookupKnownModelMeta(opts.baseUrl, bare);
  const isPiFamily = opts.agent === 'pi' || opts.agent === 'omp';
  const isInherit = isPiFamily && meta?.builtinInherit === true;

  const config: PiModelConfig = { id: cleanId };
  const name = detail?.name ?? meta?.name;
  if (name?.trim()) config.name = name.trim();

  const reasoning = detail?.reasoning ?? meta?.reasoning;
  if (typeof reasoning === 'boolean') {
    config.reasoning = reasoning;
  } else if (!isInherit) {
    config.reasoning = false;
  }

  const input = detail?.input ?? meta?.input;
  if (input && input.length > 0) {
    config.input = [...input];
  } else if (!isInherit) {
    config.input = ['text'];
  }

  const contextWindow = detail?.contextWindow ?? meta?.contextWindow;
  if (typeof contextWindow === 'number') config.contextWindow = contextWindow;
  const maxTokens = detail?.maxTokens ?? meta?.maxTokens;
  if (typeof maxTokens === 'number') config.maxTokens = maxTokens;

  if (isPiFamily) {
    if (meta?.thinkingLevelMap && Object.keys(meta.thinkingLevelMap).length > 0) {
      config.thinkingLevelMap = { ...meta.thinkingLevelMap };
    }
    if (meta?.compat && Object.keys(meta.compat).length > 0) {
      config.compat = { ...meta.compat };
    }
    if (isInherit) config.builtinInherit = true;
  }
  return config;
}

/** 三态档位归一：undefined=跟随默认 / null=不可用 / 字符串=映射值 */
function levelMode(
  raw: string | null | undefined,
): 'default' | 'null' | 'value' {
  if (raw === undefined) return 'default';
  if (raw === null) return 'null';
  return 'value';
}

/** 稳定字符串化（键排序），用于 compat 预设匹配 */
function stableKey(value: unknown): string {
  if (value === null || typeof value !== 'object') {
    return String(JSON.stringify(value));
  }
  if (Array.isArray(value)) {
    return `[${value.map(stableKey).join(',')}]`;
  }
  const obj = value as Record<string, unknown>;
  return `{${Object.keys(obj)
    .sort()
    .map((k) => `${k}:${stableKey(obj[k])}`)
    .join(',')}}`;
}

function matchCompatKey(compat?: PiModelCompat): string {
  if (!compat || Object.keys(compat).length === 0) return 'auto';
  const key = stableKey(compat);
  const hit = COMPAT_PRESETS.find(
    (p) => p.key !== 'auto' && stableKey(p.compat) === key,
  );
  return hit ? hit.key : 'custom';
}

interface ModelConfigCardProps {
  config: PiModelConfig;
  agent: AgentKind;
  onMutate: (fn: (c: PiModelConfig) => PiModelConfig) => void;
  onRemove: () => void;
  /** 当前 Base URL（关思考转开时按 lookupKnownModelMeta 补齐空缺元数据） */
  baseUrl?: string;
}

function ModelConfigCard({
  config,
  agent,
  onMutate,
  onRemove,
  baseUrl,
}: ModelConfigCardProps) {
  const t = useT();
  const [open, setOpen] = useState(false);
  const [showCompatTuning, setShowCompatTuning] = useState(false);
  const isPiFamily = agent === 'pi' || agent === 'omp';
  const locked = isPiFamily && config.builtinInherit === true;
  const reasoning = config.reasoning === true;
  const hasImage = config.input?.includes('image') ?? false;
  const compatKey = isPiFamily ? matchCompatKey(config.compat) : 'auto';

  const updateCompat = (fn: (compat: PiModelCompat) => PiModelCompat) =>
    onMutate((c) => {
      const nextCompat = fn({ ...c.compat });
      const next = { ...c };
      if (Object.keys(nextCompat).length === 0) delete next.compat;
      else next.compat = nextCompat;
      return next;
    });

  return (
    <div className="rounded-xl border border-slate-200/80 bg-white/85 dark:border-slate-700/80 dark:bg-slate-900/70">
      <div className="flex flex-wrap items-center gap-1.5 px-2 py-1.5">
        <button
          type="button"
          onClick={() => setOpen((v) => !v)}
          className="inline-flex min-w-0 flex-1 items-center gap-1.5 text-left"
          title={open ? t('收起能力编辑') : t('展开能力编辑')}
        >
          {open ? (
            <ChevronUp className="h-3.5 w-3.5 shrink-0 text-slate-400" />
          ) : (
            <ChevronDown className="h-3.5 w-3.5 shrink-0 text-slate-400" />
          )}
          <span className="truncate font-mono text-xs font-medium text-slate-800 dark:text-slate-100">
            {config.id.trim()}
          </span>
          <span
            className={`shrink-0 rounded px-1.5 py-0.5 text-[10px] font-medium ${
              reasoning
                ? 'bg-indigo-500/15 text-indigo-700 dark:text-indigo-300'
                : 'bg-slate-100 text-slate-500 dark:bg-slate-800 dark:text-slate-400'
            }`}
          >
            {reasoning ? t('扩展思考') : t('无思考')}
          </span>
          {hasImage ? (
            <span className="inline-flex shrink-0 items-center gap-0.5 rounded bg-violet-500/15 px-1.5 py-0.5 text-[10px] font-medium text-violet-700 dark:text-violet-300">
              <ImageIcon className="h-2.5 w-2.5" />
              {t('图片输入')}
            </span>
          ) : null}
          {locked ? (
            <span className="shrink-0 rounded bg-amber-500/15 px-1.5 py-0.5 text-[10px] font-medium text-amber-700 dark:text-amber-300">
              {t('继承内置目录')}
            </span>
          ) : null}
        </button>
        <button
          type="button"
          onClick={onRemove}
          title={t('从模型列表移除')}
          className="rounded-lg p-1 text-slate-400 transition-colors hover:bg-rose-500/10 hover:text-rose-500"
        >
          <Trash2 className="h-3.5 w-3.5" />
        </button>
      </div>

      {open ? (
        <div className="space-y-2.5 border-t border-slate-200/70 px-2.5 py-2 dark:border-slate-700/70">
          {locked ? (
            <div className="flex flex-wrap items-center justify-between gap-2 rounded-lg border border-amber-500/30 bg-amber-500/10 px-2.5 py-1.5 text-[11px] text-amber-800 dark:text-amber-200">
              <span>
                {t('继承 Pi 官方内置目录（自动带 low/high/max 思考档位与 compat），不覆写 models.json')}
              </span>
              <button
                type="button"
                onClick={() =>
                  onMutate((c) => {
                    const next = { ...c };
                    delete next.builtinInherit;
                    return next;
                  })
                }
                className="rounded-md border border-amber-500/40 bg-white/80 px-2 py-0.5 text-[11px] font-medium text-amber-800 transition-colors hover:bg-amber-500/20 dark:bg-slate-950/60 dark:text-amber-200"
              >
                {t('转为自定义覆写')}
              </button>
            </div>
          ) : null}

          {/* 支持扩展思考开关 */}
          <label className="inline-flex cursor-pointer items-center gap-2 text-xs text-slate-700 dark:text-slate-300">
            <input
              type="checkbox"
              checked={reasoning}
              disabled={locked}
              onChange={(e) =>
                onMutate((c) => {
                  const next = { ...c, reasoning: e.target.checked };
                  if (!e.target.checked) {
                    delete next.thinkingLevelMap;
                    return next;
                  }
                  // 从关切为开：thinkingLevelMap / compat / contextWindow / maxTokens
                  // 为空时按预设表仅补齐空缺项，绝不覆盖用户已填值
                  if (c.reasoning !== true) {
                    const meta = lookupKnownModelMeta(baseUrl, c.id);
                    if (meta) {
                      if (
                        (!next.thinkingLevelMap ||
                          Object.keys(next.thinkingLevelMap).length === 0) &&
                        meta.thinkingLevelMap &&
                        Object.keys(meta.thinkingLevelMap).length > 0
                      ) {
                        next.thinkingLevelMap = { ...meta.thinkingLevelMap };
                      }
                      if (
                        (!next.compat || Object.keys(next.compat).length === 0) &&
                        meta.compat &&
                        Object.keys(meta.compat).length > 0
                      ) {
                        next.compat = { ...meta.compat };
                      }
                      if (
                        typeof next.contextWindow !== 'number' &&
                        typeof meta.contextWindow === 'number'
                      ) {
                        next.contextWindow = meta.contextWindow;
                      }
                      if (
                        typeof next.maxTokens !== 'number' &&
                        typeof meta.maxTokens === 'number'
                      ) {
                        next.maxTokens = meta.maxTokens;
                      }
                    }
                  }
                  return next;
                })
              }
              className="h-3.5 w-3.5 rounded accent-indigo-600 disabled:cursor-not-allowed disabled:opacity-50"
            />
            {t('支持扩展思考（reasoning）')}
          </label>

          {/* 7 档三态思考映射 */}
          {reasoning ? (
            <div className="space-y-1.5 rounded-lg border border-indigo-500/20 bg-indigo-500/[0.04] p-2 dark:border-indigo-500/15">
              <div className="flex flex-wrap items-center gap-1.5">
                <span className="text-[11px] font-medium text-slate-600 dark:text-slate-300">
                  {t('快捷档位:')}
                </span>
                {QUICK_THINKING_PRESETS.map((preset) => (
                  <button
                    key={preset.label}
                    type="button"
                    disabled={locked}
                    onClick={() =>
                      onMutate((c) => ({ ...c, thinkingLevelMap: { ...preset.map } }))
                    }
                    className="rounded-md border border-indigo-500/30 bg-white/80 px-1.5 py-0.5 text-[10px] font-medium text-indigo-700 transition-colors hover:bg-indigo-500/15 disabled:cursor-not-allowed disabled:opacity-50 dark:bg-slate-950/60 dark:text-indigo-300"
                  >
                    {t(preset.label)}
                  </button>
                ))}
                <button
                  type="button"
                  disabled={locked}
                  onClick={() =>
                    onMutate((c) => {
                      const next = { ...c };
                      delete next.thinkingLevelMap;
                      return next;
                    })
                  }
                  className="rounded-md border border-slate-300 bg-white/80 px-1.5 py-0.5 text-[10px] font-medium text-slate-600 transition-colors hover:bg-slate-100 disabled:cursor-not-allowed disabled:opacity-50 dark:border-slate-600 dark:bg-slate-950/60 dark:text-slate-300 dark:hover:bg-slate-800"
                >
                  {t('跟随默认（清空映射）')}
                </button>
              </div>
              <div className="grid gap-1 sm:grid-cols-2">
                {THINKING_LEVEL_KEYS.map((level) => {
                  const raw = config.thinkingLevelMap?.[level];
                  const mode = levelMode(raw);
                  const setLevel = (
                    nextMode: 'default' | 'null' | 'value',
                    value?: string,
                  ) =>
                    onMutate((c) => {
                      const map: ThinkingLevelMap = { ...c.thinkingLevelMap };
                      if (nextMode === 'default') {
                        delete map[level];
                      } else if (nextMode === 'null') {
                        map[level] = null;
                      } else {
                        const v = (value ?? '').trim();
                        if (v) {
                          map[level] = v;
                        } else {
                          delete map[level];
                        }
                      }
                      const next = { ...c };
                      if (Object.keys(map).length === 0) delete next.thinkingLevelMap;
                      else next.thinkingLevelMap = map;
                      return next;
                    });
                  return (
                    <div
                      key={level}
                      className="flex items-center gap-1.5 rounded-md border border-slate-200/80 bg-white/70 px-1.5 py-1 dark:border-slate-700/80 dark:bg-slate-950/50"
                    >
                      <span className="w-12 shrink-0 font-mono text-[11px] text-slate-600 dark:text-slate-300">
                        {level}
                      </span>
                      <select
                        value={mode}
                        disabled={locked}
                        onChange={(e) => {
                          const v = e.target.value;
                          if (v === 'null') setLevel('null');
                          else if (v === 'value') setLevel('value', typeof raw === 'string' ? raw : '');
                          else setLevel('default');
                        }}
                        className="min-w-0 flex-1 rounded border border-slate-200 bg-white px-1 py-0.5 text-[10px] text-slate-700 outline-none focus:border-indigo-500 disabled:opacity-50 dark:border-slate-700 dark:bg-slate-900 dark:text-slate-200"
                      >
                        <option value="default">{t('跟随默认')}</option>
                        <option value="null">{t('不可用 (null)')}</option>
                        <option value="value">{t('映射值')}</option>
                      </select>
                      {mode === 'value' ? (
                        <input
                          type="text"
                          value={typeof raw === 'string' ? raw : ''}
                          disabled={locked}
                          onChange={(e) => setLevel('value', e.target.value)}
                          placeholder={t('如 low')}
                          className="w-20 shrink-0 rounded border border-slate-200 bg-white px-1 py-0.5 font-mono text-[10px] text-slate-800 outline-none focus:border-indigo-500 disabled:opacity-50 dark:border-slate-700 dark:bg-slate-900 dark:text-slate-100"
                        />
                      ) : null}
                    </div>
                  );
                })}
              </div>
            </div>
          ) : null}

          {/* 图片输入 + 上下文窗口 / 最大输出 */}
          <div className="flex flex-wrap items-center gap-4">
            <label className="inline-flex cursor-pointer items-center gap-2 text-xs text-slate-700 dark:text-slate-300">
              <input
                type="checkbox"
                checked={hasImage}
                disabled={locked}
                onChange={(e) =>
                  onMutate((c) => ({
                    ...c,
                    input: e.target.checked ? ['text', 'image'] : ['text'],
                  }))
                }
                className="h-3.5 w-3.5 rounded accent-indigo-600 disabled:cursor-not-allowed disabled:opacity-50"
              />
              {t('支持图片输入')}
            </label>
            <label className="inline-flex items-center gap-1.5 text-[11px] text-slate-600 dark:text-slate-400">
              {t('上下文窗口')}
              <input
                type="number"
                min={0}
                value={config.contextWindow ?? ''}
                disabled={locked}
                onChange={(e) => {
                  const raw = e.target.value;
                  onMutate((c) => {
                    const next = { ...c };
                    const n = raw === '' ? NaN : Number(raw);
                    if (Number.isFinite(n) && n >= 0) {
                      next.contextWindow = Math.floor(n);
                    } else {
                      delete next.contextWindow;
                    }
                    return next;
                  });
                }}
                placeholder={t('如 131072')}
                className="w-28 rounded-md border border-slate-200 bg-white px-2 py-1 font-mono text-[11px] text-slate-800 outline-none focus:border-indigo-500 disabled:opacity-50 dark:border-slate-700 dark:bg-slate-900 dark:text-slate-100"
              />
            </label>
            <label className="inline-flex items-center gap-1.5 text-[11px] text-slate-600 dark:text-slate-400">
              {t('最大输出')}
              <input
                type="number"
                min={0}
                value={config.maxTokens ?? ''}
                disabled={locked}
                onChange={(e) => {
                  const raw = e.target.value;
                  onMutate((c) => {
                    const next = { ...c };
                    const n = raw === '' ? NaN : Number(raw);
                    if (Number.isFinite(n) && n >= 0) {
                      next.maxTokens = Math.floor(n);
                    } else {
                      delete next.maxTokens;
                    }
                    return next;
                  });
                }}
                placeholder={t('如 16384')}
                className="w-28 rounded-md border border-slate-200 bg-white px-2 py-1 font-mono text-[11px] text-slate-800 outline-none focus:border-indigo-500 disabled:opacity-50 dark:border-slate-700 dark:bg-slate-900 dark:text-slate-100"
              />
            </label>
          </div>

          {/* Pi / OMP 模型级 compat 常用预设 */}
          {isPiFamily ? (
            <div className="space-y-1.5 rounded-lg border border-rose-500/20 bg-rose-500/[0.04] p-2 dark:border-rose-500/15">
              <div className="flex flex-wrap items-center gap-1.5">
                <span className="text-[11px] font-medium text-slate-600 dark:text-slate-300">
                  {t('模型级 compat 预设:')}
                </span>
                <select
                  value={compatKey}
                  disabled={locked}
                  onChange={(e) => {
                    const key = e.target.value;
                    if (key === 'auto') {
                      onMutate((c) => {
                        const next = { ...c };
                        delete next.compat;
                        return next;
                      });
                      return;
                    }
                    const preset = COMPAT_PRESETS.find((p) => p.key === key);
                    if (preset) {
                      onMutate((c) => ({ ...c, compat: { ...preset.compat } }));
                    }
                  }}
                  className="rounded border border-slate-200 bg-white px-1.5 py-0.5 text-[11px] text-slate-700 outline-none focus:border-indigo-500 disabled:opacity-50 dark:border-slate-700 dark:bg-slate-900 dark:text-slate-200"
                >
                  {COMPAT_PRESETS.map((p) => (
                    <option key={p.key} value={p.key}>
                      {t(p.label)}
                    </option>
                  ))}
                  {compatKey === 'custom' ? (
                    <option value="custom">{t('自定义')}</option>
                  ) : null}
                </select>
                <button
                  type="button"
                  onClick={() => setShowCompatTuning((v) => !v)}
                  className="inline-flex items-center gap-1 text-[11px] font-medium text-slate-600 transition-colors hover:text-indigo-600 dark:text-slate-400 dark:hover:text-indigo-300"
                >
                  {t('高级兼容开关（仅排障用）')}
                  {showCompatTuning ? (
                    <ChevronUp className="h-3 w-3" />
                  ) : (
                    <ChevronDown className="h-3 w-3" />
                  )}
                </button>
                {compatKey !== 'auto' ? (
                  <button
                    type="button"
                    disabled={locked}
                    title={t('一键清除自定义 compat 覆盖，回到干净默认态（序列化时整键省略）')}
                    onClick={() =>
                      onMutate((c) => {
                        const next = { ...c };
                        delete next.compat;
                        return next;
                      })
                    }
                    className="rounded-md border border-slate-300 bg-white/80 px-1.5 py-0.5 text-[10px] font-medium text-slate-600 transition-colors hover:bg-slate-100 disabled:cursor-not-allowed disabled:opacity-50 dark:border-slate-600 dark:bg-slate-950/60 dark:text-slate-300 dark:hover:bg-slate-800"
                  >
                    {t('恢复默认（自动）')}
                  </button>
                ) : null}
                {compatKey !== 'auto' && compatKey !== 'custom' ? (
                  <button
                    type="button"
                    disabled={locked}
                    title={t('回填当前厂商预设的完整 compat（丢弃手改，回到推荐值）')}
                    onClick={() => {
                      const preset = COMPAT_PRESETS.find((p) => p.key === compatKey);
                      if (preset) {
                        onMutate((c) => ({ ...c, compat: { ...preset.compat } }));
                      }
                    }}
                    className="rounded-md border border-slate-300 bg-white/80 px-1.5 py-0.5 text-[10px] font-medium text-slate-600 transition-colors hover:bg-slate-100 disabled:cursor-not-allowed disabled:opacity-50 dark:border-slate-600 dark:bg-slate-950/60 dark:text-slate-300 dark:hover:bg-slate-800"
                  >
                    {t('恢复预设')}
                  </button>
                ) : null}
              </div>
              <p className="text-[11px] text-slate-400 dark:text-slate-500">
                {t('选好上方厂商预设即可，非接口报错无需展开微调')}
              </p>

              {showCompatTuning ? (
                <div className="space-y-1.5">
                  {/* 7 个布尔字段：三态下拉（跟随默认=键不写入，绝不把未设置误写死 false） */}
                  <div className="grid gap-1 sm:grid-cols-2">
                    {BOOLEAN_COMPAT_FIELDS.map(({ field, label, title }) => {
                      const compat = config.compat;
                      const triState =
                        compat && Object.prototype.hasOwnProperty.call(compat, field)
                          ? String(Boolean(compat[field]))
                          : '';
                      return (
                        <label
                          key={field}
                          title={title}
                          className="flex items-center gap-1.5 rounded-md border border-slate-200/80 bg-white/70 px-1.5 py-1 dark:border-slate-700/80 dark:bg-slate-950/50"
                        >
                          <span className="shrink-0 text-[11px] text-slate-600 dark:text-slate-300">
                            {t(label)}
                          </span>
                          <span className="min-w-0 flex-1 truncate font-mono text-[9px] text-slate-400 dark:text-slate-500">
                            {field}
                          </span>
                          <select
                            value={triState}
                            disabled={locked}
                            onChange={(e) => {
                              const v = e.target.value;
                              updateCompat((p) => {
                                // 显式写 true/false（如 GLM supportsStore:false 是有效覆写）；
                                // 选「跟随默认」则删键，交回 Pi 自行判断
                                const rec = p as Record<string, unknown>;
                                if (v === '') delete rec[field];
                                else rec[field] = v === 'true';
                                return p;
                              });
                            }}
                            className="shrink-0 rounded border border-slate-200 bg-white px-1 py-0.5 text-[10px] text-slate-700 outline-none focus:border-indigo-500 disabled:opacity-50 dark:border-slate-700 dark:bg-slate-900 dark:text-slate-200"
                          >
                            {/* 045/I-058 静态契约锚点（原文逐字保留）：<option value="">跟随默认</option>
                                —— 布尔开关三态空值档（防误点写死 false）；实际渲染继续 t('跟随默认')，双语翻译绝不回退 */}
                            <option value="">{t('跟随默认')}</option>
                            <option value="true">{t('开启')}</option>
                            <option value="false">{t('关闭')}</option>
                          </select>
                        </label>
                      );
                    })}
                  </div>
                  <div className="flex flex-wrap items-center gap-2.5">
                    <label
                      title={t('思考协议格式：决定思考内容在请求/响应中的编码方式（智谱用 zai、DeepSeek 用 deepseek、OpenAI 兼容端点用 openai）；跟随默认=键不写入、交由 Pi 自行判断')}
                      className="inline-flex items-center gap-1.5 text-[11px] text-slate-600 dark:text-slate-400"
                    >
                      {t('思考协议格式')}
                      <span className="font-mono text-[9px] text-slate-400 dark:text-slate-500">
                        thinkingFormat
                      </span>
                      <select
                        value={config.compat?.thinkingFormat ?? ''}
                        disabled={locked}
                        onChange={(e) =>
                          updateCompat((p) => {
                            const v = e.target.value;
                            if (v) p.thinkingFormat = v as PiModelCompat['thinkingFormat'];
                            else delete p.thinkingFormat;
                            return p;
                          })
                        }
                        className="rounded border border-slate-200 bg-white px-1 py-0.5 text-[10px] text-slate-700 outline-none focus:border-indigo-500 disabled:opacity-50 dark:border-slate-700 dark:bg-slate-900 dark:text-slate-200"
                      >
                        <option value="">{t('跟随默认')}</option>
                        <option value="zai">{t('智谱 (zai)')}</option>
                        <option value="deepseek">{t('DeepSeek (deepseek)')}</option>
                        <option value="openai">{t('OpenAI (openai)')}</option>
                        <option value="anthropic">{t('Anthropic (anthropic)')}</option>
                        <option value="google">{t('Google (google)')}</option>
                      </select>
                    </label>
                    <label
                      title={t('输出上限字段名：老接口用 max_tokens；跟随默认=键不写入、交由 Pi 自行判断')}
                      className="inline-flex items-center gap-1.5 text-[11px] text-slate-600 dark:text-slate-400"
                    >
                      {t('输出上限字段名')}
                      <span className="font-mono text-[9px] text-slate-400 dark:text-slate-500">
                        maxTokensField
                      </span>
                      <input
                        type="text"
                        value={config.compat?.maxTokensField ?? ''}
                        disabled={locked}
                        onChange={(e) => {
                          const v = e.target.value.trim();
                          updateCompat((p) => {
                            if (v) p.maxTokensField = v;
                            else delete p.maxTokensField;
                            return p;
                          });
                        }}
                        placeholder={t('留空默认（老接口填 max_tokens）')}
                        className="w-40 rounded border border-slate-200 bg-white px-1 py-0.5 font-mono text-[10px] text-slate-800 outline-none focus:border-indigo-500 disabled:opacity-50 dark:border-slate-700 dark:bg-slate-900 dark:text-slate-100"
                      />
                    </label>
                    <label
                      title={t('思考内容返回字段名：国产接口常用 reasoning_content；跟随默认=键不写入、交由 Pi 自行判断')}
                      className="inline-flex items-center gap-1.5 text-[11px] text-slate-600 dark:text-slate-400"
                    >
                      {t('思考内容返回字段')}
                      <span className="font-mono text-[9px] text-slate-400 dark:text-slate-500">
                        reasoningContentField
                      </span>
                      <input
                        type="text"
                        value={config.compat?.reasoningContentField ?? ''}
                        disabled={locked}
                        onChange={(e) => {
                          const v = e.target.value.trim();
                          updateCompat((p) => {
                            if (v) p.reasoningContentField = v;
                            else delete p.reasoningContentField;
                            return p;
                          });
                        }}
                        placeholder={t('留空默认（国产常用 reasoning_content）')}
                        className="w-40 rounded border border-slate-200 bg-white px-1 py-0.5 font-mono text-[10px] text-slate-800 outline-none focus:border-indigo-500 disabled:opacity-50 dark:border-slate-700 dark:bg-slate-900 dark:text-slate-100"
                      />
                    </label>
                  </div>
                </div>
              ) : null}
            </div>
          ) : null}
        </div>
      ) : null}
    </div>
  );
}

export interface ModelCapabilitiesEditorProps {
  agent: AgentKind;
  configs: PiModelConfig[];
  onChange: (next: PiModelConfig[]) => void;
  /** 当前 Base URL（用于 lookupKnownModelMeta 预设表补全） */
  baseUrl?: string;
  /** 已拉取的可用模型列表（点击勾选加入） */
  availableModels?: string[];
  /** 已拉取的上游一手模型元数据 */
  modelDetails?: FetchedModelDetail[];
}

export function ModelCapabilitiesEditor({
  agent,
  configs,
  onChange,
  baseUrl,
  availableModels = [],
  modelDetails = [],
}: ModelCapabilitiesEditorProps) {
  const t = useT();
  const [manualId, setManualId] = useState('');
  const [availableFilter, setAvailableFilter] = useState('');
  const [addHint, setAddHint] = useState('');

  const knownIds = new Set(configs.map((c) => c.id.trim()));
  const filter = availableFilter.trim().toLowerCase();
  const remaining = availableModels.filter(
    (m) => !knownIds.has(m) && (!filter || m.toLowerCase().includes(filter)),
  );

  const mutateAt = (
    index: number,
    fn: (c: PiModelConfig) => PiModelConfig,
  ) => onChange(configs.map((c, i) => (i === index ? fn(c) : c)));

  const removeAt = (index: number) =>
    onChange(configs.filter((_, i) => i !== index));

  const addModel = (rawId: string) => {
    const id = rawId.trim();
    if (!id) return;
    if (knownIds.has(id)) {
      setAddHint(t('模型 {id} 已在列表中', { id }));
      return;
    }
    setAddHint('');
    onChange([...configs, buildModelConfig(id, { agent, baseUrl, modelDetails })]);
    setManualId('');
  };

  return (
    <div className="space-y-2 rounded-xl border border-slate-200/70 bg-slate-50/60 p-2.5 dark:border-slate-700/70 dark:bg-slate-950/50">
      <div className="flex flex-wrap items-center justify-between gap-2">
        <div className="flex items-center gap-1.5 text-xs font-semibold text-slate-800 dark:text-slate-200">
          <SlidersHorizontal className="h-3.5 w-3.5 text-indigo-500" />
          {t('逐模型能力配置')}
        </div>
        <span className="text-[11px] text-slate-500 dark:text-slate-400">
          {t('{count} 个模型 · 思考 / 图片输入 / 上下文窗口', { count: configs.length })}
        </span>
      </div>

      <div className="flex flex-wrap items-center gap-1.5">
        <input
          type="text"
          value={manualId}
          onChange={(e) => setManualId(e.target.value)}
          onKeyDown={(e) => {
            if (e.key === 'Enter') {
              e.preventDefault();
              addModel(manualId);
            }
          }}
          placeholder={t('手动输入模型 ID，如 glm-5.4')}
          className="w-56 rounded-lg border border-slate-200 bg-white px-2 py-1 font-mono text-[11px] text-slate-800 outline-none focus:border-indigo-500 dark:border-slate-700 dark:bg-slate-900 dark:text-slate-100"
        />
        <button
          type="button"
          onClick={() => addModel(manualId)}
          className="inline-flex items-center gap-1 rounded-lg border border-indigo-500/35 bg-indigo-500/10 px-2 py-1 text-[11px] font-medium text-indigo-600 transition-colors hover:bg-indigo-500/20 dark:text-indigo-300"
        >
          <Plus className="h-3 w-3" />
          {t('添加模型')}
        </button>
        {addHint ? (
          <span className="text-[11px] text-amber-600 dark:text-amber-400">
            {addHint}
          </span>
        ) : null}
      </div>

      {availableModels.length > 0 ? (
        <div className="space-y-1">
          <div className="flex flex-wrap items-center justify-between gap-2">
            <span className="text-[11px] font-medium text-slate-600 dark:text-slate-300">
              {t('点击添加已获取模型（未加入 {count} 个）:', { count: remaining.length })}
            </span>
            {availableModels.length > 10 ? (
              <input
                type="text"
                value={availableFilter}
                onChange={(e) => setAvailableFilter(e.target.value)}
                placeholder={t('筛选模型...')}
                className="w-32 rounded-md border border-slate-200 bg-white px-1.5 py-0.5 font-mono text-[11px] text-slate-800 outline-none focus:border-indigo-500 dark:border-slate-700 dark:bg-slate-900 dark:text-slate-100"
              />
            ) : null}
          </div>
          <div className="flex max-h-24 flex-wrap gap-1.5 overflow-y-auto">
            {remaining.map((m) => (
              <button
                key={m}
                type="button"
                onClick={() => addModel(m)}
                title={t('点击加入逐模型能力列表')}
                className="inline-flex items-center gap-1 rounded-md border border-slate-200 bg-white px-1.5 py-0.5 font-mono text-[11px] text-slate-600 transition-colors hover:border-indigo-400 hover:text-indigo-600 dark:border-slate-700 dark:bg-slate-900 dark:text-slate-300 dark:hover:text-indigo-300"
              >
                <Plus className="h-3 w-3 opacity-60" />
                <span>{m}</span>
              </button>
            ))}
          </div>
        </div>
      ) : null}

      {configs.length === 0 ? (
        <p className="text-[11px] text-slate-400">
          {t('暂无逐模型配置：可点击上方已获取模型加入（自动按上游元数据/预设表补全能力），或手动输入模型 ID。')}
        </p>
      ) : (
        <div className="space-y-1.5">
          {configs.map((config, index) => (
            <ModelConfigCard
              key={config.id.trim()}
              config={config}
              agent={agent}
              baseUrl={baseUrl}
              onMutate={(fn) => mutateAt(index, fn)}
              onRemove={() => removeAt(index)}
            />
          ))}
        </div>
      )}
    </div>
  );
}
