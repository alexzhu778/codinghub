// L2 传话内核库（阶段 105 S1 / T470）。
//
// 只负责纯业务编排：roster 寻址、权限与协议校验、邮局入队、在场提示与 --wait 轮询。
// 邮局存储（enqueue / read / kick）一律由上层通过 mailStore 注入；本模块严禁导入
// L3、终端控制、身份解析与邮局存储实现；不创建子进程、不使用同步等待、不终止宿主进程。
//
// 错误约定：所有业务错误均带 .code 与整数 .exitCode，便于 L3 normalizeRpcError 直接识别。

import {
  closeSync, fstatSync, fsyncSync, mkdirSync, openSync, readdirSync, readFileSync,
  renameSync, statSync, unlinkSync, writeSync,
} from 'node:fs';
import { join } from 'node:path';
import { parseRoster } from '../../scripts/roster.mjs';
import { AGENT_TYPES_USAGE, buildProtocolMessage } from '../../scripts/protocol.mjs';
import { assertWritableRoot } from '../../scripts/test-guard.mjs';
import { withIdempotency } from './idempotency.mjs';

function codedError(code, message, exitCode = 1) {
  const error = new Error(String(message ?? code ?? '传话内核错误'));
  error.name = 'SendCoreError';
  error.code = String(code);
  error.exitCode = Number.isInteger(Number(exitCode)) ? Number(exitCode) : 1;
  return error;
}

function invalidParams(message, exitCode = 2) {
  return codedError('INVALID_PARAMS', message, exitCode);
}

function roleUnmapped(message) {
  return codedError('ROLE_UNMAPPED', message, 3);
}

function toText(value) {
  if (typeof value === 'string') return value.trim();
  if (typeof value === 'number' || typeof value === 'bigint') return String(value);
  return '';
}

/** 原生会话 ID 规范化：空串 / 全空白 / 占位符 '—' 一律视为无 ID。 */
function normalizeNativeId(raw) {
  const text = String(raw ?? '').trim();
  return text && text !== '—' ? text : null;
}

function normalizeProjectRoot(projectRoot, caller) {
  const raw = typeof projectRoot === 'string' ? projectRoot.trim() : '';
  if (!raw) throw invalidParams(`${caller} 需要非空 projectRoot`);
  return raw;
}

function isPlainObject(value) {
  return value !== null && typeof value === 'object' && !Array.isArray(value);
}

function normalizeWaitTimeout(value, fallback) {
  if (value !== null && value !== undefined && value !== '') {
    const candidate = Number(value);
    if (Number.isFinite(candidate) && candidate >= 0) return candidate;
  }
  const fallbackValue = Number(fallback);
  return Number.isFinite(fallbackValue) && fallbackValue >= 0 ? fallbackValue : 600_000;
}

function normalizePollInterval(value) {
  const candidate = Number(value);
  return Number.isFinite(candidate) && candidate > 0 ? candidate : 2000;
}

/** 纯异步轮询睡眠；定时器 unref 避免拖住宿主进程退出。 */
function defaultSleep(ms) {
  return new Promise((resolve) => {
    const timer = setTimeout(resolve, ms);
    timer.unref?.();
  });
}

/** 从 getTerminal 的多种返回形状中提取终端是否真实存活。 */
function isTerminalLive(raw) {
  if (raw === true) return true;
  if (raw === false || raw === null || raw === undefined) return false;
  if (typeof raw === 'string') return raw.trim() === 'live';
  if (typeof raw !== 'object') return false;
  const terminal = raw.terminal && typeof raw.terminal === 'object' ? raw.terminal : raw;
  if (!terminal || typeof terminal !== 'object' || terminal.error) return false;
  if (terminal.state === 'live') return true;
  if (terminal.state === undefined && terminal.effectiveState === 'live') return true;
  return false;
}

// ---------- 协调编号原子领号（纯异步锁重试，与既有同步实现语义等价） ----------
// 并发进程通过 work/coordination/.coord-id.lock（O_EXCL）串行化：持锁期间读取
// .coord-id.seq 与既有 C###-* 文件名、.coord-claims/C###.json 取最大号，+1 后
// 原子回写序号（临时文件 + rename），并写所有权 claim 与可见占位，finally 释放锁。
// 等待锁的退避睡眠走既有纯异步睡眠，绝不以同步等待阻塞事件循环。
const COORD_LOCK_STALE_MS = 15_000;
const COORD_LOCK_WAIT_MS = 15_000;

