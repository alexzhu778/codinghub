// L2 计划任务调度引擎：本地时区触发器纯算法 + 原子落盘的任务存储 + 到期执行。
//
// 本模块只依赖 Node 内建模块，不导入传输层或投递层；到期信件经调用方注入的
// deliverFn 入邮局，本模块不关心投递通道细节。

import { chmodSync, existsSync, mkdirSync, readFileSync, renameSync, unlinkSync, writeFileSync } from 'node:fs';
import { dirname, join, resolve } from 'node:path';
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

function writeStore(projectRoot, tasks) {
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

export async function runScheduleNow(projectRoot, id, { deliverFn, nowMs = Date.now() } = {}) {
  const rootAbs = resolve(String(projectRoot));
  const targetId = normalizeId(id);
  if (!targetId) throw invalidParams('id 必须是非空字符串');
  const now = Number(nowMs);
  const effectiveNow = Number.isFinite(now) ? now : Date.now();
  const { tasks } = readStore(rootAbs);
  const task = tasks.find((item) => item.id === targetId);
  if (!task) throw notFound(`未找到计划任务：${targetId}`);
  if (typeof deliverFn !== 'function') throw invalidParams('deliverFn 必须是函数');
  const isoNow = new Date(effectiveNow).toISOString();
  try {
    const res = await deliverFn({ projectRoot: rootAbs, task, signed: formatScheduleMailBody(task) });
    task.lastStatus = 'ok';
    task.lastMailId = res?.mailId ?? res?.id ?? null;
    task.lastError = null;
  } catch (error) {
    task.lastStatus = 'error';
    task.lastError = error?.message ?? String(error);
    if (shouldDisableOnDeliveryError(error)) {
      task.lastMailId = null;
      task.enabled = false;
      task.nextRunAt = null;
    }
  }
  task.runCount = runCountOf(task) + 1;
  task.lastRunAt = isoNow;
  task.updatedAt = isoNow;
  writeStore(rootAbs, tasks);
  return { ok: task.lastStatus === 'ok', task, mailId: task.lastMailId ?? null, error: task.lastError ?? null };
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
    const { tasks } = readStore(rootAbs);
    const triggered = [];
    const errors = [];
    let changed = false;
    for (const task of tasks) {
      if (task.enabled !== true || !task.nextRunAt) continue;
      const dueMs = Date.parse(task.nextRunAt);
      if (!Number.isFinite(dueMs) || dueMs > effectiveNow) continue;
      changed = true;
      let res = null;
      let errorMessage = null;
      let deliveryError = null;
      try {
        res = await deliverFn({ projectRoot: rootAbs, task, signed: formatScheduleMailBody(task) });
      } catch (error) {
        deliveryError = error;
        errorMessage = error?.message ?? String(error);
      }
      task.lastRunAt = isoNow;
      task.updatedAt = isoNow;
      task.runCount = runCountOf(task) + 1;
      if (errorMessage === null) {
        task.lastStatus = 'ok';
        task.lastMailId = res?.mailId ?? res?.id ?? null;
        task.lastError = null;
        triggered.push(task.id);
      } else {
        task.lastStatus = 'error';
        task.lastError = errorMessage;
        if (shouldDisableOnDeliveryError(deliveryError)) {
          task.lastMailId = null;
        }
        errors.push({ id: task.id, taskId: task.id, error: errorMessage, message: errorMessage });
      }
      const kind = task.trigger?.kind;
      if (deliveryError && shouldDisableOnDeliveryError(deliveryError)) {
        task.enabled = false;
        task.nextRunAt = null;
      } else if (kind === 'once_at' || kind === 'once_delay') {
        task.enabled = false;
        task.nextRunAt = null;
        task.completedAt = isoNow;
      } else if (kind === 'daily' || kind === 'weekly' || kind === 'monthly') {
        task.nextRunAt = computeNextRunAt(task.trigger, effectiveNow);
      }
    }
    if (changed) writeStore(rootAbs, tasks);
    return { triggered, errors, skippedBusy: false };
  } finally {
    activeTicks.delete(rootAbs);
  }
}
