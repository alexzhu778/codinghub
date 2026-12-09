#!/usr/bin/env node
// 邮局处置工具（阶段 081 S6 / C107-C108）—— leader / human 对卡信做 list / recall / retry / requeue。
//
// 用法：
//   node scripts/mail-admin.mjs list [--json] [--project-root <dir>]
//   node scripts/mail-admin.mjs recall <ID> [--project-root <dir>]
//   node scripts/mail-admin.mjs retry <ID> [--project-root <dir>]
//   node scripts/mail-admin.mjs requeue <ID> [--project-root <dir>]
//
// 权限（contract AT9）：M 模式仅 leader 或宿主机 human；S 模式本项目在册 agent 或宿主机 human。
//   · 身份复用 mail.mjs::resolveReadRole：HC_TERMINAL_ID + hc get address/name + roster 唯一匹配；
//   · 无 HC_TERMINAL_ID 时先看 /proc 祖先链是否属于某个 hc 终端（env -i 不得冒充 host human），
//     既无 env 又不在任何 hc 终端内才算宿主机 human。
// recall：queue 内非在途信 → dead(deadReason=recalled)，保留正文；删除该信暂存；记 mail.log recalled。
//          claimed / sending（含 send_uncertain）拒绝，避免与在途投递竞争。
// retry：queue 内非在途信清 hold/通知/卡信计时，attempts 归零并 kick，立即重新进入投递。
// requeue：dead → queue，清 deadReason/readAt/通知/计时，attempts 归零，重算普通 TTL 并 kick。
// 三个变更命令都只做逻辑终结/重开；dead 与 delivered 均不物理删除。

import { readFileSync, readdirSync, realpathSync } from 'node:fs';
import { join } from 'node:path';
import { fileURLToPath } from 'node:url';
import {
  appendMailLog, deleteStashesForMail, kickMail, listMailRoles, listQueue, mailTtlMs,
  readMail, resolveReadRole, transitionMail,
} from './mail.mjs';
import { parseRoster, findProjectRoot } from './roster.mjs';
import { resolveFromProcAncestry } from './hc.mjs';
import { assertNotInSubcli } from './identity.mjs';
import { formatLang, pickLang, resolveCliLang } from './cli-i18n.mjs';

/** recall/retry 拒绝的在途状态：claimed/sending 可能已有外部副作用，必须人工核实。 */
export const IN_FLIGHT_STATES = new Set(['claimed', 'sending']);

const fail = (error, extra = {}) => ({ ok: false, error, ...extra });

/**
 * 解析处置调用者并套用模式权限：返回 { ok, mode, role, host } 或 { ok:false, error }。
 * 显式 getTerminal / roster / procResolver 供测试注入；生产默认真实 hc 与 /proc。
 */
export async function resolveAdminCaller(root, {
  env = process.env,
  getTerminal,
  roster = null,
  procResolver = resolveFromProcAncestry,
} = {}) {
  let parsed;
  try { parsed = roster ?? parseRoster(root); } catch { return fail('roster_unreadable'); }
  const mode = parsed.mode === 'S' ? 'S' : 'M';
  const allowed = (role) => mode !== 'M' || role === 'leader';
  if (String(env?.HC_TERMINAL_ID ?? '').trim()) {
    const id = resolveReadRole(root, { env, getTerminal, roster: parsed });
    if (!id.ok) return fail(id.error, id.detail ? { detail: id.detail } : {});
    if (!allowed(id.role)) return fail('forbidden_role', { role: id.role, mode });
    return { ok: true, mode, role: id.role, host: false };
  }
  let proc = null;
  try { proc = await procResolver(parsed); } catch { proc = null; }
  if (proc?.role) {
    if (proc.unmapped) return fail('not_in_roster', { role: proc.role });
    if (!allowed(proc.role)) return fail('forbidden_role', { role: proc.role, mode });
    return { ok: true, mode, role: proc.role, host: false, via: 'proc' };
  }
  return { ok: true, mode, role: 'human', host: true };
}

