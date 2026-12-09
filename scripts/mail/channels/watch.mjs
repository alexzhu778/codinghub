// 邮局通道：watch（硬通道，只做投信唤醒，不接受 raw-command）。
//
// 适用 agy 后台等信与 omp 原生 notify 守望：席位侧挂一次性守望脚本
// `assets/watch-once.mjs`（agy 用 run_command 后台跑；omp 用 bash{notify:"^NEWMAIL", timeout:0} 跑）。
// 投递方把一行 `NEWMAIL <id> <text>` 追加进席位私有目录的 signal.log；
// 守望脚本读到新行即写回执、打印该行并 exit 0，从而触发后台唤醒。
// 「读信即续挂」由 mail.mjs read 输出末尾调用 buildRearmInstruction() 生成（零耦合），
// 重复挂载幂等（watch-once 启动时若发现 watch.pid 仍存活会直接退出 0，绝不堆积作业）。
//
// 空闲判据绝不用 herdr `working`（omp / agy 守望期间 herdr 恒 working），
// 只用席位自报：idle.json / ext.log 的 agent_start|agent_end / watch.state.json。
//
// 席位目录（watchDir 为空时自动推导，保证启动侧与投递侧看到同一个目录）：
//   1) params.watchDir 显式指定；
//   2) ctx.projectRoot → <projectRoot>/work/runtime/mail-watch/<seatKey>；
//   3) $XDG_RUNTIME_DIR/codinghub-watch/<seatKey>；
//   4) <tmp>/codinghub-watch-<uid>/<seatKey>。
// 目录 0700，文件 0600。

import {
  accessSync,
  appendFileSync,
  chmodSync,
  constants as fsConstants,
  mkdirSync,
  readFileSync,
  statSync,
} from 'node:fs';
import { randomUUID } from 'node:crypto';
import { join, resolve as resolvePath } from 'node:path';
import { tmpdir } from 'node:os';
import { fileURLToPath } from 'node:url';

const ASSET_PATH = fileURLToPath(new URL('./assets/watch-once.mjs', import.meta.url));
const LAUNCH_PATHS = new Set(['panel', 'revive', 'rotate']);
const CONTROL_PARAM_KEYS = new Set(['support', 'assetPath', 'seatKey', 'projectRoot']);

export const meta = {
  name: 'watch',
  needs: [],
  params: {
    enabled: { type: 'boolean', default: true },
    ackTimeoutMs: { type: 'number', min: 200, max: 60000, default: 5000 },
    visibleTimeoutMs: { type: 'number', min: 500, max: 60000, default: 10000 },
    pollMs: { type: 'number', min: 20, max: 2000, default: 100 },
    heartbeatStaleMs: { type: 'number', min: 1000, max: 600000, default: 30000 },
    notifyPattern: { type: 'string', default: '^NEWMAIL' },
    watchDir: { type: 'string', default: '' },
  },
};

function validateControlParam(key, value, errors) {
  if (key === 'support') {
    if (value !== 'yes' && value !== 'no') {
      errors.push('support: expected "yes" or "no"');
      return false;
    }
    return true;
  }
  if (typeof value !== 'string') {
    errors.push(`${key}: expected string`);
    return false;
  }
  return true;
}

/**
 * 严格校验通道参数：类型错 / 越界 / 枚举错 / 未知键一律报错，绝不静默回落默认值。
 * 返回 { ok: true, params: 归一化参数 } 或 { ok: false, errors: [...] }。
 */
