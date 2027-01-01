/**
 * 阶段 135 S4b + 阶段 137 S7：共享用量数据 hook（左侧栏 / 设置总表 / 输入框旁三处共用同一 store）。
 *
 * - 60 秒自动刷新：每 tick 先 POST /usage/refresh { maxAgeSeconds: 600 }（契约 5，
 *   只刷新陈旧额度），再读取列表；页面隐藏（visibilityState === "hidden"）时整 tick 跳过；
 *   visibilitychange 回到可见时立即补一次。
 * - 「全部刷新」：POST /usage/refresh { maxAgeSeconds: 0 }，running 时短间隔轮询
 *   GET /usage/refresh 更新进度（done/total），完成后刷新列表。
 * - 单项刷新：走单项 quota POST（鉴权/API 各一），用 refreshingIds 只维护本条；
 *   整体刷新中或同一条已在刷新时防重。窗口旧值保留由后端契约 5 负责，前端不做合并层；
 *   列表请求本身失败时保留上一份整表数据。
 * - 手动刷新失败写入 manualError（页面 role="alert" 提示）；自动 tick 失败只写 error、静默。
 * - 手动刷新完成后的列表读取传 force：已有在途读取时等其结束再发一次新请求。
 * - 同一 fetchImpl 的全部订阅者共享一份拉取结果与一个定时器。
 */
import { useCallback, useSyncExternalStore } from "react";

import { DEFAULT_SETTINGS, useSettings, type Settings } from "../../lib/settings.ts";
import {
  fetchUsageData,
  getUsageRefreshStatus,
  refreshApiPoolQuota,
  refreshProfileQuota,
  triggerUsageRefresh,
  type CodingHubUsageData,
  type UsageRefreshStatus,
} from "./api.ts";
import { fetchVendorPresets } from "../settings/apipool/api.ts";

export const USAGE_POLL_MS = 60_000;
/** 全部刷新时轮询进度的短间隔（毫秒）。 */
export const USAGE_REFRESH_STATUS_POLL_MS = 1_000;
/** 自动刷新只刷新陈旧超过该秒数的额度（契约 5 maxAgeSeconds）。 */
export const USAGE_AUTO_MAX_AGE_SECONDS = 600;

export interface UsageRefreshTarget {
  kind: "auth" | "api";
  id: string;
}

export function usageRefreshTargetKey(target: UsageRefreshTarget): string {
  return `${target.kind}:${target.id}`;
}

export interface UseCodingHubUsageOptions {
  enabled?: boolean;
  fetchImpl?: typeof fetch;
  pollMs?: number;
  /** 全部刷新轮询进度间隔（毫秒，测试可调小）。 */
  refreshStatusPollMs?: number;
}

export interface UseCodingHubUsageResult {
  data: CodingHubUsageData | null;
  profiles: CodingHubUsageData["profiles"];
  apiPool: CodingHubUsageData["apiPool"];
  instances: CodingHubUsageData["instances"];
  loading: boolean;
  /** 整体（全部）刷新进行中。 */
  refreshing: boolean;
  /** 正在单项刷新的条目 key（auth:<id> / api:<id>）。 */
  refreshingIds: readonly string[];
  /** 整体刷新进度 { running, total, done }；无整体刷新时 null。 */
  refreshProgress: UsageRefreshStatus | null;
  error: string | null;
  /** 手动刷新失败提示（自动刷新失败不写入；组件以 role="alert" 显示此字段）。 */
  manualError: string | null;
  /** 全部刷新（契约 5，maxAgeSeconds: 0 + 进度轮询 + 刷列表）。 */
  refreshAll: () => Promise<void>;
  /** 单项刷新一条（只发该条 quota 请求；整体刷新中或同条刷新中防重）。 */
  refreshItem: (target: UsageRefreshTarget) => Promise<void>;
  /** 单项刷新多条（底层账户去重、只刷一次列表；如首页「刷新这三条」）。 */
  refreshItems: (targets: readonly UsageRefreshTarget[]) => Promise<void>;
  /** 兼容旧名：等同 refreshAll。 */
  refresh: () => void;
  /** 供应商 id → 显示名（vendor-presets 拉取；用户供应商 user-* 据此识别名称，拉取失败为空）。 */
  vendorLabels: Readonly<Record<string, string>>;
}

