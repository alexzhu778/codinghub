// 邮局常量与基础工具（阶段 092 S1a：从 courier.mjs 原样迁出，行为不变）。
// 依赖方向：本文件只依赖 scripts/ 与 node 内建；steps/*.mjs 与 courier.mjs 反向依赖它。
import { mkdirSync, readFileSync, readdirSync, writeFileSync } from 'node:fs';
import { dirname, join } from 'node:path';
import { fileURLToPath } from 'node:url';
import {
  appendFallbackLog, appendHoldLogOnce as appendHoldLogOnceLocked, appendMailLog, listQueue, readMail, transitionMail,
  withChannelAttempt,
} from '../mail.mjs';
import { parseRoster } from '../roster.mjs';
import { PTY_SEND_TIMEOUT_MS } from '../pty-lock.mjs';
import { assertWritableRoot } from '../test-guard.mjs';


// ---------- 常量（contract 079 D2/D3/D5 已确认值） ----------

/** 邮局阶段标签：preview | locked | manual_clear | ''（空=清除）。 */
export const MAIL_PHASE_LABEL = 'codinghub.mail_phase';
/** 邮局阶段截止毫秒时间戳标签（门户倒计时用；空值=清除）。 */
export const MAIL_UNTIL_LABEL = 'codinghub.mail_until';
/** 投递锁文件（每收件人一把；O_EXCL 独占）。 */
export const DELIVER_LOCK_FILENAME = '.deliver.lock';
/** 投递锁 TTL：120s（过期可夺）。 */
export const DELIVER_LOCK_TTL_MS = 120_000;
/** 投递锁与 PTY 锁标签续期间隔：30s。 */
export const LOCK_RENEW_MS = 30_000;
/** 每批 PTY / socket 投递前统一预告时长：10s（manualSend 除外）。 */
export const PREVIEW_MS = 10_000;
/** 锁前稳定静默窗：两次免锁读屏间隔 + sawTypedInput 最近输入窗口（800ms）。 */
export const STABLE_QUIET_MS = 800;
/** 锁前稳定等待上限：60s 内仍不稳定 → hold draft_changing（0 次 LOCK）。 */
export const STABILITY_MAX_WAIT_MS = 60_000;
/** terminal.send 超时：75s（≥ herdr-core draft_wait=60s）。 */
export const SEND_TIMEOUT_MS = PTY_SEND_TIMEOUT_MS;
/** legacy 正文字节批上限（C109 起通知单行，不再用于投递分批；保留导出兼容测试/旧调用）。 */
export const BATCH_MAX_LETTERS = 8;
/** legacy 正文字节上限 16 KiB（C109 起不再参与通知批次）。 */
export const BATCH_MAX_BYTES = 16 * 1024;
/** sending 崩溃判定：超过 120s 未见终态 → 查屏去重。 */
export const STUCK_SENDING_MS = 120_000;
/** CLEAR 复读预算：每轮最长 300ms，至多 3 轮。 */
export const CLEAR_READBACK_MS = 300;
/** CLEAR 条件驱动首探：先短探（80ms）ready 即返回，否则补足到 300ms 预算再读一次（每轮读次数上限 +1）。 */
export const CLEAR_FIRST_READBACK_MS = 80;
export const CLEAR_ROUNDS_MAX = 3;
/** 退格兜底：草稿字数 +16 个 backspace，分批每批 ≤64。 */
export const BACKSPACE_EXTRA = 16;
export const BACKSPACE_BATCH_MAX = 64;
/** 后门键入二次暂存上限：至多 2 次，超过 ABORT。 */
export const BACKDOOR_STASH_MAX = 2;
/** legacy：旧贴回读回窗常量（C109 起恢复走 actionPaste 自身 2s 有界复读；保留导出兼容 080 测试）。 */
export const RESTORE_READBACK_MS = 300;
/** 成功路径贴回首探：80ms 先读，未命中再按 200ms 间隔复读；总窗仍从贴回起算 2s（不缩短）。 */
export const RESTORE_FIRST_READBACK_MS = 80;
/** 首读 mismatch/read error 后的短间隔复读：总窗 ~2s（含首读），瞬时工作屏不得误判 CARD。 */
export const RESTORE_READBACK_INTERVAL_MS = 200;
export const RESTORE_READBACK_WINDOW_MS = 2_000;
/** idle 后渲染延迟的短 settle（C088-review-2 C；不扩大总读回窗）。 */
export const RESTORE_IDLE_SETTLE_MS = 100;
/** 工作回合未结束时的暂存待核对上限（约 10min；超时仍不一致才 CARD）。 */
export const RESTORE_VERIFY_WINDOW_MS = 10 * 60_000;
/** 暂存 state：贴回后工作回合未结束，保留唯一副本待 idle 核对。 */
export const STASH_STATE_PENDING_VERIFY = 'pending_verify';
/** 暂存删除信号：复制后 10 分钟 / 创建满 24 小时。 */
export const STASH_DELETE_COPIED_MS = 10 * 60_000;
export const STASH_DELETE_AGE_MS = 24 * 60 * 60_000;
/** 跨会话消息 socket 定位环境变量与写超时（D5；具体通道实现见 mail/channels/）。 */
export const CLAUDE_SOCKET_ENV = 'CLAUDE_CODE_MESSAGING_SOCKET';
export const CLAUDE_SOCKET_TIMEOUT_MS = 5_000;
/** C105 测试隔离硬开关：置 1 时默认 socket 适配器在 hc get / /proc 扫描 / 连接之前直接拒绝。 */
export const CLAUDE_SOCKET_DISABLE_ENV = 'CODINGHUB_DISABLE_CLAUDE_SOCKET';
/** 伪根阈值（C105）：init/内核线程/前台 shell 兜底值绝不作为 /proc 全机扫描根。 */
export const CLAUDE_SOCKET_MIN_PID_ROOT = 3;
/** I-158 / G6：单终端熔断与服务端 hc 异步超时上限。 */
export const HC_CIRCUIT_FAILURE_THRESHOLD = 2;
export const HC_CIRCUIT_COOLDOWN_MS = 5 * 60_000;
export const SERVER_MAIL_HC_TIMEOUT_MS = 2_000;
/** I-166（083 S9）：服务端写终端类（hc keys）异步超时上限，与读探针 2s 封顶解耦。 */
export const SERVER_MAIL_HC_WRITE_TIMEOUT_MS = 15_000;

