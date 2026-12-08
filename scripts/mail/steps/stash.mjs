// 邮局步骤层：草稿暂存、还原、核对、清扫与手动标记（阶段 092 S1a 原样迁出）。
import { readFileSync, renameSync, unlinkSync, writeFileSync } from 'node:fs';
import { join } from 'node:path';
import { getMailSpec } from '../../engines.mjs';
import { getInputSpec, isCourierNotifyResidue, isPlaceholder } from '../../input/lib.mjs';
import { appendMailLog, createStash, listMailRoles } from '../../mail.mjs';
import { parseRoster } from '../../roster.mjs';
import { assertWritableRoot } from '../../test-guard.mjs';
import {
  RESTORE_VERIFY_WINDOW_MS, STASH_DELETE_AGE_MS, STASH_DELETE_COPIED_MS, STASH_STATE_PENDING_VERIFY,
  paneTerm, readdirSyncSafe,
} from '../constants.mjs';
import { isConfirmedIdleStatus, isTerminalCircuitOpen, rotatingStateSafe, safeGetAsync } from './identity.mjs';
import { historyHasCompleteUserBlock, normalizeText, pasteDraftVerified, readHistory, readScreenPair } from './screen.mjs';


// ---------- 暂存（.stash/<term>-<ts>-<id>.md 0600 + 同名 .json 元数据） ----------

function stashDir(root, role) {
  return join(root, 'work', 'mail', role, '.stash');
}

/** 草稿落盘（先写盘后清空铁律）：createStash 0600；任何失败返回 null（ABORT stash_failed）。
 *  engine 一并落盘（080 C097）：目标窗格崩溃恢复/清扫按暂存自身目标读屏，不退回 roster 默认窗格。 */
function stashDraft(ctx, role, term, text, mailId, engine = null, { confirmedDraft = undefined } = {}) {
  try {
    return createStash(ctx.root, role, {
      term, text, state: 'stashed', mailId: mailId ?? null, engine, now: ctx.now(),
      ...(confirmedDraft !== undefined ? { confirmedDraft } : {}),
    });
  } catch { return null; }
}

/**
 * 暂存所属窗格（080 C097）：meta.term 可能是 name 或 address；meta.term 与 roster 原值/已解析值相同
 * 时直接复用（不新增 get）；不同则按它自己解析；解析失败保留原值——绝不回退 roster 窗格错贴草稿。
 */
async function stashPaneTermAsync(ctx, stash, { fallback, rosterRaw }) {
  const raw = String(stash?.meta?.term ?? '').trim();
  if (!raw) return fallback;
  if (raw === rosterRaw || raw === fallback) return fallback;
  if (isTerminalCircuitOpen(ctx, raw)) return raw;
  const g = await safeGetAsync(ctx, raw);
  if (g && !g.error && g.state === 'live') return paneTerm(g, raw);
  return raw;
}

const stashEngine = (stash, fallback) => (stash?.meta?.engine ? String(stash.meta.engine) : fallback);

/** 目标 raw（name 或 address）→ 真实地址；get 失败时按原文比较（fail-safe 不猜改道）。 */
async function resolvePaneAddressAsync(ctx, raw) {
  const t = String(raw ?? '').trim();
  if (!t) return null;
  const g = await safeGetAsync(ctx, t);
  return g && !g.error ? paneTerm(g, t) : t;
}

/**
 * I-130：信件是否属于该窗格（manualSend 按目标取信）。
 * legacy 无目标信只归 roster 默认窗格；只有引擎目标时同样归默认窗格；
 * 目标引擎不匹配一律不投（避免把目标信贴进另一个引擎的窗格）。
 */
async function letterBelongsToPaneAsync(ctx, letter, { pane, engine, rosterPane }) {
  const targetEngine = String(letter?.targetEngine ?? '').trim();
  if (targetEngine && targetEngine !== String(engine ?? '')) return false;
  const targetTerm = String(letter?.targetTerm ?? '').trim();
  if (!targetTerm) return String(pane) === String(rosterPane);
  return (await resolvePaneAddressAsync(ctx, targetTerm)) === String(pane);
}

