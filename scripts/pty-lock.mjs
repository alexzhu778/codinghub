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

// ---------- 常量 ----------

/** 锁屏主标签（值=原因摘要；非空即视为已锁，门户据此上全覆盖遮罩）。 */
export const PTY_LOCK_LABEL = 'codinghub.pty_lock';
/** 锁屏展示副文案标签（门户遮罩主标题/提示用；空值=清除）。 */
export const PTY_LOCK_MSG_LABEL = 'codinghub.pty_lock_msg';
/** 锁屏落锁毫秒时间戳标签（TTL 过期判断依据；缺失时默认锁有效）。 */
export const PTY_LOCK_AT_LABEL = 'codinghub.pty_lock_at';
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
 * PTY_LOCK_AT_LABEL 可解析且距今 > PTY_LOCK_DEFAULT_TTL_MS ⇒ TTL 过期视为无锁（返回 null）；
 * 无时间戳默认锁有效（与 :7320 门户 collectActivePtyLocks 同一规则）。
 * 返回 { reason, message, lockedAt } 或 null。
 */
export function parsePtyLockFromLabels(labels, nowMs = Date.now()) {
  const raw = labels?.[PTY_LOCK_LABEL];
  if (typeof raw !== 'string' || !raw.trim()) return null;
  const at = Number(labels?.[PTY_LOCK_AT_LABEL]);
  const lockedAt = Number.isFinite(at) && at > 0 ? at : null;
  if (lockedAt !== null && nowMs - lockedAt > PTY_LOCK_DEFAULT_TTL_MS) return null;
  return {
    reason: raw.trim(),
    message: sanitizeLockValue(labels?.[PTY_LOCK_MSG_LABEL] ?? '', 200),
    lockedAt,
  };
}

// ---------- 挂锁 / 解锁 ----------

/** hcFn 解析：deps.hc 可注入（rotate.mjs buildDefaultDeps 同构），默认走 ./hc.mjs 的 hc。 */
function resolveHcFn(deps) {
  return typeof deps?.hc === 'function' ? deps.hc : hc;
}

/**
 * 挂锁屏标签（幂等覆盖）：一条 hc label 原子写三标签；reason 空则回退 'pty_lock'，
 * message 允许空（空值=清除陈旧副文案）。返回 { ok, reason, message, lockedAt, result }。
 */