/** 全部未送达信（queue/，含 queued/claimed/sending/escalated）：按信箱 + FIFO 列出，不含正文。 */
export function listUndelivered(root, { now = Date.now() } = {}) {
  const rows = [];
  for (const role of listMailRoles(root)) {
    for (const letter of listQueue(root, role)) {
      rows.push({
        id: letter.id,
        to: role,
        from: letter.from ?? null,
        type: letter.type ?? null,
        system: letter.system === true,
        state: String(letter.state ?? ''),
        hold: letter.holdReason ?? null,
        attempts: Number(letter.attempts) || 0,
        notifiedAt: Number(letter.notifiedAt) || null,
        waitsMs: Math.max(0, now - (Number(letter.ts) || now)),
        targetTerm: letter.targetTerm ?? null,
      });
    }
  }
  return rows;
}

/** 信件 ID → 收件信箱（ID 未含收件人；跨信箱重号时拒绝而不是猜）。 */
export function findLetterRole(root, id) {
  const hits = listMailRoles(root).filter((role) => readMail(root, role, id));
  if (hits.length === 0) return fail('not_found');
  if (hits.length > 1) return fail('ambiguous_id', { roles: hits });
  return { ok: true, role: hits[0] };
}

/**
 * 撤回（逻辑删除）：可处置信 → dead/recalled，保留正文与记录；删除关联暂存；记 mail.log。
 * 已 recalled 的重复调用幂等成功；其它 dead 原因、已读、在途一律拒绝。
 */
export function recallMail(root, role, id, {
  appendLog = appendMailLog,
  kick = kickMail,
  deleteStashes = deleteStashesForMail,
} = {}) {
  const record = readMail(root, role, id);
  if (!record) return fail('not_found');
  const state = String(record.state ?? '');
  if (state === 'delivered') {
    // 088 S22（I-197 / C170 ④）：信已被读走后，【丢弃】仍要能关掉「手动清空」横幅——删除该信关联的
    // manual_clear / card 暂存并返回 ok（带 alreadyRead:true）；信件本身保持 delivered，不转 dead、不记 recalled。
    const stashesDeleted = deleteStashes(root, role, id);
    return { ok: true, alreadyRead: true, record, stashesDeleted };
  }
  if (IN_FLIGHT_STATES.has(state)) return fail('in_flight', { state });
  if (state === 'dead') {
    if (record.deadReason === 'recalled') {
      // 幂等：此前暂存删除可能失败，重试一次并如实报告本次删除数。
      const stashesDeleted = deleteStashes(root, role, id);
      return { ok: true, idempotent: true, record, stashesDeleted };
    }
    return fail('already_dead', { deadReason: record.deadReason ?? null });
  }
  const merged = transitionMail(root, role, id, {
    state: 'dead',
    deadReason: 'recalled',
    holdReason: null,
    escalatedAt: null,
  }, 'dead');
  if (!merged || String(merged.state) !== 'dead') return fail('transition_refused');
  const stashesDeleted = deleteStashes(root, role, id);
  try {
    appendLog(root, role, 'recalled', { from: record.from ?? '', to: role, id, reason: 'dead' });
  } catch (e) {
    return fail('log_failed', { record: merged, stashesDeleted, detail: String(e?.message ?? e).slice(0, 200) });
  }
  try { kick(root, role); } catch { /* 逻辑终结已落盘，kick 失败不改变结果 */ }
  return { ok: true, record: merged, stashesDeleted };
}

/** 重投（不开新死信）：清 hold/通知/卡信计时，attempts 归零并 kick；在途与 dead 拒绝（dead 用 requeue）。 */
export function retryMail(root, role, id, {
  now = Date.now(),
  appendLog = appendMailLog,
  kick = kickMail,
} = {}) {
  const record = readMail(root, role, id);
  if (!record) return fail('not_found');
  const state = String(record.state ?? '');
  if (state === 'delivered') return fail('already_read');
  if (state === 'dead') return fail('dead_use_requeue', { deadReason: record.deadReason ?? null });
  if (IN_FLIGHT_STATES.has(state)) return fail('in_flight', { state });
  const merged = transitionMail(root, role, id, {
    state: 'queued',
    holdReason: null,
    attempts: 0,
    notifiedAt: null,
    notificationId: null,
    holdSince: null,
    escalatedAt: null,
    stuckResetAt: now,
    lastNotifyAttemptAt: null,
  });
  if (!merged) return fail('transition_refused');
  try {
    appendLog(root, role, 'queued', { from: record.from ?? '', to: role, id, reason: 'retry' });
  } catch (e) {
    return fail('log_failed', { record: merged, detail: String(e?.message ?? e).slice(0, 200) });
  }
  try { kick(root, role); } catch { /* ignore */ }
  return { ok: true, record: merged };
}

