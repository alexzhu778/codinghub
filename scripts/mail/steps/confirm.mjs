// 邮局步骤层：通知拼装、未读窗口、卡信账本与提醒链（阶段 092 S1a 原样迁出）。
import { appendFileSync, mkdirSync, readFileSync, renameSync, statSync, unlinkSync, writeFileSync } from 'node:fs';
import { dirname, join } from 'node:path';
import { parseRoster } from '../../roster.mjs';
import { appendMailLog, enqueueMail, kickMail, listMailRoles, listQueue, settleMail } from '../../mail.mjs';
import {
  MAIL_SCRIPT_PATH, MAIL_STUCK_LEDGER, MAIL_STUCK_OSC_ID, MAIL_STUCK_PID_MIN, STUCK_SENDING_MS,
  appendWatchdogEvent, leaderRoleFor, notificationMarker, notifyRepeatMs, retryIntervalMs, stuckTimings,
  transitionQueued,
} from '../constants.mjs';
import { safeGet, safeGetAsync } from './identity.mjs';
import { assertWritableRoot } from '../../test-guard.mjs';

/**
 * C261/C266：信件结构化紧急标记。只认 `letter.urgent === true`，
 * 绝不按信件类型 / 发件方判断（内核零业务类型名）。
 */
export function isUrgentLetter(letter) {
  return Boolean(letter && letter.urgent === true);
}

/**
 * 通知里的读信脚本（C111）：M 项目根 `scripts/mail.mjs` 存在且为文件时优先（真实 scaffold 布局，
 * 即使中央 server 从工具箱运行也指向本项目脚本）；S 模式无根 scripts 时回退当前运行的 mail.mjs。
 */
export function resolveNotifyMailPath(root) {
  if (root) {
    const projectMail = join(String(root), 'scripts', 'mail.mjs');
    try { if (statSync(projectMail).isFile()) return projectMail; } catch { /* 回退当前运行脚本 */ }
  }
  return MAIL_SCRIPT_PATH;
}

/** 项目根遗留 `scripts/mail.mjs`（未清退的存量老项目）；不存在返回 null。 */
function resolveProjectMailScript(root) {
  if (!root) return null;
  const projectMail = join(String(root), 'scripts', 'mail.mjs');
  try { if (statSync(projectMail).isFile()) return projectMail; } catch { /* 无遗留脚本 */ }
  return null;
}

