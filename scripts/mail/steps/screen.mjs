// 邮局步骤层：读屏、历史检查、文本归一化、清框/粘贴/提交与稳态等待封装（阶段 092 S1a 原样迁出）。
// 继续复用 scripts/input/*（herdr plain 读屏），不引入 Ovis/样式屏。
import { stripAnsi } from '../../hc.mjs';
import { loadEngines } from '../../engines.mjs';
import { actionClear, actionLocate, actionPaste, buildPromptRegex, getInputSpec } from '../../input/lib.mjs';
import { courierAbort } from '../constants.mjs';
import { isTerminalCircuitOpen, runHcAsync } from './identity.mjs';


/**
 * 读屏（081 S5 + F1）：plain 取 `hc read --json`，随后交给 `scripts/input` 的 actionLocate 定位。
 * 不再走 Ovis/样式屏（input-row 的 pane.read）。保留旧 { plain, ansi, rec } 返回形状，
 * rec.state 允许 ready / draft / placeholder / unknown / gone；
 * placeholder 保留候选正文供先暂存再清场确认，typed 恒 false（清场删得掉才确认真草稿）。
 * hold / ambiguous / read incomplete 一律不可识别（error 或 unknown），调用方按 no_input_box fail closed。
 */
export async function readScreenPair(ctx, term, engine) {
  if (isTerminalCircuitOpen(ctx, term)) {
    return { error: 'circuit_open', plain: '', ansi: null, rec: { state: 'unknown', draftText: '', typed: false, mode: 'plain' }, why: 'circuit_open' };
  }
  const deps = makeInputDeps(ctx);
  const loc = await actionLocate({ term: String(term ?? ''), engine: String(engine ?? ''), deps });
  if (!loc.ok) {
    const effTerm = deps.resolvedTerm() || term;
    if (loc.reason === 'circuit_open' || deps.hitCircuitOpen() || isTerminalCircuitOpen(ctx, effTerm)) {
      return { error: 'circuit_open', plain: '', ansi: null, rec: { state: 'unknown', draftText: '', typed: false, mode: 'plain' }, why: 'circuit_open' };
    }
    if (loc.reason === 'read_failed') return { error: 'read_failed' };
    const state = ['terminal_absent', 'terminal_not_live'].includes(String(loc.reason)) ? 'gone' : 'unknown';
    return { plain: '', ansi: null, rec: { state, draftText: '', typed: false, mode: 'plain' }, why: String(loc.reason ?? '') };
  }
  const state = loc.state;
  const draftText = state === 'draft' || state === 'placeholder' ? String(loc.text ?? '') : '';
  return { plain: loc.text ?? '', ansi: null, rec: { state, draftText, typed: state === 'draft', mode: 'plain' } };
}

/** 输入小件的传输注入：全部走 ctx（假 hc / 假贴回 / 可控时钟），绝不触真实终端。 */
function makeInputDeps(ctx, { paste = null } = {}) {
  let resolvedAddr = null;
  let hitCircuitOpen = false;
  const wrapPaste = paste ?? ((term, text) => ctx.paste(term, text));
  return {
    resolvedTerm: () => resolvedAddr,
    hitCircuitOpen: () => hitCircuitOpen,
    get: async (term) => {
      const g = await rawGetAsync(ctx, term);
      if (g?.circuitOpen) {
        hitCircuitOpen = true;
        return g;
      }
      if (g && !g.error && g.address) {
        resolvedAddr = String(g.address).trim();
        if (isTerminalCircuitOpen(ctx, resolvedAddr)) {
          hitCircuitOpen = true;
          return { error: 'circuit_open', circuitOpen: true };
        }
      }
      return g;
    },
    read: async (term) => {
      const target = resolvedAddr || term;
      const r = await readPlainTextAsync(ctx, target);
      if (r?.circuitOpen || isTerminalCircuitOpen(ctx, target)) hitCircuitOpen = true;
      return r;
    },
    keys: async (term, list) => {
      const target = resolvedAddr || term;
      const r = await sendKeysVia(ctx, target, list);
      if (r?.circuitOpen || isTerminalCircuitOpen(ctx, target)) hitCircuitOpen = true;
      return r;
    },
    paste: (term, text) => wrapPaste(resolvedAddr || term, text),
    sleep: (ms) => ctx.sleep(ms),
    now: () => ctx.now(),
  };
}

