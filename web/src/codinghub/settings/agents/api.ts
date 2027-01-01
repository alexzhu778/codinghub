/**
 * 设置 → Agent 页后端客户端（Stage 135 S1b）。
 *
 * 全部走 `/_panel/api/v1/...`；响应解析对后端线格式做容错
 * （数组 / `{ profiles }` / `{ profile }` 等多种形态），
 * `GET /api-pool` 404 或空时优雅降级为空列表。
 */
export { startAccountLogin } from "../../login/loginPoller.ts";

export interface AgentProfile {
  id: string;
  agent: string;
  name: string;
  authKind?: string;
  credentialHint?: string | null;
  email?: string | null;
  isHostDefault?: boolean;
  is_host_default?: boolean;
  isActiveDefault?: boolean;
  is_active_default?: boolean;
  notes?: string | null;
  tags?: string[];
  providerOptions?: Record<string, string>;
  poolId?: string | null;
  apiPoolId?: string | null;
  runtimeSettings?: ProfileRuntimeSettingsValue | null;
  runtimeCapabilities?: Record<string, unknown> | null;
  accountDir?: string | null;
  accountHome?: string | null;
  profileDir?: string | null;
  dir?: string | null;
  path?: string | null;
  lastCheckStatus?: string | null;
  lastCheckMessage?: string | null;
  status?: string | null;
  checkStatus?: string | null;
  baseUrl?: string | null;
  model?: string | null;
  [key: string]: unknown;
}

export interface EngineInfo {
  id: string;
  installed?: boolean;
  binary?: string;
  [key: string]: unknown;
}

export interface ProfileRuntimeSettingsValue {
  defaultModel?: string | null;
  defaultThinkingLevel?: string | null;
  subagentModel?: string | null;
  subagentThinkingLevel?: string | null;
  autoCompactEnabled?: boolean | null;
  autoCompactTriggerTokens?: number | null;
  [key: string]: unknown;
}

export interface ApiPoolEntry {
  id: string;
  label: string;
  name?: string;
  agent?: string;
  vendorId?: string;
  endpointId?: string;
  provider?: string;
  baseUrl?: string;
  anthropicUrl?: string;
  openaiUrl?: string;
  customUrls?: { anthropic?: string; openai?: string } | null;
  models?: string[];
  [key: string]: unknown;
}

export interface ApiPoolSnapshot {
  entries: ApiPoolEntry[];
  bindings: Record<string, string[]>;
}

export interface OmpProviderEntry {
  providerId: string;
  displayName: string;
  authType?: string;
  baseUrl?: string | null;
  disabled?: boolean;
  configuredModels?: string[];
  [key: string]: unknown;
}

export interface ApiResult<T = unknown> {
  ok: boolean;
  status: number;
  body: T;
  error: string | null;
}

function isRecord(value: unknown): value is Record<string, unknown> {
  return !!value && typeof value === "object" && !Array.isArray(value);
}

function stringField(record: Record<string, unknown>, keys: string[]): string {
  for (const key of keys) {
    const value = record[key];
    if (typeof value === "string" && value.trim() !== "") return value;
  }
  return "";
}

function boolField(record: Record<string, unknown>, keys: string[]): boolean | undefined {
  for (const key of keys) {
    const value = record[key];
    if (typeof value === "boolean") return value;
  }
  return undefined;
}

async function requestJson(
  url: string,
  init?: RequestInit,
  fetchImpl?: typeof fetch,
): Promise<{ ok: boolean; status: number; body: unknown; error: string | null }> {
  const impl = fetchImpl ?? globalThis.fetch;
  try {
    const res = await impl(url, {
      credentials: "same-origin",
      ...init,
      headers: {
        "Content-Type": "application/json",
        ...(init?.headers ?? {}),
      },
    });
    let body: unknown = null;
    try {
      body = await res.json();
    } catch {
      body = null;
    }
    const status = typeof res.status === "number" ? res.status : 0;
    const ok = typeof res.ok === "boolean" ? res.ok : status === 0 || (status >= 200 && status < 300);
    const error = ok
      ? null
      : isRecord(body) && typeof body.error === "string" && body.error !== ""
        ? body.error
        : isRecord(body) && typeof body.message === "string" && body.message !== ""
          ? body.message
          : `HTTP ${status}`;
    return { ok, status, body, error };
  } catch (err) {
    return {
      ok: false,
      status: 0,
      body: null,
      error: err instanceof Error ? err.message : String(err),
    };
  }
}

/** 档案的账户目录路径：兼容后端可能下发的多种字段名。 */
export function profilePath(profile: AgentProfile): string {
  const candidates = [
    profile.accountDir,
    profile.accountHome,
    profile.profileDir,
    profile.dir,
    profile.path,
    profile.account_dir,
    profile.account_home,
    profile.profile_dir,
    profile.account_path,
    profile.configDir,
    profile.home,
    profile.directory,
  ];
  for (const candidate of candidates) {
    if (typeof candidate === "string" && candidate.trim() !== "") return candidate;
  }
  return "";
}

export function isBuiltinHostProfile(profile: AgentProfile): boolean {
  return profile.id.startsWith("builtin-host-");
}

