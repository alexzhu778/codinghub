// L2 计划任务调度引擎：本地时区触发器纯算法 + 原子落盘的任务存储 + 到期执行。
//
// 本模块只依赖 Node 内建模块，不导入传输层或投递层；到期信件经调用方注入的
// deliverFn 入邮局，本模块不关心投递通道细节。

import {
  chmodSync, existsSync, mkdirSync, readFileSync, realpathSync, renameSync, unlinkSync, writeFileSync,
} from 'node:fs';
import { homedir, userInfo } from 'node:os';
import { basename, dirname, isAbsolute, join, resolve, sep } from 'node:path';
import { randomBytes } from 'node:crypto';

/** 创建带 code 与 exitCode 的错误：校验错误统一 INVALID_PARAMS/2，不存在统一 NOT_FOUND/1。 */
export function makeError(code, message, exitCode) {
  const err = new Error(message);
  err.code = code;
  err.exitCode = exitCode;
  return err;
}

function invalidParams(message) {
  return makeError('INVALID_PARAMS', message, 2);
}

function notFound(message) {
  return makeError('NOT_FOUND', message, 1);
}

export const SCHEDULE_TRIGGER_KINDS = Object.freeze(['once_at', 'once_delay', 'daily', 'weekly', 'monthly']);

export function schedulesFilePath(projectRoot) {
  return join(resolve(String(projectRoot)), 'work', 'runtime', 'schedules.json');
}

function isPlainObject(value) {
  return value !== null && typeof value === 'object' && !Array.isArray(value);
}

function readStore(projectRoot) {
  const file = schedulesFilePath(projectRoot);
  if (!existsSync(file)) return { version: 1, tasks: [] };
  try {
    const parsed = JSON.parse(readFileSync(file, 'utf8'));
    if (!parsed || typeof parsed !== 'object' || !Array.isArray(parsed.tasks)) {
      return { version: 1, tasks: [] };
    }
    return { version: 1, tasks: parsed.tasks.filter((task) => isPlainObject(task)) };
  } catch {
    return { version: 1, tasks: [] };
  }
}

// ---------- 测试态写根护栏（与既有测试态写护卫完全同口径，仅依赖 Node 内建模块） ----------
// 本模块静态导入只允许 Node 内建模块，故在此内联实现同一口径：非测试态
// （CODINGHUB_TEST !== '1'）立即返回、零磁盘 I/O；测试态拒写真实宿主注册表
// 登记项目根内的任意路径，真实注册表恒为宿主 ~/.config/codinghub/projects.json，
// 绝不受 CODINGHUB_PROJECTS_FILE 覆盖，CODINGHUB_TEST_REAL_REGISTRY 仅追加注入。
function schedulesIsTestMode(env = process.env) {
  return String(env?.CODINGHUB_TEST ?? '').trim() === '1';
}

function schedulesSafeRealpath(targetPath) {
  const resolved = resolve(String(targetPath ?? ''));
  try {
    return realpathSync(resolved);
  } catch { /* 目标尚不存在：继续逐级上溯 */ }
  const missing = [];
  let current = resolved;
  for (;;) {
    const parent = dirname(current);
    if (parent === current) return resolved;
    missing.push(basename(current));
    current = parent;
    try {
      const real = realpathSync(current);
      return join(real, ...missing.reverse());
    } catch { /* 继续上溯 */ }
  }
}

function schedulesRealRegistryPaths(env = process.env) {
  const candidates = [];
  try {
    const hostHome = userInfo()?.homedir;
    if (typeof hostHome === 'string' && hostHome.trim()) {
      candidates.push(join(hostHome, '.config', 'codinghub', 'projects.json'));
    }
  } catch { /* 取不到宿主 home：退回 homedir() */ }
  try {
    const home = homedir();
    if (typeof home === 'string' && home.trim()) {
      candidates.push(join(home, '.config', 'codinghub', 'projects.json'));
    }
  } catch { /* ignore */ }
  const injected = typeof env?.CODINGHUB_TEST_REAL_REGISTRY === 'string'
    ? env.CODINGHUB_TEST_REAL_REGISTRY.trim()
    : '';
  if (injected) candidates.push(injected);

  const out = [];
  const seen = new Set();
  for (const candidate of candidates) {
    if (!candidate) continue;
    const abs = schedulesSafeRealpath(candidate);
    if (seen.has(abs)) continue;
    seen.add(abs);
    out.push(abs);
  }
  return out;
}

