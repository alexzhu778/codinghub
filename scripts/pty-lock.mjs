#!/usr/bin/env node
// 通用 PTY 锁屏安全投递连招（T199 · I-090）——任意终端「挂锁屏标签 → 按模式清草稿破 60s 锁 →
// 高可靠发送（75s > herdr-core draft_wait=60s）→ 自动解锁」四步连招的可复用模块 + 独立 CLI。
//
// 用法：
//   node scripts/pty-lock.mjs --lock <term> [--reason r] [--message m]
//   node scripts/pty-lock.mjs --unlock <term>
//   node scripts/pty-lock.mjs --send <term> <text> [--shell|--tui] [--reason r] [--message m] [--keep-lock] [--timeout-ms N]
//
// 退出码：0=成功 ｜ 1=hc 调用失败 ｜ 2=用法错误。
// 锁语义：纯 UI 锁屏标签（:7320 门户据此对目标终端挂全覆盖遮罩），best-effort、不互斥不排队；
// 标签 codinghub.pty_lock_at 距今 ≤ PTY_LOCK_DEFAULT_TTL_MS（默认 10 分钟）视为有效，超时视为无锁。

import { chmodSync, mkdirSync, readFileSync, renameSync, unlinkSync, writeFileSync } from 'node:fs';
import { createConnection } from 'node:net';
import { dirname, join } from 'node:path';
import { hc, stripAnsi } from './hc.mjs';
import { getEngineSpec, loadEngines } from './engines.mjs';
import { buildPromptRegex, decideStatus, getInputSpec, isPlaceholder, locateInput, normalizePlaceholderText } from './input/lib.mjs';

// ---------- 常量 ----------

/** 锁屏主标签（值=原因摘要；非空即视为已锁，门户据此上全覆盖遮罩）。 */
export const PTY_LOCK_LABEL = 'codinghub.pty_lock';
/** 锁屏展示副文案标签（门户遮罩主标题/提示用；空值=清除）。 */
export const PTY_LOCK_MSG_LABEL = 'codinghub.pty_lock_msg';
/** 锁屏落锁毫秒时间戳标签（TTL 过期判断依据；缺失时默认锁有效）。 */
export const PTY_LOCK_AT_LABEL = 'codinghub.pty_lock_at';
/** 锁有效期毫秒数标签（079 S4 邮局投递锁：缺省仍按 PTY_LOCK_DEFAULT_TTL_MS，旧行为不变）。 */
export const PTY_LOCK_TTL_LABEL = 'codinghub.pty_lock_ttl';
/** 锁默认有效期：10 分钟（超时视为无锁，防残留标签永久锁屏）。 */
export const PTY_LOCK_DEFAULT_TTL_MS = 10 * 60_000;
/** 高可靠发送超时：75s，严格大于 herdr-core 默认 draft_wait = 60s。 */
export const PTY_SEND_TIMEOUT_MS = 75_000;

// ---------- 标签值消毒与解析 ----------

/**
 * 锁标签值消毒：折叠换行与全部 C0/C1 控制符为单个空格、压缩空白、截断到 maxLen（默认 200），
 * 防经 `hc label` 注入多值/控制序列。恒返回单行安全字符串（可为空串）。
 */
export function sanitizeLockValue(raw, maxLen = 200) {
  const s = String(raw ?? '')
    .replace(/[\u0000-\u001f\u007f-\u009f]+/g, ' ')
    .replace(/\s+/g, ' ')
    .trim();
  const n = Math.max(1, Number(maxLen) || 200);
  return s.length > n ? s.slice(0, n) : s;
}

/**
 * 从终端标签解析 PTY 锁（I-090 通用锁屏态）：PTY_LOCK_LABEL 非空才视为有锁；
 * PTY_LOCK_AT_LABEL 可解析且距今 > 有效 TTL ⇒ 过期视为无锁（返回 null）；
 * 有效 TTL 取 PTY_LOCK_TTL_LABEL（079 S4 邮局投递锁 120s），缺失/非法时回落 PTY_LOCK_DEFAULT_TTL_MS
 * （10 分钟，旧行为不变）；无时间戳默认锁有效（与 :7320 门户 collectActivePtyLocks 同一规则）。
 * 返回 { reason, message, lockedAt, ttlMs } 或 null。
 */
export function parsePtyLockFromLabels(labels, nowMs = Date.now()) {
  const raw = labels?.[PTY_LOCK_LABEL];
  if (typeof raw !== 'string' || !raw.trim()) return null;
  const at = Number(labels?.[PTY_LOCK_AT_LABEL]);
  const lockedAt = Number.isFinite(at) && at > 0 ? at : null;
  const ttl = Number(labels?.[PTY_LOCK_TTL_LABEL]);
  const ttlMs = Number.isFinite(ttl) && ttl > 0 ? ttl : PTY_LOCK_DEFAULT_TTL_MS;
  if (lockedAt !== null && nowMs - lockedAt > ttlMs) return null;
  return {
    reason: raw.trim(),
    message: sanitizeLockValue(labels?.[PTY_LOCK_MSG_LABEL] ?? '', 200),
    lockedAt,
    ttlMs,
  };
}

// ---------- 挂锁 / 解锁 ----------

/** hcFn 解析：deps.hc 可注入（rotate.mjs buildDefaultDeps 同构），默认走 ./hc.mjs 的 hc。 */
function resolveHcFn(deps) {
  return typeof deps?.hc === 'function' ? deps.hc : hc;
}

/**
 * 挂锁屏标签（幂等覆盖）：一条 hc label 原子写三标签；reason 空则回退 'pty_lock'，
 * message 允许空（空值=清除陈旧副文案）。opts.ttlMs（079 S4）为正数时追加 PTY_LOCK_TTL_LABEL
 * 标签（投递锁 120s 续期用）；未提供时零新增标签，旧语义不变。返回 { ok, reason, message, lockedAt, result }。
 */
