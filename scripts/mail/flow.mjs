// 邮局框架层（阶段 092 S1b 原样迁出，行为不变）：ctx 装配、一轮投递、同步投递、崩溃恢复与 manualSend。
// 依赖方向（单向 DAG）：constants → steps/* → steps/dispatch.mjs → 本文件 → courier.mjs；
// 本文件绝不反向被 steps/* 引用，dispatch 也不得 import 本文件。
import { statSync, utimesSync } from 'node:fs';
import { join } from 'node:path';
import { hc, parseHcTerminal } from '../hc.mjs';
import { findProjectRoot, isMemberPaused, parseRoster } from '../roster.mjs';
import {
  appendMailLog, applyHold, enqueueMail, expireAndNotify, listMailRoles, listQueue, readMail, sweepDelivered,
} from '../mail.mjs';
import { matchesFoldMarkers } from '../input-row.mjs';
import { actionCopy, getInputSpec, isPlaceholder } from '../input/lib.mjs';
import { getEngineSpec, getMailSpec, isPidAlive } from '../engines.mjs';
import { PTY_LOCK_LABEL, pasteTextNoEnter } from '../pty-lock.mjs';
import {
  EMPTY_GATE, MAIL_PHASE_LABEL, RETRY_INTERVAL_ENV, RETRY_INTERVAL_MS, STUCK_SENDING_MS, courierAbort, letterMarker, notificationMarker, paneTerm,
  sanitizeReasonCode, transitionQueued,
} from './constants.mjs';
import {
  checkGate, detectLivePaneEngine, isAllRotateSystemBatch, isRotateSystemLetter, isTerminalCircuitOpen, pruneExpiredBreakers,
  readWatchdogAnomaly, safeGetAsync, setGateDeps,
} from './steps/identity.mjs';
import {
  clearTtlLabelAsync, deliverLockOwnerAlive, readDeliverLock, releasePtyLockAsync, setMailPhaseLabelsAsync,
} from './steps/lock.mjs';
import {
  clearInput, historyMarkerOutsideScreen, makeInputDeps, pasteDraftVerified, rawGetAsync, readHistory, readPlainTextAsync,
  readScreenPair, stableText,
} from './steps/screen.mjs';
import {
  deleteStashFiles, emergencyRestore, letterBelongsToPaneAsync, listStashes, resolvePaneAddressAsync, restoreManualClearStash,
  restoreStashes, stashDraft, stashEngine, stashPaneTermAsync, sweepStashes, updateStashMeta,
} from './steps/stash.mjs';
import { advanceStuckLetters, attemptDue, isUrgentLetter, notificationWindow } from './steps/confirm.mjs';
import {
  appendHoldLogOnce, claudeSocketSendViaProc, createPaneLockSession, deliverBatch, deliverBatchPty, deliverTargetedBatch,
  engineRequiresGateScreen, markLettersNotified, nextNotificationId, recordNotifyTrail, resolveCtxMailSpec, rotatingStateSafe,
  settleQueuedDead,
} from './steps/dispatch.mjs';

// 门禁原语注入：identity 不得反向 import 流层 / rotate / revive（会形成模块环）。
// rotatingStateSafe 在 dispatch 中是函数声明（提升），模块求值期即可引用。
setGateDeps({ readScreenPair, rotatingStateSafe, isMemberPaused });

// ---------- ctx 装配（全部可注入；缺省走真实实现） ----------

const defaultSleep = (ms) => new Promise((resolve) => setTimeout(resolve, Math.max(0, Number(ms) || 0)));

/**
 * 装配投递员 ctx：显式注入项最优先；未注入项回落默认实现（spawn async hc /
 * pty-lock.mjs::pasteTextNoEnter / 真实 socket 发送器 / 空 gate / 系统时钟）。
 */
export function buildCourierCtx({ root, hc: hcFn, hcAsync: hcAsyncFn, hcTimeoutMs = null, hcWriteTimeoutMs = null, log = null, breaker = null, paste, pasteMail, claudeSocketSend, gate, now, sleep, mailStuckRemind, procRoot = '/proc', xdgRuntimeDir = null, ccSocksDir = null, channelLoader = null, mailSpecOverride = null, channelsDir = null } = {}) {
  const syncFallback = typeof hcFn === 'function' ? hcFn : hc;
  const asyncRunner = typeof hcAsyncFn === 'function' ? hcAsyncFn : null;
  const capNum = Number(hcTimeoutMs);
  const writeCapNum = Number(hcWriteTimeoutMs);
  const resolvedRoot = root ?? findProjectRoot();
  const ctx = {
    root: resolvedRoot,
    // 通道插件读取的稳定项目根（测试注入 ctx.root 时也保持同一值；与 root 分离仅为了插件参数）。
    projectRoot: resolvedRoot,
    hc: syncFallback,
    hcAsync: asyncRunner,
    hcTimeoutMs: Number.isFinite(capNum) && capNum > 0 ? capNum : null,
    hcWriteTimeoutMs: Number.isFinite(writeCapNum) && writeCapNum > 0 ? writeCapNum : null,
    log: typeof log === 'function' ? log : null,
    breaker: breaker ?? null,
    paste: typeof paste === 'function' ? paste : (term, text) => pasteTextNoEnter(term, text),
    // 081 S5：投递信件与贴回草稿是两个可分别观测的 seam（默认同一 PTY 无回车粘贴原语）。
    pasteMail: typeof pasteMail === 'function' ? pasteMail : (typeof paste === 'function' ? paste : (term, text) => pasteTextNoEnter(term, text)),
    gate: gate ?? EMPTY_GATE,
    now: typeof now === 'function' ? now : (() => Date.now()),
    sleep: typeof sleep === 'function' ? sleep : defaultSleep,
  };
  const defaultSocketSend = (term, text) => claudeSocketSendViaProc(
    ctx, term, text, { procRoot: procRoot || '/proc', xdgRuntimeDir, ccSocksDir },
  );
  // 默认实现打标：通道 probe 据此区分「生产默认发送器」与「测试注入发送器」。
  defaultSocketSend.codinghubDefaultSocketSend = true;
  ctx.claudeSocketSend = typeof claudeSocketSend === 'function' ? claudeSocketSend : defaultSocketSend;
  // 通道 probe 的测试注入标记：显式注入的发送器无法探真实 socket，按「可用」处理。
  ctx.claudeSocketSendInjected = typeof claudeSocketSend === 'function';
  // 无回车粘贴原语（`/` 空框探针等步骤用；与 paste 同源，但语义上不得带回车）。
  ctx.pasteNoEnter = typeof paste === 'function' ? paste : (term, text) => pasteTextNoEnter(term, text);
  // 卡信提醒路由：默认按收件人/模式走 leader 或信箱外通道；测试注入收集器。
  ctx.mailStuckRemind = typeof mailStuckRemind === 'function' ? mailStuckRemind : null;
  // 统一通道循环依赖注入：通道插件加载器（缺省真实 loadChannelPlugin）与 `[engine.mail]` 覆盖（可选）。
  ctx.channelLoader = typeof channelLoader === 'function' ? channelLoader : null;
  ctx.mailSpecOverride = mailSpecOverride && (typeof mailSpecOverride === 'object' || typeof mailSpecOverride === 'function')
    ? mailSpecOverride
    : null;
  ctx.channelsDir = typeof channelsDir === 'string' && channelsDir.trim() !== '' ? channelsDir : null;
  return ctx;
}

/** 窗口/在途类暂态 hold：只更新原因与日志，不进入 30/60 分钟卡信计时链。 */
function noteTransientHold(root, role, id, reason, { from = '' } = {}) {
  const rec = readMail(root, role, id);
  if (!rec) return null;
  if (rec.holdReason === reason && String(rec.state) === 'queued') return rec;
  const merged = transitionQueued(root, role, id, { state: 'queued', holdReason: reason });
  if (merged) appendHoldLogOnce(root, role, id, reason, { from });
  return merged;
}

/** 门禁读屏开关：按活动通道 meta.needs 判定（无 channels / 全读屏 → 保持旧门禁）。 */
async function gateRequireScreenFor(ctx, member) {
  const explicitSpec = resolveCtxMailSpec(ctx, member?.engine);
  return engineRequiresGateScreen(String(member?.engine ?? ''), {
    ...(explicitSpec ? { mailSpec: explicitSpec } : {}),
    ...(ctx?.channelsDir ? { channelsDir: ctx.channelsDir } : {}),
    ...(typeof ctx?.channelLoader === 'function' ? { loader: ctx.channelLoader } : {}),
  });
}

/**
 * 生产 tick 重试间隔：引擎 `[engine.mail] retryWaitMs` 真源，全局 env 仅作覆盖。
 *   1) `MAIL_RETRY_INTERVAL_MS` 为有效正数 → 覆盖优先；
 *   2) `ctx.mailSpecOverride` 优先，缺失回落 `getMailSpec(engine)`；归一化 spec 不含
 *      retryWaitMs 时再读原始 `[engine.mail]`（engines.json）；
 *   3) 仍缺失 → `RETRY_INTERVAL_MS`（30s）。
 * 放在 flow 层（已导入 getMailSpec / getEngineSpec / resolveCtxMailSpec）以避免 constants ↔ engines 成环。
 */
export function resolveEngineRetryMs(ctx, engine, env = process.env) {
  const override = Number(env?.[RETRY_INTERVAL_ENV]);
  if (Number.isFinite(override) && override > 0) return override;
  const name = String(engine ?? '');
  const spec = resolveCtxMailSpec(ctx, name) ?? getMailSpec(name);
  const fromSpec = Number(spec?.retryWaitMs);
  if (Number.isFinite(fromSpec) && fromSpec > 0) return fromSpec;
  const fromEngine = Number(getEngineSpec(name)?.mail?.retryWaitMs);
  if (Number.isFinite(fromEngine) && fromEngine > 0) return fromEngine;
  return RETRY_INTERVAL_MS;
}