function schedulesRealRegisteredRoots(env = process.env) {
  const out = [];
  const seen = new Set();
  for (const registryPath of schedulesRealRegistryPaths(env)) {
    try {
      if (!existsSync(registryPath)) continue;
      const parsed = JSON.parse(readFileSync(registryPath, 'utf8'));
      const list = Array.isArray(parsed?.projects) ? parsed.projects : [];
      for (const entry of list) {
        const dirRaw = typeof entry?.dir === 'string' ? entry.dir.trim() : '';
        if (!dirRaw || !isAbsolute(dirRaw)) continue;
        const abs = schedulesSafeRealpath(dirRaw);
        if (seen.has(abs)) continue;
        seen.add(abs);
        out.push(abs);
      }
    } catch { /* 缺失/损坏 JSON 静默忽略 */ }
  }
  return out;
}

function schedulesRealRegisteredRoot(targetPath, env = process.env) {
  if (typeof targetPath !== 'string' || targetPath.trim() === '') return null;
  const targetAbs = schedulesSafeRealpath(targetPath);
  for (const projDir of schedulesRealRegisteredRoots(env)) {
    if (targetAbs === projDir || targetAbs.startsWith(projDir + sep)) return projDir;
  }
  return null;
}

/** 测试态拒写真实已登记项目（含其内部任意路径）；非测试态/空路径零行为、零磁盘 I/O。 */
export function assertWritableRoot(rootOrPath, op = 'write', env = process.env) {
  if (!schedulesIsTestMode(env)) return;
  const raw = typeof rootOrPath === 'string' ? rootOrPath.trim() : '';
  if (!raw) return;
  const target = schedulesSafeRealpath(raw);
  const matched = schedulesRealRegisteredRoot(target, env);
  if (matched) {
    throw new Error(`[CODINGHUB_TEST_GUARD] 测试态（CODINGHUB_TEST=1）禁止写入真实已登记项目（${op}）: ${target} ∈ ${matched}`);
  }
}

// ---------- 进程内按项目根串行锁（异步临界段互斥） ----------
// 键为 resolve(projectRoot)。同步读写函数本身无 await 交错点、天然串行；异步
// 路径（包括下方 Async 变体及 runScheduleNow / tickProjectSchedules 的读写段）
// 一律经此锁串行，耗时投递 await 期间不持锁，投递后重新持锁重读最新盘面合并。
const projectStoreLocks = new Map();

export async function withProjectStoreLock(projectRoot, fn) {
  if (typeof fn !== 'function') throw invalidParams('withProjectStoreLock 需要函数参数');
  const key = resolve(String(projectRoot));
  const previous = projectStoreLocks.get(key) ?? Promise.resolve();
  let releaseLock = null;
  const held = new Promise((resolveRelease) => { releaseLock = resolveRelease; });
  const tail = previous.then(() => held, () => held);
  projectStoreLocks.set(key, tail);
  try {
    await previous.catch(() => {});
    return await fn();
  } finally {
    releaseLock();
    if (projectStoreLocks.get(key) === tail) projectStoreLocks.delete(key);
  }
}

function cloneScheduleTask(task) {
  if (!task || typeof task !== 'object') return task;
  return JSON.parse(JSON.stringify(task));
}

function writeStore(projectRoot, tasks) {
  assertWritableRoot(projectRoot, 'schedules.writeStore');
  const file = schedulesFilePath(projectRoot);
  const dir = dirname(file);
  mkdirSync(dir, { recursive: true });
  const tmp = join(dir, `.schedules.json.tmp-${process.pid}-${Date.now()}-${randomBytes(2).toString('hex')}`);
  try {
    writeFileSync(tmp, `${JSON.stringify({ version: 1, tasks }, null, 2)}\n`, { mode: 0o600 });
    chmodSync(tmp, 0o600);
    renameSync(tmp, file);
    chmodSync(file, 0o600);
  } catch (error) {
    try { unlinkSync(tmp); } catch { /* 临时文件清理失败不掩盖原错误 */ }
    throw error;
  }
}

function daysInMonth(year, monthIndex0) {
  return new Date(year, monthIndex0 + 1, 0).getDate();
}

const LOCAL_OR_ISO_RE = /^(\d{4})-(\d{2})-(\d{2})(?:[T ](\d{2}):(\d{2})(?::(\d{2})(?:\.(\d{1,3})\d*)?)?)?(Z|z|[+-]\d{2}:\d{2}|[+-]\d{4})?$/;