/** hc get 原样 JSON（保留顶层 turn；actionSubmit 需要 turn 证据）。 */
async function rawGetAsync(ctx, term) {
  try {
    const r = await runHcAsync(ctx, ['get', String(term ?? '')], 15_000);
    if (r?.circuitOpen) return { error: 'circuit_open', circuitOpen: true };
    if (!r || r.error || r.status !== 0) return { error: String(r?.err || r?.error || 'hc get 失败') };
    const j = JSON.parse(r.out);
    if (j?.error) return { error: String(j.error.message ?? 'hc get 错误') };
    return j;
  } catch (e) {
    return { error: String(e?.message ?? e) };
  }
}

/** 纯文本读屏（保留 complete/how/why 供 fail-safe）。 */
async function readPlainTextAsync(ctx, term) {
  try {
    const r = await runHcAsync(ctx, ['read', String(term ?? ''), '--json'], 10_000);
    if (r?.circuitOpen) return { error: 'circuit_open', circuitOpen: true };
    if (!r || r.error || r.status !== 0) return { error: 'read_failed' };
    try {
      const j = JSON.parse(r.out);
      if (j?.error) return { error: 'read_failed' };
      return {
        text: typeof j?.text === 'string' ? j.text : String(r.out ?? ''),
        complete: j?.complete !== false,
        how: j?.how ?? null,
        why: j?.why ?? null,
      };
    } catch {
      return { text: String(r.out ?? ''), complete: true, how: null, why: null };
    }
  } catch {
    return { error: 'read_failed' };
  }
}

/** hc keys（非零退出也算失败；清空/提交不得把「键未发出」当成功）。 */
async function sendKeysVia(ctx, term, list) {
  const keys = (Array.isArray(list) ? list : []).map(String).filter(Boolean);
  if (keys.length === 0) return { status: 0, error: null };
  try {
    const r = await runHcAsync(ctx, ['keys', String(term), ...keys], 15_000);
    if (r?.circuitOpen) return { status: 1, error: 'circuit_open', circuitOpen: true };
    if (!r || r.error) return { status: Number(r?.status) || 1, error: String(r?.error ?? 'hc keys 失败') };
    return { status: r.status, error: r.status === 0 ? null : `hc keys 退出 ${r.status}` };
  } catch (e) {
    return { status: 1, error: String(e?.message ?? e) };
  }
}

/** 读「屏 + 上方 400 行历史」（查屏去重 / 暂存删除信号）：失败返回 null。 */
export async function readHistory(ctx, term) {
  try {
    const r = await runHcAsync(ctx, ['read', String(term ?? ''), '--lines', '400', '--json'], 10_000);
    if (!r || r.error || r.status !== 0) return null;
    try {
      const j = JSON.parse(r.out);
      if (j?.error) return null;
      return typeof j?.text === 'string' ? j.text : String(r.out ?? '');
    } catch { return String(r.out ?? ''); }
  } catch { return null; }
}

/**
 * P0（081 S5 复审）：`hc read --lines 400` 把当前输入框也算在文本里。新投递链先贴后按 Enter，
 * 未提交的信正文（首行带 〔信件 <id>〕）会停在 composer 里；若整屏 includes 会把「还在框里」
 * 误判 delivered 而丢信。marker 证据只取最后一条输入行**上方**的历史；找不到输入行则 fail closed。
 */
