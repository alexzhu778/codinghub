// Agent 面板（agent_panel）反向代理、WebSocket 透传与 CodingHub 托管子进程模块（挂点：/_panel/*）
// - 默认采用本机 Unix Domain Socket 通信（不占用任何独立 TCP 端口），并由 CodingHub (:7320) 托管拉起/停止 agent-panel；
// - 若显式设置 AGENT_PANEL_URL=http://...（如隔离测试或外部后端覆盖），则平滑回退到 HTTP 转发模式；
// - 所有 HTTP 与 WS 请求先由 server.mjs 完成统一白名单鉴权与同源 CSRF 校验后再转发。

import http from 'node:http';
import { spawn } from 'node:child_process';
import { existsSync, mkdirSync, unlinkSync } from 'node:fs';
import { dirname, join, resolve } from 'node:path';
import { homedir } from 'node:os';
import { fileURLToPath } from 'node:url';
import { checkSameOrigin } from './portal.mjs';

const HERE = dirname(fileURLToPath(import.meta.url));
const DEFAULT_DEPLOY_ROOT = resolve(HERE, '..', '..');

export function defaultAgentPanelSocketPath() {
  if (process.env.AGENT_PANEL_UNIX_SOCKET) {
    return process.env.AGENT_PANEL_UNIX_SOCKET;
  }
  if (process.env.CODINGHUB_PANEL_SOCKET) {
    return process.env.CODINGHUB_PANEL_SOCKET;
  }
  const runtimeBase = process.env.XDG_RUNTIME_DIR || join(homedir(), '.local', 'state', 'codinghub');
  return join(runtimeBase, 'codinghub-agent-panel.sock');
}

export function findAgentPanelBinary(deployRoot = DEFAULT_DEPLOY_ROOT) {
  const candidates = [
    process.env.AGENT_PANEL_BIN,
    deployRoot ? join(deployRoot, 'bin', 'agent-panel') : null,
    deployRoot ? join(deployRoot, 'agent-panel', 'target', 'release', 'agent-panel') : null,
    join(homedir(), '.local', 'bin', 'agent-panel'),
    '/usr/local/bin/agent-panel',
  ].filter(Boolean);
  for (const p of candidates) {
    if (existsSync(p)) return p;
  }
  return null;
}

