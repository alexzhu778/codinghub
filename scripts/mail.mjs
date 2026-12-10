#!/usr/bin/env node
// 邮局存储与信件账务 v1（D-022 D1 / 阶段 079 S3）—— work/mail/<收件人>/ 一信一 JSON
//
// 目录流转：queue/（queued|claimed|sending）→ delivered/ 或 dead/（跨目录 renameSync；同目录状态更新 tmp+rename）。
// 文件名 <ts13>-<seq6>-<发件人消毒>.json（同毫秒 seq+1；tmp + linkSync 防 20 进程并发抢号零丢失），字典序即 FIFO。
// 邮局日志按角色分卷（084 S8 / D-026）：work/mail/<role>/log/<起>-<止>.log，每卷默认 500 条；
// 每行 `<seq>\t<ISO 时间>\t<from>\t<to>\t<id>\t<事件>\t<原因码或空>`，不记正文。
// log/INDEX.md 记录卷名 / 序号区间 / 首末条时间；log/.letter-state.json 维护信件最后事件用于 hold 去重。
// CLI（宿主机只读自由；retry 仅宿主机 human）：
//   node scripts/mail.mjs read [--project-root <dir>]          # 本人未读信 FIFO 输出并标记已读
//   node scripts/mail.mjs ls [<role>] [--project-root <dir>]
//   node scripts/mail.mjs show <role> <id> [--project-root <dir>]
//   node scripts/mail.mjs retry <role> <id> [--project-root <dir>]

import { createHash } from 'node:crypto';
import {
  appendFileSync,
  chmodSync,
  closeSync,
  existsSync,
  linkSync,
  lstatSync,
  mkdirSync,
  openSync,
  readFileSync,
  readdirSync,
  realpathSync,
  renameSync,
  rmdirSync,
  statSync,
  unlinkSync,
  writeFileSync,
  writeSync,
} from 'node:fs';
import { basename, dirname, join } from 'node:path';
import { fileURLToPath } from 'node:url';
import { parseRoster, findProjectRoot } from './roster.mjs';
import { getEngineSpec, getMailSpec } from './engines.mjs';
import { resolveFromProcAncestry, hcGet } from './hc.mjs';
import { buildProtocolMessage } from './protocol.mjs';
import { assertNotInSubcli } from './identity.mjs';
import { buildRearmInstruction, resolveWatchDir } from './mail/channels/watch.mjs';
import { assertWritableRoot } from './test-guard.mjs';

export const MAIL_ID_RE = /^\d{13}-\d{6}-[A-Za-z0-9_-]+$/; // 信件 ID = 文件名去 .json
export const MAIL_LOG_VOLUME_SIZE = 500; // 单卷默认 500 条；测试可用 MAIL_LOG_VOLUME_SIZE 显式覆盖
const MAIL_LOG_VOLUME_ENV = 'MAIL_LOG_VOLUME_SIZE';
const MAIL_LOG_LOCK_NAME = '.mail-log.lock';
const MAIL_LOG_INDEX_NAME = 'INDEX.md';
const MAIL_LOG_INDEX_STATE_NAME = '.mail-log-index.json';
const MAIL_LOG_LETTER_STATE_NAME = '.letter-state.json';
const MAIL_LOG_LETTER_STATE_MAX = 512;
const MAIL_LOG_TERMINAL_EVENTS = new Set(['read', 'dead', 'recalled', 'superseded', 'expired', 'delivered']);
const LOG_WAIT_CELL = new Int32Array(new SharedArrayBuffer(4));
const DEFAULT_TTL_MS = 24 * 60 * 60 * 1000; // 信件默认有效期 24h（D-022 已确认默认值）
const DELIVERED_RETENTION_MS = 7 * 24 * 60 * 60 * 1000; // delivered/ 保留 7 天后清理
const MAIL_TTL_MS = () => (Number(process.env.MAIL_TTL_MS) || DEFAULT_TTL_MS);
/** 普通信件 TTL（ms）：mail-admin requeue 用它重算 expiresAt（测试经 MAIL_TTL_MS 缩短）。 */
export const mailTtlMs = () => MAIL_TTL_MS();

const sha256Hex = (s) => createHash('sha256').update(s, 'utf8').digest('hex');
const pad6 = (n) => String(n).padStart(6, '0');
/** 原生会话 ID 规范化：空串/全空白/占位符 '—' 一律视为无 ID（null）。 */
export function normalizeNativeId(raw) {
  const s = String(raw ?? '').trim();
  return s && s !== '—' ? s : null;
}
const sanitizeRole = (raw) =>
  String(raw ?? 'unknown').replace(/[^A-Za-z0-9_-]/g, '_').replace(/^_+/, '').slice(0, 64) || 'unknown';

/** 邮局日志目录（分卷 + INDEX.md + 锁文件；只算路径不建目录）。 */
export function mailLogDir(root, role) {
  return join(root, 'work', 'mail', role, 'log');
}

/** 日志卷大小：默认 500；仅当测试显式注入 MAIL_LOG_VOLUME_SIZE 时覆盖。 */
export function mailLogVolumeSize(env = process.env) {
  const n = Number(env?.[MAIL_LOG_VOLUME_ENV]);
  return Number.isInteger(n) && n > 0 ? n : MAIL_LOG_VOLUME_SIZE;
}

function logSleepSync(ms) {
  if (Number(ms) > 0) Atomics.wait(LOG_WAIT_CELL, 0, 0, Number(ms));
}

/**
 * 跨进程文件锁（O_EXCL 原子创建 + stale 超时兜底 + 毫秒退避重试；零子进程）。
 * 获取失败按 EEXIST 退避；stale 锁（默认 60s 未更新）直接清理后重试；finally 必释放。
 */
export function withLogLock(lockPath, fn, { timeoutMs = 15_000, staleMs = 60_000 } = {}) {
  assertWritableRoot(lockPath, 'mail.logLock');
  const dir = dirname(lockPath);
  mkdirSync(dir, { recursive: true });
  const started = Date.now();
  let fd = null;
  for (;;) {
    try {
      fd = openSync(lockPath, 'wx', 0o600);
      try { writeSync(fd, `${process.pid}\t${Date.now()}\n`); } catch { /* 诊断信息失败不影响锁 */ }
      break;
    } catch (e) {
      if (e?.code !== 'EEXIST') throw e;
      try {
        const st = statSync(lockPath);
        if (Date.now() - st.mtimeMs > staleMs) {
          try { unlinkSync(lockPath); } catch { /* 已被别人清理 */ }
          continue;
        }
      } catch { /* 锁刚被释放：立即重试 */ }
      if (Date.now() - started >= timeoutMs) {
        throw Object.assign(new Error(`withLogLock: 获取锁超时 ${lockPath}`), { code: 'E_LOG_LOCK_TIMEOUT' });
      }
      logSleepSync(2 + Math.floor(Math.random() * 8));
    }
  }
  try {
    return fn();
  } finally {
    if (fd !== null) { try { closeSync(fd); } catch { /* ignore */ } }
    try { unlinkSync(lockPath); } catch { /* 已被 stale 清理 */ }
  }
}

/** 邮局路径视图（只算路径不建目录）。 */
function mailPaths(root, role) {
  const dir = join(root, 'work', 'mail', role);
  return {
    dir,
    queue: join(dir, 'queue'),
    delivered: join(dir, 'delivered'),
    dead: join(dir, 'dead'),
    stash: join(dir, '.stash'),
    logDir: join(dir, 'log'),
  };
}

/** 确保邮局四目录齐全（queue/delivered/dead/.stash；AGENTS.md work/mail/ 契约布局）。 */
function ensureMailOffice(root, role) {
  const p = mailPaths(root, role);
  for (const d of [p.queue, p.delivered, p.dead, p.stash]) mkdirSync(d, { recursive: true });
  return p;
}

/** 收件人信箱清单（work/mail/ 下含 queue 子目录者），字典序。 */
export function listMailRoles(root) {
  const base = join(root, 'work', 'mail');
  let entries = [];
  try { entries = readdirSync(base, { withFileTypes: true }); } catch { return []; }
  return entries
    .filter((e) => e.isDirectory() && existsSync(join(base, e.name, 'queue')))
    .map((e) => e.name)
    .sort();
}

/** 同毫秒已在场（queue+delivered+dead 全目录扫描）的最大 seq + 1，保证 ID 全局唯一。 */
function nextSeqForTs(office, ts) {
  const prefix = `${ts}-`;
  let seq = 0;
  for (const dirName of ['queue', 'delivered', 'dead']) {
    let names = [];
    try { names = readdirSync(office[dirName]); } catch { continue; }
    for (const f of names) {
      if (!f.startsWith(prefix) || !f.endsWith('.json') || f.startsWith('.')) continue;
      const m = /^(\d+)-/.exec(f.slice(prefix.length));
      const s = m ? Number(m[1]) : -1;
      if (Number.isFinite(s) && s >= seq) seq = s + 1;
    }
  }
  return seq;
}

/** 原子新建信件：tmp + linkSync（EEXIST=同毫秒并发抢号 → 重扫 seq 重试），杜绝半截文件与覆盖丢信。 */
function writeNewLetter(office, ts, fromSafe, buildRecord) {
  const dir = office.queue;
  for (;;) {
    const id = `${ts}-${pad6(nextSeqForTs(office, ts))}-${fromSafe}`;
    const name = `${id}.json`;
    const body = `${JSON.stringify(buildRecord(id), null, 2)}\n`;
    const tmp = join(dir, `.${name}.tmp-${process.pid}-${Date.now()}-${Math.random().toString(16).slice(2)}`);
    writeFileSync(tmp, body, 'utf8');
    try {
      linkSync(tmp, join(dir, name));
      try { unlinkSync(tmp); } catch { /* ignore */ }
      return id;
    } catch (e) {
      try { unlinkSync(tmp); } catch { /* ignore */ }
      if (e?.code === 'EEXIST') continue; // 同毫秒并发抢号，重扫后重试
      throw e;
    }
  }
}