export function validateParams(params = {}) {
  if (params === null || typeof params !== 'object' || Array.isArray(params)) {
    return { ok: false, errors: ['params: expected object'] };
  }
  const errors = [];
  const normalized = {};
  for (const [key, spec] of Object.entries(meta.params)) normalized[key] = spec.default;

  for (const [key, value] of Object.entries(params)) {
    const spec = meta.params[key];
    if (!spec) {
      if (CONTROL_PARAM_KEYS.has(key)) {
        if (validateControlParam(key, value, errors)) normalized[key] = value;
        continue;
      }
      errors.push(`${key}: unknown parameter`);
      continue;
    }
    if (spec.type === 'boolean') {
      if (typeof value !== 'boolean') {
        errors.push(`${key}: expected boolean`);
        continue;
      }
    } else if (spec.type === 'number') {
      if (typeof value !== 'number' || !Number.isFinite(value)) {
        errors.push(`${key}: expected number`);
        continue;
      }
      if (spec.min !== undefined && value < spec.min) errors.push(`${key}: below minimum ${spec.min}`);
      if (spec.max !== undefined && value > spec.max) errors.push(`${key}: above maximum ${spec.max}`);
      if (errors.some((entry) => entry.startsWith(`${key}:`))) continue;
    } else if (spec.type === 'string') {
      if (typeof value !== 'string') {
        errors.push(`${key}: expected string`);
        continue;
      }
      if (key === 'notifyPattern') {
        try {
          new RegExp(value);
        } catch {
          errors.push('notifyPattern: invalid regular expression');
          continue;
        }
      }
    } else {
      errors.push(`${key}: unsupported type ${spec.type}`);
      continue;
    }
    normalized[key] = value;
  }
  return errors.length > 0 ? { ok: false, errors } : { ok: true, params: normalized };
}

function seatOf(member) {
  if (typeof member === 'string') return member;
  return member?.seat ?? member?.name ?? member?.role ?? member?.terminal ?? member?.hcTerm ?? null;
}

function safeSeatKey(value) {
  const cleaned = String(value ?? '')
    .trim()
    .replace(/[^A-Za-z0-9._-]+/g, '_')
    .replace(/^\.+/, '_')
    .replace(/\.{2,}/g, '_');
  return cleaned.length > 0 ? cleaned : 'default';
}

/** 解析席位守望目录（显式 watchDir 优先，其次 projectRoot / XDG_RUNTIME_DIR / tmp）。 */
export function resolveWatchDir({ projectRoot, explicitDir, seatKey } = {}) {
  if (typeof explicitDir === 'string' && explicitDir.trim().length > 0) {
    return resolvePath(explicitDir);
  }
  if (typeof projectRoot === 'string' && projectRoot.trim().length > 0) {
    return join(projectRoot, 'work', 'runtime', 'mail-watch', seatKey);
  }
  const xdg = process.env.XDG_RUNTIME_DIR;
  if (typeof xdg === 'string' && xdg.trim().length > 0) {
    return join(xdg, 'codinghub-watch', seatKey);
  }
  const uid = typeof process.getuid === 'function' ? process.getuid() : 'user';
  return join(tmpdir(), `codinghub-watch-${uid}`, seatKey);
}

/** 席位守望目录内全部固定文件名。 */
export function statePaths(dir) {
  return {
    dir,
    pidPath: join(dir, 'watch.pid'),
    statePath: join(dir, 'watch.state.json'),
    signalPath: join(dir, 'signal.log'),
    ackPath: join(dir, 'watch.ack.jsonl'),
    idlePath: join(dir, 'idle.json'),
    extLogPath: join(dir, 'ext.log'),
  };
}

/** 解析当前 ctx / member / params 对应的席位守望路径（供单测与 mail.mjs 续挂提示复用）。 */
export function resolveState(ctx, member, params = {}) {
  const validated = validateParams(params);
  if (!validated.ok) throw new Error(`invalid_params:${validated.errors.join('; ')}`);
  const p = validated.params;
  const seatKey = safeSeatKey(p.seatKey ?? seatOf(member));
  const dir = resolveWatchDir({
    // 真实投递员 ctx 的项目根键名是 `root`；单测与启动侧仍用 `projectRoot`。params 显式值最优先。
    projectRoot: p.projectRoot ?? ctx?.projectRoot ?? ctx?.root,
    explicitDir: p.watchDir,
    seatKey,
  });
  return { seatKey, ...statePaths(dir) };
}