export function acquirePtyLock(term, { reason = '', message = '', ttlMs = null, deps = null } = {}) {
  const hcFn = resolveHcFn(deps);
  const reasonVal = sanitizeLockValue(reason, 200) || 'pty_lock';
  const msgVal = sanitizeLockValue(message, 200);
  const lockedAt = Date.now();
  const args = ['label', String(term ?? ''), `${PTY_LOCK_LABEL}=${reasonVal}`, `${PTY_LOCK_MSG_LABEL}=${msgVal}`, `${PTY_LOCK_AT_LABEL}=${lockedAt}`];
  const ttlNum = Number(ttlMs);
  if (Number.isFinite(ttlNum) && ttlNum > 0) args.push(`${PTY_LOCK_TTL_LABEL}=${Math.floor(ttlNum)}`);
  const result = hcFn(args, 15_000);
  return { ok: result?.status === 0, reason: reasonVal, message: msgVal, lockedAt, result };
}

/** 解锁屏：三标签全部置空清除（hc label 空值=删除语义，与 agent-panel set_labels 一致）。 */
export function releasePtyLock(term, { deps = null } = {}) {
  const hcFn = resolveHcFn(deps);
  const result = hcFn(['label', String(term ?? ''), `${PTY_LOCK_LABEL}=`, `${PTY_LOCK_MSG_LABEL}=`, `${PTY_LOCK_AT_LABEL}=`], 15_000);
  return { ok: result?.status === 0, result };
}

// ---------- 清草稿（破 herdr-core draft_wait=60s 锁） ----------

/**
 * 按模式清终端草稿（秒破 draft_wait=60s 锁；任何异常不抛出、返回错误形状结果）：
 *   - mode='shell'（默认，退回空 bash）：若提供 resetFn 且 shellPid != null 先调 resetFn(shellPid, deps)
 *     （I-059 PTY 彻底复位）；随后当 !opts.skipKeys 时发 `hc keys <term> ctrl+c`。
 *   - mode='tui'（活 CLI）：仅发单次 `hc keys <term> ctrl+u` 清输入行，严禁 ctrl+c（防误退出活 CLI）。
 * deps.hc 可注入（默认 ./hc.mjs 的 hc），既有 mock 测试零破坏。返回 hc 结果或 null（跳过 keys）。
 */
export function clearTerminalDraft(term, opts = {}) {
  const mode = opts?.mode === 'tui' ? 'tui' : 'shell';
  const hcFn = resolveHcFn(opts?.deps);
  try {
    if (mode === 'shell') {
      if (typeof opts?.resetFn === 'function' && opts?.shellPid != null) opts.resetFn(opts.shellPid, opts.deps ?? undefined);
      if (opts?.skipKeys) return null;
      return hcFn(['keys', String(term ?? ''), 'ctrl+c'], 10_000);
    }
    return hcFn(['keys', String(term ?? ''), 'ctrl+u'], 10_000);
  } catch (e) {
    return { status: -1, out: '', err: String(e?.message ?? e), error: String(e?.message ?? e) };
  }
}

/**
 * 四步连招一次到位：挂锁 → 清草稿 → 高可靠发送（默认 PTY_SEND_TIMEOUT_MS=75s）→ finally 自动解锁
 * （opts.keepLock=true 保留锁屏，供发送后续仍需遮罩的场景；异常路径同样保证解锁）。
 * 返回发送结果（附 lock 挂锁信息与 cleared 清草稿结果）。
 */
export function sendWithPtyLock(term, text, opts = {}) {
  const hcFn = resolveHcFn(opts?.deps);
  const lock = acquirePtyLock(term, { reason: opts?.reason, message: opts?.message, deps: opts?.deps });
  try {
    const cleared = clearTerminalDraft(term, {
      mode: opts?.mode ?? 'shell',
      shellPid: opts?.shellPid ?? null,
      resetFn: opts?.resetFn ?? null,
      deps: opts?.deps,
      skipKeys: opts?.skipKeys,
    });
    const sent = hcFn(['send', String(term ?? ''), String(text ?? '')], Number(opts?.timeoutMs) || PTY_SEND_TIMEOUT_MS);
    return { ...sent, lock: { ...lock, kept: Boolean(opts?.keepLock) }, cleared };
  } finally {
    if (!opts?.keepLock) releasePtyLock(term, { deps: opts?.deps });
  }
}

// ---------- 草稿抓存 / 清空 / 无回车还回（T205 · 阶段 059） ----------

/** PTY 未发草稿暂存文件名（置于 work/handoffs/<role>/ 下，权限 0o600）。 */
export const STASHED_DRAFT_FILENAME = '.stashed-draft.txt';

/** 草稿长度上限（字符数；超出截断，防屏残渣撑爆暂存与粘贴帧）。 */
const PROMPT_DRAFT_MAX_CHARS = 16_384;

/** herdr-core framed 帧常量（对齐 agent-panel/src/herdr.rs：ch u32 LE + kind u8 + len u32 LE）。 */
const HERDR_KIND_DATA = 0;
const HERDR_KIND_CLOSE = 2;
const HERDR_FRAME_HEADER_LEN = 9;
const HERDR_FRAME_MAX_LEN = 16 * 1024 * 1024;

/** 空占位/系统提示整段模式（禁止子串匹配；去首尾空白小写后整段全等）。 */
const PROMPT_PLACEHOLDER_RES = [
  /^ask codex to do anything$/,
  /^type your message$/,
  /^send a message$/,
  /^enter a prompt$/,
  /^ask anything$/,
  /^auto mode: plan$/,
  /^auto mode:[^\n]*\(shift\+tab to cycle\)$/,
  /^try "[^"]+"$/,
  /^已终止$/,
];
/** 协议/系统行前缀（合并后 trim，前缀命中即视为无草稿）。 */
const PROMPT_SYSTEM_PREFIXES = ['[from:', '# 🔄', '[会话新生]', '[强制重生]'];
/** 水平框线（agy 等引擎上下边框校验；与 engines.json body.endPattern 对齐）。 */
const RULE_LINE_RE = /^\s*[─━]{8,}\s*$/;
/** kimi 圆角框上框线与侧边框线（internal_blank 闭合校验）。 */
const BOX_TOP_RE = /^\s*╭[─┬━]+╮\s*$/;
const BOX_SIDE_RE = /^\s*│/;
/** I-152：历史回显标记行（Thought/工具调用/引用行），落在框内一律判 ambiguous 拒抓。 */
const HISTORY_MARKER_LINE_RE = /^(?:[○●]|↳)/;
/**
 * 空/未知引擎探测序（I-215）：由 engines.json 动态生成——只取配置了 `[engine.input.prompt]` 的引擎；
 * 续行缩进更深者优先（pi 的 `^\s{3,}` 先于 agy 的 `^\s{2,}`，防 agy 误吞 pi 首空格），同深按注册表顺序。
 * 不写死任何引擎名单。
 */
