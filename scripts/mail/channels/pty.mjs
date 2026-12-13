// 邮局通道：pty（读屏/键入类通道；支持 mail-notify 与 raw-command）。
// D3 暂存投递状态机（原 steps/dispatch.mjs 的 deliverBatchPty 原样迁入）：SNAPSHOT / STASH /
// CLEAR / PRESEND / SEND / RESTORE 与 088 S22 的邮局通知残留清框分支全部保持原逻辑。
import { matchesFoldMarkers } from '../../input-row.mjs';
import { actionClear, actionCopy, actionLocate, actionPaste, actionSubmit, isCourierNotifyResidue } from '../../input/lib.mjs';
import {
  appendMailLog, applyHold, listQueue, readMail,
} from '../../mail.mjs';
import { parsePtyLockFromLabels, pasteTextNoEnter } from '../../pty-lock.mjs';
import {
  BACKDOOR_STASH_MAX, DELIVER_LOCK_TTL_MS, PREVIEW_MS, STABILITY_MAX_WAIT_MS, STABLE_QUIET_MS,
  appendHoldLogOnce, courierAbort, markLettersNotified, nextNotificationId, queuedLetter, recordNotifyTrail,
  sanitizeReasonCode, trailFor, transitionQueued,
} from '../constants.mjs';
import { isTerminalCircuitOpen, rotatingStateSafe, runHcAsync, safeGetAsync } from '../steps/identity.mjs';
import {
  acquireDeliverLock, acquirePtyLockAsync, clearTtlLabelAsync, releaseDeliverLockAsync, releasePtyLockAsync, renewLocks,
  setMailPhaseLabelsAsync,
} from '../steps/lock.mjs';
import { clearInput, makeInputDeps, readScreenPair, stableText, waitWithRenew } from '../steps/screen.mjs';
import {
  deleteStashFiles, emergencyRestore, restoreStashes, stashDraft, updateStashMeta,
} from '../steps/stash.mjs';
import { composeNotifyText } from '../steps/confirm.mjs';

export const meta = {
  name: 'pty',
  needs: ['screen', 'stash', 'slashProbe'],
  params: {
    enabled: { type: 'boolean', default: true },
    ackTimeoutMs: { type: 'number', min: 200, max: 30000, default: 15000 },
    visibleTimeoutMs: { type: 'number', min: 500, max: 60000, default: 10000 },
  },
};

const RAW_COMMAND_KINDS = new Set(['raw-command']);

function normalizeParams(params = {}) {
  const out = {};
  for (const [key, spec] of Object.entries(meta.params)) out[key] = spec.default;
  if (params !== null && typeof params === 'object' && !Array.isArray(params)) {
    for (const [key, value] of Object.entries(params)) {
      if (Object.prototype.hasOwnProperty.call(meta.params, key)) out[key] = value;
    }
  }
  return out;
}

function pasteNoEnter(ctx, term, text) {
  if (typeof ctx?.pasteNoEnter === 'function') return ctx.pasteNoEnter(term, text);
  return pasteTextNoEnter(term, text);
}

/** C109/S6：粘贴前按当前未读数生成通知；全部被 read 读光时返回 null。 */
function currentNotifyText(root, role, notificationId) {
  const unread = listQueue(root, role).length;
  return unread > 0 ? composeNotifyText(unread, notificationId, { root }) : null;
}

function memberTerm(member) {
  return String(member?.hcTerm ?? member?.term ?? member?.terminal ?? '');
}

function memberEngine(member) {
  return String(member?.engine ?? '');
}

/**
 * probe：读屏 + 输入框检查（terminal 在场且输入框可识别才放行）。
 * 返回 { ok: true, state } 或 { ok: false, reason }。
 */
export async function probe(ctx, member, params = {}) {
  const p = normalizeParams(params);
  if (!p.enabled) return { ok: false, reason: 'disabled' };
  if (typeof ctx?.channelProbe === 'function') {
    const injected = await ctx.channelProbe(ctx, member, p, meta.name);
    if (injected) return injected;
  }
  const term = memberTerm(member);
  const engine = memberEngine(member);
  const scr = await readScreenPair(ctx, term, engine);
  if (scr?.error) return { ok: false, reason: sanitizeReasonCode(scr.error) };
  const state = String(scr?.rec?.state ?? 'unknown');
  if (!['ready', 'draft', 'placeholder'].includes(state)) return { ok: false, reason: 'no_input_box', state };
  return { ok: true, state };
}

/**
 * deliver：只负责「贴一行文本」（可选提交），不取暂存、不锁屏（锁屏与暂存由统一投递循环负责）。
 * - kind='mail-notify'：粘贴 payload.text 后提交（旧通道语义：单行通知 + Enter）。
 * - kind='raw-command'：原样不回车粘贴（payload.submit === true 或 mode='type' 时才补 Enter），不加任何前缀。
 * 返回 { outcome: 'queued' | 'rejected' | 'unknown', receipt?, reason? }。
 */
