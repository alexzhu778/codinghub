// 邮局通道：socket 便捷通道（硬通道，不接受 raw-command）。
// 原 steps/dispatch.mjs 的 D5 适配器原样迁入：按终端的进程树定位跨会话消息 socket 并写一行通知。
// 定位链 = 候选 pid 的 $XDG_RUNTIME_DIR/cc-socks/<pid>.sock（必须是真实 Unix socket 且 /proc/<pid>
// 存在）→ 回落 /proc/<pid>/environ 的 CLAUDE_CODE_MESSAGING_SOCKET → 都没有才回退下一道通道。
// 写线格式（078 O1 实证，Linux 可省 token 首行）：
//   {"type":"user","message":{"role":"user","content":<text>}}\n
import { existsSync, lstatSync, readFileSync } from 'node:fs';
import { createConnection } from 'node:net';
import { join } from 'node:path';
import { readProcEnvVar } from '../../engines.mjs';
import { appendMailLog, applyHold, listQueue } from '../../mail.mjs';
import {
  CLAUDE_SOCKET_DISABLE_ENV, CLAUDE_SOCKET_ENV, CLAUDE_SOCKET_MIN_PID_ROOT, CLAUDE_SOCKET_TIMEOUT_MS, PREVIEW_MS,
  appendHoldLogOnce, courierAbort, markLettersNotified, nextNotificationId, queuedLetter, readdirSyncSafe,
  recordNotifyTrail, sanitizeReasonCode, trailFor, transitionQueued,
} from '../constants.mjs';
import { isConfirmedIdleStatus, isTerminalCircuitOpen, rotatingStateSafe, safeGetAsync } from '../steps/identity.mjs';
import {
  acquireDeliverLock, releaseDeliverLockAsync, renewLocks, setMailPhaseLabelsAsync,
} from '../steps/lock.mjs';
import { waitWithRenew } from '../steps/screen.mjs';
import { composeNotifyText } from '../steps/confirm.mjs';
import { parsePtyLockFromLabels } from '../../pty-lock.mjs';
import { deliverBatchPty } from './pty.mjs';

export const meta = {
  name: 'claude-socket',
  needs: [],
  params: {
    enabled: { type: 'boolean', default: true },
    ackTimeoutMs: { type: 'number', min: 100, max: 30000, default: 1000 },
    visibleTimeoutMs: { type: 'number', min: 500, max: 60000, default: 5000 },
  },
};

const HARD_REJECT_REASONS = new Set([
  'enoent', 'econnrefused', 'test_disabled', 'mock_hc_env', 'terminal_absent', 'env_missing',
  'invalid_pid_root', 'disabled', 'invalid_params', 'empty_text',
]);

function isPlainObject(value) {
  return value !== null && typeof value === 'object' && !Array.isArray(value);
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
    } else {
      errors.push(`${key}: unsupported type ${spec.type}`);
      continue;
    }
    normalized[key] = value;
  }
  return errors.length > 0 ? { ok: false, errors } : { ok: true, params: normalized };
}

function memberTerm(member) {
  return String(member?.hcTerm ?? member?.term ?? member?.terminal ?? '');
}

/** C109/S6：写入前按当前未读数生成通知；全部被 read 读光时返回 null。 */
function currentNotifyText(root, role, notificationId) {
  const unread = listQueue(root, role).length;
  return unread > 0 ? composeNotifyText(unread, notificationId, { root }) : null;
}

/**
 * probe：检查禁用环境变量 / 终端在场 / 候选 socket 存在；测试注入（ctx.claudeSocketSend）时直接可用。
 * 通过返回 { ok: true, socketPath? , source? }；失败返回 { ok: false, reason }。
 */
