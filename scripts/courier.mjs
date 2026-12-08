#!/usr/bin/env node
// 投递员入口（阶段 092 S1b：薄入口 + CLI + 兼容重导出，行为/签名/日志格式零变化）。
// 框架层与步骤层已迁至 scripts/mail/{constants.mjs,steps/*.mjs,flow.mjs}：
//   constants.mjs → steps/{identity,lock,screen,confirm,stash}.mjs → steps/dispatch.mjs → flow.mjs → 本文件。
// 本文件只做两件事：① 全量 re-export 原有导出符号（98 个，零缺失）；② 精确路径判定的 --tick CLI。
import { existsSync, realpathSync } from 'node:fs';
import { fileURLToPath } from 'node:url';
import { findProjectRoot } from './roster.mjs';
import { buildCourierCtx, runCourierTick } from './mail/flow.mjs';

// ---- 原 courier.mjs 全部导出符号 re-export（阶段 092 S1b：对外契约零变化） ----
export {
  BACKDOOR_STASH_MAX, BACKSPACE_BATCH_MAX, BACKSPACE_EXTRA, BATCH_MAX_BYTES, BATCH_MAX_LETTERS, CLAUDE_SOCKET_DISABLE_ENV,
  CLAUDE_SOCKET_ENV, CLAUDE_SOCKET_MIN_PID_ROOT, CLAUDE_SOCKET_TIMEOUT_MS, CLEAR_FIRST_READBACK_MS, CLEAR_READBACK_MS, CLEAR_ROUNDS_MAX,
  DELIVER_LOCK_FILENAME, DELIVER_LOCK_TTL_MS, EMPTY_GATE, HC_CIRCUIT_COOLDOWN_MS, HC_CIRCUIT_FAILURE_THRESHOLD,
  LOCK_RENEW_MS, MAIL_PHASE_LABEL, MAIL_SCRIPT_PATH, MAIL_STUCK_LEDGER, MAIL_STUCK_OSC_ID, MAIL_STUCK_PID_MIN,
  MAIL_UNTIL_LABEL, NOTIFY_REPEAT_ENV, NOTIFY_REPEAT_MS, PREVIEW_MS, RESTORE_FIRST_READBACK_MS, RESTORE_IDLE_SETTLE_MS,
  RESTORE_READBACK_INTERVAL_MS, RESTORE_READBACK_MS, RESTORE_READBACK_WINDOW_MS, RESTORE_VERIFY_WINDOW_MS, RETRY_INTERVAL_ENV, RETRY_INTERVAL_MS,
  SEND_TIMEOUT_MS, SERVER_MAIL_HC_TIMEOUT_MS, SERVER_MAIL_HC_WRITE_TIMEOUT_MS, STABILITY_MAX_WAIT_MS, STABLE_QUIET_MS, STASH_DELETE_AGE_MS,
  STASH_DELETE_COPIED_MS, STASH_STATE_PENDING_VERIFY, STUCK_ESCALATE_ENV, STUCK_ESCALATE_MS, STUCK_SENDING_MS, STUCK_UNHANDLED_ENV,
  STUCK_UNHANDLED_MS, letterMarker, notificationMarker, notifyRepeatMs, retryIntervalMs, stuckTimings,
} from './mail/constants.mjs';
export {
  checkGate, detectLivePaneEngine, getTerminalCircuitState, hcAsyncDefault, isAllRotateSystemBatch, isConfirmedIdleStatus,
  isTerminalCircuitOpen, readWatchdogAnomaly, resetTerminalCircuitBreakers, runHcAsync, safeGet, safeGetAsync,
} from './mail/steps/identity.mjs';
export {
  acquireDeliverLock, hasFreshDeliverLock, releaseDeliverLock,
} from './mail/steps/lock.mjs';
export {
  HISTORY_MATCH_ENGINES, historyHasCompleteUserBlock, historyMarkerAboveComposer, historyMarkerOutsideScreen, normalizeText,
  readHistory, readScreenPair, stableText,
} from './mail/steps/screen.mjs';
export {
  markCopied, restoreManualClearStash, sweepStashes,
} from './mail/steps/stash.mjs';
export {
  advanceStuckLetters, attemptDue, composeNotifyText, defaultMailStuckReminder, emitMailStuckOsc, emitMailStuckOscAsync,
  isStaleSendUncertain, mailStuckHumanTerm, notificationWindow, resolveNotifyMailPath, shellSingleQuote,
} from './mail/steps/confirm.mjs';
export {
  claudeSocketSendViaProc, deliverBatch, deliverBatchPty,
} from './mail/steps/dispatch.mjs';
export {
  buildCourierCtx, deliverSystemNow, manualSend, recoverInFlight, runCourierTick,
} from './mail/flow.mjs';


// ---------- 独立 CLI：--tick ----------
// 精确路径判定（非后缀）：单测 test-stage079-courier.mjs 文件名同样以 courier.mjs 结尾，不得误入 CLI。
const IS_COURIER_CLI = (() => {
  try {
    return Boolean(process.argv[1]) && existsSync(process.argv[1])
      && realpathSync(process.argv[1]) === fileURLToPath(import.meta.url);
  } catch { return false; }
})();

if (IS_COURIER_CLI) {
  const args = process.argv.slice(2);
  let projectRoot = null;
  let tick = false;
  for (let i = 0; i < args.length; i++) {
    const a = args[i];
    if (a === '--tick') { tick = true; continue; }
    if (a === '--project-root') { projectRoot = args[++i] ?? null; continue; }
    console.error(`未知选项 "${a}"`);
    process.exit(2);
  }
  if (!tick) {
    console.error('用法：node scripts/courier.mjs --tick [--project-root <dir>]（CLI 模式：无代理，按无人在看）');
    process.exit(2);
  }
  const root = findProjectRoot(projectRoot);
  if (!root) {
    console.error('未找到项目根——请传 --project-root <dir>（或设置 CODINGHUB_PROJECT_ROOT）');
    process.exit(2);
  }
  const ctx = buildCourierCtx({ root }); // CLI：空 gate，恒按「无人在看」
  const r = await runCourierTick(ctx);
  for (const role of r.roles) {
    const tag = role.outcome === 'notified'
      ? `✓ 已通知 ${role.notified.length} 封（via ${role.via ?? 'pty'}；读信请运行 mail.mjs read）`
      : role.outcome === 'dead'
        ? `☠ ${role.count} 封转死信（${role.reason}）`
        : role.outcome === 'manual_clear'
          ? '⚠ 清空失败：请在门户手动清空后点【投递信件】'
          : `⏸ 留局（${role.hold}）`;
    console.log(`[courier] ${role.role}: ${tag}${role.heldRotating ? `，另 ${role.heldRotating} 封重生期留局` : ''}${role.leftQueued ? `，剩余 ${role.leftQueued} 尸排队` : ''}`);
  }
  const rec = r.recovery ?? {};
  if (rec.notified?.length) console.log(`[courier] 崩溃恢复：${rec.notified.length} 封查屏确认通知已提交`);
  if (rec.requeued?.length) console.log(`[courier] 崩溃恢复：${rec.requeued.length} 封未寻获重新排队`);
  if (r.swept?.deleted?.length) console.log(`[courier] 暂存清扫：删除 ${r.swept.deleted.length} 份`);
  process.exit(0);
}