/**
 * 入队（D1）：sha256 摘要 + 去重 + 原子落盘，0 秒返回 { id, deduped }。
 * 去重：queue/ 内已有同 from、同 to（即同信箱）、同 sha256、同预定目标且未投出的信 → 记 dedup 并返回既有 ID。
 * targetTerm/targetEngine（080 F1 / C097，向后兼容可选）：发件方落盘时预定的窗格地址与引擎；
 * 投递方（tick 或同步入口）一律按落盘目标走，绝不回落到 roster 默认窗格。缺省 null = legacy 无目标信。
 */
function atomicWriteFileSync(file, content, encoding = 'utf8') {
  mkdirSync(dirname(file), { recursive: true });
  const tmp = join(dirname(file), `.${basename(file)}.tmp-${process.pid}-${Date.now()}-${Math.random().toString(16).slice(2)}`);
  writeFileSync(tmp, content, encoding);
  try {
    renameSync(tmp, file);
  } catch (e) {
    try { unlinkSync(tmp); } catch { /* ignore */ }
    throw e;
  }
}

function isLockPidAlive(pid) {
  if (!Number.isInteger(pid) || pid <= 0) return false;
  try { process.kill(pid, 0); return true; } catch (e) { return e?.code === 'EPERM'; }
}

/**
 * B2-mail：同收件人轻量文件锁（O_EXCL `wx` 原子创建 + 过期/死进程 inode 复核清理），
 * 用于串行化并发 enqueueMail 去重与并发 readOwnMailbox 消费，杜绝竞态穿透。
 */
function withMailFileLock(lockFile, fn, { staleMs = 10_000, maxWaitMs = 2_000 } = {}) {
  mkdirSync(dirname(lockFile), { recursive: true });
  const deadline = Date.now() + maxWaitMs;
  let acquired = false;
  const payload = () => `${JSON.stringify({ pid: process.pid, ts: Date.now() })}\n`;
  while (!acquired) {
    try {
      writeFileSync(lockFile, payload(), { flag: 'wx' });
      acquired = true;
      break;
    } catch (e) {
      if (e?.code !== 'EEXIST') break;
      try {
        const stBefore = lstatSync(lockFile);
        const rec = JSON.parse(readFileSync(lockFile, 'utf8'));
        const pid = Number(rec?.pid);
        const ts = Number(rec?.ts);
        const stale = !Number.isFinite(ts) || (Date.now() - ts > staleMs) || !isLockPidAlive(pid);
        if (stale) {
          const stCheck = lstatSync(lockFile);
          if (stCheck.ino === stBefore.ino && stCheck.mtimeMs === stBefore.mtimeMs) {
            const staleTmp = `${lockFile}.stale-${process.pid}-${Date.now()}-${Math.random().toString(16).slice(2)}`;
            try {
              renameSync(lockFile, staleTmp);
              try { unlinkSync(staleTmp); } catch { /* ignore */ }
            } catch { /* 已被竞态方清理 */ }
          }
          continue;
        }
      } catch {
        // 锁文件刚被释放或半写，下一轮重试
      }
      if (Date.now() >= deadline) break;
      // 短暂退避（纯同步、无 Atomics.wait，兼容主线程与单测）
      const waitUntil = Date.now() + 5;
      while (Date.now() < waitUntil) { /* spin */ }
    }
  }
  try {
    return fn();
  } finally {
    if (acquired) {
      try {
        const cur = JSON.parse(readFileSync(lockFile, 'utf8'));
        if (Number(cur?.pid) === process.pid) unlinkSync(lockFile);
      } catch { /* ignore */ }
    }
  }
}

export function enqueueMail(root, { from, to, type = null, system = false, signed, now = Date.now(), targetTerm = null, targetEngine = null, sessionScoped = false, boundNativeId = null, urgent = false }) {
  assertWritableRoot(root, 'mail.enqueueMail');
  if (!to || typeof to !== 'string') throw new Error('enqueueMail: 缺少收件人 to');
  if (typeof signed !== 'string' || signed.length === 0) throw new Error('enqueueMail: 信件正文 signed 不能为空');
  const office = ensureMailOffice(root, to);
  const fromRole = typeof from === 'string' && from ? from : 'unknown';
  const wantTerm = targetTerm ? String(targetTerm) : null;
  const wantEngine = targetEngine ? String(targetEngine) : null;
  const wantSessionScoped = Boolean(sessionScoped);
  const wantUrgent = Boolean(urgent);
  const wantBoundNativeId = (boundNativeId && String(boundNativeId).trim() && String(boundNativeId).trim() !== '—') ? String(boundNativeId).trim() : null;
  const sha = sha256Hex(signed);
  const enqueueLockFile = join(office.dir, '.enqueue.lock');
  return withMailFileLock(enqueueLockFile, () => {
  // 去重扫描（只看 queue/：delivered/dead 已终结，允许同文重发新信）；目标/结构化标记不同不得命中。
  for (const f of readdirSyncSafe(office.queue)) {
    if (!f.endsWith('.json') || f.startsWith('.')) continue;
    try {
      const rec = JSON.parse(readFileSync(join(office.queue, f), 'utf8'));
      const sameTarget = (rec?.targetTerm ?? null) === wantTerm && (rec?.targetEngine ?? null) === wantEngine;
      // C263~C266：结构化标记（sessionScoped/urgent/boundNativeId）不再参与去重比对；只有双方都明确
      // 绑定了非空 boundNativeId 且不相等（明确属于不同原生会话）才跳过命中，绝不跨会话去重。
      const recNativeId = normalizeNativeId(rec?.boundNativeId);
      const crossSession = Boolean(recNativeId && wantBoundNativeId && recNativeId !== wantBoundNativeId);
      if (rec?.from === fromRole && rec?.sha256 === sha && sameTarget && !crossSession) {
        // 命中去重后静默补齐旧信缺失的结构化标记（失败不阻断去重返回）。
        const patch = {};
        if (!rec.urgent && wantUrgent) patch.urgent = true;
        if (!rec.sessionScoped && wantSessionScoped) patch.sessionScoped = true;
        if (!recNativeId && wantBoundNativeId) patch.boundNativeId = wantBoundNativeId;
        if (Object.keys(patch).length > 0) {
          try { transitionMail(root, to, rec.id, patch); } catch { /* 标记补齐失败不阻断去重 */ }
        }
        appendMailLog(root, to, 'dedup', { from: fromRole, to, id: rec.id, reason: 'queued_dup' });
        return { id: rec.id, deduped: true };
      }
    } catch { /* 坏信让路 */ }
  }
  const ts = Number(now) || Date.now();
  const fromSafe = sanitizeRole(fromRole);
  const ttl = MAIL_TTL_MS();
  const id = writeNewLetter(office, ts, fromSafe, (mid) => ({
    v: 1,
    id: mid,
    ts,
    from: fromRole,
    to,
    type: type ?? null,
    system: Boolean(system),
    signed,
    sha256: sha,
    expiresAt: ts + ttl,
    state: 'queued',
    attempts: 0,
    holdReason: null,
    via: null,
    deliveredAt: null,
    deadReason: null,
    stashId: null,
    targetTerm: wantTerm,
    targetEngine: wantEngine,
    deliveredTerm: null,
    deliveredEngine: null,
    // D1-a 21 字段兼容：结构化标记仅在显式置位时落键，普通信件精确保持既有形状。
    ...(wantSessionScoped ? { sessionScoped: true } : {}),
    ...(wantBoundNativeId ? { boundNativeId: wantBoundNativeId } : {}),
    ...(wantUrgent ? { urgent: true } : {}),
  }));
  appendMailLog(root, to, 'queued', { from: fromRole, to, id });
  // 系统通知类信件（C107/C108）：同类新告警替换旧的未读告警，避免周期性告警在信箱里堆积。
  // 在途/已升级申请的告警不替换（不打断在途投递、不隐藏已交人工处置的现场）。
  if (type === 'watchdog_alert') {
    try { supersedeQueuedAlerts(root, to, type, id, { now: ts }); } catch { /* 替换失败不阻塞新告警入队 */ }
  }
  return { id, deduped: false };
  });
}

function readdirSyncSafe(dir) {
  try { return readdirSync(dir); } catch { return []; }
}

/** 读单封信（queue/delivered/dead 三目录定位），无则 null。 */
export function readMail(root, role, id) {
  if (!MAIL_ID_RE.test(String(id ?? ''))) return null;
  const office = mailPaths(root, role);
  for (const dirName of ['queue', 'delivered', 'dead']) {
    try {
      return JSON.parse(readFileSync(join(office[dirName], `${id}.json`), 'utf8'));
    } catch { /* 换下一目录 */ }
  }
  return null;
}

/** queue/ 信件清单（FIFO = 文件名字典序）；坏信跳过。 */
export function listQueue(root, role) {
  const office = mailPaths(root, role);
  const out = [];
  for (const f of readdirSyncSafe(office.queue).sort()) {
    if (!f.endsWith('.json') || f.startsWith('.')) continue;
    try { out.push(JSON.parse(readFileSync(join(office.queue, f), 'utf8'))); } catch { /* 坏信让路 */ }
  }
  return out;
}

/**
 * C109 终态守护：delivered（= 已读）与 dead 是账本终态。投递后置写与 read/过期并发时，
 * 绝不允许把已读信改回未读、搬回 queue 或转 dead（否则 readMail 看到状态错乱、send --wait 假超时、
 * 已读信还会触发死信告警）。dead 只允许 retry 显式 reopen（queue + state=queued）。
 * 返回 true 表示拒绝本次迁移：调用方不得落盘，也不得 append 成功日志。
 */
