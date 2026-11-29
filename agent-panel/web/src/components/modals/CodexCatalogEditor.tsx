import { useMemo, useState } from 'react';
import { Image as ImageIcon, Layers, Plus, Trash2 } from 'lucide-react';
import { lookupKnownModelMeta } from '../../constants/apiPresets';
import type { VendorModelMeta } from '../../constants/vendorRegistry';
import type {
  CodexCatalogModelConfig,
  FetchedModelDetail,
  ThinkingLevelKey,
} from '../../types/api';
import { CODEX_REASONING_LEVELS } from '../../types/api';
import type { CodexReasoningLevel } from '../../types/api';
import { useT } from '../../i18n';

/**
 * Codex 多模型目录编辑器（阶段 025 S4）。
 * 1:1 对照 cc-switch `CodexFormFields.tsx` 多模型目录 + `ReasoningLevelsEditor`：
 * 由 `codexModelConfigs` JSON（`CodexCatalogModelConfig[]`）驱动的逐模型行编辑
 * （显示名 / 实际模型 / 上下文窗口 / 思考等级多选药丸 + 默认等级 / 图像输入），
 * 以及「获取模型」后的拉模勾选区一键进出目录与手动「+ 添加模型」行。
 * 序列化键序与 apiPresets `codexCatalogConfigEntry`、后端 `codex.rs`
 * `codex_catalog_model_specs`（camelCase 主键 + snake_case 回退）对齐。
 */

/** thinkingLevelMap 键规范顺序（与 apiPresets 派生逻辑同源，'off' 仅作占位读取） */
const THINKING_LEVEL_ORDER: ThinkingLevelKey[] = [
  'off',
  'minimal',
  'low',
  'medium',
  'high',
  'xhigh',
  'max',
];

/** 任意来源档位清单 → 官方 8 档升序白名单（对齐 codex.rs codex_canonical_efforts） */
function canonicalizeReasoningLevels(levels?: string[] | null): string[] {
  const set = new Set(
    (levels ?? [])
      .map((level) => level.trim().toLowerCase())
      .filter(Boolean),
  );
  return CODEX_REASONING_LEVELS.filter((level) => set.has(level));
}

function catalogStringField(
  item: Record<string, unknown>,
  keys: string[],
): string | undefined {
  for (const key of keys) {
    const value = item[key];
    if (typeof value === 'string' && value.trim() !== '') {
      return value.trim();
    }
  }
  return undefined;
}

/** 字符串数组字段；allowEmpty=false 时空数组视为缺省（对齐 codex.rs 两个解析器） */
function catalogStringArrayField(
  item: Record<string, unknown>,
  keys: string[],
  allowEmpty: boolean,
): string[] | undefined {
  for (const key of keys) {
    const value = item[key];
    if (Array.isArray(value)) {
      const values = value
        .filter((v): v is string => typeof v === 'string' && v.trim() !== '')
        .map((v) => v.trim());
      if (values.length > 0 || allowEmpty) return values;
      return undefined;
    }
  }
  return undefined;
}

function catalogNumberField(
  item: Record<string, unknown>,
  keys: string[],
): number | undefined {
  for (const key of keys) {
    const value = item[key];
    if (typeof value === 'number' && Number.isFinite(value) && value > 0) {
      return value;
    }
  }
  return undefined;
}

function catalogBoolField(
  item: Record<string, unknown>,
  keys: string[],
): boolean | undefined {
  for (const key of keys) {
    const value = item[key];
    if (typeof value === 'boolean') return value;
  }
  return undefined;
}

/**
 * 安全解析 codexModelConfigs JSON → CodexCatalogModelConfig[]
 * （键名 camelCase 主读 + snake_case 回退，畸形项跳过不抛错；
 * reasoningLevels 保留「显式 [] = 无思考」与「缺省 = 全档」的区别）。
 */
