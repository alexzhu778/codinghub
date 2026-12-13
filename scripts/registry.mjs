// 总台在管项目注册表唯一读写模块（带原子文件锁，S/M 双模式统一）
// 默认路径：~/.config/codinghub/projects.json（可用 CODINGHUB_PROJECTS_FILE 覆盖，兼容 MULTI_CLI_PROJECTS_FILE）

import {
  closeSync,
  copyFileSync,
  chmodSync,
  existsSync,
  mkdirSync,
  openSync,
  readFileSync,
  renameSync,
  statSync,
  unlinkSync,
  writeFileSync,
} from 'node:fs';
import { homedir } from 'node:os';
import { dirname, isAbsolute, join, resolve } from 'node:path';
import { assertWritableRegistry, isRealRegistryPath, isTestMode } from './test-guard.mjs';

const REGISTRY_VERSION = 2;
const LOCK_TIMEOUT_MS = 5_000;
const LOCK_STALE_MS = 15_000;
const SLEEP_BUF = new Int32Array(new SharedArrayBuffer(4));

function sleepMs(ms) {
  Atomics.wait(SLEEP_BUF, 0, 0, ms);
}

function seedLegacyFileIfNeeded(targetPath, legacyPath, env = process.env) {
  if (isTestMode(env) && isRealRegistryPath(targetPath, env)) return;
  if (existsSync(targetPath) || !existsSync(legacyPath)) return;
  try {
    mkdirSync(dirname(targetPath), { recursive: true });
    const tmp = `${targetPath}.seed-${process.pid}-${Date.now()}`;
    copyFileSync(legacyPath, tmp);
    try { chmodSync(tmp, 0o600); } catch { /* ignore */ }
    renameSync(tmp, targetPath);
  } catch { /* ignore */ }
}

export function getRegistryPath() {
  if (process.env.CODINGHUB_PROJECTS_FILE) return process.env.CODINGHUB_PROJECTS_FILE;
  if (process.env.MULTI_CLI_PROJECTS_FILE) return process.env.MULTI_CLI_PROJECTS_FILE;
  const target = join(homedir(), '.config', 'codinghub', 'projects.json');
  seedLegacyFileIfNeeded(target, join(homedir(), '.config', 'multi-cli', 'projects.json'));
  return target;
}

function nowTimeStr() {
  return new Date().toISOString().replace('T', ' ').slice(0, 19);
}

function isPidAliveSimple(pid) {
  const n = Number(pid);
  if (!Number.isInteger(n) || n <= 0) return false;
  try {
    process.kill(n, 0);
    return true;
  } catch (e) {
    return e?.code === 'EPERM';
  }
}

function acquireLock(lockPath) {
  mkdirSync(dirname(lockPath), { recursive: true });
  const deadline = Date.now() + LOCK_TIMEOUT_MS;
  while (Date.now() < deadline) {
    try {
      const fd = openSync(lockPath, 'wx', 0o600);
      try {
        writeFileSync(fd, `${process.pid}\n${Date.now()}\n`);
      } finally {
        closeSync(fd);
      }
      return () => {
        try { unlinkSync(lockPath); } catch { /* ignore */ }
      };
    } catch (e) {
      if (e?.code !== 'EEXIST') throw e;
      try {
        const st = statSync(lockPath);
        const content = readFileSync(lockPath, 'utf8');
        const holderPid = Number(content.split('\n')[0]);
        const ageMs = Date.now() - st.mtimeMs;
        if ((holderPid && !isPidAliveSimple(holderPid)) || ageMs > LOCK_STALE_MS) {
          try { unlinkSync(lockPath); } catch { /* race */ }
          continue;
        }
      } catch { /* lock just vanished */ }
      sleepMs(25);
    }
  }
  throw new Error(`获取注册表锁超时: ${lockPath}`);
}

export function withRegistryLock(fn, registryPath = getRegistryPath()) {
  assertWritableRegistry(registryPath, 'registry.withRegistryLock');
  const release = acquireLock(`${registryPath}.lock`);
  try {
    return fn(registryPath);
  } finally {
    release();
  }
}