function coordBackoffMs() {
  return 2 + Math.floor(Math.random() * 9); // 2–10ms 抖动
}

function coordLockOwnerAlive(lockPath) {
  try {
    const info = JSON.parse(readFileSync(lockPath, 'utf8').trim() || '{}');
    const pid = Number(info.pid);
    if (!Number.isInteger(pid) || pid <= 0) return false;
    try {
      process.kill(pid, 0);
      return true;
    } catch (e) {
      return e?.code === 'EPERM';
    }
  } catch {
    return false;
  }
}

/**
 * 清理超时锁：仅当锁文件 mtime 超过 staleMs 且（锁主已死或已超时）才删除。
 * 返回 true 表示锁已不存在/已清理，可立即重新抢锁。
 */
function removeStaleCoordLock(lockPath, staleMs) {
  let before;
  try {
    before = statSync(lockPath);
  } catch (e) {
    return e?.code === 'ENOENT';
  }
  const age = Date.now() - before.mtimeMs;
  if (age <= staleMs) return false;
  const alive = coordLockOwnerAlive(lockPath);
  if (!alive || age > staleMs) {
    try {
      const after = statSync(lockPath);
      if (after.mtimeMs !== before.mtimeMs || after.ino !== before.ino) return true;
      unlinkSync(lockPath);
      return true;
    } catch (e) {
      return e?.code === 'ENOENT';
    }
  }
  return false;
}

function readCoordSeq(dir) {
  try {
    const m = /^C?0*(\d+)$/i.exec(readFileSync(join(dir, '.coord-id.seq'), 'utf8').trim());
    return m ? Number(m[1]) : 0;
  } catch {
    return 0;
  }
}

function scanMaxCoordId(dir) {
  let max = 0;
  for (const name of readdirSync(dir)) {
    const m = /^C(\d+)-/.exec(name);
    if (m) max = Math.max(max, Number(m[1]));
  }
  return max;
}

function coordClaimsDir(coordDir) {
  return join(coordDir, '.coord-claims');
}

function scanMaxCoordClaim(coordDir) {
  let max = 0;
  let names;
  try {
    names = readdirSync(coordClaimsDir(coordDir));
  } catch {
    return 0;
  }
  for (const name of names) {
    const m = /^C(\d+)\.json$/i.exec(name);
    if (m) max = Math.max(max, Number(m[1]));
  }
  return max;
}

function writeCoordClaim(claimPath, claim) {
  const fd = openSync(claimPath, 'wx', 0o644);
  try {
    writeSync(fd, JSON.stringify(claim));
    fsyncSync(fd);
  } finally {
    try { closeSync(fd); } catch { /* ignore */ }
  }
}

function createCoordReservation(reservedPath) {
  const fd = openSync(reservedPath, 'wx', 0o644);
  try { fsyncSync(fd); } finally {
    try { closeSync(fd); } catch { /* ignore */ }
  }
}

function writeCoordSeqAtomic(dir, value) {
  const seqPath = join(dir, '.coord-id.seq');
  const tmpPath = join(dir, `.coord-id.seq.${process.pid}.${Math.random().toString(36).slice(2)}.tmp`);
  let fd;
  try {
    fd = openSync(tmpPath, 'wx', 0o644);
    writeSync(fd, `${value}\n`);
    fsyncSync(fd);
    closeSync(fd);
    fd = undefined;
    renameSync(tmpPath, seqPath);
  } catch (e) {
    if (fd !== undefined) {
      try { closeSync(fd); } catch { /* ignore */ }
    }
    try { unlinkSync(tmpPath); } catch { /* ignore */ }
    throw e;
  }
}

/**
 * 原子领取下一个协调编号（如 C001 / C232 / C1009）的纯异步等价实现。
 * 多进程并发安全：O_EXCL 锁 + 序号文件原子回写，绝不重号；锁等待仅以
 * 纯异步退避睡眠重试，不阻塞事件循环。
 */