export async function probe(ctx, member, params = {}) {
  const validated = validateParams(params);
  if (!validated.ok) return { ok: false, reason: 'invalid_params', errors: validated.errors };
  const p = validated.params;
  if (!p.enabled) return { ok: false, reason: 'disabled' };
  if (typeof ctx?.claudeSocketProbe === 'function') return ctx.claudeSocketProbe(ctx, member, p);
  // 隔离测试注入的发送器（buildCourierCtx 显式注入）：无需真实 socket 即可投递。
  if (ctx?.claudeSocketSendInjected === true && typeof ctx.claudeSocketSend === 'function') {
    return { ok: true, source: 'injected' };
  }
  // 直接注入的自定义发送器（未带默认实现标记）：视为可用，交由 deliver 的真实结果判定。
  if (typeof ctx?.claudeSocketSend === 'function' && ctx.claudeSocketSend.codinghubDefaultSocketSend !== true) {
    return { ok: true, source: 'injected' };
  }
  if (process.env[CLAUDE_SOCKET_DISABLE_ENV] === '1') return { ok: false, reason: 'test_disabled' };
  if (process.env.HC_BIN) return { ok: false, reason: 'mock_hc_env' };
  const term = memberTerm(member);
  const info = await safeGetAsync(ctx, term);
  if (!info || info.error || info.state !== 'live') return { ok: false, reason: 'terminal_absent' };
  const roots = [Number(info.fgPid), Number(info.pid)].filter((n) => Number.isInteger(n) && n > 0);
  if (roots.length === 0 || roots.some((pid) => pid < CLAUDE_SOCKET_MIN_PID_ROOT)) {
    return { ok: false, reason: 'invalid_pid_root' };
  }
  const candidates = claudeSocketCandidatePids(roots, '/proc');
  const socksDir = resolveClaudeSocksDir({});
  if (socksDir) {
    for (const pid of candidates) {
      if (!existsSync(join('/proc', String(pid)))) continue;
      const sockPath = join(socksDir, `${pid}.sock`);
      try {
        if (lstatSync(sockPath).isSocket()) return { ok: true, socketPath: sockPath };
      } catch { /* 不是 socket */ }
    }
  }
  for (const pid of candidates) {
    const socketPath = readProcEnvVar(pid, CLAUDE_SOCKET_ENV, '/proc');
    if (socketPath) return { ok: true, socketPath };
  }
  return { ok: false, reason: 'env_missing' };
}

/** socket 发送与判败时限竞争；超时返回 unknown/ack_timeout（判败由统一投递循环决定）。 */
function raceAck(promise, timeoutMs) {
  const limit = Math.max(1, Number(timeoutMs) || 1000);
  let timer = null;
  const timeout = new Promise((resolve) => {
    timer = setTimeout(() => resolve({ timedOut: true }), limit);
  });
  const settled = Promise.resolve(promise).then(
    (value) => ({ timedOut: false, value }),
    (error) => ({ timedOut: false, error: error ?? new Error('send_failed') }),
  );
  return Promise.race([settled, timeout]).finally(() => clearTimeout(timer));
}

/**
 * deliver：写一行通知。ackTimeoutMs 内无错返回 ⇒ queued（收到 receipt）；
 * 明确拒连 / ENOENT / 不可用 ⇒ rejected；超时无回执 ⇒ unknown / ack_timeout。
 */
export async function deliver(ctx, member, payload, params = {}) {
  const validated = validateParams(params);
  if (!validated.ok) return { outcome: 'rejected', reason: 'invalid_params', errors: validated.errors };
  const p = validated.params;
  if (!p.enabled) return { outcome: 'rejected', reason: 'disabled' };
  const kind = payload?.kind ?? 'mail-notify';
  if (kind === 'raw-command') return { outcome: 'rejected', reason: 'raw_command_unsupported' };
  if (kind !== 'mail-notify') return { outcome: 'rejected', reason: `unsupported_payload_kind:${kind}` };
  const text = typeof payload?.text === 'string' ? payload.text : '';
  if (text.length === 0) return { outcome: 'rejected', reason: 'empty_text' };

  const term = memberTerm(member);
  const send = typeof ctx?.claudeSocketSend === 'function'
    ? ctx.claudeSocketSend(term, text)
    : claudeSocketSendViaProc(ctx, term, text, {});
  const raced = await raceAck(send, p.ackTimeoutMs);
  if (raced.timedOut) return { outcome: 'unknown', reason: 'ack_timeout' };
  if (raced.error !== undefined) {
    return { outcome: 'unknown', reason: `ack_lost:${sanitizeReasonCode(raced.error?.message ?? raced.error)}` };
  }
  const res = isPlainObject(raced.value) ? raced.value : null;
  if (res?.ok === true) {
    return { outcome: 'queued', receipt: isPlainObject(res.receipt) ? res.receipt : { via: meta.name } };
  }
  const reason = sanitizeReasonCode(res?.reason ?? res?.error ?? 'failed');
  if (reason === 'timeout') return { outcome: 'unknown', reason: 'ack_timeout' };
  return { outcome: HARD_REJECT_REASONS.has(reason) ? 'rejected' : 'unknown', reason };
}