function continuationDepth(spec) {
  const src = String(spec?.input?.body?.continuation ?? '');
  const m = /\{(\d+),?\}/.exec(src);
  return m ? Number(m[1]) : 0;
}

function promptProbeEngines() {
  return Object.entries(loadEngines().engines || {})
    .filter(([, spec]) => Array.isArray(spec?.input?.prompt?.glyphs) && spec.input.prompt.glyphs.length > 0)
    .sort((a, b) => continuationDepth(b[1]) - continuationDepth(a[1]))
    .map(([id]) => id);
}

/** 引擎是否在 engines.json 配置了输入框提示符（显式引擎直判用；未知引擎走探测序）。 */
function hasConfiguredPrompt(engine) {
  const glyphs = getEngineSpec(engine)?.input?.prompt?.glyphs;
  return Array.isArray(glyphs) && glyphs.length > 0;
}

function normalizeDraftEngine(engine) {
  const e = String(engine ?? '').trim().toLowerCase();
  if (e === 'antigravity') return 'agy';
  if (e === 'kimi-code') return 'kimi';
  return e;
}

function compileInputPattern(pattern) {
  if (pattern == null || pattern === '') return null;
  try { return new RegExp(pattern); } catch { return null; }
}

function isBlankLine(s) {
  return !/\S/.test(String(s ?? ''));
}

function stripInputBodyLine(raw, spec) {
  let s = String(raw ?? '').replace(/\r/g, '');
  const right = compileInputPattern(spec?.body?.stripRight);
  if (right) s = s.replace(right, '');
  const left = compileInputPattern(spec?.body?.stripLeft);
  if (left) s = s.replace(left, '');
  return s.replace(/\s+$/, '');
}

function extractPromptRest(line, spec) {
  const promptRe = buildPromptRegex(spec);
  const m = promptRe ? promptRe.exec(line) : null;
  const restRaw = line.slice(m ? m[0].length : 0);
  const right = compileInputPattern(spec?.body?.stripRight);
  return (right ? restRaw.replace(right, '') : restRaw).replace(/\s+$/, '');
}

function classifyDraftText(rawText, spec, promptRow, bodyEndRow, candEngine) {
  const draft = String(rawText ?? '').trim().slice(0, PROMPT_DRAFT_MAX_CHARS);
  if (!draft) return { state: 'ready', reason: null, promptRow, bodyEndRow, draft: '', engine: candEngine };
  const lower = draft.toLowerCase();
  if (isPlaceholder(draft, spec) || PROMPT_PLACEHOLDER_RES.some((re) => re.test(lower))) {
    return { state: 'placeholder', reason: 'placeholder_pattern', promptRow, bodyEndRow, draft: '', candidateText: draft, engine: candEngine };
  }
  if (PROMPT_SYSTEM_PREFIXES.some((p) => draft.startsWith(p))) {
    return { state: 'placeholder', reason: 'system_prefix', promptRow, bodyEndRow, draft: '', candidateText: draft, engine: candEngine };
  }
  if (!draft.replace(/[█▌]/g, '').trim()) {
    return { state: 'placeholder', reason: 'cursor_only', promptRow, bodyEndRow, draft: '', candidateText: draft, engine: candEngine };
  }
  return { state: 'draft', reason: null, promptRow, bodyEndRow, draft, engine: candEngine };
}

function hasHistoryMarkerInBox(lines, promptRow, bodyEndRow) {
  const end = Math.min(lines.length, Math.max(0, bodyEndRow));
  for (let i = Math.max(0, promptRow); i < end; i++) {
    const raw = i > promptRow
      ? lines[i].replace(/^\s*│/, '').replace(/│\s*$/, '').trim()
      : lines[i].trim();
    if (HISTORY_MARKER_LINE_RE.test(raw)) return true;
  }
  return false;
}

/**
 * 仅在边框/底栏严格闭合且框内无历史回显标记时，救回含内部空行的真草稿原文；
 * 任一闭合/历史标记/续行/行数校验不过一律保持 ambiguous。
 */