function terminalTransitionRefused(office, dirName, target, nextState) {
  if (dirName === 'delivered') {
    if (target !== office.delivered) return true;
    return nextState != null && nextState !== 'delivered';
  }
  if (dirName === 'dead') {
    const reopen = target === office.queue && nextState === 'queued';
    if (target !== office.dead && !reopen) return true;
    return target === office.dead && nextState != null && nextState !== 'dead';
  }
  return false;
}

/**
 * 状态迁移（D1）：同目录内容更新用 tmp+rename；跨目录先 renameSync 原件到目标目录、再在目标目录内
 * tmp+rename 更新内容（同目录内状态更新用 tmp + rename；跨目录用 renameSync）。找到信件返回合并后记录；
 * 三目录均未命中返回 null。C109：delivered/dead 终态被非法后置写时返回 null（见 terminalTransitionRefused）。
 */
export function transitionMail(root, role, id, patch = {}, toDir = null) {
  assertWritableRoot(root, 'mail.transitionMail');
  const office = mailPaths(root, role);
  for (const dirName of ['queue', 'delivered', 'dead']) {
    const file = join(office[dirName], `${id}.json`);
    let record;
    try { record = JSON.parse(readFileSync(file, 'utf8')); } catch { continue; }
    const target = office[toDir ?? dirName] ?? office[dirName];
    if (terminalTransitionRefused(office, dirName, target, patch?.state)) return null;
    const merged = { ...record, ...patch, id: record.id, v: 1 };
    const dest = join(target, `${id}.json`);
    const tmp = join(target, `.${id}.json.tmp-${process.pid}-${Date.now()}-${Math.random().toString(16).slice(2)}`);
    mkdirSync(target, { recursive: true });
    writeFileSync(tmp, `${JSON.stringify(merged, null, 2)}\n`, 'utf8');
    try {
      renameSync(tmp, dest);
    } catch (e) {
      try { unlinkSync(tmp); } catch { /* ignore */ }
      throw new Error(`transitionMail: ${id} ${dirName} → ${toDir ?? dirName} 失败：${e.message}`);
    }
    if (target !== office[dirName]) {
      try { unlinkSync(file); } catch (e) { if (e?.code !== 'ENOENT') throw e; }
    }
    return merged;
  }
  return null;
}

// ---------- 邮局日志分卷基础设施（084 S8 / D-026） ----------

const LOG_VOLUME_RE = /^(\d+)-(\d+)\.log$/;

/** 日志字段消毒：折叠制表/换行，保证一条事件严格一行、列数稳定。 */
function logField(value) {
  return String(value ?? '').replace(/[\t\r\n]+/g, ' ').trim();
}

const padVolumeSeq = (n) => String(n).padStart(6, '0');
const volumeName = (start, end) => `${padVolumeSeq(start)}-${padVolumeSeq(end)}.log`;

function readVolumeLines(file) {
  let text = '';
  try { text = readFileSync(file, 'utf8'); } catch { return []; }
  return text.split('\n').map((l) => (l.endsWith('\r') ? l.slice(0, -1) : l)).filter((l) => l.length > 0);
}

function listVolumeInfos(dir) {
  let names = [];
  try { names = readdirSync(dir); } catch { return []; }
  const infos = [];
  for (const name of names) {
    const m = LOG_VOLUME_RE.exec(name);
    if (!m) continue;
    infos.push({ name, start: Number(m[1]), end: Number(m[2]), path: join(dir, name) });
  }
  infos.sort((a, b) => a.start - b.start || a.end - b.end);
  return infos;
}

/** 按起始序号升序返回分卷文件路径（只匹配 `^\d+-\d+\.log$`）；目录不存在返回 []。 */
export function listMailLogVolumes(root, role) {
  return listVolumeInfos(mailLogDir(root, role)).map((v) => v.path);
}

/** 按卷序号升序拼接所有非空原始日志行；目录/文件不存在返回 []。 */
export function readMailLogLines(root, role) {
  const out = [];
  for (const info of listVolumeInfos(mailLogDir(root, role))) out.push(...readVolumeLines(info.path));
  return out;
}

/** 解析单行（7 列 + 可选第 8 列 extra）；不足 7 列返回 null。 */
function parseMailLogLine(raw) {
  const cols = String(raw).split('\t');
  if (cols.length < 7) return null;
  const seq = Number(cols[0]);
  if (!Number.isInteger(seq) || seq < 1) return null;
  return {
    seq,
    ts: cols[1] ?? '',
    from: cols[2] ?? '',
    to: cols[3] ?? '',
    id: cols[4] ?? '',
    event: cols[5] ?? '',
    reason: cols[6] ?? '',
    extra: cols.length > 7 ? cols.slice(7).join('\t') : '',
    raw,
  };
}

/** 结构化读取全部日志（兼容 7 列与带 extra 的 8 列）；目录不存在返回 []。 */
export function readMailLogEntries(root, role) {
  const out = [];
  for (const raw of readMailLogLines(root, role)) {
    const entry = parseMailLogLine(raw);
    if (entry) out.push(entry);
  }
  return out;
}

function atomicWriteText(file, text, mode = 0o644) {
  assertWritableRoot(file, 'mail.writeJsonAtomic');
  const tmp = join(dirname(file), `.${basename(file)}.tmp-${process.pid}-${Date.now()}-${Math.random().toString(16).slice(2)}`);
  writeFileSync(tmp, text, { encoding: 'utf8', mode });
  try { renameSync(tmp, file); } catch (e) { try { unlinkSync(tmp); } catch { /* ignore */ } throw e; }
}

function renderMailLogIndex(role, volumes) {
  const lines = [
    `# 邮局日志索引（${role}）`,
    '',
    '> 一卷一行；序号区间为已写入范围，卷文件名为完整容量区间。',
    '',
    '| 卷文件 | 序号区间 | 条数 | 首条时间 | 末条时间 |',
    '|---|---|---|---|---|',
  ];
  for (const v of volumes) {
    const wrote = Number(v.count) > 0 ? `${v.start}-${v.start + Number(v.count) - 1}` : '—';
    lines.push(`| ${v.name} | ${wrote} | ${Number(v.count) || 0} | ${v.firstTs || '—'} | ${v.lastTs || '—'} |`);
  }
  lines.push('');
  return lines.join('\n');
}

function readIndexState(dir) {
  try {
    const j = JSON.parse(readFileSync(join(dir, MAIL_LOG_INDEX_STATE_NAME), 'utf8'));
    if (!Array.isArray(j?.volumes)) return null;
    return j.volumes
      .filter((v) => v && typeof v.name === 'string')
      .map((v) => ({ name: v.name, start: Number(v.start), end: Number(v.end), count: Number(v.count) || 0, firstTs: String(v.firstTs ?? ''), lastTs: String(v.lastTs ?? '') }))
      .filter((v) => Number.isInteger(v.start) && Number.isInteger(v.end) && v.start >= 1 && v.end >= v.start);
  } catch { return null; }
}

function writeIndexState(dir, volumes, role) {
  atomicWriteText(join(dir, MAIL_LOG_INDEX_STATE_NAME), `${JSON.stringify({ v: 1, volumes }, null, 2)}\n`);
  atomicWriteText(join(dir, MAIL_LOG_INDEX_NAME), renderMailLogIndex(role, volumes));
}

function volumeFromDisk(info) {
  const lines = readVolumeLines(info.path);
  const first = lines.length > 0 ? parseMailLogLine(lines[0]) : null;
  const last = lines.length > 0 ? parseMailLogLine(lines[lines.length - 1]) : null;
  return {
    name: info.name,
    start: info.start,
    end: info.end,
    count: lines.length,
    firstTs: first?.ts ?? '',
    lastTs: last?.ts ?? '',
  };
}

/**
 * 读取并校正卷索引：以磁盘现有最大卷与行数为准，防崩溃窗口里「行已写、索引未写」
 * 导致序号重复或跳号；索引缺失/卷名集合不一致时全量重建（仅异常恢复路径）。
 */
function reconcileVolumes(dir) {
  const infos = listVolumeInfos(dir);
  if (infos.length === 0) return [];
  let volumes = readIndexState(dir);
  const sameShape = volumes
    && volumes.length === infos.length
    && volumes.every((v, i) => v.name === infos[i].name && v.start === infos[i].start && v.end === infos[i].end);
  if (!sameShape) {
    volumes = infos.map(volumeFromDisk);
  } else {
    const last = volumes[volumes.length - 1];
    const diskLines = readVolumeLines(infos[infos.length - 1].path);
    if (last.count !== diskLines.length) {
      const reset = volumeFromDisk(infos[infos.length - 1]);
      volumes[volumes.length - 1] = reset;
    }
  }
  return volumes;
}

function readLetterState(dir) {
  try {
    const j = JSON.parse(readFileSync(join(dir, MAIL_LOG_LETTER_STATE_NAME), 'utf8'));
    if (!j || typeof j.letters !== 'object' || j.letters === null) return null;
    const letters = {};
    for (const [id, st] of Object.entries(j.letters)) {
      if (!st || typeof st !== 'object') continue;
      letters[id] = { event: String(st.event ?? ''), reason: String(st.reason ?? ''), seq: Number(st.seq) || 0 };
    }
    return { v: 1, seq: Number(j.seq) || 0, letters };
  } catch { return null; }
}

function capLetterState(letters) {
  const keys = Object.keys(letters);
  if (keys.length <= MAIL_LOG_LETTER_STATE_MAX) return;
  keys.sort((a, b) => (letters[a].seq || 0) - (letters[b].seq || 0));
  for (let i = 0; i < keys.length - MAIL_LOG_LETTER_STATE_MAX; i += 1) delete letters[keys[i]];
}