async function acquireLockAsync(lockPath) {
  mkdirSync(dirname(lockPath), { recursive: true });
  const deadline = Date.now() + LOCK_TIMEOUT_MS;
  while (Date.now() < deadline) {
    try {
      const fd = openSync(lockPath, 'wx', 0o600);
      try {
        writeFileSync(fd, `${process.pid}\n${Date.now()}\n`);
      } finally {
        closeSync(fd);
      }
      return () => {
        try { unlinkSync(lockPath); } catch { /* ignore */ }
      };
    } catch (e) {
      if (e?.code !== 'EEXIST') throw e;
      try {
        const st = statSync(lockPath);
        const content = readFileSync(lockPath, 'utf8');
        const holderPid = Number(content.split('\n')[0]);
        const ageMs = Date.now() - st.mtimeMs;
        if ((holderPid && !isPidAliveSimple(holderPid)) || ageMs > LOCK_STALE_MS) {
          try { unlinkSync(lockPath); } catch { /* race */ }
          continue;
        }
      } catch { /* lock just vanished */ }
      await new Promise((r) => setTimeout(r, 20));
    }
  }
  throw new Error(`获取注册表锁超时: ${lockPath}`);
}

export async function withRegistryLockAsync(fn, registryPath = getRegistryPath()) {
  assertWritableRegistry(registryPath, 'registry.withRegistryLockAsync');
  const release = await acquireLockAsync(`${registryPath}.lock`);
  try {
    return await fn(registryPath);
  } finally {
    release();
  }
}

/**
 * I-218：注册表路径入口 fail-closed 校验（在取锁与写盘之前）。
 * 只接受非空、绝对路径、无 NUL 与 `[object ` 片段的字符串；非法一律抛 TypeError，
 * 避免 `{ root }` 对象被隐式转成 `[object Object]` 写进注册表。
 */
export function assertValidProjectDir(dir, opName) {
  const op = typeof opName === 'string' && opName.trim() ? opName.trim() : 'registry';
  if (typeof dir !== 'string') {
    throw new TypeError(`${op}: 项目目录必须是字符串（收到 ${typeof dir}）`);
  }
  if (dir.trim() === '') {
    throw new TypeError(`${op}: 项目目录不得为空`);
  }
  if (dir.includes('\0') || dir.includes('[object ')) {
    throw new TypeError(`${op}: 项目目录含非法片段: ${dir.slice(0, 80)}`);
  }
  if (!isAbsolute(dir.trim())) {
    throw new TypeError(`${op}: 项目目录必须是绝对路径（收到 ${dir.slice(0, 80)}）`);
  }
}

function normalizeEntry(raw) {
  if (!raw || typeof raw !== 'object') return null;
  if (typeof raw.dir !== 'string') return null;
  const dirRaw = raw.dir.trim();
  if (!dirRaw || dirRaw.includes('\0') || dirRaw.includes('[object ') || !isAbsolute(dirRaw)) return null;
  const dir = resolve(dirRaw);
  const mode = raw.mode === 'S' || raw.mode === 'M' ? raw.mode : null;
  const time = typeof raw.time === 'string' && raw.time ? raw.time : nowTimeStr();
  const registeredAt = typeof raw.registeredAt === 'string' && raw.registeredAt ? raw.registeredAt : new Date().toISOString();
  const updatedAt = typeof raw.updatedAt === 'string' && raw.updatedAt ? raw.updatedAt : registeredAt;
  return { dir, mode, time, registeredAt, updatedAt };
}

export function readRegistry(registryPath = getRegistryPath()) {
  if (!existsSync(registryPath)) {
    return { version: REGISTRY_VERSION, projects: [] };
  }
  try {
    const parsed = JSON.parse(readFileSync(registryPath, 'utf8'));
    const list = Array.isArray(parsed?.projects) ? parsed.projects : [];
    const byDir = new Map();
    for (const item of list) {
      const norm = normalizeEntry(item);
      if (norm) byDir.set(norm.dir, norm);
    }
    return {
      version: REGISTRY_VERSION,
      projects: [...byDir.values()],
    };
  } catch {
    return { version: REGISTRY_VERSION, projects: [] };
  }
}

function writeRegistryAtomic(registryPath, data) {
  assertWritableRegistry(registryPath, 'registry.writeRegistryAtomic');
  mkdirSync(dirname(registryPath), { recursive: true });
  const payload = {
    version: REGISTRY_VERSION,
    projects: (data.projects || []).map(normalizeEntry).filter(Boolean),
  };
  const tmp = `${registryPath}.tmp-${process.pid}-${Date.now()}`;
  writeFileSync(tmp, JSON.stringify(payload, null, 2) + '\n', { mode: 0o600 });
  renameSync(tmp, registryPath);
  return payload;
}

