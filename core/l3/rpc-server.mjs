// L3 统一 UDS RPC 服务端。
//
// 单行 NDJSON，一请求一响应；所有方法定义集中在 methods.mjs 的 CORE_METHODS。
// 本模块只依赖 node:net / node:fs / node:path 与 methods.mjs，不创建子进程、
// 不写标准输出、不终止宿主进程。

import { chmodSync, existsSync, mkdirSync, unlinkSync } from 'node:fs';
import { createConnection, createServer } from 'node:net';
import { dirname, join } from 'node:path';
import { CORE_PROTOCOL_VERSION } from '../l2/capabilities.mjs';
import { isProcPidAlive } from '../l2/resolver.mjs';
import { CORE_METHODS, CoreRpcError } from './methods.mjs';

const HIGH_PRIV_WRITE_METHODS = new Set([
  'mail.send',
  'ops.exec',
  'schedule.upsert',
  'schedule.delete',
  'schedule.toggle',
  'schedule.runNow',
]);

export { CORE_METHODS, CoreRpcError, CORE_PROTOCOL_VERSION };

const MAX_LINE_BYTES = 1024 * 1024;
const PROBE_TIMEOUT_MS = 500;

function isPlainObject(value) {
  return value !== null && typeof value === 'object' && !Array.isArray(value);
}

function toText(value) {
  if (typeof value === 'string') return value.trim();
  if (typeof value === 'number' || typeof value === 'bigint') return String(value);
  return '';
}

function errorOf(code, message, exitCode) {
  return new CoreRpcError(code, message, exitCode);
}

function invalidParams(message) {
  return errorOf('INVALID_PARAMS', message, 2);
}

/**
 * 解析核心 UDS 路径。
 * 1. 显式 CODINGHUB_CORE_SOCK 优先；
 * 2. 测试态且未显式给出时拒绝解析（绝不连宿主机真实 socket）；
 * 3. 生产态使用 XDG_RUNTIME_DIR 或 /run/user/<uid>。
 */
export function resolveCoreSocketPath(env = process.env) {
  const source = isPlainObject(env) ? env : {};
  const explicit = toText(source.CODINGHUB_CORE_SOCK);
  if (explicit) return explicit;
  if (toText(source.CODINGHUB_TEST) === '1') {
    const error = new Error('CODINGHUB_TEST=1 时未设置 CODINGHUB_CORE_SOCK，拒绝解析宿主机核心 socket');
    error.code = 'E_CORE_SOCK_TEST_UNSET';
    throw error;
  }
  const uid = typeof process.getuid === 'function' ? process.getuid() : 1000;
  const runtimeDir = toText(source.XDG_RUNTIME_DIR) || `/run/user/${uid}`;
  return join(runtimeDir, 'codinghub-core.sock');
}

function normalizeRequestCaller(raw) {
  const source = isPlainObject(raw) ? raw : {};
  const pidNumber = Number(source.pid);
  return {
    pid: Number.isInteger(pidNumber) && pidNumber > 0 ? pidNumber : null,
    cwd: toText(source.cwd) || null,
    hcTermId: toText(source.hcTermId) || null,
    subcliJob: toText(source.subcliJob) || null,
  };
}

function normalizeParams(raw) {
  if (raw === undefined || raw === null) return {};
  if (!isPlainObject(raw)) throw invalidParams('params 必须是 JSON 对象');
  return raw;
}

function findMethod(methods, name) {
  if (methods instanceof Map) return methods.get(name) ?? null;
  if (!isPlainObject(methods)) return null;
  if (!Object.prototype.hasOwnProperty.call(methods, name)) return null;
  return methods[name] ?? null;
}

function normalizeRpcError(error) {
  if (error instanceof CoreRpcError) {
    return {
      code: error.code,
      message: error.message,
      exitCode: Number.isInteger(error.exitCode) ? error.exitCode : 1,
    };
  }
  if (isPlainObject(error) && typeof error.code === 'string' && Number.isInteger(Number(error.exitCode))) {
    return {
      code: error.code,
      message: String(error.message ?? error.code),
      exitCode: Number(error.exitCode),
    };
  }
  return {
    code: 'INTERNAL_ERROR',
    message: `内部错误：${error?.message ? String(error.message) : String(error ?? 'unknown')}`,
    exitCode: 1,
  };
}

function invalidParamsResponse(id, message) {
  return {
    v: CORE_PROTOCOL_VERSION,
    id: id ?? null,
    ok: false,
    error: {
      code: 'INVALID_PARAMS',
      message,
      exitCode: 2,
    },
  };
}

/**
 * 探测既有 socket 是否仍有活监听者。
 * 只把 ECONNREFUSED / ENOENT 视作可清理的陈旧残留；其它错误一律保守拒绝覆盖。
 */