/** I-130：暂存是否属于该窗格；legacy 无 term 只归 roster 默认窗格，绝不把默认草稿贴到另一窗格。 */
async function stashBelongsToPaneAsync(ctx, stash, { pane, engine, rosterPane }) {
  const stashEngineName = String(stash?.meta?.engine ?? '').trim();
  if (stashEngineName && stashEngineName !== String(engine ?? '')) return false;
  const raw = String(stash?.meta?.term ?? '').trim();
  if (!raw) return String(pane) === String(rosterPane);
  return (await resolvePaneAddressAsync(ctx, raw)) === String(pane);
}

/**
 * C116-G3 / C117-reply：异常/恢复/手动收尾路径绝不删除未确认占位暂存（confirmedDraft !== true，
 * 含 false 与 undefined）。匹配占位表的未确认暂存一律保留并转 card(unconfirmed_placeholder)，
 * 不自动贴回也不删除（24h 清扫兜底）；confirmedDraft === true 或非占位暂存照常进入恢复。
 */
function preserveUnconfirmedPlaceholderStashes(ctx, role, engine, stashes) {
  if (!Array.isArray(stashes) || stashes.length === 0) return { restorable: [], carded: [] };
  const restorable = [];
  const carded = [];
  for (const s of stashes) {
    const confirmed = s?.confirmedDraft === true || s?.meta?.confirmedDraft === true;
    let placeholder = false;
    if (!confirmed) {
      const sEngine = String(s?.engine ?? s?.meta?.engine ?? engine ?? '');
      try { placeholder = isPlaceholder(s.text, getInputSpec(sEngine)); } catch { placeholder = false; }
    }
    if (confirmed || !placeholder) {
      restorable.push(s);
      continue;
    }
    updateStashMeta(ctx.root, role, s.stashId, { state: 'card' });
    appendMailLog(ctx.root, role, 'card', { to: role, id: s.stashId, reason: 'unconfirmed_placeholder' });
    carded.push(s.stashId);
  }
  return { restorable, carded };
}

/** 读一个暂存：{ meta, text, mdPath, jsonPath } 或 null。 */
function readStash(root, role, stashId) {
  const jsonPath = join(stashDir(root, role), `${stashId}.json`);
  const mdPath = join(stashDir(root, role), `${stashId}.md`);
  try {
    const meta = JSON.parse(readFileSync(jsonPath, 'utf8'));
    const text = readFileSync(mdPath, 'utf8');
    return { meta, text, mdPath, jsonPath, role, stashId };
  } catch { return null; }
}

function listStashes(root, role) {
  const out = [];
  for (const f of readdirSyncSafe(stashDir(root, role))) {
    if (!f.endsWith('.json') || f.startsWith('.')) continue;
    const s = readStash(root, role, f.slice(0, -'.json'.length));
    if (s) out.push(s);
  }
  return out;
}

/** 暂存元数据补丁（tmp + rename 原子覆盖，保持 0600）。 */
function updateStashMeta(root, role, stashId, patch) {
  assertWritableRoot(root, 'mail.stash');
  const s = readStash(root, role, stashId);
  if (!s) return false;
  const tmp = `${s.jsonPath}.tmp-${process.pid}-${Math.random().toString(36).slice(2, 8)}`;
  try {
    writeFileSync(tmp, `${JSON.stringify({ ...s.meta, ...patch, stashId, v: 1 }, null, 2)}\n`, { encoding: 'utf8', mode: 0o600 });
    renameSync(tmp, s.jsonPath);
    return true;
  } catch {
    try { unlinkSync(tmp); } catch { /* ignore */ }
    return false;
  }
}

/** 删除暂存两件套（md+json；ENOENT 忽略）。 */
function deleteStashFiles(root, role, stashId) {
  assertWritableRoot(root, 'mail.stash');
  for (const suffix of ['.md', '.json']) {
    try { unlinkSync(join(stashDir(root, role), `${stashId}${suffix}`)); } catch { /* 已不存在 */ }
  }
}