/** idle：基于 hc get 的 status.state 判断空闲（source 固定 hc_status）。 */
export async function idle(ctx, member, params = {}) {
  const validated = validateParams(params);
  if (!validated.ok) return { idle: false, source: 'hc_status', reason: 'invalid_params', errors: validated.errors };
  if (!validated.params.enabled) return { idle: false, source: 'hc_status', reason: 'disabled' };
  const g = await safeGetAsync(ctx, memberTerm(member));
  if (!g || g.error || g.state !== 'live') {
    return { idle: false, source: 'hc_status', reason: sanitizeReasonCode(g?.error ?? 'terminal_absent') };
  }
  const state = String(g.status?.state ?? '');
  return { idle: isConfirmedIdleStatus(g), source: 'hc_status', state };
}

/** inject：硬通道不改启动参数。 */
export function inject(engine, launchPath, params = {}) {
  void engine; void launchPath; void params;
  return { argv: [], env: {}, files: [] };
}

// ---------- D5 socket 定位与写入（原 steps/dispatch.mjs 原样迁入；测试一律注入假 socket） ----------

/**
 * 解析 claude cc-socks 目录：显式参数 > CODINGHUB_CLAUDE_SOCK_DIR > XDG_RUNTIME_DIR/cc-socks >
 * /run/user/<uid>/cc-socks。返回 '' 表示无可用目录（跳过 pid socket 定位，直接走 environ 兜底）。
 */
function resolveClaudeSocksDir({ xdgRuntimeDir = null, ccSocksDir = null } = {}) {
  const explicit = String(ccSocksDir ?? '').trim() || String(process.env.CODINGHUB_CLAUDE_SOCK_DIR ?? '').trim();
  if (explicit) return explicit;
  let runtimeDir = String(xdgRuntimeDir ?? '').trim() || String(process.env.XDG_RUNTIME_DIR ?? '').trim();
  if (!runtimeDir && typeof process.getuid === 'function') runtimeDir = `/run/user/${process.getuid()}`;
  return runtimeDir ? join(runtimeDir, 'cc-socks') : '';
}

/** 候选 pid（I-127）：fgPid 优先 → pid → 各自子树中 cmdline 含 claude 的后代；去重保序。 */
function claudeSocketCandidatePids(roots, procRoot) {
  const out = [];
  const add = (pid) => {
    const n = Number(pid);
    if (Number.isInteger(n) && n > 0 && !out.includes(n)) out.push(n);
  };
  for (const pid of roots) add(pid);
  for (const rootPid of roots) {
    for (const pid of descendantPids(rootPid, procRoot)) {
      if (/claude/i.test(readCmdline(pid, procRoot))) add(pid);
    }
  }
  return out;
}

/**
 * 默认 claude socket 发送（D5 / I-127）：定位链 = 候选 pid 的 $XDG_RUNTIME_DIR/cc-socks/<pid>.sock
 * （必须为真实 Unix socket，且 /proc/<pid> 存在）→ 回落 /proc/<pid>/environ 的
 * CLAUDE_CODE_MESSAGING_SOCKET → 都没有才 env_missing 回退 PTY。写线格式（078 O1 实证，Linux 可省
 * token 首行）：{"type":"user","message":{"role":"user","content":<text>}}\n。超时 5s。
 * HC_BIN 已设（测试隔离）⇒ 直接 { ok:false, reason:'mock_hc_env' }，绝不连生产 socket。
 */