function parseLocalOrIsoDate(raw) {
  if (typeof raw !== 'string' || raw.trim() === '') {
    throw invalidParams('时间字符串必须是非空字符串');
  }
  const str = raw.trim();
  const match = LOCAL_OR_ISO_RE.exec(str);
  if (!match) throw invalidParams(`非法的时间格式：${str}`);
  const year = Number(match[1]);
  const month = Number(match[2]);
  const day = Number(match[3]);
  const hour = match[4] === undefined ? 0 : Number(match[4]);
  const minute = match[5] === undefined ? 0 : Number(match[5]);
  const second = match[6] === undefined ? 0 : Number(match[6]);
  const millisecond = match[7] === undefined ? 0 : Number(match[7].padEnd(3, '0'));
  const tz = match[8];
  if (month < 1 || month > 12) throw invalidParams(`非法的时间格式：${str}`);
  if (day < 1 || day > daysInMonth(year, month - 1)) throw invalidParams(`非法的时间格式：${str}`);
  if (hour > 23 || minute > 59 || second > 59) throw invalidParams(`非法的时间格式：${str}`);
  if (tz) {
    const ts = Date.parse(str);
    if (!Number.isFinite(ts)) throw invalidParams(`非法的时间格式：${str}`);
    return ts;
  }
  const date = new Date(year, month - 1, day, hour, minute, second, millisecond);
  if (
    date.getFullYear() !== year
    || date.getMonth() !== month - 1
    || date.getDate() !== day
    || date.getHours() !== hour
    || date.getMinutes() !== minute
    || date.getSeconds() !== second
  ) {
    throw invalidParams(`非法的时间格式：${str}`);
  }
  return date.getTime();
}

function requireInt(value, field, min, max) {
  if (typeof value !== 'number' || !Number.isInteger(value) || value < min || value > max) {
    throw invalidParams(`${field} 必须是 ${min}..${max} 的整数`);
  }
  return value;
}

function optionalHoursMinutesDelay(raw) {
  const hasHours = raw.hours !== undefined && raw.hours !== null;
  const hasMinutes = raw.minutes !== undefined && raw.minutes !== null;
  if (!hasHours && !hasMinutes) return null;
  const hours = hasHours ? raw.hours : 0;
  const minutes = hasMinutes ? raw.minutes : 0;
  if (typeof hours !== 'number' || typeof minutes !== 'number' || !Number.isFinite(hours) || !Number.isFinite(minutes)) {
    throw invalidParams('once_delay 的 hours/minutes 必须是数字');
  }
  const total = Math.floor(hours) * 60 + Math.floor(minutes);
  if (!Number.isInteger(total) || total < 1 || total > 525600) {
    throw invalidParams('once_delay 的总时长必须是 1..525600 分钟内的整数');
  }
  return total;
}

export function computeNextRunAt(trigger, afterMs = Date.now()) {
  if (!isPlainObject(trigger) || typeof trigger.kind !== 'string') return null;
  const after = Number(afterMs);
  if (!Number.isFinite(after)) return null;
  if (trigger.kind === 'once_at') {
    let ts;
    try {
      ts = parseLocalOrIsoDate(trigger.runAt);
    } catch {
      return null;
    }
    return Number.isFinite(ts) && ts > after ? new Date(ts).toISOString() : null;
  }
  if (trigger.kind === 'once_delay') return null;
  if (trigger.kind === 'daily') {
    const { hour, minute } = trigger;
    if (!Number.isInteger(hour) || hour < 0 || hour > 23 || !Number.isInteger(minute) || minute < 0 || minute > 59) return null;
    const base = new Date(after);
    let candidate = new Date(base.getFullYear(), base.getMonth(), base.getDate(), hour, minute, 0, 0);
    if (candidate.getTime() <= after) {
      candidate = new Date(base.getFullYear(), base.getMonth(), base.getDate() + 1, hour, minute, 0, 0);
    }
    return candidate.toISOString();
  }
  if (trigger.kind === 'weekly') {
    const { weekdays, hour, minute } = trigger;
    if (!Array.isArray(weekdays) || weekdays.length === 0) return null;
    if (!weekdays.every((d) => Number.isInteger(d) && d >= 0 && d <= 6)) return null;
    if (!Number.isInteger(hour) || hour < 0 || hour > 23 || !Number.isInteger(minute) || minute < 0 || minute > 59) return null;
    const wanted = new Set(weekdays);
    const base = new Date(after);
    for (let offset = 0; offset <= 7; offset += 1) {
      const candidate = new Date(base.getFullYear(), base.getMonth(), base.getDate() + offset, hour, minute, 0, 0);
      if (wanted.has(candidate.getDay()) && candidate.getTime() > after) return candidate.toISOString();
    }
    return null;
  }
  if (trigger.kind === 'monthly') {
    const { dayOfMonth, hour, minute } = trigger;
    if (!Number.isInteger(dayOfMonth) || dayOfMonth < 1 || dayOfMonth > 31) return null;
    if (!Number.isInteger(hour) || hour < 0 || hour > 23 || !Number.isInteger(minute) || minute < 0 || minute > 59) return null;
    const base = new Date(after);
    for (let offset = 0; offset < 24; offset += 1) {
      const monthDate = new Date(base.getFullYear(), base.getMonth() + offset, 1);
      const y = monthDate.getFullYear();
      const m = monthDate.getMonth();
      const clampedDay = Math.min(dayOfMonth, daysInMonth(y, m));
      const candidate = new Date(y, m, clampedDay, hour, minute, 0, 0);
      if (candidate.getTime() > after) return candidate.toISOString();
    }
    return null;
  }
  return null;
}

