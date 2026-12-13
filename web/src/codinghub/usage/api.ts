/**
 * 阶段 135 S4b + 阶段 137 S7：用量体系后端客户端。
 *
 * 数据源（全部走我们自己的 agent-panel，不再用 ovis-server 用量接口）：
 * - GET  /_panel/api/v1/profiles、GET /_panel/api/v1/api-pool、GET /_panel/api/v1/instances
 *   列表读取零外部请求：额度为空绝不逐条补查 /quota（S7 删除旧补查逻辑）。
 * - POST /_panel/api/v1/profiles/{id}/quota、POST /_panel/api/v1/api-pool/{id}/quota（单项刷新）
 * - POST /_panel/api/v1/usage/refresh { maxAgeSeconds } → { running, total, done }（契约 5，202）
 * - GET  /_panel/api/v1/usage/refresh → { running, total, done }（只查进度不触发）
 * - GET  /_panel/api/v1/system/engines（判断 agent 是否已安装；失败优雅降级为空）
 */
import {
  extractQuota,
  normalizeApiPoolEntry,
  normalizeInstance,
  normalizeProfile,
  normalizeQuotaSnapshot,
  type NormalizedQuota,
  type UsageApiPoolEntry,
  type UsageDataLike,
  type UsageInstance,
  type UsageProfile,
} from "./model.ts";

export const USAGE_PROFILES_URL = "/_panel/api/v1/profiles";
export const USAGE_INSTANCES_URL = "/_panel/api/v1/instances";
export const USAGE_REFRESH_QUOTAS_URL = "/_panel/api/v1/profiles/refresh-quotas";
export const USAGE_REFRESH_URL = "/_panel/api/v1/usage/refresh";
export const USAGE_API_POOL_URL = "/_panel/api/v1/api-pool";
export const USAGE_ENGINES_URL = "/_panel/api/v1/system/engines";

interface FetchOutcome {
  ok: boolean;
  status: number;
  data: unknown;
}

async function fetchJson(url: string, init: RequestInit | undefined, fetchImpl: typeof fetch): Promise<FetchOutcome> {
  try {
    const res = await fetchImpl(url, { credentials: "same-origin", ...init });
    const status = typeof res.status === "number" ? res.status : res.ok ? 200 : 0;
    const ok = typeof res.ok === "boolean" ? res.ok : status >= 200 && status < 300;
    let data: unknown = null;
    if (typeof res.json === "function") {
      try {
        data = await res.json();
      } catch {
        data = null;
      }
    }
    return { ok, status, data };
  } catch {
    return { ok: false, status: 0, data: null };
  }
}

function listFromPayload(data: unknown, keys: readonly string[]): unknown[] {
  if (Array.isArray(data)) return data;
  if (typeof data === "object" && data !== null) {
    const rec = data as Record<string, unknown>;
    for (const k of keys) {
      if (Array.isArray(rec[k])) return rec[k] as unknown[];
    }
    if (Array.isArray(rec["data"])) return rec["data"] as unknown[];
  }
  return [];
}

function isRecordValue(v: unknown): v is Record<string, unknown> {
  return typeof v === "object" && v !== null && !Array.isArray(v);
}

/** 列表读取结果：失败必须可区分（ok:false），调用方据此保留上一份整表数据，绝不把失败当空表。 */
export interface FetchListResult<T> {
  ok: boolean;
  items: T[];
  error?: string;
  status?: number;
  /** 仅 api-pool 404：池子不存在，降级为空数组且 ok:true。 */
  notFound?: boolean;
}

function listError(path: string, status: number): string {
  return status > 0 ? `${path} request failed (${status})` : `${path} request failed (network)`;
}

/** 读取列表：只读列表接口本身，零额度补查（S7）。 */
export async function fetchProfiles(fetchImpl: typeof fetch = fetch): Promise<FetchListResult<UsageProfile>> {
  const res = await fetchJson(USAGE_PROFILES_URL, { method: "GET" }, fetchImpl);
  if (!res.ok) return { ok: false, items: [], error: listError("profiles", res.status), status: res.status };
  return { ok: true, items: listFromPayload(res.data, ["profiles", "items", "entries"]).map((raw) => normalizeProfile(raw)), status: res.status };
}

