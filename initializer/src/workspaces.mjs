// 工作区登记簿核心模块（阶段 131 S1a / T550）：workspaces.json 读写与锁、
// projects.json 启动对账、预检、ref/bak 安全搬家、未绑定 leader 第一步初始化与 CRUD。
// 路径默认落在用户配置目录下的 codinghub/workspaces.json，可由
// CODINGHUB_WORKSPACES_FILE 覆盖（每次调用动态读取，便于测试隔离）。

import {
  chmodSync,
  closeSync,
  existsSync,
  lstatSync,
  mkdirSync,
  openSync,
  readFileSync,
  readdirSync,
  readlinkSync,
  realpathSync,
  renameSync,
  rmSync,
  rmdirSync,
  statSync,
  unlinkSync,
  writeFileSync,
} from 'node:fs';
import { createHash, randomBytes } from 'node:crypto';
import { homedir } from 'node:os';
import { basename, dirname, join, resolve, sep } from 'node:path';
import { fileURLToPath } from 'node:url';
import { forTarget as allowlistForTarget } from './allowlist.mjs';
import { deriveAgentsMd } from './agents-md.mjs';
import { applyPlan } from './scaffold.mjs';
import { readRegistry, registerProject, unregisterProject, registerProjectAsync, unregisterProjectAsync } from '../../scripts/registry.mjs';
import { isMemberPaused, parseRosterContent } from '../../scripts/roster.mjs';

const HERE = dirname(fileURLToPath(import.meta.url));
const TPL = join(HERE, '..', 'templates');
const LOCK_TIMEOUT_MS = 5_000;
const LOCK_STALE_MS = 15_000;
const LEDGER_FILE_NAMES = [
  'tasks.md',
  'log.md',
  'decisions.md',
  'gotchas.md',
  'issues.md',
  'params.md',
  'experiments.md',
  'research.md',
];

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

export function expandHomeDir(raw) {
  const s = String(raw);
  if (s === '~') return homedir();
  if (s.startsWith('~/')) return s.length > 2 ? join(homedir(), s.slice(2)) : homedir();
  return s;
}

function normalizeDir(dir) {
  const resolved = resolve(expandHomeDir(String(dir).trim()));
  if (resolved === '/') return '/';
  return resolved.replace(/\/+$/, '') || '/';
}

function generateId(existingIds) {
  for (;;) {
    const id = `ws_${randomBytes(6).toString('hex')}`;
    if (!existingIds || !existingIds.has(id)) return id;
  }
}

function nextOrder(workspaces) {
  let max = -1;
  for (const ws of workspaces || []) {
    if (ws && Number.isFinite(Number(ws.order))) max = Math.max(max, Number(ws.order));
  }
  return max + 1;
}

function pickPath(opts, keys) {
  if (!opts || typeof opts !== 'object') return null;
  for (const key of keys) {
    const val = opts[key];
    if (typeof val === 'string' && val.trim() !== '') return val.trim();
  }
  return null;
}

function resolveWorkspacesPath(opts, explicit) {
  if (typeof explicit === 'string' && explicit.trim() !== '') return resolve(explicit.trim());
  if (explicit && typeof explicit === 'object') {
    const picked = pickPath(explicit, [
      'workspacesPath', 'workspacesFilePath', 'workspacesFile', 'workspacePath', 'wsPath', 'storePath',
    ]);
    if (picked) return resolve(picked);
    return getWorkspacesFilePath(explicit.env && typeof explicit.env === 'object' ? explicit.env : process.env);
  }
  const picked = pickPath(opts, [
    'workspacesPath', 'workspacesFilePath', 'workspacesFile', 'workspacePath', 'wsPath', 'storePath',
  ]);
  if (picked) return resolve(picked);
  const env = opts && typeof opts === 'object' && opts.env && typeof opts.env === 'object' ? opts.env : process.env;
  return getWorkspacesFilePath(env);
}

function resolveRegistryPath(opts) {
  return pickPath(opts, [
    'registryPath', 'projectsPath', 'projectsFilePath', 'registryFilePath', 'projectsFile', 'registryFile',
  ]) || undefined;
}

function resolveNow(opts) {
  let raw = opts && typeof opts === 'object' ? opts.now : undefined;
  if (typeof raw === 'function') {
    try { raw = raw(); } catch { raw = undefined; }
  }
  if (raw instanceof Date && Number.isFinite(raw.getTime())) return raw;
  if (raw !== undefined && raw !== null && raw !== '') {
    const parsed = new Date(raw);
    if (Number.isFinite(parsed.getTime())) return parsed;
  }
  return new Date();
}

function nowIso(opts) {
  return resolveNow(opts).toISOString();
}

function pad2(n) {
  return String(n).padStart(2, '0');
}

function formatBakTimestamp(date) {
  return `${String(date.getFullYear()).padStart(4, '0')}${pad2(date.getMonth() + 1)}${pad2(date.getDate())}-${pad2(date.getHours())}${pad2(date.getMinutes())}${pad2(date.getSeconds())}`;
}

function formatBakTimestampFromOpts(options, date) {
  let raw = options && typeof options === 'object' ? options.now : undefined;
  if (typeof raw === 'function') {
    try { raw = raw(); } catch { raw = undefined; }
  }
  if (typeof raw === 'string') {
    const m = /^(\d{4})-(\d{2})-(\d{2})[T ](\d{2}):(\d{2}):(\d{2})/.exec(raw.trim());
    if (m) return `${m[1]}${m[2]}${m[3]}-${m[4]}${m[5]}${m[6]}`;
    const d = /^(\d{4})-(\d{2})-(\d{2})$/.exec(raw.trim());
    if (d) return `${d[1]}${d[2]}${d[3]}-000000`;
  }
  return formatBakTimestamp(date);
}

function errorMessage(e) {
  return e && typeof e.message === 'string' && e.message ? e.message : String(e);
}

function ensureParentDir0700(filePath) {
  const parent = dirname(resolve(filePath));
  mkdirSync(parent, { recursive: true, mode: 0o700 });
  try { chmodSync(parent, 0o700); } catch { /* ignore */ }
  return parent;
}

function normalizeWorkspaceRecord(raw, idx = 0) {
  if (!raw || typeof raw !== 'object') return null;
  if (typeof raw.dir !== 'string') return null;
  const dirRaw = raw.dir.trim();
  if (!dirRaw || dirRaw.includes('\0') || dirRaw.includes('[object ')) return null;
  const dir = normalizeDir(dirRaw);
  const id = typeof raw.id === 'string' && raw.id.trim() ? raw.id.trim() : generateId(null);
  const name = typeof raw.name === 'string' && raw.name.trim() ? raw.name.trim() : (basename(dir) || dir);
  const kind = raw.kind === 'project' ? 'project' : 'chat';
  const pinned = raw.pinned === true;
  const order = Number.isFinite(Number(raw.order)) && raw.order !== undefined && raw.order !== null && raw.order !== ''
    ? Number(raw.order)
    : idx;
  const createdAt = typeof raw.createdAt === 'string' && raw.createdAt.trim()
    ? raw.createdAt.trim()
    : '1970-01-01T00:00:00.000Z';
  const kindChangedAt = typeof raw.kindChangedAt === 'string' && raw.kindChangedAt.trim()
    ? raw.kindChangedAt.trim()
    : null;
  const baks = Array.isArray(raw.baks)
    ? raw.baks.filter((b) => typeof b === 'string' && b.trim() !== '').map((b) => b.trim())
    : [];
  return { id, dir, name, kind, pinned, order, createdAt, kindChangedAt, baks };
}

function normalizeStore(raw) {
  const list = Array.isArray(raw)
    ? raw
    : (raw && typeof raw === 'object' && Array.isArray(raw.workspaces) ? raw.workspaces : []);
  const workspaces = [];
  for (let i = 0; i < list.length; i += 1) {
    const rec = normalizeWorkspaceRecord(list[i], i);
    if (rec) workspaces.push(rec);
  }
  return { version: 1, workspaces };
}

function readStoreUnlocked(filePath) {
  const target = resolveWorkspacesPath(null, filePath);
  if (!existsSync(target)) return { version: 1, workspaces: [] };
  try {
    return normalizeStore(JSON.parse(readFileSync(target, 'utf8')));
  } catch {
    return { version: 1, workspaces: [] };
  }
}

function writeStoreUnlocked(store, filePath) {
  const target = resolveWorkspacesPath(null, filePath);
  const normalized = normalizeStore(store);
  ensureParentDir0700(target);
  const tmp = `${target}.tmp-${process.pid}-${Date.now()}-${randomBytes(3).toString('hex')}`;
  writeFileSync(tmp, `${JSON.stringify(normalized, null, 2)}\n`, { mode: 0o600 });
  try { chmodSync(tmp, 0o600); } catch { /* ignore */ }
  renameSync(tmp, target);
  try { chmodSync(target, 0o600); } catch { /* ignore */ }
  return normalized;
}

function tryAcquireWorkspacesLock(lockPath) {
  ensureParentDir0700(lockPath);
  for (let attempt = 0; attempt < 8; attempt += 1) {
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
      } catch { /* lock just vanished: retry immediately */ }
      return null;
    }
  }
  return null;
}

function acquireWorkspacesLock(lockPath) {
  const release = tryAcquireWorkspacesLock(lockPath);
  if (release) return release;
  throw new Error(`获取工作区登记簿锁超时: ${lockPath}`);
}

async function acquireWorkspacesLockAsync(lockPath) {
  const deadline = Date.now() + LOCK_TIMEOUT_MS;
  for (;;) {
    const release = tryAcquireWorkspacesLock(lockPath);
    if (release) return release;
    if (Date.now() >= deadline) {
      throw new Error(`获取工作区登记簿锁超时: ${lockPath}`);
    }
    await new Promise((r) => setTimeout(r, 20));
  }
}

function isThenable(value) {
  return value !== null
    && (typeof value === 'object' || typeof value === 'function')
    && typeof value.then === 'function';
}

function runGenSync(gen) {
  let step = gen.next();
  while (!step.done) {
    const thunk = step.value;
    let result;
    let thrown;
    let hasThrown = false;
    try {
      result = thunk();
    } catch (e) {
      thrown = e;
      hasThrown = true;
    }
    if (hasThrown) {
      step = gen.throw(thrown);
      continue;
    }
    if (isThenable(result)) {
      // 同步驱动无法等待异步钩子：吞掉后续拒绝避免未处理拒绝泄漏，
      // 结果对象按同步语义回喂（同步 API 约定钩子为同步实现）。
      result.then(undefined, () => {});
    }
    step = gen.next(result);
  }
  return step.value;
}

async function runGenAsync(gen) {
  let step = gen.next();
  while (!step.done) {
    const thunk = step.value;
    let result;
    let thrown;
    let hasThrown = false;
    try {
      result = await thunk();
    } catch (e) {
      thrown = e;
      hasThrown = true;
    }
    if (hasThrown) {
      step = gen.throw(thrown);
      continue;
    }
    step = gen.next(result);
  }
  return step.value;
}

function normalizeSnapshot(opts) {
  if (!opts || typeof opts !== 'object') return [];
  const candidates = [opts.terminalsSnapshot, opts.terminalSnapshot, opts.terminals, opts.snapshot, opts.sessions];
  for (const cand of candidates) {
    if (Array.isArray(cand)) return cand;
    if (cand && typeof cand === 'object' && Array.isArray(cand.terminals)) return cand.terminals;
    if (cand && typeof cand === 'object' && Array.isArray(cand.sessions)) return cand.sessions;
  }
  return [];
}

function terminalFields(t) {
  if (!t || typeof t !== 'object') return [];
  const fields = [t.id, t.address, t.name, t.hcTerm, t.terminal, t.term, t.terminalId, t.termId, t.hcTerminal];
  return fields.filter((v) => (typeof v === 'string' && v.trim() !== '') || (typeof v === 'number' && Number.isFinite(v)))
    .map((v) => String(v));
}

function findTerminalForHcTerm(hcTerm, snapshot) {
  const target = String(hcTerm ?? '').trim();
  if (!target) return null;
  for (const t of snapshot || []) {
    if (terminalFields(t).includes(target)) return t;
  }
  return null;
}

function resolvedTerminalValue(t) {
  if (!t || typeof t !== 'object') return null;
  for (const key of ['id', 'address', 'name', 'hcTerm', 'terminal', 'term']) {
    const val = t[key];
    if (typeof val === 'string' && val.trim() !== '') return val;
    if (typeof val === 'number' && Number.isFinite(val)) return val;
  }
  return null;
}

function resolveTerminalForMember(hcTerm, snapshot) {
  const term = typeof hcTerm === 'string' ? hcTerm.trim() : '';
  if (!term || term === '—' || term === '-') return null;
  const hit = findTerminalForHcTerm(term, snapshot);
  if (!hit) return null;
  return resolvedTerminalValue(hit);
}

function parseRosterForWorkspace(projectDir) {
  const rosterPath = join(projectDir, 'ledger', 'roster.md');
  if (!existsSync(rosterPath)) return { members: [], seatEnvs: [] };
  try {
    const text = readFileSync(rosterPath, 'utf8');
    const parsed = parseRosterContent(text, {
      includeHuman: false,
      requireEngine: false,
      stripParens: true,
      includeRoleDefs: false,
      defaultMode: 'M',
    });
    return {
      members: Array.isArray(parsed.members) ? parsed.members : [],
      seatEnvs: Array.isArray(parsed.seatEnvs) ? parsed.seatEnvs : [],
    };
  } catch {
    return { members: [], seatEnvs: [] };
  }
}

function memberPaused(projectDir, member) {
  try {
    return isMemberPaused(projectDir, member) === true;
  } catch {
    if (/⏸|pause|hold/i.test(String(member?.status ?? ''))) return true;
    const role = String(member?.role || member?.name || '').trim();
    if (!role) return false;
    return existsSync(join(projectDir, 'work', 'status', `${role}.hold`))
      || existsSync(join(projectDir, 'work', 'runtime', `${role}.hold`));
  }
}

function enrichMember(projectDir, member, seatByName, snapshot) {
  const name = String(member?.name || member?.role || '').trim();
  const seat = seatByName && name ? seatByName.get(name) || null : null;
  const accountHome = seat ? (seat.accountHome ?? null) : null;
  const seatAccount = seat ? {
    accountHome,
    instanceDir: seat.instanceDir ?? null,
  } : null;
  return {
    name,
    position: String(member?.position || member?.role || name).trim(),
    hcTerm: member?.hcTerm !== undefined && member?.hcTerm !== null && String(member.hcTerm).trim() !== ''
      ? String(member.hcTerm).trim()
      : '—',
    terminal: resolveTerminalForMember(member?.hcTerm, snapshot),
    nativeId: member?.nativeId !== undefined && member?.nativeId !== null && String(member.nativeId).trim() !== ''
      ? String(member.nativeId).trim()
      : '—',
    seatAccount,
    paused: memberPaused(projectDir, member),
  };
}

function enrichedMembers(projectDir, snapshot) {
  const { members, seatEnvs } = parseRosterForWorkspace(projectDir);
  const seatByName = new Map();
  for (const s of seatEnvs) {
    const n = String(s?.name || '').trim();
    if (n && !seatByName.has(n)) seatByName.set(n, s);
  }
  return members.map((m) => enrichMember(projectDir, m, seatByName, snapshot));
}

function isSystemDir(abs) {
  const exact = new Set([
    '/', '/etc', '/usr', '/bin', '/sbin', '/lib', '/lib64', '/proc', '/sys', '/dev', '/boot', '/root', '/var',
    '/System', '/Library', '/Applications',
  ]);
  if (exact.has(abs)) return true;
  const prefixes = ['/etc/', '/usr/', '/bin/', '/sbin/', '/lib/', '/lib64/', '/proc/', '/sys/', '/dev/', '/boot/', '/root/', '/System/', '/Library/'];
  return prefixes.some((p) => abs.startsWith(p));
}

function getDirState(dir) {
  let lst = null;
  try { lst = lstatSync(dir); } catch { lst = null; }
  if (!lst) return { exists: false, empty: true, entries: [], entryCount: 0, isDirectory: false };
  let isDirectory = false;
  try { isDirectory = statSync(dir).isDirectory(); } catch { isDirectory = false; }
  if (!isDirectory) return { exists: true, empty: false, entries: [], entryCount: 0, isDirectory: false };
  let all = [];
  try { all = readdirSync(dir); } catch { all = []; }
  const entriesSorted = [...all].sort();
  return {
    exists: true,
    empty: entriesSorted.length === 0,
    entries: entriesSorted.slice(0, 20),
    allEntries: entriesSorted,
    entryCount: entriesSorted.length,
    isDirectory: true,
  };
}

