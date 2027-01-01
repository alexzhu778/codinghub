/**
 * 「设置 → 模型」读写接口（按 agent 设默认运行设置）：
 * GET/PUT /_panel/api/v1/agents/{agent}/default-runtime-settings
 * GET     /_panel/api/v1/api-pool
 *
 * 基础字段六项：defaultModel、defaultThinkingLevel、subagentModel、
 * subagentThinkingLevel、autoCompactEnabled、autoCompactTriggerTokens。
 * PUT 为补丁语义（出现的键才生效、null 清除、缺失保留），调用方只传
 * 改动过的键；pi 另可带 enabledModels / modelThinkingLevels 两个整键。
 * GET 非 pi 另返回 accounts（每账户 panel/disk 六字段对照）。
 */

export interface AgentDefaultRuntimeSettings {
  defaultModel?: string | null;
  defaultThinkingLevel?: string | null;
  subagentModel?: string | null;
  subagentThinkingLevel?: string | null;
  autoCompactEnabled?: boolean | null;
  autoCompactTriggerTokens?: number | null;
  /** pi 专用：已启用模型条目（元素至少含 id，其余原样保留）。 */
  enabledModels?: Array<Record<string, unknown> & { id: string }> | null;
  /** pi 专用：model id → thinking level（跟随全局的模型不在 map 中）。 */
  modelThinkingLevels?: Record<string, string> | null;
}

/** 每账户 panel（面板库值）/ disk（磁盘现值）对照：只含基础六字段。 */
export interface AgentAccountRuntimeSettings {
  defaultModel?: string | null;
  defaultThinkingLevel?: string | null;
  subagentModel?: string | null;
  subagentThinkingLevel?: string | null;
  autoCompactEnabled?: boolean | null;
  autoCompactTriggerTokens?: number | null;
}

export interface AgentRuntimeAccount {
  profileId: string;
  name: string | null;
  isNative: boolean;
  panel: AgentAccountRuntimeSettings | null;
  /** 读不出磁盘时为 null。 */
  disk: AgentAccountRuntimeSettings | null;
}

/** 可用模型条目：保留原始元数据（尤其每模型的 reasoningLevels）。 */
export interface RuntimeModelOptionLike {
  id: string;
  reasoningLevels?: string[] | null;
  [key: string]: unknown;
}

export type AgentRuntimeCapabilitiesLike = Record<string, unknown>;

export interface PiEffectiveRuntime {
  preferredDefaultModel: string | null;
  effectiveDefaultModel: string | null;
  defaultModelFallback: boolean;
  defaultModelNotice: string | null;
  preferredThinkingLevel: string | null;
  effectiveThinkingLevel: string | null;
  thinkingLevelDowngraded: boolean;
  thinkingLevelNotice: string | null;
  preferredSubagentModel: string | null;
  effectiveSubagentModel: string | null;
  subagentModelFallback: boolean;
  subagentModelNotice: string | null;
  preferredSubagentThinkingLevel: string | null;
  effectiveSubagentThinkingLevel: string | null;
  subagentThinkingLevelDowngraded: boolean;
  subagentThinkingLevelNotice: string | null;
}

export interface AgentDefaultRuntimeSettingsResponse {
  runtimeSettings: AgentDefaultRuntimeSettings;
  capabilities: AgentRuntimeCapabilitiesLike | null;
  availableModels: string[];
  /** 带元数据的可用模型（id + reasoningLevels 等），与 availableModels 同源。 */
  availableModelOptions: RuntimeModelOptionLike[];
  /** model id → reasoningLevels（来自 availableModels / capabilities 元数据）。 */
  reasoningLevelsByModel: Record<string, string[]>;
  /** pi 已启用模型上限（顶层或 capabilities.maxEnabledModels）。 */
  maxEnabledModels: number | null;
  /** 非 pi 的每账户 panel/disk 对照；pi 不返回（null）。 */
  accounts: AgentRuntimeAccount[] | null;
  piEffective: PiEffectiveRuntime | null;
  /** 缓存模型列表的更新时间（原始字符串，展示时转本地时间）；GET 可选返回。 */
  modelsUpdatedAt?: string | null;
  /** `modelsUpdatedAt` 的别名（后端亦可能返回 `updatedAt`）。 */
  updatedAt?: string | null;
  /** Stage 166 D-105: 原生环境是否已配置（未返回时为 undefined，保持兼容）。 */
  nativeConfigured?: boolean;
}

