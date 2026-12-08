// 邮局通道：opencode-plugin（硬通道，只做投信，不接受 raw-command）。
//
// 适用 opencode 2.4.x 项目插件（v2 写法 `.opencode/plugins/<name>/index.ts`）：
// 插件加载时写 `plugin.state.json`（pid 存活即「已加载」），轮询 spool.jsonl 的信件，
// **按行内 sessionId（或环境变量显式指定）** 调 `ctx.session.prompt({ sessionID, text })`，
// 行内可选 `model`（`{ providerID, modelID }` 对象或 `"provider/model"` 字符串）随行透传，
// 供测试会话钉死便宜模型；未传或形态非法时不写该字段（插件侧用会话默认模型）。
// 每次投递把 `{ t, ev: 'prompted', id, sessionId, admitted, err }` 追加到 ack.jsonl。
//
// 绝不取 `session.list` 首元素兜底串话（090 R7 的探针只用于验证 API，不用于定目标）。
//
// 席位目录（spoolDir 为空时自动推导）：
//   1) params.spoolDir 显式指定；
//   2) ctx.projectRoot → <projectRoot>/work/runtime/mail-opencode-plugin/<seatKey>；
//   3) $XDG_RUNTIME_DIR/codinghub-opencode-plugin/<seatKey>；
//   4) <tmp>/codinghub-opencode-plugin-<uid>/<seatKey>。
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
import { join, resolve as resolvePath } from 'node:path';
import { tmpdir } from 'node:os';
import { fileURLToPath } from 'node:url';

const ASSET_PATH = fileURLToPath(new URL('./assets/opencode-plugin-index.ts', import.meta.url));
const LAUNCH_PATHS = new Set(['panel', 'revive', 'rotate']);
const CONTROL_PARAM_KEYS = new Set(['support', 'seatKey', 'projectRoot', 'assetPath']);