export function isHostDefaultProfile(profile: AgentProfile): boolean {
  return profile.isHostDefault === true || profile.is_host_default === true || isBuiltinHostProfile(profile);
}

export function profileAuthKind(profile: AgentProfile): string {
  if (typeof profile.authKind === "string" && profile.authKind !== "") return profile.authKind;
  const snake = (profile as Record<string, unknown>).auth_kind;
  return typeof snake === "string" ? snake : "";
}

export function profileStatusText(profile: AgentProfile): string {
  const candidates = [
    profile.lastCheckStatus,
    profile.checkStatus,
    profile.status,
    profile.last_check_status,
  ];
  for (const candidate of candidates) {
    if (typeof candidate === "string" && candidate.trim() !== "") return candidate;
  }
  return "";
}

export function profileHintText(profile: AgentProfile): string {
  const candidates = [profile.credentialHint, profile.email, profile.hint, profile.credential_hint];
  for (const candidate of candidates) {
    if (typeof candidate === "string" && candidate.trim() !== "") return candidate;
  }
  return "";
}

function normalizeProfile(raw: unknown): AgentProfile | null {
  if (!isRecord(raw)) return null;
  const id = stringField(raw, ["id", "profileId"]);
  if (id === "") return null;
  const name = stringField(raw, ["name", "label", "displayName"]) || id;
  // Stage 165 C2 (I-378): 彻底屏蔽历史 OpenCode-live 幽灵快照卡
  if (id.toLowerCase() === "opencode-live" || name.toLowerCase() === "opencode-live") {
    return null;
  }
  const authKind = stringField(raw, ["authKind", "auth_kind"]);
  const isHostDefault = boolField(raw, ["isHostDefault", "is_host_default"]);
  const isActiveDefault = boolField(raw, ["isActiveDefault", "is_active_default"]);
  const normalized: AgentProfile = {
    ...(raw as AgentProfile),
    id,
    agent: stringField(raw, ["agent", "agentId", "engine"]),
    name,
    authKind: authKind || undefined,
  };
  if (isHostDefault !== undefined) normalized.isHostDefault = isHostDefault;
  if (isActiveDefault !== undefined) normalized.isActiveDefault = isActiveDefault;
  return normalized;
}

function listFromBody(body: unknown, keys: string[]): unknown[] {
  if (Array.isArray(body)) return body;
  if (!isRecord(body)) return [];
  for (const key of keys) {
    const value = body[key];
    if (Array.isArray(value)) return value;
  }
  if (Array.isArray(body.data)) return body.data;
  return [];
}

export function parseProfiles(body: unknown): AgentProfile[] {
  const list = listFromBody(body, ["profiles", "items", "entries", "list"]);
  const out: AgentProfile[] = [];
  for (const item of list) {
    const profile = normalizeProfile(item);
    if (profile) out.push(profile);
  }
  return out;
}

export function parseEngines(body: unknown): Record<string, EngineInfo> {
  const out: Record<string, EngineInfo> = {};
  const add = (id: string, meta: Record<string, unknown>) => {
    if (id === "" || id === "zcode") return;
    const installed = boolField(meta, ["installed", "available", "cliInstalled", "present", "exists"]);
    out[id] = {
      ...meta,
      id,
      ...(installed !== undefined ? { installed } : {}),
      binary: stringField(meta, ["binary", "cli", "command"]) || undefined,
    };
  };
  if (Array.isArray(body)) {
    for (const item of body) {
      if (!isRecord(item)) continue;
      const id = stringField(item, ["id", "agent", "engine", "name"]);
      add(id, item);
    }
    return out;
  }
  if (!isRecord(body)) return out;
  const engines = body.engines;
  if (Array.isArray(engines)) {
    for (const item of engines) {
      if (!isRecord(item)) continue;
      add(stringField(item, ["id", "agent", "engine", "name"]), item);
    }
    return out;
  }
  if (isRecord(engines)) {
    for (const [id, meta] of Object.entries(engines)) {
      add(id, isRecord(meta) ? meta : {});
    }
    return out;
  }
  // 直接以 agent id 为键的记录形态。
  for (const [id, meta] of Object.entries(body)) {
    if (isRecord(meta)) add(id, meta);
  }
  return out;
}

function idsFromBindingValue(value: unknown): string[] {
  if (typeof value === "string") return value.trim() === "" ? [] : [value];
  if (Array.isArray(value)) {
    const out: string[] = [];
    for (const item of value) {
      if (typeof item === "string" && item !== "") out.push(item);
      else if (isRecord(item)) {
        const id = stringField(item, ["id", "poolId", "profileId"]);
        if (id !== "") out.push(id);
      }
    }
    return out;
  }
  if (isRecord(value)) {
    const direct = stringField(value, ["poolId", "profileId", "id"]);
    if (direct !== "") return [direct];
    for (const key of ["poolIds", "profileIds", "ids", "apiPoolIds", "boundPoolIds", "selected"]) {
      const ids = idsFromBindingValue(value[key]);
      if (ids.length > 0) return ids;
    }
  }
  return [];
}

