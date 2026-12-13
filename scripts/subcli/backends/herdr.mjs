// Stage 134 S1a (T559): herdr 后端 —— 本文件自持一次性同步 RPC 帮手调用 herdr-core
// （socket 路径一律复用 core/l1/herdr-client.mjs 的 resolveHerdrSocketPath，绝不硬编码 socket；
// 同步子进程帮手放在 scripts/ 下，保持 core/** 严格零同步子进程 API / 阶段 111 门禁），
// 环境隔离与 tmux 版一致（沿用 tmux 后端的 pane 外壳环境收窄后以 `env -i` 传给 runner 命令）。

import { spawnSync } from 'node:child_process';
import { createHash } from 'node:crypto';
import { basename, resolve } from 'node:path';
import { normalizeTerminal, resolveHerdrSocketPath } from '../../../core/l1/herdr-client.mjs';
import { collectTmuxForwardEnv } from './tmux.mjs';

const DEFAULT_HERDR_RPC_TIMEOUT_MS = 10_000;
const HERDR_NOT_FOUND_RE = /not[_\s-]?found|no terminal|不存在|未找到/i;

const HERDR_RPC_CHILD_SCRIPT = `
const net = require('node:net');
const socketPath = process.env.CODINGHUB_HERDR_RPC_SOCKET || '';
const method = process.env.CODINGHUB_HERDR_RPC_METHOD || '';
const params = JSON.parse(process.env.CODINGHUB_HERDR_RPC_PARAMS || '{}');
const timeoutMs = Number(process.env.CODINGHUB_HERDR_RPC_TIMEOUT_MS) || 10000;
let seq = 0;
let buf = '';
const timer = setTimeout(function () {
  process.stderr.write('herdr rpc timeout');
  try { sock.destroy(); } catch (e) { /* ignore */ }
  process.exit(3);
}, timeoutMs);
const sock = net.createConnection({ path: socketPath });
sock.setEncoding('utf8');
function send(m, p) {
  seq += 1;
  sock.write(JSON.stringify({ jsonrpc: '2.0', id: seq, method: m, params: p }) + '\\n');
}
sock.on('connect', function () { send('hello', {}); });
sock.on('data', function (chunk) {
  buf += chunk;
  for (;;) {
    const nl = buf.indexOf('\\n');
    if (nl < 0) return;
    const line = buf.slice(0, nl).trim();
    buf = buf.slice(nl + 1);
    if (!line) continue;
    let msg;
    try { msg = JSON.parse(line); } catch (e) { continue; }
    if (msg.id === undefined || msg.id === null) continue;
    if (msg.error) {
      clearTimeout(timer);
      const m = msg.error && msg.error.message ? String(msg.error.message) : JSON.stringify(msg.error);
      process.stderr.write(m);
      process.exit(2);
    }
    if (Number(msg.id) === 1) { send(method, params); continue; }
    clearTimeout(timer);
    process.stdout.write(JSON.stringify(msg.result === undefined ? null : msg.result));
    try { sock.end(); } catch (e) { /* ignore */ }
    process.exit(0);
  }
});
sock.on('error', function (e) {
  clearTimeout(timer);
  process.stderr.write((e && e.message) || String(e));
  process.exit(1);
});
`;

function makeRpcError(message, code) {
  const err = new Error(message);
  if (code) err.code = code;
  return err;
}

export function herdrRpcOnceSync(method, params, { env = process.env, socketPath, timeoutMs = DEFAULT_HERDR_RPC_TIMEOUT_MS } = {}) {
  const resolvedSocketPath = socketPath === null || socketPath === undefined
    ? resolveHerdrSocketPath(env)
    : String(socketPath);
  const limitMs = Math.max(1, Number(timeoutMs) || DEFAULT_HERDR_RPC_TIMEOUT_MS);
  const methodName = String(method ?? '');
  const childEnv = {
    ...process.env,
    CODINGHUB_HERDR_RPC_SOCKET: resolvedSocketPath,
    CODINGHUB_HERDR_RPC_METHOD: methodName,
    CODINGHUB_HERDR_RPC_PARAMS: JSON.stringify(params ?? {}),
    CODINGHUB_HERDR_RPC_TIMEOUT_MS: String(limitMs),
  };
  const res = spawnSync(process.execPath, ['-e', HERDR_RPC_CHILD_SCRIPT], {
    encoding: 'utf8',
    env: childEnv,
    timeout: limitMs + 2000,
    maxBuffer: 16 * 1024 * 1024,
  });
  if (res.error) {
    throw makeRpcError(`herdr rpc ${methodName} failed: ${res.error.message}`, 'RPC_ERROR');
  }
  if (res.status !== 0) {
    const detail = String(res.stderr || '').trim() || `exit ${res.status}`;
    const error = makeRpcError(detail, HERDR_NOT_FOUND_RE.test(detail) ? 'NOT_FOUND' : 'RPC_ERROR');
    error.method = methodName;
    throw error;
  }
  const out = String(res.stdout || '');
  if (!out.trim()) return null;
  return JSON.parse(out);
}

