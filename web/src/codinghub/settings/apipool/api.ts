/**
 * API 池条目读写接口（`/_panel/api/v1/api-pool`）：
 * GET    /_panel/api/v1/api-pool                     列表
 * POST   /_panel/api/v1/api-pool                     新建
 * PUT    /_panel/api/v1/api-pool/{id}                编辑（apiKey 留空/缺省 = 不修改）
 * DELETE /_panel/api/v1/api-pool/{id}                删除（被引用时后端 409）
 * POST   /_panel/api/v1/api-pool/{id}/test           测试连通
 * POST   /_panel/api/v1/api-pool/{id}/refresh-models 刷新该条目可用模型
 * POST   /_panel/api/v1/api-pool/fetch-models        读取模型（新建：按表单端点/密钥探测；
 *                                                    编辑：带 id 时后端用已存密钥）
 * POST   /_panel/api/v1/api-pool/import-existing     迁入现有 API 卡（{ dryRun }）
 *
 * 列表响应容错裸数组与 { entries } 两种形态；字段按线格式归一化，
 * 绝不把掩码之外的明文密钥回显到列表（keyMasked 由后端下发）。
 */

import type {
  VendorGroupBinding,
  VendorPreset,
  VendorProtocolGroup,
  VendorVariant,
} from "./vendorRegistry.ts";

export interface CustomProtocolUrls {
  anthropic?: string;
  openai?: string;
}

export interface ApiPoolModelDetail { id: string; reasoningLevels: string[] | null; supportedEndpoints?: string[]; }

export interface ApiPoolEntry {
  id: string;
  name: string;
  vendorId: string;
  endpointId: string;
  provider: string;
  /** Pi 原生 provider id（后端下发时透传；C676 / I-331 自带地址判定用） */
  providerId?: string;
  /** Pi 原生内置标记（后端下发时透传；true 时 pi 空地址合法、用 Pi 自带地址） */
  piNativeBuiltin?: boolean;
  baseUrl: string;
  customUrls?: CustomProtocolUrls | null;
  keyMasked: string;
  models: string[];
  modelDetails?: ApiPoolModelDetail[];
  modelsUpdatedAt?: string | null;
  modelsStale?: boolean;
  createdAt: string;
  updatedAt: string;
  boundAgents: string[];
}

/** 新建/编辑提交体；apiKey 为空字符串时编辑场景按「不修改」处理（调用方应省略该键）。 */
export interface ApiPoolUpsertInput {
  name: string;
  vendorId: string;
  endpointId: string;
  provider: string;
  baseUrl: string;
  customUrls?: CustomProtocolUrls | null;
  apiKey?: string;
  models: string[];
}

/** 读取模型请求体（新建按端点+密钥探测，编辑带 id 复用已存密钥）。 */
export interface FetchApiPoolModelsInput {
  id?: string;
  vendorId: string;
  endpointId: string;
  provider?: string;
  baseUrl?: string;
  customUrls?: CustomProtocolUrls | null;
  apiKey?: string;
}

export interface ApiPoolApiResult<T> {
  status: number;
  ok: boolean;
  body: T;
  /** 409 重复条目时后端下发的已有条目 id（透传，不含密钥）。 */
  existingId?: string | null;
  /** 409 重复条目时后端下发的已有条目名称。 */
  existingName?: string | null;
}

function modelDetailsOf(raw: unknown): ApiPoolModelDetail[] | undefined {
  if (!Array.isArray(raw)) return undefined;
  const out: ApiPoolModelDetail[] = [];
  for (const item of raw) {
    if (!isRecord(item)) continue;
    const id = stringOf(item.id || item.name).trim();
    if (id === "") continue;
    const levelsRaw = item.reasoningLevels ?? item.reasoning_levels;
    const ep = item.supportedEndpoints ?? item.supported_endpoints;
    const se = Array.isArray(ep) ? stringListOf(ep) : [];
    out.push({ id, reasoningLevels: Array.isArray(levelsRaw) ? stringListOf(levelsRaw) : null, ...(se.length > 0 ? { supportedEndpoints: se } : {}) });
  }
  return out;
}

function existingOf(body: Record<string, unknown>): {
  existingId: string | null;
  existingName: string | null;
} {
  const pick = (keys: string[]): string | null => {
    for (const key of keys) {
      const value = body[key];
      if (typeof value === "string" && value !== "") return value;
    }
    return null;
  };
  return {
    existingId: pick(["existingId", "existing_id"]),
    existingName: pick(["existingName", "existing_name"]),
  };
}

/** 迁入预览/结果中的单条（容错：后端可返回条目全字段或仅摘要字段）。 */
export interface ApiPoolImportEntry {
  id?: string;
  name: string;
  vendorId?: string;
  endpointId?: string;
  provider?: string;
  baseUrl?: string;
  models?: string[];
  [key: string]: unknown;
}

export const API_POOL_URL = "/_panel/api/v1/api-pool";

function isRecord(value: unknown): value is Record<string, unknown> {
  return typeof value === "object" && value !== null && !Array.isArray(value);
}