function bindingsFromRecord(record: Record<string, unknown>, out: Record<string, string[]>): void {
  for (const [agent, value] of Object.entries(record)) {
    const ids = idsFromBindingValue(value);
    if (ids.length > 0) out[agent] = ids;
  }
}

export function parseApiPool(body: unknown): ApiPoolSnapshot {
  const snapshot: ApiPoolSnapshot = { entries: [], bindings: {} };
  if (body === null || body === undefined) return snapshot;

  const list = listFromBody(body, ["pool", "entries", "items", "apiPool", "profiles", "data"]);
  const record = isRecord(body) ? body : {};

  const entryAgents: Array<{ entryId: string; agents: string[] }> = [];

  for (const item of list) {
    if (!isRecord(item)) continue;
    const id = stringField(item, ["id", "poolId", "profileId"]);
    if (id === "") continue;
    const label =
      stringField(item, ["label", "name", "displayName", "credentialHint", "profileName"]) || id;
    const agent = stringField(item, ["agent", "agentId"]) || undefined;
    snapshot.entries.push({ ...(item as ApiPoolEntry), id, label, name: label, agent });

    const boundAgents: string[] = [];
    const collect = (value: unknown) => {
      if (typeof value === "string" && value !== "") boundAgents.push(value);
      else if (Array.isArray(value)) {
        for (const v of value) if (typeof v === "string" && v !== "") boundAgents.push(v);
      }
    };
    collect(item.boundAgents);
    collect(item.boundTo);
    collect(item.agents);
    collect(item.boundAgent);
    if (typeof item.agent === "string" && item.agent !== "") boundAgents.push(item.agent);
    if (boundAgents.length > 0) entryAgents.push({ entryId: id, agents: boundAgents });
  }

  let hasExplicitBindings = false;
  for (const key of ["bindings", "agentBindings", "bound", "poolBindings"]) {
    const value = record[key];
    if (isRecord(value)) {
      bindingsFromRecord(value, snapshot.bindings);
      hasExplicitBindings = true;
    } else if (Array.isArray(value)) {
      for (const item of value) {
        if (!isRecord(item)) continue;
        const agent = stringField(item, ["agent", "agentId"]);
        if (agent === "") continue;
        const ids = idsFromBindingValue(item);
        if (ids.length > 0) snapshot.bindings[agent] = ids;
      }
      hasExplicitBindings = true;
    }
  }
  if (isRecord(record.agents)) {
    bindingsFromRecord(record.agents, snapshot.bindings);
    hasExplicitBindings = true;
  }

  if (!hasExplicitBindings) {
    for (const { entryId, agents } of entryAgents) {
      for (const agent of agents) {
        const current = snapshot.bindings[agent] ?? [];
        if (!current.includes(entryId)) snapshot.bindings[agent] = [...current, entryId];
      }
    }
  }

  return snapshot;
}

export function parseOmpProviders(body: unknown): OmpProviderEntry[] {
  const list = listFromBody(body, ["providers", "items", "entries"]);
  const out: OmpProviderEntry[] = [];
  for (const item of list) {
    if (!isRecord(item)) continue;
    const providerId = stringField(item, ["providerId", "id", "name", "provider_id"]);
    if (providerId === "") continue;
    out.push({
      ...(item as OmpProviderEntry),
      providerId,
      displayName:
        stringField(item, ["displayName", "name", "label", "display_name"]) || providerId,
      authType: stringField(item, ["authType", "auth_type"]) || undefined,
      disabled: boolField(item, ["disabled"]) ?? false,
      configuredModels: Array.isArray(item.configuredModels)
        ? (item.configuredModels as unknown[]).filter((m): m is string => typeof m === "string")
        : [],
    });
  }
  return out;
}

export function profileIdFromCreateBody(body: unknown): string {
  if (!isRecord(body)) return "";
  if (isRecord(body.profile)) {
    const id = stringField(body.profile, ["id", "profileId"]);
    if (id !== "") return id;
  }
  return stringField(body, ["profileId", "id"]);
}

export function paneIdFromLoginBody(body: unknown): string {
  if (!isRecord(body)) return "";
  const id = stringField(body, ["paneId", "terminalName", "address", "terminal", "pane_id"]);
  if (id !== "") return id;
  if (isRecord(body.data)) return paneIdFromLoginBody(body.data);
  return "";
}

export async function fetchEngines(
  fetchImpl?: typeof fetch,
): Promise<ApiResult<unknown> & { engines: Record<string, EngineInfo> }> {
  const res = await requestJson("/_panel/api/v1/system/engines", undefined, fetchImpl);
  return { ...res, body: res.body, engines: parseEngines(res.body) };
}
export const fetchSystemEngines = fetchEngines;
export const getEngines = fetchEngines;

export async function fetchProfiles(
  fetchImpl?: typeof fetch,
): Promise<ApiResult<unknown> & { profiles: AgentProfile[] }> {
  const res = await requestJson("/_panel/api/v1/profiles", undefined, fetchImpl);
  const profiles = res.ok ? parseProfiles(res.body) : [];
  return { ...res, profiles };
}
export const listProfiles = fetchProfiles;
export const getProfiles = fetchProfiles;