/**
 * herdr 终端名（C535 裁决，32 字符上限）：`jobId` 本身 ≤32 时原样返回（不再加前缀）；
 * 超长时取前 23 字符 + `-` + sha1 前 8 位（总长严格 32，防截断撞名）。
 */
export function herdrTerminalNameForJob(jobId) {
  const id = String(jobId ?? '');
  if (id.length <= 32) return id;
  const digest = createHash('sha1').update(id).digest('hex').slice(0, 8);
  return `${id.slice(0, 23)}-${digest}`;
}

function validParentTerm(parentTerm) {
  const s = typeof parentTerm === 'string' ? parentTerm.trim() : '';
  return s && s !== '—' && s !== '-' ? s : null;
}

function isPlainObject(value) {
  return value !== null && typeof value === 'object' && !Array.isArray(value);
}

function addressOf(locator) {
  if (typeof locator === 'string') return locator.trim() || null;
  if (locator && typeof locator === 'object') {
    const target = locator.address ?? locator.name ?? null;
    const s = target === null || target === undefined ? '' : String(target).trim();
    return s || null;
  }
  return null;
}

function jobIdOf(locator) {
  if (locator && typeof locator === 'object') {
    const jobId = locator.jobId ?? locator.job ?? locator.labels?.job ?? null;
    const s = jobId === null || jobId === undefined ? '' : String(jobId).trim();
    return s || null;
  }
  return null;
}

function listTerminalsSync(env) {
  const result = herdrRpcOnceSync('terminal.list', { all: true }, { env });
  const list = Array.isArray(result)
    ? result
    : (Array.isArray(result?.terminals) ? result.terminals : []);
  const out = [];
  for (const raw of list) {
    if (!isPlainObject(raw)) continue;
    const term = normalizeTerminal(raw);
    if (term.address || term.name) out.push(term);
  }
  return out;
}

function isLiveTerminal(term) {
  if (!term) return false;
  const state = term.state === null || term.state === undefined ? '' : String(term.state).trim();
  return state === '' || state === 'live';
}

/** 按完整 job 标签在 herdr 终端列表中定位活终端（jobId-only locator 的寻址回退）。 */
function findLiveTerminalByJob(jobId, env) {
  const terminals = listTerminalsSync(env);
  return terminals.find((t) => t.labels?.job === jobId && isLiveTerminal(t)) || null;
}

function resolveTarget(locator, env) {
  const direct = addressOf(locator);
  if (direct) return direct;
  const jobId = jobIdOf(locator);
  if (!jobId) return null;
  try {
    const hit = findLiveTerminalByJob(jobId, env);
    return hit ? (hit.address || hit.name) : null;
  } catch {
    return null;
  }
}

/** 从任务 meta 提取 herdr locator（老 tmux meta 无 herdr 字段时各字段为 null）。 */
export function herdrLocate(meta) {
  const m = meta && typeof meta === 'object' ? meta : {};
  return {
    backend: 'herdr',
    address: m.herdrAddress ?? null,
    name: m.herdrName ?? null,
    jobId: m.jobId ?? m.job ?? null,
  };
}