function terminalLifecycleValue(t) {
  if (!t || typeof t !== 'object') return '';
  const labels = t.labels;
  let fromLabels = '';
  if (labels && typeof labels === 'object' && !Array.isArray(labels)) {
    fromLabels = labels['codinghub.lifecycle'] ?? labels.lifecycle ?? '';
  } else if (Array.isArray(labels)) {
    for (const item of labels) {
      const s = String(item ?? '');
      const eq = s.indexOf('=');
      if (eq > 0) {
        const k = s.slice(0, eq).trim();
        if (k === 'codinghub.lifecycle' || k === 'lifecycle') {
          fromLabels = s.slice(eq + 1);
          break;
        }
      }
    }
  }
  const raw = fromLabels !== '' && fromLabels !== undefined && fromLabels !== null
    ? fromLabels
    : (t.lifecycle ?? t.status?.lifecycle ?? t.status?.['codinghub.lifecycle'] ?? t.lifecycleLabel ?? '');
  return String(raw ?? '').trim();
}

export function checkRotatingBlocker(projectDir, opts) {
  const dir = normalizeDir(projectDir);
  const handoffsDir = join(dir, 'work', 'handoffs');
  if (existsSync(handoffsDir)) {
    let dirents = [];
    try { dirents = readdirSync(handoffsDir, { withFileTypes: true }); } catch { dirents = []; }
    for (const ent of dirents) {
      let isDir = false;
      try { isDir = ent.isDirectory() || statSync(join(handoffsDir, ent.name)).isDirectory(); } catch { isDir = false; }
      if (!isDir) continue;
      const seatDir = join(handoffsDir, ent.name);
      if (existsSync(join(seatDir, '.rotating')) || existsSync(join(seatDir, '.rotate.lock'))) {
        return {
          blocked: true,
          code: 'rotating',
          reason: `席位 ${ent.name} 处于重生中，暂不可降级或删除`,
        };
      }
    }
  }
  const snapshot = normalizeSnapshot(opts);
  if (snapshot.length > 0) {
    const { members } = parseRosterForWorkspace(dir);
    for (const m of members) {
      const hcTerm = String(m?.hcTerm || '').trim();
      if (!hcTerm || hcTerm === '—' || hcTerm === '-') continue;
      const t = findTerminalForHcTerm(hcTerm, snapshot);
      if (!t) continue;
      const life = terminalLifecycleValue(t);
      if (life === 'rotating' || life === 'rotating_blocked') {
        return {
          blocked: true,
          code: 'rotating',
          reason: `席位 ${String(m.name || m.role || '').trim()} 处于重生中，暂不可降级或删除`,
        };
      }
    }
  }
  return null;
}

function checkSubcliBlocker(projectDir) {
  const dir = normalizeDir(projectDir);
  const jobsDir = join(dir, 'work', 'subcli', 'jobs');
  if (!existsSync(jobsDir)) return null;
  let names = [];
  try { names = readdirSync(jobsDir).sort(); } catch { return null; }
  for (const name of names) {
    const metaPath = join(jobsDir, name, 'meta.json');
    if (!existsSync(metaPath)) continue;
    try {
      const meta = JSON.parse(readFileSync(metaPath, 'utf8'));
      const status = String(meta?.status ?? meta?.state ?? meta?.phase ?? '');
      if (status === 'running') {
        return {
          blocked: true,
          code: 'subcli_running',
          reason: `项目有 subcli 任务正在运行（${name}），暂不可降级`,
        };
      }
    } catch { /* unreadable meta: ignore */ }
  }
  return null;
}

function checkMailBlocker(projectDir) {
  const dir = normalizeDir(projectDir);
  const mailDir = join(dir, 'work', 'mail');
  if (!existsSync(mailDir)) return null;
  let recipients = [];
  try { recipients = readdirSync(mailDir); } catch { return null; }
  for (const recipient of recipients) {
    const queueDir = join(mailDir, recipient, 'queue');
    if (!existsSync(queueDir)) continue;
    let files = [];
    try { files = readdirSync(queueDir); } catch { continue; }
    const pending = files.filter((f) => typeof f === 'string' && f.endsWith('.json'));
    const effective = pending.length > 0 ? pending : [];
    if (effective.length > 0) {
      return {
        blocked: true,
        code: 'mail_pending',
        reason: `项目邮局有待投信件（${recipient}），暂不可降级`,
      };
    }
  }
  return null;
}

function withExplicitRegistryEnv(registryPath, fn) {
  if (!registryPath) return fn();
  const prevCubic = process.env.CODINGHUB_PROJECTS_FILE;
  process.env.CODINGHUB_PROJECTS_FILE = registryPath;
  try {
    return fn();
  } finally {
    if (prevCubic === undefined) delete process.env.CODINGHUB_PROJECTS_FILE;
    else process.env.CODINGHUB_PROJECTS_FILE = prevCubic;
  }
}

export function getWorkspacesFilePath(env = process.env) {
  const src = env && typeof env === 'object' ? env : process.env;
  const raw = src?.CODINGHUB_WORKSPACES_FILE;
  if (typeof raw === 'string' && raw.trim() !== '') return resolve(raw.trim());
  const projectsFile = src?.CODINGHUB_PROJECTS_FILE || src?.MULTI_CLI_PROJECTS_FILE;
  if (typeof projectsFile === 'string' && projectsFile.trim() !== '') {
    return join(dirname(resolve(projectsFile.trim())), 'workspaces.json');
  }
  const home = typeof src?.HOME === 'string' && src.HOME.trim() !== '' ? src.HOME.trim() : homedir();
  return join(home, '.config', 'codinghub', 'workspaces.json');
}

export function withWorkspacesLock(fn, filePath = getWorkspacesFilePath()) {
  let callback = fn;
  let target = filePath;
  if (typeof fn === 'string' && typeof filePath === 'function') {
    target = fn;
    callback = filePath;
  }
  if (typeof callback !== 'function') throw new TypeError('withWorkspacesLock: fn 必须是函数');
  const resolvedTarget = typeof target === 'string' && target.trim() !== ''
    ? resolve(target.trim())
    : getWorkspacesFilePath();
  ensureParentDir0700(resolvedTarget);
  const release = acquireWorkspacesLock(`${resolvedTarget}.lock`);
  try {
    return callback(resolvedTarget);
  } finally {
    release();
  }
}

export async function withWorkspacesLockAsync(fn, filePath = getWorkspacesFilePath()) {
  let callback = fn;
  let target = filePath;
  if (typeof fn === 'string' && typeof filePath === 'function') {
    target = fn;
    callback = filePath;
  }
  if (typeof callback !== 'function') throw new TypeError('withWorkspacesLockAsync: fn 必须是函数');
  const resolvedTarget = typeof target === 'string' && target.trim() !== ''
    ? resolve(target.trim())
    : getWorkspacesFilePath();
  ensureParentDir0700(resolvedTarget);
  const release = await acquireWorkspacesLockAsync(`${resolvedTarget}.lock`);
  try {
    return await callback(resolvedTarget);
  } finally {
    release();
  }
}

export function readWorkspacesStore(filePath) {
  return readStoreUnlocked(filePath);
}

export function writeWorkspacesStore(store, filePath) {
  if (typeof store === 'string' && filePath && typeof filePath === 'object') {
    return writeStoreUnlocked(filePath, store);
  }
  return writeStoreUnlocked(store, filePath);
}

export function detectPathConflict(normalizedDir, workspaces, ignoreId = null) {
  if (typeof normalizedDir !== 'string' || normalizedDir.trim() === '' || normalizedDir.includes('\0')) {
    return { conflict: null, registered: null };
  }
  const target = normalizeDir(normalizedDir);
  const list = [];
  if (Array.isArray(workspaces)) list.push(...workspaces);
  else if (workspaces && typeof workspaces === 'object' && Array.isArray(workspaces.workspaces)) list.push(...workspaces.workspaces);
  const usable = list.filter((ws) => ws && typeof ws.dir === 'string' && ws.dir.trim() !== '' && (ignoreId === null || ignoreId === undefined || ws.id !== ignoreId));
  for (const ws of usable) {
    if (normalizeDir(ws.dir) === target) return { conflict: 'self', registered: ws.id ?? null };
  }
  for (const ws of usable) {
    const dir = normalizeDir(ws.dir);
    const isParentOfTarget = dir === '/' ? target !== '/' : target.startsWith(`${dir}/`);
    if (isParentOfTarget) return { conflict: 'parent', registered: ws.id ?? null };
    const isChildOfTarget = target === '/' ? dir !== '/' : dir.startsWith(`${target}/`);
    if (isChildOfTarget) return { conflict: 'child', registered: ws.id ?? null };
  }
  return { conflict: null, registered: null };
}

function resolveReconcileArgs(input = {}, maybeRegistryPath) {
  let opts = {};
  let explicitRegistry = maybeRegistryPath;
  if (typeof input === 'string') {
    opts = { workspacesPath: input, registryPath: maybeRegistryPath };
  } else if (input && typeof input === 'object') {
    opts = input;
    if (explicitRegistry === undefined) explicitRegistry = pickPath(opts, ['registryPath', 'projectsPath', 'projectsFilePath', 'registryFilePath', 'projectsFile', 'registryFile']);
  }
  const workspacesPath = resolveWorkspacesPath(opts, pickPath(opts, ['workspacesPath', 'workspacesFilePath', 'workspacesFile', 'workspacePath', 'wsPath', 'storePath']) || (typeof input === 'string' ? input : undefined));
  const registryPath = typeof explicitRegistry === 'string' && explicitRegistry.trim() !== '' ? explicitRegistry : undefined;
  const writeStoreFn = typeof opts.writeStoreFn === 'function' ? opts.writeStoreFn : writeStoreUnlocked;
  return { opts, workspacesPath, registryPath, writeStoreFn };
}

function* reconcileWorkspacesWithProjectsLockedGen(ctx) {
  const { workspacesPath, registryPath, writeStoreFn } = ctx;
  {
    const store = readStoreUnlocked(workspacesPath);
    let projects = [];
    try {
      const registry = readRegistry(registryPath);
      projects = Array.isArray(registry?.projects) ? registry.projects : [];
    } catch {
      projects = [];
    }
    const existingDirs = new Set(store.workspaces.map((w) => normalizeDir(w.dir)));
    const existingIds = new Set(store.workspaces.map((w) => w.id).filter(Boolean));
    let order = nextOrder(store.workspaces);
    const added = [];
    const created = new Date().toISOString();
    for (const p of projects) {
      if (!p || typeof p.dir !== 'string' || p.dir.trim() === '' || p.dir.includes('\0')) continue;
      const dir = normalizeDir(p.dir);
      if (existingDirs.has(dir)) continue;
      const record = {
        id: generateId(existingIds),
        dir,
        name: basename(dir) || dir,
        kind: 'project',
        pinned: false,
        order,
        createdAt: created,
        kindChangedAt: null,
        baks: [],
      };
      order += 1;
      existingIds.add(record.id);
      existingDirs.add(dir);
      store.workspaces.push(record);
      added.push(record);
    }
    if (added.length > 0 || !existsSync(workspacesPath)) {
      yield () => writeStoreFn(store, workspacesPath);
    }
    return {
      version: 1,
      workspaces: store.workspaces,
      added,
      addedCount: added.length,
    };
  }
}

export function reconcileWorkspacesWithProjects(input = {}, maybeRegistryPath) {
  const ctx = resolveReconcileArgs(input, maybeRegistryPath);
  return withWorkspacesLock(
    () => runGenSync(reconcileWorkspacesWithProjectsLockedGen(ctx)),
    ctx.workspacesPath,
  );
}

export async function reconcileWorkspacesWithProjectsAsync(input = {}, maybeRegistryPath) {
  const ctx = resolveReconcileArgs(input, maybeRegistryPath);
  return withWorkspacesLockAsync(
    () => runGenAsync(reconcileWorkspacesWithProjectsLockedGen(ctx)),
    ctx.workspacesPath,
  );
}

export function preflightWorkspace(input = {}, opts = {}) {
  const payload = input && typeof input === 'object' ? input : {};
  const options = opts && typeof opts === 'object' ? opts : {};
  const hasFolderName = payload.folderName !== undefined && payload.folderName !== null && String(payload.folderName) !== '';
  let candidateRaw = null;

  if (hasFolderName) {
    const folderName = String(payload.folderName);
    if (
      folderName.trim() === ''
      || folderName.includes('/')
      || folderName.includes('\\')
      || folderName.includes('.')
      || folderName.includes('\0')
    ) {
      return { ok: false, error: 'folderName 必须为单段合法目录名', code: 'invalid_path', status: 400 };
    }
    const parentRaw = payload.parent !== undefined && payload.parent !== null && String(payload.parent).trim() !== ''
      ? String(payload.parent)
      : (payload.dir !== undefined && payload.dir !== null && String(payload.dir).trim() !== '' ? String(payload.dir) : '');
    if (!parentRaw || parentRaw.includes('\0')) {
      return { ok: false, error: 'parent 不能为空', code: 'invalid_path', status: 400 };
    }
    candidateRaw = join(resolve(expandHomeDir(parentRaw.trim())), folderName.trim());
  } else if (payload.dir !== undefined && payload.dir !== null && String(payload.dir) !== '') {
    const dirRaw = String(payload.dir);
    if (dirRaw.trim() === '' || dirRaw.includes('\0')) {
      return { ok: false, error: 'dir 不能为空', code: 'invalid_path', status: 400 };
    }
    candidateRaw = dirRaw.trim();
  } else if (payload.parent !== undefined && payload.parent !== null && String(payload.parent) !== '') {
    return { ok: false, error: 'folderName 不能为空', code: 'invalid_path', status: 400 };
  } else {
    return { ok: false, error: 'dir 或 parent+folderName 不能为空', code: 'invalid_path', status: 400 };
  }

  if (typeof candidateRaw !== 'string' || candidateRaw.trim() === '' || candidateRaw.includes('\0')) {
    return { ok: false, error: '路径不能为空', code: 'invalid_path', status: 400 };
  }

  let normalizedDir;
  try {
    normalizedDir = normalizeDir(candidateRaw);
  } catch (e) {
    return { ok: false, error: errorMessage(e), code: 'invalid_path', status: 400 };
  }

  if (isSystemDir(normalizedDir)) {
    return { ok: false, error: `路径 ${normalizedDir} 为系统目录，拒绝使用`, code: 'path_forbidden', status: 403 };
  }

  try {
    const lst = lstatSync(normalizedDir);
    if (lst.isSymbolicLink()) {
      return { ok: false, error: `目标是符号链接，拒绝使用：${normalizedDir}`, code: 'path_forbidden', status: 403 };
    }
  } catch { /* not exists: fine */ }

  const allowed = allowlistForTarget(normalizedDir);
  if (!allowed.ok) {
    return { ok: false, error: allowed.reason || '路径不在允许范围内', code: 'path_forbidden', status: 403 };
  }

  const state = getDirState(normalizedDir);
  if (state.exists && !state.isDirectory) {
    return { ok: false, error: `目标路径已存在且不是目录：${normalizedDir}`, code: 'invalid_path', status: 400 };
  }

  let workspacesList;
  if (Array.isArray(options.workspaces)) workspacesList = options.workspaces;
  else if (options.workspaces && typeof options.workspaces === 'object' && Array.isArray(options.workspaces.workspaces)) workspacesList = options.workspaces.workspaces;
  else if (Array.isArray(options.store?.workspaces)) workspacesList = options.store.workspaces;
  else if (options.store && typeof options.store === 'object' && Array.isArray(options.store.workspaces)) workspacesList = options.store.workspaces;
  else {
    const wsPath = resolveWorkspacesPath(options, pickPath(options, ['workspacesPath', 'workspacesFilePath', 'workspacesFile', 'workspacePath', 'wsPath', 'storePath']));
    workspacesList = readStoreUnlocked(wsPath).workspaces;
  }
  const conflictInfo = detectPathConflict(normalizedDir, workspacesList, options.ignoreId ?? null);

  let hasProjectStructure = false;
  if (state.exists && state.isDirectory) {
    try {
      hasProjectStructure = statSync(join(normalizedDir, 'AGENTS.md')).isFile()
        && statSync(join(normalizedDir, 'ledger', 'roster.md')).isFile();
    } catch {
      hasProjectStructure = false;
    }
  }
  const agentsMdSigned = state.exists && state.isDirectory
    ? isAgentsMdSigned(join(normalizedDir, 'AGENTS.md'))
    : false;

  return {
    ok: true,
    normalizedDir,
    exists: state.exists,
    empty: state.exists ? state.empty : true,
    entries: state.exists ? state.entries : [],
    entryCount: state.exists ? state.entryCount : 0,
    registered: conflictInfo.registered,
    conflict: conflictInfo.conflict,
    hasProjectStructure,
    agentsMdSigned,
    swapOnly: hasProjectStructure,
  };
}

export async function preflightWorkspaceAsync(input = {}, opts = {}) {
  return preflightWorkspace(input, opts);
}

function pathExistsViaLstat(p) {
  try {
    lstatSync(p);
    return true;
  } catch {
    return false;
  }
}

function computeItemStates(targetDir, bakAbsPath, movable) {
  const entries = Array.isArray(movable) ? movable : [];
  const inOriginal = [];
  const inBak = [];
  const missing = [];
  const itemStates = [];
  const itemStateMap = new Map();
  for (const entry of entries) {
    let state;
    if (pathExistsViaLstat(join(targetDir, entry))) {
      state = 'in_original';
      inOriginal.push(entry);
    } else if (bakAbsPath && pathExistsViaLstat(join(bakAbsPath, entry))) {
      state = 'in_bak';
      inBak.push(entry);
    } else {
      state = 'missing';
      missing.push(entry);
    }
    itemStateMap.set(entry, state);
    itemStates.push({ entry, state });
  }
  return { itemStates, itemStateMap, inOriginal, inBak, missing };
}

