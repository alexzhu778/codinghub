// 邮局步骤层：投递锁（.deliver.lock TTL/续期）与 PTY 阶段标签/锁（阶段 092 S1a 原样迁出）。
import { existsSync, lstatSync, mkdirSync, readFileSync, renameSync, unlinkSync, writeFileSync } from 'node:fs';
import { createRequire } from 'node:module';
import { randomUUID } from 'node:crypto';
import { dirname, join } from 'node:path';
import {
  DELIVER_LOCK_FILENAME, DELIVER_LOCK_TTL_MS, LOCK_RENEW_MS, MAIL_PHASE_LABEL, MAIL_UNTIL_LABEL,
} from '../constants.mjs';
import { runHcAsync } from './identity.mjs';
import { PTY_LOCK_AT_LABEL, PTY_LOCK_LABEL, PTY_LOCK_MSG_LABEL, PTY_LOCK_TTL_LABEL, sanitizeLockValue } from '../../pty-lock.mjs';
import { assertWritableRoot } from '../../test-guard.mjs';


// ---------- 投递锁（work/mail/<role>/.deliver.lock：O_EXCL、TTL 120s、30s 续期、过期可夺） ----------

function deliverLockPath(root, role) {
  return join(root, 'work', 'mail', role, DELIVER_LOCK_FILENAME);
}

// ---------- 跨进程排他元锁（内核 SQLite BEGIN IMMEDIATE：仅保护临界区内同步文件操作） ----------

const sleep = (ms) => new Promise((resolve) => { setTimeout(resolve, ms); });

const _req = createRequire(import.meta.url);
let _sqliteMod = null;
function getSqlite() {
  if (!_sqliteMod) _sqliteMod = _req('node:sqlite');
  return _sqliteMod;
}

function deliverLockMutexPath(lockFile) { return `${lockFile}.db`; }

function isSqliteBusyError(err) {
  const code = Number(err?.errcode);
  return code === 5 || code === 6 || code === 517 || /\b(locked|busy)\b/i.test(String(err?.message ?? ''));
}

async function withDeliverLockMutex(lockFile, fn, { timeoutMs = 2000 } = {}) {
  let DatabaseSync;
  try {
    ({ DatabaseSync } = getSqlite());
  } catch (e) {
    return { ok: false, error: `sqlite_unavailable: ${String(e?.message ?? e)}` };
  }
  const mutexPath = deliverLockMutexPath(lockFile);
  let db;
  try {
    db = new DatabaseSync(mutexPath);
  } catch (e) {
    return { ok: false, error: String(e?.message ?? e) };
  }
  try {
    try {
      db.exec('PRAGMA busy_timeout = 0');
      db.exec('PRAGMA journal_mode = MEMORY');
    } catch (e) {
      return { ok: false, error: String(e?.message ?? e) };
    }
    const startedAt = Date.now();
    for (;;) {
      try {
        db.exec('BEGIN IMMEDIATE');
        break;
      } catch (e) {
        if (isSqliteBusyError(e)) {
          if (Date.now() - startedAt >= timeoutMs) return { ok: false, error: 'lock_mutex_timeout' };
          await sleep(5 + Math.floor(Math.random() * 10));
          continue;
        }
        return { ok: false, error: String(e?.message ?? e) };
      }
    }
    try {
      return fn();
    } finally {
      try { db.exec('ROLLBACK'); } catch { /* ignore */ }
    }
  } catch (e) {
    return { ok: false, error: String(e?.message ?? e) };
  } finally {
    try { db.close(); } catch { /* ignore */ }
  }
}

function withDeliverLockMutexSync(lockFile, fn, { busyTimeoutMs = 150 } = {}) {
  let DatabaseSync;
  try {
    ({ DatabaseSync } = getSqlite());
  } catch (e) {
    return { ok: false, error: `sqlite_unavailable: ${String(e?.message ?? e)}` };
  }
  const mutexPath = deliverLockMutexPath(lockFile);
  let db;
  try {
    db = new DatabaseSync(mutexPath);
  } catch (e) {
    return { ok: false, error: String(e?.message ?? e) };
  }
  try {
    const timeout = Math.max(0, Math.floor(Number(busyTimeoutMs) || 0));
    try {
      db.exec(`PRAGMA busy_timeout = ${timeout}`);
      db.exec('PRAGMA journal_mode = MEMORY');
    } catch (e) {
      return { ok: false, error: String(e?.message ?? e) };
    }
    try {
      db.exec('BEGIN IMMEDIATE');
    } catch (e) {
      if (isSqliteBusyError(e)) return { ok: false, error: 'lock_mutex_timeout' };
      return { ok: false, error: String(e?.message ?? e) };
    }
    try {
      return fn();
    } finally {
      try { db.exec('ROLLBACK'); } catch { /* ignore */ }
    }
  } catch (e) {
    return { ok: false, error: String(e?.message ?? e) };
  } finally {
    try { db.close(); } catch { /* ignore */ }
  }
}

