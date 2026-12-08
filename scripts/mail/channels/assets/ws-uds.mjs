// 最小 WebSocket-over-Unix-Domain-Socket 客户端（零依赖：node:net + node:crypto）。
// codex app-server 的 unix:// 传输即 WebSocket over UDS（服务端完成 HTTP 101 升级）。
// 只处理文本帧、ping/pong 与 close；文本分片会重组。客户端发出的帧一律按 RFC 6455 掩码。

import { createConnection } from 'node:net';
import { createHash, randomBytes } from 'node:crypto';

const WS_GUID = '258EAFA5-E914-47DA-95CA-C5AB0DC85B11';

export class WsUds {
  constructor(socketPath) {
    if (typeof socketPath !== 'string' || socketPath.length === 0) {
      throw new Error('socket_path_required');
    }
    this.path = socketPath;
    this.sock = null;
    this.buf = Buffer.alloc(0);
    this.open = false;
    this.closed = false;
    this.onframe = null;
    this.frames = [];
    this._handshake = null;
    this._acceptKey = null;
    this._fragments = [];
    this._timer = null;
  }

  /** 建立连接并完成 HTTP 101 握手；超时或握手失败抛错。 */
  connect(timeoutMs = 8000) {
    if (this._handshake) return this._handshake;
    this._handshake = new Promise((resolve, reject) => {
      let settled = false;
      const fail = (err) => {
        if (settled) return;
        settled = true;
        clearTimeout(this._timer);
        this.close();
        reject(err instanceof Error ? err : new Error(String(err)));
      };
      const ok = () => {
        if (settled) return;
        settled = true;
        clearTimeout(this._timer);
        resolve();
      };
      this._timer = setTimeout(() => fail(new Error('uds_ws_timeout')), timeoutMs);

      let sock;
      try {
        sock = createConnection(this.path);
      } catch (err) {
        fail(err);
        return;
      }
      this.sock = sock;

      sock.on('connect', () => {
        const key = randomBytes(16).toString('base64');
        this._acceptKey = createHash('sha1').update(key + WS_GUID).digest('base64');
        sock.write(
          [
            'GET / HTTP/1.1',
            'Host: localhost',
            'Upgrade: websocket',
            'Connection: Upgrade',
            `Sec-WebSocket-Key: ${key}`,
            'Sec-WebSocket-Version: 13',
            '',
            '',
          ].join('\r\n'),
        );
      });

      sock.on('data', (chunk) => {
        this.buf = Buffer.concat([this.buf, chunk]);
        if (!this.open) {
          try {
            if (!this._tryHandshake()) return;
          } catch (err) {
            fail(err);
            return;
          }
          ok();
        }
        this._drainFrames();
      });

      sock.on('error', (err) => fail(new Error(err?.code || String(err))));
      sock.on('close', () => {
        this.closed = true;
        if (!settled) fail(new Error('uds_ws_closed'));
      });
    });
    return this._handshake;
  }

  _tryHandshake() {
    const idx = this.buf.indexOf('\r\n\r\n');
    if (idx < 0) return false;
    const head = this.buf.subarray(0, idx).toString('latin1');
    this.buf = this.buf.subarray(idx + 4);
    const firstLine = head.split('\r\n')[0] || '';
    if (!/^HTTP\/1\.[01] 101\b/.test(firstLine)) {
      throw new Error(`ws_handshake_failed:${firstLine || 'no_status'}`);
    }
    const accept = /^Sec-WebSocket-Accept:\s*(.+)$/im.exec(head);
    if (accept && this._acceptKey && accept[1].trim() !== this._acceptKey) {
      throw new Error('ws_handshake_failed:bad_accept');
    }
    this.open = true;
    return true;
  }

  _drainFrames() {
    for (;;) {
      const b = this.buf;
      if (b.length < 2) return;
      const fin = (b[0] & 0x80) !== 0;
      const opcode = b[0] & 0x0f;
      const masked = (b[1] & 0x80) !== 0;
      let len = b[1] & 0x7f;
      let off = 2;
      if (len === 126) {
        if (b.length < 4) return;
        len = b.readUInt16BE(2);
        off = 4;
      } else if (len === 127) {
        if (b.length < 10) return;
        len = Number(b.readBigUInt64BE(2));
        off = 10;
      }
      const maskLen = masked ? 4 : 0;
      if (b.length < off + maskLen + len) return;
      const mask = masked ? b.subarray(off, off + 4) : null;
      off += maskLen;
      const payload = Buffer.from(b.subarray(off, off + len));
      if (mask) {
        for (let i = 0; i < payload.length; i += 1) payload[i] ^= mask[i & 3];
      }
      this.buf = b.subarray(off + len);
      this._handleFrame(opcode, fin, payload);
    }
  }

  _handleFrame(opcode, fin, payload) {
    if (opcode === 0x8) {
      this.close();
      return;
    }
    if (opcode === 0x9) {
      this._sendFrame(0xa, payload);
      return;
    }
    if (opcode === 0xa) return;
    if (opcode !== 0x1 && opcode !== 0x0) return; // 二进制帧不用于 JSON-RPC
    this._fragments.push(payload);
    if (!fin) return;
    const text = Buffer.concat(this._fragments).toString('utf8');
    this._fragments = [];
    if (typeof this.onframe === 'function') this.onframe(text);
    else this.frames.push(text);
  }

  _sendFrame(opcode, payload) {
    if (!this.sock || this.closed) throw new Error('ws_not_open');
    const body = Buffer.isBuffer(payload) ? payload : Buffer.from(String(payload), 'utf8');
    const mask = randomBytes(4);
    let header;
    if (body.length < 126) {
      header = Buffer.alloc(2);
      header[0] = 0x80 | opcode;
      header[1] = 0x80 | body.length;
    } else if (body.length < 65536) {
      header = Buffer.alloc(4);
      header[0] = 0x80 | opcode;
      header[1] = 0x80 | 126;
      header.writeUInt16BE(body.length, 2);
    } else {
      header = Buffer.alloc(10);
      header[0] = 0x80 | opcode;
      header[1] = 0x80 | 127;
      header.writeBigUInt64BE(BigInt(body.length), 2);
    }
    const masked = Buffer.alloc(body.length);
    for (let i = 0; i < body.length; i += 1) masked[i] = body[i] ^ mask[i & 3];
    this.sock.write(Buffer.concat([header, mask, masked]));
  }

  /** 发送一个文本帧（自动掩码）。 */
  sendText(text) {
    this._sendFrame(0x1, text);
  }

  close() {
    this.closed = true;
    clearTimeout(this._timer);
    try {
      this.sock?.destroy();
    } catch {
      /* 已关闭 */
    }
  }
}