export async function allocateNextCoordIdAsync(root, opts = {}) {
  if (!root) throw new Error('allocateNextCoordIdAsync 需要项目根目录');
  assertWritableRoot(root, 'protocol.allocateNextCoordIdAsync');
  const options = isPlainObject(opts) ? opts : {};
  const coordDir = options.coordinationDir || join(root, 'work', 'coordination');
  const staleMs = Number.isFinite(options.staleLockMs) ? options.staleLockMs : COORD_LOCK_STALE_MS;
  const waitMs = Number.isFinite(options.lockWaitMs) ? options.lockWaitMs : COORD_LOCK_WAIT_MS;
  const owner = options.owner == null ? null : (String(options.owner).trim() || null);
  const sleepFn = typeof options.sleepImpl === 'function'
    ? options.sleepImpl
    : (typeof options.sleep === 'function' ? options.sleep : null);
  mkdirSync(coordDir, { recursive: true });
  const claimsDir = coordClaimsDir(coordDir);
  mkdirSync(claimsDir, { recursive: true });

  const lockPath = join(coordDir, '.coord-id.lock');
  const deadline = Date.now() + waitMs;
  let fd;
  let lockIno;
  // 纯异步睡眠的定时器不引用事件循环，等待期间以引用型心跳定时器保活，
  // 抢到锁或超时后立即清除，不阻塞事件循环也不拖住进程退出。
  const keepAlive = setInterval(() => {}, 250);
  try {
    for (;;) {
      try {
        fd = openSync(lockPath, 'wx', 0o644);
        lockIno = fstatSync(fd).ino;
        break;
      } catch (e) {
        if (e?.code !== 'EEXIST') throw e;
        if (removeStaleCoordLock(lockPath, staleMs)) continue;
        if (Date.now() >= deadline) {
          throw new Error(`协调编号领取超时：锁文件 ${lockPath} 被占用超过 ${waitMs}ms`);
        }
        if (sleepFn) await sleepFn(coordBackoffMs());
        else await defaultSleep(coordBackoffMs());
      }
    }
  } finally {
    clearInterval(keepAlive);
  }

  try {
    writeSync(fd, JSON.stringify({ pid: process.pid, createdAt: Date.now() }));
    fsyncSync(fd);
    const base = Math.max(scanMaxCoordId(coordDir), readCoordSeq(coordDir), scanMaxCoordClaim(coordDir));
    let next = base + 1;
    let coordId;
    for (let attempt = 0; ; attempt += 1) {
      if (attempt >= 10_000) {
        throw new Error(`协调编号分配失败：连续 ${attempt} 次冲突（${coordDir}）`);
      }
      coordId = `C${String(next).padStart(3, '0')}`;
      const claimPath = join(claimsDir, `${coordId}.json`);
      const reservedPath = join(coordDir, `${coordId}-.reserved`);
      try {
        writeCoordClaim(claimPath, { id: coordId, owner, pid: process.pid, createdAt: Date.now() });
      } catch (e) {
        if (e?.code === 'EEXIST') { next += 1; continue; }
        throw e;
      }
      try {
        createCoordReservation(reservedPath);
      } catch (e) {
        try { unlinkSync(claimPath); } catch { /* ignore */ }
        if (e?.code === 'EEXIST') { next += 1; continue; }
        throw e;
      }
      break;
    }
    writeCoordSeqAtomic(coordDir, next);
    return coordId;
  } finally {
    try { closeSync(fd); } catch { /* ignore */ }
    try {
      if (statSync(lockPath).ino === lockIno) unlinkSync(lockPath);
    } catch { /* ignore */ }
  }
}

/**
 * 原子领取协调编号（可幂等）。
 * 返回 { projectRoot, coordId, owner, replayed }。
 */
