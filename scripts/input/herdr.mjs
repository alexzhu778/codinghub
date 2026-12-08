// 阶段 081 S1（D-028）：输入框读屏/取状态/观察的 herdr 传输层。
// 只走 herdr（hc）：`get` 保留原始 status/records，`read` 保留 complete/how/why。
// 这里不包含任何引擎差异；差异全部在 engines.json 的 input 节。

import { createConnection } from 'node:net';
import { join } from 'node:path';
import { hc } from '../hc.mjs';

const FRAME_HEADER_LEN = 9;
const KIND_DATA = 0;
const KIND_CLOSE = 2;
const ESC = String.fromCharCode(27);
const SGR_MOUSE_FULL_RE = /\x1b\[<(\d{1,3});(\d{1,5});(\d{1,5})[Mm]/g;

/** 清理完整 ESC 形态的鼠标上报噪声（数字范围越界时原样保留）。 */
function stripFullSgrMouseNoise(text) {
  return String(text ?? '').replace(SGR_MOUSE_FULL_RE, (m, b, c, r) => {
    const button = Number(b);
    const col = Number(c);
    const row = Number(r);
    const valid = Number.isInteger(button) && Number.isInteger(col) && Number.isInteger(row)
      && button >= 0 && button <= 255 && col >= 1 && col <= 32767 && row >= 1 && row <= 32767;
    return valid ? '' : m;
  });
}

function parseJson(text) {
  try { return JSON.parse(String(text ?? '')); } catch { return null; }
}

/** 原样终端快照（含 status / records / labels）；失败返回 { error }。 */
export function getTerminal(term) {
  const t = String(term ?? '');
  if (!t) return { error: 'missing_term' };
  const r = hc(['get', t], 10_000);
  if (r.error) return { error: r.error };
  if (r.status !== 0) return { error: `hc get 失败(${r.status}): ${(r.err || r.out).slice(0, 80)}` };
  const j = parseJson(r.out);
  if (!j) return { error: `hc get 输出非 JSON: ${(r.err || r.out).slice(0, 80)}` };
  if (j.error) return { error: String(j.error.message ?? j.error ?? 'get_failed') };
  return j;
}

/** 纯文本读屏（herdr terminal.read）；保留 complete/how/why，供定位前置 fail-safe。 */
export function readScreen(term) {
  const t = String(term ?? '');
  if (!t) return { error: 'missing_term' };
  const r = hc(['read', t, '--json'], 15_000);
  if (r.error) return { error: r.error };
  if (r.status !== 0) return { error: `hc read 失败(${r.status}): ${(r.err || r.out).slice(0, 80)}` };
  const j = parseJson(r.out);
  if (!j) return { error: `hc read 输出非 JSON: ${(r.err || r.out).slice(0, 80)}` };
  if (j.error) return { error: String(j.error.message ?? j.error ?? 'read_failed') };
  return {
    text: stripFullSgrMouseNoise(typeof j.text === 'string' ? j.text : ''),
    complete: j.complete !== false,
    how: j.how ?? null,
    why: j.why ?? null,
  };
}

/** 按键（herdr keys）；返回原始 { status, error }。 */
export function sendKeys(term, list) {
  const keys = Array.isArray(list) ? list.map(String).filter(Boolean) : [];
  if (!keys.length) return { status: 0, error: null };
  const r = hc(['keys', String(term), ...keys], 15_000);
  return { status: r.status, error: r.error ?? (r.status === 0 ? null : `hc keys 退出 ${r.status}`) };
}

function encodeFrame(channel, kind, payload = null) {
  const body = payload ?? Buffer.alloc(0);
  const hdr = Buffer.alloc(FRAME_HEADER_LEN);
  hdr.writeUInt32LE(channel >>> 0, 0);
  hdr.writeUInt8(kind, 4);
  hdr.writeUInt32LE(body.length, 5);
  return Buffer.concat([hdr, body]);
}

/**
 * 只读观察流（探针用）：hello{framed} → terminal.get → terminal.attach{observe:true}。
 * 返回原始 data 帧文本数组（不解 ANSI、不模拟 VT），`scanCursor` 仅作证据。
 */
export function observeRaw(term, { ms = 1500, socketPath = null } = {}) {
  const t = String(term ?? '');
  if (!t) return Promise.resolve({ error: 'missing_term' });
  if (process.env.HC_BIN && !socketPath) return Promise.resolve({ error: 'mock_hc_env' });
  const sockPath = String(
    socketPath
    || process.env.HERDR_CORE_SOCKET
    || join(process.env.XDG_RUNTIME_DIR || `/run/user/${process.getuid()}`, 'herdr-core', 'default.sock'),
  );
  const windowMs = Math.max(100, Number(ms) || 1500);
  return new Promise((resolve) => {
    const sock = createConnection(sockPath);
    let buf = Buffer.alloc(0);
    let stage = 'hello';
    let id = 1;
    let channel = -1;
    let cols = 120;
    let rows = 36;
    const frames = [];
    let done = false;
    const finish = (res) => {
      if (done) return;
      done = true;
      clearTimeout(timer);
      try { sock.destroy(); } catch { /* 已断 */ }
      resolve(res);
    };
    const timer = setTimeout(() => finish({ frames, bytes: frames.reduce((n, f) => n + Buffer.byteLength(f), 0) }), windowMs + 3000);
    const sendRpc = (method, params) => {
      sock.write(encodeFrame(0, KIND_DATA, Buffer.from(JSON.stringify({ jsonrpc: '2.0', id, method, params }), 'utf8')));
    };
    const onRpc = (msg) => {
      if (msg?.error) return finish({ error: `${stage} 失败: ${msg.error?.message ?? 'rpc_error'}`, frames });
      if (stage === 'get') {
        const r = msg?.result ?? {};
        const c = Number(r.cols ?? r.size?.cols);
        const w = Number(r.rows ?? r.size?.rows);
        if (Number.isFinite(c) && c >= 1) cols = Math.floor(c);
        if (Number.isFinite(w) && w >= 1) rows = Math.floor(w);
        stage = 'attach';
        id = 2;
        sendRpc('terminal.attach', { terminal: t, observe: true, history: 0, resize_notifications: false, cols, rows });
        return;
      }
      if (stage === 'attach') {
        const ch = Number(msg?.result?.channel);
        if (!Number.isInteger(ch) || ch < 0) return finish({ error: 'terminal.attach 缺少 channel', frames });
        channel = ch;
        stage = 'observe';
        setTimeout(() => {
          if (done) return;
          try { sock.write(encodeFrame(channel, KIND_CLOSE)); } catch { /* ignore */ }
          setTimeout(() => finish({ frames, bytes: frames.reduce((n, f) => n + Buffer.byteLength(f), 0), cols, rows }), 80);
        }, windowMs);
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
        const hello = parseJson(line);
        if (hello?.error) return finish({ error: `hello 失败: ${hello.error?.message ?? 'rpc_error'}`, frames });
        if (hello?.result?.framed !== true) return finish({ error: 'herdr-core 未启用 framed 协议', frames });
        stage = 'get';
        sendRpc('terminal.get', { terminal: t });
      }
      for (;;) {
        if (done || buf.length < FRAME_HEADER_LEN) return;
        const len = buf.readUInt32LE(5);
        if (len > 8 * 1024 * 1024) return finish({ error: 'herdr-core 帧超长', frames });
        if (buf.length < FRAME_HEADER_LEN + len) return;
        const ch = buf.readUInt32LE(0);
        const kind = buf.readUInt8(4);
        const payload = buf.subarray(FRAME_HEADER_LEN, FRAME_HEADER_LEN + len);
        buf = buf.subarray(FRAME_HEADER_LEN + len);
        if (ch === 0 && kind === KIND_DATA) {
          onRpc(parseJson(payload.toString('utf8')));
        } else if (ch === channel && kind === KIND_DATA) {
          frames.push(payload.toString('utf8'));
        }
      }
    });
    sock.on('error', (e) => finish({ error: String(e?.message ?? e), frames }));
  });
}

