// 输入框识别（阶段 079 S2 · D4）：带样式读屏 + 移植识别器 + 纯文本安全回退
//
// Adapted from Ovis shared/input-row.ts, MIT License, Copyright (c) 2026 devswha
// （Ovis 快照：ref/ovis-src/shared/input-row.ts，只读参考。本文件移植本阶段五引擎所需子集：
//   `screenFromAnsi` 全量移植；识别器移植 claudeInputRow / codexInputRow / piInputRow
//   （stock + powerline）/ agyInputRow，并按 Ovis kimiInputRow 的 boxRow 圆角框规则实现 kimi；
//   typed 正证据判定（REPORTS_TYPED，原 TYPED_COLOURS 所录引擎均不在本子集，故键入色只认终端
//   默认前景）。移植时统一扩展出参 spans（草稿区域行 + 起始列），用于按 D4「draftText 由纯文本
//   在识别出的输入框区域内抽取」定位区域；识别语义与原实现逐条对应，不得自行改判。）
//
// D4 语义（contract 079）：
//   - readStyledScreen(term, {socketPath, timeoutMs, connectFn})：连 Ovis 适配 socket 取 ANSI 可见屏
//     （每连接一请求，行式 JSON `{"id":…,"method":"pane.read","params":{pane_id,source:"visible",
//     format:"ansi"}}`，不带 jsonrpc 字段；响应行按 id 匹配取 `result.read.text`；超时默认 3s）；
//     任何失败返回 null，绝不抛错。socketPath：显式传入最优先；否则 OVIS_ADAPTER_SOCKET；
//     否则 ~/.config/ovis/herdr-core.sock（os.homedir() 展开）。测试环境（HC_BIN 已设且未显式给
//     socketPath）直接返回 null——与 pty-lock.mjs::pasteTextNoEnter 的 mock_hc_env 守卫同型的隔离
//     硬守卫，绝不误连宿主机 socket。
//   - screenFromAnsi(ansiText)：SGR 状态机（dim/italic/inverse/前景色，含 38;5;N、38;2;r;g;b 与
//     38:2::r:g:b 冒号形），一绘制字符一格，其余转义丢弃，行尾空白剥离。
//   - recognizeInputRow(engine, ansiText, plainText) → { state, draftText, typed, mode }：
//     有样式屏（ansiText 非空）→ 移植识别器（mode='styled'）；draftText 取识别出的输入框区域行文本
//     （剥框线 │、逐行 trim、上限 16384，与 pty-lock.mjs 同一上限）；typed 只认默认前景且非
//     dim/italic/inverse 的正证据（REPORTS_TYPED 仅 codex/pi/kimi；claude/agy 恒 false）——
//     幽灵文字（claude `Try "…"` 占位、建议回复等 dim/非键入色字符）不计入草稿。全空白屏与未知引擎
//     → unknown。无样式屏（ansiText 空缺，socket 不可达）→ 纯文本安全回退（mode='plain'）：
//     找不到该引擎提示符 → gone；找到且空/已知占位 → ready；找到且非空 → draft（安全方向，
//     typed=false）。已知占位族（Try "…"、对话框编号选项、Auto mode 等）与
//     pty-lock.mjs::extractPromptDraftFromScreen 同一判定族；纯文本无法区分的幽灵一律按草稿处理
//     （D-022 第 8 条 ④）。
//   - matchesFoldMarkers(foldMarkers, draftText)：草稿含 engines.json mail.foldMarkers 折叠占位
//     → true（D3 门禁 hold:draft_unrecoverable 的判据，courier 消费）。

import { createConnection } from 'node:net';
import { homedir } from 'node:os';
import { join } from 'node:path';
import { getEngineSpec } from './engines.mjs';

/** 输入框状态（D4 / Ovis InputRowState 同名同义）。 */
export const INPUT_ROW_STATES = ['ready', 'covered', 'draft', 'gone', 'unknown'];

/** 草稿文本上限（与 pty-lock.mjs PROMPT_DRAFT_MAX_CHARS 同值：防屏残渣撑爆暂存与粘贴帧）。 */
const DRAFT_MAX_CHARS = 16_384;

/**
 * 解析 Ovis 适配 socket 路径：显式 socketPath > OVIS_ADAPTER_SOCKET >
 * ~/.config/ovis/herdr-core.sock（os.homedir() 展开）。纯字符串运算，永不抛错。
 */
export function resolveAdapterSocketPath(explicit) {
  if (explicit) return String(explicit);
  if (process.env.OVIS_ADAPTER_SOCKET) return process.env.OVIS_ADAPTER_SOCKET;
  return join(homedir(), '.config', 'ovis', 'herdr-core.sock');
}