/** I-337：已投信清理（sweepDelivered）与普通过期清理（expireAndNotify）每项目节流间隔（60s），
 * 避免 40ms 防抖的 herdr_event 每次都对上千份 delivered/*.json 做同步 statSync；投递/收信/.kick 时效零影响。 */
export const HOUSEKEEPING_INTERVAL_MS = 60_000;
const lastHousekeepingAtByRoot = new Map();

export function resetHousekeepingThrottle(root = null) {
  if (root === null || root === undefined) lastHousekeepingAtByRoot.clear();
  else lastHousekeepingAtByRoot.delete(String(root));
}

// ---------- runCourierTick：一轮投递 ----------

/**
 * 一轮投递（每收件人至多一批：门禁通过 → queue 全部可投信按 FIFO 合并，上限 8 封或 16 KiB）。
 * 先跑崩溃恢复（recoverInFlight）、暂存删除信号清扫（sweepStashes）与 D1 过期/清理
 * （expireAndNotify + sweepDelivered，按项目每 60s 最多跑一次）。返回逐收件人结果汇总。
 */
export async function runCourierTick(ctx) {
  const root = ctx.root;
  if (!root) return { skipped: 'no_root', roles: [], recovery: null, swept: null, expired: null, stuck: null };
  try {
  // C107/C108：先把满 30/60 分钟的卡信升级/终结，再跑普通过期与投递（escalated 不再进选批）。
  const stuck = await advanceStuckLetters(ctx, { remind: ctx.mailStuckRemind });
  const nowMs = ctx.now();
  const prevHousekeeping = lastHousekeepingAtByRoot.get(root);
  const runHousekeeping = prevHousekeeping === undefined
    || nowMs < prevHousekeeping
    || (nowMs - prevHousekeeping) >= HOUSEKEEPING_INTERVAL_MS;
  let expired = { expired: 0, notified: 0, alarmed: 0, throttled: true };
  if (runHousekeeping) {
    lastHousekeepingAtByRoot.set(root, nowMs);
    expired = expireAndNotify(root, { now: nowMs });
    sweepDelivered(root, { now: nowMs });
  }
  const recovery = await recoverInFlight(ctx);
  const swept = await sweepStashes(ctx);
  let roster;
  try {
    roster = parseRoster(root);
  } catch {
    return { skipped: 'roster_unreadable', roles: [], recovery, swept, expired, stuck };
  }
  const roles = [];
  for (const role of listMailRoles(root)) {
    const allLetters = listQueue(root, role);
    if (allLetters.length === 0) continue;
    const member = roster.members.find((m) => m.role === role) ?? null;
    if (!member) {
      const drainable = allLetters.filter((l) => l.state !== 'sending');
      if (drainable.length > 0) {
        for (const l of drainable) {
          try {
            if (settleQueuedDead(root, role, l.id, { state: 'dead', deadReason: 'no_route' })) {
              appendMailLog(root, role, 'dead', { from: l.from ?? '', to: role, id: l.id, reason: 'no_route' });
            }
          } catch { /* ignore */ }
        }
        roles.push({ role, outcome: 'dead', reason: 'no_route', count: drainable.length });
        continue;
      }
      roles.push({ role, outcome: 'held', hold: 'sending', count: allLetters.length });
      continue;
    }
    // F2：manual_clear 的信只等 human 点【投递信件】由 manualSend 投递，常规 tick 零发送。
    // F5：新鲜/任何 sending 都不进常规选批；新鲜留候，超时结算/重试由 recoverInFlight 处理。
    // S6：system_notify_manual 是「系统通知自身清不掉人稿」的安全停等态，只能等同类替换或人工。
    const heldManual = allLetters.filter((l) => l.holdReason === 'manual_clear');
    const systemHeld = allLetters.filter((l) => l.holdReason === 'system_notify_manual' || l.holdReason === 'system_notify_failed');
    const escalated = allLetters.filter((l) => l.state === 'escalated');
    let letters = allLetters.filter((l) => l.holdReason !== 'manual_clear' && l.holdReason !== 'system_notify_manual' && l.holdReason !== 'system_notify_failed' && l.state !== 'sending' && l.state !== 'escalated');
    if (letters.length === 0) {
      roles.push({
        role,
        outcome: 'held',
        hold: heldManual.length ? 'manual_clear' : systemHeld.length ? String(systemHeld[0].holdReason) : escalated.length ? 'escalated' : 'sending',
        count: allLetters.length,
      });
      continue;
    }
    // S6（AT9）：同信箱已有系统通知停等时，框内可能残留半截通知，本轮整信箱绝不触框。
    // 新到的系统信并入同一 hold 原因进入 30/60 分钟链；普通信保持原样（不新增 hold、不通知），
    // 等系统清场后恢复。旧系统 hold 自身不改写。
    if (systemHeld.length > 0) {
      const reason = String(systemHeld[0].holdReason);
      let joined = 0;
      for (const l of letters) {
        if (l.system !== true || l.state !== 'queued') continue;
        try {
          if (applyHold(root, role, l.id, { reason, now: ctx.now() })) joined += 1;
        } catch { /* 单封失败不阻断其它信停等 */ }
      }
      roles.push({ role, outcome: 'held', hold: reason, count: allLetters.length, systemHeld: systemHeld.length, systemHeldJoined: joined });
      continue;
    }
    // C107：首投立即；被 hold 后按该信**实际目标引擎**的 `[engine.mail] retryWaitMs` 门控
    // （定向信看 targetEngine，常规信看 member.engine；全局 MAIL_RETRY_INTERVAL_MS 仅作覆盖）。
    // 在真正尝试之前持久化 lastNotifyAttemptAt，崩溃重启也不会在重试窗内风暴重试。
    const nowTick = ctx.now();
    const stampAttempt = (list) => {
      for (const l of list) {
        try {
          const at = ctx.now();
          // T420 / C258：与 lastNotifyAttemptAt 同时写 attemptInFlight，让并发投递员能识别
          // 「刚 stamp 尚未置 sending / 锁」的短窗，按在途等待结果而不是立即 retry_wait。
          transitionQueued(root, role, l.id, { lastNotifyAttemptAt: at, attemptInFlight: { pid: process.pid, at } });
        } catch { /* 时间戳失败不阻断尝试 */ }
      }
    };
    // 本次尝试结束（成功通知 / 已 applyHold / 提前返回）后必须清掉在途标记，否则其它投递员会误等。
    const clearAttemptInFlight = (list) => {
      for (const l of list) {
        try { transitionQueued(root, role, l.id, { attemptInFlight: null }); } catch { /* 清标记失败不阻断 */ }
      }
    };
    /**
     * C261/C266：通知窗关闭（notified_unread / notified_recent）时的 urgent 旁路。
     * 只认结构化 `letter.urgent === true`，零信件类型 / 发件方字面量；
     * 已通知旧信（L_old）、普通搭车信与 sending 在途锁一概不碰。
     */
    const urgentEligible = (l) => {
      if (!isUrgentLetter(l)) return false;
      if (Number(l.notifiedAt) > 0) return false;
      return !['delivered', 'dead', 'escalated', 'sending'].includes(String(l.state ?? ''));
    };
    const urgentDue = (l) => {
      if (!urgentEligible(l)) return false;
      const letterEngine = l.targetEngine ? String(l.targetEngine) : String(member.engine ?? '');
      return attemptDue(l, ctx.now(), resolveEngineRetryMs(ctx, letterEngine));
    };
    const groupUrgentByTarget = (list) => {
      const groups = [];
      for (const l of list) {
        const term = l.targetTerm ? String(l.targetTerm) : null;
        const engine = l.targetEngine ? String(l.targetEngine) : null;
        const key = `${term ?? ''}|${engine ?? ''}`;
        let g = groups.find((x) => x.key === key);
        if (!g) {
          g = { key, target: { term, engine }, letters: [] };
          groups.push(g);
        }
        g.letters.push(l);
      }
      return groups;
    };
    /**
     * D2 门禁统一过滤（C085/C154 拆批 + C263~C266 urgent 旁路共用；主分支与 deliverUrgentBatch 同一语义）：
     * - fatalHold（paused / watchdog_* / blocked 等非 rotating）：watchdog 敲门信，以及 paused / watchdog_*
     *   且处于 rotating 时的 rotate system 信，拆成子批用 systemOnly:true 独立重判（其余门照常生效）；
     *   其余信 applyHold 留局。
     * - rotating：非 system 信 applyHold 'rotating' 留局，system 信（rotate_instruct / firstSentence /
     *   rotate_warn 等）照常放行。
     * 被拦的信已 applyHold；返回 { ok:false, hold, count } 表示无放行信，{ ok:true, gate, deliverable, ... }
     * 表示可投子集（调用方只投 deliverable）。
     */
    const filterGateBatch = async (batch, gate, gateMember, requireScreen) => {
      const isWatchdogKnock = (l) => l.from === 'watchdog' && l.type === 'watchdog_inquiry';
      const markHold = (list, reason) => {
        for (const l of list) {
          try { applyHold(root, role, l.id, { reason, now: ctx.now() }); } catch { /* ignore */ }
        }
      };
      let gateNow = gate;
      let deliverable = batch;
      let gateHeldCount = 0;
      let gateHeldOthers = 0;
      const fatalHold = gateNow.hold && gateNow.hold !== 'rotating' ? gateNow.hold : null;
      if (fatalHold) {
        const canSplitRotate = fatalHold === 'paused' || fatalHold.startsWith('watchdog_');
        const knock = fatalHold.startsWith('watchdog_') ? batch.filter(isWatchdogKnock) : [];
        const rotSys = canSplitRotate && gateNow.rotating ? batch.filter(isRotateSystemLetter) : [];
        const passIds = new Set([...knock, ...rotSys].map((l) => l.id));
        const others = batch.filter((l) => !passIds.has(l.id));
        markHold(others, fatalHold);
        gateHeldCount = others.length;
        gateHeldOthers = others.length;
        if (knock.length === 0 && rotSys.length === 0) {
          return { ok: false, hold: fatalHold, count: others.length };
        }
        // 每个拆出子批必须独立重判（systemOnly:true 只豁免 D2-5 重生门，blocked / no_input_box /
        // terminal_absent 等其余门仍照常生效）；全部子批都失败则整体留局。
        const deliverableSubset = [];
        let lastHold = fatalHold;
        for (const subset of [knock, rotSys]) {
          if (subset.length === 0) continue;
          const subGate = await checkGate(ctx, gateMember, { letters: subset, systemOnly: true, requireScreen });
          if (subGate.hold) {
            markHold(subset, subGate.hold);
            gateHeldCount += subset.length;
            lastHold = subGate.hold;
            continue;
          }
          gateNow = subGate;
          deliverableSubset.push(...subset);
        }
        if (deliverableSubset.length === 0) {
          return { ok: false, hold: lastHold, count: gateHeldCount };
        }
        deliverable = deliverableSubset;
      }
      let heldRotating = [];
      if (gateNow.rotating) {
        heldRotating = deliverable.filter((l) => l.system !== true);
        deliverable = deliverable.filter((l) => l.system === true);
        markHold(heldRotating, 'rotating');
        if (deliverable.length === 0) {
          return { ok: false, hold: 'rotating', count: heldRotating.length };
        }
      }
      return {
        ok: true,
        gate: gateNow,
        deliverable,
        heldRotating,
        gateHeldCount,
        gateHeldOthers,
        fatalHold,
      };
    };
    // 单锁多通道投递：stampAttempt → checkGate → deliverBatch；finally 清在途标记。
    const deliverUrgentBatch = async (list, target) => {
      const paneMember = {
        ...member,
        ...(target?.term ? { hcTerm: String(target.term) } : {}),
        ...(target?.engine ? { engine: String(target.engine) } : {}),
      };
      const laneInfo = target?.term || target?.engine
        ? { targetTerm: String(paneMember.hcTerm ?? ''), targetEngine: String(paneMember.engine ?? '') }
        : {};
      stampAttempt(list);
      try {
        const requireScreen = await gateRequireScreenFor(ctx, paneMember);
        const gate = await checkGate(ctx, paneMember, { systemOnly: false, letters: list, requireScreen });
        if (gate.dead === 'no_route') {
          for (const l of list) {
            try {
              if (settleQueuedDead(root, role, l.id, { state: 'dead', deadReason: 'no_route' })) {
                appendMailLog(root, role, 'dead', { from: l.from ?? '', to: role, id: l.id, reason: 'no_route' });
              }
            } catch { /* ignore */ }
          }
          return { role, outcome: 'dead', reason: 'no_route', count: list.length, ...laneInfo };
        }
        // C263~C266：urgent 旁路与主分支共用同一门禁过滤——rotating 下 system 紧急信
        // （rotate_instruct / firstSentence / rotate_warn）照常放行，paused / watchdog_* 下
        // 敲门信与 rotate system 信同样拆子批独立重判；被拦信按实际原因留局。
        const filtered = await filterGateBatch(list, gate, paneMember, requireScreen);
        if (!filtered.ok) {
          return { role, outcome: 'held', hold: filtered.hold, count: filtered.count, ...laneInfo };
        }
        const finalMember = {
          ...paneMember,
          hcTerm: filtered.gate.term || paneMember.hcTerm,
          ...(filtered.gate.status?.state ? { hcState: String(filtered.gate.status.state) } : {}),
        };
        const res = await deliverBatch(ctx, finalMember, filtered.deliverable, {
          notification: { count: listQueue(root, role).length, id: nextNotificationId(ctx.now()) },
        });
        return {
          ...res,
          count: filtered.deliverable.length,
          heldRotating: filtered.heldRotating.length,
          gateHold: filtered.fatalHold ?? null,
          gateHeldCount: filtered.gateHeldCount,
          gateHeldOthers: filtered.gateHeldOthers,
          ...laneInfo,
        };
      } finally {
        clearAttemptInFlight(list);
      }
    };
    /**
     * 共享 !win.open 拆分：只有 notified_unread / notified_recent 可被 urgent 旁路；
     * sending / circuit_open 等其它关闭原因与未到期 urgent 仍按原逻辑留局。
     * markRest=false 用于初始整信箱预判（保留原有「仅返回 held、不写普通信」行为）。
     */
    const bypassUrgentWindow = async (list, reason, { markRest = true } = {}) => {
      if (reason !== 'notified_unread' && reason !== 'notified_recent') return null;
      const candidates = list.filter(urgentEligible);
      if (candidates.length === 0) return null;
      const urgentBatch = candidates.filter(urgentDue);
      if (urgentBatch.length === 0) {
        if (markRest) {
          for (const l of list) {
            try { noteTransientHold(root, role, l.id, reason, { from: l.from ?? '' }); } catch { /* ignore */ }
          }
        }
        return { rest: list, results: [], retryWait: true };
      }
      const urgentIds = new Set(urgentBatch.map((l) => l.id));
      const rest = list.filter((l) => !urgentIds.has(l.id));
      const results = [];
      for (const g of groupUrgentByTarget(urgentBatch)) {
        results.push(await deliverUrgentBatch(g.letters, g.target));
      }
      if (markRest) {
        for (const l of rest) {
          try { noteTransientHold(root, role, l.id, reason, { from: l.from ?? '' }); } catch { /* ignore */ }
        }
      }
      return { rest, results, retryWait: false };
    };
    // C109 / D-048：同一投递道最多一条待发通知——在途 sending、已通知未读搭车或静默窗内，本轮零 paste/Enter。
    // 080 F1 定向信按目标窗格独立成道：有 legacy 信时先按整信箱预判（legacy 仍受全信箱单通知约束），
    // 只有定向信时看第一个定向道；后续定向组按目标道、legacy 尾批按整信箱复判。
    const initialUntargeted = letters.filter((l) => !l.targetTerm && !l.targetEngine);
    const initialTarget = letters.find((l) => l.targetTerm || l.targetEngine) ?? null;
    const initialLane = initialUntargeted.length > 0
      ? null
      : (initialTarget ? { term: initialTarget.targetTerm ?? null, engine: initialTarget.targetEngine ?? null } : null);
    const win = notificationWindow(root, role, ctx.now(), process.env, initialLane);
    if (!win.open) {
      const bypass = await bypassUrgentWindow(letters, win.reason, { markRest: false });
      if (bypass) {
        if (bypass.retryWait) {
          roles.push({ role, outcome: 'held', hold: 'retry_wait', count: bypass.rest.length });
          continue;
        }
        roles.push(...bypass.results);
        if (bypass.rest.length > 0) {
          roles.push({ role, outcome: 'held', hold: win.reason, count: bypass.rest.length });
        }
        continue;
      }
      roles.push({ role, outcome: 'held', hold: win.reason, count: allLetters.length });
      continue;
    }
    // C107：首投立即；被 hold 后按该信**实际目标引擎**的 `[engine.mail] retryWaitMs` 门控
    // （定向信看 targetEngine，常规信看 member.engine；全局 MAIL_RETRY_INTERVAL_MS 仅作覆盖）。
    // 在真正尝试之前持久化 lastNotifyAttemptAt，崩溃重启也不会在重试窗内风暴重试。
    letters = letters.filter((l) => {
      const letterEngine = l.targetEngine ? String(l.targetEngine) : String(member.engine ?? '');
      return attemptDue(l, nowTick, resolveEngineRetryMs(ctx, letterEngine));
    });
    if (letters.length === 0) {
      roles.push({ role, outcome: 'held', hold: 'retry_wait', count: allLetters.length });
      continue;
    }
    // 080 F1（C097）：带预定目标的信先按目标分批独立投递（门禁按目标窗格重判），
    // 无目标 legacy 信才继续走下方 roster 门禁原路径（保持 get 序与批语义不变）。
    const targetedGroups = [];
    const untargetedLetters = [];
    for (const l of letters) {
      const tTerm = l.targetTerm ? String(l.targetTerm) : null;
      const tEngine = l.targetEngine ? String(l.targetEngine) : null;
      if (!tTerm && !tEngine) { untargetedLetters.push(l); continue; }
      const key = `${tTerm ?? ''}|${tEngine ?? ''}`;
      let g = targetedGroups.find((x) => x.key === key);
      if (!g) {
        g = { key, target: { term: tTerm, engine: tEngine }, letters: [] };
        targetedGroups.push(g);
      }
      g.letters.push(l);
    }
    // C109 目标防饥饿：静默窗开放后优先通知「尚未通知」的信，其次 notifiedAt 最旧，再按 FIFO。
    // D-048：已通知且仍有其它目标批未通知时，旧目标批必须让位（不重复投通知），新批先投。
    const groupOrderKey = (g) => {
      const times = g.letters.map((l) => Number(l.notifiedAt) || 0);
      const hasUnnotified = times.some((t) => t === 0);
      return { hasUnnotified, oldestNotified: hasUnnotified ? 0 : Math.min(...times), firstId: g.letters[0]?.id ?? '' };
    };
    targetedGroups.sort((a, b) => {
      const ka = groupOrderKey(a);
      const kb = groupOrderKey(b);
      if (ka.hasUnnotified !== kb.hasUnnotified) return ka.hasUnnotified ? -1 : 1;
      if (ka.oldestNotified !== kb.oldestNotified) return ka.oldestNotified - kb.oldestNotified;
      return ka.firstId < kb.firstId ? -1 : ka.firstId > kb.firstId ? 1 : 0;
    });
    const anyGroupPending = targetedGroups.some((g) => g.letters.some((l) => !(Number(l.notifiedAt) > 0)));
    let notifiedThisTick = false;
    for (const g of targetedGroups) {
      const gPending = g.letters.some((l) => !(Number(l.notifiedAt) > 0));
      // 一条通知/轮：前一组已投过通知，后一组本轮绝不再刷。
      // D-048：仍有别的目标批没通知过时，已通知的旧批让位——等读/读空后才允许重复提醒。
      if (notifiedThisTick || (anyGroupPending && !gPending)) {
        const bypass = await bypassUrgentWindow(g.letters, 'notified_unread');
        if (bypass) {
          if (bypass.retryWait) {
            roles.push({ role, outcome: 'held', hold: 'retry_wait', count: bypass.rest.length, ...g.target });
            continue;
          }
          roles.push(...bypass.results);
          if (bypass.results.some((res) => !['held', 'dead', 'empty'].includes(String(res.outcome ?? '')))) notifiedThisTick = true;
          continue;
        }
        for (const l of g.letters) {
          try { noteTransientHold(root, role, l.id, 'notified_unread', { from: l.from ?? '' }); } catch { /* ignore */ }
        }
        roles.push({ role, outcome: 'held', hold: 'notified_unread', count: g.letters.length, ...g.target });
        continue;
      }
      const w = notificationWindow(root, role, ctx.now(), process.env, g.target);
      if (!w.open) {
        const bypass = await bypassUrgentWindow(g.letters, w.reason);
        if (bypass) {
          if (bypass.retryWait) {
            roles.push({ role, outcome: 'held', hold: 'retry_wait', count: bypass.rest.length, ...g.target });
            continue;
          }
          roles.push(...bypass.results);
          if (bypass.results.some((res) => !['held', 'dead', 'empty'].includes(String(res.outcome ?? '')))) notifiedThisTick = true;
          continue;
        }
        for (const l of g.letters) {
          try { noteTransientHold(root, role, l.id, w.reason, { from: l.from ?? '' }); } catch { /* ignore */ }
        }
        roles.push({ role, outcome: 'held', hold: w.reason, count: g.letters.length, ...g.target });
        continue;
      }
      const groupTerm = g.target.term || member.hcTerm;
      if (groupTerm && isTerminalCircuitOpen(ctx, groupTerm)) {
        for (const l of g.letters) {
          try { applyHold(root, role, l.id, { reason: 'circuit_open', now: ctx.now() }); } catch { /* ignore */ }
        }
        roles.push({ role, outcome: 'held', hold: 'circuit_open', count: g.letters.length, ...g.target });
        continue;
      }
      stampAttempt(g.letters);
      try {
        const res = await deliverTargetedBatch(ctx, member, g.target, g.letters);
        roles.push(res);
        // held/dead 表示本轮未产生通知，后续目标批仍可尝试；其余结局（含 send_uncertain）占用本轮唯一通知。
        if (!['held', 'dead', 'empty'].includes(String(res.outcome ?? ''))) notifiedThisTick = true;
      } finally {
        clearAttemptInFlight(g.letters);
      }
    }
    letters = untargetedLetters;
    if (letters.length === 0) continue;
    // 目标组已发通知：同信箱的 legacy 信本轮不得再刷（一条通知/轮）；否则按整信箱复判。
    if (notifiedThisTick) {
      const bypass = await bypassUrgentWindow(letters, 'notified_unread');
      if (bypass) {
        if (bypass.retryWait) {
          roles.push({ role, outcome: 'held', hold: 'retry_wait', count: bypass.rest.length });
          continue;
        }
        roles.push(...bypass.results);
        continue;
      }
      for (const l of letters) {
        try { noteTransientHold(root, role, l.id, 'notified_unread', { from: l.from ?? '' }); } catch { /* ignore */ }
      }
      roles.push({ role, outcome: 'held', hold: 'notified_unread', count: letters.length });
      continue;
    }
    const afterTargets = notificationWindow(root, role, ctx.now(), process.env);
    if (!afterTargets.open) {
      const bypass = await bypassUrgentWindow(letters, afterTargets.reason);
      if (bypass) {
        if (bypass.retryWait) {
          roles.push({ role, outcome: 'held', hold: 'retry_wait', count: bypass.rest.length });
          continue;
        }
        roles.push(...bypass.results);
        continue;
      }
      for (const l of letters) {
        try { noteTransientHold(root, role, l.id, afterTargets.reason, { from: l.from ?? '' }); } catch { /* ignore */ }
      }
      roles.push({ role, outcome: 'held', hold: afterTargets.reason, count: letters.length });
      continue;
    }
    if (member.hcTerm && member.hcTerm !== '—' && isTerminalCircuitOpen(ctx, member.hcTerm)) {
      for (const l of letters) {
        try { applyHold(root, role, l.id, { reason: 'circuit_open', now: ctx.now() }); } catch { /* ignore */ }
      }
      roles.push({ role, outcome: 'held', hold: 'circuit_open', count: letters.length });
      continue;
    }
    stampAttempt(letters);
    try {
      // D2 门禁（重生中：非 system 信留局、system 信放行——先按普通批判门，重生时再拆 system 子批）
      // 门禁读屏开关按活动通道的 meta.needs 解耦：有不读屏通道时不提前拦截未知屏。
      const requireScreen = await gateRequireScreenFor(ctx, member);
      const gate = await checkGate(ctx, member, { systemOnly: false, letters, requireScreen });
      if (gate.dead === 'no_route') {
        for (const l of letters) {
          try {
            if (settleQueuedDead(root, role, l.id, { state: 'dead', deadReason: 'no_route' })) {
              appendMailLog(root, role, 'dead', { from: l.from ?? '', to: role, id: l.id, reason: 'no_route' });
            }
          } catch { /* ignore */ }
        }
        roles.push({ role, outcome: 'dead', reason: 'no_route', count: letters.length });
        continue;
      }
      // C085 / D3 / C154 二.1：门禁拆批（watchdog 敲门信 / rotating 下 rotate system 信）与 rotating
      // 只留非 system 信的语义统一收敛到 filterGateBatch，主分支与 urgent 旁路同一套判定。
      const filtered = await filterGateBatch(letters, gate, member, requireScreen);
      if (!filtered.ok) {
        roles.push({ role, outcome: 'held', hold: filtered.hold, count: filtered.count });
        continue;
      }
      const gateNow = filtered.gate;
      const deliverable = filtered.deliverable;
      // C109：一条通知覆盖全部可投未读；不再按正文封数/字节拆批。
      const take = deliverable;
      const paneMember = {
        ...member,
        hcTerm: gateNow.term || member.hcTerm,
        ...(gateNow.status?.state ? { hcState: String(gateNow.status.state) } : {}),
      };
      const batchResult = await deliverBatch(ctx, paneMember, take, {
        notification: { count: listQueue(root, role).length, id: nextNotificationId(ctx.now()) },
      });
      roles.push({
        ...batchResult,
        count: take.length,
        leftQueued: 0,
        heldRotating: filtered.heldRotating.length,
        gateHold: filtered.fatalHold ?? null,
        gateHeldCount: filtered.gateHeldCount,
        gateHeldOthers: filtered.gateHeldOthers,
      });
    } finally {
      clearAttemptInFlight(letters);
    }
  }
  return { roles, recovery, swept, expired };
  } finally {
    pruneExpiredBreakers(ctx, { pruneHalfOpen: true });
  }
}