function stringOf(value: unknown): string {
  return typeof value === "string" ? value : value == null ? "" : String(value);
}

function stringListOf(value: unknown): string[] {
  if (!Array.isArray(value)) return [];
  const out: string[] = [];
  for (const item of value) {
    if (typeof item === "string" && item !== "" && !out.includes(item)) out.push(item);
    else if (isRecord(item) && typeof item.id === "string" && item.id !== "" && !out.includes(item.id)) {
      out.push(item.id);
    }
  }
  return out;
}

export function normalizeCustomProtocolUrls(raw: unknown): CustomProtocolUrls | null {
  if (!isRecord(raw)) return null;
  const out: CustomProtocolUrls = {};
  if (typeof raw.anthropic === "string" && raw.anthropic !== "") out.anthropic = raw.anthropic;
  if (typeof raw.openai === "string" && raw.openai !== "") out.openai = raw.openai;
  return out;
}

export function normalizeApiPoolEntry(raw: unknown): ApiPoolEntry | null {
  if (!isRecord(raw)) return null;
  const id = stringOf(raw.id).trim();
  if (id === "") return null;
  const customUrls = normalizeCustomProtocolUrls(raw.customUrls);
  const modelsUpdatedRaw = raw.modelsUpdatedAt ?? raw.models_updated_at;
  const modelDetails = modelDetailsOf(raw.modelDetails ?? raw.model_details);
  const providerId = stringOf(raw.providerId || raw.provider_id).trim();
  const piNativeRaw = raw.piNativeBuiltin ?? raw.pi_native_builtin;
  const piNativeBuiltin =
    piNativeRaw === true || piNativeRaw === "true"
      ? true
      : piNativeRaw === false || piNativeRaw === "false"
        ? false
        : undefined;
  return {
    id,
    name: stringOf(raw.name),
    vendorId: stringOf(raw.vendorId || raw.vendor_id || raw.provider),
    endpointId: stringOf(raw.endpointId || raw.endpoint_id || raw.variantId),
    provider: stringOf(raw.provider || raw.vendorId),
    ...(providerId !== "" ? { providerId } : {}),
    ...(piNativeBuiltin !== undefined ? { piNativeBuiltin } : {}),
    baseUrl: stringOf(raw.baseUrl || raw.base_url || customUrls?.anthropic || customUrls?.openai),
    customUrls,
    keyMasked: stringOf(raw.keyMasked || raw.key_masked),
    models: stringListOf(raw.models ?? raw.availableModels ?? raw.modelIds),
    ...(modelDetails ? { modelDetails } : {}),
    modelsUpdatedAt:
      typeof modelsUpdatedRaw === "string" && modelsUpdatedRaw !== ""
        ? modelsUpdatedRaw
        : modelsUpdatedRaw == null
          ? null
          : stringOf(modelsUpdatedRaw) || null,
    modelsStale:
      raw.modelsStale === true ||
      raw.models_stale === true ||
      raw.modelsStale === "true" ||
      raw.models_stale === "true",
    createdAt: stringOf(raw.createdAt || raw.created_at),
    updatedAt: stringOf(raw.updatedAt || raw.updated_at),
    boundAgents: stringListOf(raw.boundAgents ?? raw.bound_agents ?? raw.agents),
  };
}

function listFromPayload(body: unknown, keys: readonly string[]): unknown[] {
  if (Array.isArray(body)) return body;
  if (isRecord(body)) {
    for (const key of keys) {
      if (Array.isArray(body[key])) return body[key] as unknown[];
    }
  }
  return [];
}

async function parseJson(res: Response): Promise<unknown> {
  try {
    return await res.json();
  } catch {
    return null;
  }
}

function recordOf(body: unknown): Record<string, unknown> {
  return isRecord(body) ? body : {};
}

export async function fetchApiPoolEntries(
  fetchImpl: typeof fetch = fetch,
): Promise<ApiPoolApiResult<ApiPoolEntry[]>> {
  const res = await fetchImpl(API_POOL_URL, { credentials: "same-origin" });
  const body = await parseJson(res);
  if (!res.ok) return { status: res.status, ok: false, body: [] };
  const entries: ApiPoolEntry[] = [];
  for (const item of listFromPayload(body, ["entries", "pools", "apiPool", "items", "data", "results"])) {
    const entry = normalizeApiPoolEntry(item);
    if (entry) entries.push(entry);
  }
  return { status: res.status, ok: true, body: entries };
}

export async function createApiPoolEntry(
  input: ApiPoolUpsertInput,
  fetchImpl: typeof fetch = fetch,
): Promise<ApiPoolApiResult<Record<string, unknown>>> {
  const res = await fetchImpl(API_POOL_URL, {
    method: "POST",
    credentials: "same-origin",
    headers: { "Content-Type": "application/json" },
    body: JSON.stringify(input),
  });
  const body = recordOf(await parseJson(res));
  return { status: res.status, ok: res.ok && body.ok !== false, body, ...existingOf(body) };
}