export interface RefreshAgentModelsResult {
  status: number;
  ok: boolean;
  availableModels: string[];
  models: string[];
  modelsUpdatedAt: string | null;
  updatedAt: string | null;
  error: string | null;
  body: Record<string, unknown>;
}

export type AgentDefaultRuntimeSettingsResult = AgentDefaultRuntimeSettingsResponse;

export interface ApiPoolEntry {
  boundAgents: string[];
  models: string[];
  vendorId?: string;
  endpointId?: string;
  [key: string]: unknown;
}

export interface SaveAgentDefaultRuntimeSettingsResult {
  status: number;
  ok: boolean;
  body: Record<string, unknown>;
}

const CROPPED_KEYS = [
  "defaultModel",
  "defaultThinkingLevel",
  "subagentModel",
  "subagentThinkingLevel",
  "autoCompactEnabled",
  "autoCompactTriggerTokens",
] as const;

function isRecord(value: unknown): value is Record<string, unknown> {
  return typeof value === "object" && value !== null && !Array.isArray(value);
}

export function cropAgentDefaultRuntimeSettings(
  settings: AgentDefaultRuntimeSettings | Record<string, unknown> | undefined | null,
): AgentDefaultRuntimeSettings {
  if (!settings || typeof settings !== "object") return {};
  const src = settings as Record<string, unknown>;
  const out: AgentDefaultRuntimeSettings = {};
  for (const key of CROPPED_KEYS) {
    if (!(key in src)) continue;
    const value = src[key];
    if (key === "autoCompactEnabled") {
      if (typeof value === "boolean" || value === null) out[key] = value as boolean | null;
    } else if (key === "autoCompactTriggerTokens") {
      if (typeof value === "number" && Number.isFinite(value)) out[key] = value;
      else if (value === null) out[key] = null;
    } else {
      if (typeof value === "string" || value === null) out[key] = value as string | null;
    }
  }
  // pi 整键（仅当键出现时才带，补丁语义）：enabledModels / modelThinkingLevels。
  if ("enabledModels" in src) {
    const enabled = normalizeEnabledModels(src.enabledModels);
    out.enabledModels = src.enabledModels === null ? null : enabled;
  }
  if ("modelThinkingLevels" in src) {
    out.modelThinkingLevels =
      src.modelThinkingLevels === null ? null : normalizeThinkingLevels(src.modelThinkingLevels);
  }
  return out;
}

/** enabledModels 归一：字符串 → {id}；对象保留全部额外字段并规范 id；去重保序。 */
export function normalizeEnabledModels(
  raw: unknown,
): Array<Record<string, unknown> & { id: string }> {
  if (!Array.isArray(raw)) return [];
  const out: Array<Record<string, unknown> & { id: string }> = [];
  for (const item of raw) {
    if (typeof item === "string" && item.trim() !== "") {
      const id = item.trim();
      if (!out.some((e) => e.id === id)) out.push({ id });
      continue;
    }
    if (isRecord(item)) {
      const id = modelIdOf(item);
      if (!id) continue;
      if (!out.some((e) => e.id === id)) out.push({ ...item, id });
    }
  }
  return out;
}

/** modelThinkingLevels 归一：只留字符串值（跟随全局的模型由调用方不放入）。 */
export function normalizeThinkingLevels(raw: unknown): Record<string, string> {
  const out: Record<string, string> = {};
  if (!isRecord(raw)) return out;
  for (const [key, value] of Object.entries(raw)) {
    if (typeof value === "string" && value.trim() !== "") out[key] = value;
    else if (typeof value === "number" && Number.isFinite(value)) out[key] = String(value);
  }
  return out;
}