/** legacy 正文投递标记（079/080 旧记录恢复识别用；C109 起主链不再发送正文）。 */
export const letterMarker = (id) => `〔信件 ${id}〕`;
/** C109 通知标记：单行通知末尾附带的身份，崩溃恢复据此确认「这一条通知已提交」。 */
export const notificationMarker = (id) => `〔通知 ${id}〕`;
/** C109 同一信箱再次通知的静默窗：默认 10 分钟（env 可配置）。 */
export const NOTIFY_REPEAT_ENV = 'MAIL_NOTIFY_REPEAT_MS';
export const NOTIFY_REPEAT_MS = 10 * 60_000;
export function notifyRepeatMs(env = process.env) {
  const n = Number(env?.[NOTIFY_REPEAT_ENV]);
  return Number.isFinite(n) && n > 0 ? n : NOTIFY_REPEAT_MS;
}
/** C107/C108 卡信节奏：hold 后每 30 秒重试；30 分钟转 escalated；60 分钟未处置转 dead/unhandled。 */
export const RETRY_INTERVAL_ENV = 'MAIL_RETRY_INTERVAL_MS';
export const RETRY_INTERVAL_MS = 30_000;
export const STUCK_ESCALATE_ENV = 'MAIL_ESCALATE_MS';
export const STUCK_ESCALATE_MS = 30 * 60_000;
export const STUCK_UNHANDLED_ENV = 'MAIL_STUCK_DEAD_MS';
export const STUCK_UNHANDLED_MS = 60 * 60_000;
export function retryIntervalMs(env = process.env) {
  const n = Number(env?.[RETRY_INTERVAL_ENV]);
  return Number.isFinite(n) && n > 0 ? n : RETRY_INTERVAL_MS;
}
export function stuckTimings(env = process.env) {
  const pick = (name, fallback) => {
    const n = Number(env?.[name]);
    return Number.isFinite(n) && n > 0 ? n : fallback;
  };
  const unhandledMs = pick(STUCK_UNHANDLED_ENV, STUCK_UNHANDLED_MS);
  return {
    retryMs: retryIntervalMs(env),
    escalateMs: Math.min(pick(STUCK_ESCALATE_ENV, STUCK_ESCALATE_MS), unhandledMs),
    unhandledMs,
  };
}
/** 卡信提醒幂等账本（work/status/mail-stuck.json，0600；只存分组/ID/时间，不存正文）。 */
export const MAIL_STUCK_LEDGER = 'mail-stuck.json';