export const herdrBackend = {
  backend: 'herdr',

  spawn({ projectRoot, jobId, parentTerm, cwd, argv, env = process.env, labels } = {}) {
    const jobIdStr = String(jobId ?? '');
    const projectRootStr = projectRoot ? String(projectRoot) : process.cwd();
    const project = basename(resolve(projectRootStr));
    const mergedLabels = {
      kind: 'subcli',
      job: jobIdStr,
      project,
      ...(labels && typeof labels === 'object' ? labels : {}),
    };
    // 标签始终携带完整值（覆盖调用方可能的同名简写，保证 list 按 labels.job 精确寻址）。
    mergedLabels.kind = 'subcli';
    mergedLabels.job = jobIdStr;
    mergedLabels.project = project;

    const parent = validParentTerm(parentTerm);
    const forwardEnv = collectTmuxForwardEnv(env, {
      CODINGHUB_SUBCLI_JOB: jobIdStr,
      CODINGHUB_PROJECT_ROOT: resolve(projectRootStr),
    });
    const wrappedArgv = [
      '/usr/bin/env',
      '-i',
      ...Object.entries(forwardEnv).map(([k, v]) => `${k}=${v}`),
      ...(Array.isArray(argv) ? argv : []),
    ];
    const params = {
      argv: wrappedArgv,
      cwd: cwd ? String(cwd) : resolve(projectRootStr),
      name: herdrTerminalNameForJob(jobIdStr),
      env: forwardEnv,
      labels: mergedLabels,
      outlive_parent: true,
      no_parent: !parent,
      no_notify: true,
      ...(parent ? { parent } : {}),
    };
    const result = herdrRpcOnceSync('terminal.run', params, { env });
    const rawTerm = isPlainObject(result?.terminal) ? result.terminal : result;
    const term = isPlainObject(rawTerm) ? normalizeTerminal(rawTerm) : null;
    const locator = {
      backend: 'herdr',
      address: term?.address ?? (isPlainObject(rawTerm) ? (rawTerm.address ?? null) : null),
      name: term?.name ?? params.name,
      jobId: jobIdStr,
      project,
      labels: mergedLabels,
    };
    return { backend: 'herdr', locator };
  },

  list({ projectRoot, env = process.env } = {}) {
    let terminals = [];
    try {
      terminals = listTerminalsSync(env);
    } catch {
      return [];
    }
    const project = projectRoot ? basename(resolve(String(projectRoot))) : null;
    const out = [];
    for (const term of terminals) {
      if (term.labels?.kind !== 'subcli') continue;
      if (project && term.labels.project !== project) continue;
      const jobId = term.labels.job ? String(term.labels.job) : '';
      if (!jobId) continue;
      out.push({
        jobId,
        locator: {
          backend: 'herdr',
          address: term.address ?? null,
          name: term.name ?? null,
          jobId,
          project: term.labels.project ?? project,
        },
        alive: isLiveTerminal(term),
      });
    }
    return out;
  },

  alive(locator) {
    const target = addressOf(locator);
    if (target) {
      try {
        const result = herdrRpcOnceSync('terminal.get', { terminal: target });
        const rawTerm = isPlainObject(result?.terminal) ? result.terminal : result;
        if (isPlainObject(rawTerm) && (rawTerm.address !== undefined || rawTerm.name !== undefined || rawTerm.state !== undefined)) {
          return isLiveTerminal(normalizeTerminal(rawTerm));
        }
      } catch {
        // 寻址失败（NOT_FOUND/不可达）时回退到 job 标签列表寻址，仍无果则判死。
      }
    }
    const jobId = jobIdOf(locator);
    if (!jobId) return false;
    try {
      return Boolean(findLiveTerminalByJob(jobId, process.env));
    } catch {
      return false;
    }
  },

  kill(locator) {
    const target = resolveTarget(locator, process.env);
    if (!target) return false;
    try {
      herdrRpcOnceSync('terminal.kill', { terminal: target });
    } catch {
      return false;
    }
    try {
      herdrRpcOnceSync('terminal.rm', { terminal: target });
    } catch {
      // 已停止的终端可能仍留记录：rm 失败不影响 kill 成功语义。
    }
    return true;
  },

  read(locator, { lines } = {}) {
    const target = resolveTarget(locator, process.env);
    if (!target) return '';
    try {
      const result = herdrRpcOnceSync('terminal.read', {
        terminal: target,
        lines: Number.isFinite(Number(lines)) && Number(lines) > 0 ? Math.floor(Number(lines)) : 0,
      });
      if (typeof result === 'string') return result;
      return typeof result?.text === 'string' ? result.text : '';
    } catch {
      return '';
    }
  },

  locate(meta) {
    return herdrLocate(meta);
  },
};