/** API 池条目经 normalizeApiPoolEntry 读取 vendorId（缺失回落 provider），图标/名称/分组认 vendorId。 */
export async function fetchApiPool(fetchImpl: typeof fetch = fetch): Promise<FetchListResult<UsageApiPoolEntry>> {
  const res = await fetchJson(USAGE_API_POOL_URL, { method: "GET" }, fetchImpl);
  if (res.status === 404) return { ok: true, notFound: true, items: [], status: res.status };
  if (!res.ok) return { ok: false, items: [], error: listError("api-pool", res.status), status: res.status };
  return {
    ok: true,
    items: listFromPayload(res.data, ["apiPool", "entries", "items", "pools", "profiles"])
      .map((raw) => normalizeApiPoolEntry(raw))
      .filter((e) => e.id !== ""),
    status: res.status,
  };
}

export async function fetchInstances(fetchImpl: typeof fetch = fetch): Promise<FetchListResult<UsageInstance>> {
  const res = await fetchJson(USAGE_INSTANCES_URL, { method: "GET" }, fetchImpl);
  if (!res.ok) return { ok: false, items: [], error: listError("instances", res.status), status: res.status };
  return { ok: true, items: listFromPayload(res.data, ["instances", "items", "entries"]).map((raw) => normalizeInstance(raw)), status: res.status };
}

/* ------------------------------------------------------------- single refresh */

export interface SingleQuotaRefreshResult {
  ok: boolean;
  quota: NormalizedQuota | null;
  error?: string;
}

/** 单项刷新（鉴权）：POST /profiles/{id}/quota；返回解包额度（失败为 null，不抛错）。 */
export async function refreshProfileQuota(id: string, fetchImpl: typeof fetch = fetch): Promise<SingleQuotaRefreshResult> {
  const res = await fetchJson(`${USAGE_PROFILES_URL}/${encodeURIComponent(id)}/quota`, { method: "POST" }, fetchImpl);
  if (!res.ok) return { ok: false, quota: null, error: listError(`profiles/${id}/quota`, res.status) };
  return { ok: true, quota: extractQuota(res.data) ?? normalizeQuotaSnapshot(res.data) };
}

/** 单项刷新（API 池）：POST /api-pool/{id}/quota。 */
export async function refreshApiPoolQuota(id: string, fetchImpl: typeof fetch = fetch): Promise<SingleQuotaRefreshResult> {
  const res = await fetchJson(`${USAGE_API_POOL_URL}/${encodeURIComponent(id)}/quota`, { method: "POST" }, fetchImpl);
  if (!res.ok) return { ok: false, quota: null, error: listError(`api-pool/${id}/quota`, res.status) };
  return { ok: true, quota: extractQuota(res.data) ?? normalizeQuotaSnapshot(res.data) };
}

/** 兼容旧名：单档案额度原始响应，现在就是单项 POST 刷新。 */
export async function fetchProfileQuotaRaw(id: string, fetchImpl: typeof fetch = fetch): Promise<unknown> {
  const res = await fetchJson(`${USAGE_PROFILES_URL}/${encodeURIComponent(id)}/quota`, { method: "POST" }, fetchImpl);
  return res.ok ? res.data : null;
}

/** 兼容旧名：单池条目额度原始响应，现在走单项 POST 刷新。 */
export async function fetchApiPoolQuotaRaw(id: string, fetchImpl: typeof fetch = fetch): Promise<unknown> {
  const res = await fetchJson(`${USAGE_API_POOL_URL}/${encodeURIComponent(id)}/quota`, { method: "POST" }, fetchImpl);
  return res.ok ? res.data : null;
}

/* -------------------------------------------------------------- contract 5 */

export interface UsageRefreshStatus {
  running: boolean;
  total: number;
  done: number;
}

export const IDLE_USAGE_REFRESH_STATUS: UsageRefreshStatus = { running: false, total: 0, done: 0 };

function parseRefreshStatus(data: unknown): UsageRefreshStatus {
  if (!isRecordValue(data)) return { ...IDLE_USAGE_REFRESH_STATUS };
  const num = (v: unknown): number => (typeof v === "number" && Number.isFinite(v) ? v : 0);
  return {
    running: data["running"] === true,
    total: num(data["total"]),
    done: num(data["done"]),
  };
}

export interface UsageRefreshTriggerResult extends UsageRefreshStatus {
  ok: boolean;
  error?: string;
}