export function parseCodexCatalogConfigs(
  raw?: string,
): CodexCatalogModelConfig[] {
  if (!raw?.trim()) return [];
  try {
    const parsed: unknown = JSON.parse(raw);
    if (!Array.isArray(parsed)) return [];
    const out: CodexCatalogModelConfig[] = [];
    for (const item of parsed) {
      if (typeof item !== 'object' || item === null) continue;
      const record = item as Record<string, unknown>;
      const id = catalogStringField(record, ['id', 'model', 'slug']);
      if (!id) continue;
      const config: CodexCatalogModelConfig = { id };
      const displayName = catalogStringField(record, [
        'displayName',
        'name',
        'display_name',
      ]);
      if (displayName) config.displayName = displayName;
      const contextWindow = catalogNumberField(record, [
        'contextWindow',
        'context_window',
      ]);
      if (typeof contextWindow === 'number') config.contextWindow = contextWindow;
      const input = catalogStringArrayField(
        record,
        ['input', 'inputModalities', 'input_modalities'],
        false,
      );
      if (input) config.input = input;
      const reasoningLevels = catalogStringArrayField(
        record,
        ['reasoningLevels', 'reasoning_levels'],
        true,
      );
      if (reasoningLevels) config.reasoningLevels = reasoningLevels;
      const defaultReasoningLevel = catalogStringField(record, [
        'defaultReasoningLevel',
        'default_reasoning_level',
      ]);
      if (defaultReasoningLevel) {
        config.defaultReasoningLevel = defaultReasoningLevel;
      }
      const parallel = catalogBoolField(record, [
        'supportsParallelToolCalls',
        'supports_parallel_tool_calls',
      ]);
      if (typeof parallel === 'boolean') {
        config.supportsParallelToolCalls = parallel;
      }
      out.push(config);
    }
    return out;
  } catch {
    return [];
  }
}

/**
 * 序列化目录为 providerOptions JSON 字符串（canonical camelCase 键序：
 * id / displayName / contextWindow / input / reasoningLevels / defaultReasoningLevel /
 * supportsParallelToolCalls）。reasoningLevels 显式 [] 必须保留（= 无思考）。
 */
export function serializeCodexCatalogConfigs(
  configs: CodexCatalogModelConfig[],
): string {
  return JSON.stringify(
    configs.map((c) => {
      const entry: Record<string, unknown> = { id: c.id.trim() };
      const displayName = c.displayName?.trim();
      if (displayName) entry.displayName = displayName;
      if (
        typeof c.contextWindow === 'number' &&
        Number.isFinite(c.contextWindow) &&
        c.contextWindow > 0
      ) {
        entry.contextWindow = Math.floor(c.contextWindow);
      }
      if (c.input && c.input.length > 0) entry.input = [...c.input];
      if (c.reasoningLevels) {
        entry.reasoningLevels = canonicalizeReasoningLevels(c.reasoningLevels);
      }
      const defaultLevel = c.defaultReasoningLevel?.trim().toLowerCase();
      if (defaultLevel) entry.defaultReasoningLevel = defaultLevel;
      if (typeof c.supportsParallelToolCalls === 'boolean') {
        entry.supportsParallelToolCalls = c.supportsParallelToolCalls;
      }
      return entry;
    }),
  );
}

/**
 * VendorModelMeta → Codex 思考档位 + 默认档
 * （与 apiPresets 私有 codexReasoningSpecOf 同源：显式 codexReasoningLevels 优先，
 * 否则按 thinkingLevelMap 非 null 映射值派生并跳过 'none' 占位；默认档取末位）。
 */
function reasoningSpecOfMeta(meta?: VendorModelMeta): {
  reasoningLevels: string[];
  defaultReasoningLevel: string;
} {
  const explicit = meta?.codexReasoningLevels;
  const levels =
    explicit && explicit.length > 0
      ? canonicalizeReasoningLevels(explicit)
      : THINKING_LEVEL_ORDER.map((key) => meta?.thinkingLevelMap?.[key]).filter(
          (v): v is string => typeof v === 'string' && v !== '' && v !== 'none',
        );
  const deduped = Array.from(new Set(levels));
  const defaultLevel =
    meta?.codexDefaultReasoningLevel?.trim() ||
    (deduped.length > 0 ? deduped[deduped.length - 1] : '');
  return { reasoningLevels: deduped, defaultReasoningLevel: defaultLevel };
}

/**
 * 拉取模型 → 目录条目：上游 modelDetails 一手元数据 > lookupKnownModelMeta
 * 预设表 > 裸 { id }（档位缺省交给后端 codex.rs 全档展开）。
 */
