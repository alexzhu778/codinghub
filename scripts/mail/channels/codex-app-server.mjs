// 邮局通道：codex-app-server（硬通道，不接受 raw-command）。
// 一席位一 app-server：courier 自起实例，席位 TUI 用 --remote 连同一进程，本模块经同一端点说 JSON-RPC。
// 传输：unix://<socket>（WebSocket over UDS）或 ws://host:port。
// 送达回执 = turn/start 返回 turnId；该席位上一轮未收到 turn/completed 前拒绝投下一封。

import { chmodSync, mkdirSync, statSync } from 'node:fs';
import { tmpdir } from 'node:os';
import { join } from 'node:path';
import { WsUds } from './assets/ws-uds.mjs';

const LAUNCH_PATHS = new Set(['panel', 'revive', 'rotate']);
const CONTROL_PARAM_KEYS = new Set([
  'support',
  'endpoint',
  'appServerUrl',
  'seatKey',
  'threadId',
  'projectRoot',
]);

export const meta = {
  name: 'codex-app-server',
  needs: [],
  params: {
    enabled: { type: 'boolean', default: true },
    ackTimeoutMs: { type: 'number', min: 100, max: 30000, default: 1000 },
    visibleTimeoutMs: { type: 'number', min: 500, max: 60000, default: 5000 },
    connectTimeoutMs: { type: 'number', min: 200, max: 30000, default: 3000 },
    idleTimeoutMs: { type: 'number', min: 500, max: 300000, default: 90000 },
    socketDir: { type: 'string', default: '' },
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

/** 严格校验通道参数：类型错 / 越界 / 未知键一律报错，不静默回落默认值。 */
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

function termOf(member) {
  const value = member?.hcTerm ?? member?.terminal;
  return typeof value === 'string' && value.trim().length > 0 ? value.trim() : null;
}

/**
 * 纯函数：从启动 argv（数组或空白分隔字符串）提取 `--remote <uri>` / `--remote=<uri>`。
 * codex-pane-launch.sh 用 `--remote` 把 TUI 接到席位私有 app-server socket 上。
 */
export function extractRemoteFromArgv(argv) {
  let list;
  if (Array.isArray(argv)) list = argv.map((item) => String(item));
  else if (typeof argv === 'string') list = argv.split(/\s+/).filter((item) => item.length > 0);
  else return null;
  for (let i = 0; i < list.length; i += 1) {
    const arg = list[i];
    if (arg === '--remote') {
      const value = list[i + 1];
      return typeof value === 'string' && value.trim().length > 0 ? value.trim() : null;
    }
    if (arg.startsWith('--remote=')) {
      const value = arg.slice('--remote='.length).trim();
      if (value.length > 0) return value;
    }
  }
  return null;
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

function safeSeatKey(value) {
  const cleaned = String(value ?? '')
    .trim()
    .replace(/[^A-Za-z0-9._-]+/g, '_')
    .replace(/^\.+/, '_')
    .replace(/\.{2,}/g, '_');
  return cleaned.length > 0 ? cleaned : 'default';
}

function firstString(...values) {
  for (const value of values) {
    if (typeof value === 'string' && value.trim().length > 0) return value.trim();
  }
  return null;
}

function socketRoot(params) {
  if (typeof params?.socketDir === 'string' && params.socketDir.trim().length > 0) {
    return params.socketDir;
  }
  const xdg = process.env.XDG_RUNTIME_DIR;
  if (typeof xdg === 'string' && xdg.trim().length > 0) {
    return join(xdg, 'codinghub-codex-rpc');
  }
  const uid = typeof process.getuid === 'function' ? process.getuid() : 'user';
  return join(tmpdir(), `codinghub-codex-rpc-${uid}`);
}

function normalizeEndpoint(raw) {
  if (typeof raw !== 'string') return null;
  const value = raw.trim();
  if (value.length === 0) return null;
  if (/^(?:unix|ws|wss):\/\//.test(value)) return value;
  if (value.startsWith('/')) return `unix://${value}`;
  return `ws://${value}`;
}

/** 解析席位端点与线程 id（member 优先，ctx 兜底，runtime params 可覆盖）。 */
function resolveTarget(ctx, member, payload, params, discoveredEndpoint = null) {
  const seatKey = safeSeatKey(
    params.seatKey ??
      seatOf(member) ??
      (typeof ctx?.seat === 'string' ? ctx.seat : null) ??
      'default',
  );
  const explicitEndpoint = firstString(
    member?.appServerUrl,
    member?.codexAppServerUrl,
    ctx?.appServerUrl,
    ctx?.codexAppServerUrl,
    params.endpoint,
    params.appServerUrl,
    extractRemoteFromArgv(member?.fgArgv),
    extractRemoteFromArgv(ctx?.fgArgv),
  );
  const resolvedExplicit = normalizeEndpoint(explicitEndpoint);
  const resolvedDiscovered = resolvedExplicit ? null : normalizeEndpoint(discoveredEndpoint);
  const endpoint =
    resolvedExplicit ??
    resolvedDiscovered ??
    normalizeEndpoint(join(socketRoot(params), `${seatKey}.sock`));
  const threadId = firstString(
    payload?.threadId,
    params.threadId,
    member?.threadId,
    member?.codexThreadId,
    member?.sessionId,
    member?.nativeId,
    ctx?.threadId,
  );
  return {
    seatKey,
    endpoint,
    threadId,
    endpointSource: resolvedExplicit ? 'explicit' : resolvedDiscovered ? 'hc' : 'default',
    hcTerm: termOf(member),
    key: `${endpoint}#${seatKey}`,
  };
}

const HC_DISCOVERY_TIMEOUT_MS = 15000;

/** 真实运行时兜底：席位只带 hcTerm 时从 `hc get <term> --json` 的 foreground.argv 找 `--remote`。 */
async function discoverEndpointViaHc(ctx, member) {
  const term = termOf(member);
  if (!term) return null;
  const runner = hcRunnerOf(ctx);
  if (!runner) return null;
  let info;
  try {
    const res = await runner(['get', term, '--json'], HC_DISCOVERY_TIMEOUT_MS);
    if (!res || res.error || res.ok === false) return null;
    if (typeof res.status === 'number' && res.status !== 0) return null;
    info = JSON.parse(String(res.out ?? ''));
  } catch {
    return null;
  }
  if (!info || typeof info !== 'object' || info.error) return null;
  const remote = extractRemoteFromArgv(info.foreground?.argv);
  return remote ? normalizeEndpoint(remote) : null;
}

/** 异步解析目标：无显式端点时按 hc 前台 argv 的 --remote 发现真实 app-server socket（失败静默回默认）。 */
async function resolveTargetAsync(ctx, member, payload, params) {
  const target = resolveTarget(ctx, member, payload, params);
  if (target.endpointSource !== 'default') return target;
  const discovered = await discoverEndpointViaHc(ctx, member);
  if (!discovered) return target;
  return resolveTarget(ctx, member, payload, params, discovered);
}

/** 从 thread/list 取最近活跃 thread.id（app-server 不支持 / 出错时返回 null，不影响调用方原语义）。 */
async function discoverLatestThreadId(rpc, params) {
  let response;
  try {
    response = await rpc.call('thread/list', {}, params.ackTimeoutMs);
  } catch {
    return null;
  }
  if (response?.error) return null;
  const raw = response?.result;
  const list = Array.isArray(raw?.threads) ? raw.threads : Array.isArray(raw?.data) ? raw.data : [];
  let best = null;
  for (const item of list) {
    const id = firstString(item?.id, item?.threadId, item?.thread?.id);
    if (!id) continue;
    const ts = Number(item?.updatedAt ?? item?.updated_at ?? item?.createdAt ?? item?.created_at ?? 0);
    const weight = Number.isFinite(ts) ? ts : 0;
    if (!best || weight > best.weight) best = { id, weight };
  }
  return best?.id ?? null;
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

function formatError(error) {
  if (error === null || error === undefined) return 'unknown';
  if (typeof error === 'string') return error;
  if (typeof error === 'object') {
    const parts = [error.code, error.message].filter((part) => part !== undefined && part !== null && part !== '');
    if (parts.length > 0) return parts.join(':');
  }
  try {
    return JSON.stringify(error).slice(0, 200);
  } catch {
    return String(error);
  }
}

function isThreadNotLoaded(error) {
  let text;
  try {
    text = JSON.stringify(error);
  } catch {
    text = String(error);
  }
  if (/notLoaded|not loaded|thread not found/i.test(text)) return true;
  return Number(error?.code) === -32600 && /thread/i.test(String(error?.message ?? ''));
}

// ── JSON-RPC over WebSocket ────────────────────────────────────────────────

function openTransport(endpoint, onText, timeoutMs) {
  if (endpoint.startsWith('unix://')) {
    const ws = new WsUds(endpoint.slice('unix://'.length));
    ws.onframe = onText;
    return {
      ready: ws.connect(timeoutMs),
      send: (text) => ws.sendText(text),
      close: () => ws.close(),
    };
  }
  if (endpoint.startsWith('ws://') || endpoint.startsWith('wss://')) {
    if (typeof WebSocket !== 'function') throw new Error('websocket_unavailable');
    const ws = new WebSocket(endpoint);
    const ready = new Promise((resolve, reject) => {
      const timer = setTimeout(() => {
        try {
          ws.close();
        } catch {
          /* 已关闭 */
        }
        reject(new Error('ws_connect_timeout'));
      }, timeoutMs);
      ws.onopen = () => {
        clearTimeout(timer);
        resolve();
      };
      ws.onerror = () => {
        clearTimeout(timer);
        reject(new Error('ws_connect_error'));
      };
      ws.onclose = () => {
        clearTimeout(timer);
        reject(new Error('ws_connect_closed'));
      };
    });
    ws.onmessage = (event) => {
      onText(typeof event.data === 'string' ? event.data : String(event.data));
    };
    return {
      ready,
      send: (text) => ws.send(text),
      close: () => {
        try {
          ws.close();
        } catch {
          /* 已关闭 */
        }
      },
    };
  }
  throw new Error(`unsupported_endpoint:${endpoint}`);
}

class Rpc {
  constructor(endpoint) {
    this.endpoint = endpoint;
    this.transport = null;
    this.nextId = 0;
    this.pending = new Map();
    this.listeners = new Set();
    this.closed = false;
  }

  async connect(timeoutMs) {
    this.transport = openTransport(this.endpoint, (text) => this._onText(text), timeoutMs);
    await this.transport.ready;
  }

  _onText(text) {
    let message;
    try {
      message = JSON.parse(text);
    } catch {
      return;
    }
    if (message?.id !== undefined && message?.id !== null && this.pending.has(message.id)) {
      const pending = this.pending.get(message.id);
      this.pending.delete(message.id);
      pending.resolve(message);
      return;
    }
    for (const listener of this.listeners) {
      try {
        listener(message);
      } catch {
        /* 单个监听器异常不影响其它监听器 */
      }
    }
  }

  call(method, params, timeoutMs) {
    if (this.closed) return Promise.reject(new Error('rpc_closed'));
    const id = ++this.nextId;
    return new Promise((resolve, reject) => {
      const timer = setTimeout(() => {
        this.pending.delete(id);
        reject(new Error(`rpc_timeout:${method}`));
      }, timeoutMs);
      this.pending.set(id, {
        resolve: (message) => {
          clearTimeout(timer);
          resolve(message);
        },
        reject: (err) => {
          clearTimeout(timer);
          reject(err);
        },
      });
      try {
        this.transport.send(JSON.stringify({ jsonrpc: '2.0', id, method, params }));
      } catch (err) {
        clearTimeout(timer);
        this.pending.delete(id);
        reject(err);
      }
    });
  }

  notify(method, params) {
    if (this.closed) return;
    try {
      this.transport.send(JSON.stringify({ jsonrpc: '2.0', method, params }));
    } catch {
      /* 通知丢失不致命；重要请求有超时兜底 */
    }
  }

  onNote(listener) {
    this.listeners.add(listener);
    return () => this.listeners.delete(listener);
  }

  close() {
    if (this.closed) return;
    this.closed = true;
    for (const pending of this.pending.values()) {
      try {
        pending.reject(new Error('rpc_closed'));
      } catch {
        /* 忽略 */
      }
    }
    this.pending.clear();
    try {
      this.transport?.close();
    } catch {
      /* 已关闭 */
    }
  }
}

async function openRpc(endpoint, params) {
  const rpc = new Rpc(endpoint);
  try {
    await rpc.connect(params.connectTimeoutMs);
    const init = await rpc.call(
      'initialize',
      {
        clientInfo: { name: 'codinghub-mail', title: 'CodingHub mail courier', version: '1' },
        capabilities: { experimentalApi: true },
      },
      params.connectTimeoutMs,
    );
    if (init?.error) throw new Error(`initialize_failed:${formatError(init.error)}`);
    rpc.notify('initialized', {});
    return rpc;
  } catch (err) {
    rpc.close();
    throw err;
  }
}

// ── 在途 turn 状态（一席位一 app-server，未 turn/completed 不投下一封）────────

const inFlight = new Map();

function readCtxInFlight(ctx, target) {
  const bag = ctx?.inFlightTurns;
  if (!bag) return null;
  const keys = [target.key, target.seatKey, target.threadId, `${target.endpoint}#${target.threadId}`];
  for (const key of keys) {
    if (!key) continue;
    let value;
    if (bag instanceof Map) {
      if (!bag.has(key)) continue;
      value = bag.get(key);
    } else if (typeof bag === 'object' && key in bag) {
      value = bag[key];
    } else {
      continue;
    }
    if (!value) continue;
    if (value === true) return { turnId: null };
    if (typeof value === 'object') {
      if (value.inFlight === false || value.idle === true || value.status === 'idle') continue;
      return value;
    }
  }
  return null;
}

function getInFlight(ctx, target) {
  return inFlight.get(target.key) ?? readCtxInFlight(ctx, target);
}

function setInFlight(ctx, target, record) {
  inFlight.set(target.key, record);
  const bag = ctx?.inFlightTurns;
  if (!bag) return;
  try {
    if (bag instanceof Map) bag.set(target.key, record);
    else if (typeof bag === 'object') bag[target.key] = record;
  } catch {
    /* ctx 状态只读时忽略 */
  }
}

function clearInFlight(ctx, target) {
  inFlight.delete(target.key);
  const bag = ctx?.inFlightTurns;
  if (!bag) return;
  const keys = [target.key, target.seatKey, target.threadId, `${target.endpoint}#${target.threadId}`];
  try {
    if (bag instanceof Map) {
      for (const key of keys) if (key) bag.delete(key);
    } else if (typeof bag === 'object') {
      for (const key of keys) if (key) delete bag[key];
    }
  } catch {
    /* 忽略 */
  }
}

/** 仅供单测隔离全局在途状态。 */
export function resetInFlightState() {
  inFlight.clear();
}

function assertLaunchPath(launchPath) {
  if (!LAUNCH_PATHS.has(launchPath)) {
    throw new Error(`invalid_launch_path:${launchPath}`);
  }
}

// ── 通道接口 ───────────────────────────────────────────────────────────────

/**
 * probe：连接席位端点，initialize 带 experimentalApi 并等 initialized 握手。
 * 通过返回 { ok: true, connectMs, endpoint }；失败返回 { ok: false, reason }。
 */
export async function probe(ctx, member, params = {}) {
  const validated = validateParams(params);
  if (!validated.ok) return { ok: false, reason: 'invalid_params', errors: validated.errors };
  const p = validated.params;
  if (!p.enabled) return { ok: false, reason: 'disabled' };

  const target = await resolveTargetAsync(ctx, member, null, p);
  const startedAt = Date.now();
  let rpc;
  try {
    rpc = await openRpc(target.endpoint, p);
  } catch (err) {
    return { ok: false, reason: String(err?.message ?? err), endpoint: target.endpoint };
  }
  try {
    return { ok: true, connectMs: Date.now() - startedAt, endpoint: target.endpoint };
  } finally {
    rpc.close();
  }
}

async function attemptTurnStart(rpc, target, text, ackTimeoutMs) {
  try {
    const response = await rpc.call(
      'turn/start',
      { threadId: target.threadId, input: [{ type: 'text', text }] },
      ackTimeoutMs,
    );
    return { response };
  } catch (err) {
    return { transportError: err };
  }
}

/**
 * deliver：turn/start 投信；notLoaded 先 thread/resume 再重试。
 * queued = 拿到 turnId；rejected = 确定没进去；unknown = 写出但判败时限内无回执。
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

  let target = await resolveTargetAsync(ctx, member, payload, p);
  let rpc = null;
  if (!target.threadId) {
    // 可选容错：仅在 live endpoint（hc 发现）/ 注入 hcAsync 场景先连 RPC 走 thread/list；
    // 单测显式空 threadId 且无 live 上下文时保持原 missing_thread_id 语义。
    if (target.endpointSource !== 'hc' && typeof ctx?.hcAsync !== 'function') {
      return { outcome: 'rejected', reason: 'missing_thread_id', endpoint: target.endpoint };
    }
    try {
      rpc = await openRpc(target.endpoint, p);
    } catch {
      return { outcome: 'rejected', reason: 'missing_thread_id', endpoint: target.endpoint };
    }
    const discoveredThread = await discoverLatestThreadId(rpc, p);
    if (!discoveredThread) {
      rpc.close();
      return { outcome: 'rejected', reason: 'missing_thread_id', endpoint: target.endpoint };
    }
    target = { ...target, threadId: discoveredThread };
  }
  const flight = getInFlight(ctx, target);
  if (flight) {
    if (rpc) rpc.close();
    return {
      outcome: 'rejected',
      reason: 'turn_in_flight',
      receipt: { turnId: flight.turnId ?? null, threadId: target.threadId },
    };
  }

  if (!rpc) {
    try {
      rpc = await openRpc(target.endpoint, p);
    } catch (err) {
      return { outcome: 'rejected', reason: `connect_failed:${String(err?.message ?? err)}` };
    }
  }

  const startedAt = Date.now();
  try {
    let { response, transportError } = await attemptTurnStart(rpc, target, payload.text, p.ackTimeoutMs);
    if (transportError) {
      if (/^rpc_timeout:/.test(String(transportError?.message ?? ''))) {
        return { outcome: 'unknown', reason: 'ack_timeout', receipt: { threadId: target.threadId } };
      }
      return {
        outcome: 'unknown',
        reason: `ack_lost:${String(transportError?.message ?? transportError)}`,
        receipt: { threadId: target.threadId },
      };
    }

    if (response?.error && isThreadNotLoaded(response.error)) {
      let resume;
      try {
        resume = await rpc.call('thread/resume', { threadId: target.threadId }, p.ackTimeoutMs);
      } catch (err) {
        const reason = /^rpc_timeout:/.test(String(err?.message ?? '')) ? 'resume_timeout' : `resume_failed:${String(err?.message ?? err)}`;
        return { outcome: 'rejected', reason };
      }
      if (resume?.error) {
        return { outcome: 'rejected', reason: `resume_failed:${formatError(resume.error)}` };
      }
      ({ response, transportError } = await attemptTurnStart(rpc, target, payload.text, p.ackTimeoutMs));
      if (transportError) {
        if (/^rpc_timeout:/.test(String(transportError?.message ?? ''))) {
          return { outcome: 'unknown', reason: 'ack_timeout', receipt: { threadId: target.threadId } };
        }
        return {
          outcome: 'unknown',
          reason: `ack_lost:${String(transportError?.message ?? transportError)}`,
          receipt: { threadId: target.threadId },
        };
      }
    }

    if (response?.error) {
      return { outcome: 'rejected', reason: `rpc_error:${formatError(response.error)}` };
    }
    const turnId =
      response?.result?.turn?.id ?? response?.result?.turnId ?? response?.result?.id ?? null;
    if (turnId === null || turnId === undefined || String(turnId).length === 0) {
      return { outcome: 'rejected', reason: 'missing_turn_id' };
    }
    const ackMs = Date.now() - startedAt;
    const steered = Boolean(
      response?.result?.turn?.steeredToTurnId ?? response?.result?.steeredToTurnId ?? response?.result?.steered,
    );
    setInFlight(ctx, target, {
      turnId: String(turnId),
      threadId: target.threadId,
      endpoint: target.endpoint,
      startedAt: Date.now(),
    });
    return { outcome: 'queued', receipt: { turnId: String(turnId), ackMs, steered } };
  } finally {
    rpc.close();
  }
}

// 进行态 turn 状态集合；其余非空状态一律视为终态（completed / failed / interrupted / cancelled …）。
const ACTIVE_TURN_STATUSES = new Set(['inProgress', 'in_progress', 'running', 'pending']);

function turnStatusOf(turn) {
  const status = turn?.status;
  if (typeof status === 'string') return status;
  if (status && typeof status === 'object') {
    const text = status.type ?? status.status ?? status.state;
    if (typeof text === 'string') return text;
  }
  return null;
}

function isTerminalTurnStatus(status) {
  if (typeof status !== 'string' || status.trim().length === 0) return false;
  return !ACTIVE_TURN_STATUSES.has(status.trim());
}

/**
 * idle：等该席位匹配 threadId 的 turn/completed 通知，收到后清除在途标记。
 * 同时（target 或 flight 记录带 threadId 时）以 thread/read 轮询兜底：真实 app-server 下 turn/start 用的 WS 已关闭，
 * 新 WS 可能漏掉早已结束的 turn/completed，靠 thread 状态确认真实终态。
 * 无在途 turn 时直接返回 idle；有在途但超时返回 idle: false。
 */
export async function idle(ctx, member, params = {}) {
  const validated = validateParams(params);
  if (!validated.ok) {
    return { idle: false, source: 'codex-app-server:invalid_params', errors: validated.errors };
  }
  const p = validated.params;
  const target = await resolveTargetAsync(ctx, member, null, p);
  const flight = getInFlight(ctx, target);
  if (!flight) {
    if (!target.threadId) return { idle: false, source: 'codex-app-server:missing_thread_id' };
    return { idle: true, source: 'codex-app-server:no-in-flight', status: null };
  }
  // deliver() 对未显式携带 threadId 的席位会经 thread/list 自动发现，且只记在 flight.threadId；
  // idle 重新解析的 target 无 payload，threadId 仍为 null。合并后统一用 effectiveThreadId 匹配与轮询。
  const effectiveThreadId = target.threadId ?? flight.threadId ?? null;

  let rpc;
  try {
    rpc = await openRpc(target.endpoint, p);
  } catch (err) {
    return {
      idle: false,
      source: 'codex-app-server:connect_failed',
      reason: String(err?.message ?? err),
    };
  }

  return new Promise((resolve) => {
    let settled = false;
    let pollTimer = null;
    let polling = false;
    const finish = (result) => {
      if (settled) return;
      settled = true;
      clearTimeout(timer);
      if (pollTimer !== null) {
        clearInterval(pollTimer);
        pollTimer = null;
      }
      rpc.close();
      resolve(result);
    };
    const timer = setTimeout(() => {
      finish({ idle: false, source: 'codex-app-server:timeout' });
    }, p.idleTimeoutMs);
    rpc.onNote((message) => {
      if (message?.method !== 'turn/completed') return;
      const completedThread = message?.params?.threadId;
      if (completedThread && effectiveThreadId && completedThread !== effectiveThreadId) return;
      clearInFlight(ctx, target);
      finish({
        idle: true,
        source: 'codex-app-server:turn/completed',
        status: message?.params?.turn?.status ?? null,
      });
    });

    // 轮询兜底：立即查一次，之后每 400ms 一次；单次超时 min(ackTimeoutMs, 2000)。
    // 服务端不支持 thread/read（RPC 错误）或传输错误时静默停轮询，仍继续等 turn/completed。
    if (effectiveThreadId) {
      const pollTimeoutMs = Math.min(p.ackTimeoutMs, 2000);
      const stopPolling = () => {
        if (pollTimer !== null) {
          clearInterval(pollTimer);
          pollTimer = null;
        }
      };
      const pollOnce = async () => {
        if (settled || !effectiveThreadId) return;
        if (polling) return;
        polling = true;
        let response;
        try {
          response = await rpc.call(
            'thread/read',
            { threadId: effectiveThreadId, includeTurns: true },
            pollTimeoutMs,
          );
        } catch {
          stopPolling();
          return;
        } finally {
          polling = false;
        }
        if (settled) return;
        if (response?.error) {
          stopPolling();
          return;
        }
        const thread = response?.result?.thread ?? response?.result;
        if (!thread || typeof thread !== 'object') return;
        const turns = Array.isArray(thread.turns) ? thread.turns : [];
        const wantedTurnId =
          flight.turnId === undefined || flight.turnId === null ? null : String(flight.turnId);
        let current = null;
        for (const turn of turns) {
          const id = turn?.id ?? turn?.turnId;
          if (id === undefined || id === null) continue;
          if (wantedTurnId !== null && String(id) === wantedTurnId) {
            current = turn;
            break;
          }
        }
        if (current) {
          const status = turnStatusOf(current);
          if (isTerminalTurnStatus(status)) {
            clearInFlight(ctx, target);
            finish({ idle: true, source: 'codex-app-server:thread/read', status });
            return;
          }
        }
        if (thread?.status?.type === 'idle') {
          const hasActiveTurn = turns.some((turn) => {
            const status = turnStatusOf(turn);
            return typeof status === 'string' && ACTIVE_TURN_STATUSES.has(status.trim());
          });
          if (!hasActiveTurn) {
            clearInFlight(ctx, target);
            finish({ idle: true, source: 'codex-app-server:thread/read', status: 'idle' });
          }
        }
      };
      const pump = () => {
        void pollOnce().catch(() => {
          /* 轮询异常静默：主路径 turn/completed 与 idleTimeoutMs 仍然生效 */
        });
      };
      pump();
      if (!settled) pollTimer = setInterval(pump, 400);
    }
  });
}

/**
 * inject：三条启动路径注入 --remote 端点与环境变量。
 * 每席位私有 0700 socket 目录（socketDir 为空时落 $XDG_RUNTIME_DIR/codinghub-codex-rpc）。
 */
export function inject(engine, launchPath, params = {}) {
  assertLaunchPath(launchPath);
  const validated = validateParams(params);
  if (!validated.ok) throw new Error(`invalid_params:${validated.errors.join('; ')}`);
  const p = validated.params;

  const engineSeat = typeof engine === 'string' ? engine : engine?.seat ?? engine?.name ?? null;
  const seatKey = safeSeatKey(p.seatKey ?? engineSeat);
  const explicitEndpoint = normalizeEndpoint(firstString(p.endpoint, p.appServerUrl));
  let endpoint = explicitEndpoint;
  if (!endpoint) {
    const dir = socketRoot(p);
    ensurePrivateDir(dir);
    endpoint = `unix://${join(dir, `${seatKey}.sock`)}`;
  }

  return {
    argv: ['--remote', endpoint],
    env: { CODINGHUB_CODEX_APP_SERVER_URL: endpoint },
    files: [],
  };
}