/** POSIX shell 单引号引用：`'` → `'\''`，路径含空格/单引号/中文都能被 agent 原样复制执行。 */
export function shellSingleQuote(value) {
  return `'${String(value ?? '').replace(/'/g, `'\\''`)}'`;
}

/**
 * C109 单行通知正文（不含任何信件 signed 正文）。
 * C111：命令携带当前 mail.mjs 绝对路径（shell 安全引用），agent 复制即读。
 * 088 S22（I-196 / C163 B1）：不再带 `--project-root`——agent 会话 cwd 固定在项目根，
 * `mail.mjs` 未显式给根时先按 cwd 上溯 `ledger/roster.md`（S 模式部署路径也能定位）；
 * 同时把「，请运行 」缩为「：」，让真实部署路径下的单行通知落在 120 列内（CJK 记 2 列）。
 * 092 S3 / I-208（D-048）：去掉「N 封」——通知只说「你有新信」，封数由 read 自己数。
 */
export function composeNotifyText(unreadCount, notificationId, { mailPath = null, root = null } = {}) {
  const n = Math.max(0, Number(unreadCount) || 0);
  // 防空投：调用方已按 unread>0 守卫，这里再兜一层——空信箱绝不产生假通知。
  if (n <= 0) return null;
  if (mailPath != null) {
    return `[邮局] 你有新信：node ${shellSingleQuote(mailPath)} read 读取 ${notificationMarker(notificationId)}`;
  }
  const projectMail = resolveProjectMailScript(root);
  if (projectMail) {
    return `[邮局] 你有新信：node ${shellSingleQuote(projectMail)} read 读取 ${notificationMarker(notificationId)}`;
  }
  return `[邮局] 你有新信：codinghub mail read 读取 ${notificationMarker(notificationId)}`;
}

/**
 * C109/S6：粘贴/写 socket 前按当前未读数生成通知；全部被 read 读光时返回 null。
 * 「你有 0 封新信」会让 agent 执行一次空读，还可能留下已通知假证据——宁可不贴：

/** queue/ 内信件文件的 mtime（sending 超时判定，与 recoverInFlight 同源）；0 = 不可读。 */
function queueMtimeMs(root, role, id) {
  try { return statSync(join(root, 'work', 'mail', role, 'queue', `${id}.json`)).mtimeMs; } catch { return 0; }
}

/**
 * C111：仅当信件卡在 sending、已超过 STUCK_SENDING_MS、且 holdReason=send_uncertain 时，
 * 才允许解除该信箱的通知窗封锁（通知只是一行提示，不会重投该信）。
 * 该信本身永远不进入选批：仍保持 sending，等 marker/人工处置。
 */
export function isStaleSendUncertain(root, role, letter, now = Date.now()) {
  if (String(letter?.state ?? '') !== 'sending') return false;
  if (letter?.holdReason !== 'send_uncertain') return false;
  const m = queueMtimeMs(root, role, letter?.id);
  return m > 0 && now - m > STUCK_SENDING_MS;
}

/** 092 S3 / AT4：未读提醒时限（看门狗接管点；终点活参数，默认 30 分钟）。 */
const DEFAULT_UNREAD_ALERT_MS = 30 * 60_000;
export function mailUnreadAlertMs(env = process.env) {
  const n = Number(env?.MAIL_UNREAD_ALERT_MS);
  return Number.isFinite(n) && n > 0 ? n : DEFAULT_UNREAD_ALERT_MS;
}

/** 信件所属投递道：无目标 = legacy 道；有目标 = 该目标窗格道（080 F1 定向批）。 */
function letterLaneKey(letter) {
  return {
    term: letter?.targetTerm ? String(letter.targetTerm) : '',
    engine: letter?.targetEngine ? String(letter.targetEngine) : '',
  };
}

function matchesNotificationLane(letter, lane) {
  if (!lane) return true;
  if (lane.untargeted === true) return !letter?.targetTerm && !letter?.targetEngine;
  const key = letterLaneKey(letter);
  return key.term === String(lane.term ?? '') && key.engine === String(lane.engine ?? '');
}

/**
 * 通知窗（C109 / D-048 / AT4）：同一投递道同时最多一条「已通知未读」通知在外。
 * · 有尚未通知的新信搭车 → closed('notified_unread')：等读期间不另投，读空后才重开；
 * · 没有搭车新信时保留旧的 10 分钟重提醒，但满未读提醒时限（默认 30 分钟，
 *   MAIL_UNREAD_ALERT_MS 可调）后交给看门狗提醒，投递员不再重复投通知；
 * · 已读信移出 queue 即不占窗；`mail-admin retry` 清 notifiedAt 后窗口立即重开；
 * · C111 例外不变：stale send_uncertain 不再封锁该信箱，但它自己也不占窗、不再被通知；
 *   新鲜 send_uncertain 仍按 sending 封锁。
 * lane 缺省 = 整信箱（既有单测/legacy 语义）；定向信用 {term,engine}，无目标信
 * 用 {untargeted:true}，互不串道。
 */
export function notificationWindow(root, role, now = Date.now(), env = process.env, lane = null) {
  const letters = listQueue(root, role).filter((l) => matchesNotificationLane(l, lane));
  const staleUncertain = new Set(letters.filter((l) => isStaleSendUncertain(root, role, l, now)).map((l) => l.id));
  const active = letters.filter((l) => !staleUncertain.has(l.id));
  if (active.some((l) => l.state === 'sending')) return { open: false, reason: 'sending' };
  // escalated 已交人工/看门狗，不再占用投递员的普通通知窗（与新信搭车互不阻塞）。
  const deliverable = active.filter((l) => l.state !== 'escalated' && l.state !== 'dead');
  const notified = deliverable.filter((l) => Number(l.notifiedAt) > 0);
  if (notified.length === 0) return { open: true };
  const earliestNotifiedAt = Math.min(...notified.map((l) => Number(l.notifiedAt)));
  const unnotified = deliverable.length - notified.length;
  // D-048：只要还有新信没被通知过，一律搭车等读，绝不按定时器重复投通知。
  if (unnotified > 0) return { open: false, reason: 'notified_unread', notifiedAt: earliestNotifiedAt };
  // 满未读提醒时限后由看门狗接管；投递员不再重复投通知，避免与 30 分钟提醒叠加刷屏。
  if (now - earliestNotifiedAt >= mailUnreadAlertMs(env)) {
    return { open: false, reason: 'notified_unread', notifiedAt: earliestNotifiedAt };
  }
  const repeatMs = notifyRepeatMs(env);
  if (now - earliestNotifiedAt < repeatMs) {
    return { open: false, reason: 'notified_recent', notifiedAt: earliestNotifiedAt };
  }
  return { open: true };
}

// ---------- S6 卡信状态机（C107/C108） ----------

function stuckLedgerPath(root) {
  return join(String(root), 'work', 'status', MAIL_STUCK_LEDGER);
}

function readStuckLedger(root) {
  try {
    const j = JSON.parse(readFileSync(stuckLedgerPath(root), 'utf8'));
    return { reminders: Array.isArray(j?.reminders) ? j.reminders.slice(-200) : [] };
  } catch { return { reminders: [] }; }
}

/** 原子写 0600 幂等账本（只存 role/reason/event/ids/时间，不含正文）。 */
export function saveMailStuckLedger(root, ledger) {
  assertWritableRoot(root, 'mail.stuckLedger');
  const file = stuckLedgerPath(root);
  const tmp = `${file}.tmp-${process.pid}-${Date.now()}`;
  try {
    mkdirSync(dirname(file), { recursive: true });
    writeFileSync(tmp, `${JSON.stringify({ v: 1, reminders: ledger.reminders.slice(-200) }, null, 2)}\n`, { encoding: 'utf8', mode: 0o600 });
    renameSync(tmp, file);
    return true;
  } catch {
    try { unlinkSync(tmp); } catch { /* 未生成或已移走 */ }
    return false;
  }
}

/**
 * 081 S6（AT9 ③）：把卡信提醒写成目标窗格的 OSC 7501 **子记录**（id=codinghub/mail-stuck）。
 * 只写 foreground 程序自己的输出 fd（/proc/<fgPid>/fd/1 = 伪终端的从端）；绝不写终端持有者 pid 的 fd：
 * 持有者的 fd1 可能是 pty master，向 master 写会被从端当作键盘输入。因此 fgPid 缺失或 <3 一律拒绝，
 * 与 C105 的 PID 伪根红线同向。写失败返回 ok:false，调用方不得宣称 human 已收到。
 *
 * 绝不写根记录（无 `id=`）：herdr-core 会用根报告直接替换 agent 的 7501 根状态，造成伪造 blocked、
 * 假 turn 结束，并让 checkGate 把该窗格后续正常投递全部扣住。子记录只进 Terminal.records；
 * ref/herdr-app/src/window.rs::tend_terminals 与 model.rs::alert 只读根状态，因此子记录本身
 * 不触发 App alert/推送——这是实测结论，不得伪报为已推送。
 */
function buildMailStuckOscPayload(id, msg, kind) {
  const safeId = String(id ?? '').replace(/[^A-Za-z0-9._/-]/g, '_').slice(0, 64) || MAIL_STUCK_OSC_ID;
  const safeKind = ['permission', 'question', 'auth'].includes(kind) ? kind : 'question';
  const encoded = Buffer.from(String(msg ?? ''), 'utf8').toString('base64');
  return `\x1b]7501;state=blocked:id=${safeId}:kind=${safeKind}${encoded ? `:msg=${encoded}` : ''}\x1b\\`;
}

function finalizeMailStuckOscWrite(g, { id = MAIL_STUCK_OSC_ID, msg = '', kind = 'question' } = {}, { procRoot = '/proc', writeFd = null } = {}) {
  if (!g || g.error) return { ok: false, reason: 'terminal_absent' };
  if (String(g.state ?? '') !== 'live') return { ok: false, reason: 'terminal_not_live' };
  const fgPid = Number(g.fgPid);
  if (!Number.isInteger(fgPid) || fgPid < MAIL_STUCK_PID_MIN) return { ok: false, reason: 'invalid_pid' };
  const childPayload = buildMailStuckOscPayload(id, msg, kind);
  try {
    if (typeof writeFd === 'function') writeFd(fgPid, childPayload);
    else appendFileSync(join(procRoot, String(fgPid), 'fd', '1'), childPayload);
    return { ok: true, pid: fgPid, via: 'osc7501' };
  } catch (e) {
    return { ok: false, reason: 'write_failed', detail: String(e?.message ?? e).slice(0, 120) };
  }
}

export function emitMailStuckOsc(ctx, term, { id = MAIL_STUCK_OSC_ID, msg = '', kind = 'question' } = {}, { procRoot = '/proc', writeFd = null } = {}) {
  const t = String(term ?? '').trim();
  if (!t) return { ok: false, reason: 'no_term' };
  if (!ctx || typeof ctx.hc !== 'function') return { ok: false, reason: 'no_hc' };
  const g = safeGet(ctx, t);
  return finalizeMailStuckOscWrite(g, { id, msg, kind }, { procRoot, writeFd });
}

export async function emitMailStuckOscAsync(ctx, term, { id = MAIL_STUCK_OSC_ID, msg = '', kind = 'question' } = {}, { procRoot = '/proc', writeFd = null } = {}) {
  const t = String(term ?? '').trim();
  if (!t) return { ok: false, reason: 'no_term' };
  if (!ctx || (typeof ctx.hcAsync !== 'function' && typeof ctx.hc !== 'function')) return { ok: false, reason: 'no_hc' };
  const g = await safeGetAsync(ctx, t);
  return finalizeMailStuckOscWrite(g, { id, msg, kind }, { procRoot, writeFd });
}

/** 卡信 human 提示的目标窗格：M=leader，S=卡住的 agent 自身；解析不出返回 null。 */
export function mailStuckHumanTerm(root, role) {
  try {
    const roster = parseRoster(root);
    const want = roster.mode === 'S' ? String(role) : 'leader';
    const member = roster.members.find((m) => m.role === want);
    const term = String(member?.hcTerm ?? '').trim();
    return term && term !== '—' ? term : null;
  } catch { return null; }
}

/**
 * C107/C108 默认提醒路由：普通收件人（M）→ 入队给 leader 的 durable `mail_stuck`；leader 信箱自身或 S 模式
 * → 绝不回投卡住的信箱，写 watchdog 账本 + OSC 7501 子记录（门户卡片由服务端读 escalated 队列）。
 * 任一条 human 通道实际写失败时在返回值里如实标记（osc:false），不宣称 human 全通道成功；
 * 调用方只在账本落盘后记一次提醒，OSC 由 advanceStuckLetters 单独按节流补发，绝不重复刷 watchdog。
 */
export async function defaultMailStuckReminder(root, { event, role, reason, ids = [], now = Date.now() } = {}, { ctx = null } = {}) {
  const list = (Array.isArray(ids) ? ids : []).join(',');
  const when = event === 'escalated' ? '已满 30 分钟，暂停自动重传' : '已满 60 分钟未处置，已转入死信盒';
  const detail = `卡信 ${role}（原因 ${reason || 'unknown'}）${when}：${list}；处置 node scripts/mail-admin.mjs retry|recall <ID>`;
  let mode = 'M';
  try { mode = parseRoster(root).mode === 'S' ? 'S' : 'M'; } catch { /* 默认 M */ }
  const leader = leaderRoleFor(root);
  if (mode === 'M' && leader && role !== leader) {
    try {
      // 独立 durable 类型：不参与 watchdog_alert 的同类替换，多个 holdReason 的提醒互不覆盖。
      enqueueMail(root, {
        from: 'watchdog', to: leader, type: 'mail_stuck', system: true, now,
        signed: `[from: watchdog] [WATCHDOG 卡信] ${detail}`,
      });
      kickMail(root, leader);
      return { via: 'leader', event, ids: Array.isArray(ids) ? ids : [] };
    } catch { /* 入队失败回退信箱外通道 */ }
  }
  const written = appendWatchdogEvent(root, event === 'escalated' ? 'mail_stuck' : 'mail_unhandled', detail);
  if (!written) return false;
  const term = mailStuckHumanTerm(root, role);
  const osc = term ? await emitMailStuckOscAsync(ctx, term, { msg: detail }) : { ok: false, reason: 'no_term' };
  return {
    via: 'human', event, ids: Array.isArray(ids) ? ids : [], term,
    osc: osc.ok === true,
    ...(osc.ok === true ? {} : { oscReason: String(osc.reason ?? 'osc_failed') }),
  };
}

/** 通知/门禁尝试节流：首投立即；被 hold 后按 retryMs（默认 30s）重试。 */
export function attemptDue(letter, now = Date.now(), retryMs = retryIntervalMs()) {
  const last = Number(letter?.lastNotifyAttemptAt) || 0;
  return !last || Number(now) - last >= Number(retryMs);
}

/**
 * 推进卡信状态机（每轮投递前）：
 * · holdSince 满 30 分钟 → state=escalated（留 queue，投递员不再选它）；
 * · 满 60 分钟 → dead/unhandled（保留可查，可 requeue）；
 * · 提醒按 role+holdReason 合并，escalated / unhandled 各一次；新同组信加入不重复刷屏；
 *   幂等键含组内最早 holdSince，retry 开启新计时链后才允许再次提醒。
 */
export async function advanceStuckLetters(ctx, { remind = null, osc = null, timings = stuckTimings() } = {}) {
  const root = ctx.root;
  assertWritableRoot(root, 'mail.stuckLedger');
  const out = { escalated: [], dead: [], reminded: [], errors: [] };
  if (!root) return out;
  const now = ctx.now();
  const ledger = readStuckLedger(root);
  const known = new Set(ledger.reminders.map((r) => String(r.key)));
  const send = typeof remind === 'function' ? remind : (group) => defaultMailStuckReminder(root, group, { ctx });
  const sendOsc = typeof osc === 'function' ? osc : (term, payload) => emitMailStuckOscAsync(ctx, term, payload);
  const settleDead = (role, letter) => {
    const dead = settleMail(root, role, letter.id, {
      state: 'dead', deadReason: 'unhandled', holdReason: null, holdSince: null,
      escalatedAt: letter.escalatedAt ?? now, readAt: null,
    }, 'dead');
    if (!dead || String(dead.state) !== 'dead') return false;
    appendMailLog(root, role, 'dead', { from: letter.from ?? '', to: role, id: letter.id, reason: 'unhandled' });
    out.dead.push({ role, id: letter.id });
    return true;
  };
  const groupKey = (role, reason, event, items) => {
    const groupSince = Math.min(...items.map((x) => x.holdSince));
    // 幂等键：同信箱+原因+事件+组最早 holdSince+组内最近 retry 重置时刻。
    // 新同组信加入不改变最早 holdSince → 不刷屏；retry 开新窗口后 resetAt 变化 → 允许新提醒。
    const groupReset = Math.max(0, ...items.map((x) => Number(x.stuckResetAt) || 0));
    return `${role}|${reason}|${event}|${groupSince}|${groupReset}`;
  };
  const unhandledGroups = [];
  const pendingGroups = [];
  for (const role of listMailRoles(root)) {
    const groups = { escalated: new Map(), unhandled: new Map() };
    const addGroup = (event, reason, item) => {
      const key = String(reason ?? 'unknown');
      if (!groups[event].has(key)) groups[event].set(key, []);
      groups[event].get(key).push(item);
    };
    for (const letter of listQueue(root, role)) {
      const holdSince = Number(letter.holdSince) || 0;
      if (!holdSince) continue;
      const reason = String(letter.holdReason ?? 'unknown');
      if (letter.state === 'escalated') {
        if (now - holdSince >= timings.unhandledMs) {
          addGroup('unhandled', reason, { id: letter.id, holdSince, stuckResetAt: letter.stuckResetAt, letter });
        } else {
          addGroup('escalated', reason, { id: letter.id, holdSince, stuckResetAt: letter.stuckResetAt, letter });
        }
        continue;
      }
      const trackable = letter.state === 'queued'
        || (letter.state === 'sending' && letter.holdReason === 'send_uncertain');
      if (!trackable) continue;
      if (now - holdSince >= timings.unhandledMs) {
        addGroup('unhandled', reason, { id: letter.id, holdSince, stuckResetAt: letter.stuckResetAt, letter });
        continue;
      }
      if (now - holdSince >= timings.escalateMs) {
        const merged = transitionQueued(root, role, letter.id, { state: 'escalated', escalatedAt: now });
        if (merged && String(merged.state) === 'escalated') {
          appendMailLog(root, role, 'escalated', { from: letter.from ?? '', to: role, id: letter.id, reason });
          out.escalated.push({ role, id: letter.id });
          addGroup('escalated', reason, { id: letter.id, holdSince, stuckResetAt: letter.stuckResetAt, letter });
        }
      }
    }
    for (const event of ['escalated', 'unhandled']) {
      for (const [reason, items] of groups[event]) {
        const group = {
          event, role, reason, items,
          key: groupKey(role, reason, event, items),
          ids: items.map((x) => x.id),
        };
        if (event === 'unhandled') unhandledGroups.push(group);
        if (known.has(group.key)) continue;
        let res = null;
        try { res = await send({ event, role, reason, ids: group.ids, now }); } catch (e) { out.errors.push(String(e?.message ?? e)); continue; }
        if (res === false) {
          // 实际告警通道不可用：不记幂等、不结算 dead，留待下一 tick 重试。
          out.errors.push(`reminder_failed:${role}:${reason}:${event}`);
          continue;
        }
        group.pending = {
          key: group.key, event, role, reason, ids: group.ids, at: now, via: String(res?.via ?? 'unknown'),
          ...(res?.term ? { term: String(res.term) } : {}),
          ...(res?.via === 'human'
            ? {
              osc: res?.osc === true,
              // 首次 OSC 尝试即提醒时刻；失败时最早下一次补发也等满 30s，不在同一 tick 重复写。
              lastOscAt: now,
              ...(res?.osc === true ? {} : { oscReason: String(res?.oscReason ?? 'osc_failed') }),
            }
            : {}),
        };
        pendingGroups.push(group);
      }
    }
  }
  // 先把所有新提醒幂等写入账本；写失败不宣称已提醒、也不结算 dead（下一 tick 重试）。
  const allPending = pendingGroups.map((g) => g.pending).filter(Boolean);
  if (allPending.length > 0) {
    ledger.reminders.push(...allPending);
    if (!saveMailStuckLedger(root, ledger)) {
      out.reminderPersistFailed = true;
      out.errors.push('stuck_ledger_write_failed');
      for (const entry of allPending) {
        const at = ledger.reminders.indexOf(entry);
        if (at >= 0) ledger.reminders.splice(at, 1);
      }
    } else {
      for (const entry of allPending) {
        known.add(entry.key);
        out.reminded.push({ role: entry.role, reason: entry.reason, event: entry.event, ids: entry.ids, via: entry.via });
      }
    }
  }
  // 只有提醒已成功且幂等键已落盘（或此前已落盘）的 unhandled 组，才真正转 dead。
  for (const group of unhandledGroups) {
    if (!known.has(group.key)) continue;
    for (const item of group.items) settleDead(group.role, item.letter);
  }
  // OSC 子记录补发：watchdog/门户已记账但 OSC 当时写失败时，按 30s（MAIL_RETRY_INTERVAL_MS 可覆盖）间隔单独重试。
  // 这是提醒通道自身的重发节奏，与 tick 投递门控的 [engine.mail] retryWaitMs 无关。
  const oscRetryMs = retryIntervalMs();
  let oscChanged = false;
  for (const entry of ledger.reminders) {
    if (entry.via !== 'human' || entry.osc === true) continue;
    const at = Number(entry.at) || 0;
    if (!at || now - at > timings.unhandledMs) continue;
    const lastOscAt = Number(entry.lastOscAt) || 0;
    if (lastOscAt > 0 && now - lastOscAt < oscRetryMs) continue;
    const term = entry.term || mailStuckHumanTerm(root, entry.role);
    if (!term) { out.errors.push(`osc_failed:${entry.role}:no_term`); continue; }
    const ids = Array.isArray(entry.ids) ? entry.ids : [];
    const when = entry.event === 'escalated' ? '已满 30 分钟，暂停自动重传' : '已满 60 分钟未处置，已转入死信盒';
    const msg = `卡信 ${entry.role}（原因 ${entry.reason || 'unknown'}）${when}：${ids.join(',')}；处置 node scripts/mail-admin.mjs retry|recall <ID>`;
    let res = null;
    try { res = await sendOsc(term, { msg }); } catch (e) { res = { ok: false, reason: String(e?.message ?? e).slice(0, 80) }; }
    entry.lastOscAt = now;
    oscChanged = true;
    if (res && res.ok === true) {
      entry.osc = true;
      delete entry.oscReason;
      out.oscRetried = out.oscRetried ?? [];
      out.oscRetried.push({ role: entry.role, event: entry.event, ids });
    } else {
      entry.osc = false;
      entry.oscReason = String(res?.reason ?? 'osc_failed');
      out.errors.push(`osc_failed:${entry.role}:${entry.oscReason}`);
    }
  }
  if (oscChanged && !saveMailStuckLedger(root, ledger)) out.errors.push('stuck_ledger_write_failed');
  return out;
}
