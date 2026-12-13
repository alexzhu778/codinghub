/**
 * ws-gate.mjs — 阶段 079 S5 · 代理层帧解析与拦截（D6 / AT7 → T275）
 *
 * 职责（ledger/decisions.md D-022 第 5 条 + 阶段 079 contract.md 统一设计 D6）：
 * - 升级握手：转发给上游的升级请求删除 `sec-websocket-extensions`（禁压缩，保证明文帧）。
 * - 双向按 RFC 6455 解析帧（掩码、7/16/64 位长度、分片续帧、ping/pong/close）；未被拦截的帧
 *   一律按【原字节】转发：客户端→上游保持客户端原掩码原字节，上游→客户端原样；
 *   代理自造的服务端→客户端回帧不加掩码。
 * - 解析出错 → 该连接退回原始透传并记告警（fail-open，门户遮罩仍在）。
 * - 登记每连接：`presence.active`、`attach` / `watch` / `conversation-watch` 集合、最后客户端帧时间；
 *   每窗格最后一次非 automatic 的 `input` / `keys` / `insert` 时间（供 D3「确认人真打过字」）。
 * - gate=locked 的窗格，客户端→上游丢弃：非 automatic 的 `input`、`keys`、`insert`、`secret`、
 *   `submit`、`pending-action`；并按 S1 源码取证回帧（ref/ovis-src，只读）：
 *   - `submit` → `submit-result {id 原样, pane_id, ok:false, code:"input_not_ready", message:…}`。
 *     拒收码选 `input_not_ready`：在 `shared/submit-outcome.ts::submitNotTyped` 白名单内（语义
 *     「Terminal input is not ready. Nothing was sent.」，即「暂不可输入」），客户端据此判定
 *     「未打入」并保留聊天框文字（D-022 第 12 条 079 默认值）；
 *   - `input`/`keys`/`insert`/`secret` → 每连接每次锁定只回一次
 *     `error {code:"input_not_ready", pane_id, message:…}`（`src/lib/ws.ts:496`：客户端收到该
 *     error 即把窗格移出 inputReady、停止发键；`src/lib/useTerminalMount.ts:1481` 显示暂停文案），
 *     带 `id` 的另回对应 `*-result {ok:false}`；
 *   - `pending-action` → `pending-result {id, pane_id, pending_id, ok:false, code:…}`
 *     （`src/lib/ws.ts:512` 以 pending-result 结清 pending-action 请求）；
 *   - 解锁时向收到过该 error 的连接补发恢复帧 `input-ready {pane_id}`
 *     （`src/lib/ws.ts:494`：ready ≠ false 且已 attach 即恢复 inputReady）。
 * - HTTP：POST `/api/pane/input|keys|prompt|prompt/answer` 与 `/_portal/api/pane/keys` 的 JSON 体
 *   （判读上限 1 MiB）中 `pane_id` 处于 locked → `423 {ok:false, code:"mail_delivering"}`；
 *   否则原样转发（门禁消费过的前缀按原字节回注，剩余流继续管道转发）。
 *
 * 零第三方依赖；不 fork Ovis，仅协议语义取证自 ref/ovis-src（只读）。
 */

/** submitNotTyped 白名单内选定的拒收码（shared/submit-outcome.ts，S1 取证）。 */
export const WS_GATE_REFUSE_CODE = 'input_not_ready';
/** 提交类拒收回帧文案（D6 原文）。 */
export const WS_GATE_SUBMIT_DROP_MESSAGE = '邮局投递中，未发送，请稍后重发';
/** 输入类暂停回帧文案（D6 原文）。 */
export const WS_GATE_INPUT_PAUSE_MESSAGE = '邮局投递中，输入暂停';
/** I-125：会话新生（lifecycle=rotating）期间拒收输入的错误码与文案（与邮局投递锁区分）。 */
export const WS_GATE_ROTATING_CODE = 'rotating';
export const WS_GATE_ROTATING_MESSAGE = '会话新生中，暂拒输入';
export const WS_GATE_ROTATING_SUBMIT_MESSAGE = '会话新生中，未发送，请稍后重发';
/** 阶段 134 S1b（I-271/T559）：subcli 任务窗格只读拒收的 HTTP 错误码与文案（WS 帧回码仍用 input_not_ready）。 */
export const WS_GATE_READONLY_CODE = 'subcli_readonly';
export const WS_GATE_READONLY_MESSAGE = '只读 · subcli 任务窗格不接收输入';
export const WS_GATE_READONLY_SUBMIT_MESSAGE = '只读 · subcli 任务窗格不接收输入，文字已保留';

const OP_CONT = 0x0;
const OP_TEXT = 0x1;
const OP_BINARY = 0x2;
const OP_CLOSE = 0x8;
const OP_PING = 0x9;
const OP_PONG = 0xa;

/** 单帧载荷上限：超过按解析错处理（fail-open），防 64 位长度撑爆内存。Ovis 现网帧远小于此。 */
export const MAX_PAYLOAD_BYTES = 64 * 1024 * 1024;
/** HTTP 门禁 JSON 体判读上限（D6：1 MiB），超限 Fail-Closed 返回 413（不再放行）。 */
export const HTTP_BODY_LIMIT = 1024 * 1024;
/** 超过该体积的请求体不再做逐块早期 JSON 判读（省 CPU，等读完或到上限统一判）。 */
const HTTP_EARLY_PARSE_LIMIT = 64 * 1024;
/** 上游处于帧中/未 FIN 分片消息中时，代理自造服务端回帧的排队上限（防慢上游无限堆积）。 */
const MAX_QUEUED_SERVER_FRAMES = 256;
/** 在看判定的最近客户端帧窗口（D3：该连接 30 秒内有客户端帧）。 */
const VIEWED_RECENT_MS = 30000;

/** D6 指定的 HTTP POST 门禁路径（按 pathname 精确匹配，查询串不影响）。 */
const GUARDED_POST_PATHS = new Set([
  '/api/pane/input',
  '/api/pane/keys',
  '/api/pane/prompt',
  '/api/pane/prompt/answer',
  '/_portal/api/pane/keys',
]);

/** locked 窗格客户端→上游必须丢弃的消息类型（D6）。 */
const DROPPED_CLIENT_TYPES = new Set(['input', 'keys', 'insert', 'secret', 'submit', 'pending-action']);

/** I-132：HTTP 等效输入的审计类型（只记类别，不记路径参数/正文）。 */
const GUARDED_HTTP_TYPE = {
  '/api/pane/input': 'input',
  '/api/pane/keys': 'keys',
  '/api/pane/prompt': 'prompt',
  '/api/pane/prompt/answer': 'prompt_answer',
  '/_portal/api/pane/keys': 'keys',
};
function guardedHttpType(url) {
  try { return GUARDED_HTTP_TYPE[new URL(String(url || '/'), 'http://x').pathname] ?? 'http'; } catch { return 'http'; }
}

