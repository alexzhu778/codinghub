// 阶段 081 S4：原生输入通道的请求/响应文件协议（适配器目录，一次一文件，原子落盘）。
// 一个适配器目录对应一个终端上的一个适配器进程；客户端与插件/扩展都用这层，避免第二套格式。
// 只依赖 Node 内建模块，Linux 路径语义；文本与响应文件一律 0600。

import { randomUUID } from 'node:crypto';
import {
  linkSync, lstatSync, mkdirSync, readFileSync, readdirSync, renameSync, unlinkSync, writeFileSync,
} from 'node:fs';
import { isAbsolute, join } from 'node:path';

export const PROTOCOL_VERSION = 1;
export const REQUEST_DIR = 'requests';
export const RESPONSE_DIR = 'responses';
export const STATE_FILE = 'state.json';
export const FILE_TTL_MS = 60_000;

const ID_RE = /^[A-Za-z0-9._-]{1,80}$/;

export function isRequestId(value) {
  return typeof value === 'string' && ID_RE.test(value);
}

export function newRequestId(now = Date.now) {
  return `${Number(now()).toString(36)}-${randomUUID()}`;
}

/** 从环境读适配器目录；缺失、相对路径、符号链接、非目录一律拒绝。 */
export function adapterDirFromEnv(env = process.env, dirEnv = 'CODINGHUB_INPUT_ADAPTER_DIR') {
  const dir = String(env?.[dirEnv] ?? '').trim();
  if (!dir) return { error: 'adapter_unavailable' };
  if (!isAbsolute(dir)) return { error: 'adapter_dir_not_absolute' };
  try {
    const st = lstatSync(dir);
    if (st.isSymbolicLink()) return { error: 'adapter_dir_symlink' };
    if (!st.isDirectory()) return { error: 'adapter_dir_not_directory' };
    if (st.uid !== process.getuid() || (st.mode & 0o022) !== 0) return { error: 'adapter_dir_insecure' };
  } catch {
    return { error: 'adapter_unavailable' };
  }
  return { dir };
}

export function requestPath(dir, id) {
  return join(dir, REQUEST_DIR, `${id}.json`);
}

export function responsePath(dir, id) {
  return join(dir, RESPONSE_DIR, `${id}.json`);
}

export function ensureAdapterDirs(dir) {
  for (const path of [dir, join(dir, REQUEST_DIR), join(dir, RESPONSE_DIR)]) {
    mkdirSync(path, { recursive: true, mode: 0o700 });
    const st = lstatSync(path);
    if (st.isSymbolicLink() || !st.isDirectory() || st.uid !== process.getuid() || (st.mode & 0o022) !== 0) {
      throw new Error('adapter_dir_insecure');
    }
  }
}

/** 原子替换写：先写同目录临时文件，再 rename；读者永远看不到半截 JSON。 */
export function writeReplace(path, value) {
  const tmp = `${path}.${process.pid}.${randomUUID()}.tmp`;
  writeFileSync(tmp, `${JSON.stringify(value)}\n`, { mode: 0o600, flag: 'wx' });
  renameSync(tmp, path);
}

/** 仅当目标不存在时创建（响应竞争时只有一个适配器能赢）。 */
export function writeExclusive(path, value) {
  const tmp = `${path}.${process.pid}.${randomUUID()}.tmp`;
  writeFileSync(tmp, `${JSON.stringify(value)}\n`, { mode: 0o600, flag: 'wx' });
  try {
    linkSync(tmp, path);
    return true;
  } catch (e) {
    if (e?.code === 'EEXIST') return false;
    throw e;
  } finally {
    try { unlinkSync(tmp); } catch { /* 已移除 */ }
  }
}

/** 读 JSON；符号链接、非普通文件、坏 JSON 都不当作成功。 */
export function readJson(path) {
  let st;
  try {
    st = lstatSync(path);
  } catch (e) {
    return { error: e?.code === 'ENOENT' ? 'missing' : 'unreadable' };
  }
  if (st.isSymbolicLink() || !st.isFile()) return { error: 'not_regular_file' };
  try {
    return { ok: true, value: JSON.parse(readFileSync(path, 'utf8')) };
  } catch {
    return { error: 'bad_json' };
  }
}