export async function updateApiPoolEntry(
  id: string,
  input: ApiPoolUpsertInput,
  fetchImpl: typeof fetch = fetch,
): Promise<ApiPoolApiResult<Record<string, unknown>>> {
  const res = await fetchImpl(`${API_POOL_URL}/${encodeURIComponent(id)}`, {
    method: "PUT",
    credentials: "same-origin",
    headers: { "Content-Type": "application/json" },
    body: JSON.stringify(input),
  });
  const body = recordOf(await parseJson(res));
  return { status: res.status, ok: res.ok && body.ok !== false, body, ...existingOf(body) };
}

export interface DeleteApiPoolResult {
  status: number;
  ok: boolean;
  body: Record<string, unknown>;
  /** 被引用时后端列出的引用方（409 时优先展示）。 */
  references: string[];
  error: string | null;
}

function referencesFrom(body: Record<string, unknown>): string[] {
  for (const key of ["references", "referrers", "boundAgents", "refers", "inUseBy"]) {
    const list = stringListOf(body[key]);
    if (list.length > 0) return list;
  }
  if (isRecord(body.detail)) return referencesFrom(body.detail);
  return [];
}

export async function deleteApiPoolEntry(
  id: string,
  fetchImpl: typeof fetch = fetch,
): Promise<DeleteApiPoolResult> {
  const res = await fetchImpl(`${API_POOL_URL}/${encodeURIComponent(id)}`, {
    method: "DELETE",
    credentials: "same-origin",
  });
  const body = recordOf(await parseJson(res));
  const references = referencesFrom(body);
  const error =
    typeof body.error === "string" && body.error !== ""
      ? body.error
      : typeof body.message === "string" && body.message !== ""
        ? body.message
        : res.ok
          ? null
          : `HTTP ${res.status}`;
  return { status: res.status, ok: res.ok && body.ok !== false, body, references, error };
}

export interface TestApiPoolResult {
  status: number;
  ok: boolean;
  message: string;
  latencyMs: number | null;
}

export async function testApiPoolEntry(
  id: string,
  fetchImpl: typeof fetch = fetch,
): Promise<TestApiPoolResult> {
  const res = await fetchImpl(`${API_POOL_URL}/${encodeURIComponent(id)}/test`, {
    method: "POST",
    credentials: "same-origin",
    headers: { "Content-Type": "application/json" },
    body: JSON.stringify({}),
  });
  const body = recordOf(await parseJson(res));
  const latencyMs =
    typeof body.latencyMs === "number" && Number.isFinite(body.latencyMs) ? body.latencyMs : null;
  const message =
    typeof body.message === "string" && body.message !== ""
      ? body.message
      : typeof body.error === "string" && body.error !== ""
        ? body.error
        : `HTTP ${res.status}`;
  return { status: res.status, ok: res.ok && body.ok !== false, message, latencyMs };
}

export interface FetchApiPoolModelsResult {
  status: number;
  ok: boolean;
  models: string[];
  modelDetails?: ApiPoolModelDetail[];
  error: string | null;
}

export async function fetchApiPoolModels(
  input: FetchApiPoolModelsInput,
  fetchImpl: typeof fetch = fetch,
): Promise<FetchApiPoolModelsResult> {
  const res = await fetchImpl(`${API_POOL_URL}/fetch-models`, {
    method: "POST",
    credentials: "same-origin",
    headers: { "Content-Type": "application/json" },
    body: JSON.stringify(input),
  });
  const body = await parseJson(res);
  if (!res.ok) {
    const record = recordOf(body);
    return {
      status: res.status,
      ok: false,
      models: [],
      error:
        typeof record.error === "string" && record.error !== ""
          ? record.error
          : typeof record.message === "string" && record.message !== ""
            ? record.message
            : `HTTP ${res.status}`,
    };
  }
  const models = stringListOf(
    isRecord(body) ? (body.models ?? body.data ?? body.items) : body,
  );
  const modelDetails = isRecord(body)
    ? modelDetailsOf(body.modelDetails ?? body.model_details)
    : undefined;
  return { status: res.status, ok: true, models, ...(modelDetails ? { modelDetails } : {}), error: null };
}

export interface RefreshApiPoolModelsResult {
  status: number;
  ok: boolean;
  models: string[];
  modelDetails?: ApiPoolModelDetail[];
  modelsUpdatedAt: string | null;
  modelsStale: boolean;
  syncedProfiles: number;
  error: string | null;
}

/**
 * 刷新某条池账号的可用模型列表。
 * 容错后端返回形态：顶层平铺字段、`{ entry: {...} }` 嵌套或二者并存时均可解析。
 */