function applyLetterEvent(letters, entry) {
  if (!entry?.id || !MAIL_ID_RE.test(entry.id)) return;
  if (MAIL_LOG_TERMINAL_EVENTS.has(entry.event)) delete letters[entry.id];
  else letters[entry.id] = { event: entry.event, reason: entry.reason, seq: entry.seq };
}

function writeLetterState(dir, state) {
  capLetterState(state.letters);
  atomicWriteText(join(dir, MAIL_LOG_LETTER_STATE_NAME), `${JSON.stringify({ v: 1, seq: state.seq, letters: state.letters }, null, 2)}\n`);
}

function rebuildLetterStateFromVolumes(dir, entries) {
  const state = { v: 1, seq: 0, letters: {} };
  for (const entry of entries) {
    applyLetterEvent(state.letters, entry);
    if (entry.seq > state.seq) state.seq = entry.seq;
  }
  writeLetterState(dir, state);
  return state;
}

/** 锁定状态下确保 letter-state 覆盖到 actualSeq；状态滞后/缺失时按现有卷重建（仅恢复路径）。 */
function ensureLetterState(dir, actualSeq) {
  const state = readLetterState(dir);
  if (state && state.seq === actualSeq) return state;
  const entries = [];
  for (const info of listVolumeInfos(dir)) {
    for (const raw of readVolumeLines(info.path)) {
      const entry = parseMailLogLine(raw);
      if (entry) entries.push(entry);
    }
  }
  return rebuildLetterStateFromVolumes(dir, entries);
}

/** 重建 INDEX.md / 索引状态 / letter-state（迁移收尾与异常恢复用）。 */
export function rebuildMailLogIndex(root, role) {
  const dir = mailLogDir(root, role);
  mkdirSync(dir, { recursive: true });
  const volumes = listVolumeInfos(dir).map(volumeFromDisk);
  writeIndexState(dir, volumes, role);
  const entries = [];
  for (const info of listVolumeInfos(dir)) {
    for (const raw of readVolumeLines(info.path)) {
      const entry = parseMailLogLine(raw);
      if (entry) entries.push(entry);
    }
  }
  rebuildLetterStateFromVolumes(dir, entries);
  return volumes;
}

function appendMailLogLocked(root, role, event, { from = '', to = '', id = '', reason = '', extra = '', now } = {}, { volumeSize = mailLogVolumeSize() } = {}) {
  assertWritableRoot(root, 'mail.appendMailLog');
  const dir = mailLogDir(root, role);
  mkdirSync(dir, { recursive: true });
  const volumes = reconcileVolumes(dir);
  const last = volumes.length > 0 ? volumes[volumes.length - 1] : null;
  const actualSeq = last ? last.start + last.count - 1 : 0;
  const letterState = ensureLetterState(dir, actualSeq);
  const seq = actualSeq + 1;
  const ts = new Date(Number.isFinite(Number(now)) ? Number(now) : Date.now()).toISOString();
  const reasonSafe = logField(reason);
  const fields = [seq, ts, logField(from), logField(to), logField(id), logField(event), reasonSafe];
  if (extra !== '' && extra != null) fields.push(logField(extra));
  const line = fields.join('\t');

  let target = last;
  if (!target || target.count >= (target.end - target.start + 1)) {
    const start = target ? target.end + 1 : 1;
    const end = start + Number(volumeSize) - 1;
    target = { name: volumeName(start, end), start, end, count: 0, firstTs: '', lastTs: '' };
    volumes.push(target);
  }
  const file = join(dir, target.name);
  appendFileSync(file, `${line}\n`, 'utf8');
  target.count += 1;
  if (!target.firstTs) target.firstTs = ts;
  target.lastTs = ts;
  writeIndexState(dir, volumes, role);

  applyLetterEvent(letterState.letters, { id, event, reason: reasonSafe, seq });
  letterState.seq = seq;
  writeLetterState(dir, letterState);
  return { seq, file, line };
}

/** 追加邮局日志一行事件（时间 / from / to / id / 事件 / 原因码；不记正文）。
 *  角色级锁内确定连续 seq、追加目标分卷并原子刷新 INDEX.md。 */
export function appendMailLog(root, role, event, opts = {}) {
  assertWritableRoot(root, 'mail.appendMailLog');
  const dir = mailLogDir(root, role);
  mkdirSync(dir, { recursive: true });
  const { volumeSize, ...fields } = opts ?? {};
  return withLogLock(join(dir, MAIL_LOG_LOCK_NAME), () => appendMailLogLocked(root, role, event, fields, {
    volumeSize: Number.isInteger(Number(volumeSize)) && Number(volumeSize) > 0 ? Number(volumeSize) : mailLogVolumeSize(),
  }));
}

/** I-144：同信连续同因 hold 只记 1 行；任何非 hold 事件或换因后重新记。
 *  仅读轻量 .letter-state.json，零日志全读；锁内比对+追加，跨进程/跨卷/重启均精确去重。 */
export function appendHoldLogOnce(root, role, id, reason, { from = '', now } = {}) {
  assertWritableRoot(root, 'mail.appendMailLog');
  const dir = mailLogDir(root, role);
  mkdirSync(dir, { recursive: true });
  return withLogLock(join(dir, MAIL_LOG_LOCK_NAME), () => {
    const volumes = reconcileVolumes(dir);
    const last = volumes.length > 0 ? volumes[volumes.length - 1] : null;
    const actualSeq = last ? last.start + last.count - 1 : 0;
    const state = ensureLetterState(dir, actualSeq);
    const reasonSafe = logField(reason);
    const prev = MAIL_ID_RE.test(String(id ?? '')) ? state.letters[String(id)] : null;
    if (prev && prev.event === 'hold' && prev.reason === reasonSafe) return { appended: false, seq: actualSeq };
    const written = appendMailLogLocked(root, role, 'hold', { from, to: role, id, reason: reasonSafe, now });
    return { appended: true, ...written };
  });
}

// ---------- 投递异常专用日志 fallback.log（080 S6 / C094） ----------

/** 项目级投递异常日志文件名（直属 work/mail/，全项目一份，不按角色分）。 */
export const FALLBACK_LOG_NAME = 'fallback.log';

/** 单行字段消毒：折叠制表/换行/控制符并限长（并发 append 保证一行 ≤4KiB）。 */
function sanitizeFallbackField(raw, max = 200) {
  return String(raw ?? '').replace(/[\r\n\t]+/g, ' ').replace(/[\u0000-\u001f\u007f]/g, '').trim().slice(0, max);
}

/**
 * 通道经过文本：`claude-socket 失败(env_missing) → pty 成功`。
 * 每轮重试会重复同一条便捷通道的失败；合成时每个通道只保留首次失败原因，末尾再补最终成功，
 * 保证一行读得懂（同一封信仍只一行）。
 */
function composeChannelTrail(trail) {
  const firstFailure = new Map();
  for (const t of trail) if (!t.ok && !firstFailure.has(t.channel)) firstFailure.set(t.channel, t);
  const parts = [];
  const seen = new Set();
  for (const t of trail) {
    if (t.ok || seen.has(t.channel) || firstFailure.get(t.channel) !== t) continue;
    seen.add(t.channel);
    parts.push(`${t.channel} 失败(${t.reason})`);
  }
  const last = trail[trail.length - 1];
  if (last?.ok) parts.push(`${last.channel} 成功`);
  return parts.join(' → ');
}

/** fallbackTrail 上限：按通道保留首次失败 + 最近若干次，避免长期重试的信件记录无上限膨胀。 */
export const FALLBACK_TRAIL_MAX = 24;
const FALLBACK_TRAIL_RECENT = 8;

/**
 * 裁剪 fallbackTrail：只保留「每通道首次失败」与最近几次尝试，保持旅程语义不丢。
 * 去重键与查询键统一为 channel 字符串（曾用对象集合 + channel 字符串查询，导致失败项永不被裁剪）。
 * 上限硬保证：首失败条数超出预算时保留最近的首失败，总数绝不超过 FALLBACK_TRAIL_MAX。
 */
function capFallbackTrail(trail) {
  if (trail.length <= FALLBACK_TRAIL_MAX) return trail;
  const firstFailure = new Map();
  for (const t of trail) if (!t.ok && !firstFailure.has(t.channel)) firstFailure.set(t.channel, t);
  const recent = trail.slice(-FALLBACK_TRAIL_RECENT);
  const recentSet = new Set(recent);
  const kept = [];
  const seen = new Set();
  for (const t of trail) {
    if (recentSet.has(t)) continue;
    if (firstFailure.get(t.channel) !== t || seen.has(t.channel)) continue;
    seen.add(t.channel);
    kept.push(t);
  }
  const budget = Math.max(0, FALLBACK_TRAIL_MAX - recent.length);
  const head = kept.length > budget ? kept.slice(-budget) : kept;
  return [...head, ...recent];
}

/**
 * 追加一次通道尝试到信件记录的 fallbackTrail（纯函数，只用于终态结算前的合并写入）。
 * 途中不写任何日志；终态时由 settleMail 合成一行。超过上限时按通道首次失败 + 最近几次裁剪。
 */
export function withChannelAttempt(record, { channel, ok, reason = '' }) {
  const prev = Array.isArray(record?.fallbackTrail) ? record.fallbackTrail : [];
  return capFallbackTrail([...prev, { channel: String(channel), ok: Boolean(ok), reason: String(reason ?? '') }]);
}

/**
 * 追加一行 fallback.log（0600，只追加；写失败绝不抛，绝不影响投递结果）。
 * 只记异常：trail 里没有任何失败尝试（正常投递）时一行不写。
 * 成功终态只在「失败通道与最终成功通道不同」时记（例如 socket 失败→PTY 成功）；
 * 同一通道失败后重试成功属于正常重试，不记。
 */