export function historyMarkerAboveComposer(historyText, engine, marker) {
  const text = stripAnsi(String(historyText ?? ''));
  if (!text.includes(marker)) return false;
  const promptRe = buildPromptRegex(getInputSpec(engine));
  if (!promptRe) return false;
  const lines = text.split('\n');
  let inputIdx = -1;
  for (let i = lines.length - 1; i >= 0; i -= 1) {
    if (promptRe.test(lines[i])) { inputIdx = i; break; }
  }
  if (inputIdx < 0) return false;
  return lines.slice(0, inputIdx).some((line) => line.includes(marker));
}

/**
 * C105 B1：仅靠「最后一条 prompt 上方」仍会被正文里的 `   > quoted` 骗到——那一行会被当成新的
 * 输入行，真正的 marker 行反而落进“历史”。因此交付证据必须同时满足：
 * 1) 当前普通屏读取成功（不是失败/incomplete），2) 当前屏不含该 marker（信确实已离开输入框），
 * 3) `--lines` 历史在最后一条 prompt 上方含 marker。任何一项不成立都 fail closed。
 */
export function historyMarkerOutsideScreen(historyText, screenText, engine, marker) {
  if (typeof screenText !== 'string') return false;
  if (String(screenText).includes(marker)) return false;
  return historyMarkerAboveComposer(historyText, engine, marker);
}

/** RESTORE 比对规范化（D3）：逐行 trimEnd → 合并连续空白 → trim。 */
export function normalizeText(s) {
  return String(s ?? '')
    .split('\n')
    .map((line) => line.replace(/[ \t]+$/, ''))
    .join('\n')
    .replace(/\s+/g, ' ')
    .trim();
}

/**
 * 080 F2（C097）：锁前稳定比较用的原文视图——只去 CR 与行尾渲染空白，**保留内部空白**。
 * `a b` → `a  b` 这类内部空白变化必须视为变化（旧实现复用 normalizeText 折叠空白而看不到）；
 * 贴回核对/暂存删除信号仍用 normalizeText，不放宽。
 */
export function stableText(s) {
  return String(s ?? '')
    .replace(/\r/g, '')
    .split('\n')
    .map((line) => line.replace(/[ \t]+$/, ''))
    .join('\n');
}

/**
 * F3：历史「已发送」判定——只看输入框上方按空行分隔的完整用户消息块，块规范化后必须与暂存全文全等。
 * 当前输入行整体剔除；助理引用块/部分重合块/仅含子串的行都不算（宁可 CARD，不误删唯一副本）。
 * 找不到可识别输入行时不判 history_match（安全方向）。
 * C088-review-2 A + C090 G3：`>` / `│ >` 既可能是用户提示符也可能是 Markdown blockquote；
 * `❯` 类装饰提示符也会被助理示例引用。无法可靠区分角色 → 只为配置了独占用户提示符字形
 * （`›`）的引擎保留 history_match；其余引擎一律禁用（安全 false-negative）。
 * 字形完全从 `[engine.input.prompt].glyphs` 推导，零引擎名字面量。
 */
function collectHistoryMatchEngines() {
  const out = new Set();
  try {
    for (const id of Object.keys(loadEngines().engines ?? {})) {
      const glyphs = getInputSpec(id)?.prompt?.glyphs;
      if (Array.isArray(glyphs) && glyphs.includes('›')) out.add(id);
    }
  } catch { /* 配置不可读：禁用 history_match（安全方向） */ }
  return out;
}

export const HISTORY_MATCH_ENGINES = collectHistoryMatchEngines();