/** 单请求读 socket（每连接一请求，行式 JSON，无 jsonrpc 字段）：返回原始响应文本，任何失败 resolve null。 */
function rawSocketRead(socketPath, request, timeoutMs) {
  return new Promise((resolve) => {
    let sock;
    let buf = '';
    let done = false;
    const finish = (value) => {
      if (done) return;
      done = true;
      clearTimeout(timer);
      try { sock.destroy(); } catch { /* 已断开 */ }
      resolve(value);
    };
    const timer = setTimeout(() => finish(null), timeoutMs);
    try {
      sock = createConnection(socketPath);
    } catch {
      clearTimeout(timer);
      return resolve(null);
    }
    sock.on('connect', () => {
      try { sock.write(`${JSON.stringify(request)}\n`); } catch { finish(null); }
    });
    sock.on('data', (chunk) => {
      buf += chunk.toString('utf8');
      if (buf.includes('\n')) finish(buf); // 已有完整响应行即可：id 匹配与解析交给上层
    });
    sock.on('error', () => finish(null));
    sock.on('close', () => finish(buf.includes('\n') ? buf : null));
  });
}

/**
 * 带样式读屏（D4）：连 Ovis 适配 socket 对终端 term 发一次只读 `pane.read`
 * （source=visible, format=ansi），返回 `result.read.text`（带 SGR 的可见屏文本）。
 * opts.connectFn(request) 注入时替代真 socket（request 为 {id,method,params}，返回原始
 * 响应文本或 null）；opts.timeoutMs 默认 3000；HC_BIN 已设且未显式给 socketPath ⇒ 直接返回
 * null（测试隔离硬守卫）。任何失败返回 null，绝不抛错。
 */
export async function readStyledScreen(term, opts = {}) {
  try {
    const explicit = opts?.socketPath ? String(opts.socketPath) : '';
    if (!explicit && process.env.HC_BIN) return null; // mock_hc_env：测试环境绝不真连
    const request = {
      id: `ch-${Date.now().toString(36)}-${Math.random().toString(36).slice(2, 8)}`,
      method: 'pane.read',
      params: { pane_id: String(term ?? ''), source: 'visible', format: 'ansi' },
    };
    const timeoutMs = Number(opts?.timeoutMs) > 0 ? Number(opts.timeoutMs) : 3_000;
    let raw;
    if (typeof opts?.connectFn === 'function') {
      raw = await opts.connectFn(request);
    } else {
      raw = await rawSocketRead(resolveAdapterSocketPath(explicit), request, timeoutMs);
    }
    if (typeof raw !== 'string' || !raw) return null;
    for (const line of raw.split('\n')) {
      const trimmed = line.trim();
      if (!trimmed) continue;
      let msg;
      try { msg = JSON.parse(trimmed); } catch { continue; }
      if (msg?.id !== request.id) continue;
      const text = msg?.result?.read?.text;
      return typeof text === 'string' ? text : null;
    }
    return null;
  } catch {
    return null;
  }
}

// ---------- screenFromAnsi（Ovis 原样移植） ----------

// ANSI 转义词法（Ovis 原版为含控制字符的正则字面）：为避免 no-control-regex 静态误报，改由
// fromCharCode 构造同一模式（语义逐字对应：CSI 捕获参数与终止字节、OSC、其余单字符转义）。
const ESC = String.fromCharCode(27);
const BEL = String.fromCharCode(7);
const ESCAPE = new RegExp(
  `${ESC}(?:\\[([0-?]*)[ -/]*([@-~])|\\][^${BEL}${ESC}]*(?:${BEL}|${ESC}\\\\)|[@-Z\\\\-_])`,
  'g',
);
/** 首次使用时创建（运行时须有 Intl.Segmenter；无则退化 Array.from）。 */
let graphemes;

function characters(text) {
  if (typeof Intl.Segmenter === 'function') graphemes ??= new Intl.Segmenter(undefined, { granularity: 'grapheme' });
  return graphemes ? Array.from(graphemes.segment(text), ({ segment }) => segment) : Array.from(text);
}

/**
 * Ovis `pane.read`（format=ansi）返回的屏文本 → 识别器读取的快照：一绘制字符一格（含 SGR 属性），
 * 其余转义丢弃，行尾空白剥离。与 ref/ovis-src/shared/input-row.ts::screenFromAnsi 逐条对应。
 */
export function screenFromAnsi(text) {
  const rows = String(text ?? '').split('\n').map((line) => {
    const cells = [];
    let dim = false;
    let italic = false;
    let inverse = false;
    let fgDefault = true;
    let fg;
    const draw = (piece) => {
      for (const char of characters(piece.replace(/\r/g, ''))) {
        cells.push({ char, dim, italic, inverse, fgDefault, ...(fg === undefined ? {} : { fg }) });
      }
    };
    let offset = 0;
    for (const match of line.matchAll(ESCAPE)) {
      draw(line.slice(offset, match.index));
      offset = match.index + match[0].length;
      if (match[2] !== 'm') continue;
      const codes = (match[1] || '0').split(';');
      for (let index = 0; index < codes.length; index++) {
        const code = codes[index];
        // 冒号形颜色参数（38:2::r:g:b）整体算一个参数
        const head = Number(code.split(':')[0] || 0);
        if (head === 38 || head === 48 || head === 58) {
          // 冒号形颜色参数（38:2::r:g:b）整体算一个参数；非冒号形按下一码 5→2 参数 / 2→4 参数折叠
          let span = 0;
          if (!code.includes(':')) {
            if (codes[index + 1] === '5') span = 2;
            else if (codes[index + 1] === '2') span = 4;
          }
          if (head === 38) {
            fgDefault = false;
            fg = code.includes(':')
              ? code.split(':').slice(1).filter(Boolean).join(';')
              : codes.slice(index + 1, index + 1 + span).join(';');
          }
          index += span;
        } else if (head === 0) { dim = false; italic = false; inverse = false; fgDefault = true; fg = undefined; }
        else if (head === 2) dim = true;
        else if (head === 22) dim = false;
        else if (head === 3) italic = true;
        else if (head === 23) italic = false;
        else if (head === 7) inverse = true;
        else if (head === 27) inverse = false;
        else if (head === 39) { fgDefault = true; fg = undefined; }
        else if ((head >= 30 && head <= 37) || (head >= 90 && head <= 97)) { fgDefault = false; fg = String(head); }
      }
    }
    draw(line.slice(offset));
    return { text: cells.map((cell) => cell.char).join('').trimEnd(), cells };
  });
  return { cols: Math.max(0, ...rows.map((row) => row.cells.length)), rows };
}

