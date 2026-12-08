// 邮局步骤层：hc 异步调用、单终端熔断、身份/状态初判与 D2 门禁（阶段 092 S1a 原样迁出）。
// 本层不得 import courier.mjs / rotate.mjs / revive.mjs（它们会反向依赖本层，形成模块环）；
// 门禁需要的读屏与重生/暂停原语由 courier 组合根经 setGateDeps 注入，行为与拆分前一致。
import { spawn } from 'node:child_process';
import { readFileSync, realpathSync } from 'node:fs';
import { join, resolve } from 'node:path';
import { CLEAN_ENV, HC_BIN, hc, parseHcTerminal, resolveHcBin } from '../../hc.mjs';
import { appendMailLog, enqueueMail, kickMail, listQueue } from '../../mail.mjs';
import { engineFromHcAgent, hasEngine, loadEngines, matchCustomShellEngine } from '../../engines.mjs';
import { parseRoster } from '../../roster.mjs';
import {
  HC_CIRCUIT_COOLDOWN_MS, HC_CIRCUIT_FAILURE_THRESHOLD, SERVER_MAIL_HC_TIMEOUT_MS, SERVER_MAIL_HC_WRITE_TIMEOUT_MS,
  WATCHDOG_LEDGER_RE, appendWatchdogEvent, leaderRoleFor, paneTerm, sanitizeReasonCode,
} from '../constants.mjs';

// 流层原语注入（courier 组合根在模块加载时调用一次）。缺省按保守值处理，绝不反向 import 流层。
let gateDeps = null;
export function setGateDeps(deps = null) {
  gateDeps = deps && typeof deps === 'object' ? deps : null;
}
function rotatingStateSafe(root, role, labels) {
  try {
    const fn = gateDeps?.rotatingStateSafe;
    return typeof fn === 'function' ? fn(root, role, labels ?? {}) : null;
  } catch { return null; }
}
function isMemberPaused(root, member) {
  const fn = gateDeps?.isMemberPaused;
  return typeof fn === 'function' ? Boolean(fn(root, member)) : false;
}
function readScreenPair(ctx, term, engine) {
  const fn = gateDeps?.readScreenPair;
  if (typeof fn !== 'function') return Promise.resolve({ error: 'read_failed' });
  return fn(ctx, term, engine);
}


/** 异步执行 hc CLI（spawn + detached 进程组 + 有界超时强杀，绝不阻塞 Node 事件循环）。 */
export function hcAsyncDefault(args, timeoutMs = 15_000) {
  const bin = (process.env.HC_BIN ? resolveHcBin() : null) || HC_BIN || resolveHcBin();
  if (!bin) {
    return Promise.resolve({
      status: 127,
      out: '',
      err: '未找到 hc/herdr-core 可执行（设 HC_BIN 指定）',
      error: '未找到 hc/herdr-core',
      timedOut: false,
    });
  }
  const ms = Math.max(50, Number(timeoutMs) || 15_000);
  return new Promise((resolvePromise) => {
    let settled = false;
    let stdout = '';
    let stderr = '';
    let graceTimer = null;
    let child = null;
    const finish = (res) => {
      if (settled) return;
      settled = true;
      clearTimeout(timer);
      resolvePromise(res);
    };
    const timer = setTimeout(() => {
      const pid = child?.pid;
      if (pid) {
        try { process.kill(-pid, 'SIGTERM'); } catch {
          try { child.kill('SIGTERM'); } catch { /* ignore */ }
        }
        graceTimer = setTimeout(() => {
          try { process.kill(-pid, 'SIGKILL'); } catch {
            try { child.kill('SIGKILL'); } catch { /* ignore */ }
          }
        }, 100);
        graceTimer.unref?.();
      }
      try { child?.stdout?.destroy(); } catch { /* ignore */ }
      try { child?.stderr?.destroy(); } catch { /* ignore */ }
      finish({ status: 124, out: '', err: 'hc_timeout', error: 'hc_timeout', timedOut: true });
    }, ms);
    timer.unref?.();
    try {
      child = spawn(bin, args, { env: CLEAN_ENV, detached: true, stdio: ['ignore', 'pipe', 'pipe'] });
    } catch (e) {
      clearTimeout(timer);
      finish({ status: 1, out: '', err: String(e?.message ?? e), error: String(e?.message ?? e), timedOut: false });
      return;
    }
    child.stdout?.on('data', (chunk) => {
      if (stdout.length < 4 * 1024 * 1024) stdout += chunk.toString('utf8');
    });
    child.stderr?.on('data', (chunk) => {
      if (stderr.length < 1024 * 1024) stderr += chunk.toString('utf8');
    });
    child.once('error', (e) => {
      clearTimeout(graceTimer);
      finish({ status: 1, out: '', err: String(e?.message ?? e), error: String(e?.message ?? e), timedOut: false });
    });
    child.once('close', (code) => {
      clearTimeout(graceTimer);
      finish({ status: code ?? 1, out: stdout.trim(), err: stderr.trim(), error: null, timedOut: false });
    });
  });
}

