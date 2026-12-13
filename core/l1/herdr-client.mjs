// Herdr long-lived client facade.
//
// Two independent Unix-socket connections are kept alive:
//   1. JSON-RPC request/response (newline framed) with per-request timeouts.
//   2. An event subscription that maintains an in-memory terminal snapshot.
//
// Only Node built-ins are used here.  No child processes, no synchronous
// blocking calls, no process writes, no dependency on higher layers or
// repository scripts.

import { readFileSync, readdirSync } from 'node:fs';
import { createConnection } from 'node:net';
import { join } from 'node:path';

const DEFAULT_RECONNECT_BASE_MS = 300;
const DEFAULT_RECONNECT_MAX_MS = 15_000;
const DEFAULT_RPC_TIMEOUT_MS = 10_000;

const NOT_FOUND_RE = /not[_\s-]?found|no terminal|不存在|未找到/i;

function isPlainObject(value) {
  return value !== null && typeof value === 'object' && !Array.isArray(value);
}

function toNumberOrNull(value) {
  if (value === null || value === undefined || value === '') return null;
  const number = Number(value);
  return Number.isFinite(number) ? number : null;
}

function toArgv(value) {
  if (Array.isArray(value)) return value.map((item) => String(item));
  if (typeof value === 'string') {
    const trimmed = value.trim();
    return trimmed === '' ? [] : trimmed.split(/\s+/);
  }
  return [];
}

const PLAIN_SHELL_NAMES = new Set(['bash', 'zsh', 'sh', 'fish', 'dash', 'ash', 'ksh', 'tcsh', 'csh']);

function isInteractivePlainShellForeground(fg) {
  const fgName = String(fg?.name ?? '').trim().toLowerCase();
  if (!fgName || !PLAIN_SHELL_NAMES.has(fgName)) return false;
  const rawArgv = fg?.argv;
  let argvList = [];
  if (Array.isArray(rawArgv) && rawArgv.length > 0) {
    argvList = rawArgv.map((item) => String(item));
  } else if (typeof rawArgv === 'string' && rawArgv.trim() !== '') {
    argvList = rawArgv.trim().split(/\s+/);
  } else {
    return true;
  }
  const args = argvList.slice(1);
  for (const arg of args) {
    const token = String(arg);
    if (token === '') continue;
    if (token === '-c' || token === '-lc' || token === '-cl' || token === '--command') return false;
    if (!token.startsWith('--') && /^-[a-zA-Z]*c[a-zA-Z]*$/.test(token)) return false;
    if (!token.startsWith('-')) return false;
  }
  return true;
}

function normalizeStatusValue(status) {
  if (status === null || status === undefined) return null;
  if (typeof status === 'string') return { state: status };
  if (isPlainObject(status)) return { ...status };
  return status;
}

function makeError(message, code) {
  const error = new Error(message);
  if (code !== undefined) error.code = code;
  return error;
}

function rpcErrorFromResponse(error, method) {
  const detail = isPlainObject(error) ? error : {};
  const message = detail.message != null
    ? String(detail.message)
    : `herdr-core RPC ${method || 'request'} failed`;
  const notFound = detail.data?.kind === 'not_found' || NOT_FOUND_RE.test(message);
  const result = makeError(message, notFound ? 'NOT_FOUND' : 'RPC_ERROR');
  result.method = method;
  result.rpcCode = detail.code;
  if (detail.data !== undefined) result.data = detail.data;
  return result;
}

function isNotFoundError(error) {
  return error?.code === 'NOT_FOUND'
    || error?.data?.kind === 'not_found'
    || NOT_FOUND_RE.test(String(error?.message || ''));
}

/**
 * Resolve the herdr-core socket path.
 * `HC_SOCKET` wins; otherwise the per-user runtime directory is used.
 */
export function resolveHerdrSocketPath(env = process.env) {
  const configured = String(env?.HC_SOCKET ?? '').trim();
  if (configured !== '') return configured;
  const uid = typeof process.getuid === 'function' ? process.getuid() : 0;
  const runtimeDir = String(env?.XDG_RUNTIME_DIR ?? '').trim() || `/run/user/${uid}`;
  return join(runtimeDir, 'herdr-core', 'default.sock');
}

/**
 * Defensive clone of a raw herdr terminal.  Nested objects/arrays that callers
 * may mutate (`foreground`, `labels`, `status`, `argv`) are shallow-copied so
 * they can never pollute the internal `terminals` map.
 */