export async function fetchApiPool(
  fetchImpl?: typeof fetch,
): Promise<ApiResult<unknown> & ApiPoolSnapshot> {
  const res = await requestJson("/_panel/api/v1/api-pool", undefined, fetchImpl);
  // 404 / 空时优雅降级为空列表（不抛错、不阻塞其余卡片渲染）。
  const parsed = res.ok ? parseApiPool(res.body) : { entries: [], bindings: {} };
  return { ...res, entries: parsed.entries, bindings: parsed.bindings };
}
export const getApiPool = fetchApiPool;
export const listApiPool = fetchApiPool;

export async function fetchOmpProviders(
  fetchImpl?: typeof fetch,
): Promise<ApiResult<unknown> & { providers: OmpProviderEntry[] }> {
  const res = await requestJson("/_panel/api/v1/agents/omp/providers", undefined, fetchImpl);
  return { ...res, providers: res.ok ? parseOmpProviders(res.body) : [] };
}
export const listOmpProviders = fetchOmpProviders; export const getOmpProviders = fetchOmpProviders;

export async function fetchPiProviders(fetchImpl?: typeof fetch): Promise<ApiResult<unknown> & { providers: OmpProviderEntry[] }> { const res = await requestJson("/_panel/api/v1/agents/pi/providers", undefined, fetchImpl); return { ...res, providers: res.ok ? parseOmpProviders(res.body) : [] }; }

export interface CreateAccountPayload {
  agent: string;
  name?: string;
  mode: "host_default" | "isolated";
}

export async function createAccount(
  payload: CreateAccountPayload,
  fetchImpl?: typeof fetch,
): Promise<ApiResult<unknown> & { profileId: string; path: string }> {
  const res = await requestJson(
    "/_panel/api/v1/profiles/accounts",
    { method: "POST", body: JSON.stringify(payload) },
    fetchImpl,
  );
  const body = res.body;
  let path = "";
  if (isRecord(body)) {
    path =
      stringField(body, ["accountDir", "accountHome", "profileDir", "dir", "path"]) ||
      (isRecord(body.profile)
        ? stringField(body.profile, ["accountDir", "accountHome", "profileDir", "dir", "path"])
        : "");
  }
  return { ...res, profileId: profileIdFromCreateBody(body), path };
}
export const createZeroCopyAccount = createAccount;
export const createProfileAccount = createAccount;

export async function launchLoginTerminal(
  profileId: string,
  fetchImpl?: typeof fetch,
): Promise<ApiResult<unknown> & { paneId: string }> {
  const res = await requestJson(
    `/_panel/api/v1/profiles/${encodeURIComponent(profileId)}/login-terminal`,
    { method: "POST" },
    fetchImpl,
  );
  return { ...res, paneId: paneIdFromLoginBody(res.body) };
}
export const startLoginTerminal = launchLoginTerminal;

export async function checkProfile(
  profileId: string,
  fetchImpl?: typeof fetch,
): Promise<ApiResult<unknown> & { checkStatus: string; checkMessage: string }> {
  const res = await requestJson(
    `/_panel/api/v1/profiles/${encodeURIComponent(profileId)}/check`,
    { method: "POST" },
    fetchImpl,
  );
  let checkStatus = "";
  let checkMessage = "";
  if (isRecord(res.body)) {
    checkStatus = stringField(res.body, ["status", "checkStatus"]) || (res.ok ? "valid" : "");
    checkMessage = stringField(res.body, ["message", "detail"]) || "";
  }
  return { ...res, checkStatus, checkMessage };
}
export const checkProfileLogin = checkProfile;

export async function deleteProfile(
  profileId: string,
  fetchImpl?: typeof fetch,
): Promise<ApiResult<unknown>> {
  // 只移除登记：恒带 `?keepDir=true`，绝不删除账户目录。
  return requestJson(
    `/_panel/api/v1/profiles/${encodeURIComponent(profileId)}?keepDir=true`,
    { method: "DELETE" },
    fetchImpl,
  );
}
export const removeProfile = deleteProfile;

export async function bindApiPool(
  agent: string,
  poolIds: string[],
  fetchImpl?: typeof fetch,
): Promise<ApiResult<unknown>> {
  return requestJson(
    "/_panel/api/v1/api-pool/bind",
    { method: "POST", body: JSON.stringify({ agent, poolIds }) },
    fetchImpl,
  );
}
export const postApiPoolBind = bindApiPool;

/** 受管 API 条目的来源池账号 id：优先直填字段，其次备注/tags 中的 `managed-by: api-pool:<id>`。 */
export function extractProfilePoolId(profile: AgentProfile): string {
  const direct = stringField(profile as Record<string, unknown>, ["poolId", "apiPoolId", "api_pool_id"]);
  if (direct !== "") return direct;
  const texts: string[] = [];
  if (typeof profile.notes === "string") texts.push(profile.notes);
  if (Array.isArray(profile.tags)) {
    for (const tag of profile.tags) if (typeof tag === "string") texts.push(tag);
  }
  for (const text of texts) {
    const match = /managed-by:\s*api-pool:([^\s,;]+)/i.exec(text);
    if (match && match[1]) return match[1].trim();
  }
  return "";
}