export const meta = {
  name: 'opencode-plugin',
  needs: [],
  params: {
    enabled: { type: 'boolean', default: true },
    ackTimeoutMs: { type: 'number', min: 200, max: 30000, default: 2000 },
    visibleTimeoutMs: { type: 'number', min: 500, max: 60000, default: 5000 },
    pollMs: { type: 'number', min: 50, max: 5000, default: 300 },
    pluginName: { type: 'string', default: 'codinghub-mail' },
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

/** 插件目录名只允许单段安全字符（防路径穿越）。 */
export function safePluginName(value) {
  const cleaned = String(value ?? '')
    .trim()
    .replace(/[^A-Za-z0-9._-]+/g, '-')
    .replace(/^\.+/, '-')
    .replace(/\.{2,}/g, '-');
  return cleaned.length > 0 ? cleaned : 'codinghub-mail';
}

/**
 * 归一化可选 payload.model：只接受 `{ providerID, modelID }` 对象或 `"provider/model"` 字符串。
 * 未传 / 形态非法返回 null（spool 行不加 model 字段，插件侧回落到会话默认模型）。
 */
function normalizeModel(value) {
  if (value === null || value === undefined) return null;
  if (typeof value === 'string') {
    const text = value.trim();
    const slash = text.indexOf('/');
    if (slash <= 0 || slash >= text.length - 1) return null;
    const providerID = text.slice(0, slash).trim();
    const modelID = text.slice(slash + 1).trim();
    return providerID.length > 0 && modelID.length > 0 ? { providerID, modelID } : null;
  }
  if (typeof value === 'object' && !Array.isArray(value)) {
    const providerID = typeof value.providerID === 'string' ? value.providerID.trim() : '';
    const modelID = typeof value.modelID === 'string' ? value.modelID.trim() : '';
    return providerID.length > 0 && modelID.length > 0 ? { providerID, modelID } : null;
  }
  return null;
}

/** 解析信筒目录（显式 spoolDir 优先，其次 projectRoot / XDG_RUNTIME_DIR / tmp）。 */
export function resolvePluginDir({ projectRoot, explicitDir, seatKey } = {}) {
  if (typeof explicitDir === 'string' && explicitDir.trim().length > 0) {
    return resolvePath(explicitDir);
  }
  if (typeof projectRoot === 'string' && projectRoot.trim().length > 0) {
    return join(projectRoot, 'work', 'runtime', 'mail-opencode-plugin', seatKey);
  }
  const xdg = process.env.XDG_RUNTIME_DIR;
  if (typeof xdg === 'string' && xdg.trim().length > 0) {
    return join(xdg, 'codinghub-opencode-plugin', seatKey);
  }
  const uid = typeof process.getuid === 'function' ? process.getuid() : 'user';
  return join(tmpdir(), `codinghub-opencode-plugin-${uid}`, seatKey);
}

/** 席位信筒目录内固定文件名。 */
export function statePaths(dir) {
  return {
    dir,
    statePath: join(dir, 'plugin.state.json'),
    spoolPath: join(dir, 'spool.jsonl'),
    ackPath: join(dir, 'ack.jsonl'),
  };
}

/** 解析 ctx / member / params 对应的席位路径（供单测与启动侧复用）。 */
export function resolveState(ctx, member, params = {}) {
  const validated = validateParams(params);
  if (!validated.ok) throw new Error(`invalid_params:${validated.errors.join('; ')}`);
  const p = validated.params;
  const seatKey = safeSeatKey(p.seatKey ?? seatOf(member));
  const dir = resolvePluginDir({
    // 真实投递员 ctx 的项目根键名是 `root`；单测与启动侧仍用 `projectRoot`。params 显式值最优先。
    projectRoot: p.projectRoot ?? ctx?.projectRoot ?? ctx?.root,
    explicitDir: p.spoolDir,
    seatKey,
  });
  return { seatKey, pluginName: safePluginName(p.pluginName), ...statePaths(dir) };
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

async function assessLoaded(ctx, paths) {
  const state = readJsonFile(paths.statePath);
  const pid = Number.isInteger(state?.pid) && state.pid > 0 ? state.pid : null;
  if (!pid) return { loaded: false, pid: null, state: null };
  if (!(await isPidAlive(ctx, pid))) return { loaded: false, pid, state };
  return { loaded: true, pid, state };
}

/** 目标会话工作目录（部署 `.opencode/plugins/<name>/index.ts` 的根）。 */
function workdirOf(ctx, member) {
  const candidates = [member?.directory, member?.workdir, member?.cwd, ctx?.projectRoot, ctx?.root];
  for (const value of candidates) {
    if (typeof value === 'string' && value.trim().length > 0) return resolvePath(value);
  }
  return null;
}

function deployedPathFor(workdir, pluginName) {
  if (!workdir) return null;
  return join(workdir, '.opencode', 'plugins', safePluginName(pluginName), 'index.ts');
}

function sessionIdOf(member) {
  const candidates = [member?.nativeId, member?.sessionId];
  for (const value of candidates) {
    if (typeof value === 'string' && value.trim().length > 0) return value.trim();
    if (typeof value === 'number' && Number.isFinite(value)) return String(value);
  }
  return null;
}

function findAck(paths, id) {
  for (const record of readJsonLines(paths.ackPath)) {
    // 只认投递回执；prompt-late-error 等后台诊断记录不参与判败。
    if (record.ev !== undefined && record.ev !== 'prompted') continue;
    if (record.id !== null && record.id !== undefined && String(record.id) === String(id)) return record;
  }
  return null;
}

function sleep(ms) {
  return new Promise((resolve) => {
    setTimeout(resolve, ms);
  });
}

/**
 * probe：插件资产就绪 + 目标席位插件已加载（plugin.state.json 的 pid 存活）
 * + 目标工作目录 `.opencode/plugins/<pluginName>/index.ts` 已部署。
 */
export async function probe(ctx, member, params = {}) {
  const validated = validateParams(params);
  if (!validated.ok) return { ok: false, reason: 'invalid_params', errors: validated.errors };
  const p = validated.params;
  if (!p.enabled) return { ok: false, reason: 'disabled' };

  const assetPath = resolveAssetPath(p);
  if (!assetReady(assetPath)) return { ok: false, reason: 'plugin_asset_missing', assetPath };

  const paths = resolveState(ctx, member, p);
  const assessment = await assessLoaded(ctx, paths);
  if (!assessment.loaded) {
    return { ok: false, reason: 'plugin_not_loaded', pid: assessment.pid, pluginDir: paths.dir, assetPath };
  }

  const deployedPath = deployedPathFor(workdirOf(ctx, member), p.pluginName);
  if (!deployedPath || !assetReady(deployedPath)) {
    return {
      ok: false,
      reason: 'plugin_not_deployed',
      pid: assessment.pid,
      pluginDir: paths.dir,
      deployedPath,
    };
  }
  return {
    ok: true,
    pid: assessment.pid,
    version: assessment.state?.version ?? null,
    loadedAt: assessment.state?.loadedAt ?? null,
    pluginDir: paths.dir,
    deployedPath,
  };
}

/**
 * deliver：把 `{ id, sessionId, text, model? }` 追加到 spool.jsonl，等插件写回 ack.jsonl。
 * queued = 插件已成功调用 ctx.session.prompt；rejected = 确定没进去；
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
  const sessionId = sessionIdOf(member);
  if (!sessionId) return { outcome: 'rejected', reason: 'missing_session_id' };

  let paths;
  try {
    paths = resolveState(ctx, member, p);
    ensurePrivateDir(paths.dir);
  } catch (err) {
    return { outcome: 'rejected', reason: 'plugin_dir_unavailable', error: String(err?.message ?? err) };
  }

  const assessment = await assessLoaded(ctx, paths);
  if (!assessment.loaded) {
    return { outcome: 'rejected', reason: 'plugin_not_loaded', pluginDir: paths.dir };
  }

  const id = payload.letterId != null && String(payload.letterId).trim().length > 0
    ? String(payload.letterId).trim()
    : `${Date.now()}-${Math.random().toString(16).slice(2)}`;
  const entry = { id, sessionId, text: payload.text };
  const model = normalizeModel(payload?.model);
  if (model) entry.model = model;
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
    const ack = findAck(paths, id);
    if (ack) {
      if (ack.admitted === true) {
        return {
          outcome: 'queued',
          receipt: { id, sessionId: ack.sessionId ?? sessionId, ackMs: Date.now() - startedAt },
        };
      }
      if (ack.admitted === false || ack.err) {
        return {
          outcome: 'rejected',
          reason: String(ack.err ?? 'prompt_rejected'),
          receipt: { id, sessionId: ack.sessionId ?? sessionId },
        };
      }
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

function assertLaunchPath(launchPath) {
  if (!LAUNCH_PATHS.has(launchPath)) {
    throw new Error(`invalid_launch_path:${launchPath}`);
  }
}

/**
 * inject：三条启动路径（panel / revive / rotate）注入插件目录环境变量，
 * 并把 v2 插件正文部署到 `.opencode/plugins/<pluginName>/index.ts`（0644）。
 */
export function inject(engine, launchPath, params = {}) {
  assertLaunchPath(launchPath);
  const validated = validateParams(params);
  if (!validated.ok) throw new Error(`invalid_params:${validated.errors.join('; ')}`);
  const p = validated.params;

  const engineSeat = typeof engine === 'string' ? engine : engine?.seat ?? engine?.name ?? null;
  const seatKey = safeSeatKey(p.seatKey ?? engineSeat);
  const dir = resolvePluginDir({
    projectRoot: p.projectRoot,
    explicitDir: p.spoolDir,
    seatKey,
  });
  ensurePrivateDir(dir);

  const assetPath = resolveAssetPath(p);
  const source = readFileSync(assetPath, 'utf8');
  const pluginName = safePluginName(p.pluginName);
  return {
    argv: [],
    env: {
      CODINGHUB_OPENCODE_PLUGIN_DIR: dir,
      CODINGHUB_OPENCODE_PLUGIN_POLL_MS: String(p.pollMs),
    },
    files: [
      {
        path: `.opencode/plugins/${pluginName}/index.ts`,
        content: source,
        mode: 0o644,
      },
    ],
  };
}