export function validateAndNormalizeTrigger(raw, nowMs = Date.now()) {
  if (!isPlainObject(raw)) throw invalidParams('trigger 必须是对象');
  const kind = typeof raw.kind === 'string' ? raw.kind.trim() : '';
  if (!SCHEDULE_TRIGGER_KINDS.includes(kind)) {
    throw invalidParams(`trigger.kind 必须是以下之一：${SCHEDULE_TRIGGER_KINDS.join('|')}`);
  }
  const now = Number(nowMs);
  const effectiveNow = Number.isFinite(now) ? now : Date.now();
  if (kind === 'once_at') {
    if (typeof raw.runAt !== 'string' || raw.runAt.trim() === '') {
      throw invalidParams('once_at 需要非空 runAt');
    }
    const ts = parseLocalOrIsoDate(raw.runAt);
    const iso = new Date(ts).toISOString();
    return {
      trigger: { kind: 'once_at', runAt: iso },
      nextRunAt: ts > effectiveNow ? iso : null,
    };
  }
  if (kind === 'once_delay') {
    let delayMinutes;
    if (raw.delayMinutes !== undefined && raw.delayMinutes !== null) {
      const value = raw.delayMinutes;
      if (typeof value !== 'number' || !Number.isInteger(value) || value < 1 || value > 525600) {
        throw invalidParams('once_delay.delayMinutes 必须是 1..525600 的正整数');
      }
      delayMinutes = value;
    } else {
      delayMinutes = optionalHoursMinutesDelay(raw);
      if (delayMinutes === null) throw invalidParams('once_delay 需要 delayMinutes 或 hours/minutes');
    }
    const trigger = { kind: 'once_delay', delayMinutes };
    return { trigger, nextRunAt: new Date(effectiveNow + delayMinutes * 60_000).toISOString() };
  }
  if (kind === 'daily') {
    const hour = requireInt(raw.hour, 'daily.hour', 0, 23);
    const minute = requireInt(raw.minute, 'daily.minute', 0, 59);
    const trigger = { kind: 'daily', hour, minute };
    return { trigger, nextRunAt: computeNextRunAt(trigger, effectiveNow) };
  }
  if (kind === 'weekly') {
    if (!Array.isArray(raw.weekdays) || raw.weekdays.length === 0) {
      throw invalidParams('weekly.weekdays 必须是非空数组');
    }
    for (const day of raw.weekdays) {
      if (typeof day !== 'number' || !Number.isInteger(day) || day < 0 || day > 6) {
        throw invalidParams('weekly.weekdays 每项必须是 0..6 的整数');
      }
    }
    const weekdays = [...new Set(raw.weekdays)].sort((a, b) => a - b);
    const hour = requireInt(raw.hour, 'weekly.hour', 0, 23);
    const minute = requireInt(raw.minute, 'weekly.minute', 0, 59);
    const trigger = { kind: 'weekly', weekdays, hour, minute };
    return { trigger, nextRunAt: computeNextRunAt(trigger, effectiveNow) };
  }
  const dayOfMonth = requireInt(raw.dayOfMonth, 'monthly.dayOfMonth', 1, 31);
  const hour = requireInt(raw.hour, 'monthly.hour', 0, 23);
  const minute = requireInt(raw.minute, 'monthly.minute', 0, 59);
  const trigger = { kind: 'monthly', dayOfMonth, hour, minute };
  return { trigger, nextRunAt: computeNextRunAt(trigger, effectiveNow) };
}