function readDeliverLock(root, role) {
  try {
    const j = JSON.parse(readFileSync(deliverLockPath(root, role), 'utf8'));
    return j && typeof j === 'object'
      ? {
        pid: Number(j.pid),
        owner: String(j.owner ?? ''),
        at: Number(j.at),
        ...(typeof j.token === 'string' && j.token ? { token: j.token } : {}),
      }
      : null;
  } catch { return null; }
}

const deliverLockFresh = (rec, nowMs) => Boolean(rec && Number.isFinite(rec.at) && nowMs - rec.at < DELIVER_LOCK_TTL_MS);

/** F6：锁标签清理只认「新鲜 timestamp + 存活 pid」；新鲜 timestamp + 已死 pid 视为无主。 */
function deliverLockOwnerAlive(rec, nowMs) {
  if (!deliverLockFresh(rec, nowMs)) return false;
  const pid = Number(rec?.pid);
  if (!Number.isInteger(pid) || pid <= 0) return false;
  try { process.kill(pid, 0); return true; } catch (e) { return e?.code === 'EPERM'; }
}

/** 该收件人当前是否存在有效投递锁（崩溃恢复 / 暂存恢复的「在途」判据；TTL 语义不变）。 */
export function hasFreshDeliverLock(root, role, nowMs = Date.now()) {
  return deliverLockFresh(readDeliverLock(root, role), nowMs);
}

/** 取投递锁：O_EXCL（wx）写 {pid,owner,token,at}；EEXIST 时过期锁（TTL 120s）可夺；失败返回 {ok:false,error}。 */
export async function acquireDeliverLock(ctx, role, opts = {}) {
  assertWritableRoot(ctx?.root, 'mail.deliverLock');
  const file = deliverLockPath(ctx.root, role);
  try { mkdirSync(dirname(file), { recursive: true }); } catch { /* 已存在 */ }
  return withDeliverLockMutex(file, () => {
    const write = () => {
      const nowMs = ctx.now();
      const token = `${process.pid}-${nowMs}-${randomUUID()}`;
      writeFileSync(file, `${JSON.stringify({ pid: process.pid, owner: 'courier', token, at: nowMs })}\n`, { flag: 'wx' });
      return { at: nowMs, token };
    };
    try {
      const written = write();
      return { ok: true, at: written.at, token: written.token, stole: false };
    } catch (e) {
      if (e?.code !== 'EEXIST') return { ok: false, error: String(e?.message ?? e) };
      let stBefore;
      try { stBefore = lstatSync(file); } catch { return { ok: false, error: 'lock_steal_raced' }; }
      const rec = readDeliverLock(ctx.root, role);
      if (deliverLockFresh(rec, ctx.now())) return { ok: false, error: 'lock_busy' };
      let stCheck;
      try { stCheck = lstatSync(file); } catch { return { ok: false, error: 'lock_steal_raced' }; }
      if (stCheck.ino !== stBefore.ino || stCheck.mtimeMs !== stBefore.mtimeMs) {
        return { ok: false, error: 'lock_steal_raced' };
      }
      const staleTmp = join(dirname(file), `${DELIVER_LOCK_FILENAME}.stale-${process.pid}-${ctx.now()}-${Math.random().toString(16).slice(2)}`);
      try {
        renameSync(file, staleTmp);
      } catch {
        return { ok: false, error: 'lock_steal_raced' };
      }
      try { unlinkSync(staleTmp); } catch { /* ignore */ }
      try {
        const written = write();
        return { ok: true, at: written.at, token: written.token, stole: true };
      } catch (e2) {
        return { ok: false, error: e2?.code === 'EEXIST' ? 'lock_busy' : String(e2?.message ?? e2) };
      }
    }
  }, opts);
}

async function acquirePtyLockAsync(ctx, term, { reason = '', message = '', ttlMs = null } = {}) {
  const reasonVal = sanitizeLockValue(reason, 200) || 'pty_lock';
  const msgVal = sanitizeLockValue(message, 200);
  const lockedAt = ctx.now();
  const args = [
    'label',
    String(term ?? ''),
    `${PTY_LOCK_LABEL}=${reasonVal}`,
    `${PTY_LOCK_MSG_LABEL}=${msgVal}`,
    `${PTY_LOCK_AT_LABEL}=${lockedAt}`,
  ];
  const ttlNum = Number(ttlMs);
  if (Number.isFinite(ttlNum) && ttlNum > 0) args.push(`${PTY_LOCK_TTL_LABEL}=${Math.floor(ttlNum)}`);
  const result = await runHcAsync(ctx, args, 15_000);
  return { ok: result?.status === 0, reason: reasonVal, message: msgVal, lockedAt, result };
}