export function appendFallbackLog(root, { from = '', to = '', id = '', trail = [], dead = false } = {}) {
  assertWritableRoot(root, 'mail.recordFallbackLog');
  const attempts = Array.isArray(trail) ? trail : [];
  if (!attempts.some((t) => !t.ok)) return false; // 正常投递零行
  const last = attempts[attempts.length - 1];
  if (!dead && last?.ok && !attempts.some((t) => !t.ok && t.channel !== last.channel)) return false; // 同通道重试成功零行
  const parts = composeChannelTrail(attempts);
  const line = [
    new Date().toISOString(),
    sanitizeFallbackField(from, 64),
    sanitizeFallbackField(to, 64),
    sanitizeFallbackField(id, 96),
    sanitizeFallbackField(dead ? `${parts} → 投递失败` : parts, 512),
  ].join('\t');
  try {
    const dir = join(root, 'work', 'mail');
    mkdirSync(dir, { recursive: true });
    const file = join(dir, FALLBACK_LOG_NAME);
    return withLogLock(join(dir, '.fallback-log.lock'), () => {
      const fresh = !existsSync(file);
      appendFileSync(file, `${line}\n`, { encoding: 'utf8', mode: 0o600 });
      if (fresh) { try { chmodSync(file, 0o600); } catch { /* ignore */ } }
      return true;
    });
  } catch { return false; }
}

/**
 * 终态结算（S6）：transitionMail 到 delivered/dead，并按「便捷通道回退 / 全部通道失败」写
 * fallback.log 恰好一次（fallbackLoggedAt 防重，dead→retry→再终结也不重复）。
 * 正常投递（trail 无失败）零行；no_route / expired 等未尝试通道的终态同样零行（不伪造通道经过）。
 * fallback.log 写失败绝不改变投递结果。
 */
export function settleMail(root, role, id, patch = {}, toDir = null) {
  const merged = transitionMail(root, role, id, patch, toDir);
  if (!merged) return null;
  const terminal = toDir === 'delivered' || toDir === 'dead';
  if (!terminal || merged.fallbackLoggedAt) return merged;
  const trail = Array.isArray(merged.fallbackTrail) ? merged.fallbackTrail : [];
  if (!trail.some((t) => !t.ok)) return merged;
  try {
    // 只有真的写入成功才打 fallbackLoggedAt：盘满/权限等写失败时保留补记机会，投递结果不受影响。
    const written = appendFallbackLog(root, { from: merged.from, to: merged.to ?? role, id: merged.id, trail, dead: toDir === 'dead' });
    if (!written) return merged;
    return transitionMail(root, role, id, { fallbackLoggedAt: Date.now() }) ?? merged;
  } catch { return merged; }
}

/**
 * 卡信计时（C107/C108）：信件仍在 queue 内时记录/保持首次 hold 时间。
 * · holdSince 只记第一次被 hold 的时刻；同因后续失败不重置，换因也不重置（人的处置窗口从首次卡住算）。
 * · retry/requeue 清空 holdSince 后，下一次 hold 会开启全新计时链。
 * · 只写 queue 内非终态信；sending/claimed 属在途（尤其 send_uncertain 可能已送达），绝不套用卡信自动升级。
 * · mail.log 去重：连续相同 holdReason 不追加；原因变化或状态从非 queued 变为 queued 才记一行。
 */
export function applyHold(root, role, id, { reason, now = Date.now(), patch = {}, appendLog = appendMailLog } = {}) {
  const rec = readMail(root, role, id);
  if (!rec) return null;
  const state = String(rec.state ?? '');
  // 终态与“可能已送达”的不确定态绝不回写：
  // · claimed/sending 是投递器自己的在途态，但本次调用只可能来自该投递器的失败结算；
  //   claimed 表示尚未执行提交，sending 必须是明确的 send_attempting（未确认 Enter 的 send_uncertain 不在此列）。
  if (['delivered', 'dead'].includes(state)) return null;
  if (state === 'sending' && rec.holdReason !== 'send_attempting') return null;
  // manual_clear 是「人先清草稿」的显式人工闸门，不属于「通知发不出去」的自动重试链，保持人工处置。
  if (rec.holdReason === 'manual_clear' && reason !== 'manual_clear') return null;
  const first = Number(rec.holdSince) > 0 ? Number(rec.holdSince) : Number(now) || Date.now();
  const merged = transitionMail(root, role, id, {
    ...patch,
    state: 'queued',
    holdReason: reason,
    holdSince: first,
    escalatedAt: null,
    // T420 / C258：hold 结算即本次尝试结束，清掉投递员在途标记（并发短窗判据）。
    attemptInFlight: null,
  });
  if (!merged) return null;
  if (rec.holdReason !== reason || state !== 'queued') {
    appendLog(root, role, 'hold', { from: rec.from ?? '', to: role, id, reason });
  }
  return merged;
}

/**
 * 席位原生会话换新（重生 / 复活换壳）后的邮局通知重置（T420 / C258 / C263 / C264 / C265 / C266）：
 * 1) cancelSessionScoped=true（旧调用可用 cancelRotateInstruct 传入）时，仅按结构化 `sessionScoped === true`
 *    作废旧会话作用域信件（静默移入 dead/，deadReason=reason，记一行 mail.log，绝不发 mail_dead 通知）。
 *    是否过期按 boundNativeId / oldNativeId / newNativeId / beforeMs 判定：绑定新会话的信保留。
 * 2) 其余仍在 queue/ 的已通知未读信只清早于 beforeMs 的通知身份，让新会话重新收到「你有新信」；
 *    切后新发信件（notifiedAt >= beforeMs）绝不重置。搭车等读（notified_unread / notified_recent）的临时 hold
 *    一并解除，notificationWindow 重新开放、firstNotify 重新记账（markLettersNotified 的 firstNotify 分支）。
 * 纯原子操作 + 单封失败不阻断；返回 { cancelled: [...ids], reset: [...ids] }。
 */
export function resetSeatNotificationsOnSessionChange(root, role, {
  oldNativeId = null,
  newNativeId = null,
  beforeMs = null,
  cancelSessionScoped = true,
  cancelRotateInstruct = null,
  reason = 'superseded_by_rotate',
} = {}) {
  assertWritableRoot(root, 'mail.resetSeatNotifications');
  const out = { cancelled: [], reset: [] };
  if (!root || !role) return out;
  // 兼容旧调用：cancelRotateInstruct 显式给值时作为 shouldCancelScoped 初值。
  const shouldCancelScoped = cancelRotateInstruct != null ? Boolean(cancelRotateInstruct) : Boolean(cancelSessionScoped);
  const oldId = normalizeNativeId(oldNativeId);
  const newId = normalizeNativeId(newNativeId);
  const beforeNum = Number(beforeMs) > 0 ? Number(beforeMs) : 0;
  let letters = [];
  try { letters = listQueue(root, role); } catch { return out; }
  for (const letter of letters) {
    if (shouldCancelScoped && letter.sessionScoped === true) {
      const bound = letter.boundNativeId ?? null;
      let obsolete;
      if (newId) {
        if (bound === newId) obsolete = false;
        else if (bound) obsolete = true;
        else obsolete = !(beforeNum > 0) || Number(letter.ts) < beforeNum;
      } else if (oldId && bound) {
        obsolete = bound === oldId;
      } else if (beforeNum > 0) {
        obsolete = Number(letter.ts) < beforeNum;
      } else {
        obsolete = true;
      }
      if (obsolete) {
        try {
          const dead = transitionMail(root, role, letter.id, {
            state: 'dead',
            deadReason: reason,
            supersededOldNativeId: letter.boundNativeId ?? null,
            supersededNewNativeId: newId || null,
            holdReason: null,
            holdSince: null,
            escalatedAt: null,
            attemptInFlight: null,
          }, 'dead');
          if (!dead || String(dead.state) !== 'dead') continue;
          appendMailLog(root, role, 'dead', {
            from: letter.from ?? '',
            to: role,
            id: letter.id,
            reason: `${reason}:${letter.boundNativeId ?? 'none'}->${newId || 'none'}`,
          });
          out.cancelled.push(letter.id);
        } catch { /* 单封失败不阻断其余信 */ }
        continue;
      }
    }
    if (String(letter.state ?? '') !== 'queued') continue;
    if (!(Number(letter.notifiedAt) > 0)) continue;
    if (beforeNum > 0 && !(Number(letter.notifiedAt) < beforeNum)) continue;
    try {
      const patch = {
        notifiedAt: null, notificationId: null, notifiedVia: null, notifiedTerm: null, notifiedEngine: null,
      };
      if (letter.holdReason === 'notified_unread' || letter.holdReason === 'notified_recent') {
        patch.holdReason = null;
        patch.holdSince = null;
      }
      const merged = transitionMail(root, role, letter.id, patch);
      if (merged) out.reset.push(letter.id);
    } catch { /* 单封失败不阻断其余信 */ }
  }
  return out;
}

/**
 * 系统通知替换（C107/C108）：同信箱同 type 的新告警入队后，把旧的未读同类告警逻辑终结到 dead/
 * （deadReason=superseded，保留可查），避免周期性告警无限堆积。在途（claimed/sending）、已升级待
 * 人工处置（escalated）、manual_clear 现场与系统通知停等（system_notify_failed/manual）不动。返回被替换的 ID 列表。
 */
export function supersedeQueuedAlerts(root, role, type, keepId, { now = Date.now(), transition = transitionMail, appendLog = appendMailLog } = {}) {
  const removed = [];
  for (const rec of listQueue(root, role)) {
    if (rec.id === keepId || rec.type !== type) continue;
    if (['claimed', 'sending', 'escalated'].includes(String(rec.state ?? ''))) continue;
    if (rec.holdReason === 'manual_clear') continue;
    // S6（AT9）：系统通知清场失败/人工待处置时，框内可能残留半截通知；同类新告警绝不能替换它，
    // 否则旧信丢失 30/60 分钟链，新信再触框会把碎片当人稿暂存/贴回。
    if (rec.holdReason === 'system_notify_failed' || rec.holdReason === 'system_notify_manual') continue;
    const merged = transition(root, role, rec.id, {
      state: 'dead',
      deadReason: 'superseded',
      holdReason: null,
      holdSince: null,
      escalatedAt: null,
    }, 'dead');
    if (!merged || String(merged.state) !== 'dead') continue;
    appendLog(root, role, 'superseded', { from: rec.from ?? '', to: role, id: rec.id, reason: String(keepId) });
    removed.push(rec.id);
  }
  return removed;
}