export function acquirePtyLock(term, { reason = '', message = '', deps = null } = {}) {
  const hcFn = resolveHcFn(deps);
  const reasonVal = sanitizeLockValue(reason, 200) || 'pty_lock';
  const msgVal = sanitizeLockValue(message, 200);
  const lockedAt = Date.now();
  const result = hcFn(['label', String(term ?? ''), `${PTY_LOCK_LABEL}=${reasonVal}`, `${PTY_LOCK_MSG_LABEL}=${msgVal}`, `${PTY_LOCK_AT_LABEL}=${lockedAt}`], 15_000);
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
/** 抓屏提示符识别窗口：自底部向上至多扫最后 24 个非空行。 */
const PROMPT_SCAN_WINDOW = 24;

/** herdr-core framed 帧常量（对齐 agent-panel/src/herdr.rs：ch u32 LE + kind u8 + len u32 LE）。 */
const HERDR_KIND_DATA = 0;
const HERDR_KIND_CLOSE = 2;
const HERDR_FRAME_HEADER_LEN = 9;
const HERDR_FRAME_MAX_LEN = 16 * 1024 * 1024;

/** 空占位/系统提示片段（命中即视为无草稿；统一小写比较）。 */
const PROMPT_PLACEHOLDER_PATTERNS = [
  'ask codex to do anything',
  'type your message',
  'send a message',
  'enter a prompt',
  'ask anything',
  'auto mode:',
  '已终止',
];
/** 协议/系统行前缀（合并后 trim，前缀命中即视为无草稿）。 */
const PROMPT_SYSTEM_PREFIXES = ['[from:', '# 🔄', '[会话新生]', '[强制重生]'];
/** 五大引擎 TUI 提示符行模式：pi/agy `>`、kimi 带框线 `│ > │`、codex `›`、claude `❯`。 */
const PROMPT_LINE_RES = [
  /^\s*>\s*(.*)$/,
  /^\s*│\s*>\s*(.*?)\s*│?\s*$/,
  /^\s*›\s*(.*)$/,
  /^\s*❯\s*(.*)$/,
];
/** 续行终止：↳ / 底部状态栏关键词 / 纯横分隔线（─━═）/ 底边框 ╰╯。 */
const PROMPT_TAIL_STOP_RE = /↳|never ask|esc to cancel|\? for shortcuts|ctrl\+|context:|auto ·|worked for|^[─━═\s]*[─━═][─━═\s]*$|^\s*[╰╯]/i;

/**
 * 从 `hc read` 屏幕文本抽取 TUI 输入框未发草稿（阶段 059 原语）：stripAnsi 去色后按行拆分，
 * 自底部向上在至多最后 24 个非空行内识别五大引擎提示符行（pi/agy、kimi、codex、claude），
 * 合并紧随的续行（遇横分隔线 ─━═、底边框 ╰╯、↳ 或底部状态栏 Never Ask/esc to cancel/
 * ? for shortcuts/ctrl+/context:/auto ·/Worked for 等即止），合并并 trim，上限 16384 字符；
 * 空占位/系统提示（Ask Codex to do anything / Type your message / Send a message /
 * Enter a prompt / Ask anything / Auto mode: / 已终止 / 单光标块 █▌ / 协议行 [from: /
 * # 🔄 / [会话新生] / [强制重生]）一律返回 ''。engine 已知（pi/agy/kimi/codex/claude）时仅用
 * 该引擎提示符正则（空/未知才遍历全部）；自底向上命中的屏幕最底首条提示符行即锁定为真实
 * 输入框——空框/横线占位立即返回 ''，绝不向上穿透捞历史。全程容错绝不抛错；无提示符/无草稿返回 ''。
 */
export function extractPromptDraftFromScreen(screenText, engine = '') {
  try {
    const lines = stripAnsi(screenText).split('\n');
    const windowIdx = [];
    for (let i = lines.length - 1; i >= 0 && windowIdx.length < PROMPT_SCAN_WINDOW; i--) {
      if (lines[i].trim()) windowIdx.push(i);
    }
    // engine 消歧：已知引擎只用其提示符正则（pi/agy→0 kimi→1 codex→2 claude→3），空/未知才遍历全部
    const e = String(engine ?? '').toLowerCase();
    const engineIdx = e === 'pi' || e === 'agy' ? 0 : e === 'kimi' ? 1 : e === 'codex' ? 2 : e === 'claude' ? 3 : -1;
    const patterns = engineIdx >= 0 ? [PROMPT_LINE_RES[engineIdx]] : PROMPT_LINE_RES;
    let promptIdx = -1;
    let firstLine = '';
    for (let k = 0; k < windowIdx.length; k++) { // windowIdx[0] 为屏幕最底非空行：真正自底向上
      const idx = windowIdx[k];
      for (const re of patterns) {
        const m = lines[idx].match(re);
        if (!m) continue;
        const content = m[1].trim();
        // 底部首条提示符行即真实输入框：空框/横线占位立即定空，绝不向上穿透捞历史
        if (!content || /^[─━═│╭╮\s]+$/.test(content)) return '';
        promptIdx = idx;
        firstLine = content;
        break;
      }
      if (promptIdx >= 0) break;
    }
    if (promptIdx < 0) return '';
    const parts = [firstLine];
    for (let i = promptIdx + 1; i < lines.length; i++) {
      const bare = lines[i].replace(/^\s*│/, '').replace(/│\s*$/, '').trim(); // kimi 框线剥边
      if (PROMPT_TAIL_STOP_RE.test(bare)) break;
      parts.push(bare);
      if (parts.join('\n').length >= PROMPT_DRAFT_MAX_CHARS) break;
    }
    const draft = parts.join('\n').trim().slice(0, PROMPT_DRAFT_MAX_CHARS);
    if (!draft) return '';
    const lower = draft.toLowerCase();
    if (PROMPT_PLACEHOLDER_PATTERNS.some((p) => lower.includes(p))) return '';
    if (PROMPT_SYSTEM_PREFIXES.some((p) => draft.startsWith(p))) return '';
    if (!draft.replace(/[█▌]/g, '').trim()) return ''; // 单光标块占位
    return draft;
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

/**
 * 抓存 + 清空组合（同步，供 rotate.mjs；全程容错绝不抛错）：先 `hc read`（8s）→
 * extractPromptDraftFromScreen 抽草稿 → 非空且 opts.stashPath 存在则 writeStashedDraft
 * 原子暂存 → 最后 clearTerminalDraft（mode 默认 'tui'：仅发 ctrl+u，严禁 ctrl+c）。
 * 返回 { draft, stashed, cleared }（cleared=clearTerminalDraft 原始结果，可为 null）。
 */
export function captureAndClearTerminalDraft(term, opts = {}) {
  let draft = '';
  let stashed = false;
  let cleared = null;
  try {
    const r = resolveHcFn(opts?.deps)(['read', String(term ?? '')], 8_000);
    draft = extractPromptDraftFromScreen(r?.out ?? '', opts?.engine);
  } catch { /* 读屏失败按无草稿处理，仍继续清空 */ }
  if (draft && opts?.stashPath) stashed = Boolean(writeStashedDraft(opts.stashPath, draft));
  try {
    cleared = clearTerminalDraft(term, {
      mode: opts?.mode ?? 'tui',
      shellPid: opts?.shellPid ?? null,
      resetFn: opts?.resetFn ?? null,
      deps: opts?.deps,
      skipKeys: opts?.skipKeys,
    });
  } catch { cleared = null; }
  return { draft, stashed, cleared };
}

/**
 * 抓存 + 清空组合（异步，供 server.mjs；严禁阻塞事件循环，全程容错绝不抛错）：
 * await runHc(['read', term], 8000) → extractPromptDraftFromScreen → 非空且 stashPath 存在则
 * writeStashedDraft 原子暂存 → await runHc(['keys', term, 'ctrl+u'], 10000)（仅 ctrl+u，零 ctrl+c）。
 * 返回 { draft, stashed, cleared }（cleared=keys 调用 status===0 布尔，与 sendAutoRotateShout 同义）。
 */
export async function captureAndClearTerminalDraftAsync(term, { runHc, stashPath = null, engine = '' } = {}) {
  const t = String(term ?? '');
  let draft = '';
  let stashed = false;
  let cleared = false;
  try {
    const r = await runHc(['read', t], 8_000);
    draft = extractPromptDraftFromScreen(r?.out ?? '', engine);
  } catch { /* 读屏失败按无草稿处理，仍继续清空 */ }
  if (draft && stashPath) stashed = Boolean(writeStashedDraft(stashPath, draft));
  try {
    const k = await runHc(['keys', t, 'ctrl+u'], 10_000);
    cleared = !k?.error && k?.status === 0;
  } catch { cleared = false; }
  return { draft, stashed, cleared };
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