function levelsList(value: unknown): string[] | null {
  if (!Array.isArray(value)) return null;
  const out: string[] = [];
  for (const item of value) {
    if (typeof item === "string" && item.trim() !== "" && !out.includes(item.trim())) {
      out.push(item.trim());
    } else if (isRecord(item)) {
      const lv = item.effort ?? item.level ?? item.id ?? item.name;
      if (typeof lv === "string" && lv.trim() !== "" && !out.includes(lv.trim())) out.push(lv.trim());
    }
  }
  return out;
}

function reasoningLevelsOf(record: Record<string, unknown>): string[] | null {
  for (const key of [
    "reasoningLevels",
    "reasoning_levels",
    "supportedReasoningLevels",
    "supported_reasoning_levels",
  ]) {
    const levels = levelsList(record[key]);
    if (levels) return levels;
  }
  return null;
}

/** 可用模型条目归一：保留原始对象与 reasoningLevels，按 id 去重（补齐等级）。 */
export function normalizeModelOptions(raw: unknown): RuntimeModelOptionLike[] {
  if (!Array.isArray(raw)) return [];
  const out: RuntimeModelOptionLike[] = [];
  for (const item of raw) {
    let option: RuntimeModelOptionLike | null = null;
    if (typeof item === "string" && item.trim() !== "") {
      option = { id: item.trim() };
    } else if (isRecord(item)) {
      const id = modelIdOf(item);
      if (!id) continue;
      option = { ...item, id };
      const levels = reasoningLevelsOf(item);
      if (levels) option.reasoningLevels = levels;
    }
    if (!option) continue;
    const existing = out.find((o) => o.id === option!.id);
    if (existing) {
      if (!existing.reasoningLevels?.length && option.reasoningLevels?.length) {
        existing.reasoningLevels = option.reasoningLevels;
      }
      continue;
    }
    out.push(option);
  }
  return out;
}

const GENERIC_LEVEL_KEYS = new Set([
  "thinkingLevels",
  "subagentThinkingLevels",
  "perModelThinkingLevels",
  "efforts",
  "levels",
  "reasoningLevels",
  "reasoning_levels",
  "supportedReasoningLevels",
  "supported_reasoning_levels",
]);

/** 递归收集 model id → reasoningLevels（availableModels / capabilities 等多来源）。 */
function collectReasoningLevels(
  map: Record<string, string[]>,
  value: unknown,
  depth: number,
): void {
  if (depth > 6 || value === null || value === undefined) return;
  if (Array.isArray(value)) {
    for (const item of value) collectReasoningLevels(map, item, depth + 1);
    return;
  }
  if (!isRecord(value)) return;
  const levels = reasoningLevelsOf(value);
  const id = modelIdOf(value);
  if (levels && levels.length > 0 && id && !map[id]) map[id] = levels;
  for (const [key, val] of Object.entries(value)) {
    if (GENERIC_LEVEL_KEYS.has(key)) continue;
    if (Array.isArray(val)) {
      // id → 等级字符串数组的映射形状（如 capabilities 中的逐模型表）。
      if (val.length > 0 && val.every((item) => typeof item === "string") && !map[key]) {
        const levels = levelsList(val);
        if (levels && levels.length > 0) map[key] = levels;
        continue;
      }
      collectReasoningLevels(map, val, depth + 1);
    } else if (isRecord(val)) {
      const inner = reasoningLevelsOf(val);
      if (inner && inner.length > 0 && !GENERIC_LEVEL_KEYS.has(key) && !map[key]) {
        map[key] = inner;
      } else {
        collectReasoningLevels(map, val, depth + 1);
      }
    }
  }
}

function pickPositiveInt(...sources: unknown[]): number | null {
  for (const source of sources) {
    if (!isRecord(source)) continue;
    for (const key of ["maxEnabledModels", "max_enabled_models"]) {
      const v = source[key];
      if (typeof v === "number" && Number.isFinite(v) && v > 0) return Math.trunc(v);
    }
  }
  return null;
}

function sixFieldsOf(raw: unknown): AgentAccountRuntimeSettings | null {
  if (!isRecord(raw)) return null;
  const cropped = cropAgentDefaultRuntimeSettings(raw);
  return {
    defaultModel: cropped.defaultModel ?? null,
    defaultThinkingLevel: cropped.defaultThinkingLevel ?? null,
    subagentModel: cropped.subagentModel ?? null,
    subagentThinkingLevel: cropped.subagentThinkingLevel ?? null,
    autoCompactEnabled: cropped.autoCompactEnabled ?? null,
    autoCompactTriggerTokens: cropped.autoCompactTriggerTokens ?? null,
  };
}