// ---------- I-158 / G6：单终端 hc 熔断器（同一终端连续 2 次超时/失败 → 暂停 5 分钟 + 单次告警） ----------

const HC_TERM_CMDS = new Set(['get', 'read', 'keys', 'label']);
const HC_GET_NOT_FOUND_RE = /no terminal|not[_\s-]?found|不存在|未找到终端/i;
const DEFAULT_TERMINAL_BREAKERS = new Map();

function breakerProjectKey(root) {
  const raw = String(root ?? '').trim();
  if (!raw) return '__default__';
  try { return realpathSync(raw); } catch { return resolve(raw); }
}

function getProjectBreakerStore(ctx) {
  if (ctx?.breaker && typeof ctx.breaker === 'object' && ctx.breaker.entries instanceof Map) {
    if (!(ctx.breaker.lastAddrByName instanceof Map)) ctx.breaker.lastAddrByName = new Map();
    if (!(ctx.breaker.knownAddresses instanceof Set)) ctx.breaker.knownAddresses = new Set();
    if (!(ctx.breaker.knownNames instanceof Set)) ctx.breaker.knownNames = new Set();
    return ctx.breaker;
  }
  const key = breakerProjectKey(ctx?.root);
  let store = DEFAULT_TERMINAL_BREAKERS.get(key);
  if (!store) {
    store = { entries: new Map(), lastAddrByName: new Map(), knownAddresses: new Set(), knownNames: new Set() };
    DEFAULT_TERMINAL_BREAKERS.set(key, store);
  }
  return store;
}

export function resetTerminalCircuitBreakers(root = null) {
  if (root == null) {
    DEFAULT_TERMINAL_BREAKERS.clear();
    return;
  }
  DEFAULT_TERMINAL_BREAKERS.delete(breakerProjectKey(root));
}

function refreshCircuitHalfOpen(entry, nowMs) {
  if (!entry || entry.openUntil <= 0 || nowMs < entry.openUntil) return false;
  entry.openUntil = 0;
  entry.halfOpen = true;
  entry.halfOpenAt = nowMs;
  entry.failures = Math.max(1, HC_CIRCUIT_FAILURE_THRESHOLD - 1);
  entry.alerted = false;
  return true;
}

function pruneExpiredBreakers(ctx, { pruneHalfOpen = false } = {}) {
  const store = getProjectBreakerStore(ctx);
  const nowMs = typeof ctx?.now === 'function' ? ctx.now() : Date.now();
  for (const [term, entry] of store.entries) {
    if (!entry) {
      store.entries.delete(term);
      continue;
    }
    if (entry.openUntil > 0 && nowMs >= entry.openUntil) {
      store.entries.delete(term);
      continue;
    }
    if (pruneHalfOpen && entry.halfOpen) {
      store.entries.delete(term);
      continue;
    }
    if (entry.failures === 0 && entry.recoveredAt > 0 && nowMs - entry.recoveredAt >= HC_CIRCUIT_COOLDOWN_MS) {
      store.entries.delete(term);
      continue;
    }
    if (entry.failures > 0 && entry.openUntil === 0 && !entry.halfOpen && entry.lastUpdatedAt > 0 && nowMs - entry.lastUpdatedAt >= HC_CIRCUIT_COOLDOWN_MS) {
      store.entries.delete(term);
    }
  }
}

/** 查询某终端地址当前是否处于 5 分钟熔断暂停期内（到期自动切半开允许恢复探测；只按实际地址记，不按席位名）。 */
export function isTerminalCircuitOpen(ctx, term) {
  const t = String(term ?? '').trim();
  if (!t) return false;
  const store = getProjectBreakerStore(ctx);
  const entry = store.entries.get(t);
  if (!entry || entry.openUntil <= 0) return false;
  const nowMs = typeof ctx?.now === 'function' ? ctx.now() : Date.now();
  if (refreshCircuitHalfOpen(entry, nowMs)) return false;
  return nowMs < entry.openUntil;
}