/**
 * 判断请求是否属于 D6 的 HTTP POST 门禁范围（路径 + 方法）。供 ws-gate 内部与调用方（server.mjs
 * 对 `/_portal/api/pane/keys` 的自有路由）共用。
 */
export function isGuardedMailPost(req) {
  const method = String((req && req.method) || 'GET').toUpperCase();
  if (method !== 'POST') return false;
  let pathname = '';
  try {
    pathname = new URL(String((req && req.url) || '/'), 'http://x').pathname;
  } catch {
    return false;
  }
  return GUARDED_POST_PATHS.has(pathname);
}

/** 编码代理自造的服务端→客户端文本帧：不加掩码（RFC 6455 服务端帧禁止掩码，D6 同款要求）。 */
function encodeServerTextFrame(text) {
  const payload = Buffer.from(String(text), 'utf8');
  const len = payload.length;
  let header;
  if (len <= 125) {
    header = Buffer.from([0x81, len]);
  } else if (len <= 0xffff) {
    header = Buffer.alloc(4);
    header[0] = 0x81;
    header[1] = 126;
    header.writeUInt16BE(len, 2);
  } else {
    header = Buffer.alloc(10);
    header[0] = 0x81;
    header[1] = 127;
    header.writeBigUInt64BE(BigInt(len), 2);
  }
  return Buffer.concat([header, payload]);
}

function writeTo(sock, buf) {
  try {
    if (sock && !sock.destroyed && sock.writable) return sock.write(buf);
  } catch {
    /* 写失败交由 error/close 处理 */
  }
  return true;
}

/** Uint32Array 原地异或解掩码：先原生 memcpy 再 4 字节对齐异或，与逐字节 `src[i] ^ key[i & 3]` 逐字节等价，32 MiB 仅 ~15ms。 */
function unmaskPayload(src, srcOff, len, key) {
  const out = Buffer.allocUnsafe(len);
  if (len === 0) return out;
  src.copy(out, 0, srcOff, srcOff + len);
  const k0 = key[0];
  const k1 = key[1];
  const k2 = key[2];
  const k3 = key[3];
  const alignedCount = (out.byteOffset & 3) === 0 ? (len >>> 2) : 0;
  let i = 0;
  if (alignedCount > 0) {
    const mask32 = (k0 | (k1 << 8) | (k2 << 16) | (k3 << 24)) >>> 0;
    const u32 = new Uint32Array(out.buffer, out.byteOffset, alignedCount);
    for (let j = 0; j < alignedCount; j++) u32[j] ^= mask32;
    i = alignedCount << 2;
  }
  for (; i < len; i++) {
    out[i] ^= key[i & 3];
  }
  return out;
}

/**
 * 创建代理层 WS 门禁（D6）。`log` 收告警/登记日志；`now` 注入时钟（测试用）；
 * `viewedWindowMs` 在看判定的最近帧窗口（默认 30 秒）。
 */