function ensurePrivateDir(dir) {
  let existed = true;
  try {
    statSync(dir);
  } catch {
    existed = false;
  }
  mkdirSync(dir, { recursive: true, mode: 0o700 });
  if (!existed) {
    try {
      chmodSync(dir, 0o700);
    } catch {
      /* 非 POSIX 环境忽略 */
    }
  }
}

function resolveAssetPath(params) {
  if (typeof params?.assetPath === 'string' && params.assetPath.trim().length > 0) {
    return resolvePath(params.assetPath);
  }
  return ASSET_PATH;
}

function assetReady(assetPath) {
  try {
    accessSync(assetPath, fsConstants.R_OK);
    return true;
  } catch {
    return false;
  }
}

function readJsonFile(file) {
  let text;
  try {
    text = readFileSync(file, 'utf8');
  } catch {
    return null;
  }
  try {
    const value = JSON.parse(text);
    return value && typeof value === 'object' && !Array.isArray(value) ? value : null;
  } catch {
    return null;
  }
}

function readJsonLines(file) {
  let text;
  try {
    text = readFileSync(file, 'utf8');
  } catch {
    return [];
  }
  const records = [];
  for (const line of text.split('\n')) {
    if (line.trim().length === 0) continue;
    try {
      const value = JSON.parse(line);
      if (value && typeof value === 'object' && !Array.isArray(value)) records.push(value);
    } catch {
      /* 忽略坏行 */
    }
  }
  return records;
}

function readPidFile(file) {
  try {
    const pid = Number.parseInt(readFileSync(file, 'utf8').trim(), 10);
    return Number.isInteger(pid) && pid > 0 ? pid : null;
  } catch {
    return null;
  }
}

function defaultPidAlive(pid) {
  if (!Number.isInteger(pid) || pid <= 0) return false;
  try {
    process.kill(pid, 0);
    return true;
  } catch (err) {
    return err?.code === 'EPERM';
  }
}

/** ctx.isPidAlive 可注入（测试用）；默认 process.kill(pid, 0)。 */
async function isPidAlive(ctx, pid) {
  if (!Number.isInteger(pid) || pid <= 0) return false;
  if (typeof ctx?.isPidAlive === 'function') {
    try {
      return Boolean(await ctx.isPidAlive(pid));
    } catch {
      return false;
    }
  }
  return defaultPidAlive(pid);
}

function toEpochMs(value) {
  if (typeof value === 'number' && Number.isFinite(value)) return value;
  if (typeof value === 'string') {
    const parsed = Date.parse(value);
    return Number.isFinite(parsed) ? parsed : null;
  }
  return null;
}

/** 判定守望是否真正挂上：state + pid 存活 + 心跳未过期。 */
async function assessArmed(ctx, paths, p) {
  const state = readJsonFile(paths.statePath);
  const pidFromState = Number.isInteger(state?.pid) && state.pid > 0 ? state.pid : null;
  const pid = pidFromState ?? readPidFile(paths.pidPath);
  if (!pid) return { armed: false, reason: 'watch_not_armed', pid: null, state, heartbeatAgeMs: null };
  if (!(await isPidAlive(ctx, pid))) {
    return { armed: false, reason: 'watch_not_armed', pid, state, heartbeatAgeMs: null };
  }
  if (!state) {
    // pid 活着但状态文件缺失：无法确认心跳与 cursor，按未布防处理（watch-once 先写 state 再写 pid）。
    return { armed: false, reason: 'watch_not_armed', pid, state: null, heartbeatAgeMs: null };
  }
  const heartbeatMs = toEpochMs(state.heartbeatAt ?? state.heartbeat ?? state.updatedAt);
  if (heartbeatMs === null) {
    return { armed: false, reason: 'watch_stale', pid, state, heartbeatAgeMs: null };
  }
  const heartbeatAgeMs = Date.now() - heartbeatMs;
  if (heartbeatAgeMs > p.heartbeatStaleMs) {
    return { armed: false, reason: 'watch_stale', pid, state, heartbeatAgeMs };
  }
  return { armed: true, pid, state, heartbeatAgeMs, armedAt: state.armedAt ?? null };
}