// ---------- deliverSystemNow：重生同步投递 system 信 ----------

/**
 * 供重生同步投递 system 信（S7 接入）：入邮局（system:true，0 秒返回 ID）后立即对该收件人
 * 跑一批并等待结果；awaitMs（默认 60s）内未到终态 → { ok:false, timeout:true }。
 * opts.from（默认 watchdog）/ opts.type 可指定（正文 signedText 须已按协议签名）。
 * opts.engine（F4，向后兼容可选）：调用方显式指定目标引擎（跨引擎接棒/强制写作指令），用于
 *   checkGate 识别与 D5 适配器选择；缺省仍用 roster 成员引擎。
 * F7：同步路径同样过 D2 门禁——只免除 D2-5 重生门（systemOnly）与 C081 已批准的敲门信规则；
 *   blocked / paused / 无输入框等不满足时信件留局，不调用 socket/PTY 适配器。
 * opts.enqueuedId（可选，内部参数）：投递已在邮局里的信（rotate 预入局后按 id 调 server）；
 *   delivered/dead 直返；claimed/sending 只等待绝不重投；manual_clear 不抢投；不存在返回 unknown_id。
 * opts.sessionScoped / opts.boundNativeId / opts.urgent（结构化标记，W4-B 联动）：只透传到新入队信件，
 *   enqueuedId 复用既有信件时不重复入队、不改写其标记。
 */