export async function claudeSocketSendViaProc(ctx, term, text, { procRoot = '/proc', xdgRuntimeDir = null, ccSocksDir = null } = {}) {
  // C105：测试隔离开关先于一切 hc get / /proc 扫描 / socket 连接生效。
  if (process.env[CLAUDE_SOCKET_DISABLE_ENV] === '1') return { ok: false, reason: 'test_disabled' };
  if (process.env.HC_BIN) return { ok: false, reason: 'mock_hc_env' };
  const info = await safeGetAsync(ctx, term);
  if (!info || info.error || info.state !== 'live') return { ok: false, reason: 'terminal_absent' };
  const roots = [Number(info.fgPid), Number(info.pid)].filter((n) => Number.isInteger(n) && n > 0);
  // C105：pid/fgPid 为 init/内核线程/兜底 1..2 时绝不从该根做全机后代扫描。
  if (roots.length === 0 || roots.some((pid) => pid < CLAUDE_SOCKET_MIN_PID_ROOT)) {
    return { ok: false, reason: 'invalid_pid_root' };
  }
  const candidates = claudeSocketCandidatePids(roots, procRoot);
  // I-127：优先按主进程 pid 定位 cc-socks/<pid>.sock。只认真实 Unix socket；普通文件/目录/不存在一律跳过。
  const socksDir = resolveClaudeSocksDir({ xdgRuntimeDir, ccSocksDir });
  if (socksDir) {
    for (const pid of candidates) {
      // 防假 pid 误碰宿主真实 /run/user/<uid>/cc-socks/<pid>.sock：pid 必须在当前 procRoot 中存在。
      if (!existsSync(join(procRoot, String(pid)))) continue;
      const sockPath = join(socksDir, `${pid}.sock`);
      try {
        if (!lstatSync(sockPath).isSocket()) continue;
      } catch { continue; }
      return claudeSocketWrite(sockPath, text);
    }
  }
  for (const pid of candidates) {
    const socketPath = readProcEnvVar(pid, CLAUDE_SOCKET_ENV, procRoot);
    if (socketPath) return claudeSocketWrite(socketPath, text);
  }
  return { ok: false, reason: 'env_missing' };
}

/** 单次 socket 写（078 O1 协议；投递即成，不等待回执）。 */
function claudeSocketWrite(socketPath, text, timeoutMs = CLAUDE_SOCKET_TIMEOUT_MS) {
  return new Promise((resolve) => {
    let done = false;
    let sock = null;
    const finish = (res) => {
      if (done) return;
      done = true;
      clearTimeout(timer);
      try { sock?.destroy(); } catch { /* 已断开 */ }
      resolve(res);
    };
    const timer = setTimeout(() => finish({ ok: false, reason: 'timeout' }), timeoutMs);
    try { sock = createConnection(socketPath); } catch (e) {
      clearTimeout(timer);
      return resolve({ ok: false, reason: e?.code === 'ENOENT' ? 'enoent' : 'error' });
    }
    sock.on('connect', () => {
      try {
        sock.write(`${JSON.stringify({ type: 'user', message: { role: 'user', content: String(text ?? '') } })}\n`);
        sock.end();
        setTimeout(() => finish({ ok: true }), 300); // 写入即认为已入队（官方语义）
      } catch (e) { finish({ ok: false, reason: sanitizeReasonCode(e?.code ?? e) }); }
    });
    sock.on('error', (e) => finish({ ok: false, reason: e?.code === 'ENOENT' ? 'enoent' : e?.code === 'ECONNREFUSED' ? 'econnrefused' : sanitizeReasonCode(e?.code ?? e) }));
  });
}

function readCmdline(pid, procRoot) {
  try { return readFileSync(join(procRoot, String(pid), 'cmdline'), 'utf8').replace(/\0/g, ' '); } catch { return ''; }
}