/** accounts 归一：panel 缺失为 null、disk 读不出为 null（见契约）。 */
export function normalizeRuntimeAccounts(raw: unknown): AgentRuntimeAccount[] | null {
  if (!Array.isArray(raw)) return null;
  const out: AgentRuntimeAccount[] = [];
  for (const item of raw) {
    if (!isRecord(item)) continue;
    const profileIdRaw = item.profileId ?? item.profile_id ?? item.id;
    if (typeof profileIdRaw !== "string" || profileIdRaw === "") continue;
    out.push({
      profileId: profileIdRaw,
      name: typeof item.name === "string" && item.name !== "" ? item.name : null,
      isNative: item.isNative === true || item.is_native === true || item.native === true,
      panel: sixFieldsOf(item.panel),
      disk: sixFieldsOf(item.disk),
    });
  }
  return out;
}

function modelIdOf(item: unknown): string | null {
  if (typeof item === "string" && item.trim() !== "") return item.trim();
  if (isRecord(item)) {
    const id = item.id ?? item.name ?? item.model;
    if (typeof id === "string" && id.trim() !== "") return id.trim();
  }
  return null;
}

export function normalizeModelIds(raw: unknown): string[] {
  if (!Array.isArray(raw)) return [];
  const out: string[] = [];
  for (const item of raw) {
    const id = modelIdOf(item);
    if (id && !out.includes(id)) out.push(id);
  }
  return out;
}

function stringOrNull(value: unknown): string | null {
  return typeof value === "string" && value !== "" ? value : null;
}

function boolOrFalse(value: unknown): boolean {
  return value === true;
}

function timestampString(value: unknown): string | null {
  if (typeof value === "string" && value.trim() !== "") return value.trim();
  if (typeof value === "number" && Number.isFinite(value)) {
    const date = new Date(value);
    return Number.isNaN(date.getTime()) ? null : date.toISOString();
  }
  return null;
}

const UPDATED_AT_KEYS = ["modelsUpdatedAt", "updatedAt", "models_updated_at", "updated_at"] as const;

function pickModelsUpdatedAt(...sources: unknown[]): string | null {
  for (const source of sources) {
    if (!isRecord(source)) continue;
    for (const key of UPDATED_AT_KEYS) {
      const picked = timestampString(source[key]);
      if (picked) return picked;
    }
    // 后端亦可能把时间放在嵌套的 data/entry/result 里
    for (const nestedKey of ["data", "entry", "result"]) {
      const nested = source[nestedKey];
      if (!isRecord(nested)) continue;
      for (const key of UPDATED_AT_KEYS) {
        const picked = timestampString(nested[key]);
        if (picked) return picked;
      }
    }
  }
  return null;
}

/** 把 ISO/时间字符串转本地展示格式；无法解析时返回 null（不回显原始字符串）。 */
export function formatModelsUpdatedAt(value: string | null | undefined): string | null {
  if (!value) return null;
  const date = new Date(value);
  if (Number.isNaN(date.getTime())) return null;
  return date.toLocaleString();
}

function errorTextFromRecord(record: Record<string, unknown>, status: number): string {
  if (typeof record.error === "string" && record.error !== "") return record.error;
  if (typeof record.message === "string" && record.message !== "") return record.message;
  return status ? `HTTP ${status}` : "refresh-models failed";
}