export function createAgentPanelProxy({
  upstreamUrl = process.env.AGENT_PANEL_URL || '',
  socketPath = defaultAgentPanelSocketPath(),
  upstreamToken = process.env.AGENT_PANEL_TOKEN || '',
  managed = process.env.AGENT_PANEL_MANAGED !== '0' && process.env.CODINGHUB_PANEL_AUTOSTART !== '0',
} = {}) {
  const useTcp = Boolean(String(upstreamUrl || '').trim());
  const targetUrl = useTcp ? new URL(upstreamUrl) : null;
  const panelOrigin = useTcp ? targetUrl.origin : `unix://${socketPath}`;

  let child = null;
  let managedOwned = false;
  let stopping = false;
  let restartTimer = null;

  function stripPrefix(rawPath) {
    const stripped = String(rawPath || '/').replace(/^\/_panel(?=\/|$|\?)/, '');
    return stripped.startsWith('/') ? stripped : `/${stripped}`;
  }

  function buildHeaders(req) {
    const h = { ...(req.headers || {}), host: useTcp ? targetUrl.host : 'localhost' };
    delete h.origin;
    delete h.referer;
    if (upstreamToken && !h.authorization) {
      h.authorization = `Bearer ${upstreamToken}`;
    }
    return h;
  }

  function requestOptions(req, targetPath, method) {
    if (useTcp) {
      return {
        hostname: targetUrl.hostname,
        port: Number(targetUrl.port || 80),
        method,
        path: targetPath,
        headers: buildHeaders(req),
      };
    }
    return {
      socketPath,
      method,
      path: targetPath,
      headers: buildHeaders(req),
    };
  }

  /** fetchJson 专用：不依赖 IncomingMessage 的最小请求选项（headers 只含 host/accept/授权），既有代理路径 requestOptions 零变化。 */
  function bareRequestOptions(targetPath, method) {
    const headers = { accept: 'application/json', host: useTcp ? targetUrl.host : 'localhost' };
    if (upstreamToken) headers.authorization = `Bearer ${upstreamToken}`;
    if (useTcp) {
      return { hostname: targetUrl.hostname, port: Number(targetUrl.port || 80), method, path: targetPath, headers };
    }
    return { socketPath, method, path: targetPath, headers };
  }

  /**
   * 直连 agent-panel 只读 JSON API（阶段 042 · I-029：server.mjs 能力清单的零上游网络消费入口）。
   * - apiPath 为上游路径（如 '/api/v1/system/rotate-capabilities'）；兼容传入 /_panel 前缀路径（复用 stripPrefix 剥除）；
   * - 复用与代理链完全相同的 Unix Socket / TCP 双模式（显式 AGENT_PANEL_URL 同样支持）；
   * - 成功返回 { ok: true, status, data }；任何失败（构造失败/连接错误/超时/非 2xx/非 JSON）一律返回
   *   { ok: false, error }，绝不抛出未捕获异常。
   */
  async function fetchJson(apiPath, timeoutMs = 4000) {
    let targetPath = stripPrefix(String(apiPath || '').trim());
    if (targetPath === '/') return { ok: false, error: 'fetchJson: apiPath 不能为空' };
    return await new Promise((resolve) => {
      let settled = false;
      let upReq = null;
      const timer = setTimeout(() => {
        try { upReq?.destroy(new Error(`超时（${timeoutMs}ms）`)); } catch { /* ignore */ }
        finish({ ok: false, error: `agent-panel 请求超时（${timeoutMs}ms）: ${targetPath}` });
      }, Math.max(1, Number(timeoutMs) || 4000));
      timer.unref?.();
      const finish = (v) => {
        if (settled) return;
        settled = true;
        clearTimeout(timer);
        resolve(v);
      };
      try {
        upReq = http.request(bareRequestOptions(targetPath, 'GET'), (upRes) => {
          const status = upRes.statusCode || 0;
          let raw = '';
          upRes.on('data', (c) => { raw += c.toString(); });
          upRes.on('end', () => {
            if (status < 200 || status >= 300) {
              finish({ ok: false, error: `agent-panel 返回 HTTP ${status}: ${raw.slice(0, 200)}`, status });
              return;
            }
            try {
              finish({ ok: true, status, data: JSON.parse(raw) });
            } catch {
              finish({ ok: false, error: `agent-panel 响应非 JSON: ${raw.slice(0, 120)}`, status });
            }
          });
          upRes.on('error', (e) => finish({ ok: false, error: `agent-panel 响应读取失败: ${e.message}` }));
        });
        upReq.on('error', (e) => finish({ ok: false, error: `agent-panel 不可达 (${panelOrigin}): ${e.message}` }));
        upReq.end();
      } catch (e) {
        finish({ ok: false, error: `agent-panel 请求构造失败: ${e.message}` });
      }
    });
  }

  function startManaged() {
    if (useTcp || !managed) return false;
    if (child && child.exitCode === null) return true;
    const bin = findAgentPanelBinary();
    if (!bin) {
      console.warn('[CodingHub/agent-panel] 未找到 agent-panel 二进制（期望 ~/.local/bin/agent-panel），/_panel/ 将在安装后可用');
      return false;
    }
    stopping = false;
    try {
      mkdirSync(dirname(socketPath), { recursive: true, mode: 0o700 });
    } catch { /* ignore */ }
    try {
      if (existsSync(socketPath)) unlinkSync(socketPath);
    } catch { /* ignore */ }

    const spawnOne = () => {
      if (stopping) return;
      try {
        if (existsSync(socketPath)) unlinkSync(socketPath);
      } catch { /* ignore */ }
      const proc = spawn(bin, ['--unix-socket', socketPath], {
        env: { ...process.env, AGENT_PANEL_UNIX_SOCKET: socketPath },
        stdio: ['ignore', 'pipe', 'pipe'],
      });
      child = proc;
      managedOwned = true;
      proc.stdout?.on('data', (buf) => {
        const line = String(buf).trim();
        if (line) console.log(`[agent-panel] ${line}`);
      });
      proc.stderr?.on('data', (buf) => {
        const line = String(buf).trim();
        if (line) console.error(`[agent-panel] ${line}`);
      });
      proc.on('exit', (code, sig) => {
        if (child === proc) child = null;
        if (stopping) return;
        console.warn(`[CodingHub/agent-panel] 子进程退出 (code=${code}, sig=${sig})，3 秒后自动拉起…`);
        restartTimer = setTimeout(() => {
          restartTimer = null;
          spawnOne();
        }, 3000);
        restartTimer.unref?.();
      });
      proc.on('error', (err) => {
        console.error(`[CodingHub/agent-panel] 启动失败: ${err.message}`);
      });
    };

    spawnOne();
    return true;
  }

  function stopManaged() {
    stopping = true;
    if (restartTimer) {
      clearTimeout(restartTimer);
      restartTimer = null;
    }
    if (child && child.exitCode === null) {
      try { child.kill('SIGTERM'); } catch { /* ignore */ }
    }
    child = null;
    if (!useTcp && managedOwned) {
      managedOwned = false;
      try {
        if (existsSync(socketPath)) unlinkSync(socketPath);
      } catch { /* ignore */ }
    }
  }

  function proxyHttp(req, res, rawUrl, auth = null) {
    // 纵深防御：调用方（server.mjs）已完成鉴权时透传 auth，watch 角色直拒；未透传时保持旧行为。
    if (auth?.role === 'watch') {
      res.writeHead(403, { 'Content-Type': 'application/json; charset=utf-8' });
      res.end(JSON.stringify({ error: '只读角色无权访问管理面板', code: 'forbidden_watch' }));
      return;
    }
    if (!['GET', 'HEAD', 'OPTIONS'].includes(req.method || 'GET')) {
      const og = checkSameOrigin(req);
      if (!og.ok) {
        res.writeHead(403, { 'Content-Type': 'application/json; charset=utf-8' });
        res.end(JSON.stringify({ error: og.reason, code: 'invalid_origin' }));
        return;
      }
    }
    const targetPath = stripPrefix(rawUrl);
    const upReq = http.request(requestOptions(req, targetPath, req.method), (upRes) => {
      const headers = { ...upRes.headers };
      delete headers['x-frame-options'];
      res.writeHead(upRes.statusCode || 502, headers);
      upRes.pipe(res);
    });
    upReq.on('error', (err) => {
      if (res.headersSent) return;
      const isApi = targetPath.startsWith('/api/');
      if (isApi) {
        res.writeHead(502, { 'Content-Type': 'application/json; charset=utf-8' });
        res.end(JSON.stringify({ error: `Agent 面板后端不可达 (${panelOrigin}): ${err.message}` }));
      } else {
        res.writeHead(502, { 'Content-Type': 'text/html; charset=utf-8' });
        res.end(
          `<!doctype html><html lang="zh"><head><meta charset="utf-8"><style>body{background:#16181d;color:#dce1ea;font:14px/1.6 monospace;padding:32px}code{background:#232732;padding:2px 6px;border-radius:4px}</style></head>` +
          `<body><h3 style="color:#f2cc60">⚠ Agent 面板后端暂未就绪 (${panelOrigin})</h3>` +
          `<p>CodingHub 通过本机 Unix Socket 托管 <code>agent-panel</code>（不设独立端口）。请确认 <code>~/.local/bin/agent-panel</code> 已编译安装，稍候 1–2 秒点击顶栏「↻ 刷新」。</p>` +
          `<p style="color:#8c95a6">错误详情：${String(err.message).replace(/</g, '&lt;')}</p></body></html>`
        );
      }
    });
    req.pipe(upReq);
  }

  function proxyUpgrade(req, clientSocket, head, auth = null) {
    if (auth?.role === 'watch') {
      clientSocket.write('HTTP/1.1 403 Forbidden\r\nConnection: close\r\n\r\n');
      clientSocket.destroy();
      return;
    }
    const og = checkSameOrigin(req);
    if (!og.ok) {
      clientSocket.write('HTTP/1.1 403 Forbidden\r\nConnection: close\r\n\r\n');
      clientSocket.destroy();
      return;
    }
    const targetPath = stripPrefix(req.url || '/');
    const upReq = http.request(requestOptions(req, targetPath, 'GET'));
    upReq.on('upgrade', (upRes, upSocket, upHead) => {
      let raw = `HTTP/1.1 ${upRes.statusCode || 101} ${upRes.statusMessage || 'Switching Protocols'}\r\n`;
      for (let i = 0; i < upRes.rawHeaders.length; i += 2) {
        raw += `${upRes.rawHeaders[i]}: ${upRes.rawHeaders[i + 1]}\r\n`;
      }
      raw += '\r\n';
      clientSocket.write(raw);
      if (upHead && upHead.length) clientSocket.write(upHead);
      if (head && head.length) upSocket.write(head);
      upSocket.pipe(clientSocket);
      clientSocket.pipe(upSocket);
      upSocket.on('error', () => clientSocket.destroy());
      clientSocket.on('error', () => upSocket.destroy());
    });
    upReq.on('response', (upRes) => {
      clientSocket.write(`HTTP/1.1 ${upRes.statusCode || 502} ${upRes.statusMessage || 'Bad Gateway'}\r\nConnection: close\r\n\r\n`);
      clientSocket.destroy();
    });
    upReq.on('error', () => clientSocket.destroy());
    upReq.end();
  }

  return {
    panelOrigin,
    socketPath: useTcp ? null : socketPath,
    useTcp,
    startManaged,
    stopManaged,
    proxyHttp,
    proxyUpgrade,
    fetchJson,
  };
}
