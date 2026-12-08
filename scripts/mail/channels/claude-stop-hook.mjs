// 邮局通道：claude-stop-hook（硬通道，只做续投，不接受 raw-command）。
// 首封必须由第一道通道触发出一个回合；本通道在回合结束时经 Stop 钩子把信筒里的信
// 以 {"decision":"block","reason":...} 续投进 claude。空闲态无法自发起回合。

import {
  accessSync,
  appendFileSync,
  chmodSync,
  constants as fsConstants,
  existsSync,
  mkdirSync,
  readFileSync,
  renameSync,
  statSync,
  unlinkSync,
  writeFileSync,
} from 'node:fs';
import { randomBytes, randomUUID } from 'node:crypto';
import { dirname, join, resolve as resolvePath } from 'node:path';
import { tmpdir } from 'node:os';
import { fileURLToPath } from 'node:url';

const ASSET_PATH = fileURLToPath(new URL('./assets/claude-stop-hook.mjs', import.meta.url));
const LAUNCH_PATHS = new Set(['panel', 'revive', 'rotate']);
const CONTROL_PARAM_KEYS = new Set(['support', 'assetPath', 'seatKey', 'projectRoot']);

export const meta = {
  name: 'claude-stop-hook',
  needs: [],
  params: {
    enabled: { type: 'boolean', default: true },
    ackTimeoutMs: { type: 'number', min: 100, max: 30000, default: 1000 },
    visibleTimeoutMs: { type: 'number', min: 500, max: 60000, default: 5000 },
    maxChain: { type: 'number', min: 1, max: 32, default: 8 },
    pollMs: { type: 'number', min: 20, max: 1000, default: 50 },
    spoolDir: { type: 'string', default: '' },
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
 * 严格校验通道参数：类型错 / 越界 / 未知键一律报错，绝不静默回落默认值。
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

function resolveSpoolDir({ projectRoot, explicitDir, seatKey }) {
  if (typeof explicitDir === 'string' && explicitDir.trim().length > 0) {
    return resolvePath(explicitDir);
  }
  if (typeof projectRoot === 'string' && projectRoot.trim().length > 0) {
    return join(projectRoot, 'work', 'runtime', 'mail-spool', seatKey);
  }
  const xdg = process.env.XDG_RUNTIME_DIR;
  if (typeof xdg === 'string' && xdg.trim().length > 0) {
    return join(xdg, 'codinghub-claude-hook', seatKey);
  }
  const uid = typeof process.getuid === 'function' ? process.getuid() : 'user';
  return join(tmpdir(), `codinghub-claude-hook-${uid}`, seatKey);
}

/** 席位信筒三件套的固定文件名。 */
export function statePaths(dir) {
  return {
    dir,
    spoolPath: join(dir, 'hook-spool.jsonl'),
    logPath: join(dir, 'hook.log'),
    counterPath: join(dir, 'hook-chain-count'),
  };
}

/** 解析当前 ctx / member / params 对应的席位信筒路径（供单测与 claude-socket 防双投使用）。 */
export function resolveState(ctx, member, params = {}) {
  const validated = validateParams(params);
  if (!validated.ok) throw new Error(`invalid_params:${validated.errors.join('; ')}`);
  const p = validated.params;
  const seatKey = safeSeatKey(p.seatKey ?? seatOf(member));
  const dir = resolveSpoolDir({
    // 真实投递员 ctx 的项目根键名是 `root`；单测与启动侧仍用 `projectRoot`。params 显式值最优先。
    projectRoot: p.projectRoot ?? ctx?.projectRoot ?? ctx?.root,
    explicitDir: p.spoolDir,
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

function writePrivateFileAtomic(file, content) {
  const tmp = `${file}.tmp-${process.pid}-${randomBytes(4).toString('hex')}`;
  writeFileSyncPrivate(tmp, content);
  try {
    renameSync(tmp, file);
  } catch (err) {
    try {
      unlinkSync(tmp);
    } catch {
      /* 忽略清理失败 */
    }
    throw err;
  }
}

function writeFileSyncPrivate(file, content) {
  writeFileSync(file, content, { mode: 0o600 });
  try {
    chmodSync(file, 0o600);
  } catch {
    /* 非 POSIX 环境忽略 */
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

/** 统一异步 hc 入口：优先注入的 ctx.hcAsync，其次同步 ctx.hc（包成 Promise）；都没有返回 null。 */
function hcRunnerOf(ctx) {
  if (typeof ctx?.hcAsync === 'function') {
    return (args, timeoutMs) => Promise.resolve(ctx.hcAsync(args, timeoutMs));
  }
  if (typeof ctx?.hc === 'function') {
    return (args, timeoutMs) => Promise.resolve(ctx.hc(args, timeoutMs));
  }
  return null;
}

function termOf(member) {
  const value = member?.hcTerm ?? member?.terminal;
  return typeof value === 'string' && value.trim().length > 0 ? value.trim() : null;
}

/** `hc get <term> --json` 的状态归一（兼容字符串与 { app, state } 对象两种形状）。 */
function statusTextOf(raw) {
  if (typeof raw === 'string') return raw;
  if (raw && typeof raw === 'object') {
    for (const key of ['state', 'status', 'app']) {
      if (typeof raw[key] === 'string' && raw[key].trim().length > 0) return raw[key];
    }
  }
  return null;
}

const BUSY_STATUS_VALUES = ['working', 'busy', 'running', 'active', 'in_progress', 'in-progress'];
const IDLE_STATUS_VALUES = ['idle', 'done', 'ready', 'waiting', 'waiting_input'];

/** 真实运行时兜底：member 只带 hcTerm 时读 `hc get <term> --json` 的 status 判忙闲；查不到返回 undefined。 */
async function detectIdleViaHc(ctx, member) {
  const term = termOf(member);
  if (!term) return undefined;
  const runner = hcRunnerOf(ctx);
  if (!runner) return undefined;
  let out;
  try {
    const res = await runner(['get', term, '--json'], 15000);
    if (!res || res.error || res.ok === false) return undefined;
    if (typeof res.status === 'number' && res.status !== 0) return undefined;
    out = JSON.parse(String(res.out ?? ''));
  } catch {
    return undefined;
  }
  if (!out || out.error) return undefined;
  const status = statusTextOf(out.status);
  if (typeof status !== 'string') return undefined;
  const normalized = status.toLowerCase();
  if (BUSY_STATUS_VALUES.includes(normalized)) return false;
  return true;
}

/** 明确空闲 → true；明确忙 → false；无法判断 → undefined。 */
async function detectIdle(ctx, member) {
  if (typeof ctx?.isBusy === 'function') {
    try {
      const busy = await ctx.isBusy(member);
      if (typeof busy === 'boolean') return !busy;
      if (busy && typeof busy === 'object' && typeof busy.busy === 'boolean') return !busy.busy;
    } catch {
      /* 判不了就当未知 */
    }
  }
  if (typeof member?.busy === 'boolean') return !member.busy;
  const state = member?.hcState ?? member?.state ?? member?.status;
  if (typeof state === 'string') {
    const normalized = state.toLowerCase();
    if (BUSY_STATUS_VALUES.includes(normalized)) return false;
    if (IDLE_STATUS_VALUES.includes(normalized)) return true;
    return undefined;
  }
  // 字段均未显式提供时，真实运行时用 hc 状态兜底（查不到仍按未知语义）。
  return detectIdleViaHc(ctx, member);
}

function sleep(ms) {
  return new Promise((resolve) => {
    setTimeout(resolve, ms);
  });
}

function findBlockAck(logPath, id) {
  let text;
  try {
    text = readFileSync(logPath, 'utf8');
  } catch {
    return null;
  }
  for (const line of text.split('\n')) {
    if (line.trim().length === 0) continue;
    try {
      const record = JSON.parse(line);
      if (record?.action === 'block' && record.id !== null && record.id !== undefined && String(record.id) === String(id)) {
        return record;
      }
    } catch {
      /* 忽略坏行 */
    }
  }
  return null;
}

/**
 * probe：钩子资产就绪 + 参数合法 + 席位不处于「明确空闲」。
 * Stop 钩子只能续投：明确空闲时返回 hook_requires_active_turn（除非 ctx.allowIdleProbe 开启）。
 */
export async function probe(ctx, member, params = {}) {
  const validated = validateParams(params);
  if (!validated.ok) return { ok: false, reason: 'invalid_params', errors: validated.errors };
  const p = validated.params;
  if (!p.enabled) return { ok: false, reason: 'disabled' };

  const assetPath = resolveAssetPath(p);
  if (!assetReady(assetPath)) return { ok: false, reason: 'hook_asset_missing', assetPath };

  const idle = await detectIdle(ctx, member);
  if (idle === true && !ctx?.allowIdleProbe) {
    return { ok: false, reason: 'hook_requires_active_turn', assetPath };
  }
  return { ok: true, assetPath, busy: idle === false ? true : idle === true ? false : null };
}

/**
 * deliver：把信写入席位信筒，并在 ackTimeoutMs 内等钩子写回 block 回执。
 * 不写 raw-command；明确空闲时拒绝（钩子不能从空闲自发起回合）。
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

  const idle = await detectIdle(ctx, member);
  if (idle === true) return { outcome: 'rejected', reason: 'idle_cannot_trigger_stop_hook' };

  let paths;
  try {
    paths = resolveState(ctx, member, p);
    ensurePrivateDir(paths.dir);
  } catch (err) {
    return { outcome: 'rejected', reason: 'spool_unavailable', error: String(err?.message ?? err) };
  }

  const id = payload.letterId != null && String(payload.letterId).length > 0 ? String(payload.letterId) : randomUUID();
  const entry = { id, text: payload.text, enqueuedAt: Date.now() };
  try {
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
    const ack = findBlockAck(paths.logPath, id);
    if (ack) {
      return {
        outcome: 'queued',
        receipt: {
          id,
          chain: ack.chain ?? null,
          ackMs: Date.now() - startedAt,
          logPath: paths.logPath,
          spoolPath: paths.spoolPath,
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
    receipt: { id, spoolPath: paths.spoolPath, logPath: paths.logPath },
  };
}

/**
 * 按 letterId 从信筒移除尚未消费的副本（第一道拿到 queued 后立即调用，彻底防双投）。
 * 兼容纯文本行（只按 JSON 行的 id 匹配，不会误删正文恰好等于 id 的旧格式信）。
 */
export function removeSpoolEntry(ctx, member, letterId, params = {}) {
  const validated = validateParams(params);
  if (!validated.ok) return { removed: false, remaining: 0, errors: validated.errors };
  const p = validated.params;
  let paths;
  try {
    paths = resolveState(ctx, member, p);
  } catch (err) {
    return { removed: false, remaining: 0, error: String(err?.message ?? err) };
  }
  if (!existsSync(paths.spoolPath)) return { removed: false, remaining: 0, spoolPath: paths.spoolPath };

  let lines;
  try {
    lines = readFileSync(paths.spoolPath, 'utf8')
      .split('\n')
      .filter((line) => line.trim().length > 0);
  } catch (err) {
    return { removed: false, remaining: 0, spoolPath: paths.spoolPath, error: String(err?.message ?? err) };
  }

  let removed = false;
  const kept = [];
  for (const line of lines) {
    let id = null;
    try {
      const value = JSON.parse(line);
      if (value && typeof value === 'object' && !Array.isArray(value)) id = value.id ?? null;
    } catch {
      /* 纯文本行没有 id */
    }
    if (id !== null && String(id) === String(letterId)) {
      removed = true;
      continue;
    }
    kept.push(line);
  }

  if (removed) {
    try {
      ensurePrivateDir(dirname(paths.spoolPath));
      writePrivateFileAtomic(paths.spoolPath, kept.length > 0 ? `${kept.join('\n')}\n` : '');
    } catch (err) {
      return { removed: false, remaining: lines.length, spoolPath: paths.spoolPath, error: String(err?.message ?? err) };
    }
  }
  return { removed, remaining: kept.length, spoolPath: paths.spoolPath };
}

function assertLaunchPath(launchPath) {
  if (!LAUNCH_PATHS.has(launchPath)) {
    throw new Error(`invalid_launch_path:${launchPath}`);
  }
}

function shellCommandFor(assetPath) {
  // JSON 字符串形式在绝大多数 shell 下可直接作为单参数使用，路径含空格也安全。
  return `node ${JSON.stringify(assetPath)}`;
}

/**
 * inject：三条启动路径（panel / revive / rotate）注入 Stop 钩子与信筒环境变量。
 * params 额外支持 spoolDir / assetPath / seatKey / projectRoot（运行时控制项）。
 */
export function inject(engine, launchPath, params = {}) {
  assertLaunchPath(launchPath);
  const validated = validateParams(params);
  if (!validated.ok) throw new Error(`invalid_params:${validated.errors.join('; ')}`);
  const p = validated.params;

  const engineSeat = typeof engine === 'string' ? engine : engine?.seat ?? engine?.name ?? null;
  const seatKey = safeSeatKey(p.seatKey ?? engineSeat);
  const dir = resolveSpoolDir({
    projectRoot: p.projectRoot,
    explicitDir: p.spoolDir,
    seatKey,
  });
  ensurePrivateDir(dir);
  const paths = statePaths(dir);
  const assetPath = resolveAssetPath(p);

  const settings = {
    hooks: {
      Stop: [
        {
          hooks: [{ type: 'command', command: shellCommandFor(assetPath) }],
        },
      ],
    },
  };

  return {
    argv: ['--settings', JSON.stringify(settings)],
    env: {
      CODINGHUB_CLAUDE_HOOK_SPOOL: paths.spoolPath,
      CODINGHUB_CLAUDE_HOOK_LOG: paths.logPath,
      CODINGHUB_CLAUDE_HOOK_COUNTER: paths.counterPath,
      CODINGHUB_CLAUDE_HOOK_MAX_CHAIN: String(p.maxChain),
    },
    files: [],
  };
}