export function getTerminalCircuitState(ctx, term) {
  const t = String(term ?? '').trim();
  if (!t) return null;
  const store = getProjectBreakerStore(ctx);
  const entry = store.entries.get(t);
  if (!entry) return null;
  const nowMs = typeof ctx?.now === 'function' ? ctx.now() : Date.now();
  if (entry.openUntil > 0 && nowMs >= entry.openUntil) return null;
  return { term: t, ...entry };
}

function resolveRoleForBreakerTerm(ctx, address) {
  const root = ctx?.root;
  if (!root) return null;
  const target = String(address ?? '').trim();
  if (!target) return null;
  const store = getProjectBreakerStore(ctx);
  const lastAddrByName = store.lastAddrByName instanceof Map ? store.lastAddrByName : null;
  try {
    const roster = parseRoster(root);
    for (const m of roster.members) {
      const mt = String(m?.hcTerm ?? '').trim();
      if (!mt || mt === '—') continue;
      if (mt === target) return m.role;
      if (lastAddrByName && lastAddrByName.get(mt) === target) return m.role;
    }
  } catch { /* roster 缺失或不可读 */ }
  return null;
}

function notifyCircuitOpened(ctx, canonicalTerm, reasonCode, entry) {
  if (!entry || entry.alerted) return;
  entry.alerted = true;
  const root = ctx?.root;
  const nowMs = typeof ctx?.now === 'function' ? ctx.now() : Date.now();
  const targetRole = resolveRoleForBreakerTerm(ctx, canonicalTerm);
  const logLine = `[courier] circuit_open term=${canonicalTerm} role=${targetRole || '-'} reason=${reasonCode} failures=${entry.failures} cooldownMs=${HC_CIRCUIT_COOLDOWN_MS}`;
  if (typeof ctx?.log === 'function') {
    try { ctx.log(logLine); } catch { /* ignore */ }
  } else {
    console.warn(logLine);
  }
  if (!root) return;
  if (targetRole) {
    try {
      appendMailLog(root, targetRole, 'circuit_open', {
        from: 'courier',
        to: targetRole,
        id: '-',
        reason: `${canonicalTerm}:${reasonCode}`,
      });
    } catch { /* 日志失败不阻塞熔断 */ }
  }
  let mode = 'M';
  try { mode = parseRoster(root).mode === 'S' ? 'S' : 'M'; } catch { /* 默认 M */ }
  const leader = leaderRoleFor(root);
  const roleLabel = targetRole ? `（${targetRole}）` : '';
  const summary = `终端 ${canonicalTerm}${roleLabel} 连续 ${entry.failures} 次 hc 失败（${reasonCode}），已暂停对该终端投递 5 分钟（信件保留在队列不丢；到期自动恢复尝试）`;
  if (mode === 'M' && leader && targetRole !== leader) {
    try {
      enqueueMail(root, {
        from: 'courier',
        to: leader,
        type: 'mail_circuit_open',
        system: true,
        now: nowMs,
        signed: `[from: courier] [投递熔断] ${summary}`,
      });
      kickMail(root, leader);
    } catch { /* 告警入队失败不阻断熔断 */ }
  } else {
    try { appendWatchdogEvent(root, 'mail_circuit_open', summary); } catch { /* ignore */ }
  }
}