/**
 * ABORT 已清空未投出的紧急贴回：未确认占位先经 preserveUnconfirmedPlaceholderStashes 转 card（绝不删），
 * 其余已确认/非占位草稿在输入框 ready → actionPaste 全文核验；
 * exact 删暂存，折叠保留（restore_ok fold_keep），否则暂存置 pending_restore。
 */
async function emergencyRestore(ctx, role, term, engine, stashes) {
  const { restorable } = preserveUnconfirmedPlaceholderStashes(ctx, role, engine, stashes);
  if (restorable.length === 0) return;
  const joined = restorable.map((s) => s.text).join('\n');
  const pr = await pasteDraftVerified(ctx, term, engine, joined);
  if (pr.ok && pr.verifiedVia === 'exact') {
    for (const s of restorable) {
      deleteStashFiles(ctx.root, role, s.stashId);
      appendMailLog(ctx.root, role, 'stash_deleted', { to: role, id: s.stashId, reason: 'abort_restored' });
    }
    return;
  }
  if (pr.ok && pr.verifiedVia === 'collapsed') {
    for (const s of restorable) appendMailLog(ctx.root, role, 'restore_ok', { to: role, id: s.stashId, reason: 'abort_fold_keep' });
    return;
  }
  for (const s of restorable) updateStashMeta(ctx.root, role, s.stashId, { state: 'pending_restore' });
}

/**
 * C4b：plain-only 屏面无法区分「幽灵建议文字」与人类草稿的引擎——配置能力推导（不是引擎名）：
 * 框体以 rule 收尾且占位提示含 `try ...` 建议句的引擎，无代理输入证据时不得贴回。
 */
function plainDraftNeedsProxyEvidence(engine) {
  const spec = getInputSpec(engine);
  if (spec?.body?.end !== 'rule') return false;
  const patterns = Array.isArray(spec?.placeholder?.patterns) ? spec.placeholder.patterns : [];
  return patterns.some((pattern) => /\btry\b/i.test(String(pattern)));
}

/**
 * RESTORE（D3 投递成功路径）：仅当「确认人真打过字」（gate 见过非 automatic input/keys/insert，
 * 或 SNAPSHOT 判定 typed draft）才贴回；纯文本无代理证据的引擎 → 不贴回转 CARD。
 * 未确认占位（confirmedDraft !== true）经 preserveUnconfirmedPlaceholderStashes 转 card 不删不贴。
 * 贴回统一走 actionPaste：已知全文 + 粘贴前锚点全等核验；折叠只认 engines.json 实测规则
 * （verifiedVia=collapsed → fold_keep 保留暂存）。失败按确认状态决定 pending_verify 或 CARD，
 * 任何不确定都不删暂存。多暂存按序合并贴回、整体判定。
 */