function buildCatalogEntry(
  rawId: string,
  opts: { baseUrl?: string; modelDetails?: FetchedModelDetail[] },
): CodexCatalogModelConfig {
  const cleanId = rawId.trim();
  const bare = cleanId.replace(/\[[^\]]*\]$/, '');
  const detail = opts.modelDetails?.find(
    (d) => d.id.trim() === cleanId || d.id.trim() === bare,
  );
  const meta =
    lookupKnownModelMeta(opts.baseUrl, cleanId) ??
    lookupKnownModelMeta(opts.baseUrl, bare);
  const entry: CodexCatalogModelConfig = { id: cleanId };
  const displayName = detail?.name?.trim() || meta?.name?.trim();
  if (displayName) entry.displayName = displayName;
  const contextWindow = detail?.contextWindow ?? meta?.contextWindow;
  if (typeof contextWindow === 'number' && contextWindow > 0) {
    entry.contextWindow = contextWindow;
  }
  const input =
    detail?.input && detail.input.length > 0
      ? [...detail.input]
      : meta?.input && meta.input.length > 0
        ? [...meta.input]
        : undefined;
  if (input) entry.input = input;
  const explicitLevels = detail?.reasoningLevels
    ? canonicalizeReasoningLevels(detail.reasoningLevels)
    : undefined;
  if (explicitLevels) {
    // 上游显式声明（含 [] = 无思考）原样落键
    entry.reasoningLevels = explicitLevels;
    const upstreamDefault = detail?.defaultReasoningLevel?.trim().toLowerCase();
    if (upstreamDefault && explicitLevels.includes(upstreamDefault)) {
      entry.defaultReasoningLevel = upstreamDefault;
    }
  } else {
    const { reasoningLevels, defaultReasoningLevel } = reasoningSpecOfMeta(meta);
    if (reasoningLevels.length > 0) {
      entry.reasoningLevels = reasoningLevels;
      const lowered = defaultReasoningLevel.trim().toLowerCase();
      if (lowered && reasoningLevels.includes(lowered)) {
        entry.defaultReasoningLevel = lowered;
      }
    }
  }
  return entry;
}

export interface CodexCatalogEditorProps {
  /** providerOptions.codexModelConfigs 原始 JSON（缺省 = 目录为空） */
  configsRaw?: string;
  /** 目录变更回传；undefined = 目录已空，应移除 codexModelConfigs 键 */
  onChange: (raw: string | undefined) => void;
  /** 拉模元数据回落查找（lookupKnownModelMeta）用 Base URL */
  baseUrl?: string;
  /** 「获取模型」拉取到的模型清单（勾选区数据源） */
  availableModels?: string[];
  /** 「获取模型」返回的逐模型一手元数据 */
  modelDetails?: FetchedModelDetail[];
}