export function normalizePiEffectiveRuntime(raw: unknown): PiEffectiveRuntime | null {
  if (!isRecord(raw)) return null;
  return {
    preferredDefaultModel: stringOrNull(raw.preferredDefaultModel),
    effectiveDefaultModel: stringOrNull(raw.effectiveDefaultModel),
    defaultModelFallback: boolOrFalse(raw.defaultModelFallback),
    defaultModelNotice: stringOrNull(raw.defaultModelNotice),
    preferredThinkingLevel: stringOrNull(raw.preferredThinkingLevel),
    effectiveThinkingLevel: stringOrNull(raw.effectiveThinkingLevel),
    thinkingLevelDowngraded: boolOrFalse(raw.thinkingLevelDowngraded),
    thinkingLevelNotice: stringOrNull(raw.thinkingLevelNotice),
    preferredSubagentModel: stringOrNull(raw.preferredSubagentModel),
    effectiveSubagentModel: stringOrNull(raw.effectiveSubagentModel),
    subagentModelFallback: boolOrFalse(raw.subagentModelFallback),
    subagentModelNotice: stringOrNull(raw.subagentModelNotice),
    preferredSubagentThinkingLevel: stringOrNull(raw.preferredSubagentThinkingLevel),
    effectiveSubagentThinkingLevel: stringOrNull(raw.effectiveSubagentThinkingLevel),
    subagentThinkingLevelDowngraded: boolOrFalse(raw.subagentThinkingLevelDowngraded),
    subagentThinkingLevelNotice: stringOrNull(raw.subagentThinkingLevelNotice),
  };
}

export function normalizeAgentDefaultRuntimeSettingsResponse(
  raw: unknown,
): AgentDefaultRuntimeSettingsResponse {
  const empty: AgentDefaultRuntimeSettingsResponse = {
    runtimeSettings: {},
    capabilities: null,
    availableModels: [],
    availableModelOptions: [],
    reasoningLevelsByModel: {},
    maxEnabledModels: null,
    accounts: null,
    piEffective: null,
    modelsUpdatedAt: null,
    updatedAt: null,
  };
  if (!isRecord(raw)) return empty;
  const settingsSource =
    (isRecord(raw.runtimeSettings) && raw.runtimeSettings) ||
    (isRecord(raw.settings) && raw.settings) ||
    (isRecord(raw.defaultRuntimeSettings) && raw.defaultRuntimeSettings) ||
    (isRecord(raw.defaults) && raw.defaults) ||
    raw;
  const capabilities = isRecord(raw.capabilities)
    ? raw.capabilities
    : isRecord(settingsSource.capabilities)
      ? settingsSource.capabilities
      : null;
  const nestedSource = (["data", "entry", "result"] as const)
    .map((key) => raw[key])
    .find((value): value is Record<string, unknown> => isRecord(value));
  const availableModels = normalizeModelIds(
    raw.availableModels ??
      raw.models ??
      settingsSource.availableModels ??
      settingsSource.models ??
      nestedSource?.availableModels ??
      nestedSource?.models,
  );
  const piEffective = normalizePiEffectiveRuntime(
    raw.piEffective ?? (isRecord(settingsSource) ? settingsSource.piEffective : undefined),
  );
  const modelsUpdatedAt = pickModelsUpdatedAt(raw, settingsSource);
  // 带元数据的模型条目：主来源 + capabilities 内的模型元数据多来源合并。
  const reasoningLevelsByModel: Record<string, string[]> = {};
  collectReasoningLevels(reasoningLevelsByModel, raw, 0);
  collectReasoningLevels(reasoningLevelsByModel, capabilities, 0);
  const optionSources: unknown[] = [
    raw.availableModels,
    raw.models,
    settingsSource.availableModels,
    settingsSource.models,
    capabilities?.availableModels,
    capabilities?.models,
    capabilities?.modelOptions,
    raw.modelOptions,
    raw.modelDetails,
    nestedSource?.availableModels,
    nestedSource?.models,
  ];
  const mergedOptions: RuntimeModelOptionLike[] = [];
  for (const source of optionSources) {
    for (const option of normalizeModelOptions(source)) {
      const existing = mergedOptions.find((o) => o.id === option.id);
      if (existing) {
        if (!existing.reasoningLevels?.length && option.reasoningLevels?.length) {
          existing.reasoningLevels = option.reasoningLevels;
        }
        continue;
      }
      mergedOptions.push({ ...option });
    }
  }
  for (const option of mergedOptions) {
    const levels = reasoningLevelsByModel[option.id];
    if (levels && levels.length > 0 && !option.reasoningLevels?.length) {
      option.reasoningLevels = levels;
    }
  }
  // availableModels 字符串列表与条目 id 对齐（补上仅在元数据里出现的模型）。
  const availableModelOptions = mergedOptions;
  if (availableModelOptions.length > 0 && availableModels.length === 0) {
    for (const option of availableModelOptions) availableModels.push(option.id);
  } else {
    for (const option of availableModelOptions) {
      if (!availableModels.includes(option.id)) availableModels.push(option.id);
    }
  }
  const accounts = normalizeRuntimeAccounts(
    raw.accounts ?? settingsSource.accounts ?? nestedSource?.accounts,
  );
  const maxEnabledModels = pickPositiveInt(raw, capabilities, settingsSource, nestedSource);
  const rawNativeConfigured =
    typeof raw.nativeConfigured === "boolean"
      ? raw.nativeConfigured
      : typeof raw.native_configured === "boolean"
        ? raw.native_configured
        : undefined;
  return {
    runtimeSettings: cropAgentDefaultRuntimeSettings(settingsSource),
    capabilities,
    availableModels,
    availableModelOptions,
    reasoningLevelsByModel,
    maxEnabledModels,
    accounts,
    piEffective,
    modelsUpdatedAt,
    updatedAt: modelsUpdatedAt,
    ...(rawNativeConfigured !== undefined ? { nativeConfigured: rawNativeConfigured } : {}),
  };
}