/**
 * 仅证据：从原始观察帧扫描最后一个绝对光标定位（CSI row;col H）与光标可见性开关。
 * 不是 VT 模拟器；相对移动与后续写入一概不解释，结论只能作交叉校验。
 */
export function scanCursor(frames) {
  const text = (Array.isArray(frames) ? frames : []).join('');
  const cups = [...text.matchAll(new RegExp(`${ESC}\\[(\\d+);(\\d+)H`, 'g'))];
  const last = cups.length ? cups.at(-1) : null;
  const vis = [...text.matchAll(new RegExp(`${ESC}\\[\\?25([hl])`, 'g'))];
  return {
    hasCup: Boolean(last),
    cupRow: last ? Number(last[1]) : null,
    cupCol: last ? Number(last[2]) : null,
    cupCount: cups.length,
    dec25: vis.length ? vis.at(-1)[1] : null,
    bytes: Buffer.byteLength(text, 'utf8'),
    firstFrameBytes: Array.isArray(frames) && frames[0] ? Buffer.byteLength(frames[0], 'utf8') : 0,
  };
}

/** 原始字节转义（探针证据落盘用）。 */
export function escapeBytes(frames) {
  return (Array.isArray(frames) ? frames : [])
    .join('')
    .split(ESC).join('\\x1b')
    .replace(/\r/g, '\\r')
    .replace(/\n/g, '\\n\n');
}