export async function refreshApiPoolModels(
  id: string,
  fetchImpl: typeof fetch = fetch,
): Promise<RefreshApiPoolModelsResult> {
  const res = await fetchImpl(`${API_POOL_URL}/${encodeURIComponent(id)}/refresh-models`, {
    method: "POST",
    credentials: "same-origin",
    headers: { "Content-Type": "application/json" },
    body: JSON.stringify({}),
  });
  const body = await parseJson(res);
  const record = recordOf(body);
  const entryRecord = isRecord(record.entry) ? record.entry : isRecord(record.result) ? record.result : {};
  const nestedOrTop = (key: string, snakeKey: string): unknown =>
    record[key] ?? record[snakeKey] ?? entryRecord[key] ?? entryRecord[snakeKey];
  const models = stringListOf(
    record.models ?? entryRecord.models ?? record.data ?? entryRecord.data ?? record.items ?? entryRecord.items,
  );
  const updatedRaw = nestedOrTop("modelsUpdatedAt", "models_updated_at");
  const modelsUpdatedAt =
    typeof updatedRaw === "string" && updatedRaw !== ""
      ? updatedRaw
      : updatedRaw == null
        ? null
        : stringOf(updatedRaw) || null;
  const staleRaw = nestedOrTop("modelsStale", "models_stale");
  const modelsStale = staleRaw === true || staleRaw === "true";
  const syncedRaw = nestedOrTop("syncedProfiles", "synced_profiles");
  const syncedProfiles =
    typeof syncedRaw === "number" && Number.isFinite(syncedRaw) ? syncedRaw : 0;
  const ok = res.ok && record.ok !== false;
  const error = ok
    ? null
    : typeof record.error === "string" && record.error !== ""
      ? record.error
      : typeof entryRecord.error === "string" && entryRecord.error !== ""
        ? entryRecord.error
        : typeof record.message === "string" && record.message !== ""
          ? record.message
          : `HTTP ${res.status}`;
  const modelDetails =
    modelDetailsOf(record.modelDetails ?? record.model_details) ??
    modelDetailsOf(entryRecord.modelDetails ?? entryRecord.model_details);
  return {
    status: res.status,
    ok,
    models,
    ...(modelDetails ? { modelDetails } : {}),
    modelsUpdatedAt,
    modelsStale,
    syncedProfiles,
    error,
  };
}

export interface ImportExistingResult {
  status: number;
  ok: boolean;
  entries: ApiPoolImportEntry[];
  count: number | null;
  error: string | null;
}

export async function importExistingApiPoolEntries(
  dryRun: boolean,
  fetchImpl: typeof fetch = fetch,
): Promise<ImportExistingResult> {
  const res = await fetchImpl(`${API_POOL_URL}/import-existing`, {
    method: "POST",
    credentials: "same-origin",
    headers: { "Content-Type": "application/json" },
    body: JSON.stringify({ dryRun }),
  });
  const body = await parseJson(res);
  const record = recordOf(body);
  const rawList = listFromPayload(body, [
    "entries",
    "preview",
    "items",
    "toImport",
    "candidates",
    "data",
    "results",
    "apiPool",
  ]);
  const entries: ApiPoolImportEntry[] = [];
  for (const item of rawList) {
    if (!isRecord(item)) continue;
    entries.push({
      ...item,
      name: stringOf(item.name),
      vendorId: stringOf(item.vendorId),
      endpointId: stringOf(item.endpointId),
      provider: stringOf(item.provider),
      baseUrl: stringOf(item.baseUrl),
      models: stringListOf(item.models),
    });
  }
  const count =
    typeof record.imported === "number"
      ? record.imported
      : typeof record.count === "number"
        ? record.count
        : typeof record.created === "number"
          ? record.created
          : entries.length > 0
            ? entries.length
            : null;
  return {
    status: res.status,
    ok: res.ok && record.ok !== false,
    entries,
    count,
    error:
      typeof record.error === "string" && record.error !== ""
        ? record.error
        : res.ok
          ? null
          : typeof record.message === "string" && record.message !== ""
            ? record.message
            : `HTTP ${res.status}`,
  };
}

/** 供应商/端点预设表端点（C568：优先服务端表，404/失败时回落本地 vendorRegistry）。 */
export const VENDOR_PRESETS_URL = "/_panel/api/v1/system/vendor-presets";

const PRESET_GROUP_KEYS: readonly VendorProtocolGroup[] = ["claude", "codex", "pi", "generic"];

