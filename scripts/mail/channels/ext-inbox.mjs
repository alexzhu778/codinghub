// 邮局通道：ext-inbox（硬通道，只做投信，不接受 raw-command）。
//
// 适用 pi 与 omp：启动时 `-e <assets/ext-inbox.mjs>` 加载收件箱扩展；
// 扩展轮询席位私有目录的 spool.jsonl → `pi.sendUserMessage`（pi 忙时强制 followUp 保序）。
// 空闲自报用扩展的 agent_start / agent_end（写进 ext.state.json 与 ext.log），
// 绝不用 herdr `working`（omp 守望期间恒 working，不可用）。
//
// 启动禁 `-ne` / `--no-extensions`（pi 在 -ne 下提示符不渲染、扩展被静默禁用）：
// inject 明确不带这两个旗标，并导出 stripForbiddenFlags 供启动侧复用。
//
// 席位目录（inboxDir 为空时自动推导）：
//   1) params.inboxDir 显式指定；
//   2) ctx.projectRoot → <projectRoot>/work/runtime/mail-ext/<seatKey>；
//   3) $XDG_RUNTIME_DIR/codinghub-ext-inbox/<seatKey>；
//   4) <tmp>/codinghub-ext-inbox-<uid>/<seatKey>。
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

const ASSET_PATH = fileURLToPath(new URL('./assets/ext-inbox.mjs', import.meta.url));
const LAUNCH_PATHS = new Set(['panel', 'revive', 'rotate']);
const CONTROL_PARAM_KEYS = new Set(['support', 'assetPath', 'seatKey', 'projectRoot']);
const DELIVER_AS_VALUES = ['followUp', 'steer', 'nextTurn', 'aside'];
const FORBIDDEN_EXTENSION_FLAGS = ['-ne', '--no-extensions'];