/** 触发刷新（契约 5）：POST /usage/refresh { maxAgeSeconds }，返回运行状态（202）；失败带 ok:false + error，绝不假装成功。 */
export async function triggerUsageRefresh(maxAgeSeconds = 0, fetchImpl: typeof fetch = fetch): Promise<UsageRefreshTriggerResult> {
  const res = await fetchJson(
    USAGE_REFRESH_URL,
    {
      method: "POST",
      headers: { "Content-Type": "application/json" },
      body: JSON.stringify({ maxAgeSeconds }),
    },
    fetchImpl,
  );
  if (!res.ok) return { ...IDLE_USAGE_REFRESH_STATUS, ok: false, error: listError("usage/refresh", res.status) };
  return { ...parseRefreshStatus(res.data), ok: true };
}

/** 查刷新进度（契约 5）：GET /usage/refresh，不触发查询。 */
export async function getUsageRefreshStatus(fetchImpl: typeof fetch = fetch): Promise<UsageRefreshStatus> {
  const res = await fetchJson(USAGE_REFRESH_URL, { method: "GET" }, fetchImpl);
  return res.ok ? parseRefreshStatus(res.data) : { ...IDLE_USAGE_REFRESH_STATUS };
}

/** 旧立即刷新入口（保留兼容；S7 起界面走契约 5 的 triggerUsageRefresh）。 */
export async function refreshQuotas(fetchImpl: typeof fetch = fetch): Promise<boolean> {
  const res = await fetchJson(
    USAGE_REFRESH_QUOTAS_URL,
    { method: "POST", headers: { "Content-Type": "application/json" }, body: "{}" },
    fetchImpl,
  );
  return res.ok;
}

/* ------------------------------------------------------------------ engines */

export interface EngineInstalledInfo {
  installed?: boolean;
}

function installedOf(rec: Record<string, unknown>): boolean | undefined {
  for (const k of ["installed", "available", "cliInstalled", "present", "exists"]) {
    if (typeof rec[k] === "boolean") return rec[k] as boolean;
  }
  return undefined;
}

/**
 * GET /system/engines → agent id → { installed }。形状兼容数组 / 记录 / { engines }；
 * agy 与 antigravity 互为别名各存一份。任何失败返回 {}（调用方按未知=已安装处理）。
 */
export async function fetchEngines(fetchImpl: typeof fetch = fetch): Promise<Record<string, EngineInstalledInfo>> {
  const res = await fetchJson(USAGE_ENGINES_URL, { method: "GET" }, fetchImpl);
  if (!res.ok) return {};
  const out: Record<string, EngineInstalledInfo> = {};
  const add = (idRaw: string, meta: Record<string, unknown>) => {
    const id = idRaw.trim().toLowerCase();
    if (id === "") return;
    const installed = installedOf(meta);
    const info: EngineInstalledInfo = installed !== undefined ? { installed } : {};
    out[id] = info;
    if (id === "agy") out["antigravity"] = info;
    if (id === "antigravity") out["agy"] = info;
  };
  const takeId = (rec: Record<string, unknown>): string => {
    for (const k of ["id", "agent", "engine", "name"]) {
      const v = rec[k];
      if (typeof v === "string" && v.trim() !== "") return v;
    }
    return "";
  };
  const ingest = (payload: unknown): void => {
    if (Array.isArray(payload)) {
      for (const item of payload) {
        if (isRecordValue(item)) add(takeId(item), item);
      }
      return;
    }
    if (!isRecordValue(payload)) return;
    const engines = payload["engines"];
    if (engines !== undefined) {
      ingest(engines);
      return;
    }
    for (const [id, meta] of Object.entries(payload)) {
      if (isRecordValue(meta)) add(id, meta);
    }
  };
  ingest(res.data);
  return out;
}

/* ---------------------------------------------------------------------- all */

export interface CodingHubUsageData extends UsageDataLike {
  fetchedAt: number;
  /** 任一列表请求失败为 false（调用方保留上一份整表）；api-pool 404 降级不算失败。 */
  ok?: boolean;
  error?: string;
}

export async function fetchUsageData(fetchImpl: typeof fetch = fetch): Promise<CodingHubUsageData> {
  const [profilesRes, poolRes, instancesRes] = await Promise.all([
    fetchProfiles(fetchImpl),
    fetchApiPool(fetchImpl),
    fetchInstances(fetchImpl),
  ]);
  const failed = [profilesRes, poolRes, instancesRes].find((r) => !r.ok);
  return {
    profiles: profilesRes.items,
    apiPool: poolRes.items,
    instances: instancesRes.items,
    fetchedAt: Date.now(),
    ok: failed === undefined,
    ...(failed?.error ? { error: failed.error } : {}),
  };
}