export async function deliver(ctx, member, payload, params = {}) {
  const p = normalizeParams(params);
  if (!p.enabled) return { outcome: 'rejected', reason: 'disabled' };
  const kind = payload?.kind ?? 'mail-notify';
  if (kind !== 'mail-notify' && !RAW_COMMAND_KINDS.has(kind)) {
    return { outcome: 'rejected', reason: `unsupported_payload_kind:${kind}` };
  }
  const text = typeof payload?.text === 'string' ? payload.text : '';
  if (text.length === 0) return { outcome: 'rejected', reason: 'empty_text' };

  const term = memberTerm(member);
  const engine = memberEngine(member);
  const raw = RAW_COMMAND_KINDS.has(kind);
  const submit = raw ? payload?.submit === true || payload?.mode === 'type' : true;
  if (raw) {
    // R1-2：raw-command（如 /new、/thinking）常触发 TUI 斜杠菜单，不走 mail-notify 的输入框状态机与
    // queuedEvidence 判据：原样不回车粘贴 →（若 submit）按 Enter；斜杠命令若首击只选中菜单项则补一击 Enter。
    let pasted;
    try {
      pasted = await Promise.resolve(pasteNoEnter(ctx, term, text));
    } catch (err) {
      return { outcome: 'rejected', reason: sanitizeReasonCode(err?.reason ?? err?.message ?? 'paste_failed') };
    }
    if (pasted && typeof pasted === 'object' && pasted.ok === false) {
      return { outcome: 'rejected', reason: sanitizeReasonCode(pasted.reason ?? 'paste_failed') };
    }
    if (!submit) return { outcome: 'queued', receipt: { phase: 'pasted', rawCommand: true } };
    const waitMs = (ms) => (typeof ctx?.sleep === 'function' ? ctx.sleep(ms) : new Promise((r) => setTimeout(r, ms)));
    await waitMs(150);
    const keyTimeoutMs = Math.max(p.ackTimeoutMs, 10_000);
    const enter1 = await runHcAsync(ctx, ['keys', term, 'enter'], keyTimeoutMs);
    if (!enter1 || enter1.status !== 0) {
      if (isTerminalCircuitOpen(ctx, term)) return { outcome: 'rejected', reason: 'circuit_open' };
      return { outcome: 'unknown', reason: 'submit_uncertain' };
    }
    const trimmed = text.trim();
    if (trimmed.startsWith('/')) {
      await waitMs(250);
      try {
        const rd = await runHcAsync(ctx, ['read', term], Math.min(p.ackTimeoutMs, 3000));
        const rawOut = String(rd?.out ?? '');
        let screenText = rawOut;
        if (rawOut.trimStart().startsWith('{')) {
          try { const j = JSON.parse(rawOut); if (typeof j?.text === 'string') screenText = j.text; } catch { /* ignore */ }
        }
        const escaped = trimmed.replace(/[.*+?^${}()|[\]\\]/g, '\\$&');
        if (new RegExp(`[❯>›]\\s*${escaped}\\s*$`, 'm').test(screenText)) {
          await runHcAsync(ctx, ['keys', term, 'enter'], keyTimeoutMs);
        }
      } catch { /* 补击探测失败不阻断已送出的命令 */ }
    }
    return { outcome: 'queued', receipt: { rawCommand: true, submitted: true } };
  }
  const deps = makeInputDeps(ctx, {
    paste: (t, s) => ctx.pasteMail(t, s),
  });

  const pasted = await (async () => {
    // 安全加固（R1-1）：mail-notify 落框前先做一次纯读定位。框内已有真草稿（draft）时
    // 绝不粘贴/清框（暂存与恢复归统一投递循环/旧 PTY 状态机，本通道 fail closed 淘汰本道）；
    // 未知/ambiguous 状态仍交给 actionPaste 的 fail-closed 预检。
    const guard = await actionLocate({ term, engine, deps });
    if (guard?.ok === true && guard.state === 'draft') {
      return { ok: false, reason: 'no_input_box', phase: 'precheck', state: 'draft', protectedDraft: true };
    }
    return actionPaste({ term, engine, text, deps });
  })();
  if (!pasted.ok) {
    if (pasted.reason === 'circuit_open' || deps.hitCircuitOpen() || isTerminalCircuitOpen(ctx, deps.resolvedTerm() || term)) {
      return { outcome: 'rejected', reason: 'circuit_open' };
    }
    // 粘贴原语根本没调用：框内只可能是人类内容，零清场键。
    if (pasted.phase !== 'pasted') return { outcome: 'rejected', reason: sanitizeReasonCode(pasted.reason ?? 'paste_failed') };
    // 半截入框：先清；清不掉按 unknown 交下一道/下一轮，绝不当成没发生。
    const scrub = await actionClear({ term, engine, deps, allowInternalBlank: true });
    if (!scrub.ok) return { outcome: 'unknown', reason: sanitizeReasonCode(`paste_scrub_${scrub.reason ?? 'failed'}`) };
    return { outcome: 'rejected', reason: sanitizeReasonCode(pasted.reason ?? 'paste_failed') };
  }

  const submitted = await actionSubmit({ term, engine, deps, expectText: text, pasteAnchor: pasted.anchor ?? null });
  if (submitted.ok === true) return { outcome: 'queued', receipt: { queued: submitted.queued === true } };
  if (submitted.uncertain) return { outcome: 'unknown', reason: 'submit_uncertain' };
  if (submitted.reason === 'circuit_open' || deps.hitCircuitOpen() || isTerminalCircuitOpen(ctx, deps.resolvedTerm() || term)) {
    return { outcome: 'rejected', reason: 'circuit_open' };
  }
  const scrub = await actionClear({ term, engine, deps, allowInternalBlank: true });
  if (!scrub.ok) return { outcome: 'unknown', reason: sanitizeReasonCode(`submit_scrub_${scrub.reason ?? 'failed'}`) };
  return { outcome: 'rejected', reason: sanitizeReasonCode(`submit_${submitted.reason ?? 'failed'}`) };
}

