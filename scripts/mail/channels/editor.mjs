// 邮局通道：editor（第二道硬通道，含键入/读屏步骤，因此接受 mail-notify 与 raw-command）。
//
// 适用 codex / agy / pi / omp（claude 亦可用）：启动时把 EDITOR / VISUAL 指向
// `assets/editor-wrapper.sh`，投递方写换信指令 → 触发 Ctrl+G → 包装脚本做文件签名校验、
// 保存草稿、换入信件 → 回车提交 → 若原草稿非空再写 restore 指令并触发 Ctrl+G 写回。
//
// Q6 硬约束：
//   - 忙时 Ctrl+G 不触发，只能在空闲时使用（忙态投递立即 rejected: editor_busy_unsupported）；
//   - 草稿 restore 按引擎隔离，且 restore 时绝不把当前文件再存为草稿（防循环）；
//   - 包装脚本覆盖 5 家已知文件签名，未知路径一律 REJECT。
//
// 席位目录（editorDir 为空时自动推导）：
//   1) params.editorDir 显式指定；
//   2) ctx.projectRoot → <projectRoot>/work/runtime/mail-editor/<seatKey>；
//   3) $XDG_RUNTIME_DIR/codinghub-editor/<seatKey>；
//   4) <tmp>/codinghub-editor-<uid>/<seatKey>。
// 目录 0700，文件 0600。

import {
  accessSync,
  chmodSync,
  constants as fsConstants,
  mkdirSync,
  readFileSync,
  renameSync,
  statSync,
  unlinkSync,
  writeFileSync,
} from 'node:fs';
import { randomUUID } from 'node:crypto';
import { join, resolve as resolvePath } from 'node:path';
import { tmpdir } from 'node:os';
import { fileURLToPath } from 'node:url';

const ASSET_PATH = fileURLToPath(new URL('./assets/editor-wrapper.sh', import.meta.url));
const LAUNCH_PATHS = new Set(['panel', 'revive', 'rotate']);
const CONTROL_PARAM_KEYS = new Set(['support', 'seatKey', 'projectRoot', 'assetPath']);
/** 包装脚本内置的 5 家已知文件签名（params.filePatterns 为可选覆盖清单的配置位）。 */
export const FILE_PATTERNS = [
  '/tmp/jetski-prompt-*.txt',
  '/tmp/claude-host-*/claude-prompt-*.md',
  '/tmp/pi-editor-*/prompt.md',
  '/tmp/omp-editor-*.omp.md',
  '*/.codex/editor/.tmp*.md',
];