function normalizePresetBinding(raw: unknown): VendorGroupBinding | undefined {
  if (!isRecord(raw)) return undefined;
  const binding: VendorGroupBinding = {
    baseUrl: stringOf(raw.baseUrl || raw.base_url),
    defaultModel: stringOf(raw.defaultModel || raw.default_model),
  };
  const models = stringListOf(raw.models);
  if (models.length > 0) binding.models = models;
  const defaultSubagentModel = stringOf(raw.defaultSubagentModel || raw.default_subagent_model);
  if (defaultSubagentModel !== "") binding.defaultSubagentModel = defaultSubagentModel;
  const providerId = stringOf(raw.providerId || raw.provider_id);
  if (providerId !== "") binding.providerId = providerId;
  const claudeModelSlot = stringOf(raw.claudeModelSlot);
  if (claudeModelSlot !== "") binding.claudeModelSlot = claudeModelSlot;
  const claudeSonnetModel = stringOf(raw.claudeSonnetModel);
  if (claudeSonnetModel !== "") binding.claudeSonnetModel = claudeSonnetModel;
  const claudeFableModel = stringOf(raw.claudeFableModel);
  if (claudeFableModel !== "") binding.claudeFableModel = claudeFableModel;
  if (typeof raw.claudeEnable1mSuffix === "boolean") binding.claudeEnable1mSuffix = raw.claudeEnable1mSuffix;
  if (raw.claudeAuthMode === "auth_token" || raw.claudeAuthMode === "api_key") {
    binding.claudeAuthMode = raw.claudeAuthMode;
  }
  if (isRecord(raw.claudeExtraOptions)) {
    const extra: Record<string, string> = {};
    for (const [key, value] of Object.entries(raw.claudeExtraOptions)) extra[key] = stringOf(value);
    binding.claudeExtraOptions = extra;
  }
  if (raw.codexWireApi === "responses" || raw.codexWireApi === "chat") binding.codexWireApi = raw.codexWireApi;
  if (typeof raw.piNativeBuiltin === "boolean") binding.piNativeBuiltin = raw.piNativeBuiltin;
  if (typeof raw.piExclusiveProvider === "boolean") binding.piExclusiveProvider = raw.piExclusiveProvider;
  const piDisplayName = stringOf(raw.piDisplayName);
  if (piDisplayName !== "") binding.piDisplayName = piDisplayName;
  const modelsUrlOverride = stringOf(raw.modelsUrlOverride);
  if (modelsUrlOverride !== "") binding.modelsUrlOverride = modelsUrlOverride;
  const protocolBadge = stringOf(raw.protocolBadge);
  if (protocolBadge !== "") binding.protocolBadge = protocolBadge;
  const hint = stringOf(raw.hint);
  if (hint !== "") binding.hint = hint;
  const compatNotice = stringOf(raw.compatNotice);
  if (compatNotice !== "") binding.compatNotice = compatNotice;
  return binding;
}

/** 供应商视图（内置预设 + 用户自定义供应商）：在预设表基础上带 userDefined/inUse 与协议地址。 */
export interface VendorPresetView extends VendorPreset {
  userDefined?: boolean;
  inUse?: number;
  anthropicUrl?: string;
  openaiUrl?: string;
}

/** 用户供应商视图（POST/PUT vendor-presets 的返回体容错解析结果）。 */
export interface UserVendorView {
  id: string;
  label: string;
  anthropicUrl?: string;
  openaiUrl?: string;
  userDefined?: boolean;
  inUse?: number;
  /** 后端预设视图解析结果（唯一预设来源，禁止前端再自拼变体）；端点取 `preset.variants[0].id`。 */
  preset?: VendorPresetView | null;
  endpointId?: string;
  variants?: VendorVariant[];
  [key: string]: unknown;
}

function flatProtocolUrls(raw: Record<string, unknown>): { anthropic: string; openai: string } {
  const custom = isRecord(raw.customUrls) ? raw.customUrls : {};
  return {
    anthropic: stringOf(raw.anthropicUrl || raw.anthropic_url || custom.anthropic),
    openai: stringOf(raw.openaiUrl || raw.openai_url || custom.openai),
  };
}

const BUILTIN_VENDOR_EN_LABELS: Readonly<Record<string, string>> = {
  glm: "Zhipu GLM",
  kimi: "Moonshot Kimi",
  deepseek: "DeepSeek",
  opencode: "OpenCode Go",
  volcengine: "Volcengine",
  commandcode: "Command Code",
  custom: "Custom Compatible Endpoint",
};

const BUILTIN_VARIANT_EN_LABELS: Readonly<Record<string, Readonly<Record<string, string>>>> = {
  glm: {
    "coding-cn": "Coding Plan (China)",
    "coding-global": "Coding Plan (Global)",
    "paas-cn": "PaaS Pay-as-you-go (China)",
    "paas-global": "PaaS Pay-as-you-go (Global)",
  },
  kimi: {
    "coding-cn": "Coding Plan",
    "coding-global": "Coding Plan (Global)",
  },
  deepseek: {
    official: "Official Direct",
  },
  opencode: {
    go: "OpenCode Go Subscription",
  },
  volcengine: {
    "agent-plan": "Agent Plan",
    "coding-plan": "Coding Plan",
    payg: "Ark Pay-as-you-go",
  },
  commandcode: { goat: "GOAT & above" },
  custom: { manual: "Manual Setup" },
};

/**
 * Pick localized display name for a vendor preset or endpoint variant.
 * Chinese locales use `label`; non-Chinese locales prefer `labelEn` (from TOML/backend)
 * with built-in China/Global fallback, then `label`.
 */