function rescueInternalBlankDraft(lines, candEngine, spec, promptRow, bodyEndRow) {
  const fail = (reason, endRow = bodyEndRow) => ({
    state: 'ambiguous',
    reason,
    promptRow,
    bodyEndRow: endRow,
    draft: '',
    engine: candEngine,
  });
  if (promptRow < 0 || promptRow >= lines.length) return fail('internal_blank');

  const endKind = spec?.body?.end;
  let contentEndRow = -1;
  let resultEndRow = bodyEndRow;

  if (endKind === 'rule') {
    const topOk = promptRow > 0 && RULE_LINE_RE.test(lines[promptRow - 1]);
    const botOk = bodyEndRow > promptRow && bodyEndRow < lines.length && RULE_LINE_RE.test(lines[bodyEndRow]);
    if (bodyEndRow > promptRow && hasHistoryMarkerInBox(lines, promptRow, bodyEndRow)) {
      return fail('history_marker_in_box', bodyEndRow);
    }
    if (!topOk || !botOk) return fail('missing_double_rule', bodyEndRow);
    contentEndRow = bodyEndRow;
    resultEndRow = bodyEndRow;
  } else if (endKind === 'box-close') {
    const endRe = compileInputPattern(spec?.body?.endPattern);
    const botOk = Boolean(endRe && bodyEndRow > promptRow && bodyEndRow < lines.length && endRe.test(lines[bodyEndRow]));
    let topOk = false;
    for (let r = promptRow - 1; r >= 0; r -= 1) {
      if (BOX_TOP_RE.test(lines[r])) { topOk = true; break; }
      if (BOX_SIDE_RE.test(lines[r])) continue;
      break;
    }
    if (bodyEndRow > promptRow && hasHistoryMarkerInBox(lines, promptRow, bodyEndRow)) {
      return fail('history_marker_in_box', bodyEndRow);
    }
    if (!topOk || !botOk) return fail('internal_blank', bodyEndRow);
    contentEndRow = bodyEndRow;
    resultEndRow = bodyEndRow;
  } else if (endKind === 'blank') {
    const footerRes = (spec?.body?.footerPatterns || []).map(compileInputPattern).filter(Boolean);
    if (!footerRes.length) return fail('internal_blank', -1);
    let bot = lines.length - 1;
    while (bot > promptRow && isBlankLine(lines[bot])) bot -= 1;
    let footerStart = bot + 1;
    let footerCount = 0;
    while (footerStart - 1 > promptRow && footerRes.some((re) => re.test(lines[footerStart - 1]))) {
      footerStart -= 1;
      footerCount += 1;
    }
    if (footerCount < 1 || footerStart <= promptRow) return fail('internal_blank', -1);
    if (hasHistoryMarkerInBox(lines, promptRow, footerStart)) {
      return fail('history_marker_in_box', footerStart);
    }
    contentEndRow = footerStart;
    resultEndRow = isBlankLine(lines[footerStart - 1]) ? footerStart - 1 : footerStart;
  } else {
    return fail('internal_blank', bodyEndRow);
  }

  const raw = lines.slice(promptRow + 1, contentEndRow);
  let lastContent = -1;
  for (let i = 0; i < raw.length; i += 1) {
    if (!isBlankLine(raw[i])) lastContent = i;
  }
  const contRe = compileInputPattern(spec?.body?.continuation);
  const bodyRows = [];
  for (let i = 0; i <= lastContent; i += 1) {
    const row = raw[i];
    if (isBlankLine(row)) {
      bodyRows.push('');
      continue;
    }
    if (endKind === 'box-close' && /^\s*│\s*│\s*$/.test(row)) {
      bodyRows.push('');
      continue;
    }
    if (!contRe || !contRe.test(row)) return fail('unexpected_body_line', resultEndRow);
    bodyRows.push(stripInputBodyLine(row, spec));
  }
  if (bodyRows.length > (spec?.body?.maxRows ?? 200)) return fail('too_many_rows', resultEndRow);

  const promptRest = extractPromptRest(lines[promptRow], spec);
  const bodyText = [promptRest, ...bodyRows].join('\n').replace(/\s+$/, '');
  return classifyDraftText(bodyText, spec, promptRow, resultEndRow, candEngine);
}

function evaluateScreenForEngine(plain, lines, candEngine, allowLoosePi) {
  const spec = getInputSpec(candEngine);
  const loc = locateInput(plain, spec);
  const promptRow = Number.isInteger(loc?.promptRow) ? loc.promptRow : -1;
  const bodyEndRow = Number.isInteger(loc?.bodyEndRow) ? loc.bodyEndRow : -1;
  // I-152：agy（及未指定引擎按 > 框探测时）必须夹在上下两条 ≥8 个 ─/━ 横线之间；
  // omp 复用 pi 的 TUI 协议（同款上下双横线框），按同规则校验。
  const requireDoubleRule = candEngine === 'agy' || candEngine === 'omp' || (!allowLoosePi && candEngine === 'pi');
  if (requireDoubleRule && loc.state === 'draft') {
    const topOk = promptRow > 0 && RULE_LINE_RE.test(lines[promptRow - 1]);
    const botOk = bodyEndRow >= 0 && bodyEndRow < lines.length && RULE_LINE_RE.test(lines[bodyEndRow]);
    if (!topOk || !botOk) {
      return { state: 'ambiguous', reason: 'missing_double_rule', promptRow, bodyEndRow, draft: '', engine: candEngine };
    }
  }
  // I-152：输入框边界内含历史回显标记（○/●/↳）一律按 ambiguous 拒抓
  if (promptRow >= 0 && bodyEndRow > promptRow && hasHistoryMarkerInBox(lines, promptRow, bodyEndRow)) {
    return { state: 'ambiguous', reason: 'history_marker_in_box', promptRow, bodyEndRow, draft: '', engine: candEngine };
  }
  if (loc.state === 'ambiguous' && loc.reason === 'internal_blank') {
    return rescueInternalBlankDraft(lines, candEngine, spec, promptRow, bodyEndRow);
  }
  if (loc.state === 'placeholder') {
    const candidateText = String(loc.text ?? '').trim().slice(0, PROMPT_DRAFT_MAX_CHARS);
    return { state: 'placeholder', reason: loc.reason ?? 'placeholder_pattern', promptRow, bodyEndRow, draft: '', candidateText, engine: candEngine };
  }
  if (loc.state !== 'draft') {
    return { state: loc.state, reason: loc.reason ?? null, promptRow, bodyEndRow, draft: '', engine: candEngine };
  }
  return classifyDraftText(loc.text, spec, promptRow, bodyEndRow, candEngine);
}

/**
 * 阶段 082 S4（I-152 / C123-reply）：基于阶段 081 `scripts/input/lib.mjs` 定位底座探测屏幕输入框与草稿状态。
 * 返回 { state: 'draft'|'ready'|'placeholder'|'ambiguous', reason, promptRow, bodyEndRow, draft, engine? }。
 * 认不准一律 state='ambiguous'、draft=''；绝不抛错。
 */
export function inspectPromptDraftFromScreen(screenText, engine = '') {
  try {
    const plain = stripAnsi(screenText);
    const lines = plain.split('\n');
    const norm = normalizeDraftEngine(engine);
    if (norm && hasConfiguredPrompt(norm)) {
      return evaluateScreenForEngine(plain, lines, norm, true);
    }
    const candidates = promptProbeEngines().map((cand) => evaluateScreenForEngine(plain, lines, cand, false));
    const withPrompt = candidates.filter((c) => c.promptRow >= 0);
    if (!withPrompt.length) return { state: 'ambiguous', reason: 'no_prompt', promptRow: -1, bodyEndRow: -1, draft: '' };
    const maxRow = Math.max(...withPrompt.map((c) => c.promptRow));
    const atBottom = withPrompt.filter((c) => c.promptRow === maxRow);
    const nonDraft = atBottom.find((c) => c.state === 'ready' || c.state === 'placeholder' || c.reason === 'menu');
    if (nonDraft) return nonDraft;
    const draftHit = atBottom.find((c) => c.state === 'draft');
    if (draftHit) return draftHit;
    return atBottom[0];
  } catch {
    return { state: 'ambiguous', reason: 'inspect_error', promptRow: -1, bodyEndRow: -1, draft: '' };
  }
}