function validateRefDir(targetDir) {
  const refAbsPath = join(targetDir, 'ref');
  let refStat = null;
  try { refStat = lstatSync(refAbsPath); } catch { refStat = null; }
  if (!refStat) return { ok: true, refExisted: false, refAbsPath };
  const invalid = {
    ok: false,
    refExisted: true,
    refAbsPath,
    status: 403,
    code: 'invalid_ref_dir',
    error: 'ref/ 必须是工作区内的真实目录（拒绝符号链接或非目录）',
  };
  if (refStat.isSymbolicLink() || !refStat.isDirectory()) return invalid;
  try {
    const realTarget = realpathSync(targetDir);
    const realRef = realpathSync(refAbsPath);
    if (realRef !== join(realTarget, 'ref') || !realRef.startsWith(realTarget + sep)) {
      return invalid;
    }
  } catch {
    return invalid;
  }
  return { ok: true, refExisted: true, refAbsPath };
}

function listTopLevelEntries(dir) {
  try {
    return [...readdirSync(dir)].sort();
  } catch {
    return [];
  }
}

function tryRemoveEmptyDir(p) {
  try {
    if (existsSync(p) && readdirSync(p).length === 0) {
      rmdirSync(p);
      return true;
    }
  } catch { /* ignore */ }
  return false;
}

export function normalizeEol(input) {
  if (Buffer.isBuffer(input) || input instanceof Uint8Array) {
    return Buffer.from(input).toString('utf8').replace(/\r\n/g, '\n').replace(/\r/g, '\n');
  }
  return String(input ?? '').replace(/\r\n/g, '\n').replace(/\r/g, '\n');
}

function sha256NormalizedContent(text) {
  return createHash('sha256').update(normalizeEol(text), 'utf8').digest('hex');
}

export function sha256Normalized(input) {
  if (Buffer.isBuffer(input) || input instanceof Uint8Array) {
    return sha256NormalizedContent(Buffer.from(input).toString('utf8'));
  }
  if (typeof input === 'string') {
    try {
      if (!input.includes('\n') && !input.includes('\r') && existsSync(input) && statSync(input).isFile()) {
        return sha256NormalizedContent(readFileSync(input, 'utf8'));
      }
    } catch { /* treat as content below */ }
    return sha256NormalizedContent(input);
  }
  if (input && typeof input === 'object') {
    if (typeof input.content === 'string') return sha256NormalizedContent(input.content);
    if (typeof input.text === 'string') return sha256NormalizedContent(input.text);
    const picked = pickPath(input, ['agentsPath', 'filePath', 'path', 'dir', 'directory']);
    if (picked) return sha256Normalized(picked);
  }
  return sha256NormalizedContent(String(input ?? ''));
}

function normalizeSignatureList(list) {
  if (!Array.isArray(list)) return [];
  const out = [];
  for (const entry of list) {
    if (typeof entry === 'string') {
      const sha256 = entry.trim().toLowerCase();
      if (/^[0-9a-f]{64}$/.test(sha256)) out.push({ sha256, source: 'template' });
    } else if (entry && typeof entry === 'object' && typeof entry.sha256 === 'string') {
      const sha256 = entry.sha256.trim().toLowerCase();
      if (/^[0-9a-f]{64}$/.test(sha256)) {
        out.push({
          sha256,
          source: typeof entry.source === 'string' && entry.source.trim() !== '' ? entry.source.trim() : 'template',
        });
      }
    }
  }
  return out;
}

function normalizeSignatures(raw) {
  return {
    schemaVersion: Number.isFinite(Number(raw?.schemaVersion)) ? Number(raw.schemaVersion) : 1,
    project: normalizeSignatureList(raw?.project),
    chat: normalizeSignatureList(raw?.chat),
  };
}

export function loadAgentsSignatures(input) {
  if (input && typeof input === 'object' && !Array.isArray(input)
    && (Array.isArray(input.project) || Array.isArray(input.chat))) {
    return normalizeSignatures(input);
  }
  let targetPath = join(TPL, 'agents-signatures.json');
  if (typeof input === 'string' && input.trim() !== '') {
    targetPath = resolve(input.trim());
  } else if (input && typeof input === 'object') {
    const picked = pickPath(input, [
      'signaturesPath', 'agentsSignaturesPath', 'path', 'filePath', 'file', 'signaturesFile',
    ]);
    if (picked) targetPath = resolve(picked);
  }
  try {
    return normalizeSignatures(JSON.parse(readFileSync(targetPath, 'utf8')));
  } catch {
    return { schemaVersion: 1, project: [], chat: [] };
  }
}

function signaturesFromInput(input) {
  if (!input) return loadAgentsSignatures();
  if (input instanceof Set) {
    return normalizeSignatures({ project: [...input], chat: [] });
  }
  if (Array.isArray(input)) {
    return normalizeSignatures({ project: input, chat: [] });
  }
  if (typeof input === 'object' && (Array.isArray(input.project) || Array.isArray(input.chat))) {
    return normalizeSignatures(input);
  }
  return loadAgentsSignatures(input);
}

function resolveAgentsContentText(input) {
  if (Buffer.isBuffer(input) || input instanceof Uint8Array) {
    return Buffer.from(input).toString('utf8');
  }
  if (typeof input === 'string') {
    try {
      if (existsSync(input)) {
        const st = statSync(input);
        if (st.isDirectory()) {
          const filePath = join(input, 'AGENTS.md');
          return existsSync(filePath) ? readFileSync(filePath, 'utf8') : null;
        }
        if (st.isFile()) return readFileSync(input, 'utf8');
      }
    } catch { /* fall through to content interpretation */ }
    return input;
  }
  if (input && typeof input === 'object') {
    const picked = pickPath(input, ['agentsPath', 'filePath', 'path', 'dir', 'directory']);
    if (picked) return resolveAgentsContentText(picked);
    if (typeof input.content === 'string') return input.content;
    if (typeof input.text === 'string') return input.text;
  }
  return null;
}

export function isAgentsMdSigned(input, signaturesInput) {
  let contentText = null;
  try {
    contentText = resolveAgentsContentText(input);
  } catch {
    return false;
  }
  if (contentText === null) return false;
  const hash = sha256NormalizedContent(contentText);
  const signatures = signaturesFromInput(signaturesInput);
  return signatures.project.some((e) => e.sha256 === hash)
    || signatures.chat.some((e) => e.sha256 === hash);
}

const CHAT_AGENTS_HEADER = '> ⚠ 本工作区当前为**聊天模式**。以下内容只在做项目时才用到，**无需预读**；只有 human 交代的任务需要时才按需查阅。聊天模式说明见 `.agents/skills/codinghub-chat/SKILL.md`。\n\n';
const CHAT_AGENTS_FALLBACK = '# 工作区说明（纯聊天模式 · AGENTS.md）\n\n本工作区为纯聊天模式：\n- 不要主动通读 `ledger/`、`work/`、`.agents/skills/` 等项目文件；\n- 按 human 的具体指示，按需读取相关内容；\n- 需要调研时可以使用 skill。\n';

export function getChatAgentsMdContent() {
  try {
    const chatPath = join(TPL, 'AGENTS.chat.md');
    if (existsSync(chatPath)) return readFileSync(chatPath, 'utf8');
  } catch { /* fall back to header + derived project content below */ }
  try {
    return CHAT_AGENTS_HEADER + deriveAgentsMd();
  } catch { /* last resort: embedded short template */ }
  return CHAT_AGENTS_FALLBACK;
}

export function getProjectAgentsMdContent(input) {
  if (typeof input === 'string' && input.trim() !== '') return deriveAgentsMd(input);
  if (input && typeof input === 'object') {
    const picked = pickPath(input, ['sourcePath', 'path', 'filePath', 'source']);
    if (picked) return deriveAgentsMd(picked);
  }
  return deriveAgentsMd();
}

function readBufferIfFile(filePath) {
  try {
    if (!statSync(filePath).isFile()) return null;
    return readFileSync(filePath);
  } catch {
    return null;
  }
}

function getAgentsSignatureInfo(dir) {
  const agentsPath = join(dir, 'AGENTS.md');
  const buffer = readBufferIfFile(agentsPath);
  if (!buffer) {
    return {
      exists: false, hash: null, signed: false, agentsMdSigned: false, projectSigned: false, chatSigned: false,
    };
  }
  const hash = sha256NormalizedContent(buffer.toString('utf8'));
  const signatures = loadAgentsSignatures();
  const projectSigned = signatures.project.some((e) => e.sha256 === hash);
  const chatSigned = signatures.chat.some((e) => e.sha256 === hash);
  return {
    exists: true,
    hash,
    signed: projectSigned || chatSigned,
    agentsMdSigned: projectSigned || chatSigned,
    projectSigned,
    chatSigned,
  };
}

function hasProjectStructureForDir(dir) {
  try {
    return statSync(join(dir, 'AGENTS.md')).isFile()
      && statSync(join(dir, 'ledger', 'roster.md')).isFile();
  } catch {
    return false;
  }
}

function hasRosterForDir(dir) {
  try {
    return statSync(join(dir, 'ledger', 'roster.md')).isFile();
  } catch {
    return false;
  }
}

function collectSkillTree(rootAbs) {
  let rootStat = null;
  try { rootStat = lstatSync(rootAbs); } catch { return null; }
  const files = new Map();
  const readLinkTarget = (p) => {
    try { return readlinkSync(p); } catch { return ''; }
  };
  const walk = (curAbs, relBase) => {
    const dirents = [...readdirSync(curAbs, { withFileTypes: true })]
      .sort((a, b) => (a.name < b.name ? -1 : a.name > b.name ? 1 : 0));
    for (const ent of dirents) {
      const full = join(curAbs, ent.name);
      const rel = relBase ? `${relBase}/${ent.name}` : ent.name;
      let lst = null;
      try { lst = lstatSync(full); } catch { continue; }
      if (lst.isSymbolicLink()) files.set(rel, `\u0000symlink:${readLinkTarget(full)}`);
      else if (lst.isDirectory()) walk(full, rel);
      else if (lst.isFile()) files.set(rel, normalizeEol(readFileSync(full, 'utf8')));
      else files.set(rel, '\u0000other');
    }
  };
  if (rootStat.isSymbolicLink()) {
    files.set('', `\u0000symlink:${readLinkTarget(rootAbs)}`);
    return files;
  }
  if (rootStat.isFile()) {
    files.set('', normalizeEol(readFileSync(rootAbs, 'utf8')));
    return files;
  }
  if (!rootStat.isDirectory()) return null;
  walk(rootAbs, '');
  return files;
}

function skillTreesEqual(a, b) {
  if (!a || !b || a.size !== b.size) return false;
  for (const [key, val] of a) {
    if (b.get(key) !== val) return false;
  }
  return true;
}

function findTemplateSkillDir(name) {
  if (typeof name !== 'string' || !name || name.includes('/') || name.includes('\\') || name === '.' || name === '..') return null;
  for (const base of [join(TPL, 'skills'), join(TPL, 'm', 'skills')]) {
    const cand = join(base, name);
    try {
      if (statSync(cand).isDirectory()) return cand;
    } catch { /* try next candidate */ }
  }
  return null;
}

function copySkillTree(srcAbs, dstAbs) {
  mkdirSync(dstAbs, { recursive: true });
  const dirents = [...readdirSync(srcAbs, { withFileTypes: true })]
    .sort((a, b) => (a.name < b.name ? -1 : a.name > b.name ? 1 : 0));
  for (const ent of dirents) {
    const src = join(srcAbs, ent.name);
    const dst = join(dstAbs, ent.name);
    let lst = null;
    try { lst = lstatSync(src); } catch { continue; }
    if (lst.isDirectory()) copySkillTree(src, dst);
    else if (lst.isFile() || lst.isSymbolicLink()) writeFileSync(dst, readFileSync(src));
  }
}

function snapshotSkillTree(rootAbs) {
  let lst = null;
  try { lst = lstatSync(rootAbs); } catch { return null; }
  if (lst.isFile() || lst.isSymbolicLink()) {
    try {
      return { isFile: true, buffer: readFileSync(rootAbs) };
    } catch {
      return { isFile: true, buffer: Buffer.alloc(0) };
    }
  }
  if (!lst.isDirectory()) return null;
  const files = new Map();
  const walk = (curAbs, relBase) => {
    const dirents = [...readdirSync(curAbs, { withFileTypes: true })]
      .sort((a, b) => (a.name < b.name ? -1 : a.name > b.name ? 1 : 0));
    for (const ent of dirents) {
      const full = join(curAbs, ent.name);
      const rel = relBase ? `${relBase}/${ent.name}` : ent.name;
      let entStat = null;
      try { entStat = lstatSync(full); } catch { continue; }
      if (entStat.isDirectory()) walk(full, rel);
      else if (entStat.isFile() || entStat.isSymbolicLink()) files.set(rel, readFileSync(full));
    }
  };
  walk(rootAbs, '');
  return { isFile: false, files };
}

function restoreSkillTreeSnapshot(rootAbs, snapshot) {
  if (!snapshot) return;
  try { rmSync(rootAbs, { recursive: true, force: true }); } catch { /* ignore */ }
  if (snapshot.isFile) {
    mkdirSync(dirname(rootAbs), { recursive: true });
    writeFileSync(rootAbs, snapshot.buffer);
    return;
  }
  mkdirSync(rootAbs, { recursive: true });
  for (const [rel, buf] of snapshot.files) {
    const dest = join(rootAbs, ...rel.split('/'));
    mkdirSync(dirname(dest), { recursive: true });
    writeFileSync(dest, buf);
  }
}

function replaceSkillDirFromTemplate(srcAbs, dstAbs) {
  rmSync(dstAbs, { recursive: true, force: true });
  copySkillTree(srcAbs, dstAbs);
}

function desiredProjectSkillNames(targetDir) {
  const positions = new Set(['leader']);
  try {
    const { members } = parseRosterForWorkspace(targetDir);
    for (const m of members || []) {
      const raw = String(m?.position || m?.role || m?.name || '').trim();
      if (!raw || raw === 'human') continue;
      if (raw === 'leader' || raw === 'supervisor' || raw === 'verifier') positions.add(raw);
      else if (/^supervisor\d*$/.test(raw)) positions.add('supervisor');
      else if (/^leader\d*$/.test(raw)) positions.add('leader');
      else if (/^verifier\d*$/.test(raw)) positions.add('verifier');
    }
  } catch { /* roster 解析异常：保底仅 leader */ }
  const ordered = ['codinghub-discipline'];
  for (const pos of ['leader', 'supervisor', 'verifier']) {
    if (positions.has(pos)) ordered.push(`codinghub-${pos}`);
  }
  return ordered;
}

function templateSkillDirForProjectSkill(name) {
  if (name === 'codinghub-discipline') return join(TPL, 'skills', 'codinghub-discipline');
  return join(TPL, 'm', 'skills', name);
}