async function restoreStashes(ctx, role, term, engine, spec, stashes, { lockStartMs, evidenceStartMs = null }) {
  const { restorable, carded } = preserveUnconfirmedPlaceholderStashes(ctx, role, engine, stashes);
  if (restorable.length === 0) return { restorable: [], carded };
  const joined = restorable.map((s) => s.text).join('\n');
  const evidenceSinceMs = Number(evidenceStartMs) > 0 ? Number(evidenceStartMs) : lockStartMs;
  const proxyEvidence = typeof ctx.gate.sawTypedInput === 'function' && ctx.gate.sawTypedInput(term, Math.max(1, ctx.now() - evidenceSinceMs));
  const mode = restorable[0]?.mode === 'styled' ? 'styled' : 'plain';
  // 081 S5：新定位器只有纯文本，typed=true 仅表示「屏上确有草稿」，不再等价于样式证据；
  // plain 屏面无法区分「幽灵建议文字」与人类草稿的引擎，恢复仍只认代理 sawTypedInput（保住 C4b 安全反例）。
  if (!proxyEvidence && mode === 'plain' && plainDraftNeedsProxyEvidence(engine)) {
    for (const s of restorable) {
      updateStashMeta(ctx.root, role, s.stashId, { state: 'card' });
      appendMailLog(ctx.root, role, 'card', { to: role, id: s.stashId, reason: `${String(engine ?? '')}_plain_no_evidence` });
    }
    return { restorable: restorable.map((s) => s.stashId), carded };
  }
  const pr = await pasteDraftVerified(ctx, term, engine, joined);
  if (pr.ok) {
    if (pr.verifiedVia === 'collapsed') {
      for (const s of restorable) appendMailLog(ctx.root, role, 'restore_ok', { to: role, id: s.stashId, reason: 'fold_keep' });
      return { restorable: restorable.map((s) => s.stashId), carded };
    }
    for (const s of restorable) {
      deleteStashFiles(ctx.root, role, s.stashId);
      appendMailLog(ctx.root, role, 'stash_deleted', { to: role, id: s.stashId, reason: 'restored' });
    }
    return { restorable: restorable.map((s) => s.stashId), carded };
  }
  // 粘贴原语本身失败（未证明框内内容）→ 保留唯一副本待恢复
  if (pr.reason === 'paste_failed') {
    for (const s of restorable) {
      updateStashMeta(ctx.root, role, s.stashId, { state: 'pending_restore' });
      appendMailLog(ctx.root, role, 'restore_fail', { to: role, id: s.stashId, reason: 'paste_failed' });
    }
    return { restorable: restorable.map((s) => s.stashId), carded };
  }
  const g = await safeGetAsync(ctx, term);
  const statusState = String(g?.status?.state ?? '');
  const activeRound = statusState === 'working' || statusState === 'starting';
  const confirmedIdle = isConfirmedIdleStatus(g);
  // 回合未结束/状态未知：未确认 idle → pending_verify（保留副本，后续 sweep 核对）。
  // 已确认 idle 的读失败/不一致才落 CARD（verify_read_failed / mismatch）。
  if (!confirmedIdle || activeRound) {
    const verifyUntil = ctx.now() + RESTORE_VERIFY_WINDOW_MS;
    for (const s of restorable) {
      updateStashMeta(ctx.root, role, s.stashId, {
        state: STASH_STATE_PENDING_VERIFY,
        restoreVerifyUntil: verifyUntil,
        restoreVerifyText: joined,
      });
      appendMailLog(ctx.root, role, 'restore_ok', { to: role, id: s.stashId, reason: 'pending_verify' });
    }
    return { restorable: restorable.map((s) => s.stashId), carded };
  }
  // 已确认 idle 仍不一致：只有读屏错误才算 verify_read_failed，其余为 mismatch；绝不删副本。
  const reason = pr.reason === 'read_failed' || pr.reason === 'read_incomplete' ? 'verify_read_failed' : 'mismatch';
  for (const s of restorable) {
    updateStashMeta(ctx.root, role, s.stashId, { state: 'card' });
    appendMailLog(ctx.root, role, 'card', { to: role, id: s.stashId, reason });
  }
  return { restorable: restorable.map((s) => s.stashId), carded };
}

// ---------- 暂存删除信号清扫 sweepStashes ----------

/**
 * 暂存删除信号（每轮清扫，任一成立即删并记 stash_deleted）：
 * 1) 读屏输入框内容与暂存一致（规范化后相等）；2) `hc read --lines 400` 输入框之上历史出现与暂存
 * 一致的文本块（视为已发出）；3) human 点【复制】后满 10 分钟；4) 创建满 24 小时。
 */