export const meta = {
  name: 'editor',
  needs: ['screen', 'stash'],
  params: {
    enabled: { type: 'boolean', default: true },
    ackTimeoutMs: { type: 'number', min: 200, max: 30000, default: 3000 },
    visibleTimeoutMs: { type: 'number', min: 500, max: 60000, default: 10000 },
    hotkey: { type: 'string', default: 'ctrl+g' },
    submitKey: { type: 'string', default: 'enter' },
    wrapperTimeoutSec: { type: 'number', min: 2, max: 60, default: 10 },
    editorDir: { type: 'string', default: '' },
    filePatterns: { type: 'array', items: 'string', default: [] },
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

function cloneDefault(spec) {
  return Array.isArray(spec.default) ? spec.default.slice() : spec.default;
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
  for (const [key, spec] of Object.entries(meta.params)) normalized[key] = cloneDefault(spec);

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
    } else if (spec.type === 'array') {
      if (!Array.isArray(value)) {
        errors.push(`${key}: expected array`);
        continue;
      }
      if (spec.items === 'string' && value.some((item) => typeof item !== 'string')) {
        errors.push(`${key}: expected array of strings`);
        continue;
      }
    } else {
      errors.push(`${key}: unsupported type ${spec.type}`);
      continue;
    }
    normalized[key] = Array.isArray(value) ? value.slice() : value;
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

/** 解析编辑器换信目录（显式 editorDir 优先，其次 projectRoot / XDG_RUNTIME_DIR / tmp）。 */
export function resolveEditorDir({ projectRoot, explicitDir, seatKey } = {}) {
  if (typeof explicitDir === 'string' && explicitDir.trim().length > 0) {
    return resolvePath(explicitDir);
  }
  if (typeof projectRoot === 'string' && projectRoot.trim().length > 0) {
    return join(projectRoot, 'work', 'runtime', 'mail-editor', seatKey);
  }
  const xdg = process.env.XDG_RUNTIME_DIR;
  if (typeof xdg === 'string' && xdg.trim().length > 0) {
    return join(xdg, 'codinghub-editor', seatKey);
  }
  const uid = typeof process.getuid === 'function' ? process.getuid() : 'user';
  return join(tmpdir(), `codinghub-editor-${uid}`, seatKey);
}

/** 席位目录内固定文件名。 */
export function statePaths(dir) {
  return {
    dir,
    ackPath: join(dir, 'ack.jsonl'),
    logPath: join(dir, 'editor.log'),
    cmdPath: join(dir, 'cmd'),
    cmdJsonPath: join(dir, 'cmd.json'),
    textPath: join(dir, 'replace.txt'),
    idPath: join(dir, 'id'),
  };
}

/** 解析 ctx / member / params 对应的席位路径（供单测与启动侧复用）。 */
export function resolveState(ctx, member, params = {}) {
  const validated = validateParams(params);
  if (!validated.ok) throw new Error(`invalid_params:${validated.errors.join('; ')}`);
  const p = validated.params;
  const seatKey = safeSeatKey(p.seatKey ?? seatOf(member));
  const dir = resolveEditorDir({
    // 真实投递员 ctx 的项目根键名是 `root`；单测与启动侧仍用 `projectRoot`。params 显式值最优先。
    projectRoot: p.projectRoot ?? ctx?.projectRoot ?? ctx?.root,
    explicitDir: p.editorDir,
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

function assetExecutable(assetPath) {
  try {
    accessSync(assetPath, fsConstants.X_OK);
    return true;
  } catch {
    return false;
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

function findAck(paths, id, op) {
  const records = readJsonLines(paths.ackPath);
  for (let i = records.length - 1; i >= 0; i -= 1) {
    const record = records[i];
    if (record.id === null || record.id === undefined) continue;
    if (String(record.id) !== String(id)) continue;
    if (op && record.op !== op) continue;
    return record;
  }
  return null;
}

function sleep(ms) {
  return new Promise((resolve) => {
    setTimeout(resolve, ms);
  });
}

/** 明确忙 → true；明确空闲 → false；无法判断 → undefined。 */
async function detectBusy(ctx, member) {
  if (typeof ctx?.isBusy === 'function') {
    try {
      const busy = await ctx.isBusy(member);
      if (typeof busy === 'boolean') return busy;
      if (busy && typeof busy === 'object' && typeof busy.busy === 'boolean') return busy.busy;
    } catch {
      /* 判不了当未知 */
    }
  }
  if (typeof member?.busy === 'boolean') return member.busy;
  const state = member?.hcState ?? member?.state ?? member?.status;
  if (typeof state === 'string') {
    const normalized = state.toLowerCase();
    if (['working', 'busy', 'running', 'active', 'in_progress', 'in-progress'].includes(normalized)) return true;
    if (['idle', 'done', 'ready', 'waiting', 'waiting_input'].includes(normalized)) return false;
  }
  return undefined;
}

function envPointsAt(value, wrapperPath) {
  if (typeof value !== 'string' || value.trim().length === 0) return false;
  const first = value.trim().split(/\s+/)[0];
  if (!first) return false;
  try {
    return resolvePath(first) === resolvePath(wrapperPath);
  } catch {
    return false;
  }
}

/** 席位终端名：真实投递员给 hcTerm，启动侧历史上用 terminal。 */
function termOf(member) {
  const value = member?.hcTerm ?? member?.terminal;
  return typeof value === 'string' && value.trim().length > 0 ? value.trim() : null;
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

/** hc 调用结果归一：兼容 { status, out, err } / { ok } / boolean 三种返回形状。 */
async function callHc(runner, args) {
  try {
    const res = await runner(args, 15000);
    if (res === true) return { ok: true };
    if (res === false || res === null || res === undefined) return { ok: false };
    if (typeof res === 'object') {
      if (res.error) return { ok: false };
      if (typeof res.status === 'number') return { ok: res.status === 0 };
      if (typeof res.ok === 'boolean') return { ok: res.ok };
    }
    return { ok: true };
  } catch (err) {
    return { ok: false, error: String(err?.message ?? err).slice(0, 200) };
  }
}

async function getTerminalInfo(runner, term) {
  let res;
  try {
    res = await runner(['get', term, '--json'], 15000);
  } catch {
    return null;
  }
  if (!res || res.error || res.ok === false) return null;
  if (typeof res.status === 'number' && res.status !== 0) return null;
  let info;
  try {
    info = JSON.parse(String(res.out ?? ''));
  } catch {
    return null;
  }
  return info && typeof info === 'object' && !info.error ? info : null;
}

/** 读前台进程 environ 的 EDITOR / VISUAL（真实运行时兜底；无 hc / 读不到 /proc 返回 null 不误报）。 */
async function readForegroundEditorEnv(ctx, member) {
  const term = termOf(member);
  if (!term) return null;
  const runner = hcRunnerOf(ctx);
  if (!runner) return null;
  const info = await getTerminalInfo(runner, term);
  const pid = Number(info?.foreground?.pid);
  if (!Number.isInteger(pid) || pid <= 0) return null;
  const procRoot = typeof ctx?.procRoot === 'string' && ctx.procRoot.trim().length > 0 ? ctx.procRoot.trim() : '/proc';
  let raw;
  try {
    raw = readFileSync(join(procRoot, String(pid), 'environ'), 'utf8');
  } catch {
    return null;
  }
  const env = {};
  for (const entry of raw.split('\0')) {
    const idx = entry.indexOf('=');
    if (idx <= 0) continue;
    env[entry.slice(0, idx)] = entry.slice(idx + 1);
  }
  if (env.EDITOR === undefined && env.VISUAL === undefined) return null;
  return env;
}

/** ctx.checkEnv 可注入（测试用）：确认 EDITOR / VISUAL 指向我们的包装脚本。 */
async function checkEditorEnv(ctx, member, wrapperPath) {
  if (typeof ctx?.checkEnv !== 'function') {
    const env = await readForegroundEditorEnv(ctx, member);
    if (!env) return { ok: true, checked: false };
    if (envPointsAt(env.EDITOR ?? env.editor, wrapperPath) || envPointsAt(env.VISUAL ?? env.visual, wrapperPath)) {
      return { ok: true, checked: true };
    }
    return { ok: false, reason: 'editor_env_mismatch' };
  }
  let env;
  try {
    env = await ctx.checkEnv(member);
  } catch {
    return { ok: false, reason: 'editor_env_check_failed' };
  }
  if (typeof env === 'boolean') {
    return env ? { ok: true, checked: true } : { ok: false, reason: 'editor_env_mismatch' };
  }
  if (!env || typeof env !== 'object') return { ok: false, reason: 'editor_env_mismatch' };
  const editor = env.EDITOR ?? env.editor;
  const visual = env.VISUAL ?? env.visual;
  if (envPointsAt(editor, wrapperPath) || envPointsAt(visual, wrapperPath)) {
    return { ok: true, checked: true };
  }
  return { ok: false, reason: 'editor_env_mismatch' };
}

function writePrivateAtomic(file, content) {
  const tmp = `${file}.tmp-${process.pid}-${Math.random().toString(16).slice(2)}`;
  writeFileSync(tmp, content, { mode: 0o600 });
  try {
    chmodSync(tmp, 0o600);
  } catch {
    /* 非 POSIX 环境忽略 */
  }
  try {
    renameSync(tmp, file);
  } catch (err) {
    try {
      unlinkSync(tmp);
    } catch {
      /* 忽略 */
    }
    throw err;
  }
}

/** 写换信/写回指令（cmd.json 精确多行 + cmd/replace.txt 兼容回退 + id）。 */
function writeCommand(paths, { id, op, text }) {
  const payload = { id, op };
  if (op === 'replace') payload.text = typeof text === 'string' ? text : '';
  writePrivateAtomic(paths.cmdJsonPath, `${JSON.stringify(payload)}\n`);
  writePrivateAtomic(paths.cmdPath, `${op}\n`);
  if (op === 'replace') writePrivateAtomic(paths.textPath, payload.text);
  writePrivateAtomic(paths.idPath, `${id}\n`);
}

/** 清理本封仍未消费的指令（只在 id 仍是本封时清理，防误删下一封）。 */
function cleanupCommand(paths, id) {
  let current = '';
  try {
    current = readFileSync(paths.idPath, 'utf8').trim();
  } catch {
    return;
  }
  if (current !== String(id)) return;
  for (const file of [paths.cmdJsonPath, paths.cmdPath, paths.textPath, paths.idPath]) {
    try {
      unlinkSync(file);
    } catch {
      /* 已不存在 */
    }
  }
}

async function sendKey(ctx, member, key) {
  if (typeof ctx?.sendKeys === 'function') {
    try {
      const result = await ctx.sendKeys(member, key);
      if (result === false) return { ok: false, reason: 'send_keys_failed' };
      if (result && typeof result === 'object' && result.ok === false) {
        return { ok: false, reason: String(result.reason ?? 'send_keys_failed') };
      }
      return { ok: true };
    } catch (err) {
      return { ok: false, reason: 'send_keys_failed', error: String(err?.message ?? err).slice(0, 200) };
    }
  }
  // 真实运行时未注入 sendKeys：按席位终端名走 hc 发单键（ctrl+g / enter / escape…）。
  const term = termOf(member);
  if (!term) return { ok: false, reason: 'send_keys_unavailable' };
  const runner = hcRunnerOf(ctx);
  if (!runner) return { ok: false, reason: 'send_keys_unavailable' };
  const sent = await callHc(runner, ['send', term, '--key', key]);
  if (sent.ok) return { ok: true };
  // 兼容 hc CLI 的 `keys <term> <key>` 形态：`send --key` 不受支持时按单键直发（无回车、不改草稿）。
  const pressed = await callHc(runner, ['keys', term, key]);
  if (pressed.ok) return { ok: true };
  return { ok: false, reason: 'send_keys_failed' };
}

/**
 * probe：包装脚本存在且可执行 + 席位处于非忙态（忙时 Ctrl+G 不触发）
 * +（若提供 ctx.checkEnv）EDITOR / VISUAL 指向我们的包装脚本。
 */
export async function probe(ctx, member, params = {}) {
  const validated = validateParams(params);
  if (!validated.ok) return { ok: false, reason: 'invalid_params', errors: validated.errors };
  const p = validated.params;
  if (!p.enabled) return { ok: false, reason: 'disabled' };

  const wrapperPath = resolveAssetPath(p);
  if (!assetExecutable(wrapperPath)) return { ok: false, reason: 'wrapper_missing', wrapperPath };

  let paths;
  try {
    paths = resolveState(ctx, member, p);
    ensurePrivateDir(paths.dir);
  } catch (err) {
    return { ok: false, reason: 'editor_dir_unavailable', error: String(err?.message ?? err) };
  }

  const busy = await detectBusy(ctx, member);
  if (busy === true) return { ok: false, reason: 'editor_requires_idle', editorDir: paths.dir, wrapperPath };

  const envCheck = await checkEditorEnv(ctx, member, wrapperPath);
  if (!envCheck.ok) return { ok: false, reason: envCheck.reason, editorDir: paths.dir, wrapperPath };

  return {
    ok: true,
    wrapperPath,
    editorDir: paths.dir,
    idle: busy === false ? true : busy === true ? false : null,
    envChecked: envCheck.checked,
  };
}

/**
 * deliver：写换信指令 → 触发热键 → 等包装脚本 replace 回执 → 回车提交 →
 * （原草稿非空）写 restore 指令并再次触发热键写回草稿。
 * queued = 换入+提交拿到回执；rejected = 确定没进去；unknown = 热键后判败时限内无回执。
 */
export async function deliver(ctx, member, payload, params = {}) {
  if (payload?.kind === 'raw-command') {
    // 编辑器握手含键入/读屏步骤，raw-command（如 /new）允许走本通道；正文原样换入，不加前缀。
  } else if (payload?.kind !== undefined && payload?.kind !== 'mail-notify') {
    return { outcome: 'rejected', reason: `unsupported_payload_kind:${payload.kind}` };
  }
  const validated = validateParams(params);
  if (!validated.ok) return { outcome: 'rejected', reason: 'invalid_params', errors: validated.errors };
  const p = validated.params;
  if (!p.enabled) return { outcome: 'rejected', reason: 'disabled' };
  if (typeof payload?.text !== 'string' || payload.text.length === 0) {
    return { outcome: 'rejected', reason: 'empty_text' };
  }

  const busy = await detectBusy(ctx, member);
  if (busy === true) return { outcome: 'rejected', reason: 'editor_busy_unsupported' };

  const wrapperPath = resolveAssetPath(p);
  if (!assetExecutable(wrapperPath)) {
    return { outcome: 'rejected', reason: 'wrapper_missing', wrapperPath };
  }

  let paths;
  try {
    paths = resolveState(ctx, member, p);
    ensurePrivateDir(paths.dir);
  } catch (err) {
    return { outcome: 'rejected', reason: 'editor_dir_unavailable', error: String(err?.message ?? err) };
  }

  const id = payload.letterId != null && String(payload.letterId).trim().length > 0
    ? String(payload.letterId).trim()
    : randomUUID();
  const startedAt = Date.now();

  try {
    writeCommand(paths, { id, op: 'replace', text: payload.text });
  } catch (err) {
    return { outcome: 'rejected', reason: 'command_write_failed', error: String(err?.message ?? err) };
  }

  const hotkeySent = await sendKey(ctx, member, p.hotkey);
  if (!hotkeySent.ok) {
    cleanupCommand(paths, id);
    const rejection = { outcome: 'rejected', reason: hotkeySent.reason };
    if (hotkeySent.error) rejection.error = hotkeySent.error;
    return rejection;
  }

  const deadline = startedAt + p.ackTimeoutMs;
  let replaceAck = null;
  for (;;) {
    replaceAck = findAck(paths, id, 'replace') ?? findAck(paths, id, 'reject');
    if (replaceAck) break;
    const remaining = deadline - Date.now();
    if (remaining <= 0) break;
    await sleep(Math.min(50, remaining));
  }

  if (!replaceAck) {
    cleanupCommand(paths, id);
    return {
      outcome: 'unknown',
      reason: 'editor_handshake_timeout',
      receipt: { id },
    };
  }
  if (replaceAck.op === 'reject' || replaceAck.ok === false) {
    cleanupCommand(paths, id);
    return {
      outcome: 'rejected',
      reason: String(replaceAck.reason ?? 'wrapper_rejected'),
    };
  }

  const ackMs = Date.now() - startedAt;
  const submitSent = await sendKey(ctx, member, p.submitKey);
  if (!submitSent.ok) {
    return { outcome: 'rejected', reason: 'submit_key_failed' };
  }

  const draftBytes = Number.isFinite(replaceAck.draftBytes) ? replaceAck.draftBytes : 0;
  let draftRestored = false;
  if (draftBytes > 0) {
    try {
      writeCommand(paths, { id, op: 'restore' });
    } catch {
      return { outcome: 'queued', receipt: { id, ackMs, draftRestored: false } };
    }
    const restoreHotkey = await sendKey(ctx, member, p.hotkey);
    if (restoreHotkey.ok) {
      const restoreDeadline = Date.now() + p.ackTimeoutMs;
      for (;;) {
        const restoreAck = findAck(paths, id, 'restore');
        if (restoreAck) {
          draftRestored = restoreAck.ok === true;
          if (draftRestored) break;
          break;
        }
        const remaining = restoreDeadline - Date.now();
        if (remaining <= 0) break;
        await sleep(Math.min(50, remaining));
      }
      if (!draftRestored) cleanupCommand(paths, id);
    } else {
      cleanupCommand(paths, id);
    }
  }

  return { outcome: 'queued', receipt: { id, ackMs, draftRestored } };
}

function assertLaunchPath(launchPath) {
  if (!LAUNCH_PATHS.has(launchPath)) {
    throw new Error(`invalid_launch_path:${launchPath}`);
  }
}

/**
 * inject：三条启动路径（panel / revive / rotate）把 EDITOR / VISUAL 指向包装脚本，
 * 并注入席位目录与包装脚本超时秒数。包装脚本 0755（git 亦记录可执行位）。
 */
export function inject(engine, launchPath, params = {}) {
  assertLaunchPath(launchPath);
  const validated = validateParams(params);
  if (!validated.ok) throw new Error(`invalid_params:${validated.errors.join('; ')}`);
  const p = validated.params;

  const engineSeat = typeof engine === 'string' ? engine : engine?.seat ?? engine?.name ?? null;
  const seatKey = safeSeatKey(p.seatKey ?? engineSeat);
  const dir = resolveEditorDir({
    projectRoot: p.projectRoot,
    explicitDir: p.editorDir,
    seatKey,
  });
  ensurePrivateDir(dir);

  const wrapperPath = resolveAssetPath(p);
  try {
    chmodSync(wrapperPath, 0o755);
  } catch {
    /* 非 POSIX 或只读安装：保持原样 */
  }

  return {
    argv: [],
    env: {
      EDITOR: wrapperPath,
      VISUAL: wrapperPath,
      CODINGHUB_EDITOR_DIR: dir,
      CODINGHUB_EDITOR_TIMEOUT: String(p.wrapperTimeoutSec),
    },
    files: [],
  };
}