interface Snapshot {
  data: CodingHubUsageData | null;
  loading: boolean;
  refreshing: boolean;
  error: string | null;
  manualError: string | null;
  refreshingIds: readonly string[];
  refreshProgress: UsageRefreshStatus | null;
  vendorLabels: Record<string, string>;
}

interface Store {
  fetchImpl: typeof fetch;
  pollMs: number;
  refreshStatusPollMs: number;
  snapshot: Snapshot;
  listeners: Set<() => void>;
  timer: ReturnType<typeof setInterval> | null;
  onVisibility: (() => void) | null;
  generation: number;
  loadInFlight: Promise<ListReloadResult> | null;
  overallRefreshing: boolean;
  refreshingTargets: Set<string>;
  vendorLabelsPromise: Promise<void> | null;
}

const EMPTY_IDS: readonly string[] = [];
const EMPTY_LABELS: Record<string, string> = {};
const EMPTY_SNAPSHOT: Snapshot = { data: null, loading: false, refreshing: false, error: null, manualError: null, refreshingIds: EMPTY_IDS, refreshProgress: null, vendorLabels: EMPTY_LABELS };
const stores = new Map<typeof fetch, Store>();

function getStore(fetchImpl: typeof fetch, pollMs: number, refreshStatusPollMs: number): Store {
  let store = stores.get(fetchImpl);
  if (!store) {
    store = {
      fetchImpl,
      pollMs,
      refreshStatusPollMs,
      snapshot: EMPTY_SNAPSHOT,
      listeners: new Set(),
      timer: null,
      onVisibility: null,
      generation: 0,
      loadInFlight: null,
      overallRefreshing: false,
      refreshingTargets: new Set(),
      vendorLabelsPromise: null,
    };
    stores.set(fetchImpl, store);
  }
  return store;
}

function sameProgress(a: UsageRefreshStatus | null, b: UsageRefreshStatus | null): boolean {
  if (a === b) return true;
  if (!a || !b) return false;
  return a.running === b.running && a.total === b.total && a.done === b.done;
}

function setSnapshot(store: Store, next: Snapshot): void {
  const prev = store.snapshot;
  const sameIds = prev.refreshingIds.length === next.refreshingIds.length && prev.refreshingIds.every((v, i) => v === next.refreshingIds[i]);
  if (prev.data === next.data && prev.loading === next.loading && prev.refreshing === next.refreshing && prev.error === next.error && prev.manualError === next.manualError && sameIds && sameProgress(prev.refreshProgress, next.refreshProgress) && prev.vendorLabels === next.vendorLabels) return;
  store.snapshot = next;
  for (const listener of [...store.listeners]) listener();
}

function patchSnapshot(store: Store, patch: Partial<Snapshot>): void {
  setSnapshot(store, { ...store.snapshot, ...patch });
}

function pageHidden(): boolean {
  return typeof document !== "undefined" && document.visibilityState === "hidden";
}

function delay(ms: number): Promise<void> {
  return new Promise((resolve) => setTimeout(resolve, ms));
}

export interface ListReloadResult {
  ok: boolean;
  error?: string;
}

interface ReloadListOptions {
  /** 有在途读取时不复用：等在途结束后再发一次新请求（手动刷新完成后必须如此）。 */
  force?: boolean;
  /** 手动刷新后的读取：失败同时写入 manualError 供页面提示；自动读取失败只写 error（静默）。 */
  manual?: boolean;
}