export const meta = {
  name: 'ext-inbox',
  needs: [],
  params: {
    enabled: { type: 'boolean', default: true },
    ackTimeoutMs: { type: 'number', min: 100, max: 30000, default: 1000 },
    visibleTimeoutMs: { type: 'number', min: 500, max: 60000, default: 10000 },
    pollMs: { type: 'number', min: 20, max: 2000, default: 100 },
    deliverAsBusy: { type: 'string', enum: DELIVER_AS_VALUES, default: 'followUp' },
    inboxDir: { type: 'string', default: '' },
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
      if (Array.isArray(spec.enum) && !spec.enum.includes(value)) {
        errors.push(`${key}: expected one of ${spec.enum.map((item) => `"${item}"`).join(' / ')}`);
        continue;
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

/** 解析席位收件目录（显式 inboxDir 优先，其次 projectRoot / XDG_RUNTIME_DIR / tmp）。 */
export function resolveInboxDir({ projectRoot, explicitDir, seatKey } = {}) {
  if (typeof explicitDir === 'string' && explicitDir.trim().length > 0) {
    return resolvePath(explicitDir);
  }
  if (typeof projectRoot === 'string' && projectRoot.trim().length > 0) {
    return join(projectRoot, 'work', 'runtime', 'mail-ext', seatKey);
  }
  const xdg = process.env.XDG_RUNTIME_DIR;
  if (typeof xdg === 'string' && xdg.trim().length > 0) {
    return join(xdg, 'codinghub-ext-inbox', seatKey);
  }
  const uid = typeof process.getuid === 'function' ? process.getuid() : 'user';
  return join(tmpdir(), `codinghub-ext-inbox-${uid}`, seatKey);
}

/** 席位收件目录内全部固定文件名。 */
export function statePaths(dir) {
  return {
    dir,
    statePath: join(dir, 'ext.state.json'),
    logPath: join(dir, 'ext.log'),
    spoolPath: join(dir, 'spool.jsonl'),
    ackPath: join(dir, 'ack.jsonl'),
  };
}

/** 解析当前 ctx / member / params 对应的席位收件路径（供单测与启动侧复用）。 */
export function resolveState(ctx, member, params = {}) {
  const validated = validateParams(params);
  if (!validated.ok) throw new Error(`invalid_params:${validated.errors.join('; ')}`);
  const p = validated.params;
  const seatKey = safeSeatKey(p.seatKey ?? seatOf(member));
  const dir = resolveInboxDir({
    // 真实投递员 ctx 的项目根键名是 `root`；单测与启动侧仍用 `projectRoot`。params 显式值最优先。
    projectRoot: p.projectRoot ?? ctx?.projectRoot ?? ctx?.root,
    explicitDir: p.inboxDir,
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

function sleep(ms) {
  return new Promise((resolve) => {
    setTimeout(resolve, ms);
  });
}

/** 扩展进程是否真正加载（ext.state.json 存在且 pid 存活）。 */
async function assessLoaded(ctx, paths) {
  const state = readJsonFile(paths.statePath);
  const pid = Number.isInteger(state?.pid) && state.pid > 0 ? state.pid : null;
  if (!pid) return { loaded: false, pid: null, state: null };
  if (!(await isPidAlive(ctx, pid))) return { loaded: false, pid, state };
  return { loaded: true, pid, state };
}

function argvOf(member) {
  const raw = member?.fgArgv ?? member?.argv ?? null;
  if (Array.isArray(raw)) return raw.map((item) => String(item));
  if (typeof raw === 'string') return raw.split(/\s+/).filter((item) => item.length > 0);
  return [];
}

/** 启动参数是否禁用了扩展（且未显式 -e）。 */
function extensionsDisabledByArgv(member) {
  const argv = argvOf(member);
  if (argv.includes('-e')) return false;
  return argv.some((arg) => FORBIDDEN_EXTENSION_FLAGS.includes(arg) || arg.startsWith('--no-extensions='));
}

/** 从启动参数中剔除禁用扩展旗标（启动侧复用，防手滑）。 */
export function stripForbiddenFlags(argv = []) {
  if (!Array.isArray(argv)) return [];
  return argv.filter((arg) => {
    const text = String(arg);
    return !FORBIDDEN_EXTENSION_FLAGS.includes(text) && !text.startsWith('--no-extensions=');
  });
}

function findAck(paths, id) {
  for (const record of readJsonLines(paths.ackPath)) {
    if (record.id !== null && record.id !== undefined && String(record.id) === String(id)) return record;
  }
  for (const record of readJsonLines(paths.logPath)) {
    if (record.ev !== 'sent') continue;
    if (record.id === null || record.id === undefined) continue;
    if (String(record.id) === String(id)) return record;
  }
  return null;
}

function lastAgentEvent(logPath) {
  const records = readJsonLines(logPath);
  for (let i = records.length - 1; i >= 0; i -= 1) {
    const ev = records[i]?.ev ?? records[i]?.event;
    if (ev === 'agent_start' || ev === 'agent_end') return ev;
  }
  return null;
}

/**
 * probe：扩展资产就绪 + 扩展已真正加载进当前 pi / omp 进程（ext.state.json 的 pid 存活），
 * 并核查启动参数未用 -ne / --no-extensions（且未显式 -e）静默禁用扩展。
 */
export async function probe(ctx, member, params = {}) {
  const validated = validateParams(params);
  if (!validated.ok) return { ok: false, reason: 'invalid_params', errors: validated.errors };
  const p = validated.params;
  if (!p.enabled) return { ok: false, reason: 'disabled' };

  const assetPath = resolveAssetPath(p);
  if (!assetReady(assetPath)) return { ok: false, reason: 'ext_asset_missing', assetPath };

  if (extensionsDisabledByArgv(member)) {
    return { ok: false, reason: 'extensions_disabled_ne', assetPath };
  }

  const paths = resolveState(ctx, member, p);
  const assessment = await assessLoaded(ctx, paths);
  if (!assessment.loaded) {
    return {
      ok: false,
      reason: 'ext_not_loaded',
      pid: assessment.pid,
      inboxDir: paths.dir,
      assetPath,
    };
  }
  return {
    ok: true,
    pid: assessment.pid,
    loadedAt: assessment.state?.loadedAt ?? null,
    lastEvent: assessment.state?.lastEvent ?? null,
    inboxDir: paths.dir,
    assetPath,
  };
}

/**
 * deliver：把 `{ id, text, deliverAs }` 写入 spool.jsonl，等扩展消费后写回 ack.jsonl。
 * queued = 扩展已调用 sendUserMessage 成功；rejected = 确定没进去（含 sendUserMessage 抛错）；
 * unknown = 写出但判败时限内无回执。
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
    return { outcome: 'rejected', reason: 'inbox_unavailable', error: String(err?.message ?? err) };
  }
  const assessment = await assessLoaded(ctx, paths);
  if (!assessment.loaded) {
    return { outcome: 'rejected', reason: 'ext_not_loaded', inboxDir: paths.dir };
  }

  const id = payload.letterId != null && String(payload.letterId).trim().length > 0
    ? String(payload.letterId).trim()
    : randomUUID();
  const entry = { id, text: payload.text, deliverAs: p.deliverAsBusy || 'followUp' };
  try {
    ensurePrivateDir(paths.dir);
    appendFileSync(paths.spoolPath, `${JSON.stringify(entry)}\n`, { mode: 0o600 });
    try {
      chmodSync(paths.spoolPath, 0o600);
    } catch {
      /* 非 POSIX 环境忽略 */
    }
  } catch (err) {
    return { outcome: 'rejected', reason: 'spool_unavailable', error: String(err?.message ?? err) };
  }

  const startedAt = Date.now();
  const deadline = startedAt + p.ackTimeoutMs;
  for (;;) {
    const ack = findAck(paths, id);
    if (ack) {
      if (ack.ok === false) {
        return {
          outcome: 'rejected',
          reason: ack.err || 'send_user_message_failed',
          receipt: { id, mode: ack.mode ?? null, busy: ack.busy ?? null },
        };
      }
      return {
        outcome: 'queued',
        receipt: {
          id,
          ackMs: Date.now() - startedAt,
          mode: ack.mode ?? null,
          busy: ack.busy ?? null,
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
    spoolPath: paths.spoolPath,
  };
}

/**
 * idle：扩展存活时用 ext.state.json 的 busy（agent_start / agent_end 自报）；
 * 状态文件缺 busy 时回退 ext.log 末条 agent 事件。扩展未加载返回 not_loaded。
 */
export async function idle(ctx, member, params = {}) {
  const validated = validateParams(params);
  if (!validated.ok) {
    return { idle: false, source: 'ext-inbox:invalid_params', errors: validated.errors };
  }
  const p = validated.params;
  let paths;
  try {
    paths = resolveState(ctx, member, p);
  } catch (err) {
    return { idle: false, source: 'ext-inbox:invalid_params', errors: [String(err?.message ?? err)] };
  }

  const assessment = await assessLoaded(ctx, paths);
  if (!assessment.loaded) return { idle: false, source: 'ext-inbox:not_loaded' };

  if (assessment.state?.busy === false) return { idle: true, source: 'ext-inbox:agent_end' };
  if (assessment.state?.busy === true) return { idle: false, source: 'ext-inbox:agent_start' };

  const lastEvent = lastAgentEvent(paths.logPath);
  if (lastEvent === 'agent_end') return { idle: true, source: 'ext-inbox:agent_end' };
  if (lastEvent === 'agent_start') return { idle: false, source: 'ext-inbox:agent_start' };
  return { idle: false, source: 'ext-inbox:unknown_state' };
}

function assertLaunchPath(launchPath) {
  if (!LAUNCH_PATHS.has(launchPath)) {
    throw new Error(`invalid_launch_path:${launchPath}`);
  }
}

/**
 * inject：三条启动路径（panel / revive / rotate）加 `-e <ext-inbox 资产>` 与环境变量。
 * 明确不带 -ne / --no-extensions（pi 下会静默禁用扩展且提示符不渲染）。
 * params 额外支持 inboxDir / assetPath / seatKey / projectRoot（运行时控制项）。
 */
export function inject(engine, launchPath, params = {}) {
  assertLaunchPath(launchPath);
  const validated = validateParams(params);
  if (!validated.ok) throw new Error(`invalid_params:${validated.errors.join('; ')}`);
  const p = validated.params;

  const engineSeat = typeof engine === 'string' ? engine : engine?.seat ?? engine?.name ?? null;
  const seatKey = safeSeatKey(p.seatKey ?? engineSeat);
  const dir = resolveInboxDir({
    projectRoot: p.projectRoot,
    explicitDir: p.inboxDir,
    seatKey,
  });
  ensurePrivateDir(dir);
  const assetPath = resolveAssetPath(p);
  const argv = stripForbiddenFlags(['-e', assetPath]);

  return {
    argv,
    env: {
      CODINGHUB_EXT_INBOX_DIR: dir,
      CODINGHUB_EXT_DELIVER_AS_BUSY: p.deliverAsBusy || 'followUp',
    },
    files: [],
  };
}