/** 条目当前默认模型：运行设置优先，其次卡面 model。 */
export function profileDefaultModel(profile: AgentProfile): string {
  const fromRuntime = profile.runtimeSettings?.defaultModel;
  if (typeof fromRuntime === "string" && fromRuntime.trim() !== "") return fromRuntime;
  if (typeof profile.model === "string") return profile.model;
  return "";
}

/** 池账号可用模型（容错字符串数组与 `{id}` 对象数组）。 */
export function poolEntryModels(entry: ApiPoolEntry | undefined | null): string[] {
  if (!entry || !Array.isArray(entry.models)) return [];
  const out: string[] = [];
  for (const item of entry.models as unknown[]) {
    if (typeof item === "string" && item !== "" && !out.includes(item)) out.push(item);
    else if (isRecord(item)) {
      const id = stringField(item, ["id", "name"]);
      if (id !== "" && !out.includes(id)) out.push(id);
    }
  }
  return out;
}

export interface ParsedRuntimeSettings {
  runtimeSettings: ProfileRuntimeSettingsValue;
  capabilities: Record<string, unknown>;
  availableModels: string[];
}

function stringListField(record: Record<string, unknown>, keys: string[]): string[] {
  for (const key of keys) {
    const value = record[key];
    if (!Array.isArray(value)) continue;
    const out: string[] = [];
    for (const item of value) {
      if (typeof item === "string" && item !== "" && !out.includes(item)) out.push(item);
      else if (isRecord(item)) {
        const id = stringField(item, ["id", "name"]);
        if (id !== "" && !out.includes(id)) out.push(id);
      }
    }
    return out;
  }
  return [];
}

export function parseRuntimeSettingsBody(body: unknown): ParsedRuntimeSettings {
  const record = isRecord(body) ? body : {};
  const settingsRecord = isRecord(record.runtimeSettings)
    ? record.runtimeSettings
    : isRecord(record.settings)
      ? record.settings
      : record;
  const capabilities = isRecord(record.capabilities) ? record.capabilities : {};
  return {
    runtimeSettings: settingsRecord as ProfileRuntimeSettingsValue,
    capabilities,
    availableModels: stringListField(record, ["availableModels", "models", "suggestedModels"]),
  };
}

export async function fetchProfileById(
  profileId: string,
  fetchImpl?: typeof fetch,
): Promise<ApiResult<unknown> & { profile: AgentProfile | null }> {
  const res = await requestJson(
    `/_panel/api/v1/profiles/${encodeURIComponent(profileId)}`,
    undefined,
    fetchImpl,
  );
  let profile: AgentProfile | null = null;
  if (res.ok) {
    const body = res.body;
    const raw = isRecord(body) && isRecord(body.profile) ? body.profile : body;
    profile = normalizeProfile(raw);
    if (profile && isRecord(raw) && isRecord(raw.providerOptions)) {
      profile.providerOptions = raw.providerOptions as Record<string, string>;
    }
  }
  return { ...res, profile };
}
export const getProfileById = fetchProfileById;

export async function updateProfile(
  profileId: string,
  payload: Record<string, unknown>,
  fetchImpl?: typeof fetch,
): Promise<ApiResult<unknown>> {
  return requestJson(
    `/_panel/api/v1/profiles/${encodeURIComponent(profileId)}`,
    { method: "PUT", body: JSON.stringify(payload) },
    fetchImpl,
  );
}

/** 账户改名：PUT /profiles/{id} 请求体严格只有 `{ name }`。 */
export async function renameProfile(
  profileId: string,
  name: string,
  fetchImpl?: typeof fetch,
): Promise<ApiResult<unknown>> {
  return updateProfile(profileId, { name }, fetchImpl);
}
export const renameAuthProfile = renameProfile;

export async function activateProfile(
  profileId: string,
  fetchImpl?: typeof fetch,
): Promise<ApiResult<unknown>> {
  return requestJson(
    `/_panel/api/v1/profiles/${encodeURIComponent(profileId)}/activate`,
    { method: "POST" },
    fetchImpl,
  );
}
export const activateApiEntry = activateProfile;

export async function createApiPoolAgentEntry(
  agent: string,
  poolId: string,
  fetchImpl?: typeof fetch,
): Promise<ApiResult<unknown> & { profileId: string }> {
  const res = await requestJson(
    "/_panel/api/v1/api-pool/agent-entries",
    { method: "POST", body: JSON.stringify({ agent, poolId }) },
    fetchImpl,
  );
  return { ...res, profileId: profileIdFromCreateBody(res.body) };
}
export const postApiPoolAgentEntry = createApiPoolAgentEntry;

export async function fetchProfileRuntimeSettings(
  profileId: string,
  fetchImpl?: typeof fetch,
): Promise<ApiResult<unknown> & ParsedRuntimeSettings> {
  const res = await requestJson(
    `/_panel/api/v1/profiles/${encodeURIComponent(profileId)}/runtime-settings`,
    undefined,
    fetchImpl,
  );
  const parsed = res.ok
    ? parseRuntimeSettingsBody(res.body)
    : { runtimeSettings: {}, capabilities: {}, availableModels: [] };
  return { ...res, ...parsed };
}
export const getProfileRuntimeSettings = fetchProfileRuntimeSettings;