export function createWsGate({
  log = (msg) => console.warn(msg),
  now = () => Date.now(),
  viewedWindowMs = VIEWED_RECENT_MS,
  onLog = null,
  isReadOnlyPane = null,
  maxPayloadBytes,
  maxPayload,
  httpBodyLimit,
  httpLimit,
  bodyLimit,
} = {}) {
  const rawMaxPayload = maxPayloadBytes ?? maxPayload;
  const effectiveMaxPayloadBytes = Number.isFinite(Number(rawMaxPayload)) && Number(rawMaxPayload) > 0
    ? Number(rawMaxPayload)
    : MAX_PAYLOAD_BYTES;
  const rawHttpBodyLimit = httpBodyLimit ?? httpLimit ?? bodyLimit;
  const effectiveHttpBodyLimit = Number.isFinite(Number(rawHttpBodyLimit)) && Number(rawHttpBodyLimit) > 0
    ? Number(rawHttpBodyLimit)
    : HTTP_BODY_LIMIT;
  const connections = new Set();
  /** paneId → { phase:'', until:null, epoch:0, lastTypedAt:0, rotating:false } */
  const panes = new Map();
  /** 阶段 134 S1b：显式登记的只读窗格 paneId → { jobId }（setReadOnly/setReadOnlyPanes 维护）。 */
  const readonlyPanes = new Map();
  let connSeq = 0;

  /** 归一只读判定结果：true / {readOnly:true, jobId?} 均为只读，其余（含 null/false/抛错）非只读。 */
  function normalizeReadOnlyResult(result) {
    if (result === true) return { readOnly: true, jobId: '' };
    if (result && typeof result === 'object' && (result.readOnly === true || result.readonly === true)) {
      return { readOnly: true, jobId: typeof result.jobId === 'string' ? result.jobId : '' };
    }
    return null;
  }

  /** 窗格只读信息：显式登记优先，其次注入回调 isReadOnlyPane；无则 null。回调异常按非只读（fail-open）。 */
  function readOnlyInfo(paneId) {
    const id = String(paneId || '');
    if (!id) return null;
    const explicit = readonlyPanes.get(id);
    if (explicit) return explicit;
    if (typeof isReadOnlyPane === 'function') {
      try {
        return normalizeReadOnlyResult(isReadOnlyPane(id));
      } catch {
        return null;
      }
    }
    return null;
  }

  function isReadOnly(paneId) {
    return readOnlyInfo(paneId) != null;
  }

  function hasAnyReadOnlyPane() {
    if (readonlyPanes.size > 0) return true;
    for (const id of panes.keys()) {
      if (isReadOnly(id)) return true;
    }
    return false;
  }

  /** 阶段 134 S1b：显式登记/解除单个只读窗格（meta 可带 jobId/job）。 */
  function setReadOnly(paneId, readOnly, meta) {
    const id = String(paneId || '');
    if (!id) return { pane_id: '', readOnly: false, jobId: '' };
    if (readOnly === true) {
      const jobId = meta && typeof meta === 'object'
        ? String(meta.jobId ?? meta.job ?? '')
        : '';
      readonlyPanes.set(id, { readOnly: true, jobId });
      return { pane_id: id, readOnly: true, jobId };
    }
    readonlyPanes.delete(id);
    return { pane_id: id, readOnly: false, jobId: '' };
  }

  /** 阶段 134 S1b：整体替换显式只读集合（元素为 paneId 字符串或 {pane_id/id/address/name, jobId/job} 对象）。 */
  function setReadOnlyPanes(paneIds) {
    const next = new Map();
    const list = paneIds instanceof Set ? Array.from(paneIds) : paneIds;
    if (Array.isArray(list)) {
      for (const raw of list) {
        if (typeof raw === 'string') {
          const id = raw.trim();
          if (id) next.set(id, { readOnly: true, jobId: '' });
        } else if (raw && typeof raw === 'object') {
          const id = String(raw.pane_id ?? raw.paneId ?? raw.id ?? raw.address ?? raw.name ?? '').trim();
          if (id) next.set(id, { readOnly: true, jobId: String(raw.jobId ?? raw.job ?? '') });
        }
      }
    }
    readonlyPanes.clear();
    for (const [id, info] of next) readonlyPanes.set(id, info);
    return { readOnly: Array.from(readonlyPanes.keys()) };
  }

  const safeLog = (msg) => {
    try {
      log(msg);
    } catch {
      /* 日志渠道异常不影响代理 */
    }
  };

  /** I-132：每次丢弃/拒收一行固定前缀审计日志（不含正文/键值）。
   * 独立于每连接每锁一次的 error 回帧：同锁内多次丢弃必须逐次可数。 */
  const auditLog = typeof onLog === 'function' ? onLog : safeLog;
  function auditRefusal({ paneId, connId, type, phase, action, via }) {
    try {
      const category = String(type ?? '').toLowerCase().replace(/[^a-z0-9_-]+/g, '_').slice(0, 32) || 'unknown';
      auditLog(`[ws-gate] refuse time=${new Date(now()).toISOString()} pane=${paneId} conn=${connId} type=${category} phase=${String(phase ?? '') || '-'} action=${action} via=${via}`);
    } catch {
      /* 审计日志异常不影响门禁 */
    }
  }

  function paneState(paneId, create = false) {
    let ps = panes.get(paneId);
    if (!ps && create) {
      ps = { phase: '', until: null, epoch: 0, lastTypedAt: 0, rotating: false };
      panes.set(paneId, ps);
    }
    return ps;
  }

  /** 窗格当前是否处于 locked（邮局投递锁或 I-125 会话新生锁）。
   * meta.until 已过视为解锁：投递员崩溃/续期缺失时按 fail-open 放行。rotating 与 phase 正交，
   * 不接受 until 过期，必须由 setRotating(paneId,false) 显式结束。 */
  function isLockedPane(paneId) {
    const ps = panes.get(paneId);
    if (!ps) return false;
    if (ps.phase === 'locked' && !(ps.until != null && ps.until <= now())) return true;
    return ps.rotating === true;
  }

  /** 当前有效锁的原因码：邮局投递锁优先，其次 I-125 会话新生锁；无有效锁返回 ''。 */
  function lockReasonCode(paneId) {
    const ps = panes.get(paneId);
    if (!ps) return '';
    if (ps.phase === 'locked' && !(ps.until != null && ps.until <= now())) return 'mail_delivering';
    if (ps.rotating === true) return WS_GATE_ROTATING_CODE;
    return '';
  }

  /** 当前是否存在任何有效锁窗格（邮局 locked 未过期或 rotating）；HTTP 畸形体 Fail-Closed 判定用。 */
  function hasAnyLockedPane() {
    for (const id of panes.keys()) {
      if (isLockedPane(id)) return true;
    }
    return false;
  }

  /** 审计用阶段名：rotating 与 phase 正交，未被邮局 locked 覆盖时记 rotating。 */
  function refusalPhase(paneId) {
    const ps = panes.get(paneId);
    if (!ps) return '';
    return ps.rotating === true && ps.phase !== 'locked' ? WS_GATE_ROTATING_CODE : ps.phase;
  }

  /**
   * I-125：锁态迁移收口（setPhase / setRotating 共用）。
   * - 非锁态 → 锁态：递增纪元（本轮锁内拒收回帧按纪元去重）；
   * - 锁态 → 非锁态：向本纪元内收到过拒收回帧的连接补发 input-ready 恢复输入。
   */
  function applyLockTransition(paneId, ps, wasLocked) {
    const nowLocked = isLockedPane(paneId);
    if (!wasLocked && nowLocked) {
      ps.epoch += 1;
      return;
    }
    if (wasLocked && !nowLocked) {
      const epoch = ps.epoch;
      for (const conn of connections) {
        if (conn.lockErrorEpoch.get(paneId) === epoch) {
          sendServerFrame(conn, { type: 'input-ready', pane_id: paneId });
        }
      }
    }
  }

  function markTypedInput(paneId) {
    const ps = paneState(paneId, true);
    ps.lastTypedAt = now();
  }

  /** 每连接登记（D6）：presence / attach / watch / conversation-watch / 窗格 typed input 时间。 */
  function registerClientMessage(conn, parsed, paneId) {
    const type = parsed ? String(parsed.type || '') : '';
    switch (type) {
      case 'presence':
        conn.presenceActive = parsed.active === true;
        break;
      case 'attach':
        if (paneId) conn.attached.add(paneId);
        break;
      case 'detach':
        // 仅清 attach：watch / conversation-watch 按 Ovis 语义独立登记，宁可多记（在看判定
        // 「不确定一律按在看处理」，D3）不可漏记。
        if (paneId) conn.attached.delete(paneId);
        break;
      case 'watch':
        if (paneId) conn.watched.add(paneId);
        break;
      case 'unwatch':
        if (paneId) conn.watched.delete(paneId);
        break;
      case 'conversation-watch':
        if (!paneId) break;
        if (parsed.enabled === true) conn.conversationWatch.add(paneId);
        else if (parsed.enabled === false) conn.conversationWatch.delete(paneId);
        break;
      case 'input':
        if (paneId && parsed.automatic !== true) markTypedInput(paneId);
        break;
      case 'keys':
      case 'insert':
        // keys/insert 无 automatic 字段，任何一帧都算真人键入证据（D6 登记口径）。
        if (paneId) markTypedInput(paneId);
        break;
      default:
        break;
    }
  }

  function sendServerFrame(conn, obj) {
    const encoded = encodeServerTextFrame(JSON.stringify(obj));
    if (typeof conn.enqueueServerFrame === 'function') {
      conn.enqueueServerFrame(encoded);
    } else {
      writeTo(conn.clientSocket, encoded);
    }
  }

  /** 本窗格当前拒收回帧的 code / 文案：只读（134 S1b）优先，其次 I-125 rotating 与邮局投递锁。
   * 只读 WS 回码仍为 input_not_ready（客户端 submitNotTyped 白名单，保证 submit 不丢文字）。 */
  function refusalReplyFor(paneId, roInfo = null) {
    const ro = roInfo || readOnlyInfo(paneId);
    if (ro) {
      return {
        code: WS_GATE_REFUSE_CODE,
        message: WS_GATE_READONLY_MESSAGE,
        submitMessage: WS_GATE_READONLY_SUBMIT_MESSAGE,
        readOnly: true,
      };
    }
    const rotating = lockReasonCode(paneId) === WS_GATE_ROTATING_CODE;
    return {
      code: rotating ? WS_GATE_ROTATING_CODE : WS_GATE_REFUSE_CODE,
      message: rotating ? WS_GATE_ROTATING_MESSAGE : WS_GATE_INPUT_PAUSE_MESSAGE,
      submitMessage: rotating ? WS_GATE_ROTATING_SUBMIT_MESSAGE : WS_GATE_SUBMIT_DROP_MESSAGE,
    };
  }

  /** locked 期间对 input/keys/insert/secret 的每连接每锁一次 error 帧。 */
  function sendLockErrorOnce(conn, paneId, ps) {
    if (conn.lockErrorEpoch.get(paneId) === ps.epoch) return;
    conn.lockErrorEpoch.set(paneId, ps.epoch);
    const reply = refusalReplyFor(paneId);
    sendServerFrame(conn, { type: 'error', code: reply.code, pane_id: paneId, message: reply.message });
  }

  /** 丢弃被拦截消息并按 S1 取证回帧（D6 回帧表；I-125 rotating 锁使用 'rotating' 码）。
   * 阶段 134 S1b 只读窗格：submit 回 input_not_ready + 保留文字文案；其余类型每连接回 error
   * （pending-action 另回 pending-result 结清请求），绝不转发上游。 */
  function dropAndReply(conn, parsed, paneId, type, roInfo = null) {
    const ps = paneState(paneId);
    const id = parsed && parsed.id != null && Number.isFinite(Number(parsed.id)) ? Number(parsed.id) : null;
    const reply = refusalReplyFor(paneId, roInfo);
    if (type === 'submit') {
      sendServerFrame(conn, {
        type: 'submit-result',
        id: parsed.id,
        pane_id: paneId,
        ok: false,
        code: reply.code,
        message: reply.submitMessage,
      });
      return;
    }
    if (type === 'pending-action') {
      if (reply.readOnly) {
        sendServerFrame(conn, { type: 'error', code: reply.code, pane_id: paneId, message: reply.message });
      }
      sendServerFrame(conn, {
        type: 'pending-result',
        id: parsed.id,
        pane_id: paneId,
        pending_id: typeof parsed.pending_id === 'string' ? parsed.pending_id : '',
        ok: false,
        code: reply.code,
        message: reply.message,
      });
      return;
    }
    // input / keys / insert / secret
    if (reply.readOnly) {
      // 134 S1b：只读窗格每连接回 error（input_not_ready），不回 *-result、不转发上游。
      sendServerFrame(conn, { type: 'error', code: reply.code, pane_id: paneId, message: reply.message });
      return;
    }
    sendLockErrorOnce(conn, paneId, ps || paneState(paneId, true));
    if (id == null) return;
    if (type === 'input') {
      sendServerFrame(conn, { type: 'input-result', id, pane_id: paneId, ok: false, code: reply.code });
    } else if (type === 'insert') {
      sendServerFrame(conn, { type: 'insert-result', id, pane_id: paneId, ok: false, code: reply.code, message: reply.message });
    } else if (type === 'secret') {
      sendServerFrame(conn, { type: 'secret-result', id, pane_id: paneId, ok: false, code: reply.code });
    }
  }

  /**
   * 单向中继（I-337 优化）：
   * - 上游→浏览器（fromClient=false）：仅流式校验 2–10 字节帧头，绝不攒整帧载荷，逐片零拷贝透传并保持背压；
   * - 浏览器→上游（fromClient=true）：分片队列按需合并（凑齐一整帧才合并一次），4 字节步长解掩码，
   *   锁态拦截、丢弃与回帧行为一字不变；解析出错交 `conn.fail`（连接级 fail-open）。
   */
  function makeRelay(conn, fromSocket, toSocket, fromClient) {
    let paused = false;
    const onDrain = () => {
      if (!paused) return;
      paused = false;
      try {
        if (fromSocket && !fromSocket.destroyed && typeof fromSocket.resume === 'function') fromSocket.resume();
      } catch {
        /* ignore */
      }
    };
    const writeOut = (data) => {
      const ok = writeTo(toSocket, data);
      if (ok === false && !paused && fromSocket && !fromSocket.destroyed && typeof fromSocket.pause === 'function') {
        paused = true;
        try { fromSocket.pause(); } catch { /* ignore */ }
        if (toSocket && typeof toSocket.once === 'function') toSocket.once('drain', onDrain);
      }
      return ok;
    };
    const cleanupDrain = () => {
      paused = false;
      try {
        if (toSocket && typeof toSocket.removeListener === 'function') toSocket.removeListener('drain', onDrain);
      } catch {
        /* ignore */
      }
    };

    let aborted = false;

    /** 分片累计超上限：丢弃缓存、中止消息并关闭连接两端 socket（防分片无限累加 OOM；不走 fail-open 回注）。 */
    function abortOversizedMessage(reason, clearState) {
      aborted = true;
      clearState();
      conn.failed = true;
      safeLog(`[ws-gate] 连接 #${conn.id} 分片消息超上限，丢弃并关闭连接: ${reason}`);
      const seen = new Set();
      for (const sock of [conn.clientSocket, conn.upstreamSocket, toSocket]) {
        if (!sock || seen.has(sock)) continue;
        seen.add(sock);
        try {
          if (typeof sock.destroy === 'function') sock.destroy();
          else if (typeof sock.end === 'function') sock.end();
        } catch {
          /* 关闭失败交由 socket error/close 处理 */
        }
      }
    }

    // ---- 上游→浏览器：逐片零拷贝透传，仅校验 2–10 字节帧头，绝不攒整帧载荷 ----
    if (!fromClient) {
      let hdrBuf = Buffer.alloc(0);
      let pendingTail = null;
      let remainingPayload = 0;
      let inFragmented = false;
      let msgBytes = 0;
      let queuedServerFrames = [];

      const isAtMessageBoundary = () => hdrBuf.length === 0 && remainingPayload === 0 && !inFragmented;

      const clearState = () => {
        hdrBuf = Buffer.alloc(0);
        pendingTail = null;
        remainingPayload = 0;
        inFragmented = false;
        msgBytes = 0;
        queuedServerFrames = [];
      };

      function flushQueuedServerFrames() {
        if (queuedServerFrames.length === 0) return;
        const pending = queuedServerFrames;
        queuedServerFrames = [];
        for (const frameBuf of pending) writeOut(frameBuf);
      }

      function enqueueServerFrame(frameBuf) {
        if (aborted || conn.closed || !frameBuf || !frameBuf.length) return;
        if (conn.failed || isAtMessageBoundary()) {
          writeOut(frameBuf);
          return;
        }
        if (queuedServerFrames.length >= MAX_QUEUED_SERVER_FRAMES) {
          queuedServerFrames.shift(); // 有界队列：超上限丢弃最旧排队回帧，防内存无限增长
        }
        queuedServerFrames.push(frameBuf);
      }

      function flushRaw() {
        const queued = remainingPayload === 0 ? queuedServerFrames : [];
        const h = hdrBuf;
        const t = pendingTail;
        clearState();
        // 转为 fail-open 时，仅在帧边界（remainingPayload===0）写出排队的代理回帧；若处于帧载荷中间，丢弃排队回帧避免破坏帧边界
        for (const frameBuf of queued) writeOut(frameBuf);
        if (h && h.length) writeOut(h);
        if (t && t.length) writeOut(t);
      }

      function feed(chunk) {
        if (aborted || !chunk || !chunk.length) return;
        if (conn.failed) {
          writeOut(chunk);
          return;
        }
        let off = 0;
        while (off < chunk.length) {
          if (remainingPayload > 0) {
            const take = Math.min(remainingPayload, chunk.length - off);
            writeOut(off === 0 && take === chunk.length ? chunk : chunk.subarray(off, off + take));
            off += take;
            remainingPayload -= take;
            if (remainingPayload === 0 && isAtMessageBoundary()) {
              flushQueuedServerFrames();
            }
            continue;
          }
          // 凑帧头（先凑 2 字节，再按 len7 决定 2 / 4 / 10 字节）
          const needFirst = hdrBuf.length < 2 ? 2 - hdrBuf.length : 0;
          if (needFirst > 0) {
            const take = Math.min(needFirst, chunk.length - off);
            hdrBuf = hdrBuf.length ? Buffer.concat([hdrBuf, chunk.subarray(off, off + take)]) : Buffer.from(chunk.subarray(off, off + take));
            off += take;
            if (hdrBuf.length < 2) return;
          }
          const len7 = hdrBuf[1] & 0x7f;
          const headerLen = len7 === 126 ? 4 : len7 === 127 ? 10 : 2;
          if (hdrBuf.length < headerLen) {
            const take = Math.min(headerLen - hdrBuf.length, chunk.length - off);
            hdrBuf = Buffer.concat([hdrBuf, chunk.subarray(off, off + take)]);
            off += take;
            if (hdrBuf.length < headerLen) return;
          }
          const b0 = hdrBuf[0];
          const b1 = hdrBuf[1];
          const fin = (b0 & 0x80) !== 0;
          const rsv = b0 & 0x70;
          const opcode = b0 & 0x0f;
          const masked = (b1 & 0x80) !== 0;
          let payloadLen = len7;
          let err = null;
          if (len7 === 126) {
            payloadLen = hdrBuf.readUInt16BE(2);
          } else if (len7 === 127) {
            const big = hdrBuf.readBigUInt64BE(2);
            if (big > BigInt(MAX_PAYLOAD_BYTES)) err = `64 位帧长 ${big} 超上限 ${MAX_PAYLOAD_BYTES}`;
            else payloadLen = Number(big);
          }
          if (!err && rsv !== 0) err = `RSV 位非零（扩展已禁用，无法解析压缩帧）: ${rsv}`;
          if (!err && opcode >= 0x8) {
            if (!fin) err = '控制帧不允许分片';
            else if (payloadLen > 125) err = `控制帧载荷超 125 字节: ${payloadLen}`;
          }
          if (!err && masked) err = '服务端方向帧不应带掩码';
          if (!err && payloadLen > MAX_PAYLOAD_BYTES) err = `帧载荷超上限: ${payloadLen}`;
          if (!err && (opcode === OP_TEXT || opcode === OP_BINARY) && inFragmented) {
            err = '上一分片消息未 FIN 即出现新数据帧';
          }
          if (err) {
            pendingTail = off < chunk.length ? chunk.subarray(off) : null;
            conn.fail(err);
            return;
          }
          if (opcode === OP_TEXT || opcode === OP_BINARY) {
            msgBytes = payloadLen;
            if (msgBytes > effectiveMaxPayloadBytes) {
              abortOversizedMessage(`单帧载荷 ${msgBytes} 超上限 ${effectiveMaxPayloadBytes}`, clearState);
              return;
            }
            inFragmented = !fin;
          } else if (opcode === OP_CONT) {
            if (!inFragmented) {
              if (payloadLen > effectiveMaxPayloadBytes) {
                abortOversizedMessage(`游离续帧载荷 ${payloadLen} 超上限 ${effectiveMaxPayloadBytes}`, clearState);
                return;
              }
            } else {
              msgBytes += payloadLen;
              if (msgBytes > effectiveMaxPayloadBytes) {
                abortOversizedMessage(`分片累计载荷 ${msgBytes} 超上限 ${effectiveMaxPayloadBytes}`, clearState);
                return;
              }
              if (fin) {
                inFragmented = false;
                msgBytes = 0;
              }
            }
          }
          const outHdr = hdrBuf;
          hdrBuf = Buffer.alloc(0);
          writeOut(outHdr);
          remainingPayload = payloadLen;
          if (remainingPayload === 0 && isAtMessageBoundary()) {
            flushQueuedServerFrames();
          }
        }
      }

      return {
        feed,
        flushRaw,
        enqueueServerFrame,
        cleanup: () => {
          queuedServerFrames = [];
          cleanupDrain();
        },
      };
    }

    // ---- 浏览器→上游：分片列表队列，凑齐一整帧才合并一次 ----
    let chunks = [];
    let headOffset = 0;
    let bufferedBytes = 0;
    let msgFrames = null; // 当前分片消息的各帧（含原字节），FIN 到齐后统一裁决
    let msgOpcode = OP_TEXT;
    let msgBytes = 0; // 当前分片消息累计载荷字节数（OP_CONT 累加，超上限丢弃并关连接）

    const clearState = () => {
      chunks = [];
      headOffset = 0;
      bufferedBytes = 0;
      msgFrames = null;
      msgBytes = 0;
    };

    function peekByte(pos) {
      let idx = pos + headOffset;
      for (let i = 0; i < chunks.length; i++) {
        const c = chunks[i];
        if (idx < c.length) return c[idx];
        idx -= c.length;
      }
      return -1;
    }

    function peekHeaderBytes(len) {
      const first = chunks[0];
      if (first && headOffset + len <= first.length) {
        return first.subarray(headOffset, headOffset + len);
      }
      const out = Buffer.allocUnsafe(len);
      let written = 0;
      let skip = headOffset;
      for (let i = 0; i < chunks.length && written < len; i++) {
        const c = chunks[i];
        const avail = c.length - skip;
        if (avail <= 0) { skip = 0; continue; }
        const take = Math.min(avail, len - written);
        c.copy(out, written, skip, skip + take);
        written += take;
        skip = 0;
      }
      return out;
    }

    function consumeBytes(len) {
      const first = chunks[0];
      if (first && headOffset + len <= first.length) {
        const slice = first.subarray(headOffset, headOffset + len);
        headOffset += len;
        bufferedBytes -= len;
        if (headOffset >= first.length) {
          chunks.shift();
          headOffset = 0;
        }
        return slice;
      }
      const parts = [];
      let remain = len;
      while (remain > 0 && chunks.length > 0) {
        const c = chunks[0];
        const avail = c.length - headOffset;
        if (avail <= remain) {
          parts.push(headOffset === 0 ? c : c.subarray(headOffset));
          chunks.shift();
          headOffset = 0;
          remain -= avail;
        } else {
          parts.push(c.subarray(headOffset, headOffset + remain));
          headOffset += remain;
          remain = 0;
        }
      }
      bufferedBytes -= len;
      return parts.length === 1 ? parts[0] : Buffer.concat(parts, len);
    }

    function flushRaw() {
      const parts = [];
      if (msgFrames) for (const f of msgFrames) parts.push(f.raw);
      for (let i = 0; i < chunks.length; i++) {
        const c = chunks[i];
        if (i === 0 && headOffset > 0) {
          if (headOffset < c.length) parts.push(c.subarray(headOffset));
        } else if (c.length > 0) {
          parts.push(c);
        }
      }
      clearState();
      if (parts.length) writeOut(parts.length === 1 ? parts[0] : Buffer.concat(parts));
    }

    function forwardFrames(frames) {
      for (const f of frames) writeOut(f.raw);
    }

    function completeMessage() {
      const frames = msgFrames;
      msgFrames = null;
      msgBytes = 0;
      if (!frames || !frames.length) return;
      let parsed = null;
      if (msgOpcode === OP_TEXT) {
        try {
          const payloadBuf = frames.length === 1 ? frames[0].payload : Buffer.concat(frames.map((f) => f.payload));
          const j = JSON.parse(payloadBuf.toString('utf8'));
          if (j && typeof j === 'object' && !Array.isArray(j)) parsed = j;
        } catch {
          parsed = null; // 非 JSON 文本帧 → 不是协议消息，原样转发
        }
      }
      const paneId = parsed && typeof parsed.pane_id === 'string' && parsed.pane_id ? parsed.pane_id : null;
      const type = parsed ? String(parsed.type || '') : '';
      // 登记先于拦截：被丢弃的真人键入帧仍是「人真打过字」的证据（D3 RESTORE 前提）。
      if (parsed) registerClientMessage(conn, parsed, paneId);
      const roInfo = paneId != null ? readOnlyInfo(paneId) : null;
      const shouldDrop =
        paneId != null &&
        (isLockedPane(paneId) || roInfo != null) &&
        DROPPED_CLIENT_TYPES.has(type) &&
        !(type === 'input' && parsed.automatic === true);
      if (!shouldDrop) {
        forwardFrames(frames);
        return;
      }
      // I-132：逐次记录丢弃（同锁帧回帧仍每连接每锁一次，见 sendLockErrorOnce）。
      auditRefusal({
        paneId,
        connId: conn.id,
        type,
        phase: roInfo ? WS_GATE_READONLY_CODE : refusalPhase(paneId),
        action: 'drop',
        via: 'ws',
      });
      dropAndReply(conn, parsed, paneId, type, roInfo);
    }

    function handleFrame(f) {
      if (f.opcode === OP_CLOSE || f.opcode === OP_PING || f.opcode === OP_PONG) {
        writeOut(f.raw); // ping/pong/close 原样转发（D6）
        return;
      }
      if (f.opcode === OP_TEXT || f.opcode === OP_BINARY) {
        if (msgFrames) {
          conn.fail('上一分片消息未 FIN 即出现新数据帧');
          return;
        }
        msgOpcode = f.opcode;
        msgBytes = f.payloadLen ?? (f.payload ? f.payload.length : 0);
        if (msgBytes > effectiveMaxPayloadBytes) {
          abortOversizedMessage(`单帧载荷 ${msgBytes} 超上限 ${effectiveMaxPayloadBytes}`, clearState);
          return;
        }
        msgFrames = [f];
      } else if (f.opcode === OP_CONT) {
        const chunkBytes = f.payloadLen ?? (f.payload ? f.payload.length : 0);
        if (!msgFrames) {
          // 游离续帧：边界仍完整，按单帧原样转发，不视为解析错（单帧超上限同样关连接）
          if (chunkBytes > effectiveMaxPayloadBytes) {
            abortOversizedMessage(`游离续帧载荷 ${chunkBytes} 超上限 ${effectiveMaxPayloadBytes}`, clearState);
            return;
          }
          forwardFrames([f]);
          return;
        }
        msgBytes += chunkBytes;
        if (msgBytes > effectiveMaxPayloadBytes) {
          abortOversizedMessage(`分片累计载荷 ${msgBytes} 超上限 ${effectiveMaxPayloadBytes}`, clearState);
          return;
        }
        msgFrames.push(f);
      } else {
        // 未知操作码：边界完整、原样转发（保持拦截能力，不 fail-open）
        forwardFrames([f]);
        return;
      }
      if (f.fin) completeMessage();
    }

    /** 尝试从分片队列头解析一帧。null=需更多数据；{error}=结构错；否则消费该帧并返回帧描述。 */
    function tryConsumeFrame() {
      if (bufferedBytes < 2) return null;
      const b0 = peekByte(0);
      const b1 = peekByte(1);
      const fin = (b0 & 0x80) !== 0;
      const rsv = b0 & 0x70;
      const opcode = b0 & 0x0f;
      const masked = (b1 & 0x80) !== 0;
      const len7 = b1 & 0x7f;
      let off = 2;
      let payloadLen = len7;
      if (len7 === 126) {
        if (bufferedBytes < 4) return null;
        const h = peekHeaderBytes(4);
        payloadLen = h.readUInt16BE(2);
        off = 4;
      } else if (len7 === 127) {
        if (bufferedBytes < 10) return null;
        const h = peekHeaderBytes(10);
        const big = h.readBigUInt64BE(2);
        if (big > BigInt(MAX_PAYLOAD_BYTES)) return { error: `64 位帧长 ${big} 超上限 ${MAX_PAYLOAD_BYTES}` };
        payloadLen = Number(big);
        off = 10;
      }
      if (rsv !== 0) return { error: `RSV 位非零（扩展已禁用，无法解析压缩帧）: ${rsv}` };
      if (opcode >= 0x8) {
        if (!fin) return { error: '控制帧不允许分片' };
        if (payloadLen > 125) return { error: `控制帧载荷超 125 字节: ${payloadLen}` };
      }
      // 客户端→上游必须带掩码（RFC 6455）
      if (!masked) return { error: '客户端方向帧必须带掩码' };
      if (payloadLen > MAX_PAYLOAD_BYTES) return { error: `帧载荷超上限: ${payloadLen}` };
      const totalLen = off + 4 + payloadLen;
      if (bufferedBytes < totalLen) return null;
      const raw = consumeBytes(totalLen);
      const needUnmask = opcode === OP_TEXT || (opcode === OP_CONT && msgFrames && msgOpcode === OP_TEXT);
      const payload = needUnmask
        ? unmaskPayload(raw, off + 4, payloadLen, raw.subarray(off, off + 4))
        : null;
      return { frame: { fin, opcode, payload, payloadLen, raw } };
    }

    function feed(chunk) {
      if (aborted || !chunk || !chunk.length) return; // 已因分片超上限关连接：后续字节直接丢弃，不再透传
      if (conn.failed) {
        writeOut(chunk); // 已 fail-open：原始透传
        return;
      }
      chunks.push(chunk);
      bufferedBytes += chunk.length;
      for (;;) {
        const r = tryConsumeFrame();
        if (r === null) break;
        if (r.error) {
          conn.fail(r.error);
          return;
        }
        conn.lastFrameAt = now();
        handleFrame(r.frame);
        if (conn.failed) return;
      }
    }

    return { feed, flushRaw, cleanup: cleanupDrain };
  }

  function wrapUpgrade(clientSocket, upSocket, clientHead, upHead) {
    const conn = {
      id: ++connSeq,
      presenceActive: null, // null = 未自报（在看判定按「在看」处理，D3）
      attached: new Set(),
      watched: new Set(),
      conversationWatch: new Set(),
      lastFrameAt: 0,
      /** paneId → 已回过 error 帧的锁定纪元（每连接每次锁定只回一次） */
      lockErrorEpoch: new Map(),
      failed: false,
      closed: false,
      clientSocket,
      upstreamSocket: upSocket,
    };
    connections.add(conn);
    const c2u = makeRelay(conn, clientSocket, upSocket, true);
    const u2c = makeRelay(conn, upSocket, clientSocket, false);
    conn.enqueueServerFrame = u2c.enqueueServerFrame;
    conn.fail = (reason) => {
      if (conn.failed) return;
      conn.failed = true;
      safeLog(`[ws-gate] 连接 #${conn.id} 帧解析出错，退回原始透传（fail-open）: ${reason}`);
      c2u.flushRaw();
      u2c.flushRaw();
    };
    const cleanup = () => {
      if (conn.closed) return;
      conn.closed = true;
      c2u.cleanup();
      u2c.cleanup();
      connections.delete(conn);
    };
    clientSocket.on('close', () => {
      cleanup();
      upSocket.destroy();
    });
    upSocket.on('close', () => {
      cleanup();
      clientSocket.destroy();
    });
    clientSocket.on('error', () => upSocket.destroy());
    upSocket.on('error', () => clientSocket.destroy());
    // 握手后首包（head/upHead）也走解析器，保证 fail-open 覆盖首帧
    if (upHead && upHead.length) u2c.feed(upHead);
    if (clientHead && clientHead.length) c2u.feed(clientHead);
    clientSocket.on('data', (c) => c2u.feed(c));
    upSocket.on('data', (c) => u2c.feed(c));
    return conn.id;
  }

  /** D3 在看判定：attach ∪ watch ∪ conversation-watch 含该窗格，且 presence 为真/未知，或 30 秒内有客户端帧。 */
  function isViewed(paneId) {
    const id = String(paneId || '');
    if (!id) return false;
    const t = now();
    for (const conn of connections) {
      if (!(conn.attached.has(id) || conn.watched.has(id) || conn.conversationWatch.has(id))) continue;
      if (conn.presenceActive !== false) return true; // true 或未知（未自报）→ 按在看
      if (conn.lastFrameAt > 0 && t - conn.lastFrameAt <= viewedWindowMs) return true;
    }
    return false;
  }

  /** D3「确认人真打过字」：窗格自 sinceMs 毫秒前至今是否出现过非 automatic 的 input/keys/insert。 */
  function sawTypedInput(paneId, sinceMs) {
    const ps = panes.get(String(paneId || ''));
    if (!ps || !ps.lastTypedAt) return false;
    const windowMs = Number(sinceMs);
    if (!Number.isFinite(windowMs)) return false;
    return ps.lastTypedAt >= now() - windowMs;
  }

  /** 投递员设置/解除窗格阶段（preview | locked | manual_clear | ''=无）。锁态迁移统一收口递增纪元/补恢复帧。 */
  function setPhase(paneId, phase, meta) {
    const id = String(paneId || '');
    if (!id) return { pane_id: '', phase: '', epoch: 0, until: null, rotating: false };
    const ps = paneState(id, true);
    const wasLocked = isLockedPane(id);
    const next = phase === 'preview' || phase === 'locked' || phase === 'manual_clear' ? phase : '';
    ps.phase = next;
    const untilNum = meta && meta.until != null ? Number(meta.until) : NaN;
    ps.until = Number.isFinite(untilNum) ? untilNum : null;
    applyLockTransition(id, ps, wasLocked);
    return { pane_id: id, phase: next, epoch: ps.epoch, until: ps.until, rotating: ps.rotating === true };
  }

  /**
   * I-125：会话新生（lifecycle=rotating）期间拒收浏览器 / Ovis 原生 App 输入。
   * 独立于 phase 的布尔锁：邮局投递的 setPhase locked/解锁不会清掉本锁（反之亦然）。
   * 锁态迁移与恢复帧由 applyLockTransition 统一处理。
   */
  function setRotating(paneId, active, _meta) {
    const id = String(paneId || '');
    if (!id) return { pane_id: '', rotating: false, phase: '', epoch: 0, until: null };
    const ps = paneState(id, true);
    const wasLocked = isLockedPane(id);
    ps.rotating = active === true;
    applyLockTransition(id, ps, wasLocked);
    return { pane_id: id, rotating: ps.rotating, phase: ps.phase, epoch: ps.epoch, until: ps.until };
  }

  /** 诊断快照（只读深拷贝）：连接登记与窗格阶段。 */
  function snapshot() {
    const paneEntries = new Map(panes);
    for (const id of readonlyPanes.keys()) {
      if (!paneEntries.has(id)) paneEntries.set(id, { phase: '', until: null, epoch: 0, lastTypedAt: 0, rotating: false });
    }
    return {
      now: now(),
      panes: Object.fromEntries(
        Array.from(paneEntries.entries()).map(([id, ps]) => {
          const ro = readOnlyInfo(id);
          return [
            id,
            {
              phase: ps.phase,
              until: ps.until,
              locked: isLockedPane(id),
              epoch: ps.epoch,
              lastTypedAt: ps.lastTypedAt || null,
              rotating: ps.rotating === true,
              lockCode: lockReasonCode(id) || null,
              ...(ro ? { readOnly: true, jobId: ro.jobId || '' } : {}),
            },
          ];
        }),
      ),
      connections: Array.from(connections).map((conn) => ({
        id: conn.id,
        presenceActive: conn.presenceActive,
        attached: Array.from(conn.attached),
        watched: Array.from(conn.watched),
        conversationWatch: Array.from(conn.conversationWatch),
        lastFrameAt: conn.lastFrameAt || null,
        failed: conn.failed,
      })),
    };
  }

  /**
   * D6 HTTP 门禁：仅对 GUARDED_POST_PATHS 内的 POST 生效。判读 JSON 体（上限 httpBodyLimit，
   * 默认 1 MiB）取 pane_id，locked → {engaged:true, locked:true}（423）；其余 {locked:false}
   * （proxyHttp 按原字节回注续传）。Fail-Closed：请求体超过上限 → 413 payload_too_large；
   * 截断/残缺 JSON（异常终止、声明长度未满、以 {/[ 起始的残体或含 pane_id 片段）解析失败且
   * 存在任何活跃锁窗格 → 423 mail_delivering；完整送达的纯文本非 JSON 维持既有透传（无锁时
   * 透传交上游回 400），超限体一律 413 Fail-Closed，不透传至上游。
   * 永不 reject；对范围外请求 {engaged:false}（调用方按旧管道原样转发）。
   */
  function httpGuard(req) {
    return new Promise((resolve) => {
      if (!isGuardedMailPost(req)) {
        resolve({ engaged: false, locked: false, pane_id: null, code: null, prefix: null, rest: null });
        return;
      }
      const chunks = [];
      let total = 0;
      let ended = false;
      let abnormalEnd = false;
      let settled = false;
      let oversized = false;
      const settle = () => {
        if (settled) return;
        settled = true;
        try {
          req.pause?.();
        } catch {
          /* ignore */
        }
        try { req.removeListener?.('data', onData); } catch { /* ignore */ }
        try { req.removeListener?.('end', onEnd); } catch { /* ignore */ }
        try { req.removeListener?.('error', onError); } catch { /* ignore */ }
        try { req.removeListener?.('aborted', onAbort); } catch { /* ignore */ }
        const prefix = chunks.length ? Buffer.concat(chunks) : Buffer.alloc(0);
        let pane_id = null;
        let locked = false;
        let roInfo = null;
        let parseFailed = false;
        try {
          const j = JSON.parse(prefix.toString('utf8'));
          if (j && typeof j === 'object' && !Array.isArray(j) && typeof j.pane_id === 'string' && j.pane_id) {
            pane_id = j.pane_id;
            locked = isLockedPane(pane_id);
            roInfo = readOnlyInfo(pane_id);
          }
        } catch {
          parseFailed = true;
        }
        // 头部 pane_id 定位（超限时 prefix 被截断，整体 JSON 必解析失败，故直接从头部文本提取）。
        let headPaneId = null;
        try {
          const m = /"pane_id"\s*:\s*"([^"]+)"/.exec(prefix.subarray(0, 64 * 1024).toString('utf8'));
          if (m) headPaneId = m[1];
        } catch {
          /* ignore */
        }
        if (oversized) {
          // 超过 httpBodyLimit：Fail-Closed 413 payload_too_large，不透传至上游。
          resolve({
            engaged: true,
            locked: true,
            status: 413,
            code: 'payload_too_large',
            error: '请求体超过 1 MiB 限制',
            pane_id: locked ? pane_id : (headPaneId !== null && isLockedPane(headPaneId) ? headPaneId : null),
            prefix: Buffer.from(prefix.subarray(0, effectiveHttpBodyLimit)),
            rest: req,
          });
          return;
        }
        const headRoInfo = headPaneId ? readOnlyInfo(headPaneId) : null;
        const anyLocked = hasAnyLockedPane();
        const anyReadOnly = headRoInfo != null || hasAnyReadOnlyPane();
        if (parseFailed && (anyLocked || anyReadOnly)) {
          const headText = prefix.toString('utf8');
          const declared = Number(req.headers?.['content-length'] ?? req.headers?.['Content-Length']);
          const truncated = abnormalEnd
            || (Number.isFinite(declared) && declared > total)
            || /^\s*[[{]/.test(headText)
            || headText.includes('"pane_id"');
          if (truncated) {
            // 截断 / 残缺 JSON 且存在活跃锁/只读窗格：无法定位目标窗格，Fail-Closed 423。
            if (headRoInfo || (!anyLocked && anyReadOnly)) {
              resolve({
                engaged: true,
                locked: true,
                status: 423,
                pane_id: headRoInfo ? headPaneId : null,
                code: WS_GATE_READONLY_CODE,
                error: WS_GATE_READONLY_MESSAGE,
                readOnly: true,
                jobId: (headRoInfo && headRoInfo.jobId) || '',
                prefix,
                rest: null,
              });
            } else {
              resolve({ engaged: true, locked: true, status: 423, pane_id: null, code: 'mail_delivering', prefix, rest: null });
            }
            return;
          }
          // 完整送达的纯文本非 JSON：维持既有透传语义（阶段 079 T12/T16），交上游处置。
        }
        const blocked = locked || roInfo != null;
        const code = roInfo ? WS_GATE_READONLY_CODE : locked ? lockReasonCode(pane_id) : null;
        // I-132：HTTP 等效输入被 423 拦下时逐次记一行（不含正文）。
        if (blocked) {
          auditRefusal({ paneId: pane_id, connId: 'http', type: guardedHttpType(req?.url), phase: roInfo ? WS_GATE_READONLY_CODE : refusalPhase(pane_id), action: 'http_423', via: 'http' });
        }
        resolve({
          engaged: true,
          locked: blocked,
          pane_id: blocked ? pane_id : null,
          code,
          ...(roInfo ? { status: 423, error: WS_GATE_READONLY_MESSAGE, readOnly: true, jobId: roInfo.jobId || '' } : {}),
          prefix,
          rest: ended ? null : req,
        });
      };
      const earlyParse = () => {
        try {
          const j = JSON.parse(Buffer.concat(chunks).toString('utf8'));
          if (j && typeof j === 'object') settle();
        } catch {
          /* 未读全，继续 */
        }
      };
      const onData = (chunk) => {
        if (settled) return;
        const bufChunk = Buffer.isBuffer(chunk) ? chunk : Buffer.from(chunk);
        total += bufChunk.length;
        if (total > effectiveHttpBodyLimit) {
          oversized = true;
          settle();
          return;
        }
        chunks.push(bufChunk);
        if (total <= HTTP_EARLY_PARSE_LIMIT) earlyParse();
      };
      const onEnd = () => {
        ended = true;
        settle();
      };
      const onError = () => {
        ended = true;
        abnormalEnd = true;
        settle();
      };
      const onAbort = () => {
        ended = true;
        abnormalEnd = true;
        settle();
      };
      req.on('data', onData);
      req.on('end', onEnd);
      req.on('error', onError);
      req.on('aborted', onAbort);
    });
  }

  return {
    wrapUpgrade,
    httpGuard,
    setPhase,
    setRotating,
    setReadOnly,
    setReadOnlyPanes,
    isReadOnly,
    isReadOnlyPane: isReadOnly,
    readOnlyInfo,
    isViewed,
    sawTypedInput,
    snapshot,
    isLockedPane,
    lockReasonCode,
    hasAnyLockedPane,
    hasAnyReadOnlyPane,
  };
}