/** 死信重新入队：清 deadReason/readAt/通知/计时，attempts 归零，重算普通 TTL 并 kick。 */
export function requeueMail(root, role, id, {
  now = Date.now(),
  ttlMs = mailTtlMs(),
  appendLog = appendMailLog,
  kick = kickMail,
} = {}) {
  const record = readMail(root, role, id);
  if (!record) return fail('not_found');
  const state = String(record.state ?? '');
  if (state === 'delivered') return fail('already_read');
  if (state !== 'dead') return fail('not_dead', { state });
  const merged = transitionMail(root, role, id, {
    state: 'queued',
    attempts: 0,
    holdReason: null,
    deliveredAt: null,
    deadReason: null,
    via: null,
    readAt: null,
    notifiedAt: null,
    notificationId: null,
    holdSince: null,
    escalatedAt: null,
    stuckResetAt: now,
    lastNotifyAttemptAt: null,
    expiresAt: Number(now) + Number(ttlMs),
  }, 'queue');
  if (!merged) return fail('transition_refused');
  try {
    appendLog(root, role, 'queued', { from: record.from ?? '', to: role, id, reason: 'requeue' });
  } catch (e) {
    return fail('log_failed', { record: merged, detail: String(e?.message ?? e).slice(0, 200) });
  }
  try { kick(root, role); } catch { /* ignore */ }
  return { ok: true, record: merged };
}

/**
 * 旧信箱暂存盘点（只读）：返回 .stash 内 meta.mailId 属于该信的暂存 ID。
 * 供 recall 报告/测试核对，不参与状态迁移。
 */
export function stashesForMail(root, role, mailId) {
  const dir = join(root, 'work', 'mail', role, '.stash');
  let names = [];
  try { names = readdirSync(dir); } catch { return []; }
  const out = [];
  for (const f of names.sort()) {
    if (!f.endsWith('.json') || f.startsWith('.')) continue;
    try {
      const meta = JSON.parse(readFileSync(join(dir, f), 'utf8'));
      if (String(meta?.mailId ?? '') === String(mailId)) out.push(f.slice(0, -'.json'.length));
    } catch { /* 坏元数据让路 */ }
  }
  return out;
}

// ---------------- CLI ----------------
const IS_ADMIN_CLI = (() => {
  try { return Boolean(process.argv[1]) && realpathSync(process.argv[1]) === fileURLToPath(import.meta.url); }
  catch { return false; }
})();

const USAGE_ZH = '用法：node scripts/mail-admin.mjs <list [--json] | recall <ID> | retry <ID> | requeue <ID>> [--project-root <dir>]';
const USAGE_EN = 'Usage: codinghub mail-admin <list [--json] | recall <ID> | retry <ID> | requeue <ID>> [--project-root <dir>]';