export function swapAgentsAndClaudeMd(dir, targetKind, opts = {}) {
  const options = opts && typeof opts === 'object' ? opts : {};
  const renameFn = typeof options.renameFn === 'function'
    ? options.renameFn
    : (typeof options.rename === 'function' ? options.rename : renameSync);
  const noopRollback = () => ({ ok: true, rolledBack: true });
  if (typeof dir !== 'string' || dir.trim() === '' || dir.includes('\0')) {
    return {
      ok: false, status: 400, code: 'invalid_path', error: 'dir 不能为空',
      bakRelPath: null, bakAbsPath: null, agentsMdSigned: false, claudeMdSwapped: false, rollback: noopRollback,
    };
  }
  if (targetKind !== 'chat' && targetKind !== 'project') {
    return {
      ok: false, status: 400, code: 'invalid_kind', error: 'kind 必须为 chat 或 project',
      bakRelPath: null, bakAbsPath: null, agentsMdSigned: false, claudeMdSwapped: false, rollback: noopRollback,
    };
  }
  const targetDir = normalizeDir(dir);
  let targetContent;
  try {
    targetContent = targetKind === 'chat' ? getChatAgentsMdContent() : getProjectAgentsMdContent();
  } catch (e) {
    return {
      ok: false, status: 500, code: 'swap_failed', error: errorMessage(e),
      bakRelPath: null, bakAbsPath: null, agentsMdSigned: false, claudeMdSwapped: false, rollback: noopRollback,
    };
  }
  let standardClaude = '@AGENTS.md\n';
  try {
    const claudeTemplatePath = join(TPL, 'CLAUDE.md');
    if (existsSync(claudeTemplatePath)) standardClaude = readFileSync(claudeTemplatePath, 'utf8');
  } catch { /* keep fallback standard */ }

  const agentsPath = join(targetDir, 'AGENTS.md');
  const claudePath = join(targetDir, 'CLAUDE.md');
  const refAbsPath = join(targetDir, 'ref');
  let refExistedBefore = false;
  try { lstatSync(refAbsPath); refExistedBefore = true; } catch { refExistedBefore = false; }

  const agentsExisted = pathExistsViaLstat(agentsPath);
  const claudeExisted = pathExistsViaLstat(claudePath);
  const agentsOriginal = agentsExisted ? readBufferIfFile(agentsPath) : null;
  const claudeOriginal = claudeExisted ? readBufferIfFile(claudePath) : null;
  const agentsOriginalText = agentsOriginal ? agentsOriginal.toString('utf8') : null;
  const claudeOriginalText = claudeOriginal ? claudeOriginal.toString('utf8') : null;

  const signatures = loadAgentsSignatures();
  const agentsHash = agentsOriginalText !== null ? sha256NormalizedContent(agentsOriginalText) : null;
  const agentsMdSigned = agentsHash !== null
    && (signatures.project.some((e) => e.sha256 === agentsHash)
      || signatures.chat.some((e) => e.sha256 === agentsHash));

  const agentsNeedsChange = !agentsExisted
    || agentsOriginalText === null
    || normalizeEol(agentsOriginalText) !== normalizeEol(targetContent);
  const claudeConforming = claudeExisted && claudeOriginalText !== null
    && (normalizeEol(claudeOriginalText) === normalizeEol(standardClaude)
      || claudeOriginalText.trim() === '@AGENTS.md');
  const claudeNeedsChange = !claudeExisted || !claudeConforming;

  let bakAbsPath = null;
  let bakRelPath = null;
  let agentsMovedToBak = false;
  let claudeMovedToBak = false;
  let claudeMdSwapped = false;
  let dirCreated = false;
  let rollbackDone = false;
  const skillsDirAbs = join(targetDir, '.agents', 'skills');
  const agentsDirAbs = join(targetDir, '.agents');
  const skillsDirExistedBefore = pathExistsViaLstat(skillsDirAbs);
  const agentsDirExistedBefore = pathExistsViaLstat(agentsDirAbs);
  const skillsDeletedIdentical = [];
  const skillsMovedToBak = [];
  const skillsLaid = [];
  let skillsBakDirAbs = null;
  let chatSkillInstalled = false;
  let removedChatSnapshot = null;

  const rollback = () => {
    if (rollbackDone) return { ok: true, rolledBack: true };
    rollbackDone = true;
    const errors = [];
    const restoreFile = (filePath, existed, originalBuffer, movedToBak, bakName) => {
      try {
        if (movedToBak && bakAbsPath) {
          const bakFile = join(bakAbsPath, bakName);
          if (pathExistsViaLstat(bakFile)) {
            let restoredFromBak = false;
            try {
              if (pathExistsViaLstat(filePath)) rmSync(filePath, { recursive: true, force: true });
              renameFn(bakFile, filePath);
              restoredFromBak = true;
            } catch (e) {
              if (!originalBuffer) {
                errors.push({ entry: bakName, error: errorMessage(e) });
                return;
              }
            }
            if (restoredFromBak) return;
          }
        }
        if (!existed) {
          if (pathExistsViaLstat(filePath)) {
            try {
              if (statSync(filePath).isFile()) unlinkSync(filePath);
              else rmSync(filePath, { recursive: true, force: true });
            } catch (e) {
              errors.push({ entry: bakName, error: errorMessage(e) });
            }
          }
          return;
        }
        if (originalBuffer) {
          writeFileSync(filePath, originalBuffer);
        } else if (movedToBak) {
          errors.push({ entry: bakName, error: '原始文件不可恢复' });
        }
      } catch (e) {
        errors.push({ entry: bakName, error: errorMessage(e) });
      }
    };
    restoreFile(agentsPath, agentsExisted, agentsOriginal, agentsMovedToBak, 'AGENTS.md');
    restoreFile(claudePath, claudeExisted, claudeOriginal, claudeMovedToBak, 'CLAUDE.md');
    // skill 回滚（须在 bak 清理前完成：移入 bak 的自定义 skill 从 bak 移回原位）
    try {
      const restoreMovedSkills = () => {
        for (const name of [...skillsMovedToBak].reverse()) {
          const bakDest = bakAbsPath ? join(bakAbsPath, '.agents', 'skills', name) : null;
          const dest = join(skillsDirAbs, name);
          try {
            if (bakDest && pathExistsViaLstat(bakDest)) {
              if (pathExistsViaLstat(dest)) rmSync(dest, { recursive: true, force: true });
              mkdirSync(skillsDirAbs, { recursive: true });
              renameFn(bakDest, dest);
            }
          } catch (e) {
            errors.push({ entry: name, error: errorMessage(e) });
          }
        }
      };
      const restoreDeletedSkills = () => {
        for (const name of [...skillsDeletedIdentical].reverse()) {
          const dest = join(skillsDirAbs, name);
          const tpl = findTemplateSkillDir(name);
          try {
            if (!tpl) continue;
            if (pathExistsViaLstat(dest)) rmSync(dest, { recursive: true, force: true });
            mkdirSync(skillsDirAbs, { recursive: true });
            copySkillTree(tpl, dest);
          } catch (e) {
            errors.push({ entry: name, error: errorMessage(e) });
          }
        }
      };
      if (targetKind === 'chat') {
        if (chatSkillInstalled
          && !skillsMovedToBak.includes('codinghub-chat')
          && !skillsDeletedIdentical.includes('codinghub-chat')) {
          try {
            const chatDest = join(skillsDirAbs, 'codinghub-chat');
            if (pathExistsViaLstat(chatDest)) rmSync(chatDest, { recursive: true, force: true });
          } catch (e) {
            errors.push({ entry: 'codinghub-chat', error: errorMessage(e) });
          }
        }
        restoreMovedSkills();
        restoreDeletedSkills();
        if (removedChatSnapshot) {
          try {
            restoreSkillTreeSnapshot(join(skillsDirAbs, 'codinghub-chat'), removedChatSnapshot);
          } catch (e) {
            errors.push({ entry: 'codinghub-chat', error: errorMessage(e) });
          }
        }
      } else {
        for (const laid of [...skillsLaid].reverse()) {
          const dest = join(skillsDirAbs, laid.name);
          try {
            if (laid.snapshot) restoreSkillTreeSnapshot(dest, laid.snapshot);
            else if (pathExistsViaLstat(dest)) rmSync(dest, { recursive: true, force: true });
          } catch (e) {
            errors.push({ entry: laid.name, error: errorMessage(e) });
          }
        }
        if (removedChatSnapshot) {
          try {
            restoreSkillTreeSnapshot(join(skillsDirAbs, 'codinghub-chat'), removedChatSnapshot);
          } catch (e) {
            errors.push({ entry: 'codinghub-chat', error: errorMessage(e) });
          }
        }
      }
      if (bakAbsPath && skillsBakDirAbs) {
        tryRemoveEmptyDir(skillsBakDirAbs);
        tryRemoveEmptyDir(join(bakAbsPath, '.agents'));
      }
      if (!skillsDirExistedBefore) tryRemoveEmptyDir(skillsDirAbs);
      if (!agentsDirExistedBefore) tryRemoveEmptyDir(agentsDirAbs);
    } catch (e) {
      errors.push({ entry: null, error: errorMessage(e) });
    }
    if (bakAbsPath) tryRemoveEmptyDir(bakAbsPath);
    if (!refExistedBefore) tryRemoveEmptyDir(refAbsPath);
    if (dirCreated) tryRemoveEmptyDir(targetDir);
    return errors.length === 0
      ? { ok: true, rolledBack: true }
      : { ok: false, rolledBack: false, errors, rollbackErrors: errors };
  };

  const ensureBak = () => {
    if (bakAbsPath) return { ok: true };
    const check = validateRefDir(targetDir);
    if (!check.ok) return { ok: false, status: 403, code: 'invalid_ref_dir', error: check.error };
    const now = resolveNow(options);
    const baseName = `bak-${formatBakTimestampFromOpts(options, now)}`;
    let bakName = baseName;
    let suffix = 2;
    while (existsSync(join(refAbsPath, bakName))) {
      bakName = `${baseName}-${suffix}`;
      suffix += 1;
    }
    bakAbsPath = join(refAbsPath, bakName);
    bakRelPath = `ref/${bakName}`;
    mkdirSync(bakAbsPath, { recursive: true });
    return { ok: true };
  };

  const applySkillsForTarget = () => {
    if (targetKind === 'chat') {
      let entries = [];
      if (pathExistsViaLstat(skillsDirAbs)) {
        if (!statSync(skillsDirAbs).isDirectory()) throw new Error('.agents/skills 必须是目录');
        entries = [...readdirSync(skillsDirAbs)].sort();
      }
      for (const name of entries) {
        if (name === 'codinghub-chat') continue;
        const src = join(skillsDirAbs, name);
        const tpl = findTemplateSkillDir(name);
        const identical = tpl ? skillTreesEqual(collectSkillTree(src), collectSkillTree(tpl)) : false;
        if (identical) {
          skillsDeletedIdentical.push(name);
          rmSync(src, { recursive: true, force: true });
        } else {
          const bakCheck = ensureBak();
          if (!bakCheck.ok) {
            const err = new Error(bakCheck.error);
            err.status = bakCheck.status;
            err.code = bakCheck.code;
            throw err;
          }
          skillsBakDirAbs = join(bakAbsPath, '.agents', 'skills');
          mkdirSync(skillsBakDirAbs, { recursive: true });
          skillsMovedToBak.push(name);
          renameFn(src, join(skillsBakDirAbs, name));
        }
      }
      const chatTpl = join(TPL, 'skills', 'codinghub-chat');
      if (!existsSync(chatTpl) || !statSync(chatTpl).isDirectory()) {
        throw new Error('聊天模板 skill 不存在: codinghub-chat');
      }
      const preExistingChatDest = join(skillsDirAbs, 'codinghub-chat');
      if (pathExistsViaLstat(preExistingChatDest)) {
        removedChatSnapshot = snapshotSkillTree(preExistingChatDest);
      }
      chatSkillInstalled = true;
      mkdirSync(skillsDirAbs, { recursive: true });
      replaceSkillDirFromTemplate(chatTpl, join(skillsDirAbs, 'codinghub-chat'));
      return;
    }
    const chatDest = join(skillsDirAbs, 'codinghub-chat');
    if (pathExistsViaLstat(chatDest)) {
      removedChatSnapshot = snapshotSkillTree(chatDest);
      rmSync(chatDest, { recursive: true, force: true });
    }
    for (const name of desiredProjectSkillNames(targetDir)) {
      const tpl = templateSkillDirForProjectSkill(name);
      if (!existsSync(tpl) || !statSync(tpl).isDirectory()) {
        throw new Error(`项目模板 skill 不存在: ${name}`);
      }
      const dest = join(skillsDirAbs, name);
      const existedBefore = pathExistsViaLstat(dest);
      const snapshot = existedBefore ? snapshotSkillTree(dest) : null;
      skillsLaid.push({ name, existedBefore, snapshot });
      mkdirSync(skillsDirAbs, { recursive: true });
      replaceSkillDirFromTemplate(tpl, dest);
    }
  };

  try {
    if (!pathExistsViaLstat(targetDir)) {
      mkdirSync(targetDir, { recursive: true });
      dirCreated = true;
    }
    if (agentsNeedsChange) {
      if (agentsExisted && !agentsMdSigned) {
        const bakCheck = ensureBak();
        if (!bakCheck.ok) {
          return {
            ok: false, status: bakCheck.status, code: bakCheck.code, error: bakCheck.error,
            bakRelPath: null, bakAbsPath: null, agentsMdSigned, claudeMdSwapped: false, rollback,
          };
        }
        renameFn(agentsPath, join(bakAbsPath, 'AGENTS.md'));
        agentsMovedToBak = true;
      }
      writeFileSync(agentsPath, targetContent, 'utf8');
    }
    if (claudeNeedsChange) {
      if (claudeExisted) {
        const bakCheck = ensureBak();
        if (!bakCheck.ok) {
          const rb = rollback();
          return {
            ok: false, status: bakCheck.status, code: bakCheck.code, error: bakCheck.error,
            bakRelPath: bakRelPath || null, bakAbsPath: bakAbsPath || null,
            agentsMdSigned, claudeMdSwapped: false, rolledBack: rb.rolledBack === true, rollback,
          };
        }
        renameFn(claudePath, join(bakAbsPath, 'CLAUDE.md'));
        claudeMovedToBak = true;
      }
      writeFileSync(claudePath, standardClaude, 'utf8');
      claudeMdSwapped = true;
    }
    applySkillsForTarget();
    return {
      ok: true,
      bakRelPath,
      bakAbsPath,
      agentsMdSigned,
      claudeMdSwapped,
      rollback,
    };
  } catch (e) {
    const rb = rollback();
    const hasStatus = Number.isFinite(e?.status);
    return {
      ok: false,
      status: hasStatus ? e.status : 500,
      code: hasStatus && typeof e?.code === 'string' ? e.code : 'swap_failed',
      error: errorMessage(e),
      bakRelPath, bakAbsPath, agentsMdSigned,
      claudeMdSwapped: claudeMdSwapped || claudeMovedToBak,
      rolledBack: rb.rolledBack === true, rollback,
    };
  }
}

export function restoreFromBakAndCleanup(dir, opts = {}) {
  const options = opts && typeof opts === 'object' ? opts : {};
  const errors = [];
  if (typeof dir !== 'string' || dir.trim() === '' || dir.includes('\0')) {
    return {
      ok: false,
      rolledBack: false,
      itemStates: [],
      itemStateMap: new Map(),
      inOriginal: [],
      inBak: [],
      missing: [],
      errors: [{ entry: null, error: 'dir 不能为空' }],
      rollbackErrors: [{ entry: null, error: 'dir 不能为空' }],
    };
  }
  const targetDir = normalizeDir(dir);
  const renameFn = typeof options.renameFn === 'function' ? options.renameFn : renameSync;
  let bakAbsPath = null;
  if (typeof options.bakAbsPath === 'string' && options.bakAbsPath.trim() !== '') {
    bakAbsPath = resolve(options.bakAbsPath.trim());
  } else if (typeof options.bakRelPath === 'string' && options.bakRelPath.trim() !== '') {
    bakAbsPath = join(targetDir, options.bakRelPath.trim());
  }
  const moved = Array.isArray(options.moved)
    ? [...options.moved]
    : (bakAbsPath ? listTopLevelEntries(bakAbsPath) : []);
  const createdPaths = Array.isArray(options.createdPaths) ? options.createdPaths : [];
  const refAbsPath = join(targetDir, 'ref');
  let refExisted = options.refExisted === true;
  if (options.refExisted === undefined) {
    // 调用方未声明时以当前 ref 是否存在兜底（搬家后 ref 必存在，故主要用于直调场景）。
    refExisted = pathExistsViaLstat(refAbsPath) && moved.length === 0 ? false : refExisted;
  }

  // 1. 清除本次初始化半套结构（绝不误删 ref/，也不动工作区外路径）。
  for (const cp of createdPaths) {
    if (typeof cp !== 'string' || cp.trim() === '' || cp.includes('\0')) continue;
    const rel = cp.trim();
    if (rel === 'ref' || rel.startsWith('ref/') || rel.startsWith('ref\\')) continue;
    const abs = resolve(targetDir, rel);
    if (abs === targetDir) continue;
    if (!abs.startsWith(targetDir + sep)) continue;
    try {
      rmSync(abs, { recursive: true, force: true });
    } catch (e) {
      errors.push({ entry: rel, error: errorMessage(e) });
    }
  }

  // 2. 登记已写入时撤销：unregisterProject 幂等（未登记为无操作），
  // 默认执行以满足直调场景；内部补偿已自行撤销/重登记时显式传 registered:false 关闭。
  const shouldUnregister = options.registered !== false
    && options.unregister !== false
    && options.shouldUnregister !== false;
  if (shouldUnregister) {
    try {
      const fn = typeof options.unregisterProjectFn === 'function'
        ? options.unregisterProjectFn
        : (typeof options.unregisterFn === 'function' ? options.unregisterFn : unregisterProject);
      fn(targetDir, options.registryPath);
    } catch (e) {
      errors.push({ entry: null, error: errorMessage(e) });
    }
  }

  // 3. bak 内条目逐项移回原位。
  if (bakAbsPath && moved.length > 0) {
    try { mkdirSync(targetDir, { recursive: true }); } catch (e) {
      errors.push({ entry: null, error: errorMessage(e) });
    }
    for (const entry of [...moved].reverse()) {
      if (typeof entry !== 'string' || entry === '' || entry === 'ref') continue;
      const src = join(bakAbsPath, entry);
      const dst = join(targetDir, entry);
      if (!pathExistsViaLstat(src)) continue;
      if (pathExistsViaLstat(dst)) {
        errors.push({ entry, error: `目标已存在，无法移回: ${entry}` });
        continue;
      }
      try {
        renameFn(src, dst);
      } catch (e) {
        errors.push({ entry, error: errorMessage(e) });
      }
    }
  }

  // 4. 清理空 bak / 空 ref（原本不存在时）。
  if (bakAbsPath) tryRemoveEmptyDir(bakAbsPath);
  if (!refExisted) tryRemoveEmptyDir(refAbsPath);

  // 5. 本次创建的空工作区目录清理。
  const createdDirOpt = options.createdDir;
  let createdDirPath = null;
  if (createdDirOpt === true) createdDirPath = targetDir;
  else if (typeof createdDirOpt === 'string' && createdDirOpt.trim() !== '') {
    createdDirPath = resolve(createdDirOpt.trim());
  }
  if (createdDirPath) tryRemoveEmptyDir(createdDirPath);

  const states = computeItemStates(targetDir, bakAbsPath, moved);
  const rolledBack = errors.length === 0
    && states.missing.length === 0
    && states.inBak.length === 0;
  return {
    ok: rolledBack,
    rolledBack,
    itemStates: states.itemStates,
    itemStateMap: states.itemStateMap,
    inOriginal: states.inOriginal,
    inBak: states.inBak,
    missing: states.missing,
    moved,
    bakAbsPath,
    bakRelPath: typeof options.bakRelPath === 'string' ? options.bakRelPath : null,
    errors,
    rollbackErrors: errors,
  };
}