function cloneRawTerminal(raw) {
  if (!isPlainObject(raw)) return null;
  const clone = { ...raw };
  if (isPlainObject(raw.foreground)) {
    clone.foreground = { ...raw.foreground };
    if (Array.isArray(raw.foreground.argv)) clone.foreground.argv = [...raw.foreground.argv];
  }
  if (isPlainObject(raw.labels)) clone.labels = { ...raw.labels };
  if (isPlainObject(raw.status)) clone.status = { ...raw.status };
  if (Array.isArray(raw.argv)) clone.argv = [...raw.argv];
  if (Array.isArray(raw.fgArgv)) clone.fgArgv = [...raw.fgArgv];
  return clone;
}

/**
 * Normalize a raw herdr terminal into the stable shape used by callers.
 * Both camelCase and snake_case status timestamps are accepted, as are
 * `fgPid` and `foreground.pid` / `fgArgv` and `foreground.argv`.
 * The full original record is exposed as a defensive `raw` copy for snapshot
 * consumers and always tracks the latest in-memory event state.
 */
export function normalizeTerminal(raw) {
  const terminal = isPlainObject(raw) ? raw : {};
  const foreground = isPlainObject(terminal.foreground) ? terminal.foreground : {};
  const statusMs = terminal.statusMs ?? terminal.status_ms;
  return {
    address: terminal.address === null || terminal.address === undefined ? null : String(terminal.address),
    name: terminal.name === null || terminal.name === undefined ? null : String(terminal.name),
    state: terminal.state === null || terminal.state === undefined ? null : String(terminal.state),
    pid: toNumberOrNull(terminal.pid),
    fgPid: toNumberOrNull(terminal.fgPid ?? foreground.pid),
    cwd: terminal.cwd === null || terminal.cwd === undefined ? null : String(terminal.cwd),
    status: normalizeStatusValue(terminal.status),
    statusMs: toNumberOrNull(statusMs),
    turn: toNumberOrNull(terminal.turn),
    labels: isPlainObject(terminal.labels) ? { ...terminal.labels } : {},
    title: terminal.title === null || terminal.title === undefined ? null : String(terminal.title),
    keep: Boolean(terminal.keep),
    argv: toArgv(terminal.argv),
    fgArgv: toArgv(terminal.fgArgv ?? foreground.argv),
    raw: cloneRawTerminal(terminal),
  };
}

function statusStateOf(terminal) {
  const status = terminal?.status;
  if (typeof status === 'string') return status;
  if (isPlainObject(status)) return status.state;
  return undefined;
}

/**
 * Compose the human-facing state from herdr facts and local watch/subcli facts.
 * The rule order is intentional and machine-checkable.
 */
export function computeEffectiveState(terminal, context = {}) {
  const record = isPlainObject(terminal) ? terminal : {};
  const runningSubclis = Number(context?.runningSubclis) > 0;
  const watchArmed = Boolean(context?.watchArmed);

  if (record.state !== 'live') return 'offline';

  const statusState = statusStateOf(record);
  if (statusState === 'blocked') return 'blocked';
  if (statusState === 'error') return 'error';
  if (statusState === 'idle' || statusState === 'done') {
    if (runningSubclis) return 'waiting_subcli';
    return watchArmed ? 'idle_watching' : 'idle';
  }
  if (statusState === 'working') {
    if (runningSubclis) return 'waiting_subcli';
    const app = isPlainObject(record.status) ? record.status.app : undefined;
    const useWatchCorrection = typeof context?.watchIdleCorrection === 'boolean'
      ? context.watchIdleCorrection
      : app === 'antigravity';
    if (useWatchCorrection && context?.watchArmed === true && context?.watchIdle === true) {
      return 'idle_watching';
    }
    return 'working';
  }
  return 'unknown';
}

function readJsonFile(file) {
  try {
    const value = JSON.parse(readFileSync(file, 'utf8'));
    return isPlainObject(value) ? value : null;
  } catch {
    return null;
  }
}

function readTextFile(file) {
  try {
    return readFileSync(file, 'utf8');
  } catch {
    return null;
  }
}

function processIsAlive(pid) {
  if (!Number.isInteger(pid) || pid <= 0) return false;
  try {
    process.kill(pid, 0);
    return true;
  } catch (error) {
    return error?.code === 'EPERM';
  }
}

function metaBelongsTo(meta, memberName) {
  if (!isPlainObject(meta)) return false;
  const fields = ['parent', 'parentName', 'owner', 'parentRole'];
  return fields.some((field) => meta[field] !== undefined
    && meta[field] !== null
    && String(meta[field]) === String(memberName));
}

/**
 * Read-only probe of a member's mail watcher and its running subcli jobs.
 * Any missing path or malformed JSON degrades that part of the answer only.
 */