export async function deliverSystemNow(ctx, role, signedText, { awaitMs = 60_000, from = 'watchdog', type = null, engine = null, term = null, enqueuedId = null, sessionScoped = false, boundNativeId = null, urgent = false } = {}) {
  const root = ctx.root;
  if (!root) return { ok: false, error: 'no_root' };
  if (!role) return { ok: false, error: 'bad_args' };
  try {
  const reqTerm = term ? String(term) : null;
  const reqEngine = engine ? String(engine) : null;
  // 080 F1（C097）：落盘目标优先于调用参数；两者都在且冲突 → 拒绝，绝不改道。
  let wantTerm = reqTerm;
  let wantEngine = reqEngine;
  let id;
  // 通知终态（C109）：ok 仅要求「已通知」或「已读」；目标窗格必须可核对。
  const notifiedResult = (rec) => {
    const gotTerm = rec?.notifiedTerm ? String(rec.notifiedTerm) : (rec?.deliveredTerm ? String(rec.deliveredTerm) : null);
    const gotEngine = rec?.notifiedEngine ? String(rec.notifiedEngine) : (rec?.deliveredEngine ? String(rec.deliveredEngine) : null);
    const read = rec?.state === 'delivered';
    const base = {
      id, notified: true, read, via: rec?.notifiedVia ?? rec?.via ?? null,
      notificationId: rec?.notificationId ?? null,
      targetTerm: wantTerm, targetEngine: wantEngine, notifiedTerm: gotTerm, notifiedEngine: gotEngine,
    };
    if (wantTerm && !gotTerm) return { ok: false, ...base, code: 'notified_target_unknown' };
    if (wantTerm && gotTerm !== wantTerm) return { ok: false, ...base, code: 'notified_target_mismatch' };
    if (wantEngine && !gotEngine) return { ok: false, ...base, code: 'notified_target_unknown' };
    if (wantEngine && gotEngine !== wantEngine) return { ok: false, ...base, code: 'notified_target_mismatch' };
    return { ok: true, ...base };
  };
  const isSettledForNotify = (rec) => Boolean(rec && (rec.state === 'delivered' || Number(rec.notifiedAt) > 0));
  if (enqueuedId != null) {
    id = String(enqueuedId);
    const existing = readMail(root, role, id);
    if (!existing) return { ok: false, id, code: 'unknown_id' };
    const letterTerm = existing.targetTerm ? String(existing.targetTerm) : null;
    const letterEngine = existing.targetEngine ? String(existing.targetEngine) : null;
    if ((letterTerm && reqTerm && letterTerm !== reqTerm) || (letterEngine && reqEngine && letterEngine !== reqEngine)) {
      return { ok: false, id, code: 'target_mismatch', targetTerm: letterTerm, targetEngine: letterEngine };
    }
    wantTerm = letterTerm || reqTerm;
    wantEngine = letterEngine || reqEngine;
    if (existing.state === 'delivered') return notifiedResult(existing);
    if (existing.state === 'dead') return { ok: false, id, dead: existing.deadReason ?? null };
    // C107/C108：escalated 已交人工/看门狗，不再重传；系统通知自身卡在清场失败也不自动重贴。
    if (existing.state === 'escalated') return { ok: false, id, hold: 'escalated', state: 'escalated' };
    if (existing.holdReason === 'system_notify_manual' || existing.holdReason === 'system_notify_failed') {
      return { ok: false, id, hold: existing.holdReason, state: existing.state };
    }
    if (existing.state === 'claimed' || existing.state === 'sending') {
      // 已有投递者在途（含 socket 路径）：只等终态，绝不二次投递（socket 不取 .deliver.lock）。
      const deadline = ctx.now() + (Number(awaitMs) > 0 ? Number(awaitMs) : 60_000);
      for (;;) {
        const record = readMail(root, role, id);
        if (isSettledForNotify(record)) return notifiedResult(record);
        if (record?.state === 'dead') return { ok: false, id, dead: record.deadReason ?? null };
        if (ctx.now() >= deadline) return { ok: false, id, timeout: true, state: record?.state ?? null };
        await ctx.sleep(Math.min(200, Math.max(1, deadline - ctx.now())));
      }
    }
    if (Number(existing.notifiedAt) > 0) return notifiedResult(existing);
    if (existing.state === 'manual_clear' || existing.holdReason === 'manual_clear') {
      return { ok: false, id, hold: 'manual_clear', state: existing.state };
    }
  } else {
    if (typeof signedText !== 'string' || !signedText.trim()) return { ok: false, error: 'bad_args' };
    // C097 P2-1：调用方显式目标可能是 roster name；落盘前统一归一成真实 address，
    // 否则 deliveredTerm(address) 与 targetTerm(name) 会伪 mismatch。解析失败 fail-closed（不落盘）。
    if (wantTerm && !isTerminalCircuitOpen(ctx, wantTerm)) {
      const g = await safeGetAsync(ctx, wantTerm);
      if (g?.error !== 'circuit_open') {
        if (!g || g.error || g.state !== 'live') return { ok: false, error: 'target_unresolved', targetTerm: wantTerm };
        wantTerm = paneTerm(g, wantTerm);
      }
    }
    try {
      ({ id } = enqueueMail(root, {
        from, to: role, type, system: true, signed: signedText,
        targetTerm: wantTerm, targetEngine: wantEngine,
        sessionScoped: Boolean(sessionScoped),
        boundNativeId: boundNativeId ? String(boundNativeId) : null,
        urgent: Boolean(urgent),
      }));
    } catch (e) {
      return { ok: false, error: String(e?.message ?? e) };
    }
  }
  // S6（AT9）：同信箱已有其它系统通知停等时，框内可能残留半截通知。新的系统信只并入同一 hold，
  // 绝不走 socket/PTY；普通信保持原样交给常规 tick，不在这里放宽或改写。
  let otherHeldSystem = [];
  try {
    otherHeldSystem = listQueue(root, role).filter((l) => l.id !== id
      && (l.holdReason === 'system_notify_failed' || l.holdReason === 'system_notify_manual'));
  } catch { otherHeldSystem = []; }
  if (otherHeldSystem.length > 0) {
    const reason = String(otherHeldSystem[0].holdReason);
    const current = readMail(root, role, id);
    if (current && current.system === true && current.state === 'queued') {
      try { applyHold(root, role, id, { reason, now: ctx.now() }); } catch { /* ignore */ }
    }
    return { ok: false, id, hold: reason, state: readMail(root, role, id)?.state ?? current?.state ?? null };
  }
  // 立即对该收件人跑一批（同步等结果）；无路由 → 直接转死信 no_route
  let member = null;
  try {
    member = parseRoster(root).members.find((m) => m.role === role) ?? null;
  } catch { member = null; }
  if (!member) {
    try {
      if (settleQueuedDead(root, role, id, { state: 'dead', deadReason: 'no_route' })) {
        appendMailLog(root, role, 'dead', { from, to: role, id, reason: 'no_route' });
      }
    } catch { /* ignore */ }
    return { ok: false, id, dead: 'no_route' };
  }
  // G4：engine/term 均显式覆盖 roster（切换前旧会话、切换后新会话各自传真实值）。
  const effectiveMember = {
    ...member,
    ...(wantEngine ? { engine: String(wantEngine) } : {}),
    ...(wantTerm ? { hcTerm: String(wantTerm) } : {}),
  };
  let letter = readMail(root, role, id);
  // 已通知（或已读）即已达本次同步投递目的：直接返回通知结果，不因 lastNotifyAttemptAt 误报 retry_wait。
  if (letter && isSettledForNotify(letter)) return notifiedResult(letter);
  if (letter && letter.state === 'dead') return { ok: false, id, dead: letter.deadReason ?? null };
  // C107：同一封信被 hold 后按该信目标引擎的 retryWaitMs 不再重复门禁/通知（首投 lastNotifyAttemptAt 为空，立即放行）。
  // T420 / C258：若另一投递员正在途（刚 stampAttempt 尚未置 sending / 持投递锁 / attemptInFlight 存活未过期），
  // 按「正在投递」等待结果，绝不立即 retry_wait 让上层误判跳过；只有真不重复的 idle hold 才保持立即返回。
  const retryMs = resolveEngineRetryMs(ctx, effectiveMember.engine);
  if (letter && !attemptDue(letter, ctx.now(), retryMs)) {
    const attemptActive = (rec) => {
      if (!rec) return false;
      if (rec.state === 'sending') return true;
      const nowMs = ctx.now();
      if (deliverLockOwnerAlive(readDeliverLock(root, role), nowMs)) return true;
      const inflight = rec.attemptInFlight;
      return Boolean(inflight)
        && isPidAlive(Number(inflight.pid))
        && Math.abs(nowMs - Number(inflight.at || 0)) <= 10_000;
    };
    if (!attemptActive(letter)) {
      return { ok: false, id, hold: letter.holdReason ?? 'retry_wait', timeout: true, state: letter.state ?? 'queued' };
    }
    const deadline = ctx.now() + (Number(awaitMs) > 0 ? Number(awaitMs) : 60_000);
    for (;;) {
      const record = readMail(root, role, id);
      if (isSettledForNotify(record)) return notifiedResult(record);
      if (record?.state === 'dead') return { ok: false, id, dead: record.deadReason ?? null };
      if (!attemptActive(record)) {
        // 在途已结束：若仍处于重试窗且 hold 已落盘 → 如实返回 hold；否则重试窗已开，自投一次。
        if (!attemptDue(record, ctx.now(), retryMs)) {
          return { ok: false, id, hold: record?.holdReason ?? 'retry_wait', timeout: true, state: record?.state ?? 'queued' };
        }
        letter = record;
        break;
      }
      if (ctx.now() >= deadline) return { ok: false, id, timeout: true, state: record?.state ?? null, hold: record?.holdReason ?? null };
      await ctx.sleep(Math.min(200, Math.max(1, deadline - ctx.now())));
    }
  }
  const spec = getMailSpec(String(effectiveMember.engine ?? ''));
  const isC081Knock = letter?.from === 'watchdog' && letter?.type === 'watchdog_inquiry';
  const markHold = (reason) => {
    try { applyHold(root, role, id, { reason, now: ctx.now() }); } catch { /* ignore */ }
    return { ok: false, id, hold: reason, timeout: true, state: 'queued' };
  };
  if (effectiveMember.hcTerm && effectiveMember.hcTerm !== '—' && isTerminalCircuitOpen(ctx, effectiveMember.hcTerm)) {
    return markHold('circuit_open');
  }
  try { if (letter) transitionQueued(root, role, id, { lastNotifyAttemptAt: ctx.now() }); } catch { /* 时间戳失败不阻断 */ }
  // F7：同步路径也受 D2 门禁。配置了 `channels` 的引擎同样走统一通道循环前的完整 checkGate
  // （systemOnly 仅豁免重生门，C081 敲门规则由 letters 批规则放行）；读屏门按活动通道 meta.needs 解耦。
  // 只有旧配置（无 channels 且 adapter=pty）才走下方 PTY 兜底预检。
  let holdReason = null;
  const explicitMailSpec = resolveCtxMailSpec(ctx, effectiveMember.engine);
  const engineMail = explicitMailSpec && (Array.isArray(explicitMailSpec.channels) || (explicitMailSpec.channel && typeof explicitMailSpec.channel === 'object'))
    ? explicitMailSpec
    : (getEngineSpec(String(effectiveMember.engine ?? ''))?.mail ?? null);
  const hasChannels = Array.isArray(engineMail?.channels) && engineMail.channels.length > 0;
  const convenienceChannel = Boolean(spec.adapter && spec.adapter !== 'pty');
  if (hasChannels || convenienceChannel) {
    const requireScreen = await engineRequiresGateScreen(String(effectiveMember.engine ?? ''), {
      ...(explicitMailSpec ? { mailSpec: explicitMailSpec } : {}),
      ...(ctx.channelsDir ? { channelsDir: ctx.channelsDir } : {}),
      ...(typeof ctx.channelLoader === 'function' ? { loader: ctx.channelLoader } : {}),
    });
    let gate = null;
    try {
      gate = await checkGate(ctx, effectiveMember, { systemOnly: true, letters: letter ? [letter] : [], requireScreen });
    } catch (e) {
      return { ok: false, id, error: String(e?.message ?? e), state: 'queued' };
    }
    if (gate.dead === 'no_route') {
      try {
        if (settleQueuedDead(root, role, id, { state: 'dead', deadReason: 'no_route' })) {
          appendMailLog(root, role, 'dead', { from, to: role, id, reason: 'no_route' });
        }
      } catch { /* ignore */ }
      return { ok: false, id, dead: 'no_route' };
    }
    holdReason = gate.hold ?? null;
    if (gate.term) effectiveMember.hcTerm = gate.term; // 通道写入必须用代理层同一个窗格地址
    if (gate.status?.state) effectiveMember.hcState = String(gate.status.state);
  } else {
    // D3 / C154 二.1：PTY 分支同样复用重生 system 批判定——重生态下的 rotate system 信不再被
    // 暂停（D2-3）/看门狗异常（D2-4）扣住；blocked / terminal_absent / no_input_box 等仍由
    // 下方 get 与 D3 observe/SNAPSHOT 兜底。
    const g = await safeGetAsync(ctx, effectiveMember.hcTerm);
    const rotating = !g || g.error ? null : rotatingStateSafe(root, role, g.labels ?? {});
    const allRotateSystem = isAllRotateSystemBatch(letter ? [letter] : []);
    if (!(allRotateSystem && Boolean(rotating))) {
      if (isMemberPaused(root, effectiveMember)) holdReason = 'paused';
      else {
        const wd = readWatchdogAnomaly(root, role);
        if (wd && !isC081Knock) holdReason = `watchdog_${wd}`;
      }
    }
    if (!holdReason) {
      // PTY 的 deliverBatchPty 以 member.hcTerm 建 gate/锁标签键：投递前解析一次地址，失败留局。
      if (g?.error === 'circuit_open' || isTerminalCircuitOpen(ctx, effectiveMember.hcTerm)) return markHold('circuit_open');
      if (!g || g.error || g.state !== 'live') return markHold('terminal_absent');
      effectiveMember.hcTerm = paneTerm(g, effectiveMember.hcTerm);
      if (isTerminalCircuitOpen(ctx, effectiveMember.hcTerm)) return markHold('circuit_open');
    }
  }
  if (holdReason) return markHold(holdReason);
  let batchResult = null;
  try {
    batchResult = await deliverBatch(ctx, effectiveMember, letter ? [letter] : []);
  } catch { /* 批内已兜底；结果以下轮询为准 */ }
  const deadline = ctx.now() + (Number(awaitMs) > 0 ? Number(awaitMs) : 60_000);
  for (;;) {
    const record = readMail(root, role, id);
    if (isSettledForNotify(record)) return notifiedResult(record);
    if (record?.state === 'dead') return { ok: false, id, dead: record.deadReason ?? null };
    if (ctx.now() >= deadline) return { ok: false, id, timeout: true, state: record?.state ?? null, hold: batchResult?.hold ?? record?.holdReason ?? null };
    await ctx.sleep(Math.min(200, Math.max(1, deadline - ctx.now())));
  }
  } finally {
    pruneExpiredBreakers(ctx);
  }
}