function sleep(ms) {
  return new Promise((resolve) => {
    setTimeout(resolve, ms);
  });
}

function singleLine(text) {
  return String(text)
    .replace(/[\r\n]+/g, ' ')
    .trim();
}

function safeId(value) {
  if (value === null || value === undefined) return null;
  const text = String(value).trim().replace(/\s+/g, '_');
  return text.length > 0 ? text : null;
}

function findFiredAck(ackPath, id) {
  for (const record of readJsonLines(ackPath)) {
    if (record.event !== 'fired') continue;
    if (record.id !== null && record.id !== undefined && String(record.id) === String(id)) return record;
  }
  return null;
}

/** 辅助判据：同目录 ext.log 里若已有本信 id 的扩展转发记录，也可视为已入队。 */
function findExtForwardAck(extLogPath, id) {
  for (const record of readJsonLines(extLogPath)) {
    if (record.ev !== 'sent') continue;
    if (record.id === null || record.id === undefined) continue;
    if (String(record.id) !== String(id)) continue;
    if (record.ok === false) return null;
    return record;
  }
  return null;
}

function lastAgentEvent(extLogPath) {
  const records = readJsonLines(extLogPath);
  for (let i = records.length - 1; i >= 0; i -= 1) {
    const ev = records[i]?.ev ?? records[i]?.event;
    if (ev === 'agent_start' || ev === 'agent_end') return ev;
  }
  return null;
}

/**
 * probe：守望脚本资产就绪 + 席位守望进程存活且心跳未过期。
 * 未挂 / 进程已死返回 watch_not_armed；存活但心跳过期返回 watch_stale。
 */
export async function probe(ctx, member, params = {}) {
  const validated = validateParams(params);
  if (!validated.ok) return { ok: false, reason: 'invalid_params', errors: validated.errors };
  const p = validated.params;
  if (!p.enabled) return { ok: false, reason: 'disabled' };

  const assetPath = resolveAssetPath(p);
  if (!assetReady(assetPath)) return { ok: false, reason: 'watch_asset_missing', assetPath };

  const paths = resolveState(ctx, member, p);
  const assessment = await assessArmed(ctx, paths, p);
  if (!assessment.armed) {
    return {
      ok: false,
      reason: assessment.reason,
      pid: assessment.pid,
      heartbeatAgeMs: assessment.heartbeatAgeMs,
      watchDir: paths.dir,
      assetPath,
    };
  }
  return {
    ok: true,
    pid: assessment.pid,
    armedAt: assessment.armedAt,
    heartbeatAgeMs: assessment.heartbeatAgeMs,
    watchDir: paths.dir,
    assetPath,
  };
}

/**
 * deliver：把 `NEWMAIL <id> <text>` 追加进 signal.log，并在 ackTimeoutMs 内等守望进程写回
 * `{ event: 'fired', id }` 回执。
 * queued = 守望真触发；rejected = 确定没进去；unknown = 写出但判败时限内无回执。
 */