// ---------- 识别器（Ovis 移植 + spans 出参扩展） ----------

/** pi 一族的整宽横线。 */
const RULE = /^─{10,}$/;
const blank = (cell) => cell.char.trim() === '';
const filled = (screen) => screen.rows.flatMap((row, index) => (row.text.trim() === '' ? [] : [index]));
const cellsFrom = (row, index) => row.cells.slice(index);
const blankOr = (cells, test) => cells.every((cell) => blank(cell) || test(cell));
/** spans 出参：记录草稿区域 {row, col}（col 为该行草稿内容起始列）；仅在识别为 draft 的分支记录。 */
const pushSpan = (spans, row, col) => { if (spans) spans.push({ row, col }); };

const CLAUDE_SOLID_RULE = /^[─━]{8,}$/;
/** 具名会话的横线带标签（`──── my-session ─`）。 */
const CLAUDE_LABELED_RULE = /^─{2,}\s.*─$/;
/** Claude 的 IDE pill（`❯` 之后的 `[⧉ …]`）不是输入。 */
const CLAUDE_IDE_PILL = /^[ \u00a0]?\[⧉ [^\]\n]+\] ?/;
/** Claude 新会话提示整行占据输入行（NO_COLOR 下无 dim）。 */
const CLAUDE_TIP_ROW = /^Try "[^"]+"$/;

/**
 * Claude Code（Ovis claudeInputRow 原样移植 + spans）：屏幕最后两条横线之间是输入框；框内 `❯`
 * 之后只有 Claude 自绘灰字（建议/提示）与首个灰字符上的 inverse 光标 ⇒ 空框；粘贴占位
 * `[Pasted text #N` / `[Image #N` 是内容；横线对消失（面板/对话框顶替）⇒ gone。
 */