export function probeProjectWatchAndSubcli(projectRoot, memberName) {
  const degraded = { watchArmed: false, watchIdle: false, runningSubclis: 0 };
  const root = projectRoot === null || projectRoot === undefined ? '' : String(projectRoot);
  const member = memberName === null || memberName === undefined ? '' : String(memberName);
  if (root === '' || member === '') return degraded;

  let watchArmed = false;
  let watchIdle = false;
  const watchDir = join(root, 'work', 'runtime', 'mail-watch', member);
  const watchState = readJsonFile(join(watchDir, 'watch.state.json'));
  const pidText = readTextFile(join(watchDir, 'watch.pid'));
  let watchPid = pidText === null ? null : Number.parseInt(pidText.trim(), 10);
  if (!Number.isInteger(watchPid) && watchState !== null) {
    watchPid = Number.parseInt(String(watchState.pid ?? ''), 10);
  }
  if (watchState !== null && watchState.state === 'armed' && processIsAlive(watchPid)) {
    watchArmed = true;
    watchIdle = watchState.idle !== false;
  }

  let runningSubclis = 0;
  const jobsDir = join(root, 'work', 'subcli', 'jobs');
  let entries = [];
  try {
    entries = readdirSync(jobsDir, { withFileTypes: true });
  } catch {
    entries = [];
  }
  for (const entry of entries) {
    if (!entry.isDirectory()) continue;
    const meta = readJsonFile(join(jobsDir, entry.name, 'meta.json'));
    if (meta === null || meta.status !== 'running') continue;
    if (metaBelongsTo(meta, member)) runningSubclis += 1;
  }

  return { watchArmed, watchIdle, runningSubclis };
}

/**
 * Create a long-lived herdr-core client.  Connections are created by `start()`
 * and are re-established with capped exponential backoff.
 */
