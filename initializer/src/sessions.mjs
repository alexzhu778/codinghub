// 会话发现 —— hc（herdr-core）为主 + 原生 id 反查（v3.9：异步并行 hc get，移除 v2 死代码；阶段 108：L1 快照直读通道）
//
// 084 S2（I-158 / D2）：本模块被 server.mjs 进程内导入，严禁任何同步外部命令；
// 全部 hc 调用一律经 hcRunAsync（带超时）异步执行，同步实现已彻底删除（单一 async 实现防漂移）。

import { existsSync } from 'node:fs';
import { join } from 'node:path';
import { homedir } from 'node:os';
import { execFile } from 'node:child_process';
import { engineFromHcAgent, hasEngine, matchCustomShellEngine, lookupNativeIdByEngine } from '../../scripts/engines.mjs';

// G-010 纪律：spawn hc 一律净环境（本服务进程可能带脏 CLAUDE_CODE_* 等脏变量，绝不可透传）。
// 每次调用动态读取当前合法环境：优先继承非空的 XDG_RUNTIME_DIR / HC_SOCKET / TMPDIR，
// 缺失运行时目录时回退 `/run/user/${process.getuid()}`，并把用户本地 bin 纳入 PATH。
export function buildCleanEnv() {
  const homeDirectory = homedir();
  const runtimeDirectory = String(process.env.XDG_RUNTIME_DIR ?? '').trim() || `/run/user/${process.getuid()}`;
  const cleanEnvironment = {
    HOME: homeDirectory,
    PATH: `${homeDirectory}/.local/bin:/usr/local/bin:/usr/bin:/bin`,
    XDG_RUNTIME_DIR: runtimeDirectory,
  };
  const socketPath = String(process.env.HC_SOCKET ?? '').trim();
  if (socketPath) cleanEnvironment.HC_SOCKET = socketPath;
  const temporaryDirectory = String(process.env.TMPDIR ?? '').trim();
  if (temporaryDirectory) cleanEnvironment.TMPDIR = temporaryDirectory;
  return cleanEnvironment;
}

export const CLEAN_ENV = buildCleanEnv();

let snapshotProvider = null;
const hcMetrics = { snapshotHits: 0, fallbackCalls: 0 };

/** 注册或解除 L1 herdr-core 内存快照提供者（传 null/undefined 解除）。 */
export function registerHerdrSnapshotProvider(provider) {
  snapshotProvider = provider && typeof provider === 'object' ? provider : null;
}

/** 返回 sessions 模块快照命中与回退次数（只读副本）。 */
export function getSessionsHcMetrics() {
  return {
    snapshotHits: hcMetrics.snapshotHits,
    fallbackCalls: hcMetrics.fallbackCalls,
  };
}

/** 复位 sessions 模块快照/回退指标（测试隔离用）。 */
export function resetSessionsHcMetrics() {
  hcMetrics.snapshotHits = 0;
  hcMetrics.fallbackCalls = 0;
}

function isProviderConnected(provider) {
  if (!provider || typeof provider !== 'object') return false;
  try {
    if (typeof provider.getHealth === 'function') return Boolean(provider.getHealth()?.connected);
    if (typeof provider.getStats === 'function') return Boolean(provider.getStats()?.connected);
    if (typeof provider.isConnected === 'function') return Boolean(provider.isConnected());
  } catch {
    return false;
  }
  return false;
}

function canUseSnapshot() {
  if (String(process.env.HC_BIN ?? '').trim() !== '') return false;
  return isProviderConnected(snapshotProvider);
}

function extractRawTerminal(entry) {
  if (!entry || typeof entry !== 'object') return null;
  if ('terminal' in entry) {
    const t = entry.terminal;
    if (!t || typeof t !== 'object') return null;
    return t.raw && typeof t.raw === 'object' ? t.raw : t;
  }
  if (entry.raw && typeof entry.raw === 'object') return entry.raw;
  return entry;
}