export function localizedVendorLabel(
  item: { id?: string; label: string; labelEn?: string } | null | undefined,
  locale: string,
  parentVendorId?: string,
): string {
  if (!item) return "";
  if (locale.toLowerCase().startsWith("zh")) return item.label;
  if (item.labelEn && item.labelEn.trim() !== "") return item.labelEn;
  const id = item.id ?? "";
  if (parentVendorId) {
    return BUILTIN_VARIANT_EN_LABELS[parentVendorId]?.[id] ?? item.label;
  }
  return BUILTIN_VENDOR_EN_LABELS[id] ?? item.label;
}

export function normalizeVendorPreset(raw: unknown): VendorPresetView | null {
  if (!isRecord(raw)) return null;
  const id = stringOf(raw.id).trim();
  if (id === "") return null;
  const flat = flatProtocolUrls(raw);
  const userDefined = raw.userDefined === true || /^user-/i.test(id);
  // 后端真实形态（GET/POST/PUT vendor-presets）必带 variants 数组，变体 id 以
  // 后端返回为准（如用户供应商为 "default"，见 vendors.rs build_user_vendor_toml）；
  // 仅旧平铺形态兜底时才按后端生成规则合成变体，绝不写死内置 custom 的手动变体名。
  const fallbackVariantId =
    stringOf(raw.endpointId || raw.variantId || raw.defaultEndpointId).trim() ||
    (userDefined ? "default" : "");
  if (!Array.isArray(raw.variants)) {
    // 用户供应商平铺形态 {id,label,anthropicUrl?,openaiUrl?}（旧后端容错）：合成单个变体走普通预设路径。
    if (!userDefined && flat.anthropic === "" && flat.openai === "") return null;
    const variant: VendorVariant = { id: fallbackVariantId, label: stringOf(raw.label) || id };
    if (flat.anthropic !== "") variant.claude = { baseUrl: flat.anthropic, defaultModel: "" };
    if (flat.openai !== "") {
      variant.codex = { baseUrl: flat.openai, defaultModel: "", providerId: id };
      variant.pi = { baseUrl: flat.openai, defaultModel: "", providerId: id };
      variant.generic = { baseUrl: flat.openai, defaultModel: "" };
    }
    return {
      id: id as VendorPreset["id"],
      label: stringOf(raw.label) || id,
      shortLabel: stringOf(raw.shortLabel) || stringOf(raw.label) || id,
      description: stringOf(raw.description),
      apiKeyPlaceholder: stringOf(raw.apiKeyPlaceholder),
      dotClass: stringOf(raw.dotClass),
      accentClass: stringOf(raw.accentClass),
      pinned: raw.pinned === true,
      models: [],
      variants: [variant],
      ...(userDefined ? { userDefined: true } : {}),
      ...(typeof raw.inUse === "number" && Number.isFinite(raw.inUse) ? { inUse: raw.inUse } : {}),
      ...(flat.anthropic !== "" ? { anthropicUrl: flat.anthropic } : {}),
      ...(flat.openai !== "" ? { openaiUrl: flat.openai } : {}),
    };
  }
  const variants: VendorVariant[] = [];
  for (const item of raw.variants) {
    if (!isRecord(item)) continue;
    const variantId = stringOf(item.id).trim();
    if (variantId === "") continue;
    const variant: VendorVariant = {
      id: variantId,
      label: stringOf(item.label) || variantId,
      ...(stringOf(item.labelEn || item.label_en) !== "" ? { labelEn: stringOf(item.labelEn || item.label_en) } : {}),
      hidden: Boolean(item.hidden),
    };
    const billingNote = stringOf(item.billingNote || item.billing_note);
    if (billingNote !== "") variant.billingNote = billingNote;
    for (const groupKey of PRESET_GROUP_KEYS) {
      const binding = normalizePresetBinding(item[groupKey]);
      if (binding) variant[groupKey] = binding;
    }
    variants.push(variant);
  }
  if (variants.length === 0) {
    if (!userDefined && flat.anthropic === "" && flat.openai === "") return null;
    const variant: VendorVariant = { id: fallbackVariantId, label: stringOf(raw.label) || id };
    if (flat.anthropic !== "") variant.claude = { baseUrl: flat.anthropic, defaultModel: "" };
    if (flat.openai !== "") {
      variant.codex = { baseUrl: flat.openai, defaultModel: "", providerId: id };
      variant.pi = { baseUrl: flat.openai, defaultModel: "", providerId: id };
      variant.generic = { baseUrl: flat.openai, defaultModel: "" };
    }
    variants.push(variant);
  }
  const models: VendorPreset["models"] = [];
  if (Array.isArray(raw.models)) {
    for (const item of raw.models) {
      if (typeof item === "string" && item !== "") models.push({ id: item });
      else if (isRecord(item) && stringOf(item.id) !== "") {
        models.push({ ...(item as unknown as VendorPreset["models"][number]), id: stringOf(item.id) });
      }
    }
  }
  const label = stringOf(raw.label) || id;
  const labelEn = stringOf(raw.labelEn || raw.label_en);
  const shortLabelEn = stringOf(raw.shortLabelEn || raw.short_label_en);
  const descriptionEn = stringOf(raw.descriptionEn || raw.description_en);
  return {
    id: id as VendorPreset["id"],
    label,
    ...(labelEn !== "" ? { labelEn } : {}),
    shortLabel: stringOf(raw.shortLabel) || label,
    ...(shortLabelEn !== "" ? { shortLabelEn } : {}),
    description: stringOf(raw.description),
    ...(descriptionEn !== "" ? { descriptionEn } : {}),
    apiKeyPlaceholder: stringOf(raw.apiKeyPlaceholder),
    dotClass: stringOf(raw.dotClass),
    accentClass: stringOf(raw.accentClass),
    pinned: raw.pinned === true,
    models,
    variants,
    ...(userDefined ? { userDefined: true } : {}),
    ...(typeof raw.inUse === "number" && Number.isFinite(raw.inUse) ? { inUse: raw.inUse } : {}),
    ...(flat.anthropic !== "" ? { anthropicUrl: flat.anthropic } : {}),
    ...(flat.openai !== "" ? { openaiUrl: flat.openai } : {}),
  };
}