export async function deliver(ctx, member, payload, params = {}) {
  if (payload?.kind === 'raw-command') {
    return { outcome: 'rejected', reason: 'raw_command_unsupported' };
  }
  if (payload?.kind !== undefined && payload?.kind !== 'mail-notify') {
    return { outcome: 'rejected', reason: `unsupported_payload_kind:${payload.kind}` };
  }
  const validated = validateParams(params);
  if (!validated.ok) return { outcome: 'rejected', reason: 'invalid_params', errors: validated.errors };
  const p = validated.params;
  if (!p.enabled) return { outcome: 'rejected', reason: 'disabled' };
  if (typeof payload?.text !== 'string' || payload.text.length === 0) {
    return { outcome: 'rejected', reason: 'empty_text' };
  }

  let paths;
  try {
    paths = resolveState(ctx, member, p);
  } catch (err) {
    return { outcome: 'rejected', reason: 'watch_dir_unavailable', error: String(err?.message ?? err) };
  }
  const assessment = await assessArmed(ctx, paths, p);
  if (!assessment.armed) {
    return {
      outcome: 'rejected',
      reason: assessment.reason,
      watchDir: paths.dir,
    };
  }

  const id = safeId(payload.letterId) ?? randomUUID();
  const line = `NEWMAIL ${id} ${singleLine(payload.text)}`;
  try {
    ensurePrivateDir(paths.dir);
    appendFileSync(paths.signalPath, `${line}\n`, { mode: 0o600 });
    try {
      chmodSync(paths.signalPath, 0o600);
    } catch {
      /* 非 POSIX 环境忽略 */
    }
  } catch (err) {
    return { outcome: 'rejected', reason: 'signal_write_failed', error: String(err?.message ?? err) };
  }

  const startedAt = Date.now();
  const deadline = startedAt + p.ackTimeoutMs;
  for (;;) {
    const fired = findFiredAck(paths.ackPath, id);
    if (fired) {
      return {
        outcome: 'queued',
        receipt: {
          id,
          ackMs: Date.now() - startedAt,
          pid: Number.isInteger(fired.pid) ? fired.pid : assessment.pid,
        },
      };
    }
    const forwarded = findExtForwardAck(paths.extLogPath, id);
    if (forwarded) {
      return {
        outcome: 'queued',
        receipt: {
          id,
          ackMs: Date.now() - startedAt,
          pid: Number.isInteger(forwarded.pid) ? forwarded.pid : assessment.pid,
        },
      };
    }
    const remaining = deadline - Date.now();
    if (remaining <= 0) break;
    await sleep(Math.min(p.pollMs, remaining));
  }
  return {
    outcome: 'unknown',
    reason: 'ack_timeout',
    receipt: { id },
    signalPath: paths.signalPath,
  };
}

/**
 * idle：只看席位自报，绝不看 herdr `working`。
 * 优先级：<dir>/idle.json → <dir>/ext.log 末条 agent_start|agent_end → watch.state.json（armed=可收信）。
 * 无任何自报数据返回 { idle: false, source: 'watch:no_self_report' }。
 */
export async function idle(ctx, member, params = {}) {
  const validated = validateParams(params);
  if (!validated.ok) {
    return { idle: false, source: 'watch:invalid_params', errors: validated.errors };
  }
  const p = validated.params;
  let paths;
  try {
    paths = resolveState(ctx, member, p);
  } catch (err) {
    return { idle: false, source: 'watch:invalid_params', errors: [String(err?.message ?? err)] };
  }

  const selfReport = readJsonFile(paths.idlePath);
  if (selfReport) {
    if (typeof selfReport.idle === 'boolean') {
      return { idle: selfReport.idle, source: 'watch:idle.json' };
    }
    if (typeof selfReport.busy === 'boolean') {
      return { idle: !selfReport.busy, source: 'watch:idle.json' };
    }
    if (selfReport.lastEvent === 'agent_end') return { idle: true, source: 'watch:idle.json' };
    if (selfReport.lastEvent === 'agent_start') return { idle: false, source: 'watch:idle.json' };
  }

  const lastEvent = lastAgentEvent(paths.extLogPath);
  if (lastEvent === 'agent_end') return { idle: true, source: 'watch:ext.log' };
  if (lastEvent === 'agent_start') return { idle: false, source: 'watch:ext.log' };

  const assessment = await assessArmed(ctx, paths, p);
  if (assessment.armed) return { idle: true, source: 'watch:state:armed' };
  if (assessment.pid !== null && assessment.reason === 'watch_stale') {
    return { idle: false, source: 'watch:state:stale' };
  }
  return { idle: false, source: 'watch:no_self_report' };
}

function assertLaunchPath(launchPath) {
  if (!LAUNCH_PATHS.has(launchPath)) {
    throw new Error(`invalid_launch_path:${launchPath}`);
  }
}

