// L2 全局非阻塞运维脚本桥。
//
// 职责：把白名单内的全局运维脚本（subcli / rotate / revive / watchdog / ...）
// 统一映射到 scripts/*.mjs，并以异步子进程方式执行，绝不阻塞核心 RPC 事件循环。
//
// 分层红线：
//   · 只导入 Node 内建模块（子进程仅用异步 spawn，禁止任何 *Sync 变体）；
//   · 不导入 l3 / hc.mjs / identity.mjs，也不终止宿主进程；
//   · 幂等能力按需懒加载同目录 ./idempotency.mjs，避免与并行波次的交付顺序耦合。

import { spawn } from 'node:child_process';
import { dirname, join, resolve } from 'node:path';
import { fileURLToPath } from 'node:url';
import { withIdempotency } from './idempotency.mjs';

/** 全局脚本目录（本文件位于 <repo>/core/l2/，故上溯两级到 <repo>/scripts）。 */
export const GLOBAL_SCRIPTS_DIR = resolve(dirname(fileURLToPath(import.meta.url)), '../../scripts');

/** 8 项运维 op → 脚本文件名。键顺序即合同白名单顺序。 */
const OP_SCRIPT_MAP = Object.freeze({
  subcli: 'subcli.mjs',
  rotate: 'rotate.mjs',
  revive: 'revive.mjs',
  watchdog: 'watchdog.mjs',
  'watchdog-start': 'watchdog-start.mjs',
  'watchdog-stop': 'watchdog-stop.mjs',
  'seat-env': 'seat-env.mjs',
  'mail-admin': 'mail-admin.mjs',
});

/** 允许经 RPC 调用的运维 op 白名单（8 项）；数组形态兼容迭代/长度，并附带只读 has/size 便于集合式调用。 */
const allowedOpsList = Object.keys(OP_SCRIPT_MAP);
Object.defineProperty(allowedOpsList, 'has', {
  value: (value) => allowedOpsList.includes(value),
  enumerable: false,
});
Object.defineProperty(allowedOpsList, 'size', {
  get: () => allowedOpsList.length,
  enumerable: false,
});
export const ALLOWED_OPS = Object.freeze(allowedOpsList);

const DEFAULT_TIMEOUT_MS = 120_000;
const KILL_GRACE_MS = 1500;
const MAX_STREAM_BYTES = 4 * 1024 * 1024;
const TRUNCATION_MARKER = '\n...[codinghub ops output truncated: exceeded 4 MiB]...\n';

/** 统一运维桥错误：code 进入 RPC 响应，exitCode 供 CLI 直接映射退出码。 */
export class OpsRunnerError extends Error {
  constructor(code, message, exitCode = 1) {
    super(String(message ?? code ?? '运维脚本执行失败'));
    this.name = 'OpsRunnerError';
    this.code = String(code ?? 'OPS_FAILED');
    this.exitCode = Number.isInteger(Number(exitCode)) ? Number(exitCode) : 1;
  }
}

function invalidParams(message) {
  return new OpsRunnerError('INVALID_PARAMS', message, 2);
}

function opsFailed(message) {
  return new OpsRunnerError('OPS_FAILED', message, 4);
}

function isPlainObject(value) {
  return value !== null && typeof value === 'object' && !Array.isArray(value);
}

function toText(value) {
  if (typeof value === 'string') return value.trim();
  if (typeof value === 'number' || typeof value === 'bigint') return String(value);
  return '';
}

/** 参数里是否已显式携带 --project-root（同时兼容 `--project-root <dir>` 与 `--project-root=<dir>`）。 */
function hasProjectRootArg(args) {
  return args.some((arg) => arg === '--project-root'
    || (typeof arg === 'string' && arg.startsWith('--project-root=')));
}

/** 单流采集器：超过 4 MiB 截断并附截断标记，防止子进程输出撑爆内存。 */
function createStreamCollector() {
  const chunks = [];
  let bytes = 0;
  let truncated = false;
  return {
    push(chunk) {
      const buf = Buffer.isBuffer(chunk) ? chunk : Buffer.from(String(chunk ?? ''));
      if (buf.length === 0) return;
      if (bytes >= MAX_STREAM_BYTES) {
        truncated = true;
        return;
      }
      const remain = MAX_STREAM_BYTES - bytes;
      const take = buf.length > remain ? buf.subarray(0, remain) : buf;
      chunks.push(take);
      bytes += take.length;
      if (buf.length > remain) truncated = true;
    },
    text() {
      const body = Buffer.concat(chunks);
      if (!truncated) return body.toString('utf8');
      // 截断标记也计入单流上限：保留 4 字节余量吸收多字节字符切分的替换开销。
      const keep = Math.max(0, MAX_STREAM_BYTES - Buffer.byteLength(TRUNCATION_MARKER) - 4);
      return `${body.subarray(0, keep).toString('utf8')}${TRUNCATION_MARKER}`;
    },
  };
}