export async function restoreFromBakAndCleanupAsync(dir, opts = {}) {
  const options = opts && typeof opts === 'object' ? opts : {};
  const errors = [];
  if (typeof dir !== 'string' || dir.trim() === '' || dir.includes('\0')) {
    return {
      ok: false,
      rolledBack: false,
      itemStates: [],
      itemStateMap: new Map(),
      inOriginal: [],
      inBak: [],
      missing: [],
      errors: [{ entry: null, error: 'dir 不能为空' }],
      rollbackErrors: [{ entry: null, error: 'dir 不能为空' }],
    };
  }
  const targetDir = normalizeDir(dir);
  const renameFn = typeof options.renameFn === 'function' ? options.renameFn : renameSync;
  let bakAbsPath = null;
  if (typeof options.bakAbsPath === 'string' && options.bakAbsPath.trim() !== '') {
    bakAbsPath = resolve(options.bakAbsPath.trim());
  } else if (typeof options.bakRelPath === 'string' && options.bakRelPath.trim() !== '') {
    bakAbsPath = join(targetDir, options.bakRelPath.trim());
  }
  const moved = Array.isArray(options.moved)
    ? [...options.moved]
    : (bakAbsPath ? listTopLevelEntries(bakAbsPath) : []);
  const createdPaths = Array.isArray(options.createdPaths) ? options.createdPaths : [];
  const refAbsPath = join(targetDir, 'ref');
  let refExisted = options.refExisted === true;
  if (options.refExisted === undefined) {
    refExisted = pathExistsViaLstat(refAbsPath) && moved.length === 0 ? false : refExisted;
  }
  for (const cp of createdPaths) {
    if (typeof cp !== 'string' || cp.trim() === '' || cp.includes('\0')) continue;
    const rel = cp.trim();
    if (rel === 'ref' || rel.startsWith('ref/') || rel.startsWith('ref\\')) continue;
    const abs = resolve(targetDir, rel);
    if (abs === targetDir) continue;
    if (!abs.startsWith(targetDir + sep)) continue;
    try {
      rmSync(abs, { recursive: true, force: true });
    } catch (e) {
      errors.push({ entry: rel, error: errorMessage(e) });
    }
  }
  const shouldUnregister = options.registered !== false
    && options.unregister !== false
    && options.shouldUnregister !== false;
  if (shouldUnregister) {
    try {
      const fn = typeof options.unregisterProjectFn === 'function'
        ? options.unregisterProjectFn
        : (typeof options.unregisterFn === 'function' ? options.unregisterFn : unregisterProjectAsync);
      await fn(targetDir, options.registryPath);
    } catch (e) {
      errors.push({ entry: null, error: errorMessage(e) });
    }
  }
  if (bakAbsPath && moved.length > 0) {
    try { mkdirSync(targetDir, { recursive: true }); } catch (e) {
      errors.push({ entry: null, error: errorMessage(e) });
    }
    for (const entry of [...moved].reverse()) {
      if (typeof entry !== 'string' || entry === '' || entry === 'ref') continue;
      const src = join(bakAbsPath, entry);
      const dst = join(targetDir, entry);
      if (!pathExistsViaLstat(src)) continue;
      if (pathExistsViaLstat(dst)) {
        errors.push({ entry, error: `目标已存在，无法移回: ${entry}` });
        continue;
      }
      try {
        renameFn(src, dst);
      } catch (e) {
        errors.push({ entry, error: errorMessage(e) });
      }
    }
  }
  if (bakAbsPath) tryRemoveEmptyDir(bakAbsPath);
  if (!refExisted) tryRemoveEmptyDir(refAbsPath);
  const createdDirOpt = options.createdDir;
  let createdDirPath = null;
  if (createdDirOpt === true) createdDirPath = targetDir;
  else if (typeof createdDirOpt === 'string' && createdDirOpt.trim() !== '') {
    createdDirPath = resolve(createdDirOpt.trim());
  }
  if (createdDirPath) tryRemoveEmptyDir(createdDirPath);
  const states = computeItemStates(targetDir, bakAbsPath, moved);
  const rolledBack = errors.length === 0
    && states.missing.length === 0
    && states.inBak.length === 0;
  return {
    ok: rolledBack,
    rolledBack,
    itemStates: states.itemStates,
    itemStateMap: states.itemStateMap,
    inOriginal: states.inOriginal,
    inBak: states.inBak,
    missing: states.missing,
    moved,
    bakAbsPath,
    bakRelPath: typeof options.bakRelPath === 'string' ? options.bakRelPath : null,
    errors,
    rollbackErrors: errors,
  };
}

export function moveContentsToBak(dir, opts = {}) {
  const options = opts && typeof opts === 'object' ? opts : {};
  const renameFn = typeof options.renameFn === 'function'
    ? options.renameFn
    : (typeof options.rename === 'function' ? options.rename : renameSync);
  if (typeof dir !== 'string' || dir.trim() === '' || dir.includes('\0')) {
    return {
      ok: true, moved: [], bakRelPath: null, bakAbsPath: null, rolledBack: true,
      itemStates: [], itemStateMap: new Map(), inOriginal: [], inBak: [], missing: [],
    };
  }
  const targetDir = normalizeDir(dir);
  let isDirectory = false;
  try { isDirectory = statSync(targetDir).isDirectory(); } catch { isDirectory = false; }
  if (!isDirectory) {
    return {
      ok: true, moved: [], bakRelPath: null, bakAbsPath: null, rolledBack: true,
      itemStates: [], itemStateMap: new Map(), inOriginal: [], inBak: [], missing: [],
    };
  }
  let allEntries = [];
  try { allEntries = readdirSync(targetDir); } catch {
    return {
      ok: true, moved: [], bakRelPath: null, bakAbsPath: null, rolledBack: true,
      itemStates: [], itemStateMap: new Map(), inOriginal: [], inBak: [], missing: [],
    };
  }
  const movable = [...allEntries].sort().filter((e) => e !== 'ref');
  const refCheck = validateRefDir(targetDir);
  const refAbsPath = refCheck.refAbsPath;
  const refExisted = refCheck.refExisted;
  if (!refCheck.ok) {
    const states = computeItemStates(targetDir, null, movable);
    return {
      ok: false,
      status: 403,
      code: 'invalid_ref_dir',
      error: refCheck.error,
      moved: [],
      bakRelPath: null,
      bakAbsPath: null,
      rolledBack: true,
      itemStates: states.itemStates,
      itemStateMap: states.itemStateMap,
      inOriginal: states.inOriginal,
      inBak: states.inBak,
      missing: states.missing,
    };
  }
  if (movable.length === 0) {
    return {
      ok: true, moved: [], bakRelPath: null, bakAbsPath: null, rolledBack: true,
      itemStates: [], itemStateMap: new Map(), inOriginal: [], inBak: [], missing: [],
    };
  }

  const now = resolveNow(options);
  const baseName = `bak-${formatBakTimestampFromOpts(options, now)}`;
  let bakName = baseName;
  let suffix = 2;
  while (existsSync(join(refAbsPath, bakName))) {
    bakName = `${baseName}-${suffix}`;
    suffix += 1;
  }
  const bakAbsPath = join(refAbsPath, bakName);
  const bakRelPath = `ref/${bakName}`;

  try {
    mkdirSync(bakAbsPath, { recursive: true });
  } catch (e) {
    const states = computeItemStates(targetDir, bakAbsPath, movable);
    return {
      ok: false,
      error: errorMessage(e),
      failed: [{ entry: movable[0], error: errorMessage(e) }],
      rolledBack: true,
      moved: [],
      bakRelPath,
      bakAbsPath,
      itemStates: states.itemStates,
      itemStateMap: states.itemStateMap,
      inOriginal: states.inOriginal,
      inBak: states.inBak,
      missing: states.missing,
    };
  }

  const moved = [];
  let failure = null;
  for (const entry of movable) {
    try {
      renameFn(join(targetDir, entry), join(bakAbsPath, entry));
      moved.push(entry);
    } catch (e) {
      failure = { entry, error: e };
      break;
    }
  }

  if (!failure) {
    const states = computeItemStates(targetDir, bakAbsPath, movable);
    return {
      ok: true,
      moved,
      bakRelPath,
      bakAbsPath,
      rolledBack: true,
      itemStates: states.itemStates,
      itemStateMap: states.itemStateMap,
      inOriginal: states.inOriginal,
      inBak: states.inBak,
      missing: states.missing,
    };
  }

  const rollbackErrors = [];
  for (const entry of [...moved].reverse()) {
    try {
      renameFn(join(bakAbsPath, entry), join(targetDir, entry));
    } catch (e) {
      rollbackErrors.push({ entry, error: errorMessage(e) });
    }
  }
  try {
    if (existsSync(bakAbsPath) && readdirSync(bakAbsPath).length === 0) rmdirSync(bakAbsPath);
  } catch { /* ignore */ }
  try {
    if (!refExisted && existsSync(refAbsPath) && readdirSync(refAbsPath).length === 0) rmdirSync(refAbsPath);
  } catch { /* ignore */ }

  const states = computeItemStates(targetDir, bakAbsPath, movable);
  const result = {
    ok: false,
    error: errorMessage(failure.error),
    failed: [{ entry: failure.entry, error: errorMessage(failure.error) }],
    rolledBack: rollbackErrors.length === 0,
    moved,
    bakRelPath,
    bakAbsPath,
    itemStates: states.itemStates,
    itemStateMap: states.itemStateMap,
    inOriginal: states.inOriginal,
    inBak: states.inBak,
    missing: states.missing,
  };
  if (rollbackErrors.length > 0) result.rollbackErrors = rollbackErrors;
  return result;
}

export function computeRosterHash(projectDir) {
  if (typeof projectDir !== 'string' || projectDir.trim() === '' || projectDir.includes('\0')) return null;
  try {
    const content = readFileSync(join(normalizeDir(projectDir), 'ledger', 'roster.md'));
    return createHash('sha256').update(content).digest('hex');
  } catch {
    return null;
  }
}

export function initProjectFirstStep(dir, opts = {}) {
  const options = typeof opts === 'string' ? { registryPath: opts } : (opts && typeof opts === 'object' ? opts : {});
  if (typeof dir !== 'string' || dir.trim() === '' || dir.includes('\0')) {
    return { ok: false, status: 400, code: 'invalid_path', error: 'dir 不能为空' };
  }
  const normalizedDir = normalizeDir(dir);
  if (existsSync(join(normalizedDir, 'ledger'))) {
    return {
      ok: false,
      status: 409,
      code: 'already_initialized',
      error: '目标已有 ledger/（已初始化项目）——拒绝覆盖',
      dir: normalizedDir,
    };
  }
  const registryPath = resolveRegistryPath(options);
  const member = {
    name: 'leader',
    role: 'leader',
    position: 'leader',
    engine: '—',
    hcTerm: '—',
    nativeId: '—',
    home: normalizedDir,
    cwd: normalizedDir,
    space: '—',
    status: '⚪',
    note: '未绑定会话',
  };
  const files = [];
  const push = (path, source, note) => files.push({ path, source, note });
  push('AGENTS.md', 'generate:agents-md', '由工具箱契约裁剪生成');
  push('CLAUDE.md', join(TPL, 'CLAUDE.md'), '入口指针');
  for (const f of LEDGER_FILE_NAMES) push(`ledger/${f}`, `text:${f}`, '账本头');
  push('ledger/archive/.keep', 'text:', '归档目录');
  push('ledger/roster.md', 'generate:roster', 'mode:M + 1 成员锁定');
  const cp = (src, dst, note) => push(dst, src, note);
  cp(join(TPL, 'work', 'stages', '_template', 'contract.md'), 'work/stages/_template/contract.md', '阶段契约模板');
  cp(join(TPL, 'work', 'stages', '_template', 'execution.md'), 'work/stages/_template/execution.md', '阶段执行模板');
  cp(join(TPL, 'work', 'stages', '_template', 'submission.md'), 'work/stages/_template/submission.md', '统一架构阶段提交模板');
  cp(join(TPL, 'skills', 'codinghub-discipline'), '.agents/skills/codinghub-discipline', '工作纪律 skill（目录复制）');
  push('repo', 'mkdir:repo', '纯净业务本体目录（对外发布所需全部文件与 .git 统一落此）');
  push('work/handoffs/leader/archive/.keep', 'text:', '会话新生交接区（leader）归档目录占位');
  for (const r of ['leader', 'supervisor', 'verifier']) {
    cp(join(TPL, 'm', 'skills', `codinghub-${r}`), `.agents/skills/codinghub-${r}`, `协作角色 skill：${r}（D-009 强Leader契约版）`);
  }
  cp(join(TPL, 'm', 'work', 'coordination-README.md'), 'work/coordination/README.md', '协作共享面说明');
  cp(join(TPL, 'm', 'work', 'status-README.md'), 'work/status/README.md', '协作共享面说明');
  cp(join(TPL, 'm', 'work', 'verification-README.md'), 'work/verification/README.md', '协作共享面说明（verifier 报告）');
  push('.gitignore', 'gitignore:guard', '幂等写入工作台与辅助隔离层 .gitignore 守卫（D-010）');

  const plan = {
    unsafe: false,
    mode: 'M',
    fullAccess: options.fullAccess !== false,
    members: [member],
    files,
  };

  try {
    mkdirSync(normalizedDir, { recursive: true });
    const made = withExplicitRegistryEnv(registryPath, () => applyPlan(plan, normalizedDir));
    const registerFn = typeof options.registerProjectFn === 'function'
      ? options.registerProjectFn
      : registerProject;
    registerFn(normalizedDir, { mode: 'M' }, registryPath);
    return {
      ok: true,
      dir: normalizedDir,
      normalizedDir,
      made,
      files: plan.files,
      plan,
      members: [member],
      mode: 'M',
    };
  } catch (e) {
    return {
      ok: false,
      status: 500,
      code: 'init_failed',
      error: errorMessage(e),
      dir: normalizedDir,
    };
  }
}

export async function initProjectFirstStepAsync(dir, opts = {}) {
  const options = typeof opts === 'string' ? { registryPath: opts } : (opts && typeof opts === 'object' ? opts : {});
  if (typeof dir !== 'string' || dir.trim() === '' || dir.includes('\0')) {
    return { ok: false, status: 400, code: 'invalid_path', error: 'dir 不能为空' };
  }
  const normalizedDir = normalizeDir(dir);
  if (existsSync(join(normalizedDir, 'ledger'))) {
    return {
      ok: false,
      status: 409,
      code: 'already_initialized',
      error: '目标已有 ledger/（已初始化项目）——拒绝覆盖',
      dir: normalizedDir,
    };
  }
  const registryPath = resolveRegistryPath(options);
  const member = {
    name: 'leader',
    role: 'leader',
    position: 'leader',
    engine: '—',
    hcTerm: '—',
    nativeId: '—',
    home: normalizedDir,
    cwd: normalizedDir,
    space: '—',
    status: '⚪',
    note: '未绑定会话',
  };
  const files = [];
  const push = (path, source, note) => files.push({ path, source, note });
  push('AGENTS.md', 'generate:agents-md', '由工具箱契约裁剪生成');
  push('CLAUDE.md', join(TPL, 'CLAUDE.md'), '入口指针');
  for (const f of LEDGER_FILE_NAMES) push(`ledger/${f}`, `text:${f}`, '账本头');
  push('ledger/archive/.keep', 'text:', '归档目录');
  push('ledger/roster.md', 'generate:roster', 'mode:M + 1 成员锁定');
  const cp = (src, dst, note) => push(dst, src, note);
  cp(join(TPL, 'work', 'stages', '_template', 'contract.md'), 'work/stages/_template/contract.md', '阶段契约模板');
  cp(join(TPL, 'work', 'stages', '_template', 'execution.md'), 'work/stages/_template/execution.md', '阶段执行模板');
  cp(join(TPL, 'work', 'stages', '_template', 'submission.md'), 'work/stages/_template/submission.md', '统一架构阶段提交模板');
  cp(join(TPL, 'skills', 'codinghub-discipline'), '.agents/skills/codinghub-discipline', '工作纪律 skill（目录复制）');
  push('repo', 'mkdir:repo', '纯净业务本体目录（对外发布所需全部文件与 .git 统一落此）');
  push('work/handoffs/leader/archive/.keep', 'text:', '会话新生交接区（leader）归档目录占位');
  for (const r of ['leader', 'supervisor', 'verifier']) {
    cp(join(TPL, 'm', 'skills', `codinghub-${r}`), `.agents/skills/codinghub-${r}`, `协作角色 skill：${r}（D-009 强Leader契约版）`);
  }
  cp(join(TPL, 'm', 'work', 'coordination-README.md'), 'work/coordination/README.md', '协作共享面说明');
  cp(join(TPL, 'm', 'work', 'status-README.md'), 'work/status/README.md', '协作共享面说明');
  cp(join(TPL, 'm', 'work', 'verification-README.md'), 'work/verification/README.md', '协作共享面说明（verifier 报告）');
  push('.gitignore', 'gitignore:guard', '幂等写入工作台与辅助隔离层 .gitignore 守卫（D-010）');

  const plan = {
    unsafe: false,
    mode: 'M',
    fullAccess: options.fullAccess !== false,
    members: [member],
    files,
  };

  try {
    mkdirSync(normalizedDir, { recursive: true });
    const made = applyPlan(plan, normalizedDir, { skipRegistry: true });
    const registerFn = typeof options.registerProjectFn === 'function'
      ? options.registerProjectFn
      : registerProjectAsync;
    await registerFn(normalizedDir, { mode: 'M' }, registryPath);
    return {
      ok: true,
      dir: normalizedDir,
      normalizedDir,
      made,
      files: plan.files,
      plan,
      members: [member],
      mode: 'M',
    };
  } catch (e) {
    return {
      ok: false,
      status: 500,
      code: 'init_failed',
      error: errorMessage(e),
      dir: normalizedDir,
    };
  }
}