export function CodexCatalogEditor({
  configsRaw,
  onChange,
  baseUrl,
  availableModels = [],
  modelDetails = [],
}: CodexCatalogEditorProps) {
  const t = useT();
  const [draftId, setDraftId] = useState('');

  const configs = useMemo(
    () => parseCodexCatalogConfigs(configsRaw),
    [configsRaw],
  );
  const fetchedIds = useMemo(
    () =>
      Array.from(
        new Set(availableModels.map((m) => m.trim()).filter(Boolean)),
      ),
    [availableModels],
  );
  const catalogIds = useMemo(
    () => new Set(configs.map((c) => c.id.trim())),
    [configs],
  );

  const writeConfigs = (next: CodexCatalogModelConfig[]) => {
    onChange(next.length > 0 ? serializeCodexCatalogConfigs(next) : undefined);
  };

  const inCatalog = (modelId: string): boolean =>
    catalogIds.has(modelId) ||
    catalogIds.has(modelId.replace(/\[[^\]]*\]$/, ''));

  const addModel = (rawId: string): boolean => {
    const id = rawId.trim();
    if (!id || inCatalog(id)) return false;
    writeConfigs([...configs, buildCatalogEntry(id, { baseUrl, modelDetails })]);
    return true;
  };

  const removeModel = (index: number) => {
    writeConfigs(configs.filter((_, i) => i !== index));
  };

  const toggleFetched = (modelId: string, add: boolean) => {
    if (add) {
      addModel(modelId);
      return;
    }
    const index = configs.findIndex(
      (c) =>
        c.id.trim() === modelId ||
        c.id.trim() === modelId.replace(/\[[^\]]*\]$/, ''),
    );
    if (index >= 0) removeModel(index);
  };

  const mutateRow = (
    index: number,
    fn: (c: CodexCatalogModelConfig) => CodexCatalogModelConfig,
  ) => {
    writeConfigs(configs.map((c, i) => (i === index ? fn(c) : c)));
  };

  const setDisplayName = (index: number, value: string) =>
    mutateRow(index, (c) => {
      // 原样保存（含输入中空格），仅序列化时 trim
      const next = { ...c };
      if (value) next.displayName = value;
      else delete next.displayName;
      return next;
    });

  const setModelId = (index: number, value: string) =>
    mutateRow(index, (c) => ({ ...c, id: value }));

  const setContextWindow = (index: number, raw: string) =>
    mutateRow(index, (c) => {
      const next = { ...c };
      const parsed = Number(raw);
      if (raw.trim() === '' || !Number.isFinite(parsed) || parsed <= 0) {
        delete next.contextWindow;
      } else {
        next.contextWindow = Math.floor(parsed);
      }
      return next;
    });

  const setImageInput = (index: number, enabled: boolean) =>
    mutateRow(index, (c) => {
      const current = c.input ?? [];
      if (enabled === current.includes('image')) return c;
      if (enabled) {
        return {
          ...c,
          input: current.length > 0 ? [...current, 'image'] : ['text', 'image'],
        };
      }
      const rest = current.filter((modality) => modality !== 'image');
      const next = { ...c };
      // 剥掉 image 后仅剩 ['text']（或空）时删键：缺省语义即 ['text']
      if (rest.length === 0 || (rest.length === 1 && rest[0] === 'text')) {
        delete next.input;
      } else {
        next.input = rest;
      }
      return next;
    });

  const toggleReasoningLevel = (index: number, level: CodexReasoningLevel) =>
    mutateRow(index, (c) => {
      // 缺省（键不存在）= 官方全档；首次点选即物化显式清单
      const current = c.reasoningLevels
        ? canonicalizeReasoningLevels(c.reasoningLevels)
        : [...CODEX_REASONING_LEVELS];
      const nextLevels = current.includes(level)
        ? current.filter((l) => l !== level)
        : [...current, level];
      const next = { ...c, reasoningLevels: nextLevels };
      // 默认档必须落在已选档位内，失配时回落「自动」（后端取最高已选档）
      if (
        next.defaultReasoningLevel &&
        !nextLevels.includes(next.defaultReasoningLevel.trim().toLowerCase())
      ) {
        delete next.defaultReasoningLevel;
      }
      return next;
    });

  const setDefaultLevel = (index: number, level: string) =>
    mutateRow(index, (c) => {
      const next = { ...c };
      if (level) next.defaultReasoningLevel = level;
      else delete next.defaultReasoningLevel;
      return next;
    });

  const handleAddDraft = () => {
    if (addModel(draftId)) setDraftId('');
  };

  const inputClass =
    'w-full rounded-lg border border-slate-200 bg-white px-2.5 py-1.5 font-mono text-xs text-slate-900 outline-none focus:border-indigo-500 dark:border-slate-700 dark:bg-slate-950 dark:text-slate-100';

  return (
    <div className="space-y-2 rounded-xl border border-slate-200/80 bg-slate-50/60 p-2.5 dark:border-slate-700/70 dark:bg-slate-950/50">
      <div className="flex flex-wrap items-center gap-1.5 text-[11px] font-semibold text-slate-700 dark:text-slate-200">
        <Layers className="h-3.5 w-3.5 text-emerald-500" />
        {t('Codex 模型目录')}
        <span className="rounded bg-slate-100 px-1.5 py-0.5 font-mono text-[10px] font-normal text-slate-500 dark:bg-slate-800 dark:text-slate-400">
          {t('codexModelConfigs · {count} 个模型', { count: configs.length })}
        </span>
        <span className="font-normal text-slate-400 dark:text-slate-500">
          {t('落盘 ~/.codex/agent-panel-model-catalog.json')}
        </span>
      </div>

      {configs.length === 0 ? (
        <p className="text-[11px] text-slate-400 dark:text-slate-500">
          {t('目录为空：不生成 model_catalog_json，Codex 使用 CLI 内置目录。')}
        </p>
      ) : (
        <div className="space-y-2">
          {configs.map((row, index) => {
            const selectedLevels = row.reasoningLevels
              ? canonicalizeReasoningLevels(row.reasoningLevels)
              : [...CODEX_REASONING_LEVELS];
            const noThinking = selectedLevels.length === 0;
            const storedDefault = row.defaultReasoningLevel
              ?.trim()
              .toLowerCase();
            const defaultLevelValue =
              storedDefault && selectedLevels.includes(storedDefault)
                ? storedDefault
                : '';
            const hasImage = row.input?.includes('image') ?? false;
            return (
              <div
                key={`${row.id}-${index}`}
                className="rounded-xl border border-slate-200/80 bg-white/85 p-2.5 dark:border-slate-700/70 dark:bg-slate-900/70"
              >
                <div className="grid gap-2 sm:grid-cols-3">
                  <label className="block">
                    <span className="mb-1 block text-[10px] font-medium text-slate-400 dark:text-slate-500">
                      {t('菜单显示名（displayName）')}
                    </span>
                    <input
                      type="text"
                      value={row.displayName ?? ''}
                      onChange={(e) => setDisplayName(index, e.target.value)}
                      placeholder={row.id.trim()}
                      className={inputClass}
                    />
                  </label>
                  <label className="block">
                    <span className="mb-1 block text-[10px] font-medium text-slate-400 dark:text-slate-500">
                      {t('实际请求模型（id / slug）')}
                    </span>
                    <input
                      type="text"
                      value={row.id}
                      onChange={(e) => setModelId(index, e.target.value)}
                      placeholder={t('如 glm-5.4')}
                      className={inputClass}
                    />
                  </label>
                  <label className="block">
                    <span className="mb-1 block text-[10px] font-medium text-slate-400 dark:text-slate-500">
                      {t('上下文窗口（contextWindow）')}
                    </span>
                    <input
                      type="number"
                      min={1}
                      value={row.contextWindow ?? ''}
                      onChange={(e) => setContextWindow(index, e.target.value)}
                      placeholder={t('如 1048576')}
                      className={inputClass}
                    />
                  </label>
                </div>

                <div className="mt-2 flex flex-wrap items-center gap-x-2 gap-y-1.5">
                  <span className="text-[10px] font-medium text-slate-400 dark:text-slate-500">
                    {t('支持的思考等级:')}
                  </span>
                  {CODEX_REASONING_LEVELS.map((level) => {
                    const selected = selectedLevels.includes(level);
                    return (
                      <button
                        key={level}
                        type="button"
                        onClick={() => toggleReasoningLevel(index, level)}
                        title={
                          selected
                            ? t('取消 {level}（全部取消 = 无思考 []）', { level })
                            : t('勾选 {level}', { level })
                        }
                        className={`rounded-full border px-2 py-0.5 font-mono text-[10px] transition-colors ${
                          selected
                            ? 'border-indigo-500/50 bg-indigo-500/15 text-indigo-700 dark:border-indigo-500/40 dark:text-indigo-300'
                            : 'border-slate-200 bg-white text-slate-400 hover:border-indigo-300 hover:text-indigo-500 dark:border-slate-700 dark:bg-slate-900 dark:text-slate-500 dark:hover:text-indigo-300'
                        }`}
                      >
                        {level}
                      </button>
                    );
                  })}
                </div>

                <div className="mt-2 flex flex-wrap items-center gap-x-4 gap-y-1.5">
                  <label
                    className={`inline-flex items-center gap-1.5 text-[11px] font-medium ${
                      noThinking
                        ? 'cursor-not-allowed text-slate-400 dark:text-slate-500'
                        : 'text-slate-600 dark:text-slate-300'
                    }`}
                  >
                    {t('默认思考等级')}
                    {noThinking ? (
                      <select
                        disabled
                        title={t('所有思考等级均未勾选：无思考')}
                        className="cursor-not-allowed rounded-lg border border-slate-200 bg-slate-50 px-2 py-1 font-mono text-[11px] text-slate-400 opacity-60 dark:border-slate-700 dark:bg-slate-900"
                      >
                        <option>{t('无思考')}</option>
                      </select>
                    ) : (
                      <select
                        value={defaultLevelValue}
                        onChange={(e) => setDefaultLevel(index, e.target.value)}
                        title={t('defaultReasoningLevel；「自动」= 后端取最高已选档')}
                        className="rounded-lg border border-slate-200 bg-white px-2 py-1 font-mono text-[11px] text-slate-900 outline-none focus:border-indigo-500 dark:border-slate-700 dark:bg-slate-950 dark:text-slate-100"
                      >
                        <option value="">{t('自动')}</option>
                        {selectedLevels.map((level) => (
                          <option key={level} value={level}>
                            {level}
                          </option>
                        ))}
                      </select>
                    )}
                  </label>
                  <label
                    className="inline-flex cursor-pointer items-center gap-1.5 text-[11px] font-medium text-slate-600 dark:text-slate-300"
                    title={t('input 模态加入 image（图像输入）')}
                  >
                    <input
                      type="checkbox"
                      checked={hasImage}
                      onChange={(e) => setImageInput(index, e.target.checked)}
                      className="h-3.5 w-3.5 rounded accent-violet-600"
                    />
                    <ImageIcon className="h-3 w-3 text-violet-500" />
                    {t('图像输入')}
                  </label>
                  <button
                    type="button"
                    onClick={() => removeModel(index)}
                    title={t('从目录移除该模型')}
                    className="ml-auto rounded-lg p-1 text-slate-400 transition-colors hover:bg-rose-500/10 hover:text-rose-500"
                  >
                    <Trash2 className="h-3.5 w-3.5" />
                  </button>
                </div>
              </div>
            );
          })}
        </div>
      )}

      {fetchedIds.length > 0 ? (
        <div className="rounded-xl border border-emerald-500/25 bg-emerald-500/[0.04] p-2 dark:border-emerald-500/20">
          <div className="mb-1.5 text-[11px] font-medium text-slate-600 dark:text-slate-300">
            {t('拉取到的模型（{count}）· 勾选加入目录，取消即移除', { count: fetchedIds.length })}
          </div>
          <div className="flex flex-wrap gap-1.5">
            {fetchedIds.map((modelId) => {
              const checked = inCatalog(modelId);
              return (
                <label
                  key={modelId}
                  className={`inline-flex cursor-pointer items-center gap-1.5 rounded-lg border px-2 py-1 font-mono text-[11px] transition-colors ${
                    checked
                      ? 'border-emerald-500/40 bg-emerald-500/10 text-emerald-800 dark:border-emerald-500/30 dark:text-emerald-200'
                      : 'border-slate-200 bg-white text-slate-600 hover:border-emerald-400 dark:border-slate-700 dark:bg-slate-900 dark:text-slate-300'
                  }`}
                >
                  <input
                    type="checkbox"
                    checked={checked}
                    onChange={(e) => toggleFetched(modelId, e.target.checked)}
                    className="h-3 w-3 accent-emerald-600"
                  />
                  {modelId}
                </label>
              );
            })}
          </div>
        </div>
      ) : (
        <p className="text-[11px] text-slate-400 dark:text-slate-500">
          {t('在上方点击「获取模型」后，可在此勾选加入目录。')}
        </p>
      )}

      <div className="flex items-center gap-2">
        <input
          type="text"
          value={draftId}
          onChange={(e) => setDraftId(e.target.value)}
          onKeyDown={(e) => {
            if (e.key === 'Enter') {
              e.preventDefault();
              handleAddDraft();
            }
          }}
          placeholder={t('手动输入模型 ID，如 glm-5-turbo')}
          className={inputClass}
        />
        <button
          type="button"
          disabled={!draftId.trim()}
          onClick={handleAddDraft}
          title={t('以当前 Base URL 的已知元数据补全后加入目录')}
          className="inline-flex shrink-0 items-center gap-1 rounded-lg border border-emerald-500/35 bg-emerald-500/10 px-2.5 py-1.5 text-[11px] font-medium text-emerald-700 transition-colors hover:bg-emerald-500/20 disabled:cursor-not-allowed disabled:opacity-50 dark:text-emerald-300"
        >
          <Plus className="h-3 w-3" />
          {t('添加模型')}
        </button>
      </div>
    </div>
  );
}