export async function updateProfileRuntimeSettings(
  profileId: string,
  settings: ProfileRuntimeSettingsValue,
  fetchImpl?: typeof fetch,
): Promise<ApiResult<unknown>> {
  return requestJson(
    `/_panel/api/v1/profiles/${encodeURIComponent(profileId)}/runtime-settings`,
    { method: "PUT", body: JSON.stringify(settings) },
    fetchImpl,
  );
}

export async function fetchGlobalRuntimeSettings(
  agent: string,
  fetchImpl?: typeof fetch,
): Promise<ApiResult<unknown> & ParsedRuntimeSettings> {
  const res = await requestJson(
    `/_panel/api/v1/agents/${encodeURIComponent(agent)}/global-runtime-settings`,
    undefined,
    fetchImpl,
  );
  const parsed = res.ok
    ? parseRuntimeSettingsBody(res.body)
    : { runtimeSettings: {}, capabilities: {}, availableModels: [] };
  return { ...res, ...parsed };
}
export const getGlobalRuntimeSettings = fetchGlobalRuntimeSettings;

export interface ApiEnvironmentSession {
  name: string;
  terminalId: string;
  profileId: string;
  profileName: string;
}

export interface ApiEnvironment {
  agent: string;
  mountedProfileId: string | null;
  mountedName: string | null;
  sessions: ApiEnvironmentSession[];
}

export function emptyApiEnvironment(agent: string): ApiEnvironment {
  return { agent, mountedProfileId: null, mountedName: null, sessions: [] };
}

export function parseApiEnvironment(body: unknown, agent: string): ApiEnvironment {
  const fallback = emptyApiEnvironment(agent);
  if (!isRecord(body)) return fallback;
  const mountedProfileId = stringField(body, ["mountedProfileId", "mounted_profile_id"]);
  const mountedName = stringField(body, ["mountedName", "mounted_name"]);
  const sessions: ApiEnvironmentSession[] = [];
  if (Array.isArray(body.sessions)) {
    for (const item of body.sessions) {
      if (!isRecord(item)) continue;
      sessions.push({
        name: stringField(item, ["name"]),
        terminalId: stringField(item, ["terminalId", "terminal_id"]),
        profileId: stringField(item, ["profileId", "profile_id"]),
        profileName: stringField(item, ["profileName", "profile_name"]),
      });
    }
  }
  return {
    agent: stringField(body, ["agent"]) || agent,
    mountedProfileId: mountedProfileId !== "" ? mountedProfileId : null,
    mountedName: mountedName !== "" ? mountedName : null,
    sessions,
  };
}

export async function fetchApiEnvironment(
  agent: string,
  fetchImpl?: typeof fetch,
): Promise<ApiResult<unknown> & { environment: ApiEnvironment }> {
  const res = await requestJson(
    `/_panel/api/v1/agents/${encodeURIComponent(agent)}/api-environment`,
    undefined,
    fetchImpl,
  );
  // 404 等失败一律降级为空挂载，不阻塞其余卡片渲染。
  const environment = res.ok ? parseApiEnvironment(res.body, agent) : emptyApiEnvironment(agent);
  return { ...res, environment };
}
export const getApiEnvironment = fetchApiEnvironment;

export async function mountApiEnvironment(
  agent: string,
  profileId: string,
  fetchImpl?: typeof fetch,
): Promise<ApiResult<unknown>> {
  return requestJson(
    `/_panel/api/v1/agents/${encodeURIComponent(agent)}/api-environment/mount`,
    { method: "POST", body: JSON.stringify({ profileId }) },
    fetchImpl,
  );
}
export const postApiEnvironmentMount = mountApiEnvironment;

/** pi 内置白名单供应商（第三方账号登录下拉，9 家）。 */
export const PI_OAUTH_PROVIDERS: string[] = [
  "anthropic",
  "openai-codex",
  "google-gemini-cli",
  "google-antigravity",
  "github-copilot",
  "xai",
  "kimi",
  "openrouter",
  "deepseek",
];

export async function startPiLoginTerminal(
  provider: string,
  options?: { confirmReplace?: boolean },
  fetchImpl?: typeof fetch,
): Promise<ApiResult<unknown> & { paneId: string; provider: string; authType: string; reused: boolean }> {
  const payload: Record<string, unknown> = { provider };
  if (options?.confirmReplace === true) payload.confirmReplace = true;
  const res = await requestJson(
    "/_panel/api/v1/agents/pi/login-terminal",
    { method: "POST", body: JSON.stringify(payload) },
    fetchImpl,
  );
  const body = isRecord(res.body) ? res.body : {};
  return {
    ...res,
    paneId: paneIdFromLoginBody(res.body),
    provider: stringField(body, ["provider"]) || provider,
    authType: stringField(body, ["authType", "auth_type"]),
    reused: body["reused"] === true,
  };
}
export const postPiLoginTerminal = startPiLoginTerminal;