/** roster 中的 leader 职位（无则 null——S 模式 / roster 缺失）。 */
function resolveLeaderRole(root) {
  try {
    const roster = parseRoster(root);
    return roster.members.some((m) => m.role === 'leader') ? 'leader' : null;
  } catch { return null; }
}

/** watchdog.md 事件表插入一行告警（新在上；同 watchdog.mjs sanitizeCell 规则；仅 M 模式死信告警使用）。 */
function appendWatchdogAlarm(root, detail) {
  assertWritableRoot(root, 'mail.watchdogAlarm');
  const file = join(root, 'work', 'status', 'watchdog.md');
  mkdirSync(dirname(file), { recursive: true });
  const cell = String(detail ?? '').replace(/[\r\n]+/g, ' ').replace(/\|/g, '｜').trim();
  const row = `| ${new Date().toLocaleString('sv').slice(0, 16)} | mail_dead | ${cell} |`;
  let text = '';
  try { text = readFileSync(file, 'utf8'); } catch { /* 首次生成最小骨架 */ }
  const header = '|---|---|---|';
  const idx = text.indexOf(header);
  if (idx >= 0) {
    const lineEnd = text.indexOf('\n', idx);
    const at = lineEnd >= 0 ? lineEnd + 1 : text.length;
    atomicWriteFileSync(file, `${text.slice(0, at)}${row}\n${text.slice(at)}`, 'utf8');
  } else {
    const body = [
      '# watchdog 账本（程序独占写——agent 勿手编；human 可读）',
      '',
      '## 事件（新在上）',
      '| 时间 | 事件 | 明细 |',
      '|---|---|---|',
      row,
      '',
    ].join('\n');
    atomicWriteFileSync(file, body, 'utf8');
  }
}

/**
 * 过期清扫（D1）：expiresAt 已过仍未投出 → dead/（deadReason=expired）+ 死信通知：
 * · M 模式给 leader 入队一封 system:true 的 mail_dead 通知信（正文只含死信 ID / 原收件人 / 原因码）；
 * · 死信通知本身（type=mail_dead）过期不再通知（防循环）；
 * · 死信收件人就是 leader → 不再给 leader 发信，改记 work/status/watchdog.md 告警事件。
 */
export function expireAndNotify(root, { now = Date.now(), settle = settleMail, appendLog = appendMailLog } = {}) {
  assertWritableRoot(root, 'mail.expireAndNotify');
  let expired = 0;
  let notified = 0;
  let alarmed = 0;
  for (const role of listMailRoles(root)) {
    for (const letter of listQueue(root, role)) {
      if (!(Number(letter.expiresAt) <= now)) continue;
      if (['delivered', 'dead'].includes(letter.state)) continue; // 崩溃窗口残留的已终结信不重复清算
      // C107/C108：被 hold 的信由卡信状态机（30m escalated / 60m unhandled）接管，普通 24h TTL 不再杀它；
      // manual_clear 是人工处置闸门，escalated 已经停投等处置，都不走普通过期。
      if (Number(letter.holdSince) > 0 || letter.state === 'escalated' || letter.holdReason === 'manual_clear') continue;
      // 080 S6：终态结算——若途中已有通道失败记录，同步写一行 fallback.log；未尝试通道的过期死信零行。
      // C109：read 可能已先把信移入 delivered/（transition 拒绝并返回 null）；此时信并未转死，
      // 绝不能补 dead 日志或给 leader 发 mail_dead（否则已读信触发假死信通知）。
      const dead = settle(root, role, letter.id, { state: 'dead', deadReason: 'expired' }, 'dead');
      if (!dead || String(dead.state ?? '') !== 'dead') continue;
      appendLog(root, role, 'dead', { from: letter.from ?? '', to: letter.to ?? role, id: letter.id, reason: 'expired' });
      expired += 1;
      if (letter.type === 'mail_dead') continue; // 死信通知本身过期 → 只入盒，不再通知（防循环）
      const leader = resolveLeaderRole(root);
      if (!leader) continue; // S 模式 / 无 leader：dead/ 永久保留可查（mail.mjs ls）
      if (letter.to === leader) {
        appendWatchdogAlarm(root, `死信 ${letter.id}（收件人 ${letter.to}，原因 expired）已转死信盒，请运行 codinghub mail list 核查`);
        alarmed += 1;
        continue;
      }
      const proto = buildProtocolMessage({
        root,
        mode: 'M',
        fromRole: 'watchdog',
        toRole: leader,
        inHcTerminal: false,
        type: 'mail_dead',
        id: letter.id,
        code: 'expired',
        metric: letter.to,
      });
      if (!proto.ok) continue; // 通知构建失败不阻塞清扫（死信已在盒内，可人工 retry）
      enqueueMail(root, { from: 'watchdog', to: leader, type: 'mail_dead', system: true, signed: proto.signed });
      notified += 1;
    }
  }
  return { expired, notified, alarmed };
}

/** delivered/ 保留 7 天后删除（dead/ 永久保留）；无 deliveredAt 记录时按文件 mtime 兜底。 */
export function sweepDelivered(root, { now = Date.now() } = {}) {
  assertWritableRoot(root, 'mail.sweepDelivered');
  let purged = 0;
  for (const role of listMailRoles(root)) {
    const dir = mailPaths(root, role).delivered;
    for (const f of readdirSyncSafe(dir)) {
      if (!f.endsWith('.json') || f.startsWith('.')) continue;
      const file = join(dir, f);
      let deliveredAt = 0;
      try { deliveredAt = Number(JSON.parse(readFileSync(file, 'utf8'))?.deliveredAt) || 0; } catch { /* mtime 兜底 */ }
      if (!deliveredAt) { try { deliveredAt = statSync(file).mtimeMs; } catch { continue; } }
      if (now - deliveredAt >= DELIVERED_RETENTION_MS) {
        try { unlinkSync(file); purged += 1; } catch { /* 并发已删 */ }
      }
    }
  }
  return { purged };
}

/** 暂存落盘（D3 语法的建档原语；投递员 S4 复用）：.stash/<名>.md 0600 + 同名 .json 元数据。
 *  080 C097：元数据向后兼容记录 `engine`，目标窗格崩溃恢复/清扫按暂存自身目标走，不退回 roster。
 *  081 F1：可选 `confirmedDraft` 仅在显式传入（!== undefined）时落盘，未传保持原元数据键集合不变。 */
export function createStash(root, role, { term, text, state = 'stashed', mailId = null, engine = null, now = Date.now(), confirmedDraft = undefined }) {
  assertWritableRoot(root, 'mail.createStash');
  const office = ensureMailOffice(root, role);
  const ts = Number(now) || Date.now();
  const termSafe = sanitizeRole(term);
  const tail = mailId ? sanitizeRole(mailId) : 'draft';
  let name = `${termSafe}-${ts}-${tail}`;
  for (let n = 1; existsSync(join(office.stash, `${name}.md`)); n += 1) name = `${termSafe}-${ts}-${tail}-${n}`;
  const meta = {
    v: 1,
    stashId: name,
    role,
    term: term ?? null,
    engine: engine ? String(engine) : null,
    createdAt: ts,
    state, // stashed | pending_restore | manual_clear | card（D3）
    mailId: mailId ?? null,
    chars: text.length,
    sha256: sha256Hex(text),
    ...(confirmedDraft !== undefined ? { confirmedDraft: Boolean(confirmedDraft) } : {}),
  };
  writeFileSync(join(office.stash, `${name}.md`), text, { encoding: 'utf8', mode: 0o600 });
  writeFileSync(join(office.stash, `${name}.json`), `${JSON.stringify(meta, null, 2)}\n`, { encoding: 'utf8', mode: 0o600 });
  return name;
}

/**
 * 删除某封信关联的暂存两件套（S6 recall 用）：扫描 .stash/*.json，meta.mailId 全等才删。
 * 坏元数据/正文缺失跳过；并发已删视为成功。返回删除的暂存份数。
 */
export function deleteStashesForMail(root, role, mailId) {
  assertWritableRoot(root, 'mail.deleteStashesForMail');
  const dir = mailPaths(root, role).stash;
  let removed = 0;
  for (const f of readdirSyncSafe(dir)) {
    if (!f.endsWith('.json') || f.startsWith('.')) continue;
    let meta;
    try { meta = JSON.parse(readFileSync(join(dir, f), 'utf8')); } catch { continue; }
    if (String(meta?.mailId ?? '') !== String(mailId)) continue;
    const base = f.slice(0, -'.json'.length);
    try {
      unlinkSync(join(dir, `${base}.json`));
      try { unlinkSync(join(dir, `${base}.md`)); } catch { /* 正文可能已不存在 */ }
      removed += 1;
    } catch { /* 并发已删 */ }
  }
  return removed;
}

/**
 * 旧数据迁移（D1，幂等）：work/handoffs/<role>/.inbox/*.json → D1 queue（保留原 ts/from/signed/rawType，
 * 记 migrated 后删原件）；.stashed-draft.txt → D3 暂存（state=pending_restore）后删原件。坏信留原位不删。
 */