function classifyHcOutcome(cmd, res) {
  if (res?.circuitOpen) return { ok: false, circuitAlreadyOpen: true, kind: 'other', failureCode: 'circuit_open' };
  if (res?.timedOut === true || res?.error === 'hc_timeout' || res?.status === 124) {
    return {
      ok: false,
      kind: cmd === 'read' ? 'read' : cmd === 'get' ? 'get' : 'other',
      failureCode: cmd === 'read' ? 'read_timeout' : 'hc_timeout',
    };
  }
  if (cmd === 'get') {
    if (!res) return { ok: false, kind: 'get', failureCode: 'get_failed' };
    if (!res.error && res.status === 0) {
      try {
        const j = JSON.parse(String(res.out ?? ''));
        if (j?.error) {
          const msg = String(j.error?.message ?? j.error ?? '');
          if (HC_GET_NOT_FOUND_RE.test(msg)) return { ok: true, kind: 'get', notFound: true };
          return { ok: false, kind: 'get', failureCode: 'get_failed' };
        }
        return {
          ok: true,
          kind: 'get',
          name: String(j?.name ?? '').trim() || null,
          address: String(j?.address ?? '').trim() || null,
        };
      } catch {
        return { ok: false, kind: 'get', failureCode: 'get_bad_json' };
      }
    }
    if (!res.error && HC_GET_NOT_FOUND_RE.test(`${res.err ?? ''}\n${res.out ?? ''}`)) {
      return { ok: true, kind: 'get', notFound: true };
    }
    return { ok: false, kind: 'get', failureCode: res.error ? sanitizeReasonCode(res.error) : 'get_failed' };
  }
  if (cmd === 'read') {
    if (!res || res.error || res.status !== 0) {
      return { ok: false, kind: 'read', failureCode: res?.error ? sanitizeReasonCode(res.error) : 'read_failed' };
    }
    const rawOut = String(res.out ?? '');
    if (rawOut.trimStart().startsWith('{')) {
      try {
        const j = JSON.parse(rawOut);
        if (j?.error) return { ok: false, kind: 'read', failureCode: sanitizeReasonCode(j.error?.message ?? j.error) };
      } catch { /* 非 JSON 视为纯文本 */ }
    }
    return { ok: true, kind: 'read' };
  }
  if (cmd === 'keys' || cmd === 'label') {
    if (!res || res.error || res.status !== 0) {
      return { ok: false, kind: 'other', failureCode: res?.error ? sanitizeReasonCode(res.error) : `${cmd}_failed` };
    }
    return { ok: true, kind: 'other' };
  }
  return { ok: true, kind: 'other' };
}

function recordHcOutcome(ctx, cmd, rawTerm, res) {
  if (!HC_TERM_CMDS.has(cmd)) return;
  const term = String(rawTerm ?? '').trim();
  if (!term) return;
  const store = getProjectBreakerStore(ctx);
  const outcome = classifyHcOutcome(cmd, res);
  if (outcome.circuitAlreadyOpen) return;
  const nowMs = typeof ctx?.now === 'function' ? ctx.now() : Date.now();

  if (cmd === 'get') {
    if (outcome.ok) {
      if (outcome.notFound) return;
      const addr = outcome.address || '';
      const name = outcome.name || '';
      if (!addr) return;
      store.knownAddresses.add(addr);
      if (name && name !== addr) {
        store.knownNames.add(name);
        store.lastAddrByName.set(name, addr);
      }
      if (term !== addr) {
        store.knownNames.add(term);
        store.lastAddrByName.set(term, addr);
      }
      const entry = store.entries.get(addr);
      if (!entry) return;
      refreshCircuitHalfOpen(entry, nowMs);
      // I-158：hc read 持续挂死期间 hc get 仍能秒回；get 成功不得冲掉之前的 read 失败计数或半开探针。
      if (entry.lastFailKind === 'read' || entry.halfOpen || entry.openUntil > 0) return;
      entry.failures = 0;
      entry.lastFailKind = null;
      entry.lastReason = null;
      entry.openUntil = 0;
      entry.halfOpen = false;
      entry.halfOpenAt = 0;
      entry.alerted = false;
      entry.recoveredAt = nowMs;
      entry.lastUpdatedAt = nowMs;
      return;
    }
    // hc get 自身失败/超时且未获 address：席位名绝不写入 store.entries，防止阻塞发现新拉起的同名终端。
    if (!store.knownAddresses.has(term) || store.knownNames.has(term)) return;
  }

  const targetAddr = term;
  let entry = store.entries.get(targetAddr);
  if (entry) refreshCircuitHalfOpen(entry, nowMs);

  if (outcome.ok) {
    if (!entry) return;
    if (outcome.kind === 'other' && entry.lastFailKind !== 'other') return;
    entry.failures = 0;
    entry.lastFailKind = null;
    entry.lastReason = null;
    entry.openUntil = 0;
    entry.halfOpen = false;
    entry.halfOpenAt = 0;
    entry.alerted = false;
    entry.recoveredAt = nowMs;
    entry.lastUpdatedAt = nowMs;
    return;
  }

  if (!entry) {
    entry = { failures: 0, lastFailKind: null, lastReason: null, openUntil: 0, alerted: false, halfOpen: false, halfOpenAt: 0, recoveredAt: 0, lastUpdatedAt: nowMs };
    store.entries.set(targetAddr, entry);
  }
  entry.failures += 1;
  entry.lastFailKind = outcome.kind;
  entry.lastReason = outcome.failureCode;
  entry.recoveredAt = 0;
  entry.lastUpdatedAt = nowMs;
  if (entry.failures >= HC_CIRCUIT_FAILURE_THRESHOLD && entry.openUntil === 0) {
    entry.openUntil = nowMs + HC_CIRCUIT_COOLDOWN_MS;
    entry.halfOpen = false;
    entry.halfOpenAt = 0;
    notifyCircuitOpened(ctx, targetAddr, outcome.failureCode, entry);
  }
}

