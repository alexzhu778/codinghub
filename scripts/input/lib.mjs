// 阶段 081 S1（D-028）：输入框「状态 / 定位 / 复制 / 删除 / 粘贴 / 提交」的配置驱动底座。
// 引擎差异只来自 engines.json 的 input 节；本文件不含字形、框线或引擎名字面量。
// C231 缺口 C：可操作引擎清单由配置动态生成（配置了 spec.input 的引擎），不再写死数组。

import { getEngineSpec, loadEngines } from '../engines.mjs';
import { pasteTextNoEnter } from '../pty-lock.mjs';
import { getTerminal, readScreen, sendKeys } from './herdr.mjs';

export const ENGINES = Object.freeze(
  Object.entries(loadEngines().engines ?? {})
    .filter(([, spec]) => Boolean(spec?.input))
    .map(([id]) => id),
);

// 终端鼠标上报噪声清理：兼容完整 ESC 形态与 ESC 丢失后的文本残留形态。
// 数字范围护栏（button 0..255 / col,row 1..32767）防止把普通代码或比较表达式误当噪声。
const isValidSgrMouseNumbers = (button, col, row) => {
  const b = Number(button);
  const c = Number(col);
  const r = Number(row);
  return Number.isInteger(b) && Number.isInteger(c) && Number.isInteger(r)
    && b >= 0 && b <= 255 && c >= 1 && c <= 32767 && r >= 1 && r <= 32767;
};

