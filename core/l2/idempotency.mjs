// L2 幂等回执库（阶段 105 S1 / T470）。
//
// 仅依赖 Node 内建模块与测试态写护卫；不创建子进程、不终止宿主进程。
//
// 约定：
//   · 存储文件固定为 <projectRoot>/work/runtime/core-idempotency.json；
//   · 请求哈希 = SHA-256(method + 稳定递归 key 排序后的 payload)；
//   · 同进程内以 (projectRoot, method, key) 折叠在途 Promise，同哈希跟随、
//     异哈希立即抛 IDEMPOTENCY_CONFLICT（exitCode 2）；
//   · 只有 shouldCache(value) 为真且返回值可 JSON 序列化时才原子落盘；
//   · 落盘前一律经 assertWritableRoot(projectRoot) 校验，写盘采用 tmp + rename。

import { createHash } from 'node:crypto';
import {
  chmodSync,
  mkdirSync,
  readFileSync,
  renameSync,
  unlinkSync,
  writeFileSync,
} from 'node:fs';
import { dirname, join, resolve } from 'node:path';
import { assertWritableRoot } from '../../scripts/test-guard.mjs';

const STORE_REL_DIR = ['work', 'runtime'];
const STORE_FILE_NAME = 'core-idempotency.json';
const DEFAULT_TTL_MS = 86_400_000;
const DEFAULT_MAX_ENTRIES = 500;
const STORE_VERSION = 1;

/** 同进程在途折叠表：键 = `${projectRoot}\0${method}\0${key}`。 */
const IN_FLIGHT = new Map();
/** 串行化落盘读改写，避免不同幂等键并发完成时互相覆盖。 */
let writeChain = Promise.resolve();

/** 统一业务错误：code 供 L3 normalizeRpcError 识别，exitCode 供 CLI 映射退出码。 */
function codedError(code, message, exitCode = 1) {
  const error = new Error(String(message ?? code ?? '幂等回执错误'));
  error.name = 'IdempotencyError';
  error.code = String(code);
  error.exitCode = Number.isInteger(Number(exitCode)) ? Number(exitCode) : 1;
  return error;
}

function invalidParams(message) {
  return codedError('INVALID_PARAMS', message, 2);
}

function conflictError(message, details = {}) {
  const error = codedError('IDEMPOTENCY_CONFLICT', message, 2);
  if (details.method != null) error.method = details.method;
  if (details.key != null) error.key = details.key;
  if (details.expectedHash != null) error.expectedHash = details.expectedHash;
  if (details.actualHash != null) error.actualHash = details.actualHash;
  return error;
}

/** 项目根规整：非空字符串，统一解析为绝对路径。 */
function normalizeProjectRoot(projectRoot, caller) {
  const raw = typeof projectRoot === 'string' ? projectRoot.trim() : '';
  if (!raw) throw invalidParams(`${caller} 需要非空 projectRoot`);
  return resolve(raw);
}

/** 幂等键规整：null / undefined / 空白字符串一律视为空键。 */
function normalizeKey(key) {
  if (key === null || key === undefined) return null;
  const text = String(key).trim();
  return text === '' ? null : text;
}

function normalizeMethod(method) {
  const text = typeof method === 'string' ? method.trim() : '';
  if (!text) throw invalidParams('withIdempotency 需要非空 method');
  return text;
}

function normalizeTtl(ttlMs) {
  if (ttlMs === null || ttlMs === undefined || ttlMs === '') return DEFAULT_TTL_MS;
  const value = Number(ttlMs);
  return Number.isFinite(value) && value >= 0 ? value : DEFAULT_TTL_MS;
}

function normalizeMaxEntries(maxEntries) {
  if (maxEntries === null || maxEntries === undefined || maxEntries === '') return DEFAULT_MAX_ENTRIES;
  const value = Number(maxEntries);
  return Number.isInteger(value) && value >= 0 ? value : DEFAULT_MAX_ENTRIES;
}

/**
 * 稳定递归序列化：对象键排序、数组保持顺序、特殊值归一。
 * 同一逻辑载荷无论键插入顺序如何都得到同一字符串。
 */
function stableStringify(value, seen = new WeakSet()) {
  if (value === null) return 'null';

  const type = typeof value;
  if (type === 'number') return Number.isFinite(value) ? JSON.stringify(value) : 'null';
  if (type === 'boolean') return value ? 'true' : 'false';
  if (type === 'string') return JSON.stringify(value);
  if (type === 'bigint') return JSON.stringify(`${value}n`);
  if (type === 'undefined' || type === 'function' || type === 'symbol') return 'null';

  if (Array.isArray(value)) {
    if (seen.has(value)) return '"<circular>"';
    seen.add(value);
    const out = `[${value.map((item) => stableStringify(item, seen)).join(',')}]`;
    seen.delete(value);
    return out;
  }

  if (type === 'object') {
    if (seen.has(value)) return '"<circular>"';
    seen.add(value);
    const keys = Object.keys(value)
      .filter((key) => value[key] !== undefined)
      .sort();
    const out = `{${keys.map((key) => `${JSON.stringify(key)}:${stableStringify(value[key], seen)}`).join(',')}}`;
    seen.delete(value);
    return out;
  }

  return JSON.stringify(String(value));
}