function normalizeOpsLang(raw) {
  if (typeof raw !== 'string') return null;
  const s = raw.trim().toLowerCase();
  if (s === 'zh' || s === 'en') return s;
  return null;
}

/** 按调用方上下文构造子进程环境变量：绝不泄漏服务端自身 HC_TERMINAL_ID。 */
function buildChildEnv(env, caller, projectRoot, lang = null) {
  const childEnv = { ...(isPlainObject(env) ? env : process.env) };
  delete childEnv.HC_TERMINAL_ID;
  if (caller?.inHc && caller?.hcTerm) {
    childEnv.HC_TERMINAL_ID = String(caller.hcTerm);
  }
  if (projectRoot) childEnv.CODINGHUB_PROJECT_ROOT = String(projectRoot);
  const normLang = normalizeOpsLang(lang);
  if (normLang) childEnv.CODINGHUB_LANG = normLang;
  return childEnv;
}

/** 以异步 spawn 执行脚本并收集 stdout/stderr；超时先 SIGTERM 再 SIGKILL 收割。 */
function executeScript({ scriptPath, finalArgs, cwd, childEnv, timeoutMs, spawnImpl }) {
  return new Promise((resolvePromise, rejectPromise) => {
    const startedAt = Date.now();
    const stdout = createStreamCollector();
    const stderr = createStreamCollector();
    let child;
    let settled = false;
    let timedOut = false;
    let timeoutTimer = null;
    let killTimer = null;

    const cleanup = () => {
      if (timeoutTimer) clearTimeout(timeoutTimer);
      if (killTimer) clearTimeout(killTimer);
      timeoutTimer = null;
      killTimer = null;
    };
    const fail = (error) => {
      if (settled) return;
      settled = true;
      cleanup();
      rejectPromise(error);
    };
    const succeed = (exitCode, signal) => {
      if (settled) return;
      settled = true;
      cleanup();
      const durationMs = Math.max(0, Date.now() - startedAt);
      if (timedOut) {
        rejectPromise(opsFailed(`运维脚本超时（${timeoutMs}ms），已先 SIGTERM 后 SIGKILL 收割（op=${scriptPath}）`));
        return;
      }
      const outText = stdout.text();
      const errText = stderr.text();
      const code = Number.isInteger(exitCode)
        ? exitCode
        : (signal ? 1 : 0);
      resolvePromise({
        exitCode: code,
        stdout: outText,
        stderr: errText,
        durationMs,
      });
    };

    try {
      child = spawnImpl(process.execPath, [scriptPath, ...finalArgs], {
        cwd,
        env: childEnv,
        stdio: ['ignore', 'pipe', 'pipe'],
      });
    } catch (error) {
      fail(opsFailed(`运维脚本启动失败：${error?.message ?? error}`));
      return;
    }

    if (!child || typeof child.on !== 'function') {
      fail(opsFailed('运维脚本启动失败：未获得有效子进程句柄'));
      return;
    }

    child.stdout?.on?.('data', (chunk) => stdout.push(chunk));
    child.stderr?.on?.('data', (chunk) => stderr.push(chunk));
    child.on('error', (error) => {
      fail(opsFailed(`运维脚本通信失败：${error?.message ?? error}`));
    });
    child.on('close', (code, signal) => succeed(code, signal));

    timeoutTimer = setTimeout(() => {
      if (settled) return;
      timedOut = true;
      try { child.kill?.('SIGTERM'); } catch { /* 进程已退出 */ }
      if (settled) return;
      killTimer = setTimeout(() => {
        try { child.kill?.('SIGKILL'); } catch { /* 进程已退出 */ }
        // 极端情况下子进程未回传 close（或测试注入的桩进程不派发事件）：
        // 在 SIGKILL 后再留一个短窗口，随后按超时失败收口，避免 RPC 永久悬挂。
        killTimer = setTimeout(() => {
          if (!settled) {
            fail(opsFailed(`运维脚本超时（${timeoutMs}ms），SIGKILL 后仍未退出（op=${scriptPath}）`));
          }
        }, 500);
        killTimer.unref?.();
      }, KILL_GRACE_MS);
      killTimer.unref?.();
    }, timeoutMs);
    timeoutTimer.unref?.();
  });
}

