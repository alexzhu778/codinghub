// 邮局通道：opencode-http（硬通道，只做投信，不接受 raw-command）。
//
// 适用 opencode 共享服务：从 service.json 发现端口与口令 →
// `Authorization: Basic base64("<username>:<password>")` → `POST /api/session/:id/prompt`。
// 空闲判据用 `GET /api/event` 的 SSE `session.idle` 事件（090 R7 / 091 Q3 实测）。
//
// 安全约束（D-048）：opencode 共享服务口令在 service.json 明文。本模块只读该文件，
// 口令绝不写入任何返回值错误消息、日志或异常文本；对外只暴露 reason 枚举。
//
// service.json 发现顺序：
//   1) params.serviceJsonPath 显式指定；
//   2) `${XDG_STATE_HOME || ~/.local/state}/opencode/service.json`。

import { readFileSync } from 'node:fs';
import { homedir } from 'node:os';
import { join, resolve as resolvePath } from 'node:path';

const CONTROL_PARAM_KEYS = new Set(['support', 'seatKey', 'projectRoot']);

export const meta = {
  name: 'opencode-http',
  needs: [],
  params: {
    enabled: { type: 'boolean', default: true },
    ackTimeoutMs: { type: 'number', min: 200, max: 30000, default: 8000 },
    followupAckTimeoutMs: { type: 'number', min: 100, max: 30000, default: 1000 },
    visibleTimeoutMs: { type: 'number', min: 500, max: 60000, default: 5000 },
    idleTimeoutMs: { type: 'number', min: 500, max: 300000, default: 30000 },
    serviceJsonPath: { type: 'string', default: '' },
    username: { type: 'string', default: 'opencode' },
    // 可选：形如 "provider/model"（拆分后按 { providerID, modelID } 附在请求体）。
    model: { type: 'string', default: '' },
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

function trimTrailingSlash(url) {
  return String(url).replace(/\/+$/, '');
}

/** 解析 service.json 路径（显式 serviceJsonPath 优先，否则 XDG_STATE_HOME / ~/.local/state）。 */
export function resolveServicePath(params = {}) {
  const explicit = typeof params.serviceJsonPath === 'string' ? params.serviceJsonPath.trim() : '';
  if (explicit.length > 0) return resolvePath(explicit);
  const stateHome = typeof process.env.XDG_STATE_HOME === 'string' && process.env.XDG_STATE_HOME.trim().length > 0
    ? process.env.XDG_STATE_HOME.trim()
    : join(homedir(), '.local', 'state');
  return join(stateHome, 'opencode', 'service.json');
}

/**
 * 只读 service.json。
 * 成功：{ ok: true, path, url, password, version, pid, id }；
 * 失败：{ ok: false, reason, path } —— reason 只给枚举，绝不回显文件内容或口令。
 */
export function readServiceJson(servicePath) {
  const file = resolvePath(String(servicePath ?? ''));
  let text;
  try {
    text = readFileSync(file, 'utf8');
  } catch {
    return { ok: false, reason: 'service_json_missing', path: file };
  }
  let data;
  try {
    data = JSON.parse(text);
  } catch {
    return { ok: false, reason: 'service_json_invalid', path: file };
  }
  if (data === null || typeof data !== 'object' || Array.isArray(data)) {
    return { ok: false, reason: 'service_json_invalid', path: file };
  }
  const url = typeof data.url === 'string' ? trimTrailingSlash(data.url.trim()) : '';
  const password = typeof data.password === 'string' ? data.password : '';
  if (url.length === 0 || password.length === 0) {
    return { ok: false, reason: 'service_json_incomplete', path: file };
  }
  return {
    ok: true,
    path: file,
    url,
    password,
    version: typeof data.version === 'string' ? data.version : null,
    pid: Number.isInteger(data.pid) ? data.pid : null,
    id: typeof data.id === 'string' ? data.id : null,
  };
}

function basicAuthHeader(username, password) {
  return `Basic ${Buffer.from(`${username}:${password}`, 'utf8').toString('base64')}`;
}

function isAbortError(err) {
  return err?.name === 'AbortError' || err?.code === 'ABORT_ERR';
}

function sessionIdOf(member) {
  const candidates = [member?.nativeId, member?.sessionId];
  for (const value of candidates) {
    if (typeof value === 'string' && value.trim().length > 0) return value.trim();
    if (typeof value === 'number' && Number.isFinite(value)) return String(value);
  }
  return null;
}

function buildPromptBody(p, text) {
  const body = { text };
  const model = typeof p.model === 'string' ? p.model.trim() : '';
  if (model.length > 0) {
    const slash = model.indexOf('/');
    if (slash > 0 && slash < model.length - 1) {
      body.model = { providerID: model.slice(0, slash), modelID: model.slice(slash + 1) };
    } else {
      body.model = { modelID: model };
    }
  }
  return body;
}

async function readResponseData(res) {
  let text = '';
  try {
    text = await res.text();
  } catch {
    return null;
  }
  if (text.trim().length === 0) return null;
  try {
    const value = JSON.parse(text);
    return value && typeof value === 'object' ? value : null;
  } catch {
    return null;
  }
}

/** 事件体里的会话 ID 兼容：properties.sessionID / sessionID / payload.id / payload.sessionID。 */
function eventSessionIds(data) {
  const ids = [];
  const push = (value) => {
    if (typeof value === 'string' && value.trim().length > 0) ids.push(value.trim());
    else if (typeof value === 'number' && Number.isFinite(value)) ids.push(String(value));
  };
  push(data?.properties?.sessionID);
  push(data?.properties?.sessionId);
  push(data?.sessionID);
  push(data?.sessionId);
  push(data?.payload?.id);
  push(data?.payload?.sessionID);
  push(data?.payload?.sessionId);
  return ids;
}

/** 解析一个 SSE 事件块；命中目标 session.idle 返回 true。 */
function sseBlockMatches(block, sessionId) {
  if (typeof block !== 'string' || block.trim().length === 0) return false;
  let eventName = '';
  const dataLines = [];
  for (const rawLine of block.split('\n')) {
    const line = rawLine.endsWith('\r') ? rawLine.slice(0, -1) : rawLine;
    if (line.startsWith(':')) continue;
    if (line.startsWith('event:')) eventName = line.slice('event:'.length).trim();
    else if (line.startsWith('data:')) dataLines.push(line.slice('data:'.length).replace(/^ /, ''));
  }
  let data = null;
  const rawData = dataLines.join('\n');
  if (rawData.trim().length > 0) {
    try {
      data = JSON.parse(rawData);
    } catch {
      data = null;
    }
  }
  const fromData = typeof data?.type === 'string' ? data.type : typeof data?.event === 'string' ? data.event : '';
  const typeCandidates = [eventName, fromData]
    .map((entry) => String(entry ?? '').toLowerCase())
    .filter((entry) => entry.length > 0);
  const isIdleEvent = typeCandidates.some((entry) => entry === 'session.idle' || entry.endsWith('.session.idle'));
  if (!isIdleEvent) return false;
  const ids = eventSessionIds(data);
  if (ids.length === 0) return false;
  return ids.includes(String(sessionId));
}

/**
 * probe：service.json 可读 + Basic 鉴权请求 `/api/config` 成功。
 * 失败 reason 只给枚举：service_json_missing / service_json_invalid / service_json_incomplete /
 * unauthorized / http_<status> / probe_timeout / connect_failed。口令绝不出现在返回值中。
 */
export async function probe(ctx, member, params = {}) {
  const validated = validateParams(params);
  if (!validated.ok) return { ok: false, reason: 'invalid_params', errors: validated.errors };
  const p = validated.params;
  if (!p.enabled) return { ok: false, reason: 'disabled' };

  const service = readServiceJson(resolveServicePath(p));
  if (!service.ok) return { ok: false, reason: service.reason, serviceJsonPath: service.path };

  const controller = new AbortController();
  const timer = setTimeout(() => controller.abort(), p.ackTimeoutMs);
  try {
    const res = await fetch(`${service.url}/api/config`, {
      method: 'GET',
      headers: {
        accept: 'application/json',
        authorization: basicAuthHeader(p.username, service.password),
      },
      signal: controller.signal,
    });
    if (res.status === 401 || res.status === 403) {
      return { ok: false, reason: 'unauthorized', url: service.url };
    }
    if (!res.ok) {
      return { ok: false, reason: `http_${res.status}`, url: service.url, status: res.status };
    }
    return { ok: true, url: service.url, version: service.version, status: res.status };
  } catch (err) {
    if (isAbortError(err)) return { ok: false, reason: 'probe_timeout', url: service.url };
    return { ok: false, reason: 'connect_failed', url: service.url };
  } finally {
    clearTimeout(timer);
  }
}

/**
 * deliver：`POST /api/session/:id/prompt`（Basic 鉴权，体 { text }，可选 model）。
 * queued = 2xx 入队回执；rejected = 确定没进去；unknown = 写出但判败时限内无回执。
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

  const service = readServiceJson(resolveServicePath(p));
  if (!service.ok) return { outcome: 'rejected', reason: service.reason };

  const startedAt = Date.now();
  const controller = new AbortController();
  const timer = setTimeout(() => controller.abort(), p.ackTimeoutMs);
  try {
    const res = await fetch(`${service.url}/api/session/${encodeURIComponent(sessionId)}/prompt`, {
      method: 'POST',
      headers: {
        'content-type': 'application/json',
        accept: 'application/json',
        authorization: basicAuthHeader(p.username, service.password),
      },
      body: JSON.stringify(buildPromptBody(p, payload.text)),
      signal: controller.signal,
    });
    const ackMs = Date.now() - startedAt;
    if (!res.ok) {
      return { outcome: 'rejected', reason: `http_${res.status}`, status: res.status };
    }
    const data = await readResponseData(res);
    return {
      outcome: 'queued',
      receipt: { sessionId, status: res.status, ackMs, data },
    };
  } catch (err) {
    if (isAbortError(err)) {
      return { outcome: 'unknown', reason: 'ack_timeout', receipt: { sessionId } };
    }
    return { outcome: 'rejected', reason: 'connect_failed' };
  } finally {
    clearTimeout(timer);
  }
}

/**
 * idle：订阅 `GET /api/event` SSE，命中目标会话的 `session.idle` 即返回。
 * 超时 → { idle: false, source: 'opencode-http:sse_timeout' }。
 */
export async function idle(ctx, member, params = {}) {
  const validated = validateParams(params);
  if (!validated.ok) {
    return { idle: false, source: 'opencode-http:invalid_params', errors: validated.errors };
  }
  const p = validated.params;
  if (!p.enabled) return { idle: false, source: 'opencode-http:disabled' };
  const sessionId = sessionIdOf(member);
  if (!sessionId) return { idle: false, source: 'opencode-http:missing_session_id' };

  const service = readServiceJson(resolveServicePath(p));
  if (!service.ok) {
    return { idle: false, source: 'opencode-http:service_unavailable', reason: service.reason };
  }

  const controller = new AbortController();
  const timer = setTimeout(() => controller.abort(), p.idleTimeoutMs);
  let reader = null;
  try {
    const res = await fetch(`${service.url}/api/event`, {
      method: 'GET',
      headers: {
        accept: 'text/event-stream',
        authorization: basicAuthHeader(p.username, service.password),
      },
      signal: controller.signal,
    });
    if (!res.ok) {
      return { idle: false, source: `opencode-http:http_${res.status}` };
    }
    if (!res.body || typeof res.body.getReader !== 'function') {
      return { idle: false, source: 'opencode-http:sse_unavailable' };
    }
    reader = res.body.getReader();
    const decoder = new TextDecoder();
    let buffer = '';
    for (;;) {
      const { value, done } = await reader.read();
      if (done) break;
      buffer += decoder.decode(value, { stream: true });
      // 兼容 CRLF 事件流：统一成 \n 后再按空行切块（分块边界造成的孤立 \r 下一块会补全）。
      buffer = buffer.replace(/\r\n/g, '\n');
      let index = buffer.indexOf('\n\n');
      while (index >= 0) {
        const block = buffer.slice(0, index);
        buffer = buffer.slice(index + 2);
        if (sseBlockMatches(block, sessionId)) {
          return { idle: true, source: 'opencode-http:sse' };
        }
        index = buffer.indexOf('\n\n');
      }
    }
    return { idle: false, source: 'opencode-http:sse_closed' };
  } catch (err) {
    if (isAbortError(err) || controller.signal.aborted) {
      return { idle: false, source: 'opencode-http:sse_timeout' };
    }
    return { idle: false, source: 'opencode-http:connect_failed' };
  } finally {
    clearTimeout(timer);
    if (reader) {
      try {
        await reader.cancel();
      } catch {
        /* 已关闭 */
      }
    }
    controller.abort();
  }
}

function assertLaunchPath(launchPath) {
  if (launchPath !== 'panel' && launchPath !== 'revive' && launchPath !== 'rotate') {
    throw new Error(`invalid_launch_path:${launchPath}`);
  }
}

/**
 * inject：三条启动路径（panel / revive / rotate）注入 service.json 路径环境变量。
 * 显式 serviceJsonPath 时写 CODINGHUB_OPENCODE_SERVICE_JSON；否则留空按 XDG 默认发现。
 */
export function inject(engine, launchPath, params = {}) {
  assertLaunchPath(launchPath);
  const validated = validateParams(params);
  if (!validated.ok) throw new Error(`invalid_params:${validated.errors.join('; ')}`);
  const p = validated.params;
  const explicit = typeof p.serviceJsonPath === 'string' ? p.serviceJsonPath.trim() : '';
  return {
    argv: [],
    env: explicit.length > 0 ? { CODINGHUB_OPENCODE_SERVICE_JSON: resolvePath(explicit) } : {},
    files: [],
  };
}