function validateName(raw) {
  if (typeof raw !== 'string') throw invalidParams('name 必须是非空字符串');
  const name = raw.trim();
  if (name.length < 1 || name.length > 80) throw invalidParams('name 去首尾空白后长度必须为 1..80 字符');
  return name;
}

function validateRecipient(raw, allowedRecipients) {
  if (typeof raw !== 'string' || raw.trim() === '') throw invalidParams('to 必须是非空字符串');
  const to = raw.trim();
  if (to === 'human') throw invalidParams('计划任务收件人不能是 human');
  if (Array.isArray(allowedRecipients) && !allowedRecipients.includes(to)) {
    throw invalidParams(`收件人不在允许列表内：${to}`);
  }
  return to;
}

function validateMessage(raw) {
  if (typeof raw !== 'string') throw invalidParams('message 必须是非空字符串');
  const message = raw.trim();
  if (message.length < 1 || message.length > 4000) throw invalidParams('message 去首尾空白后长度必须为 1..4000 字符');
  return message;
}

function normalizeId(raw, field = 'id') {
  if (typeof raw === 'string') return raw.trim();
  if (typeof raw === 'number' && Number.isFinite(raw)) return String(raw);
  if (raw === undefined || raw === null) return '';
  throw invalidParams(`${field} 必须是非空字符串`);
}

function runCountOf(task) {
  const value = Number(task?.runCount);
  return Number.isFinite(value) && value >= 0 ? Math.floor(value) : 0;
}

export function listSchedules(projectRoot) {
  const rootAbs = resolve(String(projectRoot));
  const { tasks } = readStore(rootAbs);
  return { projectRoot: rootAbs, tasks };
}

export function upsertSchedule(projectRoot, input, { allowedRecipients = null, nowMs = Date.now() } = {}) {
  const rootAbs = resolve(String(projectRoot));
  if (!isPlainObject(input)) throw invalidParams('task 必须是对象');
  const now = Number(nowMs);
  const effectiveNow = Number.isFinite(now) ? now : Date.now();
  const name = validateName(input.name);
  const to = validateRecipient(input.to, allowedRecipients);
  const message = validateMessage(input.message);
  let enabled = true;
  if (input.enabled !== undefined) {
    if (typeof input.enabled !== 'boolean') throw invalidParams('enabled 必须是布尔值');
    enabled = input.enabled;
  }
  const { trigger, nextRunAt: normalizedNextRunAt } = validateAndNormalizeTrigger(input.trigger, effectiveNow);
  const id = normalizeId(input.id ?? '');
  const { tasks } = readStore(rootAbs);
  const updatedAt = new Date(effectiveNow).toISOString();

  if (id) {
    const index = tasks.findIndex((task) => task.id === id);
    if (index < 0) throw notFound(`未找到计划任务：${id}`);
    const existing = tasks[index];
    const triggerChanged = JSON.stringify(existing.trigger ?? null) !== JSON.stringify(trigger);
    let nextRunAt = null;
    let completedAt = existing.completedAt ?? null;
    if (enabled) {
      if (trigger.kind === 'once_at') {
        const ts = parseLocalOrIsoDate(trigger.runAt);
        if (ts <= effectiveNow) throw invalidParams('单次定时时间必须在未来');
        nextRunAt = new Date(ts).toISOString();
        completedAt = null;
      } else if (trigger.kind === 'once_delay') {
        completedAt = null;
        if (triggerChanged || existing.enabled !== true) {
          nextRunAt = new Date(effectiveNow + trigger.delayMinutes * 60_000).toISOString();
        } else if (typeof existing.nextRunAt === 'string' && existing.nextRunAt) {
          nextRunAt = existing.nextRunAt;
        } else {
          nextRunAt = new Date(effectiveNow + trigger.delayMinutes * 60_000).toISOString();
        }
      } else if (triggerChanged || existing.enabled !== true) {
        nextRunAt = computeNextRunAt(trigger, effectiveNow);
        completedAt = null;
      } else if (typeof existing.nextRunAt === 'string' && existing.nextRunAt) {
        nextRunAt = existing.nextRunAt;
      } else {
        nextRunAt = normalizedNextRunAt;
      }
    }
    const task = {
      ...existing,
      id: existing.id,
      name,
      to,
      message,
      trigger,
      enabled,
      nextRunAt,
      createdAt: existing.createdAt ?? updatedAt,
      updatedAt,
      runCount: runCountOf(existing),
      lastRunAt: existing.lastRunAt ?? null,
      lastStatus: existing.lastStatus ?? null,
      lastMailId: existing.lastMailId ?? null,
      lastError: existing.lastError ?? null,
      completedAt,
    };
    tasks[index] = task;
    writeStore(rootAbs, tasks);
    return { task, tasks };
  }

  if (enabled && trigger.kind === 'once_at') {
    const ts = parseLocalOrIsoDate(trigger.runAt);
    if (ts <= effectiveNow) throw invalidParams('单次定时时间必须在未来');
  }
  let newId = `sch-${effectiveNow}-${randomBytes(2).toString('hex')}`;
  for (let attempt = 0; tasks.some((task) => task.id === newId) && attempt < 8; attempt += 1) {
    newId = `sch-${effectiveNow}-${randomBytes(2).toString('hex')}`;
  }
  const task = {
    id: newId,
    name,
    to,
    message,
    trigger,
    enabled,
    nextRunAt: enabled ? normalizedNextRunAt : null,
    createdAt: updatedAt,
    updatedAt,
    runCount: 0,
    lastRunAt: null,
    lastStatus: null,
    lastMailId: null,
    lastError: null,
    completedAt: null,
  };
  tasks.push(task);
  writeStore(rootAbs, tasks);
  return { task, tasks };
}