/** 解析 `hc get <term>` 输出并用 Stage 081 `decideStatus` 判读 7501 状态；非 live/缺失/blocked/error 一律 ok:false。 */
export function parseTerminalStatusDecision(hcResult, engine = '') {
  if (!hcResult || hcResult.error || hcResult.status !== 0) {
    return { ok: false, reason: 'hc_get_failed' };
  }
  let termObj = null;
  try {
    termObj = JSON.parse(String(hcResult.out ?? ''));
  } catch {
    return { ok: false, reason: 'hc_get_bad_json' };
  }
  if (!termObj || typeof termObj !== 'object' || Array.isArray(termObj) || termObj.error) {
    return { ok: false, reason: 'terminal_absent' };
  }
  const decided = decideStatus(termObj, getInputSpec(normalizeDraftEngine(engine)));
  if (decided.state !== 'ready') {
    return { ok: false, reason: String(decided.reason || 'status_hold') };
  }
  return { ok: true, termObj, status: decided.status };
}

/** 兼容 `hc read <term>` 纯文本与 `{ text, complete }` JSON 信封；incomplete / error 一律 ok:false。 */
export function unwrapHcReadScreenText(rawOut) {
  const s = String(rawOut ?? '');
  if (s.trimStart().startsWith('{')) {
    try {
      const j = JSON.parse(s);
      if (j && typeof j === 'object' && !Array.isArray(j)) {
        if (j.error) return { ok: false, reason: 'read_failed', text: '' };
        if (j.complete === false) return { ok: false, reason: 'read_incomplete', text: '' };
        if (typeof j.text === 'string') return { ok: true, text: j.text };
      }
    } catch { /* 非 JSON 响应按纯文本屏处理 */ }
  }
  return { ok: true, text: s };
}

/**
 * 从 `hc read` 屏幕文本抽取 TUI 输入框未发草稿（I-152 / C123-reply 改用 Stage 081 底座）：
 * stripAnsi 后交 `inspectPromptDraftFromScreen(screenText, engine)` 定位；闭合边框/底栏内含内部空行的
 * 真草稿保留原文 `\n`；框内含历史回显标记（`○`/`●`/`↳`）一律判 ambiguous 返回 ''；非 `'draft'`
 * （含 ready/placeholder/ambiguous/菜单编号/无闭合框线）一律返回 ''；仍保留 16384 上限、占位/系统行/光标块防护。
 * 全程容错绝不抛错。
 */
export function extractPromptDraftFromScreen(screenText, engine = '') {
  try {
    const res = inspectPromptDraftFromScreen(screenText, engine);
    return res.state === 'draft' ? res.draft : '';
  } catch {
    return '';
  }
}

/**
 * 原子暂存 PTY 未发草稿（阶段 059 原语）：仅当 String(text ?? '').trim() 非空时经同目录临时
 * 文件 + chmod 0o600 + renameSync 原子落盘（目录缺失时递归创建）；空串 no-op 返回 false；
 * 已有非空暂存严禁覆盖（返回 false）；任何异常静默返回 false，成功返回 true。
 */
export function writeStashedDraft(stashPath, text) {
  const s = String(text ?? '');
  if (!s.trim() || !stashPath) return false;
  const tmp = `${stashPath}.tmp-${process.pid}-${Math.random().toString(36).slice(2, 10)}`;
  try {
    try {
      if (readFileSync(stashPath, 'utf8').trim()) return false; // 严禁覆盖已有非空暂存
    } catch { /* 目标缺失即可写 */ }
    mkdirSync(dirname(stashPath), { recursive: true });
    writeFileSync(tmp, s, { mode: 0o600 });
    chmodSync(tmp, 0o600); // 防 umask 侵蚀
    renameSync(tmp, stashPath);
    return true;
  } catch {
    try { unlinkSync(tmp); } catch { /* 临时文件清理失败静默 */ }
    return false;
  }
}

/** 读取暂存草稿原文（缺失/空/异常一律返回 ''；绝不抛错）。 */
export function readStashedDraft(stashPath) {
  try {
    const s = readFileSync(stashPath, 'utf8');
    return s && s.trim() ? s : '';
  } catch {
    return '';
  }
}

/** 清除暂存草稿（静默 unlinkSync，ENOENT 等一律忽略）；返回是否确有删除。 */
export function clearStashedDraft(stashPath) {
  try {
    unlinkSync(stashPath);
    return true;
  } catch {
    return false;
  }
}

function resolveCaptureClearPlan(readOut, engine, stashPath, logReason) {
  const unwrapped = unwrapHcReadScreenText(readOut ?? '');
  if (!unwrapped.ok) {
    logReason(unwrapped.reason);
    return { state: 'ambiguous', draft: '', candidateText: '', stashed: false, canClear: false, reason: unwrapped.reason };
  }
  const inspected = inspectPromptDraftFromScreen(unwrapped.text, engine);
  if (inspected.state === 'draft') {
    const draft = inspected.draft;
    const stashed = Boolean(draft && stashPath && writeStashedDraft(stashPath, draft));
    if (stashed) return { state: 'draft', draft, candidateText: draft, stashed: true, canClear: true, reason: null };
    const reason = stashPath ? 'stash_failed' : 'stash_path_missing';
    logReason(reason);
    return { state: 'draft', draft, candidateText: draft, stashed: false, canClear: false, reason };
  }
  if (inspected.state === 'placeholder') {
    const candidateText = String(inspected.candidateText ?? '').trim().slice(0, PROMPT_DRAFT_MAX_CHARS);
    if (!candidateText) {
      return { state: 'ready', draft: '', candidateText: '', stashed: false, canClear: true, reason: null };
    }
    const stashed = Boolean(stashPath && writeStashedDraft(stashPath, candidateText));
    if (stashed) return { state: 'placeholder', draft: '', candidateText, stashed: true, canClear: true, reason: null };
    const reason = stashPath ? 'stash_failed' : 'stash_path_missing';
    logReason(reason);
    return { state: 'placeholder', draft: '', candidateText, stashed: false, canClear: false, reason };
  }
  if (inspected.state === 'ready') {
    return { state: 'ready', draft: '', candidateText: '', stashed: false, canClear: true, reason: null };
  }
  const reason = inspected.reason || 'ambiguous';
  logReason(reason);
  return { state: 'ambiguous', draft: '', candidateText: '', stashed: false, canClear: false, reason };
}