/** inject：PTY 通道不改启动参数（保持既有启动方式）。 */
export function inject(engine, launchPath, params = {}) {
  void engine; void launchPath; void params;
  return { argv: [], env: {}, files: [] };
}

// ---------- D3 PTY 暂存投递状态机（原 steps/dispatch.mjs 原样迁入） ----------

/** 批量给信件补 stashId（D1 字段；单封失败不阻断）。 */
function patchLettersStashId(root, role, letters, stashId) {
  for (const l of letters) {
    try { transitionQueued(root, role, l.id, { stashId }); } catch { /* 忽略 */ }
  }
}

/** 投递锁/PTY锁/gate 阶段生命周期控制器（deliverBatchPty 与 manualSend 占位探清共用）。 */
export function createPaneLockSession(ctx, { role, term, reason, message, systemOnly = false }) {
  const root = ctx.root;
  let deliverLock = null;
  let mailPhase = null;
  let unlocked = false;
  let ptyLockHeld = false;
  let lockStartMs = 0;

  const renew = () => renewLocks(
    ctx, role, deliverLock,
    mailPhase === 'locked' ? term : null,
    mailPhase === 'locked' ? { reason, message, ttlMs: DELIVER_LOCK_TTL_MS } : null,
  );
  const observe = async ({ checkForeignPtyLock = !ptyLockHeld } = {}) => {
    const g = await safeGetAsync(ctx, term);
    if (g?.error === 'circuit_open' || isTerminalCircuitOpen(ctx, term)) throw courierAbort('circuit_open');
    if (!g || g.error || g.state !== 'live') throw courierAbort('terminal_absent');
    if (String(g.status?.state ?? '') === 'blocked') throw courierAbort('blocked');
    if (!systemOnly) {
      const rotating = rotatingStateSafe(root, role, g.labels ?? {});
      if (rotating) throw courierAbort('rotating');
    }
    if (checkForeignPtyLock && parsePtyLockFromLabels(g.labels ?? {}, ctx.now())) throw courierAbort('lock_busy');
    return g;
  };
  const claim = async () => {
    const c = await acquireDeliverLock(ctx, role);
    if (!c.ok) return c;
    deliverLock = { lastRenew: c.at, token: c.token };
    return c;
  };
  const setPreviewPhase = async (until) => {
    mailPhase = 'preview';
    ctx.gate.setPhase(term, 'preview', { until });
    await setMailPhaseLabelsAsync(ctx, term, 'preview', until);
  };
  const lockPty = async () => {
    const lockLabels = await acquirePtyLockAsync(ctx, term, { reason, message, ttlMs: DELIVER_LOCK_TTL_MS });
    if (!lockLabels.ok) throw courierAbort(isTerminalCircuitOpen(ctx, term) ? 'circuit_open' : 'lock_failed');
    ptyLockHeld = true;
    lockStartMs = ctx.now();
    const until = ctx.now() + DELIVER_LOCK_TTL_MS;
    mailPhase = 'locked';
    ctx.gate.setPhase(term, 'locked', { until });
    await setMailPhaseLabelsAsync(ctx, term, 'locked', until);
    return lockStartMs;
  };
  const unlock = async ({ keepManualClear = false } = {}) => {
    if (unlocked) return;
    unlocked = true;
    if (!deliverLock) return; // 从未取到投递锁（lock_busy 等）：不碰任何标签与门，防误清他锁
    const skipRemoteHc = isTerminalCircuitOpen(ctx, term);
    try {
      if (keepManualClear) {
        mailPhase = 'manual_clear';
        ctx.gate.setPhase(term, 'manual_clear', { until: ctx.now() });
        if (!skipRemoteHc) await setMailPhaseLabelsAsync(ctx, term, 'manual_clear', ctx.now());
      } else if (mailPhase) {
        // 只清本批自己写过的 preview/locked 阶段；从未进入 preview 时绝不触碰 foreign gate。
        ctx.gate.setPhase(term, '', {});
        if (!skipRemoteHc) await setMailPhaseLabelsAsync(ctx, term, '', 0);
      }
    } catch { /* gate 缺失/异常不阻断解锁 */ }
    if (ptyLockHeld && !skipRemoteHc) {
      try { await clearTtlLabelAsync(ctx, term); } catch { /* ignore */ }
      try { await releasePtyLockAsync(ctx, term); } catch { /* ignore */ }
    }
    try { await releaseDeliverLockAsync(ctx, role, deliverLock?.token); } catch { /* ignore */ }
  };

  return {
    claim, observe, renew, setPreviewPhase, lockPty, unlock,
    get lockStartMs() { return lockStartMs; },
  };
}