/**
 * 当前运行的 mail.mjs 绝对路径（C111 方案 A）：从 import.meta.url 取，与投递员同版。
 * 通知实际经 resolveNotifyMailPath(root) 选择：M 项目根 scripts/mail.mjs 优先，否则用本路径。
 */
export const MAIL_SCRIPT_PATH = fileURLToPath(new URL('../mail.mjs', import.meta.url));

const WATCHDOG_LEDGER_RE = /<!-- machine\n([\s\S]*?)\n-->/;

/** 空 gate：CLI 模式（无代理）——恒「无人在看」「无人打过字」，setPhase 记录式 no-op。 */
export const EMPTY_GATE = Object.freeze({
  setPhase: (paneId, phase, meta) => ({ pane_id: String(paneId ?? ''), phase: String(phase ?? ''), epoch: 0, until: meta && meta.until != null ? Number(meta.until) : null }),
  isViewed: () => false,
  sawTypedInput: () => false,
});

/** 窗格键：hc get 的 address 优先，其次 name，最后 roster 原值（旧 hc 无 address 兼容）。 */
function paneTerm(g, fallback) {
  return String(g?.address || g?.name || fallback || '');
}

/**
 * C109 并发守护：投递后置写只对仍在 queue/ 的信生效。通知在途的 10s 预告窗里 agent 可随时
 * `mail.mjs read` 把信移入 delivered/；此后任何 hold/sending/no_route 写与日志都必须整笔跳过，
 * 绝不能把已读信改回未读、搬回 queue 或转 dead（否则 send --wait 假超时、已读信还会触发死信告警）。
 * queue 内残留的 delivered/dead 状态同样视为已终结（崩溃窗口不重复清算）。
 */
function queuedLetter(root, role, id) {
  return listQueue(root, role).some((l) => l.id === id && !['delivered', 'dead'].includes(String(l.state ?? '')));
}

/** 仅当信仍在 queue/ 未读时迁移；返回 null = 已被 read/清扫终结，调用方不得 append 假事件。 */
function transitionQueued(root, role, id, patch = {}, toDir = null) {
  if (!queuedLetter(root, role, id)) return null;
  return transitionMail(root, role, id, patch, toDir);
}

/** watchdog.md 事件行（程序独占写；不记正文）。 */
function appendWatchdogEvent(root, event, detail) {
  assertWritableRoot(root, 'mail.watchdogEvent');
  const file = join(String(root), 'work', 'status', 'watchdog.md');
  try {
    mkdirSync(dirname(file), { recursive: true });
    const cell = String(detail ?? '').replace(/[\r\n]+/g, ' ').replace(/\|/g, '｜').trim();
    const row = `| ${new Date().toLocaleString('sv').slice(0, 16)} | ${event} | ${cell} |`;
    let text = '';
    try { text = readFileSync(file, 'utf8'); } catch { /* 首次生成最小骨架 */ }
    const header = '|---|---|---|';
    const idx = text.indexOf(header);
    if (idx >= 0) {
      const lineEnd = text.indexOf('\n', idx);
      const at = lineEnd >= 0 ? lineEnd + 1 : text.length;
      writeFileSync(file, `${text.slice(0, at)}${row}\n${text.slice(at)}`, 'utf8');
    } else {
      writeFileSync(file, [
        '# watchdog 账本（程序独占写——agent 勿手编；human 可读）', '',
        '## 事件（新在上）', '| 时间 | 事件 | 明细 |', '|---|---|---|', row, '',
      ].join('\n'), 'utf8');
    }
    return true;
  } catch { return false; }
}

function leaderRoleFor(root) {
  try {
    const roster = parseRoster(root);
    return roster.members.some((m) => m.role === 'leader') ? 'leader' : null;
  } catch { return null; }
}

/** 卡信 human 提示的 OSC 7501 子记录 id 与允许写入的最小 PID（1/2 是 init/内核线程伪根）。 */
export const MAIL_STUCK_OSC_ID = 'codinghub/mail-stuck';
export const MAIL_STUCK_PID_MIN = 3;

function readdirSyncSafe(dir) {
  try { return readdirSync(dir); } catch { return []; }
}

function sanitizeReasonCode(raw) {
  const s = String(raw ?? '').toLowerCase().replace(/[^a-z0-9_]+/g, '_').replace(/^_+|_+$/g, '').slice(0, 40);
  return s || 'error';
}