export function deleteSchedule(projectRoot, id) {
  const rootAbs = resolve(String(projectRoot));
  const targetId = normalizeId(id);
  if (!targetId) throw invalidParams('id 必须是非空字符串');
  const { tasks } = readStore(rootAbs);
  const index = tasks.findIndex((task) => task.id === targetId);
  if (index < 0) throw notFound(`未找到计划任务：${targetId}`);
  tasks.splice(index, 1);
  writeStore(rootAbs, tasks);
  return { deleted: true, id: targetId, tasks };
}

function shouldDisableOnDeliveryError(err) { return Boolean(err && (err.disableSchedule === true || err.code === 'RECIPIENT_NOT_IN_ROSTER')); }

export function toggleSchedule(projectRoot, id, enabled, { nowMs = Date.now(), allowedRecipients = null } = {}) {
  const rootAbs = resolve(String(projectRoot));
  if (typeof enabled !== 'boolean') throw invalidParams('enabled 必须是布尔值');
  const targetId = normalizeId(id);
  if (!targetId) throw invalidParams('id 必须是非空字符串');
  const now = Number(nowMs);
  const effectiveNow = Number.isFinite(now) ? now : Date.now();
  const { tasks } = readStore(rootAbs);
  const task = tasks.find((item) => item.id === targetId);
  if (!task) throw notFound(`未找到计划任务：${targetId}`);
  if (enabled === true && Array.isArray(allowedRecipients) && !allowedRecipients.includes(task.to)) {
    throw invalidParams(`收件人不在允许列表内：${task.to}`);
  }
  if (enabled) {
    const kind = task.trigger?.kind;
    if (kind === 'once_at') {
      let ts;
      try {
        ts = parseLocalOrIsoDate(task.trigger.runAt);
      } catch {
        throw invalidParams('单次定时时间已过去，请先修改触发时间后再启用');
      }
      if (!Number.isFinite(ts) || ts <= effectiveNow) {
        throw invalidParams('单次定时时间已过去，请先修改触发时间后再启用');
      }
      task.nextRunAt = new Date(ts).toISOString();
    } else if (kind === 'once_delay') {
      const delayMinutes = task.trigger?.delayMinutes;
      if (typeof delayMinutes !== 'number' || !Number.isInteger(delayMinutes) || delayMinutes < 1 || delayMinutes > 525600) {
        throw invalidParams('once_delay.delayMinutes 必须是 1..525600 的正整数');
      }
      const existingNext = typeof task.nextRunAt === 'string' ? Date.parse(task.nextRunAt) : NaN;
      if (!Number.isFinite(existingNext) || existingNext <= effectiveNow) {
        task.nextRunAt = new Date(effectiveNow + delayMinutes * 60_000).toISOString();
      }
    } else if (kind === 'daily' || kind === 'weekly' || kind === 'monthly') {
      const existingNext = typeof task.nextRunAt === 'string' ? Date.parse(task.nextRunAt) : NaN;
      if (!Number.isFinite(existingNext) || existingNext <= effectiveNow) {
        task.nextRunAt = computeNextRunAt(task.trigger, effectiveNow);
      }
    } else {
      throw invalidParams('计划任务触发器不合法');
    }
    task.enabled = true;
    task.completedAt = null;
  } else {
    task.enabled = false;
    task.nextRunAt = null;
  }
  task.updatedAt = new Date(effectiveNow).toISOString();
  writeStore(rootAbs, tasks);
  return { task, tasks };
}