/**
 * D3 PTY 暂存投递状态机（一批信件，同一收件人）。
 * opts.skipPreview=true：跳过 PREVIEW 10s + STABLE（manualSend 专用）。
 * opts.skipClear=true（隐含 skipPreview=true）：跳过 SNAPSHOT/STASH/CLEAR/PRESEND（ready 空框直投），直接 LOCK → SEND → RESTORE。
 * 任何路径（含异常）保证解锁与释放投递锁；未投出信件一律回 queued（attempts+1 + holdReason）。
 */
export async function deliverBatchPty(ctx, member, letters, spec, opts = {}) {
  const root = ctx.root;
  const role = member.role;
  const term = member.hcTerm;
  const engine = String(member.engine ?? '');
  const firstId = letters[0]?.id ?? '';
  const skipClear = opts.skipClear === true;
  const skipPreview = opts.skipPreview === true || skipClear;
  const previewDone = opts.previewDone === true;
  const stashes = []; // { stashId, text, typed, mode }
  let cleared = false;
  let sentOk = false;
  let sentQueued = false;
  let previewStartedMs = Number(opts.previewStartedMs) > 0 ? Number(opts.previewStartedMs) : 0;
  const result = { role, adapter: 'pty', outcome: 'error', notified: [] };
  // S6：批次入口再核一次并发终态——选批后可能被 read/retry/升级/看门狗替换改写；
  // 只准投仍在 queue 的普通未读信，escalated/claimed/sending 一律不得被这批抢走。
  // 系统通知自身清场失败的停等态也只能等同类替换或人工，不得被自动/批次重贴。
  // 唯一例外：claude-socket 失败同轮退回 PTY（opts.previewDone）时，信件已由 socket 段置为
  // sending/send_attempting；这是同一投递尝试的接管，不是新的重投。
  const allowSocketHandoff = opts.previewDone === true;
  letters = (Array.isArray(letters) ? letters : []).filter((l) => {
    const cur = readMail(root, role, l.id);
    if (!cur) return false;
    // S6：系统通知自身清场失败的两种停等态都不得被批次重贴（只等 30m 升级 / mail-admin retry）。
    if (cur.holdReason === 'system_notify_manual' || cur.holdReason === 'system_notify_failed') return false;
    if (String(cur.state ?? '') === 'queued') return true;
    return allowSocketHandoff
      && String(cur.state ?? '') === 'sending'
      && cur.holdReason === 'send_attempting'
      && String(cur.via ?? '') === 'claude-socket';
  });
  if (letters.length === 0) {
    return { ...result, outcome: 'held', hold: 'no_letters' };
  }
  const systemOnly = letters.every((l) => l.system === true);
  // C109：本批只贴一行通知；N 为信箱当前全部未读数（调用方可在批前算好显式传入）。
  const notification = opts.notification && opts.notification.id
    ? { count: Number(opts.notification.count) || 0, id: String(opts.notification.id) }
    : { count: 0, id: nextNotificationId(ctx.now()) };
  // N 在真正提交前重算一次：preview/暂存期间新到的未读也必须计入同一条通知。
  // C111：命令带当前 mail.mjs 绝对路径与项目根，agent 复制即执行（不依赖 cwd / S 模式根 scripts）。
  const buildNotifyText = () => currentNotifyText(root, role, notification.id);

  const session = createPaneLockSession(ctx, {
    role, term, reason: `mail:${firstId}`, message: '信件投递中', systemOnly,
  });
  const { observe, renew, unlock: doUnlock } = session;

  try {
    // CLAIM：投递锁（manualSend 路径同样持锁，防并发 tick）
    const claim = await session.claim();
    if (!claim.ok) return { ...result, outcome: 'lock_busy', error: claim.error };
    for (const l of letters) {
      try {
        if (transitionQueued(root, role, l.id, { state: 'claimed' })) {
          appendMailLog(root, role, 'claimed', { from: l.from ?? '', to: role, id: l.id });
        }
      } catch { /* 单封失败不阻断整批 */ }
    }

    // PREVIEW（S2 统一预告）：每批 PTY 无条件 10s；manualSend（skipPreview=true）不走预告。
    // previewDone=true（socket 已预告失败回退）只跳过第二个 10s，仍走下方锁前稳定。
    if (!skipPreview) {
      if (!previewDone) {
        await observe(); // 任何 preview 前：终端存活 + foreign PTY 锁检查
        const until = ctx.now() + PREVIEW_MS;
        previewStartedMs = ctx.now();
        await session.setPreviewPhase(until);
        await waitWithRenew(ctx, PREVIEW_MS, renew, 5_000);
        await renew();
      } else if (!previewStartedMs) {
        previewStartedMs = ctx.now();
      }

      // STABLE（S2 草稿稳定）：每轮 observe 复查 foreign 锁；两次免锁读屏相隔 800ms，
      // state+draft 规范化相同才稳定；sawTypedInput 第一轮窗口覆盖 preview，之后每轮 ≤800ms。
      let lastCheckAt = previewStartedMs;
      const stabilityDeadline = ctx.now() + STABILITY_MAX_WAIT_MS;
      for (;;) {
        await observe();
        const first = await readScreenPair(ctx, term, engine);
        if (first.error === 'circuit_open' || isTerminalCircuitOpen(ctx, term)) throw courierAbort('circuit_open');
        if (first.error || !['ready', 'draft', 'placeholder'].includes(first.rec.state)) throw courierAbort('no_input_box');
        if (['draft', 'placeholder'].includes(first.rec.state) && matchesFoldMarkers(spec.foldMarkers, first.rec.draftText)) throw courierAbort('draft_unrecoverable');
        const firstTyped = typeof ctx.gate.sawTypedInput === 'function'
          && Boolean(ctx.gate.sawTypedInput(term, Math.max(1, ctx.now() - lastCheckAt)));
        if (firstTyped) {
          if (ctx.now() >= stabilityDeadline) throw courierAbort('draft_changing');
          await ctx.sleep(STABLE_QUIET_MS);
          await renew();
          lastCheckAt = ctx.now() - STABLE_QUIET_MS;
          continue;
        }
        await ctx.sleep(STABLE_QUIET_MS);
        await renew();
        const second = await readScreenPair(ctx, term, engine);
        if (second.error === 'circuit_open' || isTerminalCircuitOpen(ctx, term)) throw courierAbort('circuit_open');
        if (second.error || !['ready', 'draft', 'placeholder'].includes(second.rec.state)) throw courierAbort('no_input_box');
        if (['draft', 'placeholder'].includes(second.rec.state) && matchesFoldMarkers(spec.foldMarkers, second.rec.draftText)) throw courierAbort('draft_unrecoverable');
        const secondTyped = typeof ctx.gate.sawTypedInput === 'function'
          && Boolean(ctx.gate.sawTypedInput(term, STABLE_QUIET_MS));
        const stable = !secondTyped
          && first.rec.state === second.rec.state
          && stableText(first.rec.draftText) === stableText(second.rec.draftText);
        if (stable) break;
        if (ctx.now() >= stabilityDeadline) throw courierAbort('draft_changing');
        lastCheckAt = ctx.now(); // 下一轮窗口重新从当前时刻起算，绝不复用 previewStartedMs
      }
      await observe(); // LOCK 前再次复查
    }

    // LOCK：代理 gate=locked + pty_lock 标签（mail:<id> + ttl=120000）+ mail_phase=locked
    const lockStartMs = await session.lockPty();

    if (!skipClear) {
      // SNAPSHOT（D4 + F1）：gone/unknown/covered → ABORT(no_input_box)；ready → 无草稿跳 PRESEND；
      // placeholder 候选先照常暂存再清：删不掉才按真占位丢弃，删得掉则升格 confirmedDraft=true 按普通草稿贴回。
      let droppedPlaceholderText = null;
      const clearCandidate = async (candidateText, entry, updateLettersOnDrop) => {
        const isPlaceholderCandidate = entry.confirmedDraft !== true;
        let clearOutcome;
        try {
          clearOutcome = await clearInput(ctx, term, engine, { observe, renew });
        } catch (err) {
          if (err?.courierAbort && err.reason === 'manual_clear' && isPlaceholderCandidate) {
            entry.confirmedDraft = true;
            updateStashMeta(root, role, entry.stashId, { confirmedDraft: true });
          }
          throw err;
        }
        if (clearOutcome === 'placeholder_dropped') {
          deleteStashFiles(root, role, entry.stashId);
          appendMailLog(root, role, 'stash_deleted', { to: role, id: entry.stashId, reason: 'placeholder' });
          stashes.pop();
          if (updateLettersOnDrop) patchLettersStashId(root, role, letters, stashes[0]?.stashId ?? null);
          droppedPlaceholderText = candidateText;
          return 'placeholder_dropped';
        }
        if (isPlaceholderCandidate) {
          entry.confirmedDraft = true;
          updateStashMeta(root, role, entry.stashId, { confirmedDraft: true });
        }
        cleared = true;
        return 'cleared';
      };
      await observe();
      const snap = await readScreenPair(ctx, term, engine);
      if (snap.error === 'circuit_open' || isTerminalCircuitOpen(ctx, term)) throw courierAbort('circuit_open');
      if (snap.error || !['ready', 'draft', 'placeholder'].includes(snap.rec.state)) throw courierAbort('no_input_box');
      if (snap.rec.state === 'draft' || snap.rec.state === 'placeholder') {
        const isPlaceholderCandidate = snap.rec.state === 'placeholder';
        if (matchesFoldMarkers(spec.foldMarkers, snap.rec.draftText)) throw courierAbort('draft_unrecoverable');
        // SNAPSHOT 复制：用 scripts/input 的 actionCopy 再取一次原文（同一 locate，不允许两读不一致）。
        const copyDeps = makeInputDeps(ctx);
        const copied = await actionCopy({ term: String(term), engine: String(engine), deps: copyDeps });
        if (!copied.ok || stableText(copied.text) !== stableText(snap.rec.draftText)) {
          throw courierAbort(copied.reason === 'circuit_open' || copyDeps.hitCircuitOpen() || isTerminalCircuitOpen(ctx, copyDeps.resolvedTerm() || term) ? 'circuit_open' : 'no_input_box');
        }
        // 088 S22（I-196 / C162 做法③）：框内若是投递员自己贴过的邮局通知（窄窗折行 / 横向截断残留），
        // 直接清框重贴——不进 .stash、不贴回；否则残留会被当 human 草稿暂存与恢复，形成卡信循环。
        if (isCourierNotifyResidue(copied.text)) {
          appendMailLog(root, role, 'residue_cleared', { from: letters[0]?.from ?? '', to: role, id: firstId, reason: 'courier_notify_residue' });
          await clearInput(ctx, term, engine, { observe, renew });
          cleared = true;
        } else {
        // STASH：先写盘（0600）后清空；写盘失败 → ABORT(stash_failed) 绝不清空
        const stashId = stashDraft(ctx, role, term, copied.text, firstId, engine, { confirmedDraft: !isPlaceholderCandidate });
        if (!stashId) throw courierAbort('stash_failed');
        const entry = {
          stashId,
          text: copied.text,
          typed: snap.rec.typed === true,
          mode: snap.rec.mode,
          confirmedDraft: !isPlaceholderCandidate,
        };
        stashes.push(entry);
        patchLettersStashId(root, role, letters, stashId);
        appendMailLog(root, role, 'stash', { from: letters[0]?.from ?? '', to: role, id: firstId, reason: stashId });
        // CLEAR
        await clearCandidate(copied.text, entry, true);
        }
      }
      // PRESEND：必须 ready 或已验证删不掉的同文占位；新草稿/未验证占位 → 另存新暂存回 CLEAR，至多 2 次，超过 → ABORT
      let backdoors = 0;
      for (;;) {
        await observe();
        const pre = await readScreenPair(ctx, term, engine);
        if (pre.error === 'circuit_open' || isTerminalCircuitOpen(ctx, term)) throw courierAbort('circuit_open');
        if (pre.error || !['ready', 'draft', 'placeholder'].includes(pre.rec.state)) throw courierAbort('no_input_box');
        if (pre.rec.state === 'ready') break;
        if (pre.rec.state === 'placeholder' && droppedPlaceholderText !== null && stableText(pre.rec.draftText) === stableText(droppedPlaceholderText)) break;
        if (matchesFoldMarkers(spec.foldMarkers, pre.rec.draftText)) throw courierAbort('draft_unrecoverable');
        const isPlaceholderCandidate = pre.rec.state === 'placeholder';
        if (!isPlaceholderCandidate && backdoors >= BACKDOOR_STASH_MAX) throw courierAbort('backdoor_overflow');
        // 088 S22（I-196 / C162 做法③）：PRESEND 复查到的仍是邮局通知残留（清空后又被贴回或截断残留）
        // → 清框重贴，不落暂存、不贴回；轮数仍受 BACKDOOR_STASH_MAX 约束，绝不无限循环。
        if (isCourierNotifyResidue(pre.rec.draftText)) {
          appendMailLog(root, role, 'residue_cleared', { from: letters[0]?.from ?? '', to: role, id: firstId, reason: 'courier_notify_residue' });
          const residueOutcome = await clearInput(ctx, term, engine, { observe, renew });
          backdoors += 1;
          if (residueOutcome === 'placeholder_dropped') break;
          continue;
        }
        const sid = stashDraft(ctx, role, term, pre.rec.draftText, firstId, engine, { confirmedDraft: !isPlaceholderCandidate });
        if (!sid) throw courierAbort('stash_failed');
        const entry = {
          stashId: sid,
          text: pre.rec.draftText,
          typed: pre.rec.typed === true,
          mode: pre.rec.mode,
          confirmedDraft: !isPlaceholderCandidate,
        };
        stashes.push(entry);
        appendMailLog(root, role, 'stash', { from: letters[0]?.from ?? '', to: role, id: firstId, reason: sid });
        const clearOutcome = await clearCandidate(pre.rec.draftText, entry, false);
        if (clearOutcome === 'placeholder_dropped') break;
        backdoors += 1;
        if (backdoors > BACKDOOR_STASH_MAX) throw courierAbort('backdoor_overflow');
      }
    }

    // SEND（C109 通知 + 自取）：只贴一行通知（单行全等核对），提交成功只记 notifiedAt。
    // 不再把信件 signed 正文贴进输入框；拒投 → ABORT 立即 RESTORE。
    await renew();
    for (const l of letters) {
      try {
        // 崩溃窗：sending 与 send_attempting 同一次原子写盘——若在 Enter 前后进程死亡，
        // 恢复时才知道「可能已提交」，绝不当成可安全重投的旧 sending。
        if (transitionQueued(root, role, l.id, {
          state: 'sending', via: 'pty', holdReason: 'send_attempting', notificationId: notification.id,
          stashId: stashes[0]?.stashId ?? l.stashId ?? null,
        })) appendMailLog(root, role, 'sending', { from: l.from ?? '', to: role, id: l.id });
      } catch { /* 单封失败不阻断 */ }
    }
    await observe();
    const notifyText = buildNotifyText();
    if (!notifyText) {
      // 选批后全部被 read 读走：绝不贴「0 封」、不写 notified；stash 仍按安全规则还回人稿。
      if (stashes.length > 0) await restoreStashes(ctx, role, term, engine, spec, stashes, { lockStartMs, evidenceStartMs: previewStartedMs || lockStartMs });
      await doUnlock();
      return { ...result, outcome: 'read', hold: 'already_read', notified: [] };
    }
    const deps = makeInputDeps(ctx, { paste: (t, s) => ctx.pasteMail(t, s) });
    const pasted = await actionPaste({ term: String(term), engine: String(engine), text: notifyText, deps });
    if (!pasted.ok) {
      if (pasted.reason === 'circuit_open' || deps.hitCircuitOpen() || isTerminalCircuitOpen(ctx, deps.resolvedTerm() || term)) throw courierAbort('circuit_open');
      if (queuedLetter(root, role, firstId)) appendHoldLogOnce(root, role, firstId, `send_paste_${pasted.reason ?? 'failed'}`, { from: letters[0]?.from ?? '' });
      // precheck 失败 = 粘贴原语根本没调用：框里只可能是人类内容，零清场键，绝不盲清。
      if (pasted.phase !== 'pasted') throw courierAbort('send_refused');
      // 粘贴可能已半截入框：先按配置清掉半截通知；清不掉 → manual_clear。
      const scrub = await actionClear({ term: String(term), engine: String(engine), deps, allowInternalBlank: true });
      if (!scrub.ok) {
        if (scrub.reason === 'circuit_open' || deps.hitCircuitOpen() || isTerminalCircuitOpen(ctx, deps.resolvedTerm() || term)) throw courierAbort('circuit_open');
        if (queuedLetter(root, role, firstId)) appendHoldLogOnce(root, role, firstId, `send_paste_scrub_${scrub.reason ?? 'failed'}`, { from: letters[0]?.from ?? '' });
        // 系统通知被 hold 不得进 manual_clear（C107/C108）：留 queued/hold 现场等下一窗口/替换。
        throw courierAbort(systemOnly ? 'system_notify_failed' : 'manual_clear');
      }
      throw courierAbort('send_refused');
    }
    const submitted = await actionSubmit({ term: String(term), engine: String(engine), deps, expectText: notifyText, pasteAnchor: pasted.anchor ?? null });
    sentOk = submitted.ok === true;
    sentQueued = sentOk && submitted.queued === true;
    if (!sentOk) {
      // 提交失败：先清掉已粘贴但未投出的通知；清不掉 → manual_clear。
      if (queuedLetter(root, role, firstId)) appendHoldLogOnce(root, role, firstId, `send_submit_${submitted.reason ?? 'failed'}${submitted.detail ? `_${String(submitted.detail).slice(0, 40)}` : ''}`, { from: letters[0]?.from ?? '' });
      if (submitted.uncertain) throw courierAbort('send_uncertain');
      if (submitted.reason === 'circuit_open' || deps.hitCircuitOpen() || isTerminalCircuitOpen(ctx, deps.resolvedTerm() || term)) throw courierAbort('circuit_open');
      // 确定未提交的失败才清场；uncertain 绝不能清掉/回队后重投。
      const scrub = await actionClear({ term: String(term), engine: String(engine), deps, allowInternalBlank: true });
      if (!scrub.ok) {
        if (scrub.reason === 'circuit_open' || deps.hitCircuitOpen() || isTerminalCircuitOpen(ctx, deps.resolvedTerm() || term)) throw courierAbort('circuit_open');
        throw courierAbort(systemOnly ? 'system_notify_failed' : 'manual_clear');
      }
      throw courierAbort('send_refused');
    }

    // RESTORE（人类草稿）：按 C100/C101 用 actionPaste 已知全文/anchor 核对；折叠只认实测规则。
    // C154 二.2：收件人处于正常重生态（严格 'rotating'，不含 'rotating_blocked'）且本批含 rotate 信时，
    // 暂缓贴回——逐份置 pending_restore + deferredBy=rotate 并记 restore_deferred，待重生结束后恢复链处理。
    // 仅作用于本 RESTORE 点：「全部已被读走」分支、emergencyRestore、manualSend 均不变。
    let deferRestore = false;
    if (stashes.length > 0 && letters.some((l) => l.from === 'rotate')) {
      let labels = {};
      try {
        const g = await safeGetAsync(ctx, term);
        labels = (g && !g.error) ? (g.labels ?? {}) : {};
      } catch { labels = {}; }
      deferRestore = rotatingStateSafe(root, role, labels) === 'rotating';
    }
    if (deferRestore) {
      for (const s of stashes) {
        updateStashMeta(root, role, s.stashId, { state: 'pending_restore', deferredBy: 'rotate' });
        appendMailLog(root, role, 'restore_deferred', { from: 'rotate', to: role, id: s.stashId, reason: 'rotate' });
      }
    } else {
      await restoreStashes(ctx, role, term, engine, spec, stashes, { lockStartMs, evidenceStartMs: previewStartedMs || lockStartMs });
    }

    // UNLOCK → 通知已提交：信仍留 queue（未读），只记 notifiedAt；read 才移 delivered。
    await doUnlock();
    markLettersNotified(root, role, letters, { notificationId: notification.id, now: ctx.now(), via: 'pty', term, engine, queued: sentQueued });
    recordNotifyTrail(root, role, letters, 'pty');
    return { ...result, outcome: 'notified', via: 'pty', notified: letters.map((l) => l.id), notificationId: notification.id };
  } catch (e) {
    const isAbort = e?.courierAbort === true;
    const reason = isAbort ? e.reason : 'internal_error';
    if (sentOk) {
      // 通知已提交：RESTORE/UNLOCK 异常不影响「已通知」结果。
      markLettersNotified(root, role, letters, { notificationId: notification.id, now: ctx.now(), via: 'pty', term, engine, queued: sentQueued });
      recordNotifyTrail(root, role, letters, 'pty');
      await doUnlock();
      return { ...result, outcome: 'notified', via: 'pty', notified: letters.map((l) => l.id), notificationId: notification.id, note: reason };
    }
    if (reason === 'send_uncertain') {
      // Enter 可能已被接受：信保持 sending，列表不会再次选批；只有空框才恢复 human 草稿。
      if (stashes.length > 0) await emergencyRestore(ctx, role, term, engine, stashes);
      await doUnlock();
      const nowMs = ctx.now();
      for (const l of letters) {
        try {
          const cur = readMail(root, role, l.id) ?? l;
          const holdSince = Number(cur.holdSince) > 0 ? Number(cur.holdSince) : nowMs;
          if (transitionQueued(root, role, l.id, { state: 'sending', holdReason: 'send_uncertain', holdSince })) {
            appendMailLog(root, role, 'hold', { from: l.from ?? '', to: role, id: l.id, reason: 'send_uncertain' });
          }
        } catch { /* ignore */ }
      }
      return { ...result, outcome: 'send_uncertain', hold: 'send_uncertain', uncertain: true, notified: [] };
    }
    if (reason === 'lock_busy') {
      // foreign PTY 锁：只清本批 preview（若有），绝不 releasePtyLock/清 TTL；信件回队等锁释放。
      await doUnlock();
      for (const l of letters) {
        try { applyHold(root, role, l.id, { reason: 'lock_busy', now: ctx.now() }); } catch { /* ignore */ }
      }
      return { ...result, outcome: 'lock_busy', hold: 'lock_busy', error: 'pty_lock_busy', notified: [] };
    }
    if (reason === 'manual_clear') {
      // CLEAR_FAILED：解锁（拦截停、界面出【投递信件】按钮）；信件回 queued holdReason=manual_clear；暂存置 manual_clear
      for (const s of stashes) {
        updateStashMeta(root, role, s.stashId, { state: 'manual_clear' });
        appendMailLog(root, role, 'hold', { to: role, id: s.stashId, reason: 'manual_clear' });
      }
      // 只有确实存过人稿时才保留 manual_clear 闸门；系统通知自身清不掉不得制造 manual_clear。
      await doUnlock({ keepManualClear: stashes.length > 0 });
      for (const l of letters) {
        try {
          if (systemOnly) {
            // 系统通知本身不进 manual_clear：保持 queued/hold 现场并进入卡信计时链；
            // 常规选批显式排除该原因，不得反复重新暂存同一人稿。人类草稿的暂存仍按上方针为
            // manual_clear，等 human 处置。
            applyHold(root, role, l.id, { reason: 'system_notify_manual', now: ctx.now() });
          } else {
            if (transitionQueued(root, role, l.id, {
              state: 'queued', attempts: (Number(l.attempts) || 0) + 1, holdReason: 'manual_clear',
              // 080 S6：PTY 清空失败也是一次通道失败（终态合成 fallback.log 用）。
              fallbackTrail: trailFor(root, role, l, { channel: 'pty', ok: false, reason: 'manual_clear' }),
            })) appendMailLog(root, role, 'hold', { from: l.from ?? '', to: role, id: l.id, reason: 'manual_clear' });
          }
        } catch { /* ignore */ }
      }
      if (systemOnly) return { ...result, outcome: 'held', hold: 'system_notify_manual', notified: [] };
      return { ...result, outcome: 'manual_clear', hold: 'manual_clear', notified: [] };
    }
    // 其余 ABORT：已清空未投出 → 可见且空立即贴回，否则暂存 pending_restore；信件回 queued；解锁
    // 清除键已发出但清空未能确认（如中途 blocked）同样要走紧急贴回：由它逐读确认框是否为空，
    // 不可读/非空则把暂存置 pending_restore（绝不留在 stashed 尘封）。
    if (cleared || stashes.length > 0) await emergencyRestore(ctx, role, term, engine, stashes);
    await doUnlock();
    for (const l of letters) {
      try {
        applyHold(root, role, l.id, {
          reason, now: ctx.now(),
          patch: {
            attempts: (Number(l.attempts) || 0) + 1,
            // 080 S6：PTY 本轮失败原因暂存信件记录（中途回队不单独记行）。
            fallbackTrail: trailFor(root, role, l, { channel: 'pty', ok: false, reason }),
          },
        });
      } catch { /* ignore */ }
    }
    return { ...result, outcome: 'held', hold: reason, notified: [] };
  } finally {
    await doUnlock(); // 兜底：任何路径保证解锁与释放投递锁（幂等）
  }
}