// ---------- 崩溃恢复 recoverInFlight ----------

/** 清理无主 mail: 投递锁标签（服务启动 / 每轮）：pty_lock reason 以 mail: 开头 + 全部 mail_phase/mail_until/ttl。
 *  返回 Map<role, 窗格地址>（复用同一次 hc get，供 recoverInFlight 的读屏/贴回使用）。 */
async function clearOrphanMailLabels(ctx, out) {
  const addresses = new Map();
  let roster;
  try { roster = parseRoster(ctx.root); } catch { return addresses; }
  for (const m of roster.members) {
    if (!m.hcTerm || m.hcTerm === '—') continue;
    if (isTerminalCircuitOpen(ctx, m.hcTerm)) continue;
    const g = await safeGetAsync(ctx, m.hcTerm);
    if (!g || g.error) continue;
    const term = paneTerm(g, m.hcTerm);
    addresses.set(m.role, term);
    if (isTerminalCircuitOpen(ctx, term)) continue;
    if (!g.labels) continue;
    const reason = String(g.labels[PTY_LOCK_LABEL] ?? '');
    const mailPhase = String(g.labels[MAIL_PHASE_LABEL] ?? '');
    if (!reason.startsWith('mail:') && mailPhase === '') continue;
    // F6：仍有新鲜投递锁且 pid 存活的主人才保留；新鲜 timestamp + 已死 pid 算无主，必须清标签。
    if (deliverLockOwnerAlive(readDeliverLock(ctx.root, m.role), ctx.now())) continue;
    try {
      await releasePtyLockAsync(ctx, term);
      await clearTtlLabelAsync(ctx, term);
      await setMailPhaseLabelsAsync(ctx, term, '', 0);
      out.labelsCleared += 1;
    } catch { /* ignore */ }
  }
  return addresses;
}