/**
 * 删不掉的才是占位：发完 ctrl+u 后重读屏，仅当仍为同一占位（规范化全等）时清理临时暂存；
 * 删掉（变空/变化）或无法重读确认则保留暂存不丢数据。
 */
function verifyPlaceholderAfterClear(rereadRes, engine, candidateText, stashPath) {
  const readOk = Boolean(rereadRes && !rereadRes.error && (!Number.isInteger(rereadRes.status) || rereadRes.status === 0));
  if (readOk) {
    const unwrapped = unwrapHcReadScreenText(rereadRes.out ?? '');
    if (unwrapped.ok) {
      const after = inspectPromptDraftFromScreen(unwrapped.text, engine);
      if (
        after.state === 'placeholder'
        && normalizePlaceholderText(after.candidateText) === normalizePlaceholderText(candidateText)
      ) {
        clearStashedDraft(stashPath);
        return { draft: '', stashed: false };
      }
    }
  }
  return { draft: candidateText, stashed: true };
}

/**
 * 抓存 + 清空组合（同步，供 rotate.mjs；全程容错绝不抛错）：
 * 先 `hc get <term>`（5s）经 Stage 081 `decideStatus` 核验 7501 状态（仅 idle/done/working 放行；
 * 失败/缺失/unknown/blocked/error 按认不准跳过 read 与暂存，绝不发 ctrl+u，并经 opts.onLog 仅记原因码）→
 * `hc read`（8s）→ inspectPromptDraftFromScreen 抽草稿 →
 *   - ready（真为空框）：直接 clearTerminalDraft（无需暂存）；
 *   - draft：仅当 stashPath 存在且 writeStashedDraft 落盘成功才 clearTerminalDraft（绝不没存下却清掉）；
 *   - placeholder（非空占位）：必须先写临时暂存成功才清行；清后重读确认仍为同一占位（删不掉）才清理临时暂存，
 *     否则保留暂存不丢数据（未暂存绝不清行）；
 *   - read_failed / read_incomplete / ambiguous：不暂存且绝不发 ctrl+u（cleared 保持 null）。
 * 返回 { draft, stashed, cleared, reason }。
 */
export function captureAndClearTerminalDraft(term, opts = {}) {
  const t = String(term ?? '');
  const hcFn = resolveHcFn(opts?.deps);
  const engine = opts?.engine ?? '';
  const logReason = (code) => {
    if (typeof opts?.onLog === 'function' && code) {
      try { opts.onLog(String(code)); } catch { /* 日志回调异常不阻塞 */ }
    }
  };
  let state = 'ambiguous';
  let draft = '';
  let candidateText = '';
  let stashed = false;
  let cleared = null;
  let reason = null;
  let canClear = false;
  let statusRes = { ok: false, reason: 'hc_get_failed' };
  try {
    statusRes = parseTerminalStatusDecision(hcFn(['get', t], 5_000), engine);
  } catch {
    statusRes = { ok: false, reason: 'hc_get_failed' };
  }
  if (!statusRes.ok) {
    reason = statusRes.reason;
    logReason(reason);
  } else {
    try {
      const r = hcFn(['read', t], 8_000);
      if (!r || r.error || (Number.isInteger(r.status) && r.status !== 0)) {
        reason = 'read_failed';
        logReason(reason);
      } else {
        const plan = resolveCaptureClearPlan(r.out ?? '', engine, opts?.stashPath, logReason);
        ({ state, draft, candidateText, stashed, canClear, reason } = plan);
      }
    } catch {
      reason = 'read_failed';
      logReason(reason);
    }
  }
  if (canClear) {
    try {
      cleared = clearTerminalDraft(t, {
        mode: opts?.mode ?? 'tui',
        shellPid: opts?.shellPid ?? null,
        resetFn: opts?.resetFn ?? null,
        deps: opts?.deps,
        skipKeys: opts?.skipKeys,
      });
    } catch { cleared = null; }
    if (state === 'placeholder' && stashed) {
      const didClear = !opts?.skipKeys && cleared != null && !cleared.error && (!Number.isInteger(cleared.status) || cleared.status === 0);
      if (!didClear) {
        draft = candidateText;
      } else {
        let reread = null;
        try { reread = hcFn(['read', t], 8_000); } catch { reread = null; }
        ({ draft, stashed } = verifyPlaceholderAfterClear(reread, engine, candidateText, opts?.stashPath));
      }
    }
  }
  return { draft, stashed, cleared, reason };
}

/**
 * 抓存 + 清空组合（异步，严禁阻塞事件循环，全程容错绝不抛错）：
 * await runHc(['get', term], 5000) 校验 7501 状态（非 ready 按认不准仅记原因码、零暂存、零 ctrl+u）→
 * await runHc(['read', term], 8000) → inspectPromptDraftFromScreen →
 * 仅当 ready 或非空内容（draft / placeholder）暂存成功时才 await runHc(['keys', term, 'ctrl+u'], 10000)；
 * placeholder 发完 ctrl+u 后重读屏确认仍为同一占位才删临时暂存，否则保留暂存不丢数据；
 * 认不准/读屏失败/未暂存成功绝不发 ctrl+u（cleared 保持 false）。
 * 返回 { draft, stashed, cleared, reason }。
 */