export function migrateLegacyHandoffs(root, role) {
  assertWritableRoot(root, 'mail.migrateLegacyHandoffs');
  const result = { letters: 0, stashes: 0, skipped: 0 };
  const inboxDir = join(root, 'work', 'handoffs', role, '.inbox');
  if (existsSync(inboxDir)) {
    for (const f of readdirSync(inboxDir)) {
      if (!f.endsWith('.json') || f.startsWith('.')) continue;
      const file = join(inboxDir, f);
      let legacy;
      try { legacy = JSON.parse(readFileSync(file, 'utf8')); } catch { result.skipped += 1; continue; } // 坏信让路留原位
      const signed = typeof legacy?.signed === 'string' ? legacy.signed : '';
      if (!signed) { result.skipped += 1; continue; }
      const from = typeof legacy.from === 'string' && legacy.from ? legacy.from : role;
      const to = typeof legacy.to === 'string' && legacy.to ? legacy.to : role;
      const ts = Number(legacy.ts) || Date.now();
      const { id } = enqueueMail(root, { from, to, type: legacy.rawType ?? null, system: false, signed, now: ts });
      try { unlinkSync(file); } catch { /* 已被并发迁移 */ }
      result.letters += 1;
      appendMailLog(root, to, 'migrated', { from, to, id, reason: 'inbox' });
    }
    try { rmdirSync(inboxDir); } catch { /* 尚有坏信/临时文件，保留 */ }
  }
  const stashFile = join(root, 'work', 'handoffs', role, '.stashed-draft.txt');
  if (existsSync(stashFile)) {
    const text = readFileSync(stashFile, 'utf8');
    if (text.trim()) {
      let term = null;
      try {
        const m = parseRoster(root).members.find((x) => x.role === role);
        term = m?.hcTerm && m.hcTerm !== '—' ? m.hcTerm : role;
      } catch { term = role; }
      const stashId = createStash(root, role, { term, text, state: 'pending_restore', mailId: null });
      result.stashes += 1;
      appendMailLog(root, role, 'migrated', { from: role, to: role, id: stashId, reason: 'stashed-draft' });
    }
    try { unlinkSync(stashFile); } catch { /* ignore */ }
  }
  return result;
}

/** 唤醒投递员：写 work/mail/<role>/.kick 时间戳文件（供服务端 fs.watch / 每轮清扫读取）。 */
export function kickMail(root, role) {
  assertWritableRoot(root, 'mail.kickMail');
  const office = ensureMailOffice(root, role);
  writeFileSync(join(office.dir, '.kick'), `${Date.now()}\n`, 'utf8');
}

/** 死信重投（仅宿主机 human 经 CLI 调用）：dead/ → queue/，attempts 清零、TTL 按当前时刻重计（重新入队即新一
 * 轮有效期，防带着旧 expiresAt 被下一轮清扫直接再判死），并 kick 投递员。 */
export function retryDeadMail(root, role, id) {
  const record = readMail(root, role, id);
  if (!record) return { error: `未找到信件 ${id}（${role}）` };
  if (record.state !== 'dead') return { error: `信件 ${id} 状态为 ${record.state}，仅死信（dead）可重投` };
  const merged = transitionMail(root, role, id, {
    state: 'queued',
    attempts: 0,
    holdReason: null,
    holdSince: null,
    escalatedAt: null,
    deliveredAt: null,
    deadReason: null,
    via: null,
    expiresAt: Date.now() + MAIL_TTL_MS(),
  }, 'queue');
  appendMailLog(root, role, 'queued', { from: record.from ?? '', to: role, id, reason: 'retry' });
  kickMail(root, role);
  return { record: merged };
}

/**
 * 「通知 + 自取」（C109）：解析 `mail.mjs read` 调用者的职位。
 * 只看 `HC_TERMINAL_ID`：hc get 返回的 address/name 与 roster 的 hcTerm 双向比对；
 * 直查未命中时才逐个探测 roster 候选的真实 address（S 模式 hcTerm 可能不是地址）。
 * 识别不出 / 非在册 / 多个匹配 / 探测异常导致无法唯一确认 → { ok:false }，绝不猜职位。
 */
export function resolveReadRole(root, { env = process.env, getTerminal = hcGet, roster = null } = {}) {
  const rawId = String(env?.HC_TERMINAL_ID ?? '').trim();
  if (!rawId) return { ok: false, error: 'identity_missing' };
  let parsed;
  try { parsed = roster ?? parseRoster(root); } catch { return { ok: false, error: 'roster_unreadable' }; }
  const members = (parsed?.members ?? []).filter((m) => m.role !== 'human' && m.hcTerm && m.hcTerm !== '—');
  if (members.length === 0) return { ok: false, error: 'roster_empty' };
  const probe = (term) => {
    const t = String(term ?? '').trim();
    if (!t) return { error: 'bad_term' };
    let g;
    try { g = getTerminal(t); } catch { g = { error: 'get_failed' }; }
    if (!g || g.error) return { error: String(g?.error ?? 'get_failed') };
    if (g.state && g.state !== 'live') return { error: 'terminal_not_live' };
    return { names: [g.address, g.name].map((x) => String(x ?? '').trim()).filter(Boolean) };
  };
  // 调用者身份 = HC_TERMINAL_ID + 该终端自报的 address/name。自探失败则不把裸 id 当已确认职位。
  const self = probe(rawId);
  const callerNames = new Set([rawId]);
  if (!self.error) for (const n of self.names) callerNames.add(n);
  const probeErrors = self.error ? [self.error] : [];
  const matched = self.error ? [] : members.filter((m) => callerNames.has(m.hcTerm));
  if (matched.length === 0) {
    // 直查未命中（或自探失败）：逐个探测 roster 候选，只有候选自报的 address/name 与调用者身份相交才认。
    for (const m of members) {
      const g = probe(m.hcTerm);
      if (g.error) { probeErrors.push(g.error); continue; }
      if (g.names.some((n) => callerNames.has(n))) matched.push(m);
    }
  }
  if (matched.length === 0) {
    return {
      ok: false,
      error: self.error ? 'identity_unresolved' : 'not_in_roster',
      ...(probeErrors.length ? { detail: probeErrors[0] } : {}),
    };
  }
  const roles = new Set(matched.map((m) => m.role));
  if (roles.size > 1) return { ok: false, error: 'identity_ambiguous' };
  return { ok: true, role: matched[0].role, hcTerm: matched[0].hcTerm };
}

const STDOUT_WAIT_CELL = new Int32Array(new SharedArrayBuffer(4));

/**
 * 同步逐行写 fd（默认 stdout fd=1）：绕过 Node buffered/async process.stdout（其在 /dev/full、EPIPE 等
 * 错误下会静默吞错或延迟 emit error 导致状态机继续把信标为已读）。循环 writeSync 写完 UTF-8 全字节；
 * EINTR 立即重试、EAGAIN/EWOULDBLOCK 用 Atomics.wait 短等上限 ~1s；ENOSPC/EPIPE/EBADF/EIO/EROFS 等立即抛出。
 */
export function writeStdoutLineSync(line, fd = 1) {
  const buf = Buffer.from(`${String(line ?? '')}\n`, 'utf8');
  let offset = 0;
  let eagainDeadline = 0;
  while (offset < buf.length) {
    try {
      const n = writeSync(fd, buf, offset, buf.length - offset, null);
      if (n > 0) {
        offset += n;
        eagainDeadline = 0;
        continue;
      }
      const now = Date.now();
      if (!eagainDeadline) eagainDeadline = now + 1000;
      const left = eagainDeadline - now;
      if (left <= 0) throw new Error('writeStdoutLineSync: writeSync returned 0 bytes');
      Atomics.wait(STDOUT_WAIT_CELL, 0, 0, Math.min(20, left));
    } catch (e) {
      if (e?.code === 'EINTR') continue;
      if (e?.code === 'EAGAIN' || e?.code === 'EWOULDBLOCK') {
        const now = Date.now();
        if (!eagainDeadline) eagainDeadline = now + 1000;
        const left = eagainDeadline - now;
        if (left <= 0) throw e;
        Atomics.wait(STDOUT_WAIT_CELL, 0, 0, Math.min(20, left));
        continue;
      }
      throw e;
    }
  }
}

/**
 * 邮局通道配置读取：`getMailSpec` 目前只透传投递批相关字段，channels/channel 从引擎原始配置兜底。
 * 全部按配置驱动，源代码不出现任何具体引擎名。
 */
function mailChannelConfig(engine) {
  const spec = getMailSpec(engine) ?? {};
  const raw = getEngineSpec(engine)?.mail ?? {};
  const channels = Array.isArray(spec.channels)
    ? spec.channels.filter((x) => typeof x === 'string' && x)
    : (Array.isArray(raw.channels) ? raw.channels.filter((x) => typeof x === 'string' && x) : []);
  const channel = spec.channel && typeof spec.channel === 'object' && !Array.isArray(spec.channel)
    ? spec.channel
    : (raw.channel && typeof raw.channel === 'object' && !Array.isArray(raw.channel) ? raw.channel : {});
  return { channels, channel };
}

/**
 * D-048 / S6：成员引擎配置了 watch 通道时，生成「读信即续挂」指令。
 * 纯按配置判断（严禁硬编码引擎名）；任何配置/模块异常一律返回 null，不影响读信。
 */
function watchRearmInstruction(root, role) {
  try {
    const roster = parseRoster(root);
    const member = (roster?.members ?? []).find((m) => m.role === role);
    const engine = String(member?.engine ?? '');
    if (!engine) return null;
    const { channels, channel } = mailChannelConfig(engine);
    if (!channels.includes('watch')) return null;
    const cfg = channel?.watch && typeof channel.watch === 'object' && !Array.isArray(channel.watch) ? channel.watch : {};
    if (cfg.enabled === false) return null;
    const params = { ...cfg, seatKey: role, projectRoot: root };
    const watchDir = resolveWatchDir({
      projectRoot: root,
      explicitDir: typeof cfg.watchDir === 'string' ? cfg.watchDir : '',
      seatKey: role,
    });
    return buildRearmInstruction(engine, watchDir, params);
  } catch { return null; }
}