export async function allocateCoordIdCore(projectRoot, options = {}) {
  const source = isPlainObject(options) ? options : {};
  const { owner = null, idempotencyKey = null } = source;
  const root = normalizeProjectRoot(projectRoot, 'allocateCoordIdCore');
  const key = toText(idempotencyKey);
  const allocateOptions = { owner };
  if (source.coordinationDir !== undefined) allocateOptions.coordinationDir = source.coordinationDir;
  if (source.staleLockMs !== undefined) allocateOptions.staleLockMs = source.staleLockMs;
  if (source.lockWaitMs !== undefined) allocateOptions.lockWaitMs = source.lockWaitMs;
  if (typeof source.sleepImpl === 'function') allocateOptions.sleepImpl = source.sleepImpl;
  else if (typeof source.sleep === 'function') allocateOptions.sleep = source.sleep;
  const allocate = () => allocateNextCoordIdAsync(root, allocateOptions);

  let coordId;
  let replayed = false;
  try {
    if (key) {
      const result = await withIdempotency(
        root,
        { method: 'coord.nextId', key, payload: { owner } },
        allocate,
      );
      coordId = result.value;
      replayed = result.replayed;
    } else {
      coordId = await allocate();
    }
  } catch (error) {
    if (error && typeof error.code === 'string' && Number.isInteger(Number(error.exitCode))) {
      throw error;
    }
    throw codedError('COORD_ALLOCATE_FAILED', `协调编号领取失败：${error?.message ?? error}`, 4);
  }

  return {
    projectRoot: root,
    coordId,
    owner: owner ?? null,
    replayed: Boolean(replayed),
  };
}

/**
 * 发送一封邮局信件。
 *
 * @param {string} projectRoot 项目根。
 * @param {object} params 合同 3.3 字段：to/type/stage/id/round/verdict/pass/fail/block/code/metric/
 *   role/from/freeText/wait/waitTimeoutMs/bypassRotateQueue/sessionScoped/boundNativeId/urgent/
 *   clearDraft/force/idempotencyKey。
 * @param {object} deps { caller, mailStore, getTerminal?, sleepImpl?, waitTimeoutMs?, waitPollMs? }
 * @returns {Promise<{projectRoot:string,id:string,from:string,to:string,deduped:boolean,
 *   replayed:boolean,targetLive:boolean|null,waitStatus:string|null,warnings:string[],output:string}>}
 */