/**
 * 读取列表（零外部请求）。成功直接以本次返回为准（无前端合并层，后端契约负责旧窗口保留）；
 * 列表请求失败（网络断/非 2xx）保留上一份成功整表，只更新 error。
 */
function reloadList(store: Store, opts: ReloadListOptions = {}): Promise<ListReloadResult> {
  if (store.loadInFlight) {
    if (!opts.force) return store.loadInFlight;
    const inFlight = store.loadInFlight;
    return inFlight.then(() => reloadList(store, opts));
  }
  const generation = ++store.generation;
  let run!: Promise<ListReloadResult>;
  run = (async (): Promise<ListReloadResult> => {
    patchSnapshot(store, { loading: store.snapshot.data === null, error: null, ...(opts.manual ? { manualError: null } : {}) });
    try {
      const fetched = await fetchUsageData(store.fetchImpl);
      if (generation !== store.generation) return { ok: false, error: "superseded" };
      if (!fetched.ok) {
        const message = fetched.error ?? "usage list request failed";
        patchSnapshot(store, { loading: false, error: message, ...(opts.manual ? { manualError: message } : {}) });
        return { ok: false, error: message };
      }
      setSnapshot(store, { ...store.snapshot, data: fetched, loading: false, error: null });
      return { ok: true };
    } catch (err) {
      if (generation !== store.generation) return { ok: false, error: "superseded" };
      const message = err instanceof Error ? err.message : String(err);
      patchSnapshot(store, { loading: false, error: message, ...(opts.manual ? { manualError: message } : {}) });
      return { ok: false, error: message };
    } finally {
      if (store.loadInFlight === run) store.loadInFlight = null;
    }
  })();
  store.loadInFlight = run;
  return run;
}

/** 自动刷新等待后台轮次结束的最大轮询次数（1s × 35 = 35s）。 */
export const USAGE_AUTO_STATUS_POLL_MAX = 35;

/** 自动 tick：页面隐藏跳过；可见时触发 maxAge 600 的刷新，若后台仍在运行则等其结束后强制重读列表。失败静默（不写 manualError）。 */
async function autoTick(store: Store): Promise<void> {
  if (pageHidden()) return;
  let forceReload = false;
  try {
    const triggered = await triggerUsageRefresh(USAGE_AUTO_MAX_AGE_SECONDS, store.fetchImpl);
    if (triggered.ok && triggered.running && triggered.total > 0) {
      forceReload = true;
      let status: UsageRefreshStatus = triggered;
      let attempts = 0;
      while (status.running && attempts < USAGE_AUTO_STATUS_POLL_MAX) {
        attempts += 1;
        await delay(store.refreshStatusPollMs);
        status = await getUsageRefreshStatus(store.fetchImpl);
      }
    }
  } catch {
    /* 触发或轮询失败不阻塞读列表，也不打扰用户 */
  }
  await reloadList(store, forceReload ? { force: true } : undefined);
}

/** 全部刷新（手动）：POST {0}，running 时轮询 GET 进度；触发/读表失败写入 manualError 供页面提示。 */
async function refreshAll(store: Store): Promise<void> {
  if (store.overallRefreshing) return;
  store.overallRefreshing = true;
  patchSnapshot(store, { refreshing: true, refreshProgress: { running: true, total: 0, done: 0 }, error: null, manualError: null });
  let finalStatus: UsageRefreshStatus = { running: false, total: 0, done: 0 };
  let manualError: string | null = null;
  try {
    const triggered = await triggerUsageRefresh(0, store.fetchImpl);
    if (!triggered.ok) {
      manualError = triggered.error ?? "usage refresh failed";
    } else {
      let status: UsageRefreshStatus = triggered;
      finalStatus = status;
      patchSnapshot(store, { refreshProgress: status });
      let attempts = 0;
      while (status.running && attempts < 300) {
        attempts += 1;
        await delay(store.refreshStatusPollMs);
        status = await getUsageRefreshStatus(store.fetchImpl);
        finalStatus = status;
        patchSnapshot(store, { refreshProgress: status });
      }
    }
  } catch (err) {
    manualError = err instanceof Error ? err.message : String(err);
  } finally {
    store.overallRefreshing = false;
  }
  // 刷新完成后的读取必须在完成后发新请求，绝不复用刷新完成前的在途读取。
  const reloaded = await reloadList(store, { force: true, manual: true });
  if (!reloaded.ok && manualError === null) manualError = reloaded.error ?? "usage list request failed";
  patchSnapshot(store, { refreshing: false, refreshProgress: finalStatus, manualError, ...(manualError ? { error: manualError } : {}) });
}