/** 调用 withIdempotency(projectRoot, { method, key, payload, shouldCache }, fn) 并统一返回 { value, replayed }。 */
async function invokeWithIdempotency(impl, { projectRoot, key, payload, run, shouldCache }) {
  const outcome = await impl(
    projectRoot,
    {
      method: 'ops.exec',
      key,
      payload,
      shouldCache: (result) => Boolean(shouldCache(result)),
    },
    run,
  );
  if (isPlainObject(outcome) && 'value' in outcome) {
    return { value: outcome.value, replayed: Boolean(outcome.replayed) };
  }
  if (isPlainObject(outcome) && 'result' in outcome) {
    return { value: outcome.result, replayed: Boolean(outcome.replayed) };
  }
  return { value: outcome, replayed: Boolean(outcome?.replayed) };
}

/**
 * 执行一个全局运维脚本 op。
 *
 * @param {object} options
 * @param {string} options.op 8 项白名单之一
 * @param {string[]} [options.args]
 * @param {string|null} [options.projectRoot]
 * @param {{ inHc?: boolean, hcTerm?: string|null }|null} [options.caller]
 * @param {NodeJS.ProcessEnv} [options.env]
 * @param {number} [options.timeoutMs]
 * @param {string|null} [options.idempotencyKey]
 * @param {Function|null} [options.spawnImpl]
 * @param {Function|null} [options.withIdempotencyImpl]
 * @returns {Promise<{ projectRoot: string|null, op: string, exitCode: number, stdout: string, stderr: string, durationMs: number, replayed: boolean }>}
 */
export async function runGlobalScriptOp({
  op,
  args = [],
  projectRoot = null,
  caller = null,
  env = process.env,
  lang = null,
  timeoutMs = DEFAULT_TIMEOUT_MS,
  idempotencyKey = null,
  spawnImpl = null,
  withIdempotencyImpl = null,
} = {}) {
  const opText = toText(op);
  if (!ALLOWED_OPS.includes(opText)) {
    throw invalidParams(`不支持的运维 op：${opText || '(空)'}（允许：${ALLOWED_OPS.join(', ')}）`);
  }

  if (args === null || args === undefined) args = [];
  if (!Array.isArray(args)) throw invalidParams('args 必须是字符串数组');
  const inputArgs = args.map((arg) => String(arg ?? ''));
  if (opText === 'subcli' && (inputArgs[0] === '_pane' || inputArgs[0] === 'attach')) {
    throw invalidParams('subcli _pane / attach 仅供本地 CLI 与内部入口使用，禁止经 RPC 调用');
  }

  const rootText = typeof projectRoot === 'string'
    ? projectRoot.trim()
    : (projectRoot === null || projectRoot === undefined ? '' : String(projectRoot).trim());
  const isSeatEnvAll = opText === 'seat-env' && inputArgs.includes('--all');
  if (!rootText && !isSeatEnvAll) {
    throw new OpsRunnerError('PROJECT_NOT_FOUND', '未解析出有效项目根，无法执行该运维脚本', 3);
  }

  const finalArgs = [...inputArgs];
  if (rootText && !isSeatEnvAll && !hasProjectRootArg(finalArgs)) {
    finalArgs.push('--project-root', rootText);
  }

  const scriptPath = join(GLOBAL_SCRIPTS_DIR, OP_SCRIPT_MAP[opText]);
  const cwd = rootText || process.cwd();
  const childEnv = buildChildEnv(env, caller, rootText, lang);
  const rawTimeout = Number(timeoutMs);
  const effectiveTimeoutMs = Number.isFinite(rawTimeout) && rawTimeout > 0
    ? Math.trunc(rawTimeout)
    : DEFAULT_TIMEOUT_MS;
  const effectiveSpawn = typeof spawnImpl === 'function' ? spawnImpl : spawn;

  const run = async () => {
    const result = await executeScript({
      scriptPath,
      finalArgs,
      cwd,
      childEnv,
      timeoutMs: effectiveTimeoutMs,
      spawnImpl: effectiveSpawn,
    });
    return {
      projectRoot: rootText || null,
      op: opText,
      exitCode: result.exitCode,
      stdout: result.stdout,
      stderr: result.stderr,
      durationMs: result.durationMs,
      replayed: false,
    };
  };

  const keyText = idempotencyKey === null || idempotencyKey === undefined
    ? ''
    : String(idempotencyKey).trim();
  if (!keyText) return run();
  if (!rootText && typeof withIdempotencyImpl !== 'function') return run();

  const impl = typeof withIdempotencyImpl === 'function' ? withIdempotencyImpl : withIdempotency;
  const { value, replayed } = await invokeWithIdempotency(impl, {
    projectRoot: rootText,
    key: keyText,
    payload: {
      projectRoot: rootText || null,
      op: opText,
      args: finalArgs,
      timeoutMs: effectiveTimeoutMs,
    },
    run,
    shouldCache: (result) => Boolean(result) && result.exitCode === 0,
  });
  return { ...(value ?? {}), replayed: Boolean(replayed) };
}