async function parseBody(res: Response): Promise<unknown> {
  try {
    return await res.json();
  } catch {
    return null;
  }
}

/**
 * 读取某 agent 的默认运行设置；失败（非 2xx 或网络异常）时抛错并保留
 * 错误信息，绝不以空设置冒充成功（调用方据此展示错误与重试）。
 */
export async function fetchAgentDefaultRuntimeSettings(
  agent: string,
  fetchImpl: typeof fetch = fetch,
): Promise<AgentDefaultRuntimeSettingsResponse> {
  try {
    const res = await fetchImpl(
      `/_panel/api/v1/agents/${encodeURIComponent(agent)}/default-runtime-settings`,
      { credentials: "same-origin" },
    );
    if (!res.ok) {
      const body = await parseBody(res);
      const record = isRecord(body) ? body : {};
      const text = errorTextFromRecord(record, res.status);
      // HTTP 错误信息里保留状态码，便于页面提示中定位。
      throw new Error(res.status && !text.includes(String(res.status)) ? `HTTP ${res.status}: ${text}` : text);
    }
    const body = await parseBody(res);
    return normalizeAgentDefaultRuntimeSettingsResponse(body);
  } catch (err) {
    throw err instanceof Error ? err : new Error(String(err));
  }
}

/**
 * 触发后端实时刷新某 agent 的可用模型列表（POST .../refresh-models，实时执行如 `opencode models`）。
 * 成功时返回最新 `models`/`availableModels` 与更新时间；失败（非 2xx、`{ ok:false }` 或网络异常）时
 * `ok:false` 且 `availableModels` 为空，调用方应保留已渲染的缓存列表不清空。
 */
export async function refreshAgentModels(
  agent: string,
  fetchImpl: typeof fetch = fetch,
): Promise<RefreshAgentModelsResult> {
  try {
    const res = await fetchImpl(`/_panel/api/v1/agents/${encodeURIComponent(agent)}/refresh-models`, {
      method: "POST",
      credentials: "same-origin",
      headers: { "Content-Type": "application/json" },
      body: JSON.stringify({}),
    });
    const body = await parseBody(res);
    const record = isRecord(body) ? body : {};
    const normalized = normalizeAgentDefaultRuntimeSettingsResponse(record);
    const fromCache = record.fromCache === true;
    const hasError = typeof record.error === "string" && record.error.trim() !== "";
    const ok = res.ok && record.ok !== false && !fromCache && !hasError;
    return {
      status: res.status,
      ok,
      availableModels: normalized.availableModels,
      models: normalized.availableModels,
      modelsUpdatedAt: normalized.modelsUpdatedAt ?? null,
      updatedAt: normalized.updatedAt ?? null,
      error: ok ? null : errorTextFromRecord(record, res.status),
      body: record,
    };
  } catch (err) {
    return {
      status: 0,
      ok: false,
      availableModels: [],
      models: [],
      modelsUpdatedAt: null,
      updatedAt: null,
      error: err instanceof Error ? err.message : String(err),
      body: {},
    };
  }
}