/** 单项刷新（手动）：仅拼该条 quota POST（去重），完成后强制重读列表；任一失败写入 manualError。 */
async function refreshItems(store: Store, targets: readonly UsageRefreshTarget[]): Promise<void> {
  const fresh: UsageRefreshTarget[] = [];
  const freshKeys: string[] = [];
  for (const target of targets) {
    const key = usageRefreshTargetKey(target);
    if (store.refreshingTargets.has(key) || freshKeys.includes(key)) continue;
    fresh.push(target);
    freshKeys.push(key);
  }
  if (fresh.length === 0 || store.overallRefreshing) return;
  for (const key of freshKeys) store.refreshingTargets.add(key);
  patchSnapshot(store, { refreshingIds: [...store.refreshingTargets], manualError: null });
  let manualError: string | null = null;
  try {
    const results = await Promise.allSettled(
      fresh.map((target) =>
        target.kind === "auth" ? refreshProfileQuota(target.id, store.fetchImpl) : refreshApiPoolQuota(target.id, store.fetchImpl),
      ),
    );
    for (const result of results) {
      if (result.status === "rejected") {
        manualError = result.reason instanceof Error ? result.reason.message : String(result.reason);
        break;
      }
      if (!result.value.ok) {
        manualError = result.value.error ?? "usage refresh failed";
        break;
      }
    }
    const reloaded = await reloadList(store, { force: true, manual: true });
    if (!reloaded.ok && manualError === null) manualError = reloaded.error ?? "usage list request failed";
    if (manualError !== null) patchSnapshot(store, { manualError, error: manualError });
  } finally {
    for (const key of freshKeys) store.refreshingTargets.delete(key);
    patchSnapshot(store, { refreshingIds: store.refreshingTargets.size > 0 ? [...store.refreshingTargets] : EMPTY_IDS });
  }
}

function ensurePolling(store: Store): void {
  if (store.timer !== null) return;
  if (store.vendorLabelsPromise === null) {
    store.vendorLabelsPromise = (async () => {
      try {
        const result = await fetchVendorPresets(store.fetchImpl);
        if (result.ok && result.presets && result.presets.length > 0) {
          const labels: Record<string, string> = {};
          for (const preset of result.presets) labels[preset.id.toLowerCase()] = preset.label;
          patchSnapshot(store, { vendorLabels: labels });
        }
      } catch {
        // 预设表拉取失败时回落条目 provider/vendorLabel，不阻塞用量数据。
      }
    })();
  }
  void reloadList(store);
  store.timer = setInterval(() => { void autoTick(store); }, store.pollMs);
  if (typeof document !== "undefined" && typeof document.addEventListener === "function") {
    const onVisibility = () => {
      if (!pageHidden()) void autoTick(store);
    };
    store.onVisibility = onVisibility;
    document.addEventListener("visibilitychange", onVisibility);
  }
}

function stopPollingIfIdle(store: Store): void {
  if (store.listeners.size > 0) return;
  if (store.timer !== null) {
    clearInterval(store.timer);
    store.timer = null;
  }
  if (store.onVisibility && typeof document !== "undefined" && typeof document.removeEventListener === "function") {
    document.removeEventListener("visibilitychange", store.onVisibility);
    store.onVisibility = null;
  }
}