/** 原子写入/更新项目到总台注册表（支持 S 与 M 模式）。 */
export function registerProject(dir, opts = {}, registryPath = getRegistryPath()) {
  // I-218：参数校验必须在取锁与写盘之前（fail-closed，零落盘副作用）。
  assertValidProjectDir(dir, 'registerProject');
  assertWritableRegistry(registryPath, 'registry.registerProject');
  const absDir = resolve(dir.trim());
  const mode = opts.mode === 'S' || opts.mode === 'M' ? opts.mode : null;
  const nowIso = new Date().toISOString();
  const time = opts.time || nowTimeStr();
  return withRegistryLock((p) => {
    const data = readRegistry(p);
    const idx = data.projects.findIndex((x) => resolve(x.dir) === absDir);
    const existing = idx >= 0 ? data.projects[idx] : null;
    const entry = {
      dir: absDir,
      mode: mode ?? existing?.mode ?? null,
      time,
      registeredAt: existing?.registeredAt || nowIso,
      updatedAt: nowIso,
    };
    if (idx >= 0) data.projects[idx] = entry;
    else data.projects.push(entry);
    writeRegistryAtomic(p, data);
    return { ...entry, count: data.projects.length, registryPath: p };
  }, registryPath);
}

/** 原子写入/更新项目到总台注册表（异步锁变体，争锁时让出事件循环）。 */
export async function registerProjectAsync(dir, opts = {}, registryPath = getRegistryPath()) {
  assertValidProjectDir(dir, 'registerProjectAsync');
  assertWritableRegistry(registryPath, 'registry.registerProjectAsync');
  const absDir = resolve(dir.trim());
  const mode = opts.mode === 'S' || opts.mode === 'M' ? opts.mode : null;
  const nowIso = new Date().toISOString();
  const time = opts.time || nowTimeStr();
  return withRegistryLockAsync((p) => {
    const data = readRegistry(p);
    const idx = data.projects.findIndex((x) => resolve(x.dir) === absDir);
    const existing = idx >= 0 ? data.projects[idx] : null;
    const entry = {
      dir: absDir,
      mode: mode ?? existing?.mode ?? null,
      time,
      registeredAt: existing?.registeredAt || nowIso,
      updatedAt: nowIso,
    };
    if (idx >= 0) data.projects[idx] = entry;
    else data.projects.push(entry);
    writeRegistryAtomic(p, data);
    return { ...entry, count: data.projects.length, registryPath: p };
  }, registryPath);
}

/** 原子从总台注册表移除指定项目。 */
export function unregisterProject(dir, registryPath = getRegistryPath()) {
  // I-218：参数校验必须在取锁与写盘之前（fail-closed，零落盘副作用）。
  assertValidProjectDir(dir, 'unregisterProject');
  assertWritableRegistry(registryPath, 'registry.unregisterProject');
  const absDir = resolve(dir.trim());
  return withRegistryLock((p) => {
    const data = readRegistry(p);
    const before = data.projects.length;
    data.projects = data.projects.filter((x) => resolve(x.dir) !== absDir);
    const removed = data.projects.length !== before;
    if (removed || existsSync(p)) {
      writeRegistryAtomic(p, data);
    }
    return { dir: absDir, removed, count: data.projects.length, registryPath: p };
  }, registryPath);
}

/** 原子从总台注册表移除指定项目（异步锁变体，争锁时让出事件循环）。 */
export async function unregisterProjectAsync(dir, registryPath = getRegistryPath()) {
  assertValidProjectDir(dir, 'unregisterProjectAsync');
  assertWritableRegistry(registryPath, 'registry.unregisterProjectAsync');
  const absDir = resolve(dir.trim());
  return withRegistryLockAsync((p) => {
    const data = readRegistry(p);
    const before = data.projects.length;
    data.projects = data.projects.filter((x) => resolve(x.dir) !== absDir);
    const removed = data.projects.length !== before;
    if (removed || existsSync(p)) {
      writeRegistryAtomic(p, data);
    }
    return { dir: absDir, removed, count: data.projects.length, registryPath: p };
  }, registryPath);
}