function normalizeArgvString(raw) {
  const fgArgv = raw?.foreground?.argv ?? raw?.fgArgv;
  return Array.isArray(fgArgv) ? fgArgv.join(' ') : String(fgArgv ?? '');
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

function matchEngineCandidate(cand) {
  if (typeof cand !== 'string') return null;
  const trimmed = cand.trim();
  if (!trimmed) return null;
  const fromHc = engineFromHcAgent(trimmed);
  if (fromHc) return fromHc;
  return hasEngine(trimmed) ? trimmed : null;
}

function resolveEngineFromRaw(raw) {
  const fgName = typeof raw?.foreground?.name === 'string' ? raw.foreground.name.trim() : '';
  const fg = {
    ...raw?.foreground,
    argv: raw?.foreground?.argv ?? raw?.fgArgv,
  };
  if (isInteractivePlainShellForeground(fg)) {
    return matchCustomShellEngine(normalizeArgvString(raw), fgName);
  }
  const statusApp = typeof raw?.status?.app === 'string' ? raw.status.app.trim() : '';
  const fgIsPlainShell = Boolean(fgName) && PLAIN_SHELL_NAMES.has(fgName.toLowerCase());
  const fromAgent = matchEngineCandidate(raw?.agent);
  if (fromAgent) return fromAgent;
  const fromStatusApp = matchEngineCandidate(statusApp);
  if (fromStatusApp) return fromStatusApp;
  // I-254 安全护栏：foreground 明确为普通 shell 且无活跃 status.app 时，不因残留标签把纯 shell 误判为活 agent
  if (!fgIsPlainShell || statusApp) {
    const fromLabel = matchEngineCandidate(raw?.labels?.['agent_panel.agent']);
    if (fromLabel) return fromLabel;
  }
  const fromFg = matchEngineCandidate(fgName);
  if (fromFg) return fromFg;
  return null;
}

function mapRawTerminal(raw) {
  const hcTerm = raw?.name ?? raw?.address;
  let engine = resolveEngineFromRaw(raw);
  if (!engine && raw?.state === 'live' && hcTerm) {
    const argv = normalizeArgvString(raw);
    const fgName = raw?.foreground?.name || '';
    engine = matchCustomShellEngine(argv, fgName);
  }
  return {
    hcTerm,
    address: raw?.address ?? hcTerm,
    name: raw?.name ?? null,
    engine,
    cwd: raw?.cwd ?? '',
    state: raw?.state ?? '?',
  };
}

async function readRawTerminalFromSnapshot(term) {
  if (!canUseSnapshot() || !term) return null;
  const provider = snapshotProvider;
  try {
    if (typeof provider.getRawTerminal === 'function') {
      const cached = provider.getRawTerminal(term);
      if (cached && typeof cached === 'object') return cached;
    }
    if (typeof provider.getTerminal === 'function') {
      const res = await provider.getTerminal(term, { fresh: true });
      const raw = extractRawTerminal(res);
      if (raw && typeof raw === 'object') return raw;
    }
  } catch {
    return null;
  }
  return null;
}

async function readRawListFromSnapshot() {
  if (!canUseSnapshot()) return null;
  const provider = snapshotProvider;
  try {
    let list = null;
    if (typeof provider.listRawTerminals === 'function') {
      const cached = provider.listRawTerminals();
      if (Array.isArray(cached) && cached.length > 0) return cached;
      if (Array.isArray(cached)) list = cached;
    }
    if (typeof provider.listTerminals === 'function') {
      const res = await provider.listTerminals({ all: true, fresh: true });
      const arr = Array.isArray(res) ? res : (Array.isArray(res?.terminals) ? res.terminals : null);
      if (arr) return arr.map((item) => extractRawTerminal(item)).filter(Boolean);
    }
    return list;
  } catch {
    return null;
  }
}

function hcBin() {
  if (process.env.HC_BIN) return process.env.HC_BIN;
  const cands = [
    ...(process.env.PATH || '').split(':').filter(Boolean).map((d) => join(d, 'hc')),
    join(homedir(), '.local/bin/hc'),
    join(homedir(), '.local/bin/herdr-core'),
  ];
  for (const c of cands) if (existsSync(c)) return c;
  return null;
}

export function hcRunAsync(args, timeoutMs = 15_000) {
  const bin = hcBin();
  if (!bin) return Promise.resolve({ error: '未找到 hc/herdr-core（设 HC_BIN 指定）' });
  return new Promise((resolve) => {
    execFile(bin, args, { env: buildCleanEnv(), encoding: 'utf8', timeout: timeoutMs, maxBuffer: 4 * 1024 * 1024 }, (err, stdout) => {
      if (err) {
        return resolve({ error: `hc ${args[0]} 失败: ${err.message}`, out: (stdout || '').trim(), status: err.code ?? 1 });
      }
      resolve({ out: (stdout || '').trim(), status: 0 });
    });
  });
}

/** hc get 单终端（含 labels）；timeoutMs 仅测试注入用，生产沿用 15s。 */
export async function hcGetAsync(term, timeoutMs = 15_000) {
  const raw = await readRawTerminalFromSnapshot(term);
  if (raw) {
    hcMetrics.snapshotHits += 1;
    return { labels: raw.labels ?? {} };
  }
  hcMetrics.fallbackCalls += 1;
  const r = await hcRunAsync(['get', term], timeoutMs);
  if (r.error) return { error: r.error };
  try { return { labels: JSON.parse(r.out).labels ?? {} }; } catch { return { labels: {} }; }
}

async function mapWithConcurrency(items, limit, worker) {
  const results = new Array(items.length);
  let next = 0;
  const run = async () => {
    while (next < items.length) {
      const i = next++;
      results[i] = await worker(items[i], i);
    }
  };
  await Promise.all(Array.from({ length: Math.min(limit, items.length) }, run));
  return results;
}

/**
 * 异步并行 hc 活终端清单（不阻塞 Node 事件循环，供 HTTP API / scaffold 消费）。
 * 超时参数仅供测试注入，生产默认沿用原值（ls 15s / 逐终端 get 5s）。
 */
export async function hcLsAsync({ timeoutMs = 15_000, getTimeoutMs = 5_000 } = {}) {
  const rawList = await readRawListFromSnapshot();
  if (rawList !== null) {
    hcMetrics.snapshotHits += 1;
    const mapped = rawList
      .filter((raw) => raw?.state === 'live' || raw?.state === undefined || raw?.state === null || raw?.state === '')
      .map((raw) => mapRawTerminal(raw));
    return { terminals: mapped.filter((t) => t.hcTerm && t.engine), error: null };
  }
  hcMetrics.fallbackCalls += 1;
  const r = await hcRunAsync(['ls'], timeoutMs);
  if (r.error) return { terminals: [], error: r.error };
  let list;
  try {
    list = JSON.parse(r.out).terminals ?? [];
  } catch {
    return { terminals: [], error: `hc ls 输出非 JSON: ${r.out.slice(0, 80)}` };
  }
  const liveTerminals = list.filter((t) => t?.state === 'live' || t?.state === undefined || t?.state === null || t?.state === '');
  const mapped = await mapWithConcurrency(liveTerminals, 8, async (t) => {
    const hcTerm = t.name ?? t.address;
    let engine = engineFromHcAgent(t.agent);
    if (!engine && t.state === 'live' && hcTerm) {
      const g = await hcRunAsync(['get', t.address ?? hcTerm], getTimeoutMs);
      if (!g.error && g.out) {
        try {
          const j = JSON.parse(g.out);
          const argv = Array.isArray(j?.foreground?.argv) ? j.foreground.argv.join(' ') : String(j?.foreground?.argv ?? '');
          engine = matchCustomShellEngine(argv, j?.foreground?.name || '');
        } catch { /* 非法 JSON 忽略 */ }
      }
    }
    return {
      hcTerm,
      address: t.address ?? hcTerm,
      name: t.name ?? null,
      engine,
      cwd: t.cwd ?? '',
      state: t.state ?? '?',
    };
  });
  return { terminals: mapped.filter((t) => t.hcTerm && t.engine), error: null };
}

/** 绑定时反查原生会话 id（经由 engines.json 策略分发）；timeoutMs 仅测试注入用，生产沿用 15s。 */
export async function resolveNativeIdAsync(engine, hcTerm, cwd, timeoutMs = 15_000) {
  let pid = null;
  let termPid = null;
  let fgArgv = '';
  if (hcTerm) {
    const raw = await readRawTerminalFromSnapshot(hcTerm);
    if (raw) {
      hcMetrics.snapshotHits += 1;
      pid = raw?.foreground?.pid ?? raw?.fgPid ?? null;
      termPid = raw?.pid ?? null;
      fgArgv = normalizeArgvString(raw);
    } else {
      hcMetrics.fallbackCalls += 1;
      const g = await hcRunAsync(['get', hcTerm], timeoutMs);
      if (!g.error && g.out) {
        try {
          const j = JSON.parse(g.out);
          pid = j?.foreground?.pid ?? null;
          termPid = j?.pid ?? null;
          fgArgv = Array.isArray(j?.foreground?.argv) ? j.foreground.argv.join(' ') : String(j?.foreground?.argv ?? '');
        } catch { /* 忽略 */ }
      }
    }
  }
  return lookupNativeIdByEngine(engine, { hcTerm, cwd, pid, termPid, fgArgv });
}

// ---------- 兼容别名（单一 async 实现，零同步副本） ----------
export const hcGet = hcGetAsync;
export const hcLs = hcLsAsync;
export const resolveNativeId = resolveNativeIdAsync;