if (IS_ADMIN_CLI) {
  assertNotInSubcli('mail-admin.mjs');
  const { lang } = resolveCliLang({ env: process.env });
  const usageText = pickLang(lang, USAGE_ZH, USAGE_EN);
  const args = process.argv.slice(2);
  const pos = [];
  let projectRoot = null;
  let json = false;
  for (let i = 0; i < args.length; i += 1) {
    const a = args[i];
    if (a === '--help' || a === '-h') { console.log(usageText); process.exit(0); }
    if (a === '--project-root') { projectRoot = args[++i] ?? null; continue; }
    if (a === '--json') { json = true; continue; }
    pos.push(a);
  }
  const [cmd, a1] = pos;
  const root = findProjectRoot(projectRoot);
  if (!root) {
    console.error(pickLang(
      lang,
      '未找到项目根——请传 --project-root <dir>（或设置 CODINGHUB_PROJECT_ROOT）',
      'Project root not found — pass --project-root <dir> (or set CODINGHUB_PROJECT_ROOT)',
    ));
    process.exit(2);
  }
  const caller = await resolveAdminCaller(root);
  if (!caller.ok) {
    const allowedWho = caller.mode === 'S'
      ? pickLang(lang, '本项目 agent / 宿主机 human', 'project agent / host human')
      : pickLang(lang, 'leader / 宿主机 human', 'leader / host human');
    console.error(formatLang(
      lang,
      '✗ 权限拒绝：{err}{role}——处置仅限 {who}',
      '✗ Permission denied: {err}{role} — allowed only for {who}',
      { err: caller.error, role: caller.role ? ` (${caller.role})` : '', who: allowedWho },
    ));
    process.exit(2);
  }
  const fmtWait = (ms) => {
    const s = Math.max(0, Math.round(Number(ms) / 1000));
    return s >= 60 ? `${Math.floor(s / 60)}m${s % 60}s` : `${s}s`;
  };
  if (cmd === 'list') {
    const rows = listUndelivered(root);
    if (json) { console.log(JSON.stringify({ ok: true, caller: caller.role, count: rows.length, letters: rows })); process.exit(0); }
    if (rows.length === 0) { console.log(pickLang(lang, '（没有未送达信件）', '(No undelivered mail)')); process.exit(0); }
    console.log(formatLang(
      lang,
      '== 未送达信件 {n} 封（调用者 {caller}）==',
      '== Undelivered mail: {n} (caller: {caller}) ==',
      { n: rows.length, caller: caller.role },
    ));
    for (const r of rows) {
      console.log(`${r.id}  → ${r.to}  state=${r.state}  hold=${r.hold ?? '-'}  waited=${fmtWait(r.waitsMs)}  attempts=${r.attempts}  from=${r.from ?? '-'}`);
    }
    process.exit(0);
  }
  if (cmd === 'recall' || cmd === 'retry' || cmd === 'requeue') {
    if (!a1) { console.error(usageText); process.exit(2); }
    const found = findLetterRole(root, a1);
    if (!found.ok) {
      const msg = found.error === 'ambiguous_id'
        ? formatLang(lang, '信件 ID 在多个信箱重号（{roles}），拒绝猜测', 'Ambiguous mail ID across multiple mailboxes ({roles}), refusing to guess', { roles: found.roles.join(', ') })
        : formatLang(lang, '未找到信件 {id}', 'Mail not found: {id}', { id: a1 });
      console.error(`✗ ${msg}`);
      process.exit(1);
    }
    const fn = cmd === 'recall' ? recallMail : cmd === 'retry' ? retryMail : requeueMail;
    const r = fn(root, found.role, a1);
    if (!r.ok) {
      console.error(formatLang(
        lang,
        '✗ {cmd} 失败：{err}{st}{dr}',
        '✗ {cmd} failed: {err}{st}{dr}',
        {
          cmd,
          err: r.error,
          st: r.state ? ` (state=${r.state})` : '',
          dr: r.deadReason ? ` (deadReason=${r.deadReason})` : '',
        },
      ));
      process.exit(1);
    }
    if (json) {
      console.log(JSON.stringify({
        ok: true, command: cmd, id: a1, role: found.role,
        state: r.record.state, deadReason: r.record.deadReason ?? null,
        idempotent: r.idempotent === true, stashesDeleted: r.stashesDeleted ?? 0,
      }));
      process.exit(0);
    }
    if (cmd === 'recall') {
      const extra = r.idempotent
        ? pickLang(lang, '，此前已撤回', ', already recalled')
        : formatLang(lang, '；删除暂存 {n} 份', '; deleted {n} stash(es)', { n: r.stashesDeleted });
      console.log(formatLang(
        lang,
        '✓ 已撤回 {id}（{role} → dead/recalled{extra}）',
        '✓ Recalled {id} ({role} → dead/recalled{extra})',
        { id: a1, role: found.role, extra },
      ));
    } else if (cmd === 'retry') {
      console.log(formatLang(
        lang,
        '↻ 已重投 {id}（{role}：hold/通知/计时清零，attempts=0，已唤醒投递员）',
        '↻ Retried {id} ({role}: cleared hold/notify/timers, attempts=0, courier kicked)',
        { id: a1, role: found.role },
      ));
    } else {
      console.log(formatLang(
        lang,
        '↻ 已重新入队 {id}（{role}：dead → queue，新 TTL，已唤醒投递员）',
        '↻ Requeued {id} ({role}: dead → queue, fresh TTL, courier kicked)',
        { id: a1, role: found.role },
      ));
    }
    process.exit(0);
  }
  console.error(usageText);
  process.exit(2);
}