/** 稳定递归 key 排序 SHA-256：method 参与哈希，防止不同方法共用同一键时误命中。 */
export function hashRequestPayload(method, payload) {
  const canonical = `${String(method ?? '')}\n${stableStringify(payload)}`;
  return createHash('sha256').update(canonical, 'utf8').digest('hex');
}

function emptyStore() {
  return { version: STORE_VERSION, entries: {} };
}

function normalizeEntry(raw) {
  if (!raw || typeof raw !== 'object' || Array.isArray(raw)) return null;
  const payloadHash = typeof raw.payloadHash === 'string'
    ? raw.payloadHash
    : (typeof raw.hash === 'string' ? raw.hash : null);
  if (!payloadHash) return null;
  const expiresAtRaw = Number(raw.expiresAt);
  if (!Number.isFinite(expiresAtRaw)) return null;
  const createdAtRaw = Number(raw.createdAt);
  return {
    method: typeof raw.method === 'string' ? raw.method : null,
    key: typeof raw.key === 'string' ? raw.key : null,
    payloadHash,
    value: raw.value,
    createdAt: Number.isFinite(createdAtRaw) ? createdAtRaw : 0,
    expiresAt: expiresAtRaw,
  };
}

function normalizeStore(parsed) {
  const store = emptyStore();
  if (!parsed || typeof parsed !== 'object' || Array.isArray(parsed)) return store;
  const source = parsed.entries && typeof parsed.entries === 'object' && !Array.isArray(parsed.entries)
    ? parsed.entries
    : parsed;
  for (const [key, raw] of Object.entries(source)) {
    const entry = normalizeEntry(raw);
    if (entry) store.entries[key] = entry;
  }
  return store;
}

/**
 * 读取幂等存储。文件缺失 / JSON 损坏 / 条目畸形一律安全视为空表，绝不抛错崩进程。
 * 返回 { version, entries }；entries 键为 `${method}\0${key}`。
 */
export function readIdempotencyStore(projectRoot) {
  const root = normalizeProjectRoot(projectRoot, 'readIdempotencyStore');
  const file = join(root, ...STORE_REL_DIR, STORE_FILE_NAME);
  let store;
  try {
    const text = readFileSync(file, 'utf8');
    store = normalizeStore(JSON.parse(text));
  } catch {
    store = emptyStore();
  }
  // 兼容按 `${method}\0${key}` 直接取条目的只读用法；别名不可枚举，不改变 JSON 持久化形状。
  for (const [key, entry] of Object.entries(store.entries)) {
    if (key === 'entries' || key === 'version') continue;
    Object.defineProperty(store, key, { value: entry, enumerable: false, configurable: true });
  }
  return store;
}

function pruneExpired(store, now) {
  for (const [key, entry] of Object.entries(store.entries)) {
    const expiresAt = Number(entry?.expiresAt);
    if (!Number.isFinite(expiresAt) || expiresAt <= now) delete store.entries[key];
  }
}

function trimToLimit(store, maxEntries) {
  const keys = Object.keys(store.entries);
  if (keys.length <= maxEntries) return;
  // Object.keys 保持写入顺序；createdAt 同毫秒时以写入顺序决胜，确保新条目不被误裁。
  const order = new Map(keys.map((key, index) => [key, index]));
  keys.sort((left, right) => {
    const leftAt = Number(store.entries[left]?.createdAt) || 0;
    const rightAt = Number(store.entries[right]?.createdAt) || 0;
    if (leftAt !== rightAt) return leftAt - rightAt;
    return (order.get(left) ?? 0) - (order.get(right) ?? 0);
  });
  const removeCount = keys.length - maxEntries;
  for (const key of keys.slice(0, removeCount)) delete store.entries[key];
}

function canPersistValue(value) {
  if (value === undefined) return false;
  const type = typeof value;
  if (type === 'function' || type === 'symbol' || type === 'bigint') return false;
  try {
    return typeof JSON.stringify(value) === 'string';
  } catch {
    return false;
  }
}