export async function fetchPiAuthCheck(
  provider: string,
  fetchImpl?: typeof fetch,
): Promise<ApiResult<unknown> & { authStatus: string; authType: string }> {
  const res = await requestJson(
    `/_panel/api/v1/agents/pi/auth-check?provider=${encodeURIComponent(provider)}`,
    undefined,
    fetchImpl,
  );
  const body = isRecord(res.body) ? res.body : {};
  return {
    ...res,
    authStatus: stringField(body, ["status"]),
    authType: stringField(body, ["authType", "auth_type"]),
  };
}
export const getPiAuthCheck = fetchPiAuthCheck;

export interface PiAuthPollOptions {
  fetchImpl?: typeof fetch;
  intervalMs?: number;
  timeoutMs?: number;
  isCancelled?: () => boolean;
}

export interface PiAuthPollResult {
  completed: boolean;
  status: string;
  authType: string;
}

/**
 * 轮询 pi auth-check：完成判据必须为 `status === "ready" && authType === "oauth"`
 * （已有 API key 时 ready 一开始就成立，绝不能仅凭 ready 判定完成）。
 */
export async function pollPiAuthCheck(
  provider: string,
  options?: PiAuthPollOptions,
): Promise<PiAuthPollResult> {
  const intervalMs = options?.intervalMs ?? 3000;
  const timeoutMs = options?.timeoutMs ?? 15 * 60 * 1000;
  const startedAt = Date.now();
  let last: PiAuthPollResult = { completed: false, status: "", authType: "" };
  for (;;) {
    if (options?.isCancelled?.()) return { ...last, completed: false };
    const res = await fetchPiAuthCheck(provider, options?.fetchImpl);
    last = { completed: false, status: res.authStatus, authType: res.authType };
    if (res.authStatus === "ready" && res.authType === "oauth") {
      return { completed: true, status: res.authStatus, authType: res.authType };
    }
    if (options?.isCancelled?.()) return last;
    if (Date.now() - startedAt >= timeoutMs) return last;
    await new Promise((resolve) => setTimeout(resolve, intervalMs));
  }
}

/** Stage 165 C1: 泛化 TUI 登录终端启动端点（兼容 opencode/gemini/copilot/zcode/devin/muse/kimi/grok）。 */
export async function startAgentLoginTerminal(
  agent: string,
  profileId?: string,
  fetchImpl?: typeof fetch,
): Promise<ApiResult<unknown> & { paneId: string; reused: boolean }> {
  const init: RequestInit = profileId
    ? {
        method: "POST",
        headers: { "Content-Type": "application/json" },
        body: JSON.stringify({ profileId }),
      }
    : { method: "POST" };
  const res = await requestJson(
    `/_panel/api/v1/agents/${encodeURIComponent(agent)}/login-terminal`,
    init,
    fetchImpl,
  );
  const body = isRecord(res.body) ? res.body : {};
  return {
    ...res,
    paneId: paneIdFromLoginBody(res.body),
    reused: body["reused"] === true,
  };
}

export interface EnvSummaryModel {
  id: string;
  label?: string;
  efforts?: string[];
}

export interface EnvSummaryProvider {
  kind: "auth" | "api" | string;
  displayLabel: string;
  rawProvider: string;
  matchedApiPoolId: string | null;
  matchedApiPoolName: string | null;
}

export interface EnvSummaryItem {
  profileId: string;
  envDir: string;
  isNative: boolean;
  configured: boolean;
  sourceKind: "auth" | "panel_api" | "readonly_api" | "mixed" | "unconfigured" | string;
  modelCount: number;
  models: EnvSummaryModel[];
  providers: EnvSummaryProvider[];
  scannedAt: string;
}

export interface AgentEnvSummary {
  agent: string;
  envs: EnvSummaryItem[];
}

export function emptyAgentEnvSummary(agent: string): AgentEnvSummary {
  return { agent, envs: [] };
}

/**
 * Leader D-103 供应商展示口径：
 * - matchedApiPoolId 非空 -> 显示 displayLabel（即 matchedApiPoolName）
 * - kind === "api" 且未命中池 -> rawProvider + i18n 后缀（「（TUI 自配）」 / " (TUI custom)"）
 * - kind === "auth" -> displayLabel（rawProvider）
 */
export function formatEnvProviderLabel(
  provider: EnvSummaryProvider,
  tuiCustomSuffix: string,
): string {
  const poolId = typeof provider.matchedApiPoolId === "string" ? provider.matchedApiPoolId.trim() : "";
  if (poolId !== "") {
    return (provider.displayLabel || provider.matchedApiPoolName || provider.rawProvider || "").trim();
  }
  const base = (provider.rawProvider || provider.displayLabel || "").trim();
  if (provider.kind === "api") {
    return base !== "" ? `${base}${tuiCustomSuffix}` : "";
  }
  return (provider.displayLabel || provider.rawProvider || "").trim();
}