/**
 * 崩溃恢复（投递员启动时与每轮，D3）：
 * 1) state=sending 且（信件文件 mtime）超过 120s → `hc read --lines 400` 查通知 marker：
 *    找到（且不在当前屏）→ 已通知（仍 queue 未读）；否则 → queued（attempts+1）。
 * 2) stashed/pending_restore 且无有效投递锁的暂存 → 输入框 ready 且为空时贴回（比对相等删 /
 *    折叠保留 / 否则 card），否则转 card。
 * 3) 清理无主 mail: 锁标签与 mail_phase 标签。
 */
export async function recoverInFlight(ctx) {
  const root = ctx.root;
  if (!root) return { skipped: 'no_root', notified: [], requeued: [], restored: [], carded: [], placeholderDropped: [], labelsCleared: 0 };
  const out = { notified: [], requeued: [], restored: [], carded: [], placeholderDropped: [], labelsCleared: 0 };
  const addresses = await clearOrphanMailLabels(ctx, out);
  let roster = null;
  try { roster = parseRoster(root); } catch { roster = null; }
  for (const role of listMailRoles(root)) {
    const member = roster?.members.find((m) => m.role === role) ?? null;
    const term = addresses.get(role)
      || (member?.hcTerm && member.hcTerm !== '—' ? member.hcTerm : null);
    const engine = String(member?.engine ?? '');
    // ① sending 超时查屏：C109 起只证明「通知已提交」，绝不再判 delivered（已读才算送达）。
    for (const letter of listQueue(root, role)) {
      if (letter.state !== 'sending') continue;
      let mtimeMs = 0;
      try { mtimeMs = statSync(join(root, 'work', 'mail', role, 'queue', `${letter.id}.json`)).mtimeMs; } catch { continue; }
      if (!(ctx.now() - mtimeMs > STUCK_SENDING_MS)) continue;
      // 080 C097：目标信必须在它自己的窗格查屏，绝不落到 roster 默认窗格（否则误判回队并重复投递）。
      let letterTerm = null;
      let letterGetCircuitOpen = false;
      if (letter.targetTerm) {
        const rawTarget = String(letter.targetTerm).trim();
        if (rawTarget === String(member?.hcTerm ?? '').trim() && addresses.has(role)) {
          letterTerm = addresses.get(role);
        } else if (isTerminalCircuitOpen(ctx, rawTarget)) {
          letterTerm = rawTarget;
          letterGetCircuitOpen = true;
        } else {
          const g = await safeGetAsync(ctx, rawTarget);
          if (g?.error === 'circuit_open') {
            letterTerm = rawTarget;
            letterGetCircuitOpen = true;
          } else {
            letterTerm = g && !g.error ? paneTerm(g, rawTarget) : rawTarget;
          }
        }
      } else {
        letterTerm = term;
      }
      const letterEngine = letter.targetEngine ? String(letter.targetEngine) : engine;
      const nid = letter.notificationId ? String(letter.notificationId) : null;
      // C109：新链只认通知 marker；旧版正文投递遗留的 〔信件 id〕 同样只当作「已提交」。
      const marker = nid ? notificationMarker(nid) : letterMarker(letter.id);
      const circuitOpen = letterGetCircuitOpen || Boolean(letterTerm && isTerminalCircuitOpen(ctx, letterTerm));
      const history = letterTerm && !circuitOpen ? await readHistory(ctx, letterTerm) : null;
      // C105 B1：marker 必须同时不在当前屏（还在输入框里就不算投出）；当前屏读失败一律不算。
      let currentScreen = null;
      if (!circuitOpen && typeof history === 'string' && history.includes(marker)) {
        const scr = letterTerm ? await readPlainTextAsync(ctx, letterTerm) : { error: 'read_failed' };
        currentScreen = !scr || scr.error || scr.complete === false ? null : String(scr.text ?? '');
      }
      const found = !circuitOpen && typeof history === 'string' && currentScreen !== null
        && historyMarkerOutsideScreen(history, currentScreen, letterEngine, marker);
      if (found) {
        try {
          markLettersNotified(root, role, [letter], {
            notificationId: nid ?? nextNotificationId(ctx.now()),
            now: ctx.now(), via: letter.via ?? 'pty', term: letterTerm, engine: letterEngine,
          });
          // 恢复确认同样是通道成功结局：补一次成功尝试并按需写 fallback.log（不标 delivered）。
          recordNotifyTrail(root, role, [letter], String(letter.via ?? 'pty'));
          out.notified.push(letter.id);
        } catch { /* ignore */ }
      } else if (letter.holdReason === 'send_uncertain' || letter.holdReason === 'send_attempting') {
        // P0 + F3：结果不确定的信绝不自动回队。send_attempting 是崩溃窗（Enter 可能已到达），
        // 统一转 send_uncertain 并写入/保留 holdSince，纳入 30/60 分钟处置链；
        // 已有 send_uncertain 若缺 holdSince，就地补齐并保留原文件 mtime（不重新封锁 isStaleSendUncertain 通知窗）。
        const holdSince = Number(letter.holdSince) > 0 ? Number(letter.holdSince) : ctx.now();
        if (letter.holdReason === 'send_attempting') {
          try {
            if (transitionQueued(root, role, letter.id, { state: 'sending', holdReason: 'send_uncertain', holdSince })) {
              appendMailLog(root, role, 'hold', { from: letter.from ?? '', to: role, id: letter.id, reason: 'send_uncertain' });
            }
          } catch { /* ignore */ }
        } else if (!(Number(letter.holdSince) > 0)) {
          try {
            if (transitionQueued(root, role, letter.id, { holdSince })) {
              try {
                const sec = mtimeMs / 1000;
                utimesSync(join(root, 'work', 'mail', role, 'queue', `${letter.id}.json`), sec, sec);
              } catch { /* mtime 还原失败不阻断 */ }
            }
          } catch { /* ignore */ }
        }
        continue;
      } else {
        if (circuitOpen || (letterTerm && isTerminalCircuitOpen(ctx, letterTerm))) continue;
        try {
          if (transitionQueued(root, role, letter.id, { state: 'queued', attempts: (Number(letter.attempts) || 0) + 1, holdReason: 'sending_stale' })) {
            appendMailLog(root, role, 'hold', { from: letter.from ?? '', to: role, id: letter.id, reason: 'sending_stale' });
            out.requeued.push(letter.id);
          }
        } catch { /* ignore */ }
      }
    }
    // ② 暂存恢复（无有效投递锁才动——在途投递员自己的暂存不动）
    if (deliverLockOwnerAlive(readDeliverLock(root, role), ctx.now())) continue;
    // C154 二.2：惰性取本角色标签（首次需要时才 hc get，普通路径零新增调用）。
    let roleLabelsPromise = null;
    const roleLabelsOnce = () => {
      if (!roleLabelsPromise) {
        roleLabelsPromise = (async () => {
          try {
            const g = await safeGetAsync(ctx, term);
            return (g && !g.error) ? (g.labels ?? {}) : {};
          } catch { return {}; }
        })();
      }
      return roleLabelsPromise;
    };
    for (const s of listStashes(root, role)) {
      const state = s.meta?.state;
      if (state !== 'stashed' && state !== 'pending_restore') continue;
      // C154 二.2：正常重生中跳过 rotate 暂缓的暂存（不贴回、不转 card、不删）；
      // 重生结束（null）或转 rotating_blocked 后按原 pending_restore 逻辑处理。
      if (s.meta?.deferredBy === 'rotate'
        && rotatingStateSafe(root, role, await roleLabelsOnce()) === 'rotating') continue;
      // I-134 + F1 + C117-reply G3：已由清场确认为真草稿（confirmedDraft=true）的暂存绝不单凭占位串丢弃；
      // 未确认占位（confirmedDraft !== true，含 false 与 undefined）一律保留不删，转 card(unconfirmed_placeholder)
      // 且零自动贴回（不每 3 秒重进 recoverInFlight，由 24h 清扫兜底）。
      let placeholder = false;
      if (s.meta?.confirmedDraft !== true) {
        try { placeholder = isPlaceholder(s.text, getInputSpec(stashEngine(s, engine))); } catch { placeholder = false; }
      }
      if (placeholder) {
        updateStashMeta(root, role, s.stashId, { state: 'card' });
        appendMailLog(root, role, 'card', { to: role, id: s.stashId, reason: 'unconfirmed_placeholder' });
        out.carded.push(s.stashId);
        continue;
      }
      // 080 C097：暂存按自身 meta.term/engine 恢复——目标 t6x 的草稿绝不贴进 roster 默认窗格。
      const sTerm = await stashPaneTermAsync(ctx, s, { fallback: term, rosterRaw: member?.hcTerm ?? '' });
      const sEngine = stashEngine(s, engine);
      if (!sTerm) {
        updateStashMeta(root, role, s.stashId, { state: 'card' });
        appendMailLog(root, role, 'card', { to: role, id: s.stashId, reason: 'no_term' });
        out.carded.push(s.stashId);
        continue;
      }
      if (isTerminalCircuitOpen(ctx, sTerm)) continue;
      const scr = await readScreenPair(ctx, sTerm, sEngine);
      if (scr.error === 'circuit_open' || isTerminalCircuitOpen(ctx, sTerm)) continue;
      if (!scr.error && ['ready', 'placeholder'].includes(scr.rec.state)) {
        // C100/C101：恢复同样只经 actionPaste 的已知全文 + anchor 核验；折叠只认实测规则。
        const pr = await pasteDraftVerified(ctx, sTerm, sEngine, s.text);
        if (pr.ok && pr.verifiedVia === 'exact') {
          deleteStashFiles(root, role, s.stashId);
          appendMailLog(root, role, 'stash_deleted', { to: role, id: s.stashId, reason: 'recovered_restored' });
          out.restored.push(s.stashId);
          continue;
        }
        if (pr.ok && pr.verifiedVia === 'collapsed') {
          appendMailLog(root, role, 'restore_ok', { to: role, id: s.stashId, reason: 'recovered_fold_keep' });
          out.restored.push(s.stashId);
          continue;
        }
        if (pr.reason === 'paste_failed' || pr.phase === 'precheck') {
          updateStashMeta(root, role, s.stashId, { state: 'pending_restore' });
          appendMailLog(root, role, 'restore_fail', { to: role, id: s.stashId, reason: sanitizeReasonCode(pr.reason) });
          continue;
        }
        updateStashMeta(root, role, s.stashId, { state: 'card' });
        appendMailLog(root, role, 'card', { to: role, id: s.stashId, reason: ['read_failed', 'read_incomplete'].includes(pr.reason) ? 'verify_read_failed' : 'mismatch' });
        out.carded.push(s.stashId);
        continue;
      }
      // 输入框非 ready（有草稿 / 不可见）：转 card
      updateStashMeta(root, role, s.stashId, { state: 'card' });
      appendMailLog(root, role, 'card', { to: role, id: s.stashId, reason: scr.error ? 'read_failed' : `box_${scr.rec.state}` });
      out.carded.push(s.stashId);
    }
  }
  return out;
}