function persistStore(root, store) {
  assertWritableRoot(root, 'core.idempotency');
  const file = join(root, ...STORE_REL_DIR, STORE_FILE_NAME);
  const dir = dirname(file);
  mkdirSync(dir, { recursive: true });
  const tmp = join(
    dir,
    `.${STORE_FILE_NAME}.tmp-${process.pid}-${Date.now()}-${Math.random().toString(16).slice(2, 8)}`,
  );
  try {
    writeFileSync(tmp, `${JSON.stringify(store, null, 2)}\n`, { encoding: 'utf8', mode: 0o600 });
    try { chmodSync(tmp, 0o600); } catch { /* umask 已足够时忽略 */ }
    renameSync(tmp, file);
    try { chmodSync(file, 0o600); } catch { /* 忽略 chmod 失败 */ }
  } catch (error) {
    try { unlinkSync(tmp); } catch { /* 清理失败不覆盖原始错误 */ }
    throw error;
  }
}

/** 串行执行读改写，保证不同键并发落盘时互不覆盖。 */
function withWriteLock(task) {
  const run = writeChain.then(task, task);
  writeChain = run.then(() => undefined, () => undefined);
  return run;
}

/**
 * 幂等执行：命中同哈希返回 { replayed: true, value }；异哈希抛 IDEMPOTENCY_CONFLICT。
 * key 为空时不读写存储，直接执行并返回 { replayed: false, value }。
 */
export async function withIdempotency(projectRoot, options = {}, fn) {
  const root = normalizeProjectRoot(projectRoot, 'withIdempotency');
  if (typeof fn !== 'function') throw invalidParams('withIdempotency 需要可执行函数');

  const source = options && typeof options === 'object' && !Array.isArray(options) ? options : {};
  const key = normalizeKey(source.key);
  const shouldCache = typeof source.shouldCache === 'function' ? source.shouldCache : () => true;

  // 空键语义：直接执行，不写盘、不缓存、不参与在途折叠，也不要求 method。
  if (!key) {
    const value = await fn();
    return { replayed: false, value };
  }

  const method = normalizeMethod(source.method);
  const ttlMs = normalizeTtl(source.ttlMs);
  const maxEntries = normalizeMaxEntries(source.maxEntries);

  const payloadHash = hashRequestPayload(method, source.payload);
  const entryKey = `${method}\0${key}`;
  const inFlightKey = `${root}\0${method}\0${key}`;

  const inFlight = IN_FLIGHT.get(inFlightKey);
  if (inFlight) {
    if (inFlight.payloadHash !== payloadHash) {
      throw conflictError(
        `幂等键冲突：${method} / ${key} 的在途请求载荷哈希不一致`,
        {
          method,
          key,
          expectedHash: inFlight.payloadHash,
          actualHash: payloadHash,
        },
      );
    }
    const result = await inFlight.promise;
    return { replayed: true, value: result.value };
  }

  const promise = (async () => {
    const before = readIdempotencyStore(root);
    pruneExpired(before, Date.now());
    const cached = before.entries[entryKey];
    if (cached) {
      if (cached.payloadHash === payloadHash) {
        return { replayed: true, value: cached.value };
      }
      throw conflictError(
        `幂等键冲突：${method} / ${key} 已用于不同载荷`,
        {
          method,
          key,
          expectedHash: cached.payloadHash,
          actualHash: payloadHash,
        },
      );
    }

    const value = await fn();

    let cacheable = false;
    try {
      cacheable = shouldCache(value) !== false;
    } catch {
      cacheable = false;
    }
    if (!cacheable || !canPersistValue(value)) {
      return { replayed: false, value };
    }

    await withWriteLock(async () => {
      const store = readIdempotencyStore(root);
      const now = Date.now();
      pruneExpired(store, now);
      const existing = store.entries[entryKey];
      if (existing) {
        if (existing.payloadHash !== payloadHash) {
          throw conflictError(
            `幂等键冲突：${method} / ${key} 已用于不同载荷`,
            {
              method,
              key,
              expectedHash: existing.payloadHash,
              actualHash: payloadHash,
            },
          );
        }
        // 并发进程已写入同哈希结果：保留既有回执，不重复覆盖。
        return;
      }
      store.entries[entryKey] = {
        method,
        key,
        payloadHash,
        value,
        createdAt: now,
        expiresAt: now + ttlMs,
      };
      trimToLimit(store, maxEntries);
      try {
        persistStore(root, store);
      } catch (error) {
        throw codedError('INTERNAL_ERROR', `幂等存储写入失败：${error?.message ?? error}`, 1);
      }
    });

    return { replayed: false, value };
  })();

  IN_FLIGHT.set(inFlightKey, { payloadHash, promise });
  try {
    return await promise;
  } finally {
    if (IN_FLIGHT.get(inFlightKey)?.promise === promise) IN_FLIGHT.delete(inFlightKey);
  }
}