export async function sweepStashes(ctx) {
  const root = ctx.root;
  if (!root) return { skipped: 'no_root', deleted: [] };
  const deleted = [];
  let roster = null;
  try { roster = parseRoster(root); } catch { roster = null; }
  for (const role of listMailRoles(root)) {
    const stashes = listStashes(root, role);
    if (stashes.length === 0) continue; // 无工作不解析地址（保护 079 get 序号）
    const member = roster?.members.find((m) => m.role === role) ?? null;
    let term = member?.hcTerm && member.hcTerm !== '—' ? member.hcTerm : null;
    const engine = String(member?.engine ?? '');
    let roleLabels = {};
    if (term && !isTerminalCircuitOpen(ctx, term)) {
      const g = await safeGetAsync(ctx, term);
      if (g && !g.error) {
        roleLabels = g.labels ?? {};
        term = paneTerm(g, term);
      }
    }
    for (const s of stashes) {
      // G2：manual_clear 暂存不参加 sweep 的任何删除判定；保留到 human 点按钮、投递并贴回核对。
      if (s.meta?.state === 'manual_clear') continue;
      // C154 二.2：正常重生中冻结 rotate 暂缓暂存的清扫判定（不删不 card；复用上面同一次 hc get 的标签）。
      if (s.meta?.deferredBy === 'rotate' && rotatingStateSafe(root, role, roleLabels) === 'rotating') continue;
      // 080 C097：按暂存自身目标核对——目标 t6x 的暂存绝不拿 roster 窗格判误删/误 card。
      const sTerm = await stashPaneTermAsync(ctx, s, { fallback: term, rosterRaw: member?.hcTerm ?? '' });
      const sEngine = stashEngine(s, engine);
      if (s.meta?.state === STASH_STATE_PENDING_VERIFY) {
        const verified = await verifyPendingStash(ctx, { role, term: sTerm, engine: sEngine, stash: s });
        if (verified === 'restored') {
          deleteStashFiles(root, role, s.stashId);
          appendMailLog(root, role, 'stash_deleted', { to: role, id: s.stashId, reason: 'restored' });
          deleted.push({ role, stashId: s.stashId, reason: 'restored' });
        }
        continue;
      }
      const reason = await stashDeleteSignal(ctx, { role, term: sTerm, engine: sEngine, stash: s });
      if (!reason) continue;
      deleteStashFiles(root, role, s.stashId);
      appendMailLog(root, role, 'stash_deleted', { to: role, id: s.stashId, reason });
      deleted.push({ role, stashId: s.stashId, reason });
    }
  }
  return { deleted };
}

/**
 * F1：pending_verify 暂存核对（不重新贴回，避免重复输入）：
 * 输入框 draft 全等或历史完整用户块全等 → restored；目标 working/covered 且未过期 → 继续等；
 * 回到 idle 仍不一致 → CARD mismatch/verify_read_failed；超过 restoreVerifyUntil → CARD verify_timeout。
 * 任何 CARD 路径均保留暂存两件套（至少一份副本前绝不删除）。
 */
async function verifyPendingStash(ctx, { role, term, engine, stash }) {
  const text = String(stash.meta?.restoreVerifyText ?? stash.text ?? '');
  const confirmedDraft = stash.meta?.confirmedDraft === true;
  if (!term) {
    updateStashMeta(ctx.root, role, stash.stashId, { state: 'card' });
    appendMailLog(ctx.root, role, 'card', { to: role, id: stash.stashId, reason: 'no_term' });
    return null;
  }
  if (isTerminalCircuitOpen(ctx, term)) return null;
  const scr = await readScreenPair(ctx, term, engine);
  if (scr.error === 'circuit_open' || isTerminalCircuitOpen(ctx, term)) return null;
  if (
    !scr.error
    && (scr.rec.state === 'draft' || (scr.rec.state === 'placeholder' && confirmedDraft))
    && normalizeText(scr.rec.draftText) === normalizeText(text)
  ) return 'restored';
  const inputKnown = !scr.error && ['ready', 'draft', 'placeholder'].includes(scr.rec.state);
  const history = inputKnown ? await readHistory(ctx, term) : null;
  if (typeof history === 'string' && historyHasCompleteUserBlock(history, engine, text)) return 'restored';
  const until = Number(stash.meta?.restoreVerifyUntil ?? 0);
  if (Number.isFinite(until) && until > 0 && ctx.now() >= until) {
    updateStashMeta(ctx.root, role, stash.stashId, { state: 'card' });
    appendMailLog(ctx.root, role, 'card', { to: role, id: stash.stashId, reason: 'verify_timeout' });
    return null;
  }
  const g = await safeGetAsync(ctx, term);
  const recState = scr.error ? '' : String(scr.rec?.state ?? '');
  // G1：只有确认 idle/done 才允许「idle 后不一致 → CARD」；status 空/未知、get 失败、working/starting、covered
  // 都继续 pending；已知确认 idle 的 read error → CARD verify_read_failed。
  if (!isConfirmedIdleStatus(g) || recState === 'covered') return null;
  updateStashMeta(ctx.root, role, stash.stashId, { state: 'card' });
  appendMailLog(ctx.root, role, 'card', { to: role, id: stash.stashId, reason: scr.error ? 'verify_read_failed' : 'mismatch' });
  return null;
}