// ---------- manualSend / markCopied ----------

/**
 * F2：解析 manualSend 目标窗格的实际引擎——
 * 1) 现场终端识别（detectLivePaneEngine）；
 * 2) 归属本窗格的待投信 targetEngine（优先 manual_clear）与 manual_clear 暂存 engine；
 * 3) 回退 roster 成员引擎。
 */
async function resolveManualSendEngineAsync(ctx, { role, term, rosterPane, paneRaw, member }) {
  const live = detectLivePaneEngine(paneRaw);
  if (live) return live;
  const termMatch = async (rawTerm) => {
    const t = String(rawTerm ?? '').trim();
    if (!t) return String(term) === String(rosterPane);
    if (t === String(term)) return true;
    return (await resolvePaneAddressAsync(ctx, t)) === String(term);
  };
  const letters = [];
  for (const l of listQueue(ctx.root, role)) {
    if (String(l.state ?? 'queued') !== 'queued') continue;
    if (!String(l.targetEngine ?? '').trim()) continue;
    if (await termMatch(l.targetTerm)) letters.push(l);
  }
  const manualLetter = letters.find((l) => l.holdReason === 'manual_clear');
  if (manualLetter) return String(manualLetter.targetEngine).trim();
  if (letters.length > 0) return String(letters[0].targetEngine).trim();
  for (const s of listStashes(ctx.root, role)) {
    if (s.meta?.state !== 'manual_clear') continue;
    if (!String(s.meta?.engine ?? '').trim()) continue;
    if (await termMatch(s.meta?.term)) return String(s.meta.engine).trim();
  }
  return String(member.engine ?? '');
}

/**
 * CLEAR_FAILED 手动投递（界面【投递信件】按钮，S6 调用）：复查输入框为空才投递；
 * 投递后照样贴回完整原稿（manual_clear 暂存）；不为空 → { ok:false, error:'not_empty' }。
 * paneId = 窗格终端地址。opts.role（可选，server 传入）：paneId 必须已是地址，直接作为窗格键，零解析 get；
 * 缺省保持旧精确 hcTerm 匹配，并兼容地址反查（窗格仍只用 address）。
 */