/** 投递员统一异步 hc 入口：带熔断短接、server 读写分离超时封顶（读 ≤2s / 写keys ≤15s）与失败计数。 */
export async function runHcAsync(ctx, args, timeoutMs = 15_000) {
  const list = Array.isArray(args) ? args : [];
  const cmd = String(list[0] ?? '');
  const rawTerm = HC_TERM_CMDS.has(cmd) ? String(list[1] ?? '').trim() : '';
  if (rawTerm && isTerminalCircuitOpen(ctx, rawTerm)) {
    return { status: 1, out: '', err: 'circuit_open', error: 'circuit_open', circuitOpen: true, timedOut: false };
  }
  const cap = Number(ctx?.hcTimeoutMs);
  const baseMs = Math.max(50, Number(timeoutMs) || 15_000);
  let effMs = baseMs;
  if (Number.isFinite(cap) && cap > 0) {
    if (cmd === 'keys') {
      const rawWriteCap = Number(ctx?.hcWriteTimeoutMs);
      const writeCap = Number.isFinite(rawWriteCap) && rawWriteCap > 0 ? rawWriteCap : SERVER_MAIL_HC_WRITE_TIMEOUT_MS;
      effMs = Math.min(baseMs, writeCap);
    } else {
      effMs = Math.min(baseMs, cap);
    }
  }
  // 通道 ctx 的 hcAsync 包装（见 mail/steps/dispatch.mjs::deliverBatchUnified）内部已经过
  // runHcAsync（含单终端熔断记录）；这里直接委托，避免同一次 read/get 被双重建账。
  if (typeof ctx?.hcAsync === 'function' && ctx.hcAsync.codinghubChannelHcAsync === true) {
    return Promise.resolve(ctx.hcAsync(list, effMs));
  }
  const fn = typeof ctx?.hcAsync === 'function'
    ? ctx.hcAsync
    : typeof ctx?.hc === 'function' && ctx.hc !== hc
      ? ctx.hc
      : hcAsyncDefault;
  if (typeof fn !== 'function') {
    return { status: 1, out: '', err: 'no_hc', error: 'no_hc', timedOut: false };
  }
  let res;
  try {
    res = await Promise.resolve(fn(list, effMs));
  } catch (e) {
    res = { status: 1, out: '', err: String(e?.message ?? e), error: String(e?.message ?? e), timedOut: false };
  }
  recordHcOutcome(ctx, cmd, rawTerm, res);
  return res;
}

/**
 * 装配投递员 ctx：显式注入项最优先；未注入项回落默认实现（spawn async hc /
 * pty-lock.mjs::pasteTextNoEnter / 真实原生 socket / 空 gate / 系统时钟）。

// ---------- 基础探测 ----------

/**
 * I-191：parseHcTerminal 只做通用归一，不携带 herdr 原始 agent/foreground；
 * 这里保留这两项原始字段，供投递前身份初判（agent 与前台 argv 的引擎映射）使用。
 */
function withHerdrIdentity(parsed, rawJson) {
  if (!parsed || typeof parsed !== 'object') return parsed;
  if (typeof rawJson?.agent === 'string') parsed.agent = rawJson.agent;
  if (rawJson?.foreground && typeof rawJson.foreground === 'object') parsed.foreground = rawJson.foreground;
  return parsed;
}