export function createHerdrClient({
  socketPath = resolveHerdrSocketPath(),
  reconnectBaseMs = DEFAULT_RECONNECT_BASE_MS,
  reconnectMaxMs = DEFAULT_RECONNECT_MAX_MS,
  rpcTimeoutMs = DEFAULT_RPC_TIMEOUT_MS,
  onEvent,
  onStatusChange,
} = {}) {
  const resolvedSocketPath = socketPath === null || socketPath === undefined
    ? resolveHerdrSocketPath()
    : String(socketPath);
  const baseMs = Math.max(1, Number(reconnectBaseMs) || DEFAULT_RECONNECT_BASE_MS);
  const maxMs = Math.max(baseMs, Number(reconnectMaxMs) || DEFAULT_RECONNECT_MAX_MS);
  const defaultTimeoutMs = Math.max(1, Number(rpcTimeoutMs) || DEFAULT_RPC_TIMEOUT_MS);

  let stopped = true;
  let started = false;
  let nextId = 1;

  let rpcSocket = null;
  let rpcConnected = false;
  let rpcConnecting = false;
  let rpcAttempt = 0;
  let rpcReconnectTimer = null;
  const rpcPending = new Map();

  let eventsSocket = null;
  let eventsConnected = false;
  let eventsConnecting = false;
  let eventsAttempt = 0;
  let eventsReconnectTimer = null;
  const eventsPending = new Map();

  let terminals = new Map();
  const listeners = new Set();
  let seq = 0;
  let eventSnapshotReady = false;
  let lastEventMs = 0;
  let reconnects = 0;

  let startPromise = null;
  let initialRpcDone = null;
  let initialEventsDone = null;

  function effectiveTimeout(timeoutMs) {
    const value = Number(timeoutMs);
    return Number.isFinite(value) && value > 0 ? value : defaultTimeoutMs;
  }

  function getStats() {
    return {
      connected: rpcConnected && eventsConnected,
      rpcConnected,
      eventsConnected,
      seq,
      terminalCount: terminals.size,
      lastEventMs,
      reconnects,
      socketPath: resolvedSocketPath,
    };
  }

  function notifyStatusChange(reason) {
    if (typeof onStatusChange !== 'function') return;
    try {
      onStatusChange(getStats(), reason);
    } catch {
      /* A listener must never break the transport. */
    }
  }

  function emitEvent(method, params) {
    if (typeof onEvent === 'function') {
      try {
        onEvent(params, method);
      } catch {
        /* A listener must never break the transport. */
      }
    }
    for (const listener of Array.from(listeners)) {
      try {
        listener(method, params);
      } catch {
        /* A single broken listener must not affect the others. */
      }
    }
  }

  function finishInitialRpc() {
    if (initialRpcDone === null) return;
    const done = initialRpcDone;
    initialRpcDone = null;
    done();
  }

  function finishInitialEvents() {
    if (initialEventsDone === null) return;
    const done = initialEventsDone;
    initialEventsDone = null;
    done();
  }

  function takePending(pending, id) {
    let entry = pending.get(id);
    let key = id;
    if (entry === undefined && typeof id === 'string') {
      const numeric = Number(id);
      if (Number.isInteger(numeric) && pending.has(numeric)) {
        entry = pending.get(numeric);
        key = numeric;
      }
    }
    return entry === undefined ? null : { key, entry };
  }

  function settlePending(pending, message) {
    if (message === null || message === undefined || message.id === undefined || message.id === null) {
      return false;
    }
    const found = takePending(pending, message.id);
    if (found === null) return false;
    pending.delete(found.key);
    clearTimeout(found.entry.timer);
    if (message.error !== undefined && message.error !== null) {
      found.entry.reject(rpcErrorFromResponse(message.error, found.entry.method));
    } else {
      found.entry.resolve(message.result);
    }
    return true;
  }

  function rejectPending(pending, error) {
    for (const [id, entry] of pending) {
      pending.delete(id);
      clearTimeout(entry.timer);
      entry.reject(error);
    }
  }

  function requestOnSocket(socket, pending, method, params, timeoutMs) {
    return new Promise((resolve, reject) => {
      if (stopped) {
        reject(makeError('herdr client is stopped', 'STOPPED'));
        return;
      }
      if (!socket || socket.destroyed) {
        reject(makeError('herdr-core is not connected', 'NOT_CONNECTED'));
        return;
      }
      const id = nextId;
      nextId += 1;
      const limitMs = effectiveTimeout(timeoutMs);
      const entry = { resolve, reject, method, timer: null };
      entry.timer = setTimeout(() => {
        if (pending.get(id) !== entry) return;
        pending.delete(id);
        reject(makeError(`herdr-core ${method} timed out after ${limitMs}ms`, 'TIMEOUT'));
      }, limitMs);
      entry.timer.unref?.();
      pending.set(id, entry);
      try {
        const line = JSON.stringify({
          jsonrpc: '2.0',
          id,
          method,
          params: params === undefined ? {} : params,
        });
        socket.write(`${line}\n`);
      } catch (error) {
        pending.delete(id);
        clearTimeout(entry.timer);
        reject(error);
      }
    });
  }

  function readJsonLines(socket, onMessage) {
    let buffer = '';
    socket.setEncoding('utf8');
    socket.on('data', (chunk) => {
      buffer += chunk;
      for (;;) {
        const newline = buffer.indexOf('\n');
        if (newline < 0) return;
        const line = buffer.slice(0, newline).trim();
        buffer = buffer.slice(newline + 1);
        if (line === '') continue;
        let message;
        try {
          message = JSON.parse(line);
        } catch {
          continue;
        }
        onMessage(message);
      }
    });
  }

  function scheduleRpcReconnect() {
    if (stopped || rpcReconnectTimer !== null) return;
    const delay = Math.min(maxMs, baseMs * (2 ** Math.min(rpcAttempt, 20)));
    rpcAttempt += 1;
    reconnects += 1;
    rpcReconnectTimer = setTimeout(() => {
      rpcReconnectTimer = null;
      if (!stopped) connectRpc();
    }, delay);
    rpcReconnectTimer.unref?.();
  }

  function scheduleEventsReconnect() {
    if (stopped || eventsReconnectTimer !== null) return;
    const delay = Math.min(maxMs, baseMs * (2 ** Math.min(eventsAttempt, 20)));
    eventsAttempt += 1;
    reconnects += 1;
    eventsReconnectTimer = setTimeout(() => {
      eventsReconnectTimer = null;
      if (!stopped) connectEvents();
    }, delay);
    eventsReconnectTimer.unref?.();
  }

  function failRpc(socket, error) {
    if (socket !== rpcSocket) return;
    const wasConnected = rpcConnected;
    rpcSocket = null;
    rpcConnecting = false;
    rpcConnected = false;
    rejectPending(rpcPending, error || makeError('herdr-core RPC connection closed', 'DISCONNECTED'));
    finishInitialRpc();
    try {
      socket.destroy();
    } catch {
      /* already gone */
    }
    if (wasConnected) notifyStatusChange('rpc_disconnected');
    scheduleRpcReconnect();
  }

  function failEvents(socket, error) {
    if (socket !== eventsSocket) return;
    const wasConnected = eventsConnected;
    eventsSocket = null;
    eventsConnecting = false;
    eventsConnected = false;
    eventSnapshotReady = false;
    seq = 0;
    rejectPending(eventsPending, error || makeError('herdr-core event connection closed', 'DISCONNECTED'));
    finishInitialEvents();
    try {
      socket.destroy();
    } catch {
      /* already gone */
    }
    if (wasConnected) notifyStatusChange('events_disconnected');
    scheduleEventsReconnect();
  }

  function connectRpc() {
    if (stopped || rpcSocket !== null || rpcConnecting) return;
    let socket;
    try {
      socket = createConnection({ path: resolvedSocketPath });
    } catch {
      finishInitialRpc();
      scheduleRpcReconnect();
      return;
    }
    rpcConnecting = true;
    rpcSocket = socket;
    readJsonLines(socket, (message) => {
      if (socket !== rpcSocket) return;
      settlePending(rpcPending, message);
    });
    socket.on('connect', () => {
      if (stopped || socket !== rpcSocket) return;
      rpcConnecting = false;
      requestOnSocket(socket, rpcPending, 'hello', {}, defaultTimeoutMs).then((result) => {
        if (stopped || socket !== rpcSocket) return result;
        rpcConnected = true;
        rpcAttempt = 0;
        finishInitialRpc();
        notifyStatusChange('rpc_connected');
        return result;
      }).catch((error) => {
        if (socket === rpcSocket) failRpc(socket, error);
      });
    });
    socket.on('error', (error) => {
      failRpc(socket, error);
    });
    socket.on('close', () => {
      failRpc(socket, makeError('herdr-core RPC connection closed', 'DISCONNECTED'));
    });
  }

  function applySnapshot(result) {
    const list = Array.isArray(result)
      ? result
      : (Array.isArray(result?.terminals) ? result.terminals : []);
    const next = new Map();
    for (const raw of list) {
      if (!isPlainObject(raw)) continue;
      const address = raw.address === null || raw.address === undefined ? null : String(raw.address);
      if (!address) continue;
      next.set(address, { ...raw });
    }
    terminals = next;
    const snapshotSeq = Number(result?.seq);
    seq = Number.isFinite(snapshotSeq) && snapshotSeq >= 0 ? snapshotSeq : 0;
    lastEventMs = Date.now();
    eventSnapshotReady = true;
  }

  function copyLifecycleFields(target, data) {
    const direct = ['reason', 'signal', 'finished_ms', 'finishedMs', 'exit_code', 'exitCode'];
    for (const key of direct) {
      if (data[key] !== undefined) target[key] = data[key];
    }
  }

  function applyEvent(params) {
    const eventSeq = Number(params.seq);
    if (Number.isFinite(eventSeq)) {
      if (eventSeq <= seq) return;
      seq = eventSeq;
    } else {
      seq += 1;
    }

    const type = typeof params.type === 'string' ? params.type : '';
    const data = isPlainObject(params.data) ? params.data : {};
    let record = null;
    let address = null;

    if (isPlainObject(params.terminal)) {
      record = params.terminal;
      if (params.terminal.address !== null && params.terminal.address !== undefined) {
        address = String(params.terminal.address);
      }
    } else if (typeof params.terminal === 'string' && params.terminal !== '') {
      address = params.terminal;
    }

    if (isPlainObject(data.record)) {
      record = data.record;
      if (address === null && data.record.address !== null && data.record.address !== undefined) {
        address = String(data.record.address);
      }
    }
    if (record === null && (type === 'created' || type === 'restarted')
      && data.address !== null && data.address !== undefined) {
      record = data;
    }
    if (address === null && data.address !== null && data.address !== undefined) {
      address = String(data.address);
    }
    if (address === null && typeof data.terminal === 'string' && data.terminal !== '') {
      address = data.terminal;
    }
    if (address === null && isPlainObject(data.terminal)
      && data.terminal.address !== null && data.terminal.address !== undefined) {
      address = String(data.terminal.address);
    }
    if (!address) return;

    const current = terminals.get(address);

    if (type === 'removed') {
      terminals.delete(address);
      return;
    }

    if (type === 'created' || type === 'restarted') {
      if (record !== null) {
        const merged = { ...(current || {}), ...record };
        merged.address = merged.address === null || merged.address === undefined ? address : String(merged.address);
        terminals.set(address, merged);
      } else if (current) {
        const merged = { ...current, state: 'live' };
        if (data.pid !== undefined) merged.pid = data.pid;
        copyLifecycleFields(merged, data);
        terminals.set(address, merged);
      }
      return;
    }

    const next = { ...(current || {}) };
    if (next.address === null || next.address === undefined) next.address = address;
    if (record !== null) Object.assign(next, record);

    if (type === 'finished' || type === 'lost' || type === 'exited') {
      if (type === 'finished') {
        next.state = 'finished';
      } else if (type === 'exited') {
        next.state = data.state || 'exited';
      } else if (next.state === null || next.state === undefined) {
        next.state = 'live';
      }
      copyLifecycleFields(next, data);
      terminals.set(address, next);
      return;
    }

    if (type === 'status') {
      if (data.status !== undefined) next.status = data.status;
      if (data.records !== undefined) next.records = data.records;
      if (data.reported !== undefined) next.reported = data.reported;
      const statusMs = data.status_ms !== undefined ? data.status_ms : data.statusMs;
      if (statusMs !== undefined) {
        next.status_ms = statusMs;
        next.statusMs = statusMs;
      }
      // I-254：增量 status 事件同步维护顶层 next.agent，供下游快照消费方即时识别新起/复活会话
      if (isPlainObject(data.status) && typeof data.status.app === 'string' && data.status.app.trim()) {
        next.agent = data.status.app.trim();
      } else if (data.status === null && typeof next.foreground?.name === 'string' && next.foreground.name.trim()) {
        next.agent = next.foreground.name.trim();
      }
    } else if (type === 'turn') {
      if (data.turn !== undefined) next.turn = data.turn;
      if (typeof data.state === 'string') {
        const status = isPlainObject(next.status) ? next.status : {};
        next.status = { ...status, state: data.state };
      }
    } else if (type === 'title') {
      if (data.title !== undefined) next.title = data.title;
    } else if (type === 'labels') {
      if (isPlainObject(data.labels)) next.labels = { ...data.labels };
      else if (data.labels === null) next.labels = {};
    } else if (type === 'size') {
      if (data.cols !== undefined) next.cols = data.cols;
      if (data.rows !== undefined) next.rows = data.rows;
      if (data.size !== undefined) next.size = data.size;
    } else if (type === 'foreground') {
      const foreground = isPlainObject(data.foreground)
        ? data.foreground
        : ((data.pid !== undefined || data.argv !== undefined || data.name !== undefined) ? data : null);
      next.foreground = params.data === null || foreground === null ? null : { ...foreground };
      delete next.fgPid;
      delete next.fgArgv;
      const fgName = typeof next.foreground?.name === 'string' ? next.foreground.name.trim() : '';
      const activeApp = isPlainObject(next.status) && typeof next.status.app === 'string' ? next.status.app.trim() : '';
      if (isInteractivePlainShellForeground(next.foreground)) {
        next.agent = fgName;
        next.status = null;
      } else if (fgName && !activeApp) {
        next.agent = fgName;
      }
    } else if (type === 'keep') {
      if (data.keep !== undefined) next.keep = Boolean(data.keep);
      else if (typeof data === 'boolean') next.keep = data;
    }

    terminals.set(address, next);
  }

  function handleNotification(message) {
    const method = typeof message?.method === 'string' ? message.method : '';
    const params = isPlainObject(message?.params) ? message.params : {};
    if (method === 'heartbeat') {
      lastEventMs = Date.now();
      return;
    }
    if (method === 'missed') {
      applySnapshot(params);
      lastEventMs = Date.now();
      emitEvent('missed', params);
      return;
    }
    if (method === 'event') {
      lastEventMs = Date.now();
      applyEvent(params);
      emitEvent('event', params);
    }
  }

  function connectEvents() {
    if (stopped || eventsSocket !== null || eventsConnecting) return;
    let socket;
    try {
      socket = createConnection({ path: resolvedSocketPath });
    } catch {
      finishInitialEvents();
      scheduleEventsReconnect();
      return;
    }
    eventsConnecting = true;
    eventsSocket = socket;
    readJsonLines(socket, (message) => {
      if (socket !== eventsSocket) return;
      if (settlePending(eventsPending, message)) return;
      if (typeof message?.method === 'string') handleNotification(message);
    });
    socket.on('connect', () => {
      if (stopped || socket !== eventsSocket) return;
      eventsConnecting = false;
      requestOnSocket(socket, eventsPending, 'hello', {}, defaultTimeoutMs)
        .then((helloResult) => {
          if (stopped || socket !== eventsSocket) return null;
          return requestOnSocket(socket, eventsPending, 'events.subscribe', {}, defaultTimeoutMs)
            .then((snapshot) => ({ helloResult, snapshot }));
        })
        .then((bundle) => {
          if (bundle === null || stopped || socket !== eventsSocket) return;
          applySnapshot(bundle.snapshot);
          eventsConnected = true;
          eventsAttempt = 0;
          finishInitialEvents();
          notifyStatusChange('events_connected');
        })
        .catch((error) => {
          if (socket === eventsSocket) failEvents(socket, error);
        });
    });
    socket.on('error', (error) => {
      failEvents(socket, error);
    });
    socket.on('close', () => {
      failEvents(socket, makeError('herdr-core event connection closed', 'DISCONNECTED'));
    });
  }

  function start() {
    if (started && !stopped) return startPromise || Promise.resolve();

    stopped = false;
    started = true;
    terminals = new Map();
    seq = 0;
    eventSnapshotReady = false;
    lastEventMs = 0;
    reconnects = 0;
    rpcAttempt = 0;
    eventsAttempt = 0;

    let remaining = 2;
    let resolveStart = null;
    startPromise = new Promise((resolve) => {
      resolveStart = resolve;
    });
    initialRpcDone = () => {
      remaining -= 1;
      if (remaining === 0) resolveStart();
    };
    initialEventsDone = () => {
      remaining -= 1;
      if (remaining === 0) resolveStart();
    };

    connectRpc();
    connectEvents();
    return startPromise;
  }

  function stop() {
    stopped = true;
    started = false;

    if (rpcReconnectTimer !== null) {
      clearTimeout(rpcReconnectTimer);
      rpcReconnectTimer = null;
    }
    if (eventsReconnectTimer !== null) {
      clearTimeout(eventsReconnectTimer);
      eventsReconnectTimer = null;
    }

    const rpc = rpcSocket;
    const events = eventsSocket;
    rpcSocket = null;
    eventsSocket = null;
    rpcConnecting = false;
    eventsConnecting = false;
    rpcConnected = false;
    eventsConnected = false;
    eventSnapshotReady = false;
    listeners.clear();

    rejectPending(rpcPending, makeError('herdr client is stopped', 'STOPPED'));
    rejectPending(eventsPending, makeError('herdr client is stopped', 'STOPPED'));

    for (const socket of [rpc, events]) {
      if (!socket) continue;
      try {
        socket.end();
      } catch {
        /* already gone */
      }
      try {
        socket.destroy();
      } catch {
        /* already gone */
      }
    }

    finishInitialRpc();
    finishInitialEvents();
    startPromise = null;
    notifyStatusChange('stopped');
    return Promise.resolve();
  }

  function call(method, params, timeoutMs) {
    if (stopped) return Promise.reject(makeError('herdr client is stopped', 'STOPPED'));
    if (!rpcSocket || !rpcConnected) {
      return Promise.reject(makeError('herdr-core RPC is not connected', 'NOT_CONNECTED'));
    }
    return requestOnSocket(rpcSocket, rpcPending, method, params ?? {}, effectiveTimeout(timeoutMs));
  }

  async function listTerminals({ all = false, fresh = false } = {}) {
    if (!fresh && eventSnapshotReady) {
      const list = [];
      for (const terminal of terminals.values()) {
        if (!all && terminal?.state !== 'live') continue;
        list.push(normalizeTerminal(terminal));
      }
      return { terminals: list, fromCache: true, seq };
    }

    const result = await call('terminal.list', { all: Boolean(all) });
    const list = Array.isArray(result)
      ? result
      : (Array.isArray(result?.terminals) ? result.terminals : []);
    return {
      terminals: list.map((terminal) => normalizeTerminal(terminal)),
      fromCache: false,
      seq,
    };
  }

  async function getTerminal(term, { fresh = false } = {}) {
    const target = term === null || term === undefined ? '' : String(term);
    if (target === '') return { terminal: null, fromCache: false };

    if (!fresh && eventSnapshotReady) {
      let firstMatch = null;
      for (const terminal of terminals.values()) {
        const address = terminal?.address === null || terminal?.address === undefined
          ? ''
          : String(terminal.address);
        const name = terminal?.name === null || terminal?.name === undefined
          ? ''
          : String(terminal.name);
        if (address === target || name === target) {
          if (terminal?.state === 'live') {
            return { terminal: normalizeTerminal(terminal), fromCache: true };
          }
          if (firstMatch === null) firstMatch = terminal;
        }
      }
      if (firstMatch !== null) {
        return { terminal: normalizeTerminal(firstMatch), fromCache: true };
      }
      return { terminal: null, fromCache: false };
    }

    try {
      const result = await call('terminal.get', { terminal: target });
      const raw = isPlainObject(result?.terminal) && result.terminal.address !== undefined
        ? result.terminal
        : result;
      if (!isPlainObject(raw)) return { terminal: null, fromCache: false };
      return { terminal: normalizeTerminal(raw), fromCache: false };
    } catch (error) {
      if (isNotFoundError(error)) return { terminal: null, fromCache: false };
      throw error;
    }
  }

  function isConnected() {
    return rpcConnected && eventsConnected;
  }

  function getHealth() {
    return { connected: isConnected(), ...getStats() };
  }

  /**
   * Subscribe to every event notification (`missed` / `event`).
   * Returns an idempotent unsubscribe function; a failing listener is
   * isolated from both the transport and the other listeners.
   */
  function subscribe(listener) {
    if (typeof listener !== 'function') {
      throw new TypeError('herdr client subscribe(listener) requires a function');
    }
    listeners.add(listener);
    let active = true;
    return function unsubscribe() {
      if (!active) return;
      active = false;
      listeners.delete(listener);
    };
  }

  /** Raw snapshot record for `address` or `name`, or null when not cached. */
  function getRawTerminal(term) {
    const target = term === null || term === undefined ? '' : String(term);
    if (target === '') return null;
    let firstMatch = null;
    for (const terminal of terminals.values()) {
      const address = terminal?.address === null || terminal?.address === undefined
        ? ''
        : String(terminal.address);
      const name = terminal?.name === null || terminal?.name === undefined
        ? ''
        : String(terminal.name);
      if ((address !== '' && address === target) || (name !== '' && name === target)) {
        if (terminal?.state === 'live') {
          return cloneRawTerminal(terminal);
        }
        if (firstMatch === null) firstMatch = terminal;
      }
    }
    return firstMatch === null ? null : cloneRawTerminal(firstMatch);
  }

  /** All raw snapshot records, defensively cloned. */
  function listRawTerminals() {
    return Array.from(terminals.values(), (terminal) => cloneRawTerminal(terminal));
  }

  return {
    start,
    stop,
    call,
    listTerminals,
    getTerminal,
    subscribe,
    getRawTerminal,
    listRawTerminals,
    getHealth,
    isConnected,
    getStats,
    socketPath: resolvedSocketPath,
  };
}