function probeExistingSocket(socketPath) {
  return new Promise((resolve) => {
    let settled = false;
    let socket = null;
    const finish = (state, error = null) => {
      if (settled) return;
      settled = true;
      try { socket?.destroy(); } catch { /* 已关闭 */ }
      resolve({ state, error });
    };
    try {
      socket = createConnection({ path: socketPath });
    } catch (error) {
      finish('stale', error);
      return;
    }
    socket.once('connect', () => finish('live'));
    socket.once('error', (error) => {
      const code = error?.code;
      if (code === 'ECONNREFUSED' || code === 'ENOENT') finish('stale', error);
      else finish('error', error);
    });
    socket.setTimeout(PROBE_TIMEOUT_MS, () => {
      finish('error', new Error(`探测 ${socketPath} 超时`));
    });
  });
}

/**
 * 创建核心 RPC 服务端（懒启动）。
 * ctx 每次请求按连接级 caller 组装，方法实现见 methods.mjs。
 */
export function createCoreRpcServer({
  socketPath = null,
  herdrClient = null,
  kickMail = null,
  registryReader = null,
  methods = CORE_METHODS,
  env = process.env,
  procRoot = '/proc',
  execFileImpl = null,
  spawnImpl = null,
  waitPollMs = null,
  sleepImpl = null,
  getBridgeMetrics = null,
} = {}) {
  const envSource = isPlainObject(env) ? env : {};
  let configuredSocketPath = socketPath === null || socketPath === undefined
    ? null
    : String(socketPath);
  let activeSocketPath = configuredSocketPath;
  let ownsSocket = false;
  let listening = false;
  let startPromise = null;
  const connections = new Set();

  function getSocketPath() {
    if (activeSocketPath === null) activeSocketPath = resolveCoreSocketPath(envSource);
    return activeSocketPath;
  }

  function isListening() {
    return listening && server.listening;
  }

  function buildContext(request) {
    let currentPath = activeSocketPath;
    if (currentPath === null) {
      try {
        currentPath = getSocketPath();
      } catch {
        currentPath = null;
      }
    }
    // 显式 procRoot 优先；沿用默认 /proc 时允许测试态经环境变量注入假 /proc 根。
    const envProcRoot = toText(envSource.CODINGHUB_SUBCLI_PROC_ROOT);
    const effectiveProcRoot = procRoot === '/proc' && envProcRoot ? envProcRoot : procRoot;
    return {
      herdrClient,
      kickMail,
      registryReader,
      env: envSource,
      procRoot: effectiveProcRoot,
      execFileImpl,
      spawnImpl,
      waitPollMs,
      sleepImpl,
      getBridgeMetrics,
      caller: normalizeRequestCaller(request?.caller),
      request,
      requestId: request?.id ?? null,
      socketPath: currentPath,
      getSocketPath,
      isListening,
    };
  }

  async function dispatch(request) {
    const id = isPlainObject(request) ? (request.id ?? null) : null;
    try {
      if (!isPlainObject(request)) throw invalidParams('请求必须是 JSON 对象');
      if (request.v !== undefined && request.v !== null && Number(request.v) !== CORE_PROTOCOL_VERSION) {
        throw errorOf(
          'PROTOCOL_UNSUPPORTED',
          `协议版本不兼容：客户端 v=${request.v}，内核支持 v=${CORE_PROTOCOL_VERSION}；请重启 codinghub.service 或升级客户端`,
          3,
        );
      }
      const methodName = toText(request.method);
      if (!methodName) throw invalidParams('请求缺少 method 字段');
      const definition = findMethod(methods, methodName);
      if (!definition) {
        throw errorOf('UNKNOWN_METHOD', `未知方法：${methodName}`, 2);
      }
      const params = normalizeParams(request.params);
      const validated = typeof definition.validate === 'function'
        ? definition.validate(params)
        : params;
      const effectiveParams = isPlainObject(validated) ? validated : params;
      const ctx = buildContext(request);
      if (
        HIGH_PRIV_WRITE_METHODS.has(methodName)
        && (!ctx.procRoot || ctx.procRoot === '/proc')
        && toText(envSource.CODINGHUB_TEST) !== '1'
        && toText(process.env.CODINGHUB_TEST) !== '1'
      ) {
        const pid = ctx.caller?.pid;
        if (!pid || !isProcPidAlive(pid, '/proc')) {
          throw errorOf(
            'CALLER_UNVERIFIED',
            `高权写方法 ${methodName} 缺少合法存活 caller.pid，拒绝放行`,
            4,
          );
        }
      }
      const result = await definition.handler(ctx, effectiveParams);
      return { v: CORE_PROTOCOL_VERSION, id, ok: true, result };
    } catch (error) {
      return { v: CORE_PROTOCOL_VERSION, id, ok: false, error: normalizeRpcError(error) };
    }
  }

  async function processLine(line) {
    let request;
    try {
      request = JSON.parse(line);
    } catch {
      return `${JSON.stringify(invalidParamsResponse(null, '请求不是合法 JSON 单行 NDJSON'))}\n`;
    }
    const response = await dispatch(request);
    return `${JSON.stringify(response)}\n`;
  }

  function handleConnection(socket) {
    connections.add(socket);
    socket.setEncoding('utf8');
    let buffer = '';
    let queue = Promise.resolve();
    let closing = false;

    const endWith = (response) => {
      if (closing) return;
      closing = true;
      try {
        socket.end(`${JSON.stringify(response)}\n`);
      } catch {
        try { socket.destroy(); } catch { /* 已关闭 */ }
      }
    };

    const enqueue = (line) => {
      queue = queue.then(async () => {
        if (closing || socket.destroyed) return;
        const payload = await processLine(line);
        if (closing || socket.destroyed) return;
        socket.write(payload);
      }).catch(() => {
        closing = true;
        try { socket.destroy(); } catch { /* 已关闭 */ }
      });
    };

    socket.on('data', (chunk) => {
      if (closing) return;
      buffer += chunk;
      for (;;) {
        if (closing) return;
        const newline = buffer.indexOf('\n');
        if (newline < 0) {
          if (Buffer.byteLength(buffer, 'utf8') > MAX_LINE_BYTES) {
            endWith(invalidParamsResponse(null, `单行请求超过 ${MAX_LINE_BYTES} 字节上限`));
          }
          return;
        }
        const line = buffer.slice(0, newline);
        buffer = buffer.slice(newline + 1);
        if (Buffer.byteLength(line, 'utf8') > MAX_LINE_BYTES) {
          endWith(invalidParamsResponse(null, `单行请求超过 ${MAX_LINE_BYTES} 字节上限`));
          return;
        }
        const trimmed = line.trim();
        if (trimmed === '') continue;
        enqueue(trimmed);
      }
    });
    socket.on('error', () => {
      closing = true;
    });
    socket.on('close', () => {
      closing = true;
      connections.delete(socket);
    });
  }

  const server = createServer((socket) => handleConnection(socket));
  server.on('error', () => { /* 生命周期错误由 start/stop 的 Promise 与调用方日志承接 */ });

  async function start() {
    if (isListening()) return getSocketPath();
    if (startPromise === null) {
      startPromise = (async () => {
        const target = getSocketPath();
        mkdirSync(dirname(target), { recursive: true });
        if (existsSync(target)) {
          const probe = await probeExistingSocket(target);
          if (probe.state === 'live') {
            throw errorOf('CORE_UNAVAILABLE', `核心 socket 已有活监听者，拒绝覆盖：${target}`, 3);
          }
          if (probe.state === 'error') {
            throw errorOf(
              'CORE_UNAVAILABLE',
              `无法确认旧核心 socket 状态，拒绝覆盖：${target}（${probe.error?.message ?? 'unknown'}）`,
              3,
            );
          }
          try {
            unlinkSync(target);
          } catch (error) {
            if (error?.code !== 'ENOENT') throw error;
          }
        }
        await new Promise((resolve, reject) => {
          const onError = (error) => {
            server.removeListener('listening', onListening);
            reject(error);
          };
          const onListening = () => {
            server.removeListener('error', onError);
            resolve();
          };
          server.once('error', onError);
          server.once('listening', onListening);
          server.listen(target);
        });
        try {
          chmodSync(target, 0o600);
        } catch (error) {
          await new Promise((resolve) => server.close(() => resolve()));
          try { unlinkSync(target); } catch { /* 已删除 */ }
          throw error;
        }
        activeSocketPath = target;
        ownsSocket = true;
        listening = true;
        return target;
      })();
      startPromise = startPromise.catch((error) => {
        try { server.close(); } catch { /* 尚未监听 */ }
        throw error;
      }).finally(() => {
        startPromise = null;
      });
    }
    return startPromise;
  }

  async function stop() {
    const pendingStart = startPromise;
    if (pendingStart !== null) {
      try { await pendingStart; } catch { /* 启动失败无需再关 */ }
    }
    for (const socket of connections) {
      try { socket.destroy(); } catch { /* 已关闭 */ }
    }
    connections.clear();

    const ownedPath = ownsSocket ? activeSocketPath : null;
    ownsSocket = false;
    listening = false;

    // 先删路径再关监听：即使宿主在 shutdown 后立即退出，也不会残留可被误连的 socket 文件。
    if (ownedPath) {
      try { unlinkSync(ownedPath); } catch { /* 已被第三方清理 */ }
    }
    if (server.listening) {
      await new Promise((resolve) => {
        try {
          server.close(() => resolve());
        } catch {
          resolve();
        }
      });
    }
  }

  return {
    start,
    stop,
    dispatch,
    getSocketPath,
    isListening,
  };
}