/** hc get 包装（异步，供投递链路）：返回 parseHcTerminal 形状或 { error }；绝不抛错。 */
export async function safeGetAsync(ctx, term) {
  try {
    const r = await runHcAsync(ctx, ['get', String(term ?? '')], 15_000);
    if (r?.circuitOpen) return { error: 'circuit_open', circuitOpen: true };
    if (!r || r.error || r.status !== 0) return { error: String(r?.err || r?.error || 'hc get 失败') };
    const j = JSON.parse(r.out);
    if (j?.error) return { error: String(j.error.message ?? 'hc get 错误') };
    return withHerdrIdentity(parseHcTerminal(j), j);
  } catch (e) {
    return { error: String(e?.message ?? e) };
  }
}

/** 同步 hc get 包装（兼容 rotate.mjs / sync 外部调用方；可注入 ctx.hc）：返回 parseHcTerminal 形状或 { error }。 */
export function safeGet(ctx, term) {
  try {
    const r = ctx.hc(['get', String(term ?? '')], 15_000);
    if (!r || r.error || r.status !== 0) return { error: String(r?.err || r?.error || 'hc get 失败') };
    const j = JSON.parse(r.out);
    if (j?.error) return { error: String(j.error.message ?? 'hc get 错误') };
    return withHerdrIdentity(parseHcTerminal(j), j);
  } catch (e) {
    return { error: String(e?.message ?? e) };
  }
}

/**
 * I-191：把 herdr 上报的身份标签经引擎注册表映射为平台引擎 id（零引擎名字面量）。
 * 依次尝试原样与大小写归一后的 hc agent 映射 / 引擎 id；未注册（shell、未知进程）返回 null。
 */
function mapHerdrIdentityToEngine(label) {
  const raw = String(label ?? '').trim();
  if (!raw) return null;
  for (const candidate of [raw, raw.toLowerCase()]) {
    const mapped = engineFromHcAgent(candidate);
    if (mapped) return mapped;
    if (hasEngine(candidate)) return candidate;
  }
  return null;
}

/**
 * I-191 投递前 herdr 身份初判（checkGate / 硬通道 / 分派器共用的纯函数，永不抛错）：
 * - herdr 明确上报 agent（或 status.app）时，映射不到已注册引擎 → agent_absent（终端里没跑 agent）；
 * - 映射到的引擎与 roster 期望引擎不一致 → agent_mismatch；一致则放行；
 * - herdr 未上报 agent 时保持旧版兼容：无 status 且前台也识别不出引擎 → agent_absent；
 *   前台明确识别出异种已注册引擎 → agent_mismatch；其余情况放行（交给后续读屏门禁）。
 * 期望引擎为空时只做「是否 agent」判定，不做异种比对。
 * 返回 { ok, hold, reason, mapped, reported, detected }。
 */
export function checkHerdrAgentIdentity(rawGet, expectedEngine) {
  const g = rawGet && typeof rawGet === 'object' && !rawGet.error ? rawGet : null;
  const expected = String(expectedEngine ?? '').trim().toLowerCase();
  if (!g || g.state !== 'live') {
    return { ok: true, hold: null, reason: null, mapped: null, reported: '', detected: null };
  }
  const rawAgent = typeof g.agent === 'string' ? g.agent.trim() : '';
  const statusApp = typeof g.status?.app === 'string' ? g.status.app.trim() : '';
  const reported = rawAgent || statusApp;
  if (reported) {
    const mapped = mapHerdrIdentityToEngine(reported);
    if (!mapped) {
      return {
        ok: false, hold: 'agent_absent', mapped: null, reported,
        reason: `herdr_agent_not_registered:${reported}`, detected: detectLivePaneEngine(g),
      };
    }
    if (expected && mapped !== expected) {
      return {
        ok: false, hold: 'agent_mismatch', mapped, reported,
        reason: `herdr_agent_mismatch:${reported}->${mapped}!=${expected}`, detected: mapped,
      };
    }
    return { ok: true, hold: null, reason: null, mapped, reported, detected: mapped };
  }
  const detected = detectLivePaneEngine(g);
  if (!detected) {
    if (g.status == null) {
      return { ok: false, hold: 'agent_absent', mapped: null, reported: '', detected: null, reason: 'herdr_agent_absent' };
    }
    return { ok: true, hold: null, reason: null, mapped: null, reported: '', detected: null };
  }
  if (expected && detected !== expected) {
    return {
      ok: false, hold: 'agent_mismatch', mapped: detected, reported: '', detected,
      reason: `detected_engine_mismatch:${detected}!=${expected}`,
    };
  }
  return { ok: true, hold: null, reason: null, mapped: detected, reported: '', detected };
}