function engineNameOf(engine) {
  if (typeof engine === 'string') return engine.toLowerCase();
  const raw = engine?.engine ?? engine?.name ?? engine?.id ?? '';
  return String(raw).toLowerCase();
}

function shellQuote(value) {
  // JSON 字符串形式的双引号在常见 shell 中可安全作为单参数（路径含空格亦可）。
  return JSON.stringify(String(value));
}

/**
 * inject：三条启动路径（panel / revive / rotate）注入同一个 watchDir 与守望脚本路径，
 * 保证席位侧（watch-once）与 mail.mjs read 的续挂指令指向同一处。
 * params 额外支持 watchDir / assetPath / seatKey / projectRoot（运行时控制项）。
 */
export function inject(engine, launchPath, params = {}) {
  assertLaunchPath(launchPath);
  const validated = validateParams(params);
  if (!validated.ok) throw new Error(`invalid_params:${validated.errors.join('; ')}`);
  const p = validated.params;

  const engineSeat = typeof engine === 'string' ? engine : engine?.seat ?? engine?.name ?? null;
  const seatKey = safeSeatKey(p.seatKey ?? engineSeat);
  const dir = resolveWatchDir({
    projectRoot: p.projectRoot,
    explicitDir: p.watchDir,
    seatKey,
  });
  ensurePrivateDir(dir);
  const assetPath = resolveAssetPath(p);

  return {
    argv: [],
    env: {
      CODINGHUB_WATCH_DIR: dir,
      CODINGHUB_WATCH_SCRIPT: assetPath,
      CODINGHUB_WATCH_NOTIFY_PATTERN: p.notifyPattern,
    },
    files: [],
  };
}

/**
 * 标准续挂提示（供 mail.mjs read 输出末尾挂载，零耦合）。
 * 分别输出适合 agy 后台命令（run_command 异步）与 omp `bash{notify:"^NEWMAIL", timeout:0}` 的幂等提示。
 */
export function buildRearmInstruction(engine, watchDir, params = {}) {
  const validated = validateParams(params);
  if (!validated.ok) throw new Error(`invalid_params:${validated.errors.join('; ')}`);
  const p = validated.params;
  const dir =
    typeof watchDir === 'string' && watchDir.trim().length > 0
      ? resolvePath(watchDir)
      : typeof p.watchDir === 'string' && p.watchDir.trim().length > 0
        ? resolvePath(p.watchDir)
        : '';
  if (dir.length === 0) throw new Error('missing_watch_dir');

  const script = resolveAssetPath(p);
  const command = `CODINGHUB_WATCH_DIR=${shellQuote(dir)} node ${shellQuote(script)}`;
  const name = engineNameOf(engine);
  const lines = [];

  if (name.includes('omp')) {
    lines.push('[读信即续挂] 立刻用 bash 工具后台挂起一次性守望（幂等：已在运行会自动退出，绝不堆积）：');
    lines.push(`命令：${command}`);
    lines.push(`参数：notify="${p.notifyPattern}"，timeout: 0（后台运行，不要等待结束）。`);
  } else if (name.includes('agy')) {
    lines.push('[读信即续挂] 立刻用后台运行工具（run_command，必须设 IsDaemon=true、WaitMsBeforeAsync=500，异步不等待）挂起一次性守望（幂等：已在运行会自动退出）：');
    lines.push(`命令：${command}`);
    lines.push('守望输出首行以 NEWMAIL 开头即唤醒；务必传 IsDaemon=true（否则 agy 不会发 OSC 7501 done，导致 herdr/Ovis 长期误判 working）；收到唤醒后立刻读信，并按本次提示再次续挂。');
  } else {
    lines.push('[读信即续挂] 若等信守望未在运行，请立刻后台挂起一次性守望（幂等：已在运行会自动退出）：');
    lines.push(`命令：${command}`);
    lines.push(`守望输出匹配 /${p.notifyPattern}/ 即唤醒。`);
  }
  return lines.join('\n');
}