export function formatScheduleMailBody(task) {
  return `[from: scheduler] [SCHEDULE ${task.id} · ${task.name}] ${task.message}`;
}

// Async 变体：在同一进程内串行锁下执行与同步版完全相同的读写段，供异步调用方
// 与 runScheduleNow / tickProjectSchedules 的投递后合并段统一互斥；同步版签名不变。
export async function upsertScheduleAsync(projectRoot, input, options = {}) {
  return withProjectStoreLock(projectRoot, async () => upsertSchedule(projectRoot, input, options));
}

export async function deleteScheduleAsync(projectRoot, id) {
  return withProjectStoreLock(projectRoot, async () => deleteSchedule(projectRoot, id));
}

export async function toggleScheduleAsync(projectRoot, id, enabled, options = {}) {
  return withProjectStoreLock(projectRoot, async () => toggleSchedule(projectRoot, id, enabled, options));
}

export async function listSchedulesAsync(projectRoot) {
  return withProjectStoreLock(projectRoot, async () => listSchedules(projectRoot));
}

export async function runScheduleNow(projectRoot, id, { deliverFn, nowMs = Date.now() } = {}) {
  const rootAbs = resolve(String(projectRoot));
  const targetId = normalizeId(id);
  if (!targetId) throw invalidParams('id 必须是非空字符串');
  const now = Number(nowMs);
  const effectiveNow = Number.isFinite(now) ? now : Date.now();
  const isoNow = new Date(effectiveNow).toISOString();

  // 投递前短暂持锁读取任务快照；耗时外部投递必须在锁外 await，避免长持锁
  // 阻塞并发 CRUD。投递函数收到的是快照克隆，盘面以投递后合并为准。
  const snapshotTask = await withProjectStoreLock(rootAbs, async () => {
    const { tasks } = readStore(rootAbs);
    const task = tasks.find((item) => item.id === targetId);
    if (!task) throw notFound(`未找到计划任务：${targetId}`);
    return cloneScheduleTask(task);
  });
  if (typeof deliverFn !== 'function') throw invalidParams('deliverFn 必须是函数');

  let res = null;
  let deliveryError = null;
  try {
    res = await deliverFn({
      projectRoot: rootAbs,
      task: cloneScheduleTask(snapshotTask),
      signed: formatScheduleMailBody(snapshotTask),
    });
  } catch (error) {
    deliveryError = error;
  }
  const disableOnError = deliveryError !== null && shouldDisableOnDeliveryError(deliveryError);
  const errorMessage = deliveryError === null ? null : (deliveryError?.message ?? String(deliveryError));

  // 投递后再次持锁、重新读取盘上最新数组，仅把运行态字段精准合并回最新任务：
  // 并发删除的任务绝不复活；并发改过的标题/触发/正文/启用态等配置一律保留最新值，
  // 仅撤席自动停用（enabled/nextRunAt）这一运行态例外覆盖最新启用态。
  let mergedTask = null;
  await withProjectStoreLock(rootAbs, async () => {
    const { tasks } = readStore(rootAbs);
    const latest = tasks.find((item) => item.id === targetId);
    if (!latest) {
      mergedTask = {
        ...cloneScheduleTask(snapshotTask),
        lastStatus: deliveryError === null ? 'ok' : 'error',
        lastError: errorMessage,
        lastMailId: deliveryError === null
          ? (res?.mailId ?? res?.id ?? null)
          : (disableOnError ? null : (snapshotTask.lastMailId ?? null)),
        runCount: runCountOf(snapshotTask) + 1,
        lastRunAt: isoNow,
        updatedAt: isoNow,
        ...(disableOnError ? { enabled: false, nextRunAt: null } : {}),
      };
      return;
    }
    latest.lastStatus = deliveryError === null ? 'ok' : 'error';
    latest.lastError = errorMessage;
    if (deliveryError === null) {
      latest.lastMailId = res?.mailId ?? res?.id ?? null;
    } else if (disableOnError) {
      latest.lastMailId = null;
    }
    latest.runCount = runCountOf(latest) + 1;
    latest.lastRunAt = isoNow;
    latest.updatedAt = isoNow;
    if (disableOnError) {
      latest.enabled = false;
      latest.nextRunAt = null;
    }
    writeStore(rootAbs, tasks);
    mergedTask = latest;
  });
  return {
    ok: mergedTask.lastStatus === 'ok',
    task: mergedTask,
    mailId: mergedTask.lastMailId ?? null,
    error: mergedTask.lastError ?? null,
  };
}