export function historyHasCompleteUserBlock(historyText, engine, stashText) {
  const want = normalizeText(stashText);
  if (!want) return false;
  const engineId = String(engine ?? '');
  if (!HISTORY_MATCH_ENGINES.has(engineId)) return false;
  const promptRe = buildPromptRegex(getInputSpec(engineId));
  if (!promptRe) return false;
  const lines = stripAnsi(String(historyText ?? '')).split('\n');
  let inputIdx = -1;
  for (let i = lines.length - 1; i >= 0; i--) {
    if (promptRe.test(lines[i])) { inputIdx = i; break; }
  }
  if (inputIdx <= 0) return false;
  const blocks = [];
  let cur = [];
  for (const line of lines.slice(0, inputIdx)) {
    if (line.trim() === '') {
      if (cur.length > 0) { blocks.push(cur.join('\n')); cur = []; }
    } else {
      cur.push(line);
    }
  }
  if (cur.length > 0) blocks.push(cur.join('\n'));
  // 只认目标引擎真实用户消息块：首行必须是用户提示符；剥离提示符后全文全等。
  // 助理块（●/↳/✻ 等）没有用户提示符，即使全文相同也绝不命中。
  return blocks.some((block) => {
    const blockLines = block.split('\n');
    const first = blockLines[0] ?? '';
    if (!promptRe.test(first)) return false;
    const stripped = [first.replace(promptRe, ''), ...blockLines.slice(1)].join('\n');
    return normalizeText(stripped) === want;
  });
}

async function waitWithRenew(ctx, totalMs, renew, chunkMs) {
  let waited = 0;
  while (waited < totalMs) {
    const step = Math.min(chunkMs, totalMs - waited);
    await ctx.sleep(step);
    waited += step;
    await renew();
  }
}

/**
 * CLEAR（081 S5）：改调 `scripts/input` 的 actionClear（配置的 moveToEnd+keys，跑满 maxRounds 后复读）。

/**
 * CLEAR（081 S5）：改调 `scripts/input` 的 actionClear（配置的 moveToEnd+keys，跑满 maxRounds 后复读）。
 * 仍非空 → ABORT(manual_clear=CLEAR_FAILED)；读屏/终端失败 → terminal_absent；不可识别 → no_input_box。
 * 占位被丢弃（placeholderDropped）同样视为已清空；占位不是草稿。
 */
async function clearInput(ctx, term, engine, { renew }) {
  const deps = makeInputDeps(ctx);
  const r = await actionClear({ term: String(term), engine: String(engine), deps });
  await renew();
  if (r.ok && r.placeholderDropped === true) return 'placeholder_dropped';
  if (r.ok) return 'cleared';
  if (r.reason === 'circuit_open' || deps.hitCircuitOpen() || isTerminalCircuitOpen(ctx, deps.resolvedTerm() || term)) throw courierAbort('circuit_open');
  if (r.reason === 'read_failed' || r.reason === 'terminal_absent') throw courierAbort('terminal_absent');
  if (r.reason === 'clear_failed') throw courierAbort('manual_clear'); // CLEAR_FAILED
  if (r.reason === 'blocked') throw courierAbort('blocked'); // 对话框中途出现：按 blocked 语义留局
  throw courierAbort('no_input_box');
}

/**
 * 草稿贴回（C100/C101）：只经 actionPaste 的已知全文 + 粘贴前锚点核验。
 * ok 且 verifiedVia=collapsed → 实测折叠占位（保留暂存待删除信号）；其余 ok → 全文全等（删暂存）。
 * 失败不在这里改暂存结局，由调用方按 pending_restore/CARD 处理；绝不“按旧 marker 猜”删暂存。
 */
async function pasteDraftVerified(ctx, term, engine, text) {
  const pasted = await actionPaste({
    term: String(term),
    engine: String(engine),
    text: String(text),
    deps: makeInputDeps(ctx),
  });
  if (!pasted.ok) return { ok: false, reason: String(pasted.reason ?? 'paste_failed'), phase: pasted.phase ?? null };
  if (pasted.verifiedVia === 'collapsed') return { ok: true, verifiedVia: 'collapsed' };
  return { ok: true, verifiedVia: 'exact' };
}

export { makeInputDeps, rawGetAsync, readPlainTextAsync, sendKeysVia, waitWithRenew, clearInput, pasteDraftVerified };
