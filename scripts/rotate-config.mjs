// rotate-config.mjs —— 会话新生全局配置（阶段 021 · D-014 第 5 条）
//
// 唯一落盘：~/.config/codinghub/rotate-settings.json（宿主机全局，绝不污染各项目 roster.md；
// package-release.mjs 安检禁止该文件入包）。供 watchdog.mjs / rotate.mjs / initializer server.mjs 共用。
// 单测隔离：环境变量 CODINGHUB_ROTATE_SETTINGS_FILE 覆盖配置文件绝对路径。
//
// 语义：写入（patch 合并）时数值键仅接受有限 number（null/布尔/字符串/数组等一律拒绝，不做隐式转换），越界仍钳制到
// 上下限；读取时消毒（坏值静默回落/钳制默认，fail-safe，绝不让 watchdog/rotate 因半截配置崩掉）；
// 落盘一律同目录临时文件 + rename 原子替换。

import { existsSync, mkdirSync, readFileSync, renameSync, unlinkSync, writeFileSync } from 'node:fs';
import { homedir } from 'node:os';
import { dirname, join } from 'node:path';

/** 全局默认阈值（键集与默认值由 D-014 终稿锁定，不得增删）。 */
export const DEFAULT_ROTATE_SETTINGS = Object.freeze({
  warnEnabled: true, // 是否开启会话体积警示
  agyDbMb: 50, // agy 会话 .db 体积警示阈值（MB）
  agyJsonlMb: 8, // agy transcript_full.jsonl 体积警示阈值（MB）
  jsonlMb: 16, // claude/codex/pi 原生 .jsonl 体积警示阈值（MB）
  zcodeRssMb: 2000, // zcode 进程 RSS 警示阈值（MB）
  warnCooldownMin: 60, // 同席位两条警示之间的最小间隔（分钟，防刷屏）
  prepareTimeoutMin: 3, // .pending-handoff.md 写作超时（分钟）
  maxPrepareRetries: 2, // preparing 超时后同壳复活重试上限（次）
  switchDeadlockMin: 5, // switching 阶段死锁判定时长（分钟）
});

// 数值键上下限：读取侧宽松消毒（隐式 Number 转换 fail-safe）与写入侧钳制共用；
// 写入路径在调用前已另行严格校验 typeof value === 'number' 且有限，不经此处的隐式转换分支。
const NUMERIC_LIMITS = Object.freeze({
  agyDbMb: { min: 1, max: 4096 },
  agyJsonlMb: { min: 1, max: 4096 },
  jsonlMb: { min: 1, max: 4096 },
  zcodeRssMb: { min: 128, max: 65536 },
  warnCooldownMin: { min: 1, max: 1440 },
  prepareTimeoutMin: { min: 1, max: 60 },
  maxPrepareRetries: { min: 0, max: 10 },
  switchDeadlockMin: { min: 1, max: 120 },
});

/** 配置文件绝对路径：CODINGHUB_ROTATE_SETTINGS_FILE 优先（单测隔离），默认 ~/.config/codinghub/rotate-settings.json。 */
export function getRotateSettingsPath() {
  const override = process.env.CODINGHUB_ROTATE_SETTINGS_FILE;
  if (override && String(override).trim()) return String(override);
  return join(homedir(), '.config', 'codinghub', 'rotate-settings.json');
}

function clampNumeric(key, value) {
  const lim = NUMERIC_LIMITS[key];
  const v = typeof value === 'number' ? value : Number(value);
  if (!Number.isFinite(v)) return null;
  return Math.min(lim.max, Math.max(lim.min, v));
}

/** 读取消毒：只认已知键；坏值/缺键静默回落默认（读路径 fail-safe，不抛错）。 */
function sanitizeSettings(raw) {
  const out = { ...DEFAULT_ROTATE_SETTINGS };
  if (!raw || typeof raw !== 'object' || Array.isArray(raw)) return out;
  for (const key of Object.keys(DEFAULT_ROTATE_SETTINGS)) {
    if (!(key in raw)) continue;
    if (key === 'warnEnabled') {
      if (typeof raw[key] === 'boolean') out[key] = raw[key];
      continue;
    }
    const v = clampNumeric(key, raw[key]);
    if (v !== null) out[key] = v;
  }
  return out;
}

/** 读取全局配置：文件缺失或损坏时返回默认值副本。 */
export function readRotateSettings() {
  const file = getRotateSettingsPath();
  if (!existsSync(file)) return { ...DEFAULT_ROTATE_SETTINGS };
  try {
    return sanitizeSettings(JSON.parse(readFileSync(file, 'utf8')));
  } catch {
    return { ...DEFAULT_ROTATE_SETTINGS };
  }
}

/** 同目录临时文件 + rename 原子落盘；finally 兜底清理，保证目录内不留 .tmp 残件。 */
function atomicWriteJson(file, obj) {
  mkdirSync(dirname(file), { recursive: true });
  const tmp = `${file}.tmp-${process.pid}-${Date.now()}-${Math.random().toString(16).slice(2)}`;
  try {
    writeFileSync(tmp, `${JSON.stringify(obj, null, 2)}\n`, 'utf8');
    renameSync(tmp, file);
  } finally {
    try {
      unlinkSync(tmp);
    } catch {
      /* rename 成功后 tmp 已不存在，忽略 */
    }
  }
}

/** 合并写入：patch 只认已知键（未知键拒绝）；warnEnabled 必须布尔；数值键必须是有限 number
 * （null/布尔/字符串/数组等隐式可转换值一律抛 TypeError 拒绝，配置文件字节保持不变），越界数值仍钳制到上下限。
 * 返回写入后的完整配置。 */
export function writeRotateSettings(patch) {
  if (!patch || typeof patch !== 'object' || Array.isArray(patch)) {
    throw new TypeError('writeRotateSettings(patch)：patch 必须是普通对象');
  }
  const unknown = Object.keys(patch).filter((k) => !(k in DEFAULT_ROTATE_SETTINGS));
  if (unknown.length) {
    throw new Error(
      `未知配置键：${unknown.join('、')}（允许键：${Object.keys(DEFAULT_ROTATE_SETTINGS).join('、')}）`
    );
  }
  const next = { ...readRotateSettings() };
  for (const [key, value] of Object.entries(patch)) {
    if (key === 'warnEnabled') {
      if (typeof value !== 'boolean') {
        throw new TypeError(`warnEnabled 必须是布尔值，收到：${typeof value}`);
      }
      next[key] = value;
      continue;
    }
    // 写入路径严格类型门：拒绝一切可被 Number() 隐式转换的非 number 值（S5 表单空字段不得悄悄变成下限阈值）
    if (typeof value !== 'number' || !Number.isFinite(value)) {
      throw new TypeError(`${key} 必须是有限数值，收到：${String(value)}`);
    }
    next[key] = clampNumeric(key, value);
  }
  atomicWriteJson(getRotateSettingsPath(), next);
  return next;
}

/** 恢复默认：原子写回全量默认值并返回。 */
export function resetRotateSettings() {
  const defaults = { ...DEFAULT_ROTATE_SETTINGS };
  atomicWriteJson(getRotateSettingsPath(), defaults);
  return defaults;
}