/** opencode 专用别名：POST /_panel/api/v1/agents/opencode/refresh-models。 */
export async function refreshOpencodeModels(
  fetchImpl: typeof fetch = fetch,
): Promise<RefreshAgentModelsResult> {
  return refreshAgentModels("opencode", fetchImpl);
}

/** 保存某 agent 的默认运行设置（PUT 补丁：仅传出现的键，pi 整键替换两个专用键）。 */
export async function saveAgentDefaultRuntimeSettings(
  agent: string,
  settings: AgentDefaultRuntimeSettings,
  fetchImpl: typeof fetch = fetch,
): Promise<SaveAgentDefaultRuntimeSettingsResult> {
  const cropped = cropAgentDefaultRuntimeSettings(settings);
  const res = await fetchImpl(
    `/_panel/api/v1/agents/${encodeURIComponent(agent)}/default-runtime-settings`,
    {
      method: "PUT",
      credentials: "same-origin",
      headers: { "Content-Type": "application/json" },
      body: JSON.stringify(cropped),
    },
  );
  const body = await parseBody(res);
  const record = isRecord(body) ? body : {};
  return { status: res.status, ok: res.ok && record.ok !== false, body: record };
}

function normalizeApiPoolEntry(raw: unknown): ApiPoolEntry | null {
  if (!isRecord(raw)) return null;
  const boundRaw = raw.boundAgents ?? raw.bound_agents ?? raw.agents ?? raw.agent;
  const boundAgents: string[] = [];
  if (typeof boundRaw === "string" && boundRaw !== "") boundAgents.push(boundRaw);
  else if (Array.isArray(boundRaw)) {
    for (const item of boundRaw) {
      if (typeof item === "string" && item !== "" && !boundAgents.includes(item)) boundAgents.push(item);
      else if (isRecord(item) && typeof item.id === "string" && !boundAgents.includes(item.id)) boundAgents.push(item.id);
      else if (isRecord(item) && typeof item.agent === "string" && !boundAgents.includes(item.agent)) boundAgents.push(item.agent);
    }
  }
  if (typeof raw.boundAgent === "string" && !boundAgents.includes(raw.boundAgent)) {
    boundAgents.push(raw.boundAgent);
  }
  const models = normalizeModelIds(raw.models ?? raw.availableModels ?? raw.modelIds);
  const rest: Record<string, unknown> = { ...raw };
  delete rest.claudeMapping;
  delete rest.claude_mapping;
  const vendorRaw = raw.vendorId ?? raw.vendor_id ?? raw.provider;
  const endpointRaw = raw.endpointId ?? raw.endpoint_id ?? raw.variantId;
  const vendorId = typeof vendorRaw === "string" && vendorRaw !== "" ? vendorRaw : undefined;
  const endpointId = typeof endpointRaw === "string" && endpointRaw !== "" ? endpointRaw : undefined;
  return {
    ...rest,
    boundAgents,
    models,
    ...(vendorId !== undefined ? { vendorId } : {}),
    ...(endpointId !== undefined ? { endpointId } : {}),
  };
}

/** 读取 API 池条目；404/网络失败时优雅降级为空列表不报错。 */
export async function fetchApiPoolEntries(
  fetchImpl: typeof fetch = fetch,
): Promise<ApiPoolEntry[]> {
  try {
    const res = await fetchImpl("/_panel/api/v1/api-pool", { credentials: "same-origin" });
    if (!res.ok) return [];
    const body = await parseBody(res);
    let list: unknown[] | null = null;
    if (Array.isArray(body)) list = body;
    else if (isRecord(body)) {
      for (const key of ["entries", "pools", "apiPool", "items", "data", "results"]) {
        if (Array.isArray(body[key])) {
          list = body[key] as unknown[];
          break;
        }
      }
    }
    if (!list) return [];
    const out: ApiPoolEntry[] = [];
    for (const item of list) {
      const entry = normalizeApiPoolEntry(item);
      if (entry) out.push(entry);
    }
    return out;
  } catch {
    return [];
  }
}