const isValidSgrMouseResidueChain = (chain) => {
  let seen = 0;
  const tokenRe = /\[?<(\d{1,3});(\d{1,5});(\d{1,5})[Mm]/g;
  for (const m of String(chain).matchAll(tokenRe)) {
    seen += 1;
    if (!isValidSgrMouseNumbers(m[1], m[2], m[3])) return false;
  }
  return seen > 0;
};

/**
 * 过滤读屏中的 SGR 鼠标上报噪声：
 * 1) 完整 ESC 形态可在任意位置清理；
 * 2) ESC 丢失后的文本残留仅在其左右有独立边界时清理（行首/行尾或空白），
 *    紧邻的连续残留视为同一噪声串整体判断，反引号/代码/比较表达式/标签文本一律原样保留。
 */
export function stripSgrMouseNoise(text) {
  let s = String(text ?? '');
  if (!s) return s;
  let changed = false;
  s = s.replace(/\x1b\[<(\d{1,3});(\d{1,5});(\d{1,5})[Mm]/g, (m, b, c, r) => {
    if (!isValidSgrMouseNumbers(b, c, r)) return m;
    changed = true;
    return '';
  });
  s = s.replace(
    /(^|[ \t])((?:\[?<\d{1,3};\d{1,5};\d{1,5}[Mm])(?:[ \t]*\[?<\d{1,3};\d{1,5};\d{1,5}[Mm])*)(?=$|[ \t])/gm,
    (match, left, chain) => {
      if (!isValidSgrMouseResidueChain(chain)) return match;
      changed = true;
      return left; // 保留边界空白，两个真实词之间不被粘连；纯噪声串最终统一收敛为空串。
    },
  );
  return changed && !s.trim() ? '' : s;
}

/**
 * 087 S5（D4 / I-184）：输入区原始行是否仍带 SGR 鼠标上报噪声。
 * 判定口径与 stripSgrMouseNoise 完全一致（剥噪后不等即视作噪声），不另造正则。
 * rows 为原始屏幕行；endRow 缺省/负数表示扫到屏尾，超出范围一律 clamp。
 */
export function inputRegionHasSgrNoise(rows, promptRow, endRow = -1) {
  if (!Array.isArray(rows)) return false;
  const start = Number(promptRow);
  if (!Number.isInteger(start) || start < 0 || start >= rows.length) return false;
  const rawEnd = Number(endRow);
  const last = Math.min(
    rows.length - 1,
    Math.max(start, Number.isInteger(rawEnd) && rawEnd >= 0 ? rawEnd : rows.length - 1),
  );
  for (let i = start; i <= last; i += 1) {
    const raw = String(rows[i] ?? '');
    if (stripSgrMouseNoise(raw) !== raw) return true;
  }
  return false;
}

/** 可继续定位的 7501 状态词；其余（含缺失）一律 fail-safe hold。 */
const READY_STATES = ['idle', 'done', 'working'];

const DEFAULTS = {
  status: { source: 'herdr-7501', holdStates: ['blocked', 'error'], allowUnreported: false },
  prompt: { glyphs: ['>'], prefix: '^\\s*' },
  body: {
    end: 'rule',
    endPattern: '^[-_=]{8,}\\s*$',
    continuation: '^\\s{2,}\\S',
    footerPatterns: [],
    stripLeft: '',
    stripRight: '\\s+$',
    maxRows: 200,
  },
  menu: { rowPattern: '^PREFIX(?:GLYPH)\\s*\\d+[.)](?:\\s|$)' },
  placeholder: {
    patterns: [],
    truncatedCandidates: [],
    // C194：识别到即「状态不安全」的覆盖层文本（如编辑器缺失提示）。
    // 与 patterns 严格分离：这些句子背后的真实内容可能藏在 TUI 内存里，清框会把它拉回来拼接。
    unsafeCandidates: [],
    minTruncatedRatio: 0.5,
    minTruncatedChars: 18,
    dropIfUnclearable: true,
  },
  clear: { moveToEnd: [], keys: ['ctrl+u', 'ctrl+u', 'ctrl+u', 'ctrl+u', 'ctrl+u'], maxRounds: 3, pollMs: 200 },
  paste: { mode: 'bracketed-no-enter', timeoutMs: 2000, pollMs: 100 },
  submit: { keys: ['enter'], timeoutMs: 5000, pollMs: 200 },
  read: { source: 'herdr-read' },
};

const isObj = (v) => v && typeof v === 'object' && !Array.isArray(v);
const clone = (v) => {
  if (Array.isArray(v)) return v.slice();
  if (isObj(v)) return Object.fromEntries(Object.entries(v).map(([k, val]) => [k, clone(val)]));
  return v;
};
/** 深拷贝默认值再合并：绝不让归一化改写 DEFAULTS，子节给 null/标量时保留默认而不抛错。 */
const merge = (base, over) => {
  const out = clone(base);
  if (!isObj(over)) return out;
  for (const [k, v] of Object.entries(over)) {
    if (isObj(v) && isObj(out[k])) out[k] = merge(out[k], v);
    else if (isObj(out[k]) && !isObj(v)) continue;
    else out[k] = v;
  }
  return out;
};
const strList = (v, fallback) => (Array.isArray(v) ? v.filter((x) => typeof x === 'string' && x) : fallback);

/** 081/084：submit.queuedEvidence 保守归一；缺省 null 表示该引擎不启用排队证据。 */
function normalizeQueuedEvidence(raw) {
  if (!isObj(raw)) return null;
  return {
    requireInputEmpty: Boolean(raw.requireInputEmpty ?? true),
    requireAnchor: Boolean(raw.requireAnchor ?? false),
    aboveLinePatterns: strList(raw.aboveLinePatterns, []),
    placeholderPatterns: strList(raw.placeholderPatterns, []),
  };
}

function compile(pattern, flags = '') {
  if (pattern == null || pattern === '') return null;
  try { return new RegExp(pattern, flags); } catch { return null; }
}

/** 归一化一份 input 配置（缺省即保守值；返回副本）。 */
export function normalizeInputSpec(raw) {
  const spec = merge(DEFAULTS, isObj(raw) ? raw : {});
  spec.status.holdStates = strList(spec.status.holdStates, DEFAULTS.status.holdStates).map((s) => s.toLowerCase());
  spec.status.allowUnreported = spec.status.allowUnreported === true;
  spec.prompt.glyphs = strList(spec.prompt.glyphs, DEFAULTS.prompt.glyphs);
  spec.body.footerPatterns = strList(spec.body.footerPatterns, []);
  spec.placeholder.patterns = strList(spec.placeholder.patterns, []);
  spec.placeholder.truncatedCandidates = strList(spec.placeholder.truncatedCandidates, [])
    .map((s) => s.trim().toLowerCase())
    .filter(Boolean);
  spec.placeholder.unsafeCandidates = strList(spec.placeholder.unsafeCandidates, [])
    .map((s) => s.trim().toLowerCase())
    .filter(Boolean);
  const truncatedRatio = Number(spec.placeholder.minTruncatedRatio);
  spec.placeholder.minTruncatedRatio = Number.isFinite(truncatedRatio)
    ? Math.min(1, Math.max(0.1, truncatedRatio))
    : DEFAULTS.placeholder.minTruncatedRatio;
  const truncatedChars = Math.floor(Number(spec.placeholder.minTruncatedChars));
  spec.placeholder.minTruncatedChars = Number.isFinite(truncatedChars) && truncatedChars > 0
    ? truncatedChars
    : DEFAULTS.placeholder.minTruncatedChars;
  spec.clear.moveToEnd = strList(spec.clear.moveToEnd, []);
  spec.clear.keys = strList(spec.clear.keys, DEFAULTS.clear.keys);
  spec.submit.keys = strList(spec.submit.keys, DEFAULTS.submit.keys);
  spec.submit.queuedEvidence = normalizeQueuedEvidence(spec.submit.queuedEvidence);
  spec.clear.maxRounds = Math.max(1, Math.min(10, Number(spec.clear.maxRounds) || 3));
  spec.clear.pollMs = Math.max(20, Number(spec.clear.pollMs) || 200);
  spec.body.maxRows = Math.max(1, Math.min(2000, Number(spec.body.maxRows) || 200));
  spec.submit.timeoutMs = Math.max(100, Number(spec.submit.timeoutMs) || 5000);
  spec.submit.pollMs = Math.max(20, Number(spec.submit.pollMs) || 200);
  spec.paste.timeoutMs = Math.max(100, Number(spec.paste.timeoutMs) || 2000);
  spec.paste.pollMs = Math.max(20, Number(spec.paste.pollMs) || 100);
  spec.body.end = ['rule', 'box-close', 'blank'].includes(spec.body.end) ? spec.body.end : 'rule';
  return spec;
}

/** 读 engines.json 的 input 节并归一化；未知引擎退回保守默认。 */
export function getInputSpec(engine) {
  let raw = null;
  try { raw = getEngineSpec(String(engine ?? ''))?.input ?? null; } catch { raw = null; }
  return normalizeInputSpec(raw);
}

const escapeRe = (s) => String(s).replace(/[.*+?^${}()|[\]\\]/g, '\\$&');

function promptParts(spec) {
  const prefix = String(spec.prompt.prefix ?? '').replace(/^\^/, '');
  const glyphs = spec.prompt.glyphs.map(escapeRe).join('|');
  return { prefix, glyphs };
}

/** 提示符行正则：前缀（缩进/框线）+ 字形 + 可选单空格。 */
export function buildPromptRegex(spec) {
  const { prefix, glyphs } = promptParts(spec);
  return compile(`^(?:${prefix})(?:${glyphs})(?:\\s|$)`);
}

/** 菜单行正则（提示符 + 编号）：命中一律 ambiguous，与 7501 状态无关。 */
export function buildMenuRegex(spec) {
  const { prefix, glyphs } = promptParts(spec);
  const tpl = String(spec.menu.rowPattern || DEFAULTS.menu.rowPattern);
  const expanded = tpl.replace('PREFIX', prefix).replace('GLYPH', `(?:${glyphs})`);
  return compile(expanded);
}

export function normalizePlaceholderText(text) {
  return String(text ?? '')
    .replace(/\r/g, '')
    .split('\n')
    .map((line) => line.trim().toLowerCase())
    .join('\n');
}

function compileAnchoredPlaceholder(pattern) {
  if (pattern == null || pattern === '') return null;
  const src = String(pattern);
  const anchored = src.startsWith('^') && src.endsWith('$') ? src : `^(?:${src})$`;
  return compile(anchored);
}

/**
 * 截断占位符：仅当单行文本以 `...` / `…` 结尾，且去掉省略号后的前缀是某条完整候选的前缀，
 * 并且有效前缀长度达到「绝对字符数 + 相对比例」双阈值时才命中。
 * 普通草稿（不带尾部省略号、后接其他文字、或前缀过短）一律不放宽。
 */
function matchesTruncatedPlaceholder(norm, placeholder) {
  const candidates = Array.isArray(placeholder?.truncatedCandidates) ? placeholder.truncatedCandidates : [];
  if (candidates.length === 0 || norm.includes('\n')) return false;
  let prefixRaw = '';
  if (norm.endsWith('...')) prefixRaw = norm.slice(0, -3);
  else if (norm.endsWith('…')) prefixRaw = norm.slice(0, -1);
  else return false;
  const prefixTrimmed = prefixRaw.trimEnd();
  if (!prefixRaw && !prefixTrimmed) return false;
  const ratio = Number(placeholder?.minTruncatedRatio);
  const minRatio = Number.isFinite(ratio)
    ? Math.min(1, Math.max(0.1, ratio))
    : DEFAULTS.placeholder.minTruncatedRatio;
  const rawMinChars = Math.floor(Number(placeholder?.minTruncatedChars));
  const minChars = Number.isFinite(rawMinChars) && rawMinChars > 0
    ? rawMinChars
    : DEFAULTS.placeholder.minTruncatedChars;
  for (const rawCand of candidates) {
    const cand = String(rawCand ?? '').trim().toLowerCase();
    if (!cand) continue;
    const rawHit = prefixRaw.length > 0 && cand.startsWith(prefixRaw);
    const trimmedHit = prefixTrimmed.length > 0 && cand.startsWith(prefixTrimmed);
    if (!rawHit && !trimmedHit) continue;
    const effectiveLen = Math.max(rawHit ? prefixRaw.length : 0, trimmedHit ? prefixTrimmed.length : 0);
    const required = Math.max(minChars, Math.ceil(cand.length * minRatio));
    if (effectiveLen >= required) return true;
  }
  return false;
}

/** C194：截断形态的前缀绝对下限（低于此长度不足以区分「覆盖层截断」与普通短草稿）。 */
const UNSAFE_MIN_PREFIX_CHARS = 12;

/**
 * C194（R6⑦）：不安全覆盖层判定（fail-closed）。
 *
 * 某些提示句盖在输入框上时，真实草稿只存在于 TUI 内存中；若按原生占位“清框直贴”，
 * 清空会让隐藏草稿回到输入框并与新内容拼接（实测事故）。所以这类句子只能判「状态不安全」：
 * 命中即留局、零按键零粘贴，等 human 自行还原（↑ / Esc）。
 *
 * 命中口径（先折叠空白，兼容折行与硬列宽截词）：
 *  1) 整句全等：折叠后全等，或去全部空白后全等（折行可能把单词切成 `fo\nund`，中间还会多/少空格）；
 *  2) 尾部省略号截断：`...` / `…` 结尾，去号后的非空白前缀是本句非空白版本的前缀，
 *     且字符数同时满足「双阈值（minTruncatedChars / minTruncatedRatio）」与 12 字符下限。
 * 其余一律 false：后接其他文字、句子在中间、或只敲了极短前缀的草稿绝不放宽。
 */
export function isUnsafePlaceholder(text, spec) {
  const placeholder = spec?.placeholder ?? DEFAULTS.placeholder;
  const candidates = Array.isArray(placeholder.unsafeCandidates) ? placeholder.unsafeCandidates : [];
  if (candidates.length === 0) return false;
  const collapsed = String(text ?? '').replace(/\r/g, '').replace(/\s+/g, ' ').trim().toLowerCase();
  if (!collapsed) return false;
  const collapsedNoWs = collapsed.replace(/\s+/g, '');

  let prefix = '';
  if (collapsed.endsWith('...')) prefix = collapsed.slice(0, -3).trimEnd();
  else if (collapsed.endsWith('…')) prefix = collapsed.slice(0, -1).trimEnd();
  const prefixNoWs = prefix.replace(/\s+/g, '');

  const ratio = Number(placeholder.minTruncatedRatio);
  const minRatio = Number.isFinite(ratio)
    ? Math.min(1, Math.max(0.1, ratio))
    : DEFAULTS.placeholder.minTruncatedRatio;
  const rawMinChars = Math.floor(Number(placeholder.minTruncatedChars));
  const minChars = Number.isFinite(rawMinChars) && rawMinChars > 0
    ? rawMinChars
    : DEFAULTS.placeholder.minTruncatedChars;

  for (const rawCand of candidates) {
    const candCollapsed = String(rawCand ?? '').replace(/\s+/g, ' ').trim().toLowerCase();
    if (!candCollapsed) continue;
    const candNoWs = candCollapsed.replace(/\s+/g, '');
    if (collapsed === candCollapsed || collapsedNoWs === candNoWs) return true;
    if (!prefixNoWs || !candNoWs.startsWith(prefixNoWs)) continue;
    const required = Math.max(minChars, Math.ceil(candCollapsed.length * minRatio));
    if (prefix.length >= required && prefix.length >= UNSAFE_MIN_PREFIX_CHARS) return true;
  }
  return false;
}

export function isPlaceholder(text, spec) {
  // C194：不安全覆盖层绝不当作「可清空直贴」的占位返回；调用方须先走 isUnsafePlaceholder 留局。
  if (isUnsafePlaceholder(text, spec)) return false;
  const norm = normalizePlaceholderText(text);
  if (!norm) return false;
  const patternHit = spec.placeholder.patterns.some((p) => {
    const re = compileAnchoredPlaceholder(p);
    return Boolean(re && re.test(norm));
  });
  return patternHit || matchesTruncatedPlaceholder(norm, spec.placeholder);
}

/**
 * 7501 就绪判定：终端不在场/状态缺失/未知一律 hold（fail-safe）。
 * 只有 idle/done/working 才允许进入定位。
 */
export function decideStatus(terminal, spec = normalizeInputSpec(null)) {
  if (!terminal || terminal.error) return { state: 'hold', reason: 'terminal_absent', terminal: null };
  if (terminal.state !== 'live') return { state: 'hold', reason: 'terminal_absent', terminal };
  const st = terminal.status;
  const word = isObj(st) && typeof st.state === 'string' ? st.state.trim().toLowerCase() : '';
  if (!word) {
    return spec.status.allowUnreported
      ? { state: 'ready', status: st ?? null, terminal }
      : { state: 'hold', reason: 'status_unknown', terminal };
  }
  if (spec.status.holdStates.includes(word)) return { state: 'hold', reason: word, terminal };
  if (READY_STATES.includes(word)) return { state: 'ready', status: st, terminal };
  return spec.status.allowUnreported
    ? { state: 'ready', status: st, terminal }
    : { state: 'hold', reason: 'status_unknown', terminal };
}

function stripBodyLine(raw, spec) {
  let s = String(raw ?? '').replace(/\r/g, '');
  const right = compile(spec.body.stripRight);
  if (right) s = s.replace(right, '');
  const left = compile(spec.body.stripLeft);
  if (left) s = s.replace(left, '');
  return s.replace(/\s+$/, '');
}

const isBlank = (s) => !/\S/.test(String(s ?? ''));

/**
 * C194：把首行剩余文本与正文行（0..lastContent 的非空行）拼成候选文本，供不安全覆盖层整句比对。
 * 逐行先剥噪、再按本引擎配置去右框/缩进（与 bodyRows 同一口径），避免框线与行尾 padding 拆散整句。
 */
function joinUnsafeRows(promptRest, cleanRows, lastContent, spec) {
  const parts = [promptRest];
  for (let i = 0; i <= lastContent; i += 1) {
    if (isBlank(cleanRows[i])) continue;
    parts.push(stripSgrMouseNoise(stripBodyLine(cleanRows[i], spec)));
  }
  return parts.join('\n');
}

/**
 * 从整屏文本定位输入框（最下面一个提示符），返回：
 * { state: 'ready'|'draft'|'placeholder'|'ambiguous', promptRow, bodyEndRow, text, noise, reason? }
 * 认不准一律 ambiguous；命中菜单行不向上跳（避免捞到历史回显）。
 */
export function locateInput(text, spec, { menu = true } = {}) {
  const rows = String(text ?? '').replace(/\r/g, '').split('\n');
  const promptRe = buildPromptRegex(spec);
  if (!promptRe) return { state: 'ambiguous', reason: 'bad_prompt_config', noise: false };
  let promptRow = -1;
  for (let i = rows.length - 1; i >= 0; i -= 1) {
    if (promptRe.test(rows[i])) { promptRow = i; break; }
  }
  if (promptRow < 0) return { state: 'ambiguous', reason: 'no_prompt', noise: false };

  // 087 S5（D4 / I-184）：输入区原始行的滚轮编码探测；判定口径复用 stripSgrMouseNoise。
  const regionNoise = (endRow = -1) => inputRegionHasSgrNoise(rows, promptRow, endRow);

  const line = rows[promptRow];
  const m = promptRe.exec(line);
  if (menu) {
    const menuRe = buildMenuRegex(spec);
    if (menuRe && menuRe.test(line)) return { state: 'ambiguous', promptRow, reason: 'menu', noise: regionNoise() };
  }
  const promptRestRaw = line.slice(m ? m[0].length : 0);
  const promptRight = compile(spec.body.stripRight);
  // 提示符所在行也要去右边框；不再 stripLeft，避免吃掉首行草稿缩进。
  const promptRest = stripSgrMouseNoise((promptRight ? promptRestRaw.replace(promptRight, '') : promptRestRaw).replace(/\s+$/, ''));

  let bodyRows = [];
  let bodyEndRow = -1;

  if (spec.body.end === 'blank') {
    let sawBlank = false;
    for (let i = promptRow + 1; i < rows.length; i += 1) {
      const raw = rows[i];
      const clean = stripSgrMouseNoise(raw);
      if (isBlank(clean)) {
        // 仅由鼠标噪声构成的伪内容行直接忽略；真实空行才作为边界。
        if (!isBlank(raw)) continue;
        sawBlank = true;
        bodyEndRow = i;
        continue;
      }
      const footer = spec.body.footerPatterns.some((p) => {
        const re = compile(p);
        return Boolean(re && re.test(clean));
      });
      if (sawBlank) {
        if (footer) { if (bodyEndRow < 0) bodyEndRow = i; break; }
        return { state: 'ambiguous', promptRow, reason: 'internal_blank', noise: regionNoise(bodyEndRow) };
      }
      if (footer) {
        // 空行前出现底栏：只有框仍空时才可当边界；已有草稿内容一律 ambiguous，绝不截断。
        if (promptRest || bodyRows.some((row) => !isBlank(row))) return { state: 'ambiguous', promptRow, reason: 'footer_without_blank', noise: regionNoise(bodyEndRow) };
        bodyEndRow = i;
        break;
      }
      const cont = compile(spec.body.continuation);
      if (!cont || !cont.test(clean)) { if (bodyEndRow < 0) bodyEndRow = i; break; }
      bodyRows.push(stripSgrMouseNoise(stripBodyLine(clean, spec)));
    }
    if (bodyEndRow < 0) bodyEndRow = rows.length;
  } else {
    const endRe = compile(spec.body.endPattern);
    if (!endRe) return { state: 'ambiguous', promptRow, reason: 'bad_body_end_config', noise: regionNoise() };
    const ruleRows = [];
    for (let i = promptRow + 1; i < rows.length; i += 1) {
      if (endRe.test(rows[i])) ruleRows.push(i);
    }
    if (!ruleRows.length) return { state: 'ambiguous', promptRow, reason: 'no_body_end', noise: regionNoise() };
    bodyEndRow = ruleRows[ruleRows.length - 1];
    // I-217：引擎可能在输入框最后一条下边界之后追加「后台任务」尾部块（任务行 + 横线），
    // 整块会被最后一次横线当成 composer 下边界而吞进正文。自底向上剥除「两条横线之间非空行
    // 全部命中 footerPatterns」的尾部块；遇到任一非 footer 行立即停止（fail-closed，绝不截断真草稿）。
    // 默认仍取最后一条横线，draft 内缩进横线（C12c）语义不变。
    if (ruleRows.length >= 2 && spec.body.footerPatterns.length > 0) {
      const footerRes = spec.body.footerPatterns.map((p) => compile(p)).filter(Boolean);
      for (let k = ruleRows.length - 1; k >= 1; k -= 1) {
        const between = [];
        for (let i = ruleRows[k - 1] + 1; i < ruleRows[k]; i += 1) {
          const clean = stripSgrMouseNoise(rows[i]);
          if (!isBlank(clean)) between.push(clean);
        }
        if (!between.length) break;
        if (!between.every((row) => footerRes.some((re) => re.test(row)))) break;
        bodyEndRow = ruleRows[k - 1];
      }
    }
    const cont = compile(spec.body.continuation);
    const raw = [];
    const clean = [];
    for (let i = promptRow + 1; i < bodyEndRow; i += 1) {
      raw.push(rows[i]);
      clean.push(stripSgrMouseNoise(rows[i]));
    }
    let lastContent = -1;
    for (let i = 0; i < clean.length; i += 1) if (!isBlank(clean[i])) lastContent = i;
    // C194：无缩进的覆盖层折行（2～3 行）本会落入 unexpected_body_line 卡投递；先按整句识别。
    // 命中即 ambiguous/unsafe_placeholder（零按键零粘贴留局，绝不清框直贴）。
    if (isUnsafePlaceholder(joinUnsafeRows(promptRest, clean, lastContent, spec), spec)) {
      return { state: 'ambiguous', promptRow, bodyEndRow, reason: 'unsafe_placeholder', noise: regionNoise(bodyEndRow) };
    }
    for (let i = 0; i <= lastContent; i += 1) {
      if (isBlank(clean[i]) && !isBlank(raw[i]) && i < lastContent) continue; // 噪声伪内容行忽略
      if (isBlank(clean[i]) && i < lastContent) return { state: 'ambiguous', promptRow, bodyEndRow, reason: 'internal_blank', noise: regionNoise(bodyEndRow) };
    }
    for (let i = 0; i <= lastContent; i += 1) {
      if (isBlank(clean[i])) continue;
      if (!cont || !cont.test(clean[i])) return { state: 'ambiguous', promptRow, bodyEndRow, reason: 'unexpected_body_line', noise: regionNoise(bodyEndRow) };
      bodyRows.push(stripSgrMouseNoise(stripBodyLine(clean[i], spec)));
    }
  }

  const noise = regionNoise(bodyEndRow);
  if (bodyRows.length > spec.body.maxRows) return { state: 'ambiguous', promptRow, bodyEndRow, reason: 'too_many_rows', noise };

  const bodyText = [promptRest, ...bodyRows].join('\n').replace(/\s+$/, '');
  if (!bodyText.trim()) return { state: 'ready', promptRow, bodyEndRow, text: '', noise };
  // C194：单行形态与 blank 结束型引擎同样先判不安全覆盖层，再判可清占位。
  if (isUnsafePlaceholder(bodyText, spec)) return { state: 'ambiguous', promptRow, bodyEndRow, reason: 'unsafe_placeholder', noise };
  if (isPlaceholder(bodyText, spec)) return { state: 'placeholder', promptRow, bodyEndRow, text: bodyText, noise };
  return { state: 'draft', promptRow, bodyEndRow, text: bodyText, noise };
}

/**
 * 本信锚点（084 D7）：优先通知 ID；没有通知标记时退回首行前 24 字符（≥4 才算有效）。
 * 无 expectText / 无法提取时返回 null，供 requireAnchor 的引擎 fail-safe 拒绝排队证据。
 */
export function extractSubmitAnchor(expectText) {
  if (expectText == null) return null;
  const text = String(expectText).replace(/\r/g, '');
  const m = text.match(/〔通知\s+([A-Za-z0-9._-]+)〕/);
  if (m && m[1]) return m[1];
  const first = text.split('\n')[0].trim();
  return first.length >= 4 ? first.slice(0, 24) : null;
}

function matchesQueuedPlaceholder(text, patterns) {
  const raw = String(text ?? '');
  const norm = normalizePlaceholderText(raw);
  return patterns.some((p) => {
    const re = compileAnchoredPlaceholder(p);
    return Boolean(re && (re.test(raw) || re.test(norm)));
  });
}

function matchesAnchorInSegment(segment, anchor) {
  if (!anchor) return true;
  if (segment.includes(anchor)) return true;
  // 单行排队预览可能带省略号截断（如 `... 〔通知 n179636367...`）：
  // 仅当省略号前的通知 ID 前缀 ≥6 字符且确为本信 anchor 的前缀时才认，绝不放宽不同通知 ID。
  const trunc = segment.match(/〔通知\s+([A-Za-z0-9._-]+)(?:\.\.\.|…)/);
  return Boolean(trunc && trunc[1].length >= 6 && anchor.startsWith(trunc[1]));
}

/**
 * 084 D7（I-171）：只读排队证据判定，绝不按键/放宽成功。
 * 输入框仍为草稿（Enter 没被接受）或锚点不匹配时一律 { matched: false }。
 */
export function matchQueuedEvidence(screenText, spec, expectText) {
  const inputSpec = normalizeInputSpec(spec);
  const qe = inputSpec.submit.queuedEvidence;
  if (!qe) return { matched: false };
  const loc = locateInput(screenText, inputSpec);
  if (!loc || loc.state === 'ambiguous') return { matched: false };
  if (qe.requireInputEmpty && loc.state !== 'ready' && loc.state !== 'placeholder') return { matched: false };
  if (qe.placeholderPatterns.length > 0 && loc.state === 'placeholder') {
    if (matchesQueuedPlaceholder(loc.text, qe.placeholderPatterns)) return { matched: true, via: 'placeholder' };
  }
  if (qe.aboveLinePatterns.length > 0) {
    const anchor = extractSubmitAnchor(expectText);
    if (qe.requireAnchor && !anchor) return { matched: false };
    const rows = String(screenText ?? '').replace(/\r/g, '').split('\n');
    const above = rows.slice(0, loc.promptRow);
    for (let i = 0; i < above.length; i += 1) {
      const firstLineHits = qe.aboveLinePatterns.some((p) => {
        const re = compile(p);
        return Boolean(re && re.test(above[i]));
      });
      if (!firstLineHits) continue;
      // 长通知可能折行：首行模式 + 紧邻两行拼接后仍需包含本信锚点（或合法截断前缀）。
      const segment = `${above[i]}${above[i + 1] ?? ''}`;
      if (anchor && !matchesAnchorInSegment(segment, anchor)) continue;
      return { matched: true, via: 'above_queue' };
    }
  }
  return { matched: false };
}

// ---------------- 动作（deps 可注入；CLI 与 courier 共用） ----------------

function defaultDeps() {
  return {
    get: getTerminal,
    read: readScreen,
    keys: (term, list) => sendKeys(term, list),
    paste: (term, text) => pasteTextNoEnter(term, text),
    sleep: (ms) => new Promise((resolve) => setTimeout(resolve, Math.max(0, Number(ms) || 0))),
    now: () => Date.now(),
  };
}

const fail = (action, reason, exitCode = 3) => ({ ok: false, action, reason, exitCode });
const keysFailed = (r) => Boolean(r && (r.error || (Number.isInteger(r.status) && r.status !== 0)));

/** herdr 的 turn 在顶层；旧夹具的 status.turn 仅作回退。 */
function readTurn(t) {
  if (Number.isInteger(t?.turn)) return t.turn;
  if (Number.isInteger(t?.status?.turn)) return t.status.turn;
  return null;
}

export async function actionStatus({ term, engine, deps = {} }) {
  const d = { ...defaultDeps(), ...deps };
  const spec = getInputSpec(engine);
  const t = await d.get(term);
  const decided = decideStatus(t, spec);
  const turn = readTurn(t);
  if (decided.state === 'hold') return { ...fail('status', decided.reason), engine, term, status: t?.status ?? null, turn };
  return { ok: true, action: 'status', engine, term, status: t?.status ?? null, statusWord: String(t?.status?.state ?? ''), turn };
}

export async function actionLocate({ term, engine, deps = {} }) {
  const d = { ...defaultDeps(), ...deps };
  const spec = getInputSpec(engine);
  const st = await actionStatus({ term, engine, deps: d });
  if (!st.ok) return { ...st, action: 'locate' };
  const scr = await d.read(term);
  if (!scr || scr.error) return { ...fail('locate', 'read_failed', 4), engine, term };
  // 088 S22（I-198 / C172 ⑤）：herdr 核心崩溃重启后终端 `screen:"inexact"`，`hc read` 恒 `complete:false`——
  // 它只代表更早历史缺失，**不否决当前屏**：locate 照常按输入框结构判定（结构识别不完整仍 fail closed），
  // 贴后逐字核对照常作安全网；`incomplete` 透出供日志与告警。
  const incomplete = scr.complete === false;
  const loc = locateInput(scr.text, spec);
  if (loc.state === 'ambiguous') return { ...fail('locate', loc.reason), engine, term, promptRow: loc.promptRow ?? null, noise: loc.noise === true, incomplete, how: scr.how ?? null, why: scr.why ?? null };
  return { ok: true, action: 'locate', engine, term, state: loc.state, promptRow: loc.promptRow, bodyEndRow: loc.bodyEndRow, text: loc.text, placeholder: loc.state === 'placeholder', noise: loc.noise === true, incomplete, how: scr.how ?? null };
}

export async function actionCopy({ term, engine, deps = {} }) {
  const loc = await actionLocate({ term, engine, deps });
  if (!loc.ok) return { ...loc, action: 'copy' };
  return { ok: true, action: 'copy', engine, term, text: loc.text, placeholder: loc.placeholder, promptRow: loc.promptRow, bodyEndRow: loc.bodyEndRow };
}

/**
 * 删除：先按配置移末尾，再按配置清空并复读。
 * 占位文字同样尝试删除：能删掉说明它是真草稿（必须保留原文供贴回）；删不掉才判占位丢弃。
 */
export async function actionClear({ term, engine, deps = {}, allowInternalBlank = false }) {
  const d = { ...defaultDeps(), ...deps };
  const spec = getInputSpec(engine);
  const first = await actionLocate({ term, engine, deps: d });
  // 框内空行（多段草稿/多封信）普通 locate 判 ambiguous，但「非空」是确定的：清空只需按键直到 ready。
  // 只在 internal_blank 上放宽到「当作非空草稿」，其余失败（菜单/读屏/terminal）原样上报。
  const unreadableDraft = allowInternalBlank === true && !first.ok && first.reason === 'internal_blank';
  if (!first.ok && !unreadableDraft) return { ...first, action: 'clear' };
  // 087 S5（C154 二.4①）：空框里只混着滚轮编码时 `ready` 不算已清空，必须真正发清空键。
  if (first.ok && first.state === 'ready' && first.noise !== true) return { ok: true, action: 'clear', engine, term, cleared: false, was: 'ready' };
  const was = first.ok ? first.state : 'draft';
  // 入口已带噪（含 internal_blank 放宽路径）：清后必须复读确认 `ready && noise !== true` 才算清空。
  let sawNoise = first.noise === true;
  const firstNorm = normalizePlaceholderText(first.ok ? first.text : '');
  let movedKeys = [];
  if (spec.clear.moveToEnd.length) {
    const mv = await d.keys(term, spec.clear.moveToEnd);
    if (keysFailed(mv)) return { ...fail('clear', 'read_failed', 4), engine, term };
    movedKeys = spec.clear.moveToEnd.slice();
  }
  let lastState = was;
  for (let round = 0; round < spec.clear.maxRounds; round += 1) {
    const k = await d.keys(term, spec.clear.keys);
    if (keysFailed(k)) return { ...fail('clear', 'read_failed', 4), engine, term };
    await d.sleep(spec.clear.pollMs);
    const again = await actionLocate({ term, engine, deps: d });
    if (!again.ok && again.reason !== 'internal_blank') return { ...again, action: 'clear' };
    if (!again.ok) { lastState = 'draft'; continue; }
    lastState = again.state;
    if (again.noise === true) sawNoise = true;
    // 带噪时只认「ready 且噪声也消失」：剥噪后空但原始行仍带编码，说明没真正清掉。
    if (sawNoise) {
      if (again.state === 'ready' && again.noise !== true) {
        return { ok: true, action: 'clear', engine, term, cleared: true, was, rounds: round + 1, moveKeys: movedKeys, noiseCleared: true };
      }
      continue;
    }
    // 真草稿与某条占位词同文时，清空会删掉它并露出引擎原生空提示或另一条占位文（与初值不同），同样视为已清空。
    if (
      again.state === 'ready'
      || (again.state === 'placeholder' && was === 'draft')
      || (again.state === 'placeholder' && was === 'placeholder' && normalizePlaceholderText(again.text) !== firstNorm)
    ) {
      return { ok: true, action: 'clear', engine, term, cleared: true, was, rounds: round + 1, moveKeys: movedKeys };
    }
  }
  if (sawNoise) return { ...fail('clear', 'clear_failed', 4), engine, term, moveKeys: movedKeys, noise: true };
  if (was === 'placeholder' && lastState === 'placeholder') {
    return { ok: true, action: 'clear', engine, term, cleared: false, placeholderDropped: true, was, rounds: spec.clear.maxRounds, moveKeys: movedKeys };
  }
  return { ...fail('clear', 'clear_failed', 4), engine, term, moveKeys: movedKeys };
}

/**
 * 粘贴后受限核验（C100 裁决 D）：普通 locate 对框内空行判 ambiguous，粘贴动作则可在「已知完整 payload」
 * 前提下，按本引擎配置的提示符行/框上边界向下收集正文：允许框内空行与软换行拼回，不做全屏找同文。
 * 折叠/半截/多字都只会得到与 payload 不等的文本 → 不匹配；调用方只在 locate 因内部空行/软换行失败时使用。
 */
export function collectPastedInput(text, spec, anchor) {
  const rows = String(text ?? '').replace(/\r/g, '').split('\n');
  const promptRe = buildPromptRegex(spec);
  if (!promptRe) return { ok: false, reason: 'bad_prompt_config' };
  let promptRow = -1;
  for (let i = rows.length - 1; i >= 0; i -= 1) {
    if (promptRe.test(rows[i])) { promptRow = i; break; }
  }
  if (promptRow < 0) return { ok: false, reason: 'no_prompt' };
  const line = rows[promptRow];
  const menuRe = buildMenuRegex(spec);
  if (menuRe && menuRe.test(line)) return { ok: false, reason: 'menu' };
  const m = promptRe.exec(line);
  const right = compile(spec.body.stripRight);
  const restRaw = line.slice(m ? m[0].length : 0);
  const promptRest = (right ? restRaw.replace(right, '') : restRaw).replace(/\s+$/, '');

  let bodyEndRow = -1;
  if (spec.body.end === 'blank') {
    // blank 结束型引擎：最后一条 footer 之前的空行是边界；框内空行不算边界（核验时允许）。
    let footerRow = -1;
    for (let i = rows.length - 1; i > promptRow; i -= 1) {
      const hit = spec.body.footerPatterns.some((p) => {
        const re = compile(p);
        return Boolean(re && re.test(rows[i]));
      });
      if (hit) { footerRow = i; break; }
    }
    bodyEndRow = footerRow < 0 ? rows.length : footerRow;
    if (footerRow >= 0) {
      for (let i = footerRow - 1; i > promptRow; i -= 1) {
        if (isBlank(rows[i])) { bodyEndRow = i; break; }
      }
    }
  } else {
    const endRe = compile(spec.body.endPattern);
    if (!endRe) return { ok: false, reason: 'bad_body_end_config' };
    const ends = [];
    for (let i = promptRow + 1; i < rows.length; i += 1) if (endRe.test(rows[i])) ends.push(i);
    if (ends.length !== 1) return { ok: false, reason: ends.length ? 'ambiguous_body_end' : 'no_body_end' };
    bodyEndRow = ends[0];
  }

  const raw = rows.slice(promptRow + 1, bodyEndRow);
  let lastContent = -1;
  for (let i = 0; i < raw.length; i += 1) if (!isBlank(raw[i])) lastContent = i;
  const cont = compile(spec.body.continuation);
  let out = promptRest;
  for (let i = 0; i <= lastContent; i += 1) {
    const row = raw[i];
    if (isBlank(row)) { out += '\n'; continue; }
    const piece = stripBodyLine(row, spec);
    // 配置续行 = 硬换行；否则视为软换行拼回上一行（不插入换行）。
    if (cont && cont.test(row)) out += `\n${piece}`;
    else out += piece;
  }
  const promptDelta = promptRow - Number(anchor?.promptRow);
  const endDelta = bodyEndRow - Number(anchor?.bodyEndRow);
  const anchored = Number.isInteger(anchor?.promptRow) && Number.isInteger(anchor?.bodyEndRow)
    && (promptDelta === 0 || endDelta === 0 || (promptDelta !== 0 && promptDelta === endDelta));
  if (!anchored) return { ok: false, reason: 'paste_anchor_mismatch' };
  return { ok: true, promptRow, bodyEndRow, text: out.replace(/\s+$/, '') };
}

function comparable(text) {
  // 与 locateInput 一致：去屏幕行尾 padding 与整体尾部空白；保留行首和内部差异。
  return String(text ?? '')
    .replace(/\r/g, '')
    .split('\n')
    .map((line) => line.replace(/\s+$/, ''))
    .join('\n')
    .replace(/\s+$/, '');
}

/**
 * 088 S22（I-196）：单行 payload 的软换行容错口径。
 * 窗格比通知窄时输入框会把一行折成多行；屏幕每行行尾空白被裁掉，所以折行点可能是：
 *   - 原文本来有空格 → 屏幕上消失（行尾空格被裁）；
 *   - 原文没有空格（中文处硬断）→ 本来就不补空格。
 * 因此逐行拼接时在每个行边界允许「吐掉原文一个空格」或「不吐」两种可能，能达到的拼接结果
 * 与 payload 全等才算通过——不做全局空格忽略（不能放宽到「随便缺空格也算对」）。
 * 仅用于「我们自己贴进去的单行 payload」的核对，不参与人类草稿判定。
 */
function softWrapVariants(text) {
  const raw = String(text ?? '').replace(/\r/g, '');
  const foldSpace = raw.replace(/[ \t]*\n[ \t]*/g, ' ').replace(/[ \t]+$/, '');
  const foldJoin = raw.replace(/[ \t]*\n[ \t]*/g, '').replace(/[ \t]+$/, '');
  return foldSpace === foldJoin ? [foldSpace] : [foldSpace, foldJoin];
}

function softWrappedEquals(screenText, payload) {
  const want = comparable(payload);
  if (!want || want.includes('\n')) return false; // 多行 payload 维持严格比对
  const lines = String(screenText ?? '').replace(/\r/g, '').split('\n').map((line) => line.replace(/\s+$/, ''));
  if (lines.length < 2) return false; // 没有折行时走既有严格口径
  let candidates = [''];
  for (const line of lines) {
    const next = [];
    for (const head of candidates) {
      const base = head + line;
      if (!want.startsWith(base)) continue;
      next.push(base);
      if (want[base.length] === ' ') next.push(`${base} `); // 折行点吐掉原文的一个空格
    }
    candidates = next;
    if (candidates.length === 0) return false;
  }
  return candidates.some((c) => c === want);
}

/**
 * 088 S22（I-196）：横向截断探测——窗格窄到只显示左侧一部分且不折行时，屏幕文本是 payload 的真前缀。
 * 这种屏不能判成功（少了后半段），也不能判成人类草稿（它就是我们刚贴的通知），只能判「核对不可信」。
 */
function looksTruncated(screenText, payload) {
  const want = comparable(payload);
  const got = comparable(screenText);
  if (!want || !got || got.includes('\n') || got.length >= want.length) return false;
  const stem = got.replace(/(?:…|\.\.\.)$/, '');
  if (stem.length < 12) return false; // 太短的前缀不足以区分「截断」与「别的内容」
  return want.startsWith(stem);
}

/**
 * 088 S22（I-196）：框内文本是不是投递员自己贴过的邮局通知（含窄窗折行与横向截断残留）。
 * 归一化口径与粘贴核对的软换行容错一致；命中即按残留直接清框，绝不进 `.stash`、不贴回——
 * 否则残留会自动变成「人类草稿」被暂存再贴回，形成卡信循环。
 * 人类正常打字不会以 `[邮局] ` 开头并带「封新信 / 〔通知」字样，判定足够保守。
 */
export function isCourierNotifyResidue(text) {
  const variants = softWrapVariants(text);
  for (const variant of variants) {
    const s = variant.trim();
    if (!s.startsWith('[邮局] ')) continue;
    // 只认邮局通知的实质特征（正文关键词或通知标记），不把“[邮局] 你好”这类任意短前缀当成残留：
    // 未能确认的碎片仍按人稿保守暂存（079 M6d 语义）。40 列以下仍能看到关键词/通知标记，足够判定。
    // I-208：新旧两种文案都认——新文案「你有新信」，旧文案「你有 N 封新信」；窄窗折行/截断后
    // 可能只剩「你有新信」「封新信」或「〔通知 …」，三者任一命中即判残留。
    if (s.includes('你有新信') || s.includes('封新信') || s.includes('〔通知')) return true;
  }
  return false;
}

function collapsedPayloadMatches(text, payload, spec) {
  const rule = spec.paste?.collapsed;
  if (!isObj(rule) || typeof rule.pattern !== 'string') return false;
  const visible = String(text ?? '').trim();
  if (!visible || visible.includes('\n')) return false;
  const re = compile(rule.pattern);
  const match = re?.exec(visible);
  if (!match) return false;
  const groups = match.groups ?? {};
  if (groups.chars != null && Number(groups.chars) !== Array.from(String(payload)).length) return false;
  if (groups.lines != null && Number(groups.lines) !== String(payload).split('\n').length) return false;
  if (groups.extraLines != null && Number(groups.extraLines) !== String(payload).split('\n').length - 1) return false;
  return true;
}

/**
 * 已知完整 payload 的核验（C100 裁决 D）：先走普通 locate 全等；仅当 locate 因「框内空行/软换行」
 * 无法识别时，才按 collectPastedInput 的锚定上边界路径逐字核对。菜单/状态/读屏失败一律不救。
 */
async function verifyKnownPayload(d, term, engine, spec, payload, anchor = null) {
  const loc = await actionLocate({ term, engine, deps: d });
  const want = comparable(payload);
  if (loc.ok) {
    const noise = loc.noise === true;
    if (comparable(loc.text) === want) {
      // 087 S5（D4 / I-184）：剥噪后文本相等但原始行仍带滚轮编码 → 不得认作粘贴成功。
      if (noise) return { ok: false, via: 'locate', reason: 'sgr_noise', noise: true };
      return { ok: true, via: 'locate', reason: null };
    }
    if (collapsedPayloadMatches(loc.text, payload, spec)) {
      if (noise) return { ok: false, via: 'collapsed', reason: 'sgr_noise', noise: true };
      return { ok: true, via: 'collapsed', reason: null };
    }
    // 088 S22（I-196）：单行 payload 折行容错（窗格窄时的正常现象，两种还原口径任一全等即通过）。
    if (softWrappedEquals(loc.text, payload)) {
      if (noise) return { ok: false, via: 'soft_wrap', reason: 'sgr_noise', noise: true };
      return { ok: true, via: 'soft_wrap', reason: null };
    }
    if (looksTruncated(loc.text, payload)) return { ok: false, via: 'locate', reason: 'verify_truncated', truncated: true };
    return noise ? { ok: false, via: 'locate', reason: null, noise: true } : { ok: false, via: 'locate', reason: null };
  }
  if (!['internal_blank', 'unexpected_body_line'].includes(loc.reason)) return { ok: false, via: 'locate', reason: loc.reason };
  if (!anchor) return { ok: false, via: 'locate', reason: 'paste_anchor_missing' };
  const scr = await d.read(term);
  if (!scr || scr.error) return { ok: false, via: 'read', reason: 'read_failed' };
  // 088 S22（I-198 / C172 ⑤）：`complete:false` 不否决当前屏——逐字核对本身就是安全网（对不上仍 paste_mismatch）。
  const incomplete = scr.complete === false;
  const pasted = collectPastedInput(scr.text, spec, anchor);
  // anchored_body 路径没有 locate 的 noise 字段：直接对原始屏行同口径重算。
  const rows = String(scr.text ?? '').replace(/\r/g, '').split('\n');
  const noise = pasted.ok ? inputRegionHasSgrNoise(rows, pasted.promptRow, pasted.bodyEndRow) : false;
  const matched = Boolean(pasted.ok) && (comparable(pasted.text) === want || softWrappedEquals(pasted.text, payload));
  if (matched && noise) return { ok: false, via: 'anchored_body', reason: 'sgr_noise', noise: true, incomplete };
  return { ok: matched, via: 'anchored_body', reason: pasted.ok ? null : pasted.reason, noise, incomplete };
}

/** 粘贴：仅 ready/placeholder；贴后复读全等，mismatch 不重试覆盖。
 * 结果带 phase：precheck = 尚未调用粘贴原语（框内只可能是人类内容，调用方不得盲清）；
 * pasted = 已按过键（清噪/粘贴；可能留有半截信件，调用方按既有失败链清场）。
 * 087 S5（I-184）：框内带滚轮编码时贴前先清；贴后仍见噪（text 已等但 raw 行不干净）则清框重贴一次，
 * 仍有噪 → paste_sgr_noise。纯 paste_mismatch（无噪）仍一次性，绝不重贴（081 E5 红线）。 */
export async function actionPaste({ term, engine, text, deps = {} }) {
  const d = { ...defaultDeps(), ...deps };
  const spec = getInputSpec(engine);
  const payload = String(text ?? '');
  if (!payload) return { ...fail('paste', 'empty_text', 2), engine, term, phase: 'precheck' };
  const usable = (b) => b.state === 'ready' || b.state === 'placeholder';
  const clearBox = async () => {
    const scrub = await actionClear({ term, engine, deps: d, allowInternalBlank: true });
    if (!scrub.ok) return scrub;
    const again = await actionLocate({ term, engine, deps: d });
    if (!again.ok) return again;
    if (!usable(again)) return { ...fail('paste', 'not_ready'), state: again.state, why: 'noise_clear_unverified' };
    return again;
  };
  const pasteOnce = async () => {
    const pr = await d.paste(term, payload);
    if (pr && pr.ok === true) return null;
    const why = pr?.error ? String(pr.error).slice(0, 80) : String(pr?.reason ?? 'paste_failed');
    return { ...fail('paste', 'paste_failed', 4), engine, term, phase: 'pasted', detail: why };
  };

  let before = await actionLocate({ term, engine, deps: d });
  if (!before.ok) return { ...before, action: 'paste', phase: 'precheck' };
  if (!usable(before)) {
    return { ...fail('paste', 'not_ready'), engine, term, state: before.state, phase: 'precheck' };
  }
  // ready/placeholder 但原始行带噪：空框里可能只有滚轮编码，先按引擎规则清空再贴。
  if (before.noise === true) {
    const refreshed = await clearBox();
    if (!refreshed.ok) {
      return { ...fail('paste', 'paste_sgr_noise', 4), engine, term, phase: 'pasted', why: 'noise_clear_failed', detail: refreshed.reason ?? null };
    }
    before = refreshed;
  }
  const first = await pasteOnce();
  if (first) return first;

  let anchor = { promptRow: before.promptRow, bodyEndRow: before.bodyEndRow };
  let repasted = false;
  let deadline = d.now() + spec.paste.timeoutMs;
  for (;;) {
    const last = await verifyKnownPayload(d, term, engine, spec, payload, anchor);
    if (last.ok) return { ok: true, action: 'paste', engine, term, phase: 'pasted', pasted: true, verifiedVia: last.via, anchor };
    if (last.reason === 'read_failed' || last.reason === 'read_incomplete') {
      return { ...fail('paste', last.reason, 4), engine, term, phase: 'pasted' };
    }
    // 088 S22（I-196）：横向截断 = 核对不可信（不判成功，也不当 human 草稿）。
    // 保持既有 hold 语义（仍为 paste_mismatch，不新增相位/挂号理由），另带 truncated / unverifiable 供调用方识别；
    // 重贴无用，立即返回。
    if (last.truncated === true) {
      return { ...fail('paste', 'paste_mismatch', 4), engine, term, phase: 'pasted', why: 'verify_truncated', truncated: true, unverifiable: true };
    }
    // 剥噪后文本相等/不等但原始行仍带滚轮编码：核实不可信 → 清框重贴一次（只一次）。
    if (last.reason === 'sgr_noise' || last.noise === true) {
      if (repasted) return { ...fail('paste', 'paste_sgr_noise', 4), engine, term, phase: 'pasted', why: 'sgr_noise' };
      const refreshed = await clearBox();
      if (!refreshed.ok) {
        return { ...fail('paste', 'paste_sgr_noise', 4), engine, term, phase: 'pasted', why: 'noise_clear_failed', detail: refreshed.reason ?? null };
      }
      before = refreshed;
      anchor = { promptRow: before.promptRow, bodyEndRow: before.bodyEndRow };
      const again = await pasteOnce();
      if (again) return again;
      repasted = true;
      deadline = d.now() + spec.paste.timeoutMs; // 重贴后重新开一段有界窗口，不无限轮询。
      continue;
    }
    // reason=null 表示 locate 成功但文本尚不相等（旧帧/渐进渲染）：在有界窗口内继续复读。
    if (last.reason != null && !['internal_blank', 'unexpected_body_line'].includes(last.reason)) {
      return { ...fail('paste', 'paste_mismatch', 4), engine, term, phase: 'pasted' };
    }
    if (d.now() >= deadline) break;
    await d.sleep(spec.paste.pollMs);
  }
  return { ...fail('paste', 'paste_mismatch', 4), engine, term, phase: 'pasted', expectedLen: comparable(payload).length };
}

/**
 * 提交：按键后以 turn 递增或状态离开 idle/done 为成功；超时即失败（不假成功）。
 * opts.expectText：给出时先定位核对输入框仍是这封信，否则 not_ready（防空框/菜单被回车确认）。
 */
export async function actionSubmit({ term, engine, deps = {}, expectText = null, pasteAnchor = null }) {
  const d = { ...defaultDeps(), ...deps };
  const spec = getInputSpec(engine);
  if (expectText != null) {
    // 提交前核对框内仍是这封已知信件（含框内空行的多段正文）；不是 → 零按键 fail closed。
    const seen = await verifyKnownPayload(d, term, engine, spec, String(expectText), pasteAnchor);
    if (!seen.ok) {
      // 087 S5（D4 / I-184）：框内原始行仍带滚轮编码 → 零按键（绝不发 enter）；按确定未提交上报。
      if (seen.reason === 'sgr_noise' || seen.noise === true) {
        return { ...fail('submit', 'not_ready'), engine, term, why: 'sgr_noise', noise: true };
      }
      return { ...fail('submit', 'not_ready'), engine, term, why: seen.reason ?? null };
    }
  }
  const st = await actionStatus({ term, engine, deps: d });
  if (!st.ok) return { ...st, action: 'submit' };
  const beforeWord = String(st.status?.state ?? '').toLowerCase();
  const beforeTurn = st.turn ?? null;
  let k;
  try { k = await d.keys(term, spec.submit.keys); } catch { k = { error: 'submit_transport' }; }
  if (keysFailed(k)) return { ...fail('submit', 'submit_transport', 4), engine, term, uncertain: true, sideEffectPossible: true, detail: String(k?.error ?? '') };
  const deadline = d.now() + spec.submit.timeoutMs;
  for (;;) {
    await d.sleep(spec.submit.pollMs);
    let t;
    // Enter 已按出：轮询读失败同样可能已提交，按 uncertain 上报，绝不落 internal_error 回队重投。
    try { t = await d.get(term); } catch { return { ...fail('submit', 'submit_transport', 4), engine, term, uncertain: true, sideEffectPossible: true, detail: 'submit_poll_failed' }; }
    if (t && !t.error) {
      const word = String(t.status?.state ?? '').toLowerCase();
      const turn = readTurn(t);
      // C105 B2：turn 递增是「Enter 已被接受」的最强证据，必须先于 holdStates。
      // 回合已开始后 agent 因 AskUserQuestion 转 blocked，不能被当成确定拒投而回队重投。
      if (beforeTurn != null && turn != null && turn > beforeTurn) {
        return { ok: true, action: 'submit', engine, term, submitted: true, turn };
      }
      if (spec.status.holdStates.includes(word)) {
        return { ...fail('submit', word), engine, term };
      }
      if (['idle', 'done'].includes(beforeWord) && word && !['idle', 'done'].includes(word)) {
        return { ok: true, action: 'submit', engine, term, submitted: true, state: word };
      }
      // 084 D7（I-171）：working 时只有命中引擎专属排队证据才算确定送达；
      // 未配置排队证据的引擎或未命中一律继续轮询，超时仍按 uncertain 上报。
      if (beforeWord === 'working' && spec.submit.queuedEvidence && word === 'working') {
        let scr = null;
        try { scr = await d.read(term); } catch { scr = null; }
        // 088 S22（I-198 / C172 ⑤）：排队证据只看当前屏，不要求 complete。
        if (scr && !scr.error) {
          const hit = matchQueuedEvidence(scr.text, spec, expectText);
          if (hit.matched) {
            return { ok: true, action: 'submit', engine, term, submitted: true, queued: true, state: 'working', queuedVia: hit.via };
          }
        }
      }
    }
    if (d.now() >= deadline) break;
  }
  return { ...fail('submit', 'submit_timeout', 4), engine, term, uncertain: true, sideEffectPossible: true };
}