type SettingsUpdate = (patch: Partial<Settings> | ((current: Settings) => Partial<Settings>)) => void;
const NOOP_UPDATE: SettingsUpdate = () => {};

/**
 * settings 读取：优先正规 `useSettings()`；无 Provider 时回落默认设置而不是抛错整树，
 * 保证纯展示测试/静态渲染下不崩溃（Provider 存在时行为与 useSettings 完全一致）。
 */
export function useOptionalSettings(): {
  settings: Settings;
  update: SettingsUpdate;
} {
  try {
    const ctx = useSettings();
    return { settings: ctx.settings, update: ctx.update };
  } catch {
    return { settings: DEFAULT_SETTINGS, update: NOOP_UPDATE };
  }
}

export function useCodingHubUsage(options: UseCodingHubUsageOptions = {}): UseCodingHubUsageResult {
  const enabled = options.enabled !== false;
  const pollMs = options.pollMs && options.pollMs > 0 ? options.pollMs : USAGE_POLL_MS;
  const refreshStatusPollMs = options.refreshStatusPollMs && options.refreshStatusPollMs > 0 ? options.refreshStatusPollMs : USAGE_REFRESH_STATUS_POLL_MS;
  const fetchImpl = options.fetchImpl ?? (typeof fetch !== "undefined" ? fetch : (async () => { throw new Error("fetch unavailable"); }) as unknown as typeof fetch);
  const store = getStore(fetchImpl, pollMs, refreshStatusPollMs);
  store.pollMs = pollMs;
  store.refreshStatusPollMs = refreshStatusPollMs;

  const subscribe = useCallback(
    (listener: () => void) => {
      if (!enabled) return () => {};
      store.listeners.add(listener);
      ensurePolling(store);
      return () => {
        store.listeners.delete(listener);
        stopPollingIfIdle(store);
      };
    },
    [enabled, store],
  );
  const getSnapshot = useCallback(() => store.snapshot, [store]);
  const snapshot = useSyncExternalStore(subscribe, getSnapshot, getSnapshot);

  const doRefreshAll = useCallback(() => {
    if (!enabled) return Promise.resolve();
    return refreshAll(store);
  }, [enabled, store]);
  const doRefreshItem = useCallback(
    (target: UsageRefreshTarget) => {
      if (!enabled) return Promise.resolve();
      return refreshItems(store, [target]);
    },
    [enabled, store],
  );
  const doRefreshItems = useCallback(
    (targets: readonly UsageRefreshTarget[]) => {
      if (!enabled) return Promise.resolve();
      return refreshItems(store, targets);
    },
    [enabled, store],
  );
  const refresh = useCallback(() => {
    void doRefreshAll();
  }, [doRefreshAll]);

  const data = enabled ? snapshot.data : null;
  return {
    data,
    profiles: data?.profiles ?? EMPTY_PROFILES,
    apiPool: data?.apiPool ?? EMPTY_POOL,
    instances: data?.instances ?? EMPTY_INSTANCES,
    loading: enabled ? snapshot.loading : false,
    refreshing: enabled ? snapshot.refreshing : false,
    refreshingIds: enabled ? snapshot.refreshingIds : EMPTY_IDS,
    refreshProgress: enabled ? snapshot.refreshProgress : null,
    error: enabled ? snapshot.error : null,
    manualError: enabled ? snapshot.manualError : null,
    refreshAll: doRefreshAll,
    refreshItem: doRefreshItem,
    refreshItems: doRefreshItems,
    refresh,
    vendorLabels: enabled ? snapshot.vendorLabels : EMPTY_LABELS,
  };
}

const EMPTY_PROFILES: CodingHubUsageData["profiles"] = [];
const EMPTY_POOL: CodingHubUsageData["apiPool"] = [];
const EMPTY_INSTANCES: CodingHubUsageData["instances"] = [];