function buildEnrichedList(options, workspacesPath) {
  let store;
  if (Array.isArray(options.workspaces)) store = normalizeStore({ workspaces: options.workspaces });
  else store = readStoreUnlocked(workspacesPath);
  const snapshot = normalizeSnapshot(options);
  const sorted = [...store.workspaces].sort((a, b) => {
    const pinA = a.pinned === true ? 0 : 1;
    const pinB = b.pinned === true ? 0 : 1;
    if (pinA !== pinB) return pinA - pinB;
    const orderA = Number.isFinite(Number(a.order)) ? Number(a.order) : Number.MAX_SAFE_INTEGER;
    const orderB = Number.isFinite(Number(b.order)) ? Number(b.order) : Number.MAX_SAFE_INTEGER;
    if (orderA !== orderB) return orderA - orderB;
    const timeA = Date.parse(a.createdAt || '');
    const timeB = Date.parse(b.createdAt || '');
    const safeA = Number.isFinite(timeA) ? timeA : Number.MAX_SAFE_INTEGER;
    const safeB = Number.isFinite(timeB) ? timeB : Number.MAX_SAFE_INTEGER;
    if (safeA !== safeB) return safeA - safeB;
    return String(a.createdAt || '').localeCompare(String(b.createdAt || ''));
  });
  return sorted.map((ws) => {
    const enriched = {
      ...ws,
      health: existsSync(ws.dir) ? 'ok' : 'missing',
    };
    if (ws.kind === 'project') {
      enriched.rosterHash = computeRosterHash(ws.dir);
      enriched.members = enrichedMembers(ws.dir, snapshot);
    }
    return enriched;
  });
}

export function listWorkspacesEnriched(opts = {}) {
  const options = opts && typeof opts === 'object' ? opts : {};
  const workspacesPath = resolveWorkspacesPath(options);
  const registryPath = resolveRegistryPath(options);
  try {
    reconcileWorkspacesWithProjects({ workspacesPath, registryPath });
  } catch { /* fall back to existing store */ }
  return buildEnrichedList(options, workspacesPath);
}

export async function listWorkspacesEnrichedAsync(opts = {}) {
  const options = opts && typeof opts === 'object' ? opts : {};
  const workspacesPath = resolveWorkspacesPath(options);
  const registryPath = resolveRegistryPath(options);
  try {
    await reconcileWorkspacesWithProjectsAsync({ workspacesPath, registryPath, writeStoreFn: options.writeStoreFn });
  } catch { /* fall back to existing store */ }
  return buildEnrichedList(options, workspacesPath);
}

function resolveMutationCtx(options, isAsync = false) {
  return {
    workspacesPath: resolveWorkspacesPath(options),
    registryPath: resolveRegistryPath(options),
    writeStoreFn: typeof options.writeStoreFn === 'function' ? options.writeStoreFn : writeStoreUnlocked,
    registerProjectFn: typeof options.registerProjectFn === 'function'
      ? options.registerProjectFn
      : (isAsync ? registerProjectAsync : registerProject),
    unregisterProjectFn: typeof options.unregisterProjectFn === 'function'
      ? options.unregisterProjectFn
      : (typeof options.unregisterFn === 'function'
        ? options.unregisterFn
        : (isAsync ? unregisterProjectAsync : unregisterProject)),
    initProjectFn: typeof options.initProjectFn === 'function' ? options.initProjectFn : null,
    isAsync,
  };
}

function* createWorkspaceLockedGen(payload = {}, opts = {}, ctx) {
  const body = payload && typeof payload === 'object' ? payload : {};
  const options = opts && typeof opts === 'object' ? opts : {};
  const {
    workspacesPath, registryPath, writeStoreFn, registerProjectFn, unregisterProjectFn, initProjectFn, isAsync,
  } = ctx;
  const runRestore = (restoreDir, restoreOpts) => (isAsync
    ? restoreFromBakAndCleanupAsync(restoreDir, { ...restoreOpts, unregisterProjectFn })
    : restoreFromBakAndCleanup(restoreDir, restoreOpts));

  try {
      const kind = body.kind;
      if (kind !== 'chat' && kind !== 'project') {
        return { ok: false, status: 400, code: 'invalid_kind', error: 'kind 必须为 chat 或 project' };
      }
      const store = readStoreUnlocked(workspacesPath);
      const preflight = preflightWorkspace(body, { ...options, workspaces: store.workspaces, workspacesPath });
      if (!preflight.ok) {
        return { ok: false, status: preflight.status || 400, code: preflight.code || 'invalid_path', error: preflight.error };
      }
      if (preflight.conflict) {
        return {
          ok: false,
          status: 409,
          code: 'workspace_conflict',
          error: `路径与已登记工作区冲突（${preflight.conflict}）：${preflight.registered}`,
          conflict: preflight.conflict,
          registered: preflight.registered,
          normalizedDir: preflight.normalizedDir,
          entries: preflight.entries,
          entryCount: preflight.entryCount,
        };
      }

      const normalizedDir = preflight.normalizedDir;
      const confirmBak = body.confirmBak !== undefined ? body.confirmBak : options.confirmBak;
      const reuseProject = body.reuseProject !== undefined ? body.reuseProject : options.reuseProject;
      const name = typeof body.name === 'string' && body.name.trim() !== ''
        ? body.name.trim()
        : (basename(normalizedDir) || normalizedDir);

      if (reuseProject === true) {
        if (!(kind === 'project' && preflight.hasProjectStructure)) {
          return {
            ok: false,
            status: 409,
            code: 'project_structure_missing',
            error: '复用已有项目须为 project 且目录已具备项目结构（AGENTS.md 与 ledger/roster.md）',
            normalizedDir,
          };
        }
        try {
          yield () => registerProjectFn(normalizedDir, { mode: 'M' }, registryPath);
        } catch (e) {
          return { ok: false, status: 500, code: 'register_failed', error: errorMessage(e), normalizedDir };
        }
        const existingIds = new Set(store.workspaces.map((w) => w.id));
        const record = {
          id: generateId(existingIds),
          dir: normalizedDir,
          name,
          kind,
          pinned: false,
          order: nextOrder(store.workspaces),
          createdAt: nowIso(options),
          kindChangedAt: null,
          baks: [],
        };
        store.workspaces.push(record);
        try {
          yield () => writeStoreFn(store, workspacesPath);
        } catch (e) {
          let rolledBack = true;
          try {
            yield () => unregisterProjectFn(normalizedDir, registryPath);
          } catch {
            rolledBack = false;
          }
          return {
            ok: false, status: 500, code: 'write_failed', error: errorMessage(e), normalizedDir, rolledBack,
          };
        }
        return { ...record, ok: true, workspace: record };
      }

      if (preflight.exists && !preflight.empty && !confirmBak) {
        return {
          ok: false,
          status: 409,
          code: 'bak_confirm_required',
          error: '目标目录非空，确认后将把现有内容移入 ref/bak-* 备份',
          entries: preflight.entries,
          entryCount: preflight.entryCount,
          normalizedDir,
          hasProjectStructure: preflight.hasProjectStructure === true,
          agentsMdSigned: preflight.agentsMdSigned === true,
          swapOnly: preflight.swapOnly === true,
        };
      }

      if (kind === 'chat' && preflight.hasProjectStructure && confirmBak) {
        const swap = swapAgentsAndClaudeMd(normalizedDir, 'chat', options);
        if (!swap.ok) {
          return {
            ok: false,
            status: swap.status || 500,
            code: swap.code || 'swap_failed',
            error: swap.error || 'swap_failed',
            normalizedDir,
            hasProjectStructure: true,
            agentsMdSigned: swap.agentsMdSigned === true,
            swapOnly: true,
            ...(swap.rolledBack !== undefined ? { rolledBack: swap.rolledBack === true } : {}),
          };
        }
        const swapExistingIds = new Set(store.workspaces.map((w) => w.id));
        const swapRecord = {
          id: generateId(swapExistingIds),
          dir: normalizedDir,
          name,
          kind,
          pinned: false,
          order: nextOrder(store.workspaces),
          createdAt: nowIso(options),
          kindChangedAt: null,
          baks: swap.bakRelPath ? [swap.bakRelPath] : [],
        };
        store.workspaces.push(swapRecord);
        try {
          yield () => writeStoreFn(store, workspacesPath);
        } catch (e) {
          let rolledBack = true;
          const rollbackErrors = [];
          try {
            const rb = swap.rollback();
            if (rb && rb.ok === false) rolledBack = false;
          } catch (err) {
            rolledBack = false;
            rollbackErrors.push({ entry: null, error: errorMessage(err) });
          }
          return {
            ok: false, status: 500, code: 'write_failed', error: errorMessage(e), normalizedDir, rolledBack,
            swapOnly: true, agentsMdSigned: swap.agentsMdSigned === true,
            ...(rollbackErrors.length > 0 ? { rollbackErrors } : {}),
          };
        }
        return {
          ...swapRecord, ok: true, workspace: swapRecord,
          swapOnly: true, agentsMdSigned: swap.agentsMdSigned === true,
        };
      }

      const baks = [];
      const createdDir = preflight.exists !== true;
      let moved = [];
      let bakAbsPath = null;
      let bakRelPath = null;
      let refExisted = false;
      try { lstatSync(join(normalizedDir, 'ref')); refExisted = true; } catch { refExisted = false; }
      if (!preflight.exists) {
        mkdirSync(normalizedDir, { recursive: true });
      } else if (!preflight.empty && confirmBak) {
        const moveResult = moveContentsToBak(normalizedDir, {
          renameFn: options.renameFn,
          now: options.now,
        });
        if (!moveResult.ok) {
          if (moveResult.code === 'invalid_ref_dir') {
            return {
              ok: false,
              status: 403,
              code: 'invalid_ref_dir',
              error: moveResult.error,
              failed: moveResult.failed,
              rolledBack: moveResult.rolledBack,
              itemStates: moveResult.itemStates,
              itemStateMap: moveResult.itemStateMap,
              inOriginal: moveResult.inOriginal,
              inBak: moveResult.inBak,
              missing: moveResult.missing,
              normalizedDir,
            };
          }
          return {
            ok: false,
            status: 500,
            code: 'bak_move_failed',
            error: moveResult.error,
            failed: moveResult.failed,
            rolledBack: moveResult.rolledBack,
            itemStates: moveResult.itemStates,
            itemStateMap: moveResult.itemStateMap,
            inOriginal: moveResult.inOriginal,
            inBak: moveResult.inBak,
            missing: moveResult.missing,
            ...(moveResult.rollbackErrors ? { rollbackErrors: moveResult.rollbackErrors } : {}),
            normalizedDir,
          };
        }
        moved = Array.isArray(moveResult.moved) ? moveResult.moved : [];
        bakAbsPath = moveResult.bakAbsPath || null;
        bakRelPath = moveResult.bakRelPath || null;
        if (moveResult.bakRelPath) baks.push(moveResult.bakRelPath);
      }

      const beforeInitEntries = new Set(
        listTopLevelEntries(normalizedDir).filter((e) => e !== 'ref'),
      );
      const collectCreatedPaths = () => listTopLevelEntries(normalizedDir)
        .filter((e) => e !== 'ref' && !beforeInitEntries.has(e));

      if (kind === 'project') {
        let initResult;
        try {
          initResult = yield () => {
            if (initProjectFn) {
              return initProjectFn(normalizedDir, { ...options, registryPath, registerProjectFn });
            }
            return isAsync
              ? initProjectFirstStepAsync(normalizedDir, { ...options, registryPath, registerProjectFn })
              : initProjectFirstStep(normalizedDir, { ...options, registryPath, registerProjectFn });
          };
        } catch (e) {
          initResult = { ok: false, status: 500, code: 'init_failed', error: errorMessage(e) };
        }
        if (!initResult || !initResult.ok) {
          const createdPaths = collectCreatedPaths();
          const compErrors = [];
          try {
            yield () => unregisterProjectFn(normalizedDir, registryPath);
          } catch (e) {
            compErrors.push({ entry: null, error: errorMessage(e) });
          }
          const restore = yield () => runRestore(normalizedDir, {
            bakAbsPath,
            bakRelPath,
            moved,
            refExisted,
            createdPaths,
            createdDir,
            registered: false,
            renameFn: options.renameFn,
          });
          const rolledBack = restore.rolledBack && compErrors.length === 0;
          const rollbackErrors = [...compErrors, ...(restore.errors || [])];
          return {
            ok: false,
            status: (initResult && initResult.status) || 500,
            code: (initResult && initResult.code) || 'init_failed',
            error: (initResult && initResult.error) || 'init_failed',
            normalizedDir,
            rolledBack,
            itemStates: restore.itemStates,
            itemStateMap: restore.itemStateMap,
            inOriginal: restore.inOriginal,
            inBak: restore.inBak,
            missing: restore.missing,
            ...(rollbackErrors.length > 0 ? { rollbackErrors } : {}),
          };
        }
      }

      const existingIds = new Set(store.workspaces.map((w) => w.id));
      const record = {
        id: generateId(existingIds),
        dir: normalizedDir,
        name,
        kind,
        pinned: false,
        order: nextOrder(store.workspaces),
        createdAt: nowIso(options),
        kindChangedAt: null,
        baks,
      };
      store.workspaces.push(record);
      try {
        yield () => writeStoreFn(store, workspacesPath);
      } catch (e) {
        const createdPaths = collectCreatedPaths();
        const compErrors = [];
        if (kind === 'project') {
          try {
            yield () => unregisterProjectFn(normalizedDir, registryPath);
          } catch (err) {
            compErrors.push({ entry: null, error: errorMessage(err) });
          }
        }
        const restore = yield () => runRestore(normalizedDir, {
          bakAbsPath,
          bakRelPath,
          moved,
          refExisted,
          createdPaths,
          createdDir,
          registered: false,
          renameFn: options.renameFn,
        });
        const rolledBack = restore.rolledBack && compErrors.length === 0;
        const rollbackErrors = [...compErrors, ...(restore.errors || [])];
        return {
          ok: false,
          status: 500,
          code: 'write_failed',
          error: errorMessage(e),
          normalizedDir,
          rolledBack,
          itemStates: restore.itemStates,
          itemStateMap: restore.itemStateMap,
          inOriginal: restore.inOriginal,
          inBak: restore.inBak,
          missing: restore.missing,
          ...(rollbackErrors.length > 0 ? { rollbackErrors } : {}),
        };
      }
      return { ...record, ok: true, workspace: record };
  } catch (e) {
    return { ok: false, status: 500, code: 'internal_error', error: errorMessage(e) };
  }
}

export function createWorkspace(payload = {}, opts = {}) {
  const options = opts && typeof opts === 'object' ? opts : {};
  const ctx = resolveMutationCtx(options, false);
  try {
    return withWorkspacesLock(
      () => runGenSync(createWorkspaceLockedGen(payload, options, ctx)),
      ctx.workspacesPath,
    );
  } catch (e) {
    return { ok: false, status: 500, code: 'internal_error', error: errorMessage(e) };
  }
}

export async function createWorkspaceAsync(payload = {}, opts = {}) {
  const options = opts && typeof opts === 'object' ? opts : {};
  const ctx = resolveMutationCtx(options, true);
  try {
    return await withWorkspacesLockAsync(
      () => runGenAsync(createWorkspaceLockedGen(payload, options, ctx)),
      ctx.workspacesPath,
    );
  } catch (e) {
    return { ok: false, status: 500, code: 'internal_error', error: errorMessage(e) };
  }
}