// ---------- Stage 134 S1a（T559）：一次性异步 RPC ----------
//
// socket 路径一律经本模块 `resolveHerdrSocketPath` 解析，调用方绝不硬编码 socket。
// 同步短命子进程 RPC 帮手归 `scripts/subcli/backends/herdr.mjs` 自行持有，
// 保持 `core/**` 严格零同步子进程 API（阶段 111 门禁）。

function resolveOneShotSocketPath(env, socketPath) {
  return socketPath === null || socketPath === undefined
    ? resolveHerdrSocketPath(env)
    : String(socketPath);
}

/**
 * One-shot async RPC: connect, `hello`, then a single method call.
 * Resolves with the JSON-RPC `result` (or null); rejects on transport or
 * RPC errors (`NOT_FOUND` code when herdr reports a missing terminal).
 */
export function herdrRpcOnce(method, params, { env = process.env, socketPath, timeoutMs = DEFAULT_RPC_TIMEOUT_MS } = {}) {
  const resolvedSocketPath = resolveOneShotSocketPath(env, socketPath);
  const limitMs = Math.max(1, Number(timeoutMs) || DEFAULT_RPC_TIMEOUT_MS);
  const methodName = String(method ?? '');
  return new Promise((resolve, reject) => {
    let settled = false;
    let timer = null;
    const finish = (fn, value) => {
      if (settled) return;
      settled = true;
      if (timer !== null) clearTimeout(timer);
      try { sock.destroy(); } catch { /* already gone */ }
      fn(value);
    };
    const sock = createConnection({ path: resolvedSocketPath });
    let buf = '';
    let sentMethod = false;
    timer = setTimeout(() => {
      finish(reject, makeError(`herdr-core ${methodName} timed out after ${limitMs}ms`, 'TIMEOUT'));
    }, limitMs);
    timer.unref?.();
    sock.setEncoding('utf8');
    sock.on('connect', () => {
      sock.write(`${JSON.stringify({ jsonrpc: '2.0', id: 1, method: 'hello', params: {} })}\n`);
    });
    sock.on('data', (chunk) => {
      buf += chunk;
      for (;;) {
        const nl = buf.indexOf('\n');
        if (nl < 0) return;
        const line = buf.slice(0, nl).trim();
        buf = buf.slice(nl + 1);
        if (!line) continue;
        let msg;
        try { msg = JSON.parse(line); } catch { continue; }
        if (msg.id === undefined || msg.id === null) continue;
        if (msg.error) {
          finish(reject, rpcErrorFromResponse(msg.error, methodName));
          return;
        }
        if (Number(msg.id) === 1) {
          if (!sentMethod) {
            sentMethod = true;
            sock.write(`${JSON.stringify({ jsonrpc: '2.0', id: 2, method: methodName, params: params ?? {} })}\n`);
          }
          continue;
        }
        finish(resolve, msg.result ?? null);
        return;
      }
    });
    sock.on('error', (error) => finish(reject, error));
  });
}