/** 读信输出末尾追加续挂提示；写失败（含 /dev/full）绝不影响读信结局。 */
function appendWatchRearm(root, role, out) {
  try {
    const text = watchRearmInstruction(root, role);
    if (!text) return false;
    out('');
    out(text);
    return true;
  } catch { return false; }
}

/**
 * 读取本人全部未读信（C109）：queue/ 即未读，按 FIFO 同步输出 signed 全文后逐封原子移入 delivered/，
 * 写 readAt（deliveredAt 仅供 7 天清扫）、mail.log 事件固定为 `read`。
 * 所有输出（含空信箱提示/页眉/逐封正文/页脚）均同步确认成功；输出或搬移失败的信留在 queue（下次仍可读），
 * 已读不回滚，后续未处理信一律不静默丢弃。不改 notifiedAt / target 前缀字段 / attempts；只清 holdReason。
 * AT4：读完本批后复扫 queue；读信期间并发入队的新信立即 kickMail，通知不漏投。
 * D-048：配置了 watch 通道的成员在输出末尾追加续挂指令（失败静默）。
 */
export function readOwnMailbox(root, role, {
  now = Date.now(),
  out = writeStdoutLineSync,
  transition = transitionMail,
  appendLog = appendMailLog,
  kick = kickMail,
} = {}) {
  assertWritableRoot(root, 'mail.readOwnMailbox');
  const office = mailPaths(root, role);
  const readLockFile = join(office.dir, '.read.lock');
  return withMailFileLock(readLockFile, () => {
  const errDetail = (e) => String((e?.message && String(e.message)) || e?.code || e).slice(0, 200);
  const letters = listQueue(root, role);
  if (letters.length === 0) {
    try {
      out(`（邮局：${role} 没有未读信）`);
    } catch (e) {
      return { ok: false, role, count: letters.length, delivered: [], remaining: letters.length, error: 'output_failed', detail: errDetail(e) };
    }
    return { ok: true, role, count: 0, delivered: [], remaining: 0 };
  }
  try {
    out(`# 邮局未读信（${role}，${letters.length} 封）`);
  } catch (e) {
    return { ok: false, role, count: letters.length, delivered: [], remaining: letters.length, error: 'output_failed', detail: errDetail(e) };
  }
  const delivered = [];
  let failed = null;
  for (const letter of letters) {
    try {
      out('');
      out(`===== ${letter.id} | from ${letter.from ?? ''} =====`);
      out(String(letter.signed ?? ''));
    } catch (e) {
      failed = { id: letter.id, error: 'output_failed', detail: errDetail(e) };
      break;
    }
    try {
      const moved = transition(root, role, letter.id, {
        state: 'delivered',
        readAt: now,
        deliveredAt: now, // 仅供 delivered/ 7 天清扫；已读语义由 readAt 表达
        holdReason: null,
        holdSince: null,
        escalatedAt: null,
      }, 'delivered');
      // 并发 expire/人工 recall 可能已把信移走：transition 拒绝并返回 null。
      // 此时信并不在 delivered/，绝不能记“已读”或写 read 日志。
      if (!moved || String(moved?.state ?? '') !== 'delivered') {
        failed = { id: letter.id, error: 'transition_refused' };
        break;
      }
    } catch (e) {
      failed = { id: letter.id, error: 'transition_failed', detail: errDetail(e) };
      break;
    }
    delivered.push(letter.id);
    try {
      appendLog(root, role, 'read', { from: letter.from ?? '', to: role, id: letter.id });
    } catch (e) {
      failed = { id: letter.id, error: 'log_failed', detail: errDetail(e) };
      break;
    }
  }
  if (!failed) {
    try {
      out('');
      out(`（已读 ${delivered.length} 封）`);
    } catch (e) {
      failed = { id: null, error: 'output_failed', detail: errDetail(e) };
    }
  }
  // AT4 并发防漏投：本批读走后再复扫一次 queue；不属于本批的新信必须唤醒投递员。
  const originalIds = new Set(letters.map((l) => l.id));
  const queueAfter = listQueue(root, role);
  const concurrent = queueAfter.filter((l) => !originalIds.has(l.id));
  let kicked = false;
  if (concurrent.length > 0 && typeof kick === 'function') {
    try { kick(root, role); kicked = true; } catch { /* kick 失败不阻塞读信（服务端 tick 兜底） */ }
  }
  const remaining = queueAfter.length;
  const concurrentIds = concurrent.map((l) => l.id);
  if (failed) {
    return { ok: false, role, count: letters.length, delivered, remaining, concurrent: concurrentIds, kicked, ...failed };
  }
  // 读信即续挂（D-048 / S6）：只有真的读到了信才需要重新挂守望。
  if (delivered.length > 0) appendWatchRearm(root, role, out);
  return { ok: true, role, count: letters.length, delivered, remaining, concurrent: concurrentIds, kicked };
  });
}

/** 宿主机 human 判定（与 send.mjs resolveFromRole 同源规则：无 HC_TERMINAL_ID 且 /proc 祖先链不命中任何 hc 终端）。 */
async function isHostHuman(root) {
  if (process.env.HC_TERMINAL_ID) return false;
  try {
    const proc = await resolveFromProcAncestry(parseRoster(root));
    return !proc;
  } catch { return false; } // roster 读不了 → 保守拒绝
}

// ---------------- CLI：ls / show / retry ----------------
// 精确路径判定（非后缀）：单测 test-stage079-mail.mjs 文件名同样以 mail.mjs 结尾，不得误入 CLI。
const IS_MAIL_CLI = (() => {
  try {
    return Boolean(process.argv[1]) && realpathSync(process.argv[1]) === fileURLToPath(import.meta.url);
  } catch { return false; }
})();
// CLI 主体收敛进 async 函数：本模块顶层零 await，通道插件才能被 createRequire() 同步加载（092 S8）。
async function runMailCli() {
  assertNotInSubcli('mail.mjs');
  const args = process.argv.slice(2);
  const pos = [];
  let projectRoot = null;
  for (let i = 0; i < args.length; i++) {
    if (args[i] === '--project-root') { projectRoot = args[++i] ?? null; continue; }
    pos.push(args[i]);
  }
  const [cmd, a1, a2] = pos;
  // 088 S22（I-196 / C162 做法②）：通知不再带 `--project-root`——显式 --project-root 优先；
  // 未显式给根时仅允许 cwd 本身与注册表 dir 完全相等（T423：绝不上溯）。
  const root = projectRoot
    ? findProjectRoot(projectRoot)
    : findProjectRoot(null, { allowCwdMatchRegistry: true });
  if (!root) { console.error('未找到项目根——请传 --project-root <dir> 或设置 CODINGHUB_PROJECT_ROOT'); process.exit(2); }
  const fmtTs = (ms) => (Number.isFinite(Number(ms)) ? new Date(Number(ms)).toISOString() : '?');
  if (cmd === 'ls') {
    const roles = a1 ? [a1] : listMailRoles(root);
    if (roles.length === 0) { console.log('（邮局为空：无任何 work/mail/<收件人>/ 信箱）'); process.exit(0); }
    for (const role of roles) {
      const letters = listQueue(root, role);
      console.log(`== ${role}（queue ${letters.length} 封）==`);
      letters.forEach((r, i) => {
        console.log(`${i + 1}. ${r.id}  state=${r.state}  ${r.from} → ${r.to}  type=${r.type ?? '-'}  system=${r.system ? 'Y' : 'N'}  attempts=${r.attempts}  hold=${r.holdReason ?? '-'}  expires=${fmtTs(r.expiresAt)}`);
      });
    }
    process.exit(0);
  }
  if (cmd === 'show') {
    if (!a1 || !a2) { console.error('用法：node scripts/mail.mjs show <role> <id>'); process.exit(2); }
    const record = readMail(root, a1, a2);
    if (!record) { console.error(`未找到信件 ${a2}（${a1}）`); process.exit(2); }
    console.log(`# ${a1}/${a2}`);
    console.log(JSON.stringify(record, null, 2));
    process.exit(0);
  }
  if (cmd === 'retry') {
    if (!a1 || !a2) { console.error('用法：node scripts/mail.mjs retry <role> <id>'); process.exit(2); }
    const ok = await isHostHuman(root);
    if (!ok) { console.error('权限越界：retry 仅限宿主机 human（hc 终端内代理不得重投死信）'); process.exit(2); }
    const r = await retryDeadMail(root, a1, a2);
    if (r.error) { console.error(r.error); process.exit(2); }
    console.log(`↻ 已重新入队：${a2}（${a1}，attempts 清零并已唤醒投递员）`);
    process.exit(0);
  }
  if (cmd === 'read') {
    if (a1) { console.error('用法：node scripts/mail.mjs read [--project-root <dir>]（只能读本人信箱，不接受职位参数）'); process.exit(2); }
    const id = resolveReadRole(root);
    if (!id.ok) { console.error(`✗ 无法确认调用者职位（${id.error}${id.detail ? `：${id.detail}` : ''}）——read 只允许在册 hc 终端内的本人执行`); process.exit(2); }
    const r = readOwnMailbox(root, id.role);
    if (!r.ok) {
      console.error(`✗ 读取未完成：已读 ${r.delivered.length} 封，${r.remaining} 封仍在 queue（失败 ${r.id ?? '?'}: ${r.error}${r.detail ? ` ${r.detail}` : ''}）`);
      process.exit(1);
    }
    process.exit(0);
  }
  console.error('用法：node scripts/mail.mjs <read | ls [role] | show <role> <id> | retry <role> <id>> [--project-root <dir>]');
  process.exit(2);
}

if (IS_MAIL_CLI) {
  runMailCli().catch((err) => {
    console.error(err?.stack || err);
    process.exit(1);
  });
}