/** /proc 子树扫描（真实实现专用）：parent 的全部后代 pid；任何失败返回空数组。 */
function descendantPids(parentPid, procRoot = '/proc') {
  const out = [];
  try {
    const parents = new Map();
    for (const name of readdirSyncSafe(procRoot)) {
      if (!/^\d+$/.test(name)) continue;
      try {
        const stat = readFileSync(join(procRoot, name, 'stat'), 'utf8');
        const rp = stat.lastIndexOf(')');
        if (rp < 0) continue;
        const ppid = Number(stat.slice(rp + 2).trim().split(/\s+/)[1]);
        if (Number.isInteger(ppid)) parents.set(Number(name), ppid);
      } catch { /* 进程已退出 */ }
    }
    let frontier = [Number(parentPid)];
    for (let hop = 0; hop < 32 && frontier.length > 0; hop++) {
      const next = [];
      for (const [pid, ppid] of parents) {
        if (frontier.includes(ppid) && !out.includes(pid) && pid !== Number(parentPid)) { out.push(pid); next.push(pid); }
      }
      frontier = next;
    }
  } catch { /* /proc 不可读 */ }
  return out;
}

/**
 * claude socket 直投（D5 + S2 统一预告）：.deliver.lock 保护 preview+send（非 PTY 锁）；
 * preview 前先把信件置 sending/via=claude-socket 防并发选批；preview 10s 后复查终端再写 socket。
 * 零 PTY_LOCK/零暂存；任何路径 finally 清 preview 标签/gate 并释放投递锁。
 * 失败/throw → mail.log 记 claude_socket_<code>，同轮退回 PTY（previewDone=true，只补稳定+锁）。
 */