/**
 * 080 S6：把一次通道尝试并入信件当前的 fallbackTrail（重读盘上记录，避免用批次里的陈旧副本覆盖

/** G1：只有 herdr 明确报告 idle/done 才算「确认 idle」；status 为空/未知一律未确认。 */
export function isConfirmedIdleStatus(g) {
  return Boolean(g && !g.error && ['idle', 'done'].includes(String(g.status?.state ?? '')));
}

// ---------- D2 投递门禁 ----------

/**
 * 读看门狗账本（work/status/watchdog.md `<!-- machine -->` 块）该成员的异常种类（D2 第 4 条）：
 * broken=映射断裂 ｜ survivor=原生幸存 ｜ down=自愈失败（st=down 或 healFailures>0）
 * ｜ rss=内存过载（rssWarned）｜ false_idle=假闲置（falseIdleMtimeMs）。无异常/读不了 → null。
 */
export function readWatchdogAnomaly(root, role) {
  try {
    const text = readFileSync(join(root, 'work', 'status', 'watchdog.md'), 'utf8');
    const machine = JSON.parse(WATCHDOG_LEDGER_RE.exec(text)?.[1] ?? '{}');
    const st = machine?.members?.[role];
    if (!st || typeof st !== 'object') return null;
    if (st.st === 'broken') return 'broken';
    if (st.st === 'survivor') return 'survivor';
    if (st.st === 'down' || (Number(st.healFailures) || 0) > 0) return 'down';
    if (st.rssWarned === true) return 'rss';
    if (st.falseIdleMtimeMs != null) return 'false_idle';
    return null;
  } catch { return null; }
}

/** 重生闸门放行批（D3 / C154 二.1）：整批皆为 rotate 发件人的 system 信。 */
function isRotateSystemLetter(l) {
  return Boolean(l) && l.from === 'rotate' && l.system === true;
}

/** 整批非空且全部为 from=rotate && system=true（含单封信的 PTY 分支）。 */
export function isAllRotateSystemBatch(letters) {
  return Array.isArray(letters) && letters.length > 0 && letters.every(isRotateSystemLetter);
}

/**
 * D2 投递门禁（每次投递前逐项判定）：no_route → dead；terminal_absent / paused / watchdog_<种类> /
 * rotating / blocked / no_input_box → hold；全部通过 → pass。opts.systemOnly=true 时（整批皆 system 信）
 * 重生门放行（D2 第 5 条；其余门对 system 信照常生效）。opts.letters 可指定本次判定批（拆批用；
 * 缺省读该收件人全队列）。只判门禁，不改任何信件状态。
 * D3 / C154 二.1：全批为重生期 rotate system 信时，暂停（D2-3）与看门狗异常（D2-4）两道闸门放行；
 * blocked / terminal_absent / circuit_open / no_input_box 等其余门照常拦。
 * opts.requireScreen=false（通道循环自带读屏校验的不读屏通道）时跳过 D2-7 读屏门，
 * 其余 D2 门禁（no_route / circuit_open / terminal_absent / I-191 / paused / watchdog_* /
 * rotating / blocked）一律照常执行。
 * 返回 { pass, dead, hold, rotating, status, recognition, term, engine }。
 */