/** 供应商协议地址：平铺字段优先，其次首个变体的 claude（anthropic）/ generic·codex·pi（openai）。 */
export function presetProtocolUrls(preset: VendorPresetView | VendorPreset | null | undefined): {
  anthropic: string;
  openai: string;
} {
  if (!preset) return { anthropic: "", openai: "" };
  const view = preset as VendorPresetView;
  const variant = preset.variants?.[0];
  return {
    anthropic: (view.anthropicUrl ?? variant?.claude?.baseUrl ?? "").trim(),
    openai: (view.openaiUrl ?? variant?.generic?.baseUrl ?? variant?.codex?.baseUrl ?? variant?.pi?.baseUrl ?? "").trim(),
  };
}

export function parseUserVendor(raw: unknown): UserVendorView | null {
  if (!isRecord(raw)) return null;
  const nested = [raw.vendor, raw.preset, raw.data].find((v) => isRecord(v)) as Record<string, unknown> | undefined;
  const src = nested ?? raw;
  const id = stringOf(src.id).trim();
  if (id === "") return null;
  const flat = flatProtocolUrls(src);
  // 直接复用后端预设视图解析函数：preset 即唯一预设来源，endpointId 一律取其 variants[0].id。
  const presetView = normalizeVendorPreset(src);
  const urls = presetView ? presetProtocolUrls(presetView) : flat;
  return {
    ...(src as Record<string, unknown>),
    id,
    label: stringOf(src.label) || id,
    ...(urls.anthropic !== "" ? { anthropicUrl: urls.anthropic } : {}),
    ...(urls.openai !== "" ? { openaiUrl: urls.openai } : {}),
    userDefined: src.userDefined === true || /^user-/i.test(id),
    inUse: typeof src.inUse === "number" && Number.isFinite(src.inUse) ? src.inUse : 0,
    preset: presetView,
    endpointId: presetView?.variants[0]?.id ?? "",
    variants: presetView?.variants ?? [],
  };
}

export interface FetchVendorPresetsResult {
  status: number;
  ok: boolean;
  /** 404/失败/无有效条目时为 null，调用方回落本地 vendorRegistry。 */
  presets: VendorPresetView[] | null;
}

export async function fetchVendorPresets(
  fetchImpl: typeof fetch = fetch,
): Promise<FetchVendorPresetsResult> {
  const res = await fetchImpl(VENDOR_PRESETS_URL, { credentials: "same-origin" });
  const body = await parseJson(res);
  if (!res.ok) return { status: res.status, ok: false, presets: null };
  const presets: VendorPresetView[] = [];
  for (const item of listFromPayload(body, ["presets", "vendors", "vendorPresets", "items", "data", "results"])) {
    const preset = normalizeVendorPreset(item);
    if (preset) presets.push(preset);
  }
  if (presets.length === 0) return { status: res.status, ok: false, presets: null };
  return { status: res.status, ok: true, presets };
}

/* --------------------------------------------------------- 用户供应商 CRUD */

export interface UserVendorInput {
  label: string;
  anthropicUrl?: string;
  openaiUrl?: string;
}

export interface UserVendorPatch {
  label?: string;
  anthropicUrl?: string;
  openaiUrl?: string;
}

export interface UserVendorResult {
  status: number;
  ok: boolean;
  body: Record<string, unknown>;
  vendor: UserVendorView | null;
  /** 409 重复时已有供应商 id/label（透传后端）。 */
  existingId: string | null;
  existingLabel: string | null;
  /** 删除 409 时在用条目数。 */
  inUse: number | null;
  error: string | null;
}

function vendorConflictOf(body: Record<string, unknown>): { existingId: string | null; existingLabel: string | null } {
  const pick = (keys: string[]): string | null => {
    for (const key of keys) {
      const value = body[key];
      if (typeof value === "string" && value !== "") return value;
    }
    return null;
  };
  return {
    existingId: pick(["existingId", "existing_id"]),
    existingLabel: pick(["existingLabel", "existing_label"]),
  };
}