export async function captureAndClearTerminalDraftAsync(term, { runHc, stashPath = null, engine = '', onLog = null } = {}) {
  const t = String(term ?? '');
  const logReason = (code) => {
    if (typeof onLog === 'function' && code) {
      try { onLog(String(code)); } catch { /* 日志回调异常不阻塞 */ }
    }
  };
  let state = 'ambiguous';
  let draft = '';
  let candidateText = '';
  let stashed = false;
  let cleared = false;
  let reason = null;
  let canClear = false;
  let statusRes = { ok: false, reason: 'hc_get_failed' };
  try {
    statusRes = parseTerminalStatusDecision(await runHc(['get', t], 5_000), engine);
  } catch {
    statusRes = { ok: false, reason: 'hc_get_failed' };
  }
  if (!statusRes.ok) {
    reason = statusRes.reason;
    logReason(reason);
  } else {
    try {
      const r = await runHc(['read', t], 8_000);
      if (!r || r.error || (Number.isInteger(r.status) && r.status !== 0)) {
        reason = 'read_failed';
        logReason(reason);
      } else {
        const plan = resolveCaptureClearPlan(r.out ?? '', engine, stashPath, logReason);
        ({ state, draft, candidateText, stashed, canClear, reason } = plan);
      }
    } catch {
      reason = 'read_failed';
      logReason(reason);
    }
  }
  if (canClear) {
    try {
      const k = await runHc(['keys', t, 'ctrl+u'], 10_000);
      cleared = !k?.error && k?.status === 0;
    } catch { cleared = false; }
    if (state === 'placeholder' && stashed) {
      if (!cleared) {
        draft = candidateText;
      } else {
        let reread = null;
        try { reread = await runHc(['read', t], 8_000); } catch { reread = null; }
        ({ draft, stashed } = verifyPlaceholderAfterClear(reread, engine, candidateText, stashPath));
      }
    }
  }
  return { draft, stashed, cleared, reason };
}

/**
 * 无回车还回（阶段 059 原语）：经 herdr-core Unix Socket framed 协议向目标终端 PTY 输入框注入
 * bracketed-paste 文本（\x1b[200~<原文>\x1b[201~ 单帧 KIND_DATA），绝不追加 \r / Enter。
 * 顺序：hello {framed:true}（行式 JSON-RPC）→ terminal.get 取现行 cols/rows（缺省兜底 120/36，
 * 绝不缩小或改动用户终端尺寸）→ terminal.attach（observe:false, history:0,
 * resize_notifications:false）→ 单帧 KIND_DATA → settle（默认 120ms）后 KIND_CLOSE + end()。
 * 消毒：剥除全部 \x1b（防伪造结束序列），\r\n 与孤立 \r 规范化为 \n（严禁裸 \r 触发回车提交）。
 * opts.pasteFn 注入时直接 await opts.pasteFn(term, cleanText)；连接
 * opts.socketPath || HERDR_CORE_SOCKET || XDG_RUNTIME_DIR/herdr-core/default.sock，超时默认
 * 5000ms，连接始终关闭；HC_BIN 环境且未显式指定 socketPath ⇒ 直接返回
 * { ok:false, skipped:true, reason:'mock_hc_env' }（测试隔离硬守卫，绝不误连宿主机）。
 * 任何错误/超时返回 { ok:false, error }，永不 reject。
 */
export async function pasteTextNoEnter(term, text, opts = {}) {
  const cleanText = String(text ?? '').replace(/\x1b/g, '').replace(/\r\n/g, '\n').replace(/\r/g, '\n');
  if (!cleanText.trim()) return { ok: false, skipped: true, reason: 'empty' };
  if (typeof opts?.pasteFn === 'function') {
    try {
      return await opts.pasteFn(String(term ?? ''), cleanText);
    } catch (e) {
      return { ok: false, error: String(e?.message ?? e) };
    }
  }
  if (process.env.HC_BIN && !opts?.socketPath) return { ok: false, skipped: true, reason: 'mock_hc_env' };
  const socketPath = String(
    opts?.socketPath
    || process.env.HERDR_CORE_SOCKET
    || join(process.env.XDG_RUNTIME_DIR || `/run/user/${process.getuid()}`, 'herdr-core', 'default.sock'),
  );
  const timeoutMs = Number(opts?.timeoutMs) || 5_000;
  const settleMs = Number(opts?.settleMs) || 120;
  const termStr = String(term ?? '');
  const bytes = Buffer.byteLength(cleanText, 'utf8');
  return await new Promise((resolve) => {
    const sock = createConnection(socketPath);
    let buf = Buffer.alloc(0);
    let stage = 'hello'; // hello → get → attach → settle
    let expectId = 1;
    let channel = -1;
    let cols = 120;
    let rows = 36;
    let done = false;
    let ended = false;
    const finish = (res) => {
      if (done) return;
      done = true;
      clearTimeout(timer);
      if (!ended) { try { sock.destroy(); } catch { /* 已断开 */ } }
      resolve(res);
    };
    const timer = setTimeout(() => finish({ ok: false, error: `pasteTextNoEnter 超时（${timeoutMs}ms）` }), timeoutMs);
    const sendRpcFrame = (method, params) => {
      sock.write(encodeHerdrFrame(0, HERDR_KIND_DATA, Buffer.from(JSON.stringify({ jsonrpc: '2.0', id: expectId, method, params }), 'utf8')));
    };
    const onDataFrame = (payload) => {
      let msg = null;
      try { msg = JSON.parse(payload.toString('utf8')); } catch { return finish({ ok: false, error: `${stage === 'get' ? 'terminal.get' : 'terminal.attach'} 响应非 JSON` }); }
      if (msg?.error) return finish({ ok: false, error: `${stage === 'get' ? 'terminal.get' : 'terminal.attach'} 失败: ${msg.error?.message ?? 'rpc error'}` });
      if (stage === 'get') {
        const r = msg?.result ?? {};
        const c = Number(r.cols ?? r.size?.cols);
        const w = Number(r.rows ?? r.size?.rows);
        if (Number.isFinite(c) && c >= 1 && c <= 0xffff) cols = Math.floor(c); // 只读取，绝不改动
        if (Number.isFinite(w) && w >= 1 && w <= 0xffff) rows = Math.floor(w);
        stage = 'attach';
        expectId = 2;
        sendRpcFrame('terminal.attach', { terminal: termStr, observe: false, history: 0, resize_notifications: false, cols, rows });
        return;
      }
      if (stage === 'attach') {
        const ch = Number(msg?.result?.channel);
        if (!Number.isInteger(ch) || ch < 0) return finish({ ok: false, error: 'terminal.attach 响应缺少 channel' });
        channel = ch;
        sock.write(encodeHerdrFrame(channel, HERDR_KIND_DATA, Buffer.from(`\x1b[200~${cleanText}\x1b[201~`, 'utf8')));
        stage = 'settle';
        setTimeout(() => {
          if (done) return;
          sock.write(encodeHerdrFrame(channel, HERDR_KIND_CLOSE));
          ended = true;
          sock.end();
          sock.once('close', () => finish({ ok: true, bytes, cols, rows })); // flush 完成后再返回（含 CLOSE 帧落地）
        }, settleMs);
      }
    };
    sock.on('connect', () => {
      sock.write(`${JSON.stringify({ jsonrpc: '2.0', id: 0, method: 'hello', params: { framed: true } })}\n`);
    });
    sock.on('data', (chunk) => {
      if (done) return;
      buf = Buffer.concat([buf, chunk]);
      if (stage === 'hello') {
        const nl = buf.indexOf(0x0a);
        if (nl < 0) return;
        const line = buf.subarray(0, nl).toString('utf8').trim();
        buf = buf.subarray(nl + 1);
        let msg = null;
        try { msg = JSON.parse(line); } catch { return finish({ ok: false, error: 'hello 响应非 JSON' }); }
        if (msg?.error) return finish({ ok: false, error: `hello 失败: ${msg.error?.message ?? 'rpc error'}` });
        if (msg?.result?.framed !== true) return finish({ ok: false, error: 'herdr-core 未启用 framed 协议' });
        stage = 'get';
        sendRpcFrame('terminal.get', { terminal: termStr });
      }
      for (;;) {
        if (done || buf.length < HERDR_FRAME_HEADER_LEN) return;
        const len = buf.readUInt32LE(5);
        if (len > HERDR_FRAME_MAX_LEN) return finish({ ok: false, error: 'herdr-core 帧超长' });
        if (buf.length < HERDR_FRAME_HEADER_LEN + len) return;
        const ch = buf.readUInt32LE(0);
        const kind = buf.readUInt8(4);
        const payload = buf.subarray(HERDR_FRAME_HEADER_LEN, HERDR_FRAME_HEADER_LEN + len);
        buf = buf.subarray(HERDR_FRAME_HEADER_LEN + len);
        if (ch === 0 && kind === HERDR_KIND_DATA) onDataFrame(payload); // 其余帧（credit/早期帧）跳过
      }
    });
    sock.on('error', (e) => finish({ ok: false, error: String(e?.message ?? e) }));
  });
}