export async function manualSend(ctx, paneId, { role } = {}) {
  const root = ctx.root;
  if (!root) return { ok: false, error: 'no_root' };
  const id = String(paneId ?? '');
  if (!id || id.startsWith('-')) return { ok: false, error: 'no_route' };
  try {
  let roster;
  try { roster = parseRoster(root); } catch (e) { return { ok: false, error: String(e?.message ?? e) }; }
  let member = null;
  let term = id;
  let rosterPane = null;
  let paneRaw = null;
  if (role) {
    member = roster.members.find((m) => m.role === String(role)) ?? null;
    if (!member) return { ok: false, error: 'no_route' };
    if (isTerminalCircuitOpen(ctx, term)) {
      return { ok: false, error: 'not_empty', state: 'circuit_open' };
    }
    // 调用方已用 role + 真实窗格地址：不解析 roster 名；只按 address 取一次终端身份，
    // 判断该窗格是否 roster 默认窗格（legacy 无目标信只归默认窗格，I-130）。
    const raw = await rawGetAsync(ctx, term);
    paneRaw = raw;
    const paneInfo = raw && !raw.error ? parseHcTerminal(raw) : raw;
    const rosterKey = String(member.hcTerm ?? '');
    const isRosterPane = !!paneInfo && !paneInfo.error && (
      String(term) === rosterKey
      || (paneInfo.name && String(paneInfo.name) === rosterKey)
      || (paneInfo.address && String(paneInfo.address) === rosterKey)
    );
    rosterPane = isRosterPane ? term : null;
  } else {
    member = roster.members.find((m) => m.hcTerm === id) ?? null;
    if (member) {
      const raw = await rawGetAsync(ctx, member.hcTerm);
      const g = raw && !raw.error ? parseHcTerminal(raw) : raw;
      if (g && !g.error) { term = paneTerm(g, id); rosterPane = term; paneRaw = raw; }
    } else {
      for (const m of roster.members) {
        if (!m.hcTerm || m.hcTerm === '—') continue;
        const raw = await rawGetAsync(ctx, m.hcTerm);
        const g = raw && !raw.error ? parseHcTerminal(raw) : raw;
        if (!g || g.error) continue;
        const address = paneTerm(g, m.hcTerm);
        if (address === id) { member = m; term = address; rosterPane = address; paneRaw = raw; break; }
      }
    }
  }
  if (!member) return { ok: false, error: 'no_route' };
  if (isTerminalCircuitOpen(ctx, term)) {
    return { ok: false, error: 'not_empty', state: 'circuit_open' };
  }
  // I-130：本按钮只能处理“属于本窗格”的信/草稿——目标信按 targetTerm/Engine 绑定，legacy 只归 roster 默认窗格。
  if (rosterPane === null) {
    const g = await safeGetAsync(ctx, member.hcTerm);
    rosterPane = g && !g.error ? paneTerm(g, member.hcTerm) : String(member.hcTerm ?? '');
  }
  const engine = await resolveManualSendEngineAsync(ctx, { role: member.role, term, rosterPane, paneRaw, member });
  const paneMember = { ...member, hcTerm: term, engine };
  const scr = await readScreenPair(ctx, term, engine);
  if (scr.error || !['ready', 'placeholder'].includes(scr.rec.state)) {
    const st = scr.error === 'circuit_open' ? 'circuit_open' : scr.error ? 'read_failed' : scr.rec.state;
    return { ok: false, error: 'not_empty', state: st };
  }
  const letters = [];
  for (const l of listQueue(root, member.role)) {
    if (String(l.state ?? 'queued') !== 'queued') continue;
    if (await letterBelongsToPaneAsync(ctx, l, { pane: term, engine, rosterPane })) letters.push(l);
  }
  const spec = getMailSpec(engine);
  if (letters.length === 0) {
    // placeholder 态在手动入口必须与主路径一致：先落盘 confirmedDraft:false 再清场确认，绝不当空框直过。
    if (scr.rec.state === 'placeholder') {
      return await probeClearPlaceholderForManualSend(ctx, { role: member.role, term, engine, rosterPane, spec });
    }
    // 本窗格无自己的信：只清理本窗格的手动清空暂存（绝不把另一窗格的原稿贴到这里）。
    const cleared = await restoreManualClearStash(ctx, member.role, term, engine, rosterPane);
    return { ok: true, outcome: 'nothing_to_send', restored: cleared };
  }
  // 人工投递也是一次实际尝试：失败后普通 tick 应等 30s 而非立即重试。
  for (const l of letters) {
    try { transitionQueued(root, member.role, l.id, { lastNotifyAttemptAt: ctx.now() }); } catch { /* ignore */ }
  }
  const result = await deliverBatchPty(ctx, paneMember, letters, spec, {
    skipPreview: true,
    skipClear: scr.rec.state === 'ready',
  });
  if (result.outcome === 'notified') {
    const restored = await restoreManualClearStash(ctx, member.role, term, engine, rosterPane);
    return { ok: true, outcome: 'notified', notified: result.notified, restored };
  }
  return { ok: false, error: result.outcome, hold: result.hold ?? null };
  } finally {
    pruneExpiredBreakers(ctx);
  }
}

/**
 * C116-G3：manualSend 在「本窗格无待投信、但输入框为 placeholder 态」时的清场探测。
 * 与主路径一致：持锁 → actionCopy → 先落盘 confirmedDraft:false → clearInput：
 * - placeholder_dropped（真占位删不掉）：删除临时暂存后收尾 restoreManualClearStash；
 * - cleared（原内容可删，确认为真草稿）：升格 confirmedDraft:true 并还原，再收尾 restoreManualClearStash；
 * - manual_clear（清场失败）：升格 confirmedDraft:true、置 state=manual_clear、留 manual_clear 闸门；
 * - 其余异常（terminal_absent / blocked 等）：转 emergencyRestore（未确认占位转 card，零删除）。

/**
 * C116-G3：manualSend 在「本窗格无待投信、但输入框为 placeholder 态」时的清场探测。
 * 与主路径一致：持锁 → actionCopy → 先落盘 confirmedDraft:false → clearInput：
 * - placeholder_dropped（真占位删不掉）：删除临时暂存后收尾 restoreManualClearStash；
 * - cleared（原内容可删，确认为真草稿）：升格 confirmedDraft:true 并还原，再收尾 restoreManualClearStash；
 * - manual_clear（清场失败）：升格 confirmedDraft:true、置 state=manual_clear、留 manual_clear 闸门；
 * - 其余异常（terminal_absent / blocked 等）：转 emergencyRestore（未确认占位转 card，零删除）。
 */
async function probeClearPlaceholderForManualSend(ctx, { role, term, engine, rosterPane, spec }) {
  const root = ctx.root;
  const stashes = [];
  const session = createPaneLockSession(ctx, {
    role, term, reason: 'mail:manual', message: '手动投递核对', systemOnly: false,
  });
  const { observe, renew, unlock: doUnlock } = session;

  try {
    const claim = await session.claim();
    if (!claim.ok) return { ok: false, error: 'lock_busy', hold: 'lock_busy' };
    await observe();
    const lockStartMs = await session.lockPty();

    await observe();
    const snap = await readScreenPair(ctx, term, engine);
    if (snap.error || !['ready', 'draft', 'placeholder'].includes(snap.rec.state)) {
      throw courierAbort(snap.error === 'circuit_open' || isTerminalCircuitOpen(ctx, term) ? 'circuit_open' : 'no_input_box');
    }
    if (snap.rec.state === 'draft') {
      await doUnlock();
      return { ok: false, error: 'not_empty', state: 'draft' };
    }
    if (snap.rec.state === 'ready') {
      await doUnlock();
      const restored = await restoreManualClearStash(ctx, role, term, engine, rosterPane);
      return { ok: true, outcome: 'nothing_to_send', restored };
    }
    if (matchesFoldMarkers(spec.foldMarkers, snap.rec.draftText)) throw courierAbort('draft_unrecoverable');
    const copyDeps = makeInputDeps(ctx);
    const copied = await actionCopy({ term: String(term), engine: String(engine), deps: copyDeps });
    if (!copied.ok || stableText(copied.text) !== stableText(snap.rec.draftText)) {
      throw courierAbort(copied.reason === 'circuit_open' || copyDeps.hitCircuitOpen() || isTerminalCircuitOpen(ctx, copyDeps.resolvedTerm() || term) ? 'circuit_open' : 'no_input_box');
    }
    const stashId = stashDraft(ctx, role, term, copied.text, null, engine, { confirmedDraft: false });
    if (!stashId) throw courierAbort('stash_failed');
    const entry = {
      stashId,
      text: copied.text,
      typed: snap.rec.typed === true,
      mode: snap.rec.mode,
      confirmedDraft: false,
    };
    stashes.push(entry);
    appendMailLog(root, role, 'stash', { from: '', to: role, id: '', reason: stashId });

    let clearOutcome;
    try {
      clearOutcome = await clearInput(ctx, term, engine, { observe, renew });
    } catch (err) {
      if (err?.courierAbort && err.reason === 'manual_clear') {
        entry.confirmedDraft = true;
        updateStashMeta(root, role, stashId, { confirmedDraft: true });
      }
      throw err;
    }
    if (clearOutcome === 'placeholder_dropped') {
      deleteStashFiles(root, role, stashId);
      appendMailLog(root, role, 'stash_deleted', { to: role, id: stashId, reason: 'placeholder' });
      stashes.pop();
      await doUnlock();
      const restored = await restoreManualClearStash(ctx, role, term, engine, rosterPane);
      return { ok: true, outcome: 'nothing_to_send', restored };
    }
    entry.confirmedDraft = true;
    updateStashMeta(root, role, stashId, { confirmedDraft: true });
    await restoreStashes(ctx, role, term, engine, spec, [entry], { lockStartMs, evidenceStartMs: lockStartMs });
    await doUnlock();
    const restored = await restoreManualClearStash(ctx, role, term, engine, rosterPane);
    return { ok: true, outcome: 'nothing_to_send', restored };
  } catch (e) {
    const reason = e?.courierAbort === true ? e.reason : 'internal_error';
    if (reason === 'lock_busy') {
      await doUnlock();
      return { ok: false, error: 'lock_busy', hold: 'lock_busy' };
    }
    if (reason === 'manual_clear') {
      for (const s of stashes) {
        updateStashMeta(root, role, s.stashId, { state: 'manual_clear' });
        appendMailLog(root, role, 'hold', { to: role, id: s.stashId, reason: 'manual_clear' });
      }
      await doUnlock({ keepManualClear: stashes.length > 0 });
      return { ok: false, error: 'manual_clear', hold: 'manual_clear' };
    }
    if (stashes.length > 0) await emergencyRestore(ctx, role, term, engine, stashes);
    await doUnlock();
    return { ok: false, error: 'held', hold: reason };
  } finally {
    await doUnlock();
  }
}