export async function checkGate(ctx, member, { systemOnly = false, letters = null, requireScreen = true } = {}) {
  const out = { pass: false, dead: null, hold: null, rotating: false, status: null, recognition: null, term: null, engine: null };
  if (!member || !member.role) { out.dead = 'no_route'; return out; }
  const term = member.hcTerm;
  out.engine = String(member.engine ?? '');
  if (!term || term === '—') { out.dead = 'no_route'; return out; } // D2-1 roster 无此职位/未锁终端
  out.term = term;
  if (isTerminalCircuitOpen(ctx, term)) { out.hold = 'circuit_open'; return out; }
  const g = await safeGetAsync(ctx, term);
  if (g?.error === 'circuit_open' || isTerminalCircuitOpen(ctx, term)) { out.hold = 'circuit_open'; return out; }
  if (!g || g.error || g.state !== 'live') { out.hold = 'terminal_absent'; return out; } // D2-2 终端不在场
  out.term = paneTerm(g, term);
  out.status = g.status ?? null;
  // I-191：投递前 herdr 身份初判（terminal_absent 之后、读屏之前）——身份不符/无 agent 即留局，不读屏不投递。
  const identity = checkHerdrAgentIdentity(g, member.engine);
  if (!identity.ok) {
    out.hold = identity.hold;
    out.identityReason = identity.reason;
    return out;
  }
  const queued = Array.isArray(letters) ? letters : listQueue(ctx.root, member.role);
  const rotating = Boolean(rotatingStateSafe(ctx.root, member.role, g.labels ?? {}));
  out.rotating = rotating;
  const allRotateSystem = isAllRotateSystemBatch(queued);
  if (!(allRotateSystem && rotating)) {
    if (isMemberPaused(ctx.root, member)) { out.hold = 'paused'; return out; } // D2-3 roster 暂停
    const wd = readWatchdogAnomaly(ctx.root, member.role);
    if (wd) {
      // C081（S7 第 7 条）+ C085：敲门信不得被自己的门禁拦截——本批判定全部为看门狗自身
      // watchdog_inquiry（system:true）敲门信时，D2 第 4 条「看门狗判异常（含假闲置）→ 留局」放行
      // （否则假闲置标记先置位会把复审信扣死）；混合队列由 runCourierTick 拆出敲门子批传入 letters，
      // 普通信照常 hold，第 6 条 blocked / 第 7 条无输入框照常留局。
      const allKnock = queued.length > 0 && queued.every((l) => l.from === 'watchdog' && l.type === 'watchdog_inquiry');
      if (!allKnock) { out.hold = `watchdog_${wd}`; return out; }
    }
  }
  if (rotating && !systemOnly) { out.hold = 'rotating'; return out; } // D2-5 重生中（非 system 信）
  if (String(out.status?.state ?? '') === 'blocked') { out.hold = 'blocked'; return out; } // D2-6 herdr blocked 任意 kind
  if (isTerminalCircuitOpen(ctx, out.term)) { out.hold = 'circuit_open'; return out; }
  // 门禁与读屏解耦：通道循环覆盖读屏校验（无 screen 步骤的通道）时不再在门禁阶段读屏。
  if (requireScreen !== true) { out.pass = true; return out; }
  const scr = await readScreenPair(ctx, out.term, out.engine);
  if (scr.error === 'circuit_open' || isTerminalCircuitOpen(ctx, out.term)) { out.hold = 'circuit_open'; return out; }
  if (scr.error || !['ready', 'draft', 'placeholder'].includes(scr.rec.state)) { out.hold = 'no_input_box'; return out; } // D2-7 输入框未正向识别
  out.recognition = scr.rec;
  out.pass = true; // D2-8 working/idle/done 且输入框可识别 → 放行
  return out;
}

/** 从 hc get 原始 JSON 识别目标窗格当前实际运行的引擎（agent → 前台 argv/name → 终端 argv）。 */
export function detectLivePaneEngine(raw) {
  if (!raw || raw.error || raw.state !== 'live') return null;
  const agent = typeof raw.agent === 'string' ? raw.agent.trim() : '';
  if (agent) {
    const mapped = engineFromHcAgent(agent);
    if (mapped) return mapped;
    if (hasEngine(agent)) return agent;
  }
  const fgArgv = Array.isArray(raw.foreground?.argv)
    ? raw.foreground.argv.join(' ')
    : String(raw.foreground?.argv ?? '');
  const fgName = typeof raw.foreground?.name === 'string' ? raw.foreground.name : '';
  const custom = matchCustomShellEngine(fgArgv, fgName);
  if (custom) return custom;
  const specs = Object.values(loadEngines().engines);
  const matchesSpecArgv = (haystack) => {
    for (const spec of specs) {
      if (spec.paneLauncher) {
        const base = String(spec.paneLauncher).trim();
        const stem = base.replace(/\.[^.]+$/, '');
        if (base && (haystack.includes(base) || (stem && haystack.includes(stem)))) return spec.id;
      }
      if (spec.argvRe && spec.argvRe.test(haystack)) return spec.id;
    }
    return null;
  };
  const fgHaystack = [fgArgv, fgName].filter(Boolean).join(' ');
  if (fgHaystack) {
    const hit = matchesSpecArgv(fgHaystack);
    if (hit) return hit;
  }
  const termArgv = Array.isArray(raw.argv) ? raw.argv.join(' ') : String(raw.argv ?? '');
  if (termArgv) {
    const hit = matchesSpecArgv(termArgv);
    if (hit) return hit;
  }
  return null;
}

export { pruneExpiredBreakers, isRotateSystemLetter, rotatingStateSafe };