const activeTicks = new Set();

export async function tickProjectSchedules(projectRoot, { deliverFn, nowMs = Date.now() } = {}) {
  const rootAbs = resolve(String(projectRoot));
  if (activeTicks.has(rootAbs)) {
    return { triggered: [], errors: [], skippedBusy: true };
  }
  activeTicks.add(rootAbs);
  try {
    const now = Number(nowMs);
    const effectiveNow = Number.isFinite(now) ? now : Date.now();
    const isoNow = new Date(effectiveNow).toISOString();

    // 投递前短暂持锁读取到期任务快照；每条任务的耗时投递都在锁外进行，
    // 投递后逐条重新持锁重读最新盘面、仅合并运行态字段并原子写盘，杜绝整表
    // 旧快照覆盖期间的并发新增/编辑/启停/删除。
    const dueSnapshots = await withProjectStoreLock(rootAbs, async () => {
      const { tasks } = readStore(rootAbs);
      const due = [];
      for (const task of tasks) {
        if (task.enabled !== true || !task.nextRunAt) continue;
        const dueMs = Date.parse(task.nextRunAt);
        if (!Number.isFinite(dueMs) || dueMs > effectiveNow) continue;
        due.push(cloneScheduleTask(task));
      }
      return due;
    });

    const triggered = [];
    const errors = [];
    for (const dueSnapshot of dueSnapshots) {
      // 每条投递前再次短暂持锁重读该任务：前序投递的 await 期间若该任务已被
      // 并发停用/改期/删除，则以最新盘面为准跳过本轮，绝不投递已失效任务。
      const snapshotTask = await withProjectStoreLock(rootAbs, async () => {
        const { tasks } = readStore(rootAbs);
        const latest = tasks.find((item) => item.id === dueSnapshot.id);
        if (!latest || latest.enabled !== true || !latest.nextRunAt) return null;
        const dueMs = Date.parse(latest.nextRunAt);
        if (!Number.isFinite(dueMs) || dueMs > effectiveNow) return null;
        return cloneScheduleTask(latest);
      });
      if (snapshotTask === null) continue;
      let res = null;
      let errorMessage = null;
      let deliveryError = null;
      try {
        res = await deliverFn({
          projectRoot: rootAbs,
          task: cloneScheduleTask(snapshotTask),
          signed: formatScheduleMailBody(snapshotTask),
        });
      } catch (error) {
        deliveryError = error;
        errorMessage = error?.message ?? String(error);
      }
      const disableOnError = deliveryError !== null && shouldDisableOnDeliveryError(deliveryError);
      const snapshotKind = snapshotTask.trigger?.kind;

      await withProjectStoreLock(rootAbs, async () => {
        const { tasks } = readStore(rootAbs);
        const latest = tasks.find((item) => item.id === snapshotTask.id);
        if (!latest) return; // 投递期间被并发删除：绝不复活
        const latestKind = latest.trigger?.kind;
        latest.lastRunAt = isoNow;
        latest.updatedAt = isoNow;
        latest.runCount = runCountOf(latest) + 1;
        if (errorMessage === null) {
          latest.lastStatus = 'ok';
          latest.lastMailId = res?.mailId ?? res?.id ?? null;
          latest.lastError = null;
        } else {
          latest.lastStatus = 'error';
          latest.lastError = errorMessage;
          if (disableOnError) {
            latest.lastMailId = null;
          }
        }
        if (disableOnError) {
          latest.enabled = false;
          latest.nextRunAt = null;
        } else if ((snapshotKind === 'once_at' || snapshotKind === 'once_delay') && latestKind === snapshotKind) {
          latest.enabled = false;
          latest.nextRunAt = null;
          latest.completedAt = isoNow;
        } else if (latestKind === 'daily' || latestKind === 'weekly' || latestKind === 'monthly') {
          if (latest.enabled === true) {
            latest.nextRunAt = computeNextRunAt(latest.trigger, effectiveNow);
          }
        }
        writeStore(rootAbs, tasks);
      });

      if (errorMessage === null) {
        triggered.push(snapshotTask.id);
      } else {
        errors.push({
          id: snapshotTask.id,
          taskId: snapshotTask.id,
          error: errorMessage,
          message: errorMessage,
        });
      }
    }
    return { triggered, errors, skippedBusy: false };
  } finally {
    activeTicks.delete(rootAbs);
  }
}