function* updateWorkspaceLockedGen(id, patch = {}, opts = {}, ctx) {
  const body = patch && typeof patch === 'object' ? patch : {};
  const options = opts && typeof opts === 'object' ? opts : {};
  const { workspacesPath, writeStoreFn } = ctx;
  try {
      const store = readStoreUnlocked(workspacesPath);
      const idx = store.workspaces.findIndex((w) => w.id === id);
      if (idx < 0) {
        return { ok: false, status: 404, code: 'not_found', error: '工作区不存在' };
      }
      const updates = {};
      if (body.name !== undefined) {
        const name = typeof body.name === 'string' ? body.name.trim() : '';
        if (!name) return { ok: false, status: 400, code: 'invalid_name', error: 'name 不能为空' };
        updates.name = name;
      }
      if (body.pinned !== undefined) {
        if (typeof body.pinned !== 'boolean') {
          return { ok: false, status: 400, code: 'invalid_pinned', error: 'pinned 必须为布尔值' };
        }
        updates.pinned = body.pinned;
      }
      if (body.order !== undefined) {
        if (typeof body.order !== 'number' || !Number.isFinite(body.order)) {
          return { ok: false, status: 400, code: 'invalid_order', error: 'order 必须为有限数字' };
        }
        updates.order = body.order;
      }
      Object.assign(store.workspaces[idx], updates);
      yield () => writeStoreFn(store, workspacesPath);
      const updated = store.workspaces[idx];
      return { ...updated, ok: true, workspace: updated };
  } catch (e) {
    return { ok: false, status: 500, code: 'internal_error', error: errorMessage(e) };
  }
}

export function updateWorkspace(id, patch = {}, opts = {}) {
  const options = opts && typeof opts === 'object' ? opts : {};
  const ctx = resolveMutationCtx(options, false);
  try {
    return withWorkspacesLock(
      () => runGenSync(updateWorkspaceLockedGen(id, patch, options, ctx)),
      ctx.workspacesPath,
    );
  } catch (e) {
    return { ok: false, status: 500, code: 'internal_error', error: errorMessage(e) };
  }
}

export async function updateWorkspaceAsync(id, patch = {}, opts = {}) {
  const options = opts && typeof opts === 'object' ? opts : {};
  const ctx = resolveMutationCtx(options, true);
  try {
    return await withWorkspacesLockAsync(
      () => runGenAsync(updateWorkspaceLockedGen(id, patch, options, ctx)),
      ctx.workspacesPath,
    );
  } catch (e) {
    return { ok: false, status: 500, code: 'internal_error', error: errorMessage(e) };
  }
}

export function checkProjectDowngradeBlockers(projectDir, opts = {}) {
  const options = opts && typeof opts === 'object' ? opts : {};
  if (typeof projectDir !== 'string' || projectDir.trim() === '' || projectDir.includes('\0')) {
    return { blocked: false };
  }
  const dir = normalizeDir(projectDir);
  const rotating = checkRotatingBlocker(dir, options);
  if (rotating) return rotating;
  const subcli = checkSubcliBlocker(dir);
  if (subcli) return subcli;
  const mail = checkMailBlocker(dir);
  if (mail) return mail;
  return { blocked: false };
}

function* changeWorkspaceKindLockedGen(id, payload = {}, opts = {}, ctx) {
  const body = typeof payload === 'string'
    ? { kind: payload }
    : (payload && typeof payload === 'object' ? payload : {});
  const options = opts && typeof opts === 'object' ? opts : {};
  const {
    workspacesPath, registryPath, writeStoreFn, registerProjectFn, unregisterProjectFn, initProjectFn, isAsync,
  } = ctx;
  const runRestore = (restoreDir, restoreOpts) => (isAsync
    ? restoreFromBakAndCleanupAsync(restoreDir, { ...restoreOpts, unregisterProjectFn })
    : restoreFromBakAndCleanup(restoreDir, restoreOpts));
  const targetKind = body.kind;
  const confirmBak = body.confirmBak !== undefined ? body.confirmBak : options.confirmBak;
  const force = body.force !== undefined ? body.force : options.force;
  const reuseProject = body.reuseProject !== undefined ? body.reuseProject : options.reuseProject;

  try {
      const store = readStoreUnlocked(workspacesPath);
      const idx = store.workspaces.findIndex((w) => w.id === id);
      if (idx < 0) {
        return { ok: false, status: 404, code: 'not_found', error: '工作区不存在' };
      }
      const ws = store.workspaces[idx];
      if (targetKind !== 'chat' && targetKind !== 'project') {
        return { ok: false, status: 400, code: 'invalid_kind', error: 'kind 必须为 chat 或 project' };
      }
      if (targetKind === ws.kind) {
        return { ...ws, ok: true, workspace: ws };
      }

      const state = getDirState(ws.dir);
      const entriesForBak = state.exists && state.isDirectory ? state.entries : [];
      const entryCountForBak = state.exists && state.isDirectory ? state.entryCount : 0;
      const isNonEmpty = state.exists && state.isDirectory && !state.empty;

      if (ws.kind === 'chat' && targetKind === 'project') {
        let hasProjectStructure = false;
        try {
          hasProjectStructure = statSync(join(ws.dir, 'AGENTS.md')).isFile()
            && statSync(join(ws.dir, 'ledger', 'roster.md')).isFile();
        } catch {
          hasProjectStructure = false;
        }
        const hasRoster = hasRosterForDir(ws.dir);
        const agentsInfo = getAgentsSignatureInfo(ws.dir);
        const agentsMdSigned = agentsInfo.agentsMdSigned === true;
        const swapStructure = hasProjectStructure || hasRoster;
        if (reuseProject === true) {
          if (!hasProjectStructure) {
            return {
              ok: false,
              status: 409,
              code: 'incomplete_project_structure',
              error: '目标目录缺少完整 CodingHub 项目结构（须同时存在 AGENTS.md 与 ledger/roster.md），无法沿用',
              hasProjectStructure: false,
              agentsMdSigned,
              swapOnly: false,
              normalizedDir: ws.dir,
            };
          }
          if (agentsInfo.chatSigned) {
            const swap = swapAgentsAndClaudeMd(ws.dir, 'project', options);
            if (!swap.ok) {
              return {
                ok: false,
                status: swap.status || 500,
                code: swap.code || 'swap_failed',
                error: swap.error || 'swap_failed',
                normalizedDir: ws.dir,
                hasProjectStructure: true,
                agentsMdSigned: swap.agentsMdSigned === true,
                swapOnly: true,
                ...(swap.rolledBack !== undefined ? { rolledBack: swap.rolledBack === true } : {}),
              };
            }
            if (swap.bakRelPath) ws.baks.push(swap.bakRelPath);
            try {
              yield () => registerProjectFn(ws.dir, { mode: 'M' }, registryPath);
            } catch (e) {
              if (swap.bakRelPath) {
                const bakIdx = ws.baks.lastIndexOf(swap.bakRelPath);
                if (bakIdx >= 0) ws.baks.splice(bakIdx, 1);
              }
              try { swap.rollback(); } catch { /* ignore */ }
              return {
                ok: false, status: 500, code: 'register_failed', error: errorMessage(e), normalizedDir: ws.dir,
                swapOnly: true, agentsMdSigned: swap.agentsMdSigned === true,
              };
            }
            const prevKindChangedAt = ws.kindChangedAt;
            ws.kind = 'project';
            ws.kindChangedAt = nowIso(options);
            try {
              yield () => writeStoreFn(store, workspacesPath);
            } catch (e) {
              ws.kind = 'chat';
              ws.kindChangedAt = prevKindChangedAt;
              if (swap.bakRelPath) {
                const bakIdx = ws.baks.lastIndexOf(swap.bakRelPath);
                if (bakIdx >= 0) ws.baks.splice(bakIdx, 1);
              }
              let rolledBack = true;
              const compErrors = [];
              try {
                const rb = swap.rollback();
                if (rb && rb.ok === false) rolledBack = false;
              } catch (err) {
                rolledBack = false;
                compErrors.push({ entry: null, error: errorMessage(err) });
              }
              try {
                yield () => unregisterProjectFn(ws.dir, registryPath);
              } catch (err) {
                rolledBack = false;
                compErrors.push({ entry: null, error: errorMessage(err) });
              }
              return {
                ok: false, status: 500, code: 'write_failed', error: errorMessage(e), normalizedDir: ws.dir, rolledBack,
                swapOnly: true, agentsMdSigned: swap.agentsMdSigned === true,
                ...(compErrors.length > 0 ? { rollbackErrors: compErrors } : {}),
              };
            }
            return {
              ...ws, ok: true, workspace: ws, reusedProject: true,
              swapOnly: true, agentsMdSigned: swap.agentsMdSigned === true,
            };
          }
          try {
            yield () => registerProjectFn(ws.dir, { mode: 'M' }, registryPath);
          } catch (e) {
            return { ok: false, status: 500, code: 'register_failed', error: errorMessage(e), normalizedDir: ws.dir };
          }
          ws.kind = 'project';
          try {
            yield () => writeStoreFn(store, workspacesPath);
          } catch (e) {
            ws.kind = 'chat';
            let rolledBack = true;
            try {
              yield () => unregisterProjectFn(ws.dir, registryPath);
            } catch {
              rolledBack = false;
            }
            return {
              ok: false, status: 500, code: 'write_failed', error: errorMessage(e), normalizedDir: ws.dir, rolledBack,
            };
          }
          return { ...ws, ok: true, workspace: ws, reusedProject: true };
        }
        if (swapStructure) {
          if (!confirmBak) {
            return {
              ok: false,
              status: 409,
              code: 'bak_confirm_required',
              error: '目标目录非空，确认后将把现有内容移入 ref/bak-* 备份',
              entries: entriesForBak,
              entryCount: entryCountForBak,
              normalizedDir: ws.dir,
              hasProjectStructure: true,
              agentsMdSigned,
              swapOnly: true,
            };
          }
          const swap = swapAgentsAndClaudeMd(ws.dir, 'project', options);
          if (!swap.ok) {
            return {
              ok: false,
              status: swap.status || 500,
              code: swap.code || 'swap_failed',
              error: swap.error || 'swap_failed',
              normalizedDir: ws.dir,
              hasProjectStructure: true,
              agentsMdSigned: swap.agentsMdSigned === true,
              swapOnly: true,
              ...(swap.rolledBack !== undefined ? { rolledBack: swap.rolledBack === true } : {}),
            };
          }
          const pushedBak = swap.bakRelPath || null;
          if (pushedBak) ws.baks.push(pushedBak);
          const popBak = () => {
            if (!pushedBak) return;
            const bakIdx = ws.baks.lastIndexOf(pushedBak);
            if (bakIdx >= 0) ws.baks.splice(bakIdx, 1);
          };
          try {
            yield () => registerProjectFn(ws.dir, { mode: 'M' }, registryPath);
          } catch (e) {
            popBak();
            let rolledBack = true;
            try {
              const rb = swap.rollback();
              if (rb && rb.ok === false) rolledBack = false;
            } catch { rolledBack = false; }
            return {
              ok: false, status: 500, code: 'register_failed', error: errorMessage(e), normalizedDir: ws.dir, rolledBack,
              swapOnly: true, agentsMdSigned: swap.agentsMdSigned === true,
            };
          }
          const prevKindChangedAt = ws.kindChangedAt;
          ws.kind = 'project';
          ws.kindChangedAt = nowIso(options);
          try {
            yield () => writeStoreFn(store, workspacesPath);
          } catch (e) {
            ws.kind = 'chat';
            ws.kindChangedAt = prevKindChangedAt;
            popBak();
            let rolledBack = true;
            const compErrors = [];
            try {
              const rb = swap.rollback();
              if (rb && rb.ok === false) rolledBack = false;
            } catch (err) {
              rolledBack = false;
              compErrors.push({ entry: null, error: errorMessage(err) });
            }
            try {
              yield () => unregisterProjectFn(ws.dir, registryPath);
            } catch (err) {
              rolledBack = false;
              compErrors.push({ entry: null, error: errorMessage(err) });
            }
            return {
              ok: false, status: 500, code: 'write_failed', error: errorMessage(e), normalizedDir: ws.dir, rolledBack,
              swapOnly: true, agentsMdSigned: swap.agentsMdSigned === true,
              ...(compErrors.length > 0 ? { rollbackErrors: compErrors } : {}),
            };
          }
          return {
            ...ws, ok: true, workspace: ws,
            swapOnly: true, agentsMdSigned: swap.agentsMdSigned === true,
          };
        }
        if (isNonEmpty && !confirmBak) {
          return {
            ok: false,
            status: 409,
            code: 'bak_confirm_required',
            error: '目标目录非空，确认后将把现有内容移入 ref/bak-* 备份',
            entries: entriesForBak,
            entryCount: entryCountForBak,
            normalizedDir: ws.dir,
            hasProjectStructure: hasProjectStructure === true,
            agentsMdSigned,
            swapOnly: false,
          };
        }
        const upCreatedDir = !state.exists;
        let upMoved = [];
        let upBakAbsPath = null;
        let upBakRelPath = null;
        let upRefExisted = false;
        try { lstatSync(join(ws.dir, 'ref')); upRefExisted = true; } catch { upRefExisted = false; }
        if (!state.exists) {
          mkdirSync(ws.dir, { recursive: true });
        } else if (isNonEmpty && confirmBak) {
          const moveResult = moveContentsToBak(ws.dir, {
            renameFn: options.renameFn,
            now: options.now,
          });
          if (!moveResult.ok) {
            if (moveResult.code === 'invalid_ref_dir') {
              return {
                ok: false,
                status: 403,
                code: 'invalid_ref_dir',
                error: moveResult.error,
                failed: moveResult.failed,
                rolledBack: moveResult.rolledBack,
                itemStates: moveResult.itemStates,
                itemStateMap: moveResult.itemStateMap,
                inOriginal: moveResult.inOriginal,
                inBak: moveResult.inBak,
                missing: moveResult.missing,
                normalizedDir: ws.dir,
              };
            }
            return {
              ok: false,
              status: 500,
              code: 'bak_move_failed',
              error: moveResult.error,
              failed: moveResult.failed,
              rolledBack: moveResult.rolledBack,
              itemStates: moveResult.itemStates,
              itemStateMap: moveResult.itemStateMap,
              inOriginal: moveResult.inOriginal,
              inBak: moveResult.inBak,
              missing: moveResult.missing,
              ...(moveResult.rollbackErrors ? { rollbackErrors: moveResult.rollbackErrors } : {}),
              normalizedDir: ws.dir,
            };
          }
          upMoved = Array.isArray(moveResult.moved) ? moveResult.moved : [];
          upBakAbsPath = moveResult.bakAbsPath || null;
          upBakRelPath = moveResult.bakRelPath || null;
          if (moveResult.bakRelPath) ws.baks.push(moveResult.bakRelPath);
        }
        const upBeforeEntries = new Set(
          listTopLevelEntries(ws.dir).filter((e) => e !== 'ref'),
        );
        const upCollectCreated = () => listTopLevelEntries(ws.dir)
          .filter((e) => e !== 'ref' && !upBeforeEntries.has(e));
        let upInitResult;
        try {
          upInitResult = yield () => {
            if (initProjectFn) {
              return initProjectFn(ws.dir, { ...options, registryPath, registerProjectFn });
            }
            return isAsync
              ? initProjectFirstStepAsync(ws.dir, { ...options, registryPath, registerProjectFn })
              : initProjectFirstStep(ws.dir, { ...options, registryPath, registerProjectFn });
          };
        } catch (e) {
          upInitResult = { ok: false, status: 500, code: 'init_failed', error: errorMessage(e) };
        }
        if (!upInitResult || !upInitResult.ok) {
          const createdPaths = upCollectCreated();
          const compErrors = [];
          try {
            yield () => unregisterProjectFn(ws.dir, registryPath);
          } catch (e) {
            compErrors.push({ entry: null, error: errorMessage(e) });
          }
          const restore = yield () => runRestore(ws.dir, {
            bakAbsPath: upBakAbsPath,
            bakRelPath: upBakRelPath,
            moved: upMoved,
            refExisted: upRefExisted,
            createdPaths,
            createdDir: upCreatedDir,
            registered: false,
            renameFn: options.renameFn,
          });
          const rolledBack = restore.rolledBack && compErrors.length === 0;
          const rollbackErrors = [...compErrors, ...(restore.errors || [])];
          return {
            ok: false,
            status: (upInitResult && upInitResult.status) || 500,
            code: (upInitResult && upInitResult.code) || 'init_failed',
            error: (upInitResult && upInitResult.error) || 'init_failed',
            normalizedDir: ws.dir,
            rolledBack,
            itemStates: restore.itemStates,
            itemStateMap: restore.itemStateMap,
            inOriginal: restore.inOriginal,
            inBak: restore.inBak,
            missing: restore.missing,
            ...(rollbackErrors.length > 0 ? { rollbackErrors } : {}),
          };
        }
        ws.kind = 'project';
        ws.kindChangedAt = nowIso(options);
        try {
          yield () => writeStoreFn(store, workspacesPath);
        } catch (e) {
          const createdPaths = upCollectCreated();
          const compErrors = [];
          try {
            yield () => unregisterProjectFn(ws.dir, registryPath);
          } catch (err) {
            compErrors.push({ entry: null, error: errorMessage(err) });
          }
          const restore = yield () => runRestore(ws.dir, {
            bakAbsPath: upBakAbsPath,
            bakRelPath: upBakRelPath,
            moved: upMoved,
            refExisted: upRefExisted,
            createdPaths,
            createdDir: upCreatedDir,
            registered: false,
            renameFn: options.renameFn,
          });
          const rolledBack = restore.rolledBack && compErrors.length === 0;
          const rollbackErrors = [...compErrors, ...(restore.errors || [])];
          return {
            ok: false,
            status: 500,
            code: 'write_failed',
            error: errorMessage(e),
            normalizedDir: ws.dir,
            rolledBack,
            itemStates: restore.itemStates,
            itemStateMap: restore.itemStateMap,
            inOriginal: restore.inOriginal,
            inBak: restore.inBak,
            missing: restore.missing,
            ...(rollbackErrors.length > 0 ? { rollbackErrors } : {}),
          };
        }
        return { ...ws, ok: true, workspace: ws };
      }

      if (ws.kind === 'project' && targetKind === 'chat') {
        if (force !== true) {
          return {
            ok: false,
            status: 409,
            code: 'force_required',
            error: '降级为普通文件夹须显式确认 force',
          };
        }
        const blocker = checkProjectDowngradeBlockers(ws.dir, options);
        if (blocker.blocked) {
          return {
            ok: false,
            status: 409,
            code: blocker.code,
            error: blocker.reason,
            reason: blocker.reason,
          };
        }
        const downgradeAgentsInfo = getAgentsSignatureInfo(ws.dir);
        const downgradeAgentsMdSigned = downgradeAgentsInfo.agentsMdSigned === true;
        if (!confirmBak) {
          return {
            ok: false,
            status: 409,
            code: 'bak_confirm_required',
            error: '目标目录非空，确认后将把现有内容移入 ref/bak-* 备份',
            entries: entriesForBak,
            entryCount: entryCountForBak,
            normalizedDir: ws.dir,
            hasProjectStructure: true,
            agentsMdSigned: downgradeAgentsMdSigned,
            swapOnly: true,
          };
        }
        let downMoved = [];
        let downBakAbsPath = null;
        let downBakRelPath = null;
        let downRefExisted = false;
        try { lstatSync(join(ws.dir, 'ref')); downRefExisted = true; } catch { downRefExisted = false; }
        const swap = swapAgentsAndClaudeMd(ws.dir, 'chat', options);
        if (!swap.ok) {
          return {
            ok: false,
            status: swap.status || 500,
            code: swap.code || 'swap_failed',
            error: swap.error || 'swap_failed',
            normalizedDir: ws.dir,
            hasProjectStructure: true,
            agentsMdSigned: swap.agentsMdSigned === true,
            swapOnly: true,
            ...(swap.rolledBack !== undefined ? { rolledBack: swap.rolledBack === true } : {}),
          };
        }
        downBakAbsPath = swap.bakAbsPath || null;
        downBakRelPath = swap.bakRelPath || null;
        if (downBakRelPath) ws.baks.push(downBakRelPath);
        const downPopBak = () => {
          if (!downBakRelPath) return;
          const bakIdx = ws.baks.lastIndexOf(downBakRelPath);
          if (bakIdx >= 0) ws.baks.splice(bakIdx, 1);
        };
        try {
          yield () => unregisterProjectFn(ws.dir, registryPath);
        } catch (e) {
          downPopBak();
          let rolledBack = true;
          const rollbackErrors = [];
          try {
            const rb = swap.rollback();
            if (rb && rb.ok === false) rolledBack = false;
          } catch (err) {
            rolledBack = false;
            rollbackErrors.push({ entry: null, error: errorMessage(err) });
          }
          const states = computeItemStates(ws.dir, downBakAbsPath, ['AGENTS.md', 'CLAUDE.md']);
          return {
            ok: false,
            status: 500,
            code: 'unregister_failed',
            error: errorMessage(e),
            normalizedDir: ws.dir,
            rolledBack,
            itemStates: states.itemStates,
            itemStateMap: states.itemStateMap,
            inOriginal: states.inOriginal,
            inBak: states.inBak,
            missing: states.missing,
            swapOnly: true,
            agentsMdSigned: swap.agentsMdSigned === true,
            ...(rollbackErrors.length > 0 ? { rollbackErrors } : {}),
          };
        }
        const prevKindChangedAt = ws.kindChangedAt;
        ws.kind = 'chat';
        ws.kindChangedAt = nowIso(options);
        try {
          yield () => writeStoreFn(store, workspacesPath);
        } catch (e) {
          ws.kind = 'project';
          ws.kindChangedAt = prevKindChangedAt;
          downPopBak();
          let reregisterError = null;
          try {
            yield () => registerProjectFn(ws.dir, { mode: 'M' }, registryPath);
          } catch (err) {
            reregisterError = err;
          }
          let swapRolledBack = true;
          const swapRollbackErrors = [];
          try {
            const rb = swap.rollback();
            if (rb && rb.ok === false) swapRolledBack = false;
          } catch (err) {
            swapRolledBack = false;
            swapRollbackErrors.push({ entry: null, error: errorMessage(err) });
          }
          const rolledBack = swapRolledBack && !reregisterError;
          const rollbackErrors = [
            ...(reregisterError ? [{ entry: null, error: errorMessage(reregisterError) }] : []),
            ...swapRollbackErrors,
          ];
          const states = computeItemStates(ws.dir, downBakAbsPath, ['AGENTS.md', 'CLAUDE.md']);
          return {
            ok: false,
            status: 500,
            code: 'write_failed',
            error: errorMessage(e),
            normalizedDir: ws.dir,
            rolledBack,
            itemStates: states.itemStates,
            itemStateMap: states.itemStateMap,
            inOriginal: states.inOriginal,
            inBak: states.inBak,
            missing: states.missing,
            swapOnly: true,
            agentsMdSigned: swap.agentsMdSigned === true,
            ...(rollbackErrors.length > 0 ? { rollbackErrors } : {}),
          };
        }
        return {
          ...ws, ok: true, workspace: ws,
          swapOnly: true, agentsMdSigned: swap.agentsMdSigned === true,
        };
      }

      return { ...ws, ok: true, workspace: ws };
  } catch (e) {
    return { ok: false, status: 500, code: 'internal_error', error: errorMessage(e) };
  }
}