export async function deliverBatchClaudeSocket(ctx, member, letters, spec, opts = {}) {
  const root = ctx.root;
  const role = member.role;
  const term = member.hcTerm;
  const engine = String(member.engine ?? '');
  const systemOnly = letters.every((l) => l.system === true);
  const firstId = letters[0]?.id ?? '';
  const result = { role, adapter: 'claude-socket', outcome: 'error', notified: [] };
  // C109：socket 通道同样只发一行通知，不再发信件正文。
  const notification = opts.notification && opts.notification.id
    ? { count: Number(opts.notification.count) || 0, id: String(opts.notification.id) }
    : { count: 0, id: nextNotificationId(ctx.now()) };
  // N 在真正 socket 写入前重算：preview 期间新到的未读同样计入同一条通知。
  const buildNotifyText = () => currentNotifyText(root, role, notification.id);
  let deliverLock = null;
  let previewActive = false;
  let previewStartedMs = 0;
  let lettersInFlight = false;

  const renew = () => renewLocks(ctx, role, deliverLock, null, null);
  const clearPreview = async () => {
    if (!previewActive) return;
    previewActive = false;
    try { ctx.gate.setPhase(term, '', {}); } catch { /* ignore */ }
    if (!isTerminalCircuitOpen(ctx, term)) {
      try { await setMailPhaseLabelsAsync(ctx, term, '', 0); } catch { /* ignore */ }
    }
  };
  const markHold = (reason, { attempt = false } = {}) => {
    for (const l of letters) {
      try {
        applyHold(root, role, l.id, {
          reason, now: ctx.now(),
          patch: attempt ? { attempts: (Number(l.attempts) || 0) + 1 } : {},
        });
      } catch { /* ignore */ }
    }
    return {
      ...result,
      outcome: reason === 'lock_busy' ? 'lock_busy' : 'held',
      hold: reason,
      ...(reason === 'lock_busy' ? { error: 'pty_lock_busy' } : {}),
      notified: [],
    };
  };
  /** socket 写前/预告前复查：存活、blocked、rotating、foreign PTY 锁。 */
  const observe = async () => {
    const g = await safeGetAsync(ctx, term);
    if (g?.error === 'circuit_open' || isTerminalCircuitOpen(ctx, term)) throw courierAbort('circuit_open');
    if (!g || g.error || g.state !== 'live') throw courierAbort('terminal_absent');
    if (String(g.status?.state ?? '') === 'blocked') throw courierAbort('blocked');
    if (!systemOnly) {
      const rotating = rotatingStateSafe(root, role, g.labels ?? {});
      if (rotating) throw courierAbort('rotating');
    }
    if (parsePtyLockFromLabels(g.labels ?? {}, ctx.now())) throw courierAbort('lock_busy');
  };

  try {
    const claim = await acquireDeliverLock(ctx, role);
    if (!claim.ok) return { ...result, outcome: 'lock_busy', error: claim.error };
    deliverLock = { lastRenew: claim.at, token: claim.token };
    try {
      await observe(); // 任何 preview 前：foreign PTY 锁/终端状态
    } catch (e) {
      return markHold(e?.courierAbort ? e.reason : 'internal_error');
    }
    // preview 前置 sending/via=claude-socket：并发 tick 选批（排除 sending）绝不双投；崩溃靠 stale sending 恢复。
    for (const l of letters) {
      try {
        if (transitionQueued(root, role, l.id, {
          state: 'sending', via: 'claude-socket', holdReason: 'send_attempting', notificationId: notification.id,
        })) appendMailLog(root, role, 'sending', { from: l.from ?? '', to: role, id: l.id });
      } catch { /* 单封失败不阻断 */ }
    }
    lettersInFlight = true;

    const until = ctx.now() + PREVIEW_MS;
    previewStartedMs = ctx.now();
    previewActive = true;
    ctx.gate.setPhase(term, 'preview', { until });
    await setMailPhaseLabelsAsync(ctx, term, 'preview', until);
    await waitWithRenew(ctx, PREVIEW_MS, renew, 5_000);
    await renew();
    await clearPreview();

    try {
      await observe(); // 10s 后写前重新观察：期间可能 blocked/rotating/终端消失/foreign 锁
    } catch (e) {
      return markHold(e?.courierAbort ? e.reason : 'internal_error', { attempt: true });
    }

    const notifyText = buildNotifyText();
    if (!notifyText) {
      // 预览期间全部被 read：信已 delivered，绝不写「0 封」通知；finally 清 preview/锁。
      return { ...result, outcome: 'read', hold: 'already_read', notified: [] };
    }
    let r = null;
    try {
      r = await ctx.claudeSocketSend(term, notifyText);
    } catch (e) {
      r = { ok: false, reason: sanitizeReasonCode(e?.message ?? e) };
    }
    if (r && r.ok) {
      // C109：socket 写成功 = 通知已发；信仍留 queue（未读），read 才移 delivered。
      markLettersNotified(root, role, letters, { notificationId: notification.id, now: ctx.now(), via: 'claude-socket', term, engine });
      recordNotifyTrail(root, role, letters, 'claude-socket');
      return { ...result, outcome: 'notified', via: 'claude-socket', notified: letters.map((l) => l.id), notificationId: notification.id };
    }

    const reason = sanitizeReasonCode(r?.reason || r?.error || 'failed');
    if (queuedLetter(root, role, firstId)) appendHoldLogOnce(root, role, firstId, `claude_socket_${reason}`, { from: letters[0]?.from ?? '' });
    // 080 S6：便捷通道失败原因暂存在信件记录里（只写记录不写日志）；PTY 接管后终态合成一行 fallback.log。
    for (const l of letters) {
      try {
        transitionQueued(root, role, l.id, {
          fallbackTrail: trailFor(root, role, l, { channel: 'claude-socket', ok: false, reason }),
        });
      } catch { /* ignore */ }
    }
    // 信件保持 sending 直到 PTY 接管（并发 tick 仍排除）；释放本段投递锁后由 PTY 重新 CLAIM。
    const rel = await releaseDeliverLockAsync(ctx, role, deliverLock?.token);
    if (!rel?.ok) {
      return markHold(rel?.error || 'lock_release_failed', { attempt: true });
    }
    deliverLock = null;
    const ptyResult = await deliverBatchPty(ctx, member, letters, spec, { previewDone: true, previewStartedMs });
    if (ptyResult.outcome === 'lock_busy' && ptyResult.error === 'lock_busy') {
      // 回退瞬间他进程抢到投递锁：PTY 未接管，信件仍是 sending → 主动回队，避免等 120s stale 恢复。
      markHold('lock_busy', { attempt: true });
    }
    return ptyResult;
  } catch (e) {
    return markHold(e?.courierAbort ? e.reason : 'internal_error', { attempt: lettersInFlight });
  } finally {
    await clearPreview();
    if (deliverLock) {
      try { await releaseDeliverLockAsync(ctx, role, deliverLock?.token); } catch { /* ignore */ }
    }
  }
}
