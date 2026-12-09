// L2 传话内核库（阶段 105 S1 / T470）。
//
// 只负责纯业务编排：roster 寻址、权限与协议校验、邮局入队、在场提示与 --wait 轮询。
// 邮局存储（enqueue / read / kick）一律由上层通过 mailStore 注入；本模块严禁导入
// L3、终端控制、身份解析与邮局存储实现；不创建子进程、不使用同步等待、不终止宿主进程。
//
// 错误约定：所有业务错误均带 .code 与整数 .exitCode，便于 L3 normalizeRpcError 直接识别。

import { parseRoster } from '../../scripts/roster.mjs';
import { AGENT_TYPES_USAGE, allocateNextCoordId, buildProtocolMessage } from '../../scripts/protocol.mjs';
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

/**
 * 原子领取协调编号（可幂等）。
 * 返回 { projectRoot, coordId, owner, replayed }。
 */
export async function allocateCoordIdCore(projectRoot, options = {}) {
  const source = isPlainObject(options) ? options : {};
  const { owner = null, idempotencyKey = null } = source;
  const root = normalizeProjectRoot(projectRoot, 'allocateCoordIdCore');
  const key = toText(idempotencyKey);
  const allocate = () => allocateNextCoordId(root, { owner });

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
      coordId = allocate();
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