function vendorResultOf(status: number, ok: boolean, body: Record<string, unknown>): UserVendorResult {
  const inUseRaw = body.inUse;
  return {
    status,
    ok,
    body,
    vendor: ok ? parseUserVendor(body) : null,
    ...vendorConflictOf(body),
    inUse: typeof inUseRaw === "number" && Number.isFinite(inUseRaw) ? inUseRaw : null,
    error:
      typeof body.error === "string" && body.error !== ""
        ? body.error
        : typeof body.message === "string" && body.message !== ""
          ? body.message
          : ok
            ? null
            : `HTTP ${status}`,
  };
}

/** POST /system/vendor-presets {label, anthropicUrl?, openaiUrl?} → 201 供应商视图。 */
export async function createUserVendor(
  input: UserVendorInput,
  fetchImpl: typeof fetch = fetch,
): Promise<UserVendorResult> {
  const payload: Record<string, string> = { label: input.label.trim() };
  if ((input.anthropicUrl ?? "").trim() !== "") payload.anthropicUrl = (input.anthropicUrl ?? "").trim();
  if ((input.openaiUrl ?? "").trim() !== "") payload.openaiUrl = (input.openaiUrl ?? "").trim();
  const res = await fetchImpl(VENDOR_PRESETS_URL, {
    method: "POST",
    credentials: "same-origin",
    headers: { "Content-Type": "application/json" },
    body: JSON.stringify(payload),
  });
  const body = recordOf(await parseJson(res));
  return vendorResultOf(res.status, res.ok && body.ok !== false, body);
}

/** PUT /system/vendor-presets/{id}（只带要改的键）。 */
export async function updateUserVendor(
  id: string,
  patch: UserVendorPatch,
  fetchImpl: typeof fetch = fetch,
): Promise<UserVendorResult> {
  const payload: Record<string, string> = {};
  if (patch.label !== undefined) payload.label = patch.label.trim();
  if (patch.anthropicUrl !== undefined) payload.anthropicUrl = patch.anthropicUrl.trim();
  if (patch.openaiUrl !== undefined) payload.openaiUrl = patch.openaiUrl.trim();
  const res = await fetchImpl(`${VENDOR_PRESETS_URL}/${encodeURIComponent(id)}`, {
    method: "PUT",
    credentials: "same-origin",
    headers: { "Content-Type": "application/json" },
    body: JSON.stringify(payload),
  });
  const body = recordOf(await parseJson(res));
  return vendorResultOf(res.status, res.ok && body.ok !== false, body);
}

/**
 * 用户供应商视图 → 预设表条目：直接复用后端预设视图解析函数 `normalizeVendorPreset`，
 * 不再自拼变体（旧实现写死内置 custom 的手动变体名，与后端用户供应商变体对不上，会被
 * `validate_vendor_and_endpoint` 以「不存在端点」拒绝）。已带 `preset` 时直接返回；
 * 仅旧平铺视图兜底走同一解析函数（其变体合成规则见 `normalizeVendorPreset`）。
 */
export function userVendorViewToPreset(vendor: UserVendorView): VendorPresetView {
  if (vendor.preset) return vendor.preset;
  const preset = normalizeVendorPreset({
    id: vendor.id,
    label: vendor.label,
    ...(vendor.anthropicUrl ? { anthropicUrl: vendor.anthropicUrl } : {}),
    ...(vendor.openaiUrl ? { openaiUrl: vendor.openaiUrl } : {}),
    ...(vendor.variants && vendor.variants.length > 0 ? { variants: vendor.variants } : {}),
    ...(vendor.endpointId ? { endpointId: vendor.endpointId } : {}),
    userDefined: true,
    inUse: vendor.inUse ?? 0,
  });
  if (preset) return preset;
  return {
    id: vendor.id as VendorPreset["id"],
    label: vendor.label,
    shortLabel: vendor.label,
    description: "",
    apiKeyPlaceholder: "",
    dotClass: "",
    accentClass: "",
    pinned: false,
    models: [],
    variants: [{ id: vendor.endpointId ?? "", label: vendor.label }],
    userDefined: true,
    inUse: vendor.inUse ?? 0,
    ...(vendor.anthropicUrl ? { anthropicUrl: vendor.anthropicUrl } : {}),
    ...(vendor.openaiUrl ? { openaiUrl: vendor.openaiUrl } : {}),
  };
}

/** DELETE /system/vendor-presets/{id} → 204；inUse>0 时 409 {error,inUse}。 */
export async function deleteUserVendor(
  id: string,
  fetchImpl: typeof fetch = fetch,
): Promise<UserVendorResult> {
  const res = await fetchImpl(`${VENDOR_PRESETS_URL}/${encodeURIComponent(id)}`, {
    method: "DELETE",
    credentials: "same-origin",
  });
  const body = res.status === 204 ? {} : recordOf(await parseJson(res));
  return vendorResultOf(res.status, res.ok && body.ok !== false, body);
}