export const claudeInputRow = (screen, _typed, spans) => {
  const rule = (text) => CLAUDE_SOLID_RULE.test(text.trim()) || CLAUDE_LABELED_RULE.test(text.trim());
  let end = screen.rows.length - 1;
  while (end >= 0 && !rule(screen.rows[end].text)) end--;
  if (end < 0) return 'gone';
  let start = end - 1;
  while (start >= 0 && !rule(screen.rows[start].text)) start--;
  if (start < 0) return 'gone';
  const box = screen.rows.slice(start + 1, end);
  const first = box[0];
  if (!first?.text.startsWith('❯')) {
    // `!` bang 前缀模式：内容仍是草稿
    if (first?.text.startsWith('!')) { pushSpan(spans, start + 1, 1); return 'draft'; }
    return 'gone';
  }
  const afterPrompt = first.text.slice(1);
  const pill = CLAUDE_IDE_PILL.exec(afterPrompt)?.[0] ?? '';
  const words = [afterPrompt.slice(pill.length), ...box.slice(1).map((row) => row.text)].join('\n');
  if (words.trim() === '') return 'ready';
  if (/\[(?:Pasted text #\d+|Image #\d+)/.test(words)) {
    pushSpan(spans, start + 1, 1 + Array.from(pill).length);
    for (let index = start + 2; index < end; index++) pushSpan(spans, index, 0);
    return 'draft';
  }
  // NO_COLOR 下提示不 dim：只有「框内仅此一行提示形 + 整屏无任何颜色」才判 ready
  const colorless = screen.rows.every((row) => row.cells.every((cell) => cell.fgDefault && !cell.dim));
  if (box.length === 1 && colorless && CLAUDE_TIP_ROW.test(words.trim())) return 'ready';
  let cursor = false;
  let grey = false;
  let firstSeen = false;
  const skip = 1 + Array.from(pill).length;
  for (const [index, row] of box.entries()) {
    for (const cell of cellsFrom(row, index === 0 ? skip : 0)) {
      if (blank(cell)) continue;
      if (cell.dim) grey = true;
      else if (!firstSeen && cell.inverse) cursor = true;
      else {
        pushSpan(spans, start + 1, skip);
        for (let i = start + 2; i < end; i++) pushSpan(spans, i, 0);
        return 'draft';
      }
      firstSeen = true;
    }
  }
  if (cursor && !grey) {
    pushSpan(spans, start + 1, skip);
    for (let i = start + 2; i < end; i++) pushSpan(spans, i, 0);
    return 'draft';
  }
  return 'ready';
};

/** 看似 composer 的行下方的 picker/field 提示（/rename 的输入框等）。 */
const CODEX_HINT = /\besc (back|cancel|close|exit|dismiss)\b|\bq close\b|\benter (select|submit|save|continue|open|resume)\b/;

/**
 * Codex（Ovis codexInputRow 原样移植 + spans 扩展）：最底的 `› ` 行（Ultra 档为 `» `；编号选项
 * `› 1.` 不是），标记不 inverse，其后空白或 dim（占位轮换永不匹配），下方无 picker/field 提示，
 * 且下 4 行内有 `? for shortcuts`（composer 有字时提示消失）。spans 扩展：composer 有字时把
 * 标记行下方连续的 `  ` 两空格缩进续行一并记入草稿区域（遇空行/其他行即止——codex 底栏状态行
 * 恰为空行后的缩进行，故不被并入）。
 */
export const codexInputRow = (screen, typed, spans) => {
  const rows = filled(screen);
  const candidates = rows.filter((index) => {
    const text = screen.rows[index].text;
    // `»` 是 Ultra reasoning effort 的 composer 标记（Codex 0.164+）；列表光标保持 `›`
    return /^[›»](?: |$)/.test(text) && !/^[›»] \d+\./.test(text);
  });
  const at = candidates.at(-1);
  if (at === undefined) return 'gone';
  const row = screen.rows[at];
  if (row.cells[0]?.inverse) return 'gone';
  const below = rows.filter((index) => index > at).map((index) => screen.rows[index].text);
  if (below.some((text) => CODEX_HINT.test(text) || /^[↑↓]$/.test(text.trim()))) return 'gone';
  if (!blankOr(cellsFrom(row, 2), (cell) => cell.dim)) {
    // 只有 composer（Codex 总在其 model/folder 行之上绘制；`›` 行下面空无一物的是历史消息不是框），
    // 且无 `? for shortcuts` 提示（composer 有字时消失）：NO_COLOR 的占位不是草稿
    if (below.length > 0 && !below.slice(0, 4).some((text) => text.includes('? for'))) typed?.push(...cellsFrom(row, 2));
    pushSpan(spans, at, 2);
    for (let index = at + 1; index < screen.rows.length && /^ {2}\S/.test(screen.rows[index].text); index++) {
      pushSpan(spans, index, 2);
    }
    return 'draft';
  }
  return below.slice(0, 4).some((text) => text.includes('? for')) ? 'ready' : 'covered';
};

// ---- pi（stock 与 powerline 两种脚注布局，Ovis piInputRow / piStockInputRow / piPowerlineInputRow 原样移植） ----

/**
 * pi：编辑器是屏幕最后两条整宽横线之间的唯一空行，其下 1–3 行脚注（目录与分支、context 与模型）
 * 且无自动补全（`→ `）。脚注在每个对话框下都在，单靠它证明不了什么；对话框以上方一条横线收尾、
 * 内容缩进、横线间多行。脚注更多（扩展的状态行）⇒ fail safe。
 */
export const piInputRow = (screen, typed, spans) => {
  const stock = piStockInputRow(screen, typed, spans);
  return stock === 'gone' ? piPowerlineInputRow(screen, typed, spans) : stock;
};

const piStockInputRow = (screen, typed, spans) => {
  const rows = filled(screen);
  const text = (index) => screen.rows[index].text;
  const rules = rows.filter((index) => RULE.test(text(index)));
  const lower = rules.at(-1);
  if (lower === undefined) return 'gone';
  const footer = rows.filter((index) => index > lower);
  if (footer.length < 1 || footer.length > 4) return 'gone';
  if (footer.some((index) => /^\s*→ /.test(text(index)))) {
    // 自动补全打开：编辑器横线间仍是草稿区域
    const upperNow = rules.filter((index) => index < lower).at(-1);
    if (upperNow !== undefined) for (let index = upperNow + 1; index < lower; index++) pushSpan(spans, index, /^\s*> /.test(text(index)) ? /^\s*> /.exec(text(index))[0].length : 0);
    return 'draft';
  }
  if (footer.length > 3) return 'gone';
  const upper = rules.filter((index) => index < lower).at(-1);
  if (upper === undefined) return 'gone';
  const inner = Array.from({ length: lower - upper - 1 }, (_, offset) => text(upper + 1 + offset));
  if (inner.length === 1 && inner[0].trim() === '') return 'ready';
  // 草稿检查（给 typed）也收录带前导空格的行（缩进片段）；只有对话框的搜索行（`> `）加彩色
  // 选择光标（`→ `，pi 用终端本色画：键入文本取终端本色）不算
  const cursor = (index) => {
    const at = /^\s*→ /.exec(text(index))?.[0].indexOf('→') ?? -1;
    return at >= 0 && screen.rows[index].cells[at]?.fgDefault === false;
  };
  const dialog = Array.from({ length: lower - upper - 1 }, (_, offset) => upper + 1 + offset).some(cursor)
    && inner.some((row) => /^\s*>(?: |$)/.test(row));
  if (inner.length > 0 && inner.length <= 6
    && (typed === undefined ? inner.every((row) => !row.startsWith('  ')) : !dialog)
    && inner.some((row) => row.trim() !== '') && !inner.some((row) => row.trim() === '>')) {
    pushSpan(spans, upper + 1, /^\s*> /.test(inner[0]) ? /^\s*> /.exec(inner[0])[0].length : 0);
    for (let index = upper + 2; index < lower; index++) pushSpan(spans, index, 0);
    if (typed !== undefined) for (let index = upper + 1; index < lower; index++) typed.push(...screen.rows[index].cells);
    return 'draft';
  }
  return 'gone';
};

/** pi-powerline-footer 扩展的编辑器边框：缩进一列的横线，编辑器滚动处行首为 `↑`/`↓`。 */
const POWERLINE_RULE = /^ [↑↓─]─{9,}$/;

/**
 * pi + pi-powerline-footer 扩展（0.22.0）：状态栏在编辑器上方，编辑器两条边框是屏幕最后两行；
 * 首行以 ` > ` 起头（bash 模式 ` $ `），其余 `   `；除提示符外空无一物即空框。下边框之下只有扩展的
 * 上一提示行（` ↳ `）可收；其他一律 fail safe。
 */
const piPowerlineInputRow = (screen, typed, spans) => {
  const rows = filled(screen);
  const text = (index) => screen.rows[index].text;
  const last = rows.at(-1);
  const lower = last !== undefined && /^ ↳ /.test(text(last)) ? rows.at(-2) : last;
  if (lower === undefined || !POWERLINE_RULE.test(text(lower))) return 'gone';
  const upper = rows.filter((index) => index < lower && POWERLINE_RULE.test(text(index))).at(-1);
  if (upper === undefined || lower - upper < 2) return 'gone';
  const inner = Array.from({ length: lower - upper - 1 }, (_, offset) => upper + 1 + offset);
  if (!/^ [>$](?: |$)/.test(text(inner[0])) || inner.slice(1).some((index) => !/^ {3}|^$/.test(text(index)))) return 'gone';
  if (inner.length === 1 && text(inner[0]).trim().length === 1) return 'ready';
  for (const index of inner) {
    pushSpan(spans, index, 3);
    if (typed !== undefined) {
      typed.push(...cellsFrom(screen.rows[index], 3).map((cell) => (cell.inverse ? { ...cell, inverse: false } : cell)));
    }
  }
  return 'draft';
};

/**
 * 080 S5（I-122）：agy 新会话占位整箱判定。agy 1.5.20 新会话输入框内画的是暗色占位
 * `> Auto mode: … (shift+tab to cycle)`（`>` 亮蓝、正文 38;5;8 灰）；真键入的草稿一律终端默认前景。
 * 样式优先：正文任一默认前景可视字符（非 dim/italic/inverse）= 真草稿，绝不判占位；全部为暗色/
 * 灰色 → 占位。整屏无色（NO_COLOR）时样式无信息，才用与纯文本路径同族的已知占位文字兜底。
 */
const agyBoxIsPlaceholder = (screen, box, text) => {
  const promptCol = text(box[0]).indexOf('>') + 1;
  const cells = [...screen.rows[box[0]].cells.slice(promptCol), ...box.slice(1).flatMap((index) => screen.rows[index].cells)];
  const visible = cells.filter((cell) => /\S/.test(cell.char));
  if (visible.length === 0) return false; // 空框走既有 ready 分支
  const typedLike = visible.some((cell) => cell.fgDefault && !cell.dim && !cell.italic && !cell.inverse);
  if (!typedLike) return true; // 全是暗色/灰色占位样式
  // 整屏无色（NO_COLOR）才是「样式无信息」：只把整屏去色的采集屏当作文字族兜底前提。
  const colorless = screen.rows.every((row) => row.cells.every((cell) => cell.fgDefault && !cell.dim));
  if (!colorless) return false; // 屏上有颜色信息时只认样式，绝不做文字匹配
  const content = [text(box[0]).slice(promptCol), ...box.slice(1).map((index) => text(index))].join('\n');
  return matchesPlainPlaceholder(content);
};

/**
 * agy（Ovis agyInputRow 原样移植 + spans）：最底一对顶格整宽横线之间一行，该行恰为 `>`，其下一行
 * 有 `? for shortcuts`。多数面板画在框下且留空框（covered）；picker 行（`> Agent Mode`）也以 `>`
 * 起头。
 */
export const agyInputRow = (screen, _typed, spans) => {
  const rows = filled(screen);
  const text = (index) => screen.rows[index].text;
  const rules = rows.filter((index) => /^─{10,}$/.test(text(index)));
  for (let position = rules.length - 1; position >= 1; position--) {
    const upper = rules[position - 1];
    const lower = rules[position];
    const box = rows.filter((index) => index > upper && index < lower);
    if (box.length === 0 || !text(box[0]).startsWith('>') || !box.slice(1).every((index) => text(index).startsWith('  '))) continue;
    if (text(box[0]).trim() !== '>' || box.length > 1) {
      if (agyBoxIsPlaceholder(screen, box, text)) return 'ready'; // 080 S5：暗色占位 ≠ 草稿
      pushSpan(spans, box[0], text(box[0]).indexOf('>') + 1);
      for (const index of box.slice(1)) pushSpan(spans, index, 0);
      return 'draft';
    }
    const after = rows.filter((index) => index > lower);
    return after.length === 1 && text(after[0]).includes('? for shortcuts') ? 'ready' : 'covered';
  }
  return 'gone';
};

// ---- kimi（Ovis kimiInputRow 的 boxRow 圆角框规则：`│ > ` 于 ╭╮/╰╯ 圆角框内） ----

const BOX_MAX_ROWS = 8;

/**
 * Ovis boxRow 原样移植 + spans：自底向上找 mark 行，其上一填充行合 above、下方 BOX_MAX_ROWS 内
 * 合 below 的底框；框内字符（去 `│`）全空白即 ready，否则 draft。spans：标记行从 mark 长度列起，
 * 续行剥 `│ ` 框边（col=2）。
 */
const boxRow = (screen, mark, above, below, typed, spans) => {
  const rows = filled(screen);
  const text = (index) => screen.rows[index].text;
  for (let position = rows.length - 1; position >= 1; position--) {
    const index = rows[position];
    const found = mark.exec(text(index));
    if (!found) continue;
    // 草稿自己的行也可能以 mark 起头：框的首行上方必有边框
    if (!above.test(text(rows[position - 1]))) continue;
    const end = rows.slice(position + 1, position + 1 + BOX_MAX_ROWS).findIndex((row) => below.test(text(row)));
    if (end < 0) return 'gone';
    const cells = [
      cellsFrom(screen.rows[index], Array.from(found[0]).length),
      ...rows.slice(position + 1, position + 1 + end).map((row) => screen.rows[row].cells),
    ].flat().filter((cell) => cell.char !== '│');
    if (cells.every(blank)) return 'ready';
    typed?.push(...cells);
    pushSpan(spans, index, Array.from(found[0]).length);
    for (const row of rows.slice(position + 1, position + 1 + end)) pushSpan(spans, row, text(row).startsWith('│ ') ? 2 : 0);
    return 'draft';
  }
  return 'gone';
};

/** Kimi Code（herdr `kimi`）：圆角框内 `│ > `。 */
export const kimiInputRow = (screen, typed, spans) => boxRow(screen, /^\s*│ > ?/, /^\s*╭─+╮$/, /^\s*╰─+╯$/, typed, spans);

/**
 * OpenCode（herdr `opencode`）：输入区为左侧 `┃` 竖栏、无上下框线；文本起于 `┃ ` 之后。
 * 自底向上取最后一条 `┃` 行；`┃` 后仅空白或 dim/italic 占位 ⇒ ready（占位轮换/提示不算草稿）。
 * 多行草稿一次只取最底一行（与 pi/agy 的“自底锁定底部输入框”安全方向一致，绝不向上捞历史）。
 */
export const opencodeInputRow = (screen, typed, spans) => {
  const rows = filled(screen);
  for (let position = rows.length - 1; position >= 0; position--) {
    const index = rows[position];
    const row = screen.rows[index];
    if (!/^┃(?: |$)/.test(row.text)) continue;
    const contentCells = cellsFrom(row, 2); // 剥 `┃ ` 两列
    if (contentCells.every((cell) => blank(cell) || cell.dim)) return 'ready';
    typed?.push(...contentCells);
    pushSpan(spans, index, 2);
    return 'draft';
  }
  return 'gone';
};

const RECOGNIZERS = { claude: claudeInputRow, codex: codexInputRow, pi: piInputRow, agy: agyInputRow, kimi: kimiInputRow, opencode: opencodeInputRow };
/** hcAgent 形态的别名（engines.json hcAgent / hcAgentAliases 同指一引擎）；omp 为 pi 分叉，复用 pi 识别器。 */
const ENGINE_ALIASES = { 'claude-code': 'claude', 'kimi-code': 'kimi', antigravity: 'agy', omp: 'pi' };
/** 键入正证据引擎集（Ovis REPORTS_TYPED 与本子集交集；claude/agy 不上报 ⇒ typed 恒 false）。engine-specific: 静态门禁豁免——键入证据协议专有，非「可选/允许」名单。 */
const REPORTS_TYPED = new Set(['codex', 'pi', 'kimi']);

function normalizeEngine(engine) {
  const key = String(engine ?? '').trim().toLowerCase();
  return ENGINE_ALIASES[key] ?? key;
}

/**
 * 配置驱动兜底识别器（I-215）：seat 引擎若未登记专用识别器，按 engines.json `input.prompt.glyphs`
 * 自底向上取最后一条提示符行，字形之后的内容即草稿区（剥右框、逐行 trim 由 spansToText 统一处理）。
 * 仅供专用识别器未覆盖的引擎使用，绝不改写既有五家识别语义。
 */
function configInputRow(engine) {
  const glyphs = getEngineSpec(engine)?.input?.prompt?.glyphs;
  if (!Array.isArray(glyphs) || glyphs.length === 0) return null;
  const marks = glyphs.map((g) => String(g).replace(/[.*+?^${}()|[\]\\]/g, '\\$&'));
  const re = new RegExp(`^\\s*(?:${marks.join('|')})(?: |$)`);
  return (screen, typed, spans) => {
    const rows = filled(screen);
    for (let position = rows.length - 1; position >= 0; position--) {
      const index = rows[position];
      const found = re.exec(screen.rows[index].text);
      if (!found) continue;
      const col = Array.from(found[0]).length;
      const contentCells = cellsFrom(screen.rows[index], col);
      if (contentCells.every((cell) => blank(cell) || cell.dim)) return 'ready';
      typed?.push(...contentCells);
      pushSpan(spans, index, col);
      return 'draft';
    }
    return 'gone';
  };
}

/** 识别器查找：先查专用映射（含别名），未命中再按 engines.json 提示符配置动态回落。 */
function resolveRecognizer(engine) {
  const dedicated = RECOGNIZERS[engine];
  if (dedicated) return dedicated;
  return configInputRow(engine);
}

/**
 * typed 正证据（Ovis typedDraft 判定，收缩到本五引擎）：识别器命中 draft 且上报的格中有按键入样
 * 绘制的字符——终端默认前景、非 dim/italic/inverse。占位/建议（dim、灰、italic）、自绘光标、框未
 * 命中、读不了屏一律 false：绝不因误读把真草稿当幽灵（正向证据才计数）。Ovis TYPED_COLOURS 所录
 * 引擎（omp/muse/cline/maki/gemini/kilo）均不在本子集，故键入色只认默认前景。
 */
function hasTypedEvidence(engine, typedCells) {
  if (!REPORTS_TYPED.has(engine) || !Array.isArray(typedCells)) return false;
  return typedCells.some((cell) => /[^\p{Z}\p{C}]/u.test(cell.char) && !cell.dim && !cell.italic && !cell.inverse && cell.fgDefault);
}

/** 草稿区域 spans → 草稿文本：逐行剥框线 `│`、trim（TUI 缩进属绘制内边距，与 pty-lock 抽取同口径）、上限 16384。 */
function spansToText(screen, spans) {
  if (!Array.isArray(spans) || spans.length === 0) return '';
  const lines = [];
  for (const span of spans) {
    const row = screen.rows[span.row];
    if (!row) continue;
    let line = span.col > 0 ? row.text.slice(span.col) : row.text;
    line = line.replace(/│/g, '').trim();
    lines.push(line);
  }
  return lines.join('\n').trim().slice(0, DRAFT_MAX_CHARS);
}

// ---------- 纯文本安全回退（与 pty-lock.mjs::extractPromptDraftFromScreen 同一判定族） ----------

/** 五引擎纯文本提示符行模式（与 pty-lock.mjs PROMPT_LINE_RES 同型：pi/agy `>`、kimi 框线、codex `›`、claude `❯`）。 */
const PLAIN_PROMPT_RES = {
  pi: /^\s*>\s*(.*)$/,
  agy: /^\s*>\s*(.*)$/,
  kimi: /^\s*│\s*>\s*(.*?)\s*│?\s*$/,
  codex: /^\s*›\s*(.*)$/,
  claude: /^\s*❯\s*(.*)$/,
  opencode: /^\s*┃\s?(.*?)\s*$/,
};
/** 提示符识别窗口：自底部向上至多扫最后 24 个非空行（与 pty-lock.mjs 同值）。 */
const PLAIN_SCAN_WINDOW = 24;
/** 空占位/系统提示整段模式（禁止子串匹配；去首尾空白小写后整段全等，与 pty-lock.mjs 同族）。 */
const PLAIN_PLACEHOLDER_RES = [
  /^ask codex to do anything$/,
  /^type your message$/,
  /^send a message$/,
  /^enter a prompt$/,
  /^ask anything$/,
  /^ask anything[,…].*$/,
  /^auto mode: plan$/,
  /^auto mode:[^\n]*\(shift\+tab to cycle\)$/,
  /^已终止$/,
];
function matchesPlainPlaceholder(text) {
  const norm = String(text ?? '')
    .replace(/\r/g, '')
    .split('\n')
    .map((line) => line.trim().toLowerCase())
    .join('\n')
    .trim();
  if (!norm) return false;
  return PLAIN_PLACEHOLDER_RES.some((re) => re.test(norm));
}
/** 协议/系统行前缀（与 pty-lock.mjs 同族）。 */
const PLAIN_SYSTEM_PREFIXES = ['[from:', '# 🔄', '[会话新生]', '[强制重生]'];
/** 已知幽灵/占位形状：claude `Try "…"` 新会话提示、对话框编号选项（plain 可按形状区分者）。 */
const PLAIN_ARTIFACT_RES = [/^Try "[^"]+"$/, /^\d+\.\s/];
/** 续行终止（与 pty-lock.mjs PROMPT_TAIL_STOP_RE 同族；I-337：拆出横线分支为线性判定，消除 O(N²) 回溯）。 */
const PLAIN_TAIL_STOP_TEXT_RE = /↳|never ask|esc to cancel|\? for shortcuts|ctrl\+|context:|auto ·|worked for|^\s*[╰╯]/i;
const PLAIN_TAIL_RULE_ALL_RE = /^[─━═\s]+$/;
const PLAIN_TAIL_RULE_CHAR_RE = /[─━═]/;
export function isPlainTailStopLine(line) {
  const s = String(line ?? '');
  if (PLAIN_TAIL_STOP_TEXT_RE.test(s)) return true;
  return PLAIN_TAIL_RULE_ALL_RE.test(s) && PLAIN_TAIL_RULE_CHAR_RE.test(s);
}

const PLAIN_READY = { state: 'ready', draftText: '', typed: false, mode: 'plain' };
const PLAIN_GONE = { state: 'gone', draftText: '', typed: false, mode: 'plain' };

/**
 * 纯文本回退（D4）：找不到该引擎提示符 → gone；找到且空/已知占位/已知幽灵（Try "…"、编号选项、
 * Auto mode 等形状可区分者）→ ready；找到且非空 → draft（安全方向，typed=false；纯文本无法区分的
 * 幽灵一律按草稿处理，D-022 第 8 条 ④）。自底向上锁底部首条提示符行，绝不向上穿透捞历史。
 */
function recognizePlainRow(engine, plain) {
  const re = PLAIN_PROMPT_RES[engine];
  if (!re) return PLAIN_GONE; // 无已知提示符的引擎：无法正向识别 → gone（门禁 hold:no_input_box）
  const lines = String(plain ?? '').split('\n');
  const windowIdx = [];
  for (let i = lines.length - 1; i >= 0 && windowIdx.length < PLAIN_SCAN_WINDOW; i--) {
    if (lines[i].trim()) windowIdx.push(i);
  }
  let promptIdx = -1;
  let firstLine = '';
  for (const idx of windowIdx) { // windowIdx[0] 为屏幕最底非空行：真正自底向上
    const m = lines[idx].match(re);
    if (!m) continue;
    const content = (m[1] ?? '').trim();
    // 底部首条提示符行即真实输入框：空框/框线占位立即定 ready，绝不向上穿透捞历史
    if (!content || /^[─━═│╭╮\s]+$/.test(content)) return PLAIN_READY;
    promptIdx = idx;
    firstLine = content;
    break;
  }
  if (promptIdx < 0) return PLAIN_GONE;
  if (PLAIN_ARTIFACT_RES.some((artifact) => artifact.test(firstLine))) return PLAIN_READY;
  if (matchesPlainPlaceholder(firstLine)) return PLAIN_READY;
  if (PLAIN_SYSTEM_PREFIXES.some((p) => firstLine.startsWith(p))) return PLAIN_READY;
  if (!firstLine.replace(/[█▌]/g, '').trim()) return PLAIN_READY; // 单光标块占位
  const parts = [firstLine];
  for (let i = promptIdx + 1; i < lines.length; i++) {
    const bare = lines[i].replace(/^\s*│/, '').replace(/│\s*$/, '').trim(); // kimi 框线剥边
    if (isPlainTailStopLine(bare)) break;
    // codex 底栏状态行（恰两空格缩进的「模型 · 目录」行）不并入（与 pty-lock.mjs 缺陷修复②同规则）
    if (/^ {2}\S.*\s·\s/.test(lines[i])) break;
    parts.push(bare);
    if (parts.join('\n').length >= DRAFT_MAX_CHARS) break;
  }
  const draft = parts.join('\n').trim().slice(0, DRAFT_MAX_CHARS);
  if (!draft) return PLAIN_READY;
  if (matchesPlainPlaceholder(draft)) return PLAIN_READY;
  if (PLAIN_SYSTEM_PREFIXES.some((p) => draft.startsWith(p))) return PLAIN_READY;
  return { state: 'draft', draftText: draft, typed: false, mode: 'plain' };
}

/**
 * D4 入口：recognizeInputRow(engine, ansiText|null, plainText)。
 * ansiText 非空 ⇒ styled（移植识别器）；否则 plain（安全回退）。返回
 * { state: 'ready'|'covered'|'draft'|'gone'|'unknown', draftText, typed, mode }。
 */
export function recognizeInputRow(engine, ansiText, plainText) {
  const e = normalizeEngine(engine);
  // 仅 null/undefined/空字符串视为「无样式屏」退回 plain；纯空白的 ANSI 屏走 styled（全空白屏 → unknown，Ovis inputRowState 同语义）
  const ansi = typeof ansiText === 'string' && ansiText.length > 0 ? ansiText : null;
  if (ansi) {
    const screen = screenFromAnsi(ansi);
    if (screen.rows.every((row) => row.text.trim() === '')) return { state: 'unknown', draftText: '', typed: false, mode: 'styled' };
    const recognizer = resolveRecognizer(e);
    if (!recognizer) return { state: 'unknown', draftText: '', typed: false, mode: 'styled' };
    const typed = [];
    const spans = [];
    const state = recognizer(screen, typed, spans);
    const typedFlag = state === 'draft' && hasTypedEvidence(e, typed);
    return { state, draftText: state === 'draft' ? spansToText(screen, spans) : '', typed: typedFlag, mode: 'styled' };
  }
  return recognizePlainRow(e, String(plainText ?? ''));
}

/**
 * 折叠占位判定（D4）：草稿文本含 engines.json mail.foldMarkers 任一前缀 ⇒ true
 * （屏上无法还原全文，courier 门禁 hold:draft_unrecoverable，本轮不清空不投递）。
 */
export function matchesFoldMarkers(foldMarkers, draftText) {
  const markers = Array.isArray(foldMarkers) ? foldMarkers.filter((m) => typeof m === 'string' && m !== '') : [];
  const text = String(draftText ?? '');
  if (!text || markers.length === 0) return false;
  return markers.some((marker) => text.includes(marker));
}