async function releasePtyLockAsync(ctx, term) {
  const result = await runHcAsync(
    ctx,
    ['label', String(term ?? ''), `${PTY_LOCK_LABEL}=`, `${PTY_LOCK_MSG_LABEL}=`, `${PTY_LOCK_AT_LABEL}=`],
    15_000,
  );
  return { ok: result?.status === 0, result };
}

/** 续期（每 30s）：到期才重写 {at}；PTY 锁已挂时同步重刷 pty_lock 标签（at+ttl）。 */
async function renewLocks(ctx, role, lockState, term, ptyLockParams) {
  if (!lockState) return;
  if (ctx.now() - lockState.lastRenew < LOCK_RENEW_MS) return;
  assertWritableRoot(ctx.root, 'mail.deliverLock');
  const lockFile = deliverLockPath(ctx.root, role);
  let matched = false;
  await withDeliverLockMutex(lockFile, () => {
    const cur = readDeliverLock(ctx.root, role);
    if (!cur || cur.pid !== process.pid) return;
    if (lockState.token && cur.token && cur.token !== lockState.token) return;
    matched = true;
    lockState.lastRenew = ctx.now();
    const tmpFile = join(dirname(lockFile), `${DELIVER_LOCK_FILENAME}.tmp-${process.pid}-${ctx.now()}-${Math.random().toString(16).slice(2)}`);
    try {
      writeFileSync(tmpFile, `${JSON.stringify({ pid: process.pid, owner: 'courier', ...(cur.token ? { token: cur.token } : {}), at: ctx.now() })}\n`, 'utf8');
      renameSync(tmpFile, lockFile);
    } catch {
      try { unlinkSync(tmpFile); } catch { /* ignore */ }
      /* 续期失败不阻断（TTL 120s 仍有余量） */
    }
  });
  if (!matched) return;
  if (term && ptyLockParams) {
    try { await acquirePtyLockAsync(ctx, term, ptyLockParams); } catch { /* 同上 */ }
  }
}

function releaseDeliverLockCritical(root, role, file, expectedToken) {
  const rec = readDeliverLock(root, role);
  if (!rec) return { ok: true, released: false };
  if (rec.pid !== process.pid || (expectedToken && rec.token && rec.token !== expectedToken)) {
    return { ok: true, released: false, mismatch: true };
  }
  try {
    unlinkSync(file);
    return { ok: true, released: true };
  } catch (e) {
    if (e?.code === 'ENOENT') return { ok: true, released: false };
    return { ok: false, released: false, error: String(e?.message ?? e) };
  }
}

/** 异步释放投递锁（只删自己 pid 的锁，防误删他人新锁；传 expectedToken 时再核 token）。 */
export async function releaseDeliverLockAsync(ctx, role, expectedToken = null, opts = {}) {
  assertWritableRoot(ctx?.root, 'mail.deliverLock');
  const file = deliverLockPath(ctx.root, role);
  if (!existsSync(dirname(file))) return { ok: true, released: false };
  const res = await withDeliverLockMutex(file, () => releaseDeliverLockCritical(ctx.root, role, file, expectedToken), opts);
  if (res && res.ok === false && !('released' in res)) return { ok: false, released: false, error: res.error };
  return res;
}

/** 同步释放投递锁（只删自己 pid 的锁，防误删他人新锁；传 expectedToken 时再核 token）。 */
export function releaseDeliverLock(ctx, role, expectedToken = null, opts = {}) {
  assertWritableRoot(ctx?.root, 'mail.deliverLock');
  const file = deliverLockPath(ctx.root, role);
  if (!existsSync(dirname(file))) return { ok: true, released: false };
  const res = withDeliverLockMutexSync(file, () => releaseDeliverLockCritical(ctx.root, role, file, expectedToken), opts);
  if (res && res.ok === false && !('released' in res)) return { ok: false, released: false, error: res.error };
  return res;
}

// ---------- 标签助手 ----------

/** mail_phase / mail_until 标签（phase 空串=清除两标签）。 */
async function setMailPhaseLabelsAsync(ctx, term, phase, until) {
  const untilVal = phase ? String(Number(until) || 0) : '';
  return await runHcAsync(ctx, ['label', String(term ?? ''), `${MAIL_PHASE_LABEL}=${phase ?? ''}`, `${MAIL_UNTIL_LABEL}=${untilVal}`], 15_000);
}

/** 清 pty_lock_ttl 标签（unlock / 启动清理；与 releasePtyLock 三标签分开写，保持旧接口标签清单不变）。 */
async function clearTtlLabelAsync(ctx, term) {
  return await runHcAsync(ctx, ['label', String(term ?? ''), `${PTY_LOCK_TTL_LABEL}=`], 15_000);
}

export { readDeliverLock, deliverLockFresh, deliverLockOwnerAlive, acquirePtyLockAsync, releasePtyLockAsync, renewLocks, setMailPhaseLabelsAsync, clearTtlLabelAsync };