export function changeWorkspaceKind(id, payload = {}, opts = {}) {
  const options = opts && typeof opts === 'object' ? opts : {};
  const ctx = resolveMutationCtx(options, false);
  try {
    return withWorkspacesLock(
      () => runGenSync(changeWorkspaceKindLockedGen(id, payload, options, ctx)),
      ctx.workspacesPath,
    );
  } catch (e) {
    return { ok: false, status: 500, code: 'internal_error', error: errorMessage(e) };
  }
}

export async function changeWorkspaceKindAsync(id, payload = {}, opts = {}) {
  const options = opts && typeof opts === 'object' ? opts : {};
  const ctx = resolveMutationCtx(options, true);
  try {
    return await withWorkspacesLockAsync(
      () => runGenAsync(changeWorkspaceKindLockedGen(id, payload, options, ctx)),
      ctx.workspacesPath,
    );
  } catch (e) {
    return { ok: false, status: 500, code: 'internal_error', error: errorMessage(e) };
  }
}

function* deleteWorkspaceLockedGen(id, opts = {}, ctx) {
  const options = opts && typeof opts === 'object' ? opts : {};
  const {
    workspacesPath, registryPath, writeStoreFn, registerProjectFn, unregisterProjectFn,
  } = ctx;
  try {
      const store = readStoreUnlocked(workspacesPath);
      const idx = store.workspaces.findIndex((w) => w.id === id);
      if (idx < 0) {
        return { ok: false, status: 404, code: 'not_found', error: '工作区不存在' };
      }
      const ws = store.workspaces[idx];
      if (ws.kind === 'project') {
        const rotating = checkRotatingBlocker(ws.dir, options);
        if (rotating) {
          return {
            ok: false,
            status: 409,
            code: 'rotating',
            error: rotating.reason,
            reason: rotating.reason,
          };
        }
        try {
          yield () => unregisterProjectFn(ws.dir, registryPath);
        } catch (e) {
          return { ok: false, status: 500, code: 'unregister_failed', error: errorMessage(e) };
        }
      }
      const [removed] = store.workspaces.splice(idx, 1);
      try {
        yield () => writeStoreFn(store, workspacesPath);
      } catch (e) {
        let rolledBack = true;
        if (removed.kind === 'project') {
          try {
            yield () => registerProjectFn(removed.dir, { mode: 'M' }, registryPath);
          } catch {
            rolledBack = false;
          }
        }
        return {
          ok: false, status: 500, code: 'write_failed', error: errorMessage(e), rolledBack, id: removed.id, dir: removed.dir,
        };
      }
      return { ok: true, deleted: true, id: removed.id, dir: removed.dir, workspace: removed };
  } catch (e) {
    return { ok: false, status: 500, code: 'internal_error', error: errorMessage(e) };
  }
}

export function deleteWorkspace(id, opts = {}) {
  const options = opts && typeof opts === 'object' ? opts : {};
  const ctx = resolveMutationCtx(options, false);
  try {
    return withWorkspacesLock(
      () => runGenSync(deleteWorkspaceLockedGen(id, options, ctx)),
      ctx.workspacesPath,
    );
  } catch (e) {
    return { ok: false, status: 500, code: 'internal_error', error: errorMessage(e) };
  }
}

export async function deleteWorkspaceAsync(id, opts = {}) {
  const options = opts && typeof opts === 'object' ? opts : {};
  const ctx = resolveMutationCtx(options, true);
  try {
    return await withWorkspacesLockAsync(
      () => runGenAsync(deleteWorkspaceLockedGen(id, options, ctx)),
      ctx.workspacesPath,
    );
  } catch (e) {
    return { ok: false, status: 500, code: 'internal_error', error: errorMessage(e) };
  }
}

export function findActiveSeatByTerminal(terminalTarget, opts = {}) {
  const options = opts && typeof opts === 'object' ? opts : {};
  if (typeof terminalTarget !== 'string' && typeof terminalTarget !== 'number') return null;
  const target = String(terminalTarget).trim();
  if (!target || target === '—' || target === '-') return null;
  const workspacesPath = resolveWorkspacesPath(options);
  const registryPath = resolveRegistryPath(options);
  const snapshot = normalizeSnapshot(options);

  const projectDirs = [];
  const workspaceIdByDir = new Map();
  const seen = new Set();
  const addDir = (rawDir, workspaceId) => {
    if (typeof rawDir !== 'string' || rawDir.trim() === '' || rawDir.includes('\0')) return;
    const dir = normalizeDir(rawDir);
    if (workspaceId && !workspaceIdByDir.has(dir)) workspaceIdByDir.set(dir, workspaceId);
    if (!seen.has(dir)) {
      seen.add(dir);
      projectDirs.push(dir);
    }
  };

  try {
    const store = readStoreUnlocked(workspacesPath);
    for (const ws of store.workspaces) addDir(ws.dir, ws.id);
  } catch { /* ignore */ }
  try {
    const registry = readRegistry(registryPath);
    const projects = Array.isArray(registry?.projects) ? registry.projects : [];
    for (const p of projects) addDir(p?.dir, null);
  } catch { /* ignore */ }

  for (const projectDir of projectDirs) {
    const { members, seatEnvs } = parseRosterForWorkspace(projectDir);
    if (members.length === 0) continue;
    const seatByName = new Map();
    for (const s of seatEnvs) {
      const n = String(s?.name || '').trim();
      if (n && !seatByName.has(n)) seatByName.set(n, s);
    }
    for (const member of members) {
      const hcTerm = String(member?.hcTerm || '').trim();
      if (!hcTerm || hcTerm === '—' || hcTerm === '-') continue;
      let matched = hcTerm === target;
      if (!matched) {
        for (const t of snapshot) {
          const fields = terminalFields(t);
          if (fields.includes(hcTerm) && fields.includes(target)) {
            matched = true;
            break;
          }
        }
      }
      if (!matched) {
        const resolved = resolveTerminalForMember(hcTerm, snapshot);
        if (resolved !== null && String(resolved) === target) matched = true;
      }
      if (matched) {
        return {
          projectDir,
          workspaceId: workspaceIdByDir.get(projectDir) ?? null,
          member: enrichMember(projectDir, member, seatByName, snapshot),
        };
      }
    }
  }
  return null;
}

export async function findActiveSeatByTerminalAsync(terminalTarget, opts = {}) {
  return findActiveSeatByTerminal(terminalTarget, opts);
}

/**
 * T608 (I-337)：批量单次建索引匹配终端快照与在职席位。
 * 一轮只读一次 workspaces.json、projects.json 与每个项目的 ledger/roster.md，
 * 建 hcTerm 内存索引后 O(1) 批量匹配快照内全部终端，避免按「终端×标识」重复读盘解析。
 * 返回 Map<terminalIdentifier, { projectDir, workspaceId, member }>。
 */
export async function findActiveSeatsForSnapshotAsync(terminalsSnapshot, opts = {}) {
  const options = opts && typeof opts === 'object' ? opts : {};
  const workspacesPath = resolveWorkspacesPath(options);
  const registryPath = resolveRegistryPath(options);
  const outWatchedPaths = options.outWatchedPaths instanceof Set ? options.outWatchedPaths : null;
  if (outWatchedPaths) {
    outWatchedPaths.add(workspacesPath);
    outWatchedPaths.add(registryPath);
  }
  const snapshot = normalizeSnapshot({ ...options, terminalsSnapshot });
  const result = new Map();

  const projectDirs = [];
  const workspaceIdByDir = new Map();
  const seen = new Set();
  const addDir = (rawDir, workspaceId) => {
    if (typeof rawDir !== 'string' || rawDir.trim() === '' || rawDir.includes('\0')) return;
    const dir = normalizeDir(rawDir);
    if (workspaceId && !workspaceIdByDir.has(dir)) workspaceIdByDir.set(dir, workspaceId);
    if (!seen.has(dir)) {
      seen.add(dir);
      projectDirs.push(dir);
    }
  };

  try {
    const store = readStoreUnlocked(workspacesPath);
    for (const ws of store.workspaces) addDir(ws.dir, ws.id);
  } catch { /* ignore */ }
  try {
    const registry = readRegistry(registryPath);
    const projects = Array.isArray(registry?.projects) ? registry.projects : [];
    for (const p of projects) addDir(p?.dir, null);
  } catch { /* ignore */ }

  if (outWatchedPaths) {
    for (const dir of projectDirs) outWatchedPaths.add(join(dir, 'ledger', 'roster.md'));
  }
  if (snapshot.length === 0 || projectDirs.length === 0) return result;

  // 一轮每个项目只读并解析一次 roster.md，按 hcTerm 建先命中优先索引
  const seatsByHcTerm = new Map();
  for (let i = 0; i < projectDirs.length; i += 1) {
    if (i > 0) await new Promise((r) => setImmediate(r));
    const projectDir = projectDirs[i];
    const { members, seatEnvs } = parseRosterForWorkspace(projectDir);
    if (members.length === 0) continue;
    const seatByName = new Map();
    for (const s of seatEnvs) {
      const n = String(s?.name || '').trim();
      if (n && !seatByName.has(n)) seatByName.set(n, s);
    }
    const workspaceId = workspaceIdByDir.get(projectDir) ?? null;
    for (const member of members) {
      const hcTerm = String(member?.hcTerm || '').trim();
      if (!hcTerm || hcTerm === '—' || hcTerm === '-') continue;
      if (!seatsByHcTerm.has(hcTerm)) {
        seatsByHcTerm.set(hcTerm, { projectDir, workspaceId, member, seatByName, enriched: null });
      }
    }
  }

  if (seatsByHcTerm.size === 0) return result;

  const extraKeys = ['pane_id', 'terminal_id', 'pane'];
  const getSeatHit = (seat) => {
    if (!seat.enriched) {
      seat.enriched = {
        projectDir: seat.projectDir,
        workspaceId: seat.workspaceId,
        member: enrichMember(seat.projectDir, seat.member, seat.seatByName, snapshot),
      };
    }
    return seat.enriched;
  };

  for (const t of snapshot) {
    const ids = terminalFields(t);
    if (t && typeof t === 'object') {
      for (const k of extraKeys) {
        const v = t[k];
        if ((typeof v === 'string' && v.trim() !== '') || (typeof v === 'number' && Number.isFinite(v))) {
          const s = String(v);
          if (!ids.includes(s)) ids.push(s);
        }
      }
    }
    if (ids.length === 0) continue;
    let matchedSeat = null;
    for (const id of ids) {
      const candidate = seatsByHcTerm.get(id);
      if (candidate) {
        matchedSeat = candidate;
        break;
      }
    }
    if (!matchedSeat) continue;
    const hit = getSeatHit(matchedSeat);
    for (const id of ids) {
      if (!result.has(id)) result.set(id, hit);
    }
  }
  return result;
}