export function parseAgentEnvSummary(
  body: unknown,
  fallbackAgent: string,
): { summary: AgentEnvSummary; hasEnvs: boolean } {
  if (!isRecord(body) || !Array.isArray(body.envs)) {
    return { summary: emptyAgentEnvSummary(fallbackAgent), hasEnvs: false };
  }
  const agent = stringField(body, ["agent"]) || fallbackAgent;
  const envs: EnvSummaryItem[] = [];
  for (const rawItem of body.envs) {
    if (!isRecord(rawItem)) continue;
    const profileId = stringField(rawItem, ["profileId", "profile_id"]);
    if (profileId === "") continue;
    const envDir = stringField(rawItem, ["envDir", "env_dir"]);
    const isNative = boolField(rawItem, ["isNative", "is_native"]) ?? profileId.startsWith("builtin-host-");
    const configured = boolField(rawItem, ["configured"]) ?? false;
    const sourceKind = stringField(rawItem, ["sourceKind", "source_kind"]) || (configured ? "auth" : "unconfigured");
    const models: EnvSummaryModel[] = [];
    if (Array.isArray(rawItem.models)) {
      for (const m of rawItem.models) {
        if (typeof m === "string" && m.trim() !== "") {
          models.push({ id: m.trim() });
        } else if (isRecord(m)) {
          const id = stringField(m, ["id", "name"]);
          if (id === "") continue;
          const label = stringField(m, ["label"]) || undefined;
          const efforts = Array.isArray(m.efforts)
            ? m.efforts.filter((e): e is string => typeof e === "string" && e.trim() !== "")
            : undefined;
          models.push({ id, ...(label ? { label } : {}), ...(efforts ? { efforts } : {}) });
        }
      }
    }
    const rawCount = rawItem.modelCount ?? rawItem.model_count;
    const modelCount =
      typeof rawCount === "number" && Number.isFinite(rawCount) && rawCount >= 0
        ? Math.trunc(rawCount)
        : models.length;
    const providers: EnvSummaryProvider[] = [];
    if (Array.isArray(rawItem.providers)) {
      for (const pr of rawItem.providers) {
        if (!isRecord(pr)) continue;
        const kind = stringField(pr, ["kind"]) || "auth";
        const rawProvider = stringField(pr, ["rawProvider", "raw_provider", "providerLabel", "provider_label"]);
        const matchedApiPoolIdRaw = stringField(pr, ["matchedApiPoolId", "matched_api_pool_id"]);
        const matchedApiPoolNameRaw = stringField(pr, ["matchedApiPoolName", "matched_api_pool_name"]);
        const displayLabel =
          stringField(pr, ["displayLabel", "display_label"]) ||
          (matchedApiPoolIdRaw !== "" ? matchedApiPoolNameRaw : "") ||
          rawProvider;
        providers.push({
          kind,
          displayLabel,
          rawProvider: rawProvider || displayLabel,
          matchedApiPoolId: matchedApiPoolIdRaw !== "" ? matchedApiPoolIdRaw : null,
          matchedApiPoolName: matchedApiPoolNameRaw !== "" ? matchedApiPoolNameRaw : null,
        });
      }
    }
    const scannedAt = stringField(rawItem, ["scannedAt", "scanned_at"]);
    envs.push({
      profileId,
      envDir,
      isNative,
      configured,
      sourceKind,
      modelCount,
      models,
      providers,
      scannedAt,
    });
  }
  return { summary: { agent, envs }, hasEnvs: true };
}

/** Stage 166 D-105: 读取指定 Agent 各环境目录的模型与供应商摘要（只读 env_models / env_providers）。 */
export async function fetchAgentEnvSummary(
  agent: string,
  fetchImpl?: typeof fetch,
): Promise<ApiResult<unknown> & { summary: AgentEnvSummary; hasEnvs: boolean }> {
  const res = await requestJson(
    `/_panel/api/v1/agents/${encodeURIComponent(agent)}/env-summary`,
    undefined,
    fetchImpl,
  );
  const parsed = res.ok
    ? parseAgentEnvSummary(res.body, agent)
    : { summary: emptyAgentEnvSummary(agent), hasEnvs: false };
  return { ...res, ...parsed };
}

/** Stage 165 C3 / Stage 166 D-105: 手动触发只读刷新指定引擎（或指定 profileId）环境，返回与 env-summary 同构结果。 */
export async function refreshAgentEnv(
  agent: string,
  profileId?: string,
  fetchImpl?: typeof fetch,
): Promise<ApiResult<unknown> & { summary: AgentEnvSummary; hasEnvs: boolean }> {
  const init: RequestInit = profileId
    ? {
        method: "POST",
        headers: { "Content-Type": "application/json" },
        body: JSON.stringify({ profileId }),
      }
    : { method: "POST" };
  const res = await requestJson(
    `/_panel/api/v1/agents/${encodeURIComponent(agent)}/refresh-env`,
    init,
    fetchImpl,
  );
  const parsed = res.ok
    ? parseAgentEnvSummary(res.body, agent)
    : { summary: emptyAgentEnvSummary(agent), hasEnvs: false };
  return { ...res, ...parsed };
}

export async function startOpencodeLoginTerminal(
  fetchImpl?: typeof fetch,
): Promise<ApiResult<unknown> & { paneId: string; reused: boolean }> {
  return startAgentLoginTerminal("opencode", undefined, fetchImpl);
}
export const postOpencodeLoginTerminal = startOpencodeLoginTerminal;