export async function sendMailCore(projectRoot, params = {}, {
  caller = {},
  mailStore = null,
  getTerminal = null,
  sleepImpl = null,
  waitTimeoutMs = 600_000,
  waitPollMs = 2000,
} = {}) {
  const root = normalizeProjectRoot(projectRoot, 'sendMailCore');
  if (!isPlainObject(params)) throw invalidParams('sendMailCore 需要 params 对象');
  const safeParams = params;

  if (!isPlainObject(caller)) throw invalidParams('sendMailCore 需要 caller 对象');
  const inHc = Boolean(caller.inHc);
  const callerRole = toText(caller.role);

  if (inHc && (caller.unmapped || !callerRole)) {
    throw roleUnmapped('无法将调用方终端映射到项目 roster 席位，禁止发送消息');
  }

  const toRole = toText(safeParams.to);
  if (!toRole) throw invalidParams(`缺少目标职位。\n${AGENT_TYPES_USAGE}`);

  // ---------- roster 寻址 ----------
  let roster;
  try {
    roster = parseRoster(root);
  } catch (error) {
    throw roleUnmapped(`读取 roster 失败：${error?.message ?? error}`);
  }
  const members = Array.isArray(roster.members) ? roster.members : [];
  const target = members.find((member) => member && (member.role === toRole || member.name === toRole));
  if (!target) {
    const existing = members.map((member) => member?.role).filter(Boolean).join(', ') || '（空）';
    throw roleUnmapped(`roster 无职位 "${toRole}"；现有: ${existing}`);
  }
  const targetTerm = toText(target.hcTerm);
  if (!targetTerm || targetTerm === '—') {
    throw roleUnmapped(`职位 "${toRole}" 未锁定 hc 终端名（roster「hc终端」列）`);
  }

  const fromRole = inHc ? callerRole : (toText(safeParams.from) || callerRole || 'human');
  const fromMember = members.find((member) => member && (member.role === fromRole || member.name === fromRole));
  const fromPosition = toText(fromMember?.position) || toText(caller.position) || fromRole;
  const toPosition = toText(target.position) || toText(target.role) || toRole;

  // ---------- 结构化标：sessionScoped / boundNativeId / urgent 仅限系统通道 ----------
  if (safeParams.sessionScoped || safeParams.boundNativeId || safeParams.urgent) {
    const scopedAllowed = !inHc && (fromRole === 'watchdog' || fromRole === 'human');
    if (!scopedAllowed) {
      const who = inHc ? `为 hc 终端内代理 "${fromRole}"` : `身份 "${fromRole}"`;
      throw invalidParams(`权限越界：--session-scoped / --bound-native-id / --urgent 仅供 watchdog 系统通道与宿主机 human（当前${who}）`);
    }
  }

  // ---------- 强类型协议校验与线格式合成 ----------
  const freeTextParts = Array.isArray(safeParams.freeText) ? safeParams.freeText : [];
  const proto = buildProtocolMessage({
    root,
    mode: roster.mode || 'M',
    fromRole,
    toRole,
    fromPosition,
    toPosition,
    inHcTerminal: inHc,
    explicitFrom: safeParams.from ?? null,
    type: safeParams.type ?? null,
    stage: safeParams.stage ?? null,
    id: safeParams.id ?? null,
    round: safeParams.round ?? null,
    verdict: safeParams.verdict ?? null,
    passCount: safeParams.pass ?? null,
    failCount: safeParams.fail ?? null,
    blockCount: safeParams.block ?? null,
    code: safeParams.code ?? null,
    metric: safeParams.metric ?? null,
    role: safeParams.role ?? null,
    freeTextParts,
  });
  if (proto.error) {
    const exitCode = Number.isInteger(Number(proto.exitCode)) ? Number(proto.exitCode) : 2;
    throw invalidParams(proto.error, exitCode);
  }
  const signed = proto.signed;

  // ---------- --bypass-rotate-queue 权限检查：仅 watchdog / 宿主机 human ----------
  let systemLetter = false;
  if (safeParams.bypassRotateQueue) {
    const bypassAllowed = !inHc && (fromRole === 'watchdog' || fromRole === 'human');
    if (!bypassAllowed) {
      const who = inHc ? `为 hc 终端内代理 "${fromRole}"` : `身份 "${fromRole}"`;
      throw invalidParams(`权限越界：--bypass-rotate-queue 仅供 watchdog 系统通道与宿主机 human 穿透新生信箱（当前${who}），D-014：正常新生期间严禁其他 Agent 打断`);
    }
    systemLetter = true;
  }

  // 业务校验全部通过后再检查注入的邮局存储，确保权限/协议错误不被依赖缺失掩盖。
  if (!isPlainObject(mailStore) || typeof mailStore.enqueueMail !== 'function') {
    throw codedError('INTERNAL_ERROR', 'sendMailCore 需要注入 mailStore.enqueueMail', 1);
  }
  if (safeParams.wait === true && typeof mailStore.readMail !== 'function') {
    throw codedError('INTERNAL_ERROR', 'sendMailCore --wait 需要注入 mailStore.readMail', 1);
  }

  const outputLines = [];
  const warnings = [];

  if (safeParams.clearDraft || safeParams.force) {
    outputLines.push('ℹ --clear-draft / --force 已由邮局接管，参数无效（清空与草稿守卫由投递员暂存流程负责）');
  }

  // ---------- 邮局入队（可幂等） ----------
  const boundNativeId = normalizeNativeId(safeParams.boundNativeId);
  const idempotencyKey = toText(safeParams.idempotencyKey);
  const normalizedPayload = {
    to: toRole,
    from: fromRole,
    type: safeParams.type ?? null,
    stage: safeParams.stage ?? null,
    id: safeParams.id ?? null,
    round: safeParams.round ?? null,
    verdict: safeParams.verdict ?? null,
    pass: safeParams.pass ?? null,
    fail: safeParams.fail ?? null,
    block: safeParams.block ?? null,
    code: safeParams.code ?? null,
    metric: safeParams.metric ?? null,
    role: safeParams.role ?? null,
    freeText: freeTextParts.slice(),
    bypassRotateQueue: Boolean(safeParams.bypassRotateQueue),
    sessionScoped: Boolean(safeParams.sessionScoped),
    boundNativeId,
    urgent: Boolean(safeParams.urgent),
  };

  const enqueue = () => {
    assertWritableRoot(root, 'mail.send');
    return mailStore.enqueueMail(root, {
      from: fromRole,
      to: toRole,
      type: safeParams.type ?? null,
      system: systemLetter,
      signed,
      sessionScoped: Boolean(safeParams.sessionScoped),
      boundNativeId,
      urgent: Boolean(safeParams.urgent),
    });
  };

  let mail;
  let replayed = false;
  try {
    if (idempotencyKey) {
      const outcome = await withIdempotency(
        root,
        { method: 'mail.send', key: idempotencyKey, payload: normalizedPayload },
        enqueue,
      );
      mail = outcome.value;
      replayed = outcome.replayed;
    } else {
      mail = await enqueue();
    }
  } catch (error) {
    if (error && typeof error.code === 'string' && Number.isInteger(Number(error.exitCode))) {
      throw error;
    }
    throw codedError('MAIL_ENQUEUE_FAILED', `邮局入队失败：${error?.message ?? error}`, 4);
  }

  if (!isPlainObject(mail) || mail.id === null || mail.id === undefined || String(mail.id).trim() === '') {
    throw codedError('MAIL_ENQUEUE_FAILED', '邮局入队失败：未返回信件 ID', 4);
  }

  const mailId = mail.id;
  const deduped = Boolean(mail.deduped);
  outputLines.push(`✉ 已投入邮局：${mailId}${deduped ? '（命中去重，复用既有信件）' : ''}`);

  // 幂等重放不重复入队，但信件仍在邮局；每次发送都尽力 kick 投递员，避免首次提示丢失后无人投递。
  if (typeof mailStore.kickMail === 'function') {
    try {
      await mailStore.kickMail(root, toRole);
    } catch { /* 投递提示失败不阻断入队结果 */ }
  }

  // ---------- 在场提示：失败不阻断，不在场写入 warnings 与 output ----------
  let targetLive = null;
  if (typeof getTerminal === 'function') {
    try {
      targetLive = isTerminalLive(await getTerminal(targetTerm));
    } catch {
      targetLive = false;
    }
    if (targetLive !== true) {
      const warning = `⚠ 终端 "${targetTerm}"（职位 ${toRole}）当前不在场：信件留局，投递员按门禁留候，看门狗复活后自动投递`;
      warnings.push(warning);
      outputLines.push(warning);
    }
  }

  // ---------- --wait：纯异步轮询 delivered / dead / timeout ----------
  let waitStatus = 'queued';
  if (safeParams.wait === true) {
    const effTimeoutMs = normalizeWaitTimeout(safeParams.waitTimeoutMs, waitTimeoutMs);
    const effPollMs = normalizePollInterval(waitPollMs);
    const sleep = typeof sleepImpl === 'function' ? sleepImpl : defaultSleep;
    const deadline = Date.now() + effTimeoutMs;

    for (;;) {
      const record = await mailStore.readMail(root, toRole, mailId);
      if (record?.state === 'delivered') {
        waitStatus = 'delivered';
        outputLines.push(`✓ 信件 ${mailId} 已投递 → ${toRole}`);
        break;
      }
      if (record?.state === 'dead') {
        throw codedError(
          'MAIL_DEAD',
          `✗ 信件 ${mailId} 已入死信盒（原因 ${record.deadReason || '?'}）；宿主机可用 codinghub mail retry ${toRole} ${mailId} 重投`,
          4,
        );
      }
      const remain = deadline - Date.now();
      if (remain <= 0) {
        waitStatus = 'timeout';
        outputLines.push(`⏳ 等待超时（${Math.round(effTimeoutMs / 1000)} 秒），信件 ${mailId} 仍在排队（投递员按门禁分批投递），本命令先行退出`);
        break;
      }
      await sleep(Math.min(effPollMs, remain));
    }
  }

  return {
    projectRoot: root,
    id: mailId,
    from: fromRole,
    to: toRole,
    deduped,
    replayed: Boolean(replayed),
    targetLive,
    waitStatus,
    warnings,
    output: outputLines.join('\n'),
  };
}