/** 编码 herdr-core framed 帧：ch(u32 LE) + kind(u8) + len(u32 LE) + payload。 */
function encodeHerdrFrame(channel, kind, payload = null) {
  const body = payload ?? Buffer.alloc(0);
  const hdr = Buffer.alloc(HERDR_FRAME_HEADER_LEN);
  hdr.writeUInt32LE(channel >>> 0, 0);
  hdr.writeUInt8(kind & 0xff, 4);
  hdr.writeUInt32LE(body.length >>> 0, 5);
  return Buffer.concat([hdr, body]);
}

// ---------- 独立 CLI ----------

if (process.argv[1] && process.argv[1].endsWith('pty-lock.mjs')) {
  const args = process.argv.slice(2);
  let action = null;
  let term = null;
  let text = null;
  let reason = '';
  let message = '';
  let mode = 'shell';
  let keepLock = false;
  let timeoutMs = PTY_SEND_TIMEOUT_MS;
  const usageFail = (msg) => {
    console.error(`✗ ${msg}\n用法：node scripts/pty-lock.mjs --lock <term> [--reason r] [--message m]\n      node scripts/pty-lock.mjs --unlock <term>\n      node scripts/pty-lock.mjs --send <term> <text> [--shell|--tui] [--reason r] [--message m] [--keep-lock] [--timeout-ms N]`);
    process.exit(2);
  };
  for (let i = 0; i < args.length; i++) {
    const a = args[i];
    if (a === '--lock' || a === '--unlock' || a === '--send') {
      if (i + 1 >= args.length) usageFail(`${a} 缺少终端参数`);
      action = a.slice(2);
      term = args[++i];
      if (action === 'send') {
        if (i + 1 >= args.length) usageFail('--send 缺少发送文本参数');
        text = args[++i];
      }
      continue;
    }
    if (a === '--reason') { if (i + 1 >= args.length) usageFail('--reason 缺少值'); reason = args[++i]; continue; }
    if (a === '--message') { if (i + 1 >= args.length) usageFail('--message 缺少值'); message = args[++i]; continue; }
    if (a === '--shell') { mode = 'shell'; continue; }
    if (a === '--tui') { mode = 'tui'; continue; }
    if (a === '--keep-lock') { keepLock = true; continue; }
    if (a === '--timeout-ms') {
      if (i + 1 >= args.length) usageFail('--timeout-ms 缺少值');
      const n = Number(args[++i]);
      if (!Number.isInteger(n) || n <= 0) usageFail('--timeout-ms 须为正整数');
      timeoutMs = n;
      continue;
    }
    usageFail(`未知选项 "${a}"`);
  }
  if (!action || !term) usageFail('须指定 --lock/--unlock/--send 与目标终端');
  if (action === 'lock') {
    const r = acquirePtyLock(term, { reason, message });
    if (!r.ok) { console.error(`✗ 挂锁失败：${String(r.result?.err || r.result?.out || '').slice(0, 120)}`); process.exit(1); }
    console.log(`✓ ${term} 已挂 PTY 锁屏（reason=${r.reason}）`);
    process.exit(0);
  }
  if (action === 'unlock') {
    const r = releasePtyLock(term);
    if (!r.ok) { console.error(`✗ 解锁失败：${String(r.result?.err || r.result?.out || '').slice(0, 120)}`); process.exit(1); }
    console.log(`✓ ${term} 已解除 PTY 锁屏`);
    process.exit(0);
  }
  // --send：挂锁 → 清草稿（shell 默认 / --tui 活 CLI 单 ctrl+u）→ 75s 高可靠发送 → 自动解锁（--keep-lock 保留）
  const r = sendWithPtyLock(term, text, { mode, reason, message, keepLock, timeoutMs });
  if (r.status !== 0) { console.error(`✗ 发送失败：${String(r.err || r.out || '').slice(0, 120)}`); process.exit(1); }
  console.log(`✓ 已向 ${term} 投递文本（${r.lock.kept ? '锁屏保留' : '锁屏已自动解除'}）`);
  process.exit(0);
}