export function removeQuiet(path) {
  try { unlinkSync(path); } catch { /* 不存在即已达成 */ }
}

/** 按名字排序列出目录中的普通 JSON 文件（不跟随符号链接）。 */
export function listJson(dir) {
  let names = [];
  try { names = readdirSync(dir); } catch { return []; }
  return names
    .filter((name) => name.endsWith('.json'))
    .sort()
    .filter((name) => {
      try {
        const st = lstatSync(join(dir, name));
        return st.isFile() && !st.isSymbolicLink();
      } catch { return false; }
    });
}

/** 清理超龄请求/响应与残留临时文件，避免草稿正文无限留在磁盘。 */
export function pruneDir(dir, { now = Date.now(), ttlMs = FILE_TTL_MS } = {}) {
  let names = [];
  try { names = readdirSync(dir); } catch { return 0; }
  let removed = 0;
  for (const name of names) {
    if (!name.endsWith('.json') && !name.endsWith('.tmp')) continue;
    const path = join(dir, name);
    try {
      const st = lstatSync(path);
      if (!st.isFile() || st.isSymbolicLink()) continue;
      if (now - st.mtimeMs <= ttlMs) continue;
      unlinkSync(path);
      removed += 1;
    } catch { /* 已被另一端收走 */ }
  }
  return removed;
}

export function writeState(dir, state) {
  ensureAdapterDirs(dir);
  writeReplace(join(dir, STATE_FILE), state);
}

export function removeState(dir) {
  removeQuiet(join(dir, STATE_FILE));
}

export function readState(dir) {
  const r = readJson(join(dir, STATE_FILE));
  if (!r.ok) return { error: r.error === 'missing' ? 'adapter_unavailable' : 'adapter_state_unreadable' };
  if (!r.value || typeof r.value !== 'object') return { error: 'adapter_state_unreadable' };
  return { ok: true, value: r.value };
}

/**
 * 客户端发送一条请求并等待响应。只写一次请求，超时即撤回，绝不重复投递。
 * `sleep`/`now` 可注入，便于无等待单测。
 */
export async function callAdapter({
  dir, request, timeoutMs = 2_000, pollMs = 50,
  now = Date.now, sleep = (ms) => new Promise((r) => setTimeout(r, ms)),
}) {
  if (!isRequestId(request?.id)) return { ok: false, reason: 'bad_request_id', exitCode: 2 };
  const reqPath = requestPath(dir, request.id);
  const resPath = responsePath(dir, request.id);
  try { ensureAdapterDirs(dir); } catch { return { ok: false, reason: 'adapter_dir_insecure', exitCode: 3 }; }
  if (!writeExclusive(reqPath, request)) return { ok: false, reason: 'request_collision', exitCode: 4 };
  const deadline = now() + Math.max(100, Number(timeoutMs) || 2_000);
  for (;;) {
    const r = readJson(resPath);
    if (r.ok) {
      const value = r.value;
      const identityMatches = value?.action === request.action
        && value?.engine === request.engine
        && value?.term === request.term
        && (value?.requestId == null || value.requestId === request.id);
      removeQuiet(resPath);
      removeQuiet(reqPath);
      if (!identityMatches) return { ok: false, reason: 'response_invalid', exitCode: 4 };
      return value;
    }
    if (r.error !== 'missing' && r.error !== 'bad_json') {
      removeQuiet(reqPath);
      return { ok: false, reason: 'response_unreadable', exitCode: 4 };
    }
    if (now() >= deadline) break;
    await sleep(Math.max(5, Number(pollMs) || 50));
  }
  removeQuiet(reqPath);
  return {
    ok: false, reason: 'adapter_timeout', exitCode: 4,
    ...(request.action === 'submit' ? { uncertain: true, sideEffectPossible: true } : {}),
  };
}