function courierAbort(reason) {
  const e = new Error(`courier abort: ${reason}`);
  e.courierAbort = true;
  e.reason = reason;
  return e;
}

// ---------- 通知身份与投递审计（各通道模块共用，原 steps/dispatch.mjs 迁入） ----------

/** 通知身份：单次通知唯一，写入每封信的 notificationId，恢复时换算成 marker。 */
export function nextNotificationId(now) {
  return `n${String(Number(now) || Date.now())}-${Math.random().toString(16).slice(2, 8)}`;
}

/**
 * 080 S6：把一次通道尝试并入信件当前的 fallbackTrail（重读盘上记录，避免用批次里的陈旧副本覆盖
 * 便捷通道已记的失败原因）。只写信件记录、不写日志；终态由 settleMail 合成一行 fallback.log。
 */
export function trailFor(root, role, letter, attempt) {
  const cur = readMail(root, role, letter.id) ?? letter;
  return withChannelAttempt(cur, attempt);
}

/** I-144：hold 去重改走 mail.mjs 的轻量 letter-state（锁内原子比对，零日志全读）。
 *  同一封信连续同因只记 1 行；换因或中间插入任何非 hold 事件后重新记 1 行；跨卷/重启仍精确。 */
export function appendHoldLogOnce(root, role, id, reason, { from = '' } = {}) {
  try { appendHoldLogOnceLocked(root, role, id, reason, { from }); } catch { /* 日志失败不影响投递 */ }
}

/**
 * 通知提交成功：信仍留 queue（未读），只记 notifiedAt/通知身份；readOwnMailbox 才移 delivered。
 * 通知成功同时是通道旅程的成功结局：此前有失败尝试时，就在这里写一次 fallback.log
 * （信仍 queue 未读，绝不因此标 delivered）；写成功才落 fallbackLoggedAt，写失败留给 read/dead
 * 结算补记；已读/已死的信不回写。
 */
export function recordNotifyTrail(root, role, letters, channel) {
  for (const l of letters) {
    try {
      // read 已把信移 delivered 时不回写通知审计（已读是更强终态）。
      if (!queuedLetter(root, role, l.id)) continue;
      const merged = transitionQueued(root, role, l.id, { fallbackTrail: trailFor(root, role, l, { channel, ok: true }) });
      if (!merged || merged.fallbackLoggedAt || !Array.isArray(merged.fallbackTrail)) continue;
      const written = appendFallbackLog(root, { from: merged.from, to: merged.to ?? role, id: merged.id, trail: merged.fallbackTrail, dead: false });
      if (written) transitionQueued(root, role, l.id, { fallbackLoggedAt: Date.now() });
    } catch { /* ignore */ }
  }
}

export function markLettersNotified(root, role, letters, { notificationId, now, via, term, engine, queued = false, logReason = null }) {
  for (const l of letters) {
    try {
      // 通知在途时 agent 已 read：信已在 delivered，绝不搬回 queue / 补 notified。
      const cur = readMail(root, role, l.id);
      if (!cur || !['queued', 'claimed', 'sending'].includes(String(cur.state))) continue;
      const firstNotify = !(Number(cur.notifiedAt) > 0);
      const merged = transitionMail(root, role, l.id, {
        state: 'queued',
        notifiedAt: now,
        notificationId,
        notifiedVia: via,
        notifiedTerm: term,
        notifiedEngine: engine,
        // I-143：首次通知记一行；10 分钟重复通知只递增计数，不为每封每次刷 notified 日志。
        notificationCount: firstNotify ? 1 : (Number(cur.notificationCount) || 0) + 1,
        holdReason: null,
        holdSince: null,
        escalatedAt: null,
        // T420 / C258：通知已落盘即本次尝试结束，清掉投递员在途标记。
        attemptInFlight: null,
      });
      if (!merged || merged.state !== 'queued') continue;
      // I-143：只有 firstNotify 写这一行；重复通知绝不追加 notified 日志。
      if (firstNotify) {
        appendMailLog(root, role, 'notified', {
          from: l.from ?? '', to: role, id: l.id,
          reason: queued ? 'queued' : (logReason ?? notificationId),
        });
      }
    } catch { /* 单封失败不阻断 */ }
  }
}

export {
  WATCHDOG_LEDGER_RE, paneTerm, queuedLetter, transitionQueued, appendWatchdogEvent, leaderRoleFor, readdirSyncSafe,
  sanitizeReasonCode, courierAbort,
};