async function stashDeleteSignal(ctx, { term, engine, stash }) {
  const nowMs = ctx.now();
  const meta = stash.meta ?? {};
  const confirmedDraft = meta.confirmedDraft === true;
  if (meta.copiedAt != null && nowMs - Number(meta.copiedAt) >= STASH_DELETE_COPIED_MS) return 'copied_10min';
  if (meta.createdAt != null && nowMs - Number(meta.createdAt) >= STASH_DELETE_AGE_MS) return 'age_24h';
  if (!term || isTerminalCircuitOpen(ctx, term)) return null;
  const scr = await readScreenPair(ctx, term, engine);
  if (!scr.error) {
    if (
      (scr.rec.state === 'draft' || (scr.rec.state === 'placeholder' && confirmedDraft))
      && normalizeText(scr.rec.draftText) === normalizeText(stash.text)
    ) return 'screen_match';
    // G3：只有当前输入框可正向识别（ready/draft/placeholder）才允许历史发送信号；gone/unknown/读错误一律保留暂存。
    if (!['ready', 'draft', 'placeholder'].includes(scr.rec.state)) return null;
    const history = await readHistory(ctx, term);
    if (typeof history === 'string' && historyHasCompleteUserBlock(history, engine, stash.text)) return 'history_match';
  }
  return null;
}

/** manualSend 收尾：贴回本窗格的 manual_clear 暂存（未确认占位转 card 不删不贴；其余比对相等删 / 折叠保留 / 否则 card）。 */
export async function restoreManualClearStash(ctx, role, term, engine, rosterPane = null) {
  const spec = getMailSpec(engine);
  const stashes = [];
  for (const s of listStashes(ctx.root, role)) {
    if (s.meta?.state !== 'manual_clear') continue;
    if (!(await stashBelongsToPaneAsync(ctx, s, { pane: term, engine, rosterPane }))) continue;
    // 088 S22（I-197 / C170 ④）：【投递信件】无待投信时的贴回路径——暂存若是我们自己的邮局通知
    //（窄窗折行 / 截断残留，第③项同一识别规则），直接删除不贴回，否则会把旧通知当草稿往框里再贴一遍。
    if (isCourierNotifyResidue(s.text)) {
      deleteStashFiles(ctx.root, role, s.stashId);
      appendMailLog(ctx.root, role, 'stash_deleted', { to: role, id: s.stashId, reason: 'courier_notify_residue' });
      continue;
    }
    stashes.push({
      stashId: s.stashId,
      text: s.text,
      typed: true,
      mode: 'plain',
      confirmedDraft: s.meta?.confirmedDraft === true,
      meta: s.meta,
    });
  }
  const res = await restoreStashes(ctx, role, term, engine, spec, stashes, { lockStartMs: ctx.now() });
  return res.restorable;
}

/**
 * 【复制】按钮回执（S6 调用）：给暂存元数据打 copiedAt（0600 保持）；满 10 分钟后由 sweepStashes 删除。
 */
export function markCopied(ctx, stashId) {
  const root = ctx.root;
  if (!root) return { ok: false, error: 'no_root' };
  const id = String(stashId ?? '');
  for (const role of listMailRoles(root)) {
    const s = readStash(root, role, id);
    if (!s) continue;
    if (updateStashMeta(root, role, id, { copiedAt: ctx.now() })) return { ok: true, role, stashId: id };
    return { ok: false, error: 'meta_write_failed' };
  }
  return { ok: false, error: 'not_found' };
}

export { stashDir, stashDraft, stashPaneTermAsync, stashEngine, resolvePaneAddressAsync, letterBelongsToPaneAsync, stashBelongsToPaneAsync, preserveUnconfirmedPlaceholderStashes, readStash, listStashes, updateStashMeta, deleteStashFiles, emergencyRestore, restoreStashes };
