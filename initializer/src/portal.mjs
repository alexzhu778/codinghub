// Ovis 同源反向代理、WebSocket 透传与原生设备鉴权共享核验模块
// （供 server.mjs 单进程单端口复用；直接复用 Ovis 原生 Token / 设备配对码 + 1 年期 HttpOnly Cookie 与 devices.json）

import http from 'node:http';
import { createHash, timingSafeEqual } from 'node:crypto';
import { existsSync, readFileSync } from 'node:fs';
import { join } from 'node:path';
import { homedir } from 'node:os';

const FORWARDED_HEADERS = [
  'x-forwarded-for',
  'x-forwarded-host',
  'x-forwarded-proto',
  'x-forwarded-port',
  'x-forwarded-server',
  'x-forwarded-scheme',
  'x-original-forwarded-for',
  'x-real-ip',
  'forwarded',
  'via',
  'tailscale-user-login',
  'tailscale-funnel-request',
];

export function readOvisToken() {
  if (process.env.OVIS_TOKEN) return process.env.OVIS_TOKEN.trim();
  if (process.env.CODINGHUB_TOKEN) return process.env.CODINGHUB_TOKEN.trim();
  if (process.env.MULTI_CLI_TOKEN) return process.env.MULTI_CLI_TOKEN.trim();
  const envFile = process.env.OVIS_ENV_FILE || join(homedir(), '.config', 'ovis', 'env');
  if (!existsSync(envFile)) return '';
  try {
    for (const line of readFileSync(envFile, 'utf8').split('\n')) {
      const m = /^\s*OVIS_TOKEN\s*=\s*(.+?)\s*$/.exec(line);
      if (m) return m[1].replace(/^['"]|['"]$/g, '');
    }
  } catch { /* ignore */ }
  return '';
}

export function readOvisDevices() {
  const devFile = process.env.OVIS_DEVICES_FILE || join(homedir(), '.config', 'ovis', 'devices.json');
  if (!existsSync(devFile)) return { gated: false, devices: [] };
  try {
    const j = JSON.parse(readFileSync(devFile, 'utf8'));
    const devices = Array.isArray(j?.devices) ? j.devices : [];
    const gated = Boolean(j?.gate_closed_at || devices.length > 0);
    return { gated, devices };
  } catch {
    return { gated: false, devices: [] };
  }
}

export function parseCookies(cookieHeader) {
  const map = new Map();
  if (!cookieHeader || typeof cookieHeader !== 'string') return map;
  for (const part of cookieHeader.split(';')) {
    const eq = part.indexOf('=');
    if (eq <= 0) continue;
    const k = part.slice(0, eq).trim();
    if (!k) continue;
    const rawVal = part.slice(eq + 1).trim();
    try {
      map.set(k, decodeURIComponent(rawVal));
    } catch {
      map.set(k, rawVal);
    }
  }
  return map;
}

function safeEqualStr(a, b) {
  if (typeof a !== 'string' || typeof b !== 'string' || !a || !b) return false;
  const ba = Buffer.from(a, 'utf8');
  const bb = Buffer.from(b, 'utf8');
  return ba.length === bb.length && timingSafeEqual(ba, bb);
}

function sha256Hex(s) {
  return createHash('sha256').update(String(s), 'utf8').digest('hex');
}

function normalizeRemoteIp(addr) {
  const raw = String(addr || '').trim();
  if (!raw) return '127.0.0.1';
  return raw.startsWith('::ffff:') ? raw.slice(7) : raw;
}

/** 校验同源 Origin / Sec-Fetch-Site（防跨站 CSRF 与跨站 WebSocket 劫持）。 */
export function checkSameOrigin(req) {
  const headers = req.headers || {};
  const sfs = headers['sec-fetch-site'];
  if (sfs && sfs !== 'same-origin' && sfs !== 'none') {
    return { ok: false, reason: `拒绝跨站请求 (Sec-Fetch-Site: ${sfs})` };
  }
  const origin = headers.origin;
  if (origin) {
    let originHost = '';
    try {
      originHost = new URL(origin).host;
    } catch {
      return { ok: false, reason: `非法 Origin 头: ${origin}` };
    }
    const reqHost = String(headers.host || '').trim();
    if (reqHost && originHost.toLowerCase() !== reqHost.toLowerCase()) {
      return { ok: false, reason: `拒绝跨源请求 (Origin ${originHost} !== Host ${reqHost})` };
    }
  }
  // 无来源 Cookie 写请求防 CSRF：仅对写请求（非 GET/HEAD/OPTIONS；method 缺失的直调按写请求处理）
  // 且携带非空 Cookie、无 Authorization 时生效；同时满足 !origin 与 sfs !== 'same-origin' 才拒绝。
  // 浏览器自带 Sec-Fetch-Site: same-origin 的合法请求、Bearer 机器客户端、无 Cookie 的
  // /_internal/* 本机调用均不误杀；缺 Origin 与 Sec-Fetch-Site、或 sfs === 'none' 的无来源
  // Cookie 写请求一律拒绝。
  const method = String(req.method || '').toUpperCase();
  const isSafeMethod = method === 'GET' || method === 'HEAD' || method === 'OPTIONS';
  if (!isSafeMethod) {
    const hasCookie = typeof headers.cookie === 'string' && headers.cookie.trim() !== '';
    const hasAuthorization = typeof headers.authorization === 'string' && headers.authorization.trim() !== '';
    if (hasCookie && !hasAuthorization && !origin && sfs !== 'same-origin') {
      return { ok: false, reason: '拒绝无来源的 Cookie 写请求（缺少 Origin 与 Sec-Fetch-Site: same-origin）' };
    }
  }
  return { ok: true };
}

const PORTAL_COOKIE_TO_OVIS = {
  mc_device: 'ovis_device',
  mc_ovis_token: 'ovis_token',
  mc_ovis_device: 'ovis_device',
  mc_herdr_web_token: 'herdr_web_token',
  mc_herdr_web_device: 'herdr_web_device',
  ch_device: 'ovis_device',
  ch_ovis_token: 'ovis_token',
  ch_ovis_device: 'ovis_device',
  ch_herdr_web_token: 'herdr_web_token',
  ch_herdr_web_device: 'herdr_web_device',
};

/** 086 S1：上游请求中必须剥离的全部设备 / 令牌类认证 Cookie（保留 ch_pw_ok 与 UI 偏好等无关 Cookie）。 */
const DEVICE_TOKEN_COOKIE_NAMES = [
  'ch_device',
  'mc_device',
  'ovis_device',
  'ch_ovis_device',
  'mc_ovis_device',
  'herdr_web_device',
  'ch_herdr_web_device',
  'mc_herdr_web_device',
  'ovis_token',
  'ch_ovis_token',
  'mc_ovis_token',
  'herdr_web_token',
  'ch_herdr_web_token',
  'mc_herdr_web_token',
  'chw_device',
  'chw_ovis_device',
];

/**
 * 将浏览器发往 :7320 (HTTP) 的隔离 Cookie (ch_ovis_device / ch_device / 旧版 mc_ovis_device) 还原为上游 Ovis 识别的 Cookie 名。
 * 原因：同一 IP 上 https://IP:7318 会种下带 Secure 标记的同名 ovis_device Cookie；
 * Chrome 的 Strict Secure Cookies 策略禁止 http://IP:7320 读取或覆写同名 Secure Cookie，导致配对成功后 Set-Cookie 被浏览器静默丢弃。
 */
export function translateClientCookieForUpstream(cookieHeader) {
  if (!cookieHeader || typeof cookieHeader !== 'string') return cookieHeader;
  const map = parseCookies(cookieHeader);
  let changed = false;
  for (const [portalName, ovisName] of Object.entries(PORTAL_COOKIE_TO_OVIS)) {
    if (map.has(portalName)) {
      map.set(ovisName, map.get(portalName));
      changed = true;
    }
  }
  if (!changed) return cookieHeader;
  return Array.from(map.entries())
    .map(([k, v]) => `${k}=${encodeURIComponent(v)}`)
    .join('; ');
}

/**
 * 将上游 Ovis 返回的 Set-Cookie 重命名为门户独立 Cookie (ch_ovis_*) 并移除 Secure 标记，
 * 避免与同 IP 下 https://IP:7318 的 Secure Cookie 发生命名冲突而被 Chrome 拒存。
 */
export function rewriteUpstreamSetCookie(setCookieHeader) {
  if (!setCookieHeader) return setCookieHeader;
  const list = Array.isArray(setCookieHeader) ? setCookieHeader : [String(setCookieHeader)];
  const out = [];
  for (const raw of list) {
    const rewritten = String(raw)
      .replace(/^\s*(ovis_token|ovis_device|herdr_web_token|herdr_web_device)=/, 'ch_$1=')
      .replace(/;\s*Secure\b/gi, '')
      .replace(/;\s*SameSite=Strict\b/gi, '; SameSite=Lax');
    out.push(rewritten);
  }
  return out;
}

function buildUpstreamHeaders(req, targetUrl, { forceInjectToken = false, resolveCodingHubAuth = null, strictWebBrowser = false } = {}) {
  const reqHeaders = req.headers || {};
  const h = { ...reqHeaders, host: targetUrl.host };
  let isStrictWebBrowser = false;
  try {
    isStrictWebBrowser = typeof strictWebBrowser === 'function' ? Boolean(strictWebBrowser(req)) : Boolean(strictWebBrowser);
  } catch { isStrictWebBrowser = false; }
  if (!isStrictWebBrowser && h.cookie) h.cookie = translateClientCookieForUpstream(h.cookie);
  if (h.origin) h.origin = targetUrl.origin;
  if (h.referer) {
    try {
      const r = new URL(h.referer);
      h.referer = targetUrl.origin + r.pathname + r.search;
    } catch { /* keep */ }
  }
  for (const k of FORWARDED_HEADERS) delete h[k];
  const clientIp = normalizeRemoteIp(req.socket?.remoteAddress);
  h['x-forwarded-for'] = clientIp;
  if (reqHeaders.host) h['x-forwarded-host'] = reqHeaders.host;

  if (isStrictWebBrowser) {
    if (h.cookie) {
      const cookieMap = parseCookies(h.cookie);
      let stripped = false;
      for (const name of [...DEVICE_TOKEN_COOKIE_NAMES, 'chw_pw_ok', 'ch_pw_ok']) {
        if (cookieMap.delete(name)) stripped = true;
      }
      if (stripped) {
        h.cookie = Array.from(cookieMap.entries())
          .map(([k, v]) => `${k}=${encodeURIComponent(v)}`)
          .join('; ');
        if (!h.cookie) delete h.cookie;
      }
    }
    delete h.authorization;
    let codingHubMatch = null;
    try { codingHubMatch = typeof resolveCodingHubAuth === 'function' ? resolveCodingHubAuth(req) : null; } catch { codingHubMatch = null; }
    const ovisToken = readOvisToken();
    if (codingHubMatch?.role === 'drive' && ovisToken) {
      h.authorization = `Bearer ${ovisToken}`;
    }
    return h;
  }

  // 086 S1（D4 / C144）：CodingHub 白名单 drive 设备 + 本机存在 Ovis 主令牌时，由代理代为鉴权——
  // 剥除全部设备/令牌类 Cookie 与客户端 Authorization，只向环回上游注入主令牌。
  // 其余一切情况（未命中 / watch / 无主令牌 / forceInjectToken 内部调用）保持改动前的翻译与透传行为。
  if (!forceInjectToken && typeof resolveCodingHubAuth === 'function') {
    let codingHubMatch = null;
    try { codingHubMatch = resolveCodingHubAuth(req); } catch { codingHubMatch = null; }
    const ovisToken = readOvisToken();
    if (codingHubMatch?.role === 'drive' && ovisToken) {
      if (h.cookie) {
        const cookieMap = parseCookies(h.cookie);
        let stripped = false;
        for (const name of DEVICE_TOKEN_COOKIE_NAMES) {
          if (cookieMap.delete(name)) stripped = true;
        }
        if (stripped) {
          h.cookie = Array.from(cookieMap.entries())
            .map(([k, v]) => `${k}=${encodeURIComponent(v)}`)
            .join('; ');
          if (!h.cookie) delete h.cookie;
        }
      }
      delete h.authorization;
      h.authorization = `Bearer ${ovisToken}`;
      return h;
    }
  }

  // 默认不再无脑注入 OVIS_TOKEN，交由客户端自身的 Cookie (ch_ovis_token / ch_ovis_device) 或 Authorization 完成鉴权
  const autoInject = process.env.CODINGHUB_AUTO_INJECT_OVIS_TOKEN ?? process.env.MULTI_CLI_AUTO_INJECT_OVIS_TOKEN;
  if (forceInjectToken || autoInject === '1') {
    const token = readOvisToken();
    if (token) h.authorization = `Bearer ${token}`;
  }
  return h;
}

function rewriteResponseHeaders(headers, { stripUpstreamAuthCookies = false } = {}) {
  const out = { ...headers };
  delete out['x-frame-options'];
  if (out['set-cookie']) {
    if (stripUpstreamAuthCookies) {
      const list = Array.isArray(out['set-cookie']) ? out['set-cookie'] : [String(out['set-cookie'])];
      const kept = list.filter((raw) => {
        const name = String(raw).trim().split('=')[0].trim();
        return !['ovis_token', 'ovis_device', 'herdr_web_token', 'herdr_web_device'].includes(name);
      });
      if (kept.length) out['set-cookie'] = kept;
      else delete out['set-cookie'];
    } else {
      out['set-cookie'] = rewriteUpstreamSetCookie(out['set-cookie']);
    }
  }
  if (typeof out['content-security-policy'] === 'string') {
    out['content-security-policy'] = out['content-security-policy'].replace(
      /frame-ancestors\s+'none'/gi,
      "frame-ancestors 'self'"
    );
  }
  return out;
}

// gate（可选）：src/ws-gate.mjs::createWsGate() 实例（079 S5 · D6）。传入时 attachUpgrade 接入帧解析/拦截/登记、
// proxyHttp 接入 HTTP 423 门禁、升级请求剥离 sec-websocket-extensions；未传时与旧行为逐字节一致。
// options.resolveCodingHubAuth（086 S1 可选）：(req) => { role } | null，仅 proxyHttp / attachUpgrade / fetchUpstreamJson 用于
// 判断是否由代理代为注入 Ovis 主令牌；不传时三条路径全部保持旧行为（test-stage079-wsgate 直接调用即为该形态）。
// 也可在构造后调用 setCodingHubAuthResolver(fn) 注入（server.mjs 为保持 079 S5 的 createOvisProxy(undefined, mailGate)
// 静态接线锚点不变而采用该形式）。
export function createOvisProxy(ovisUrlStr = process.env.OVIS_URL || 'http://127.0.0.1:7317', gate = null, { resolveCodingHubAuth = null, strictWebBrowserCheck: strictWebBrowserCheckOption = null } = {}) {
  const targetUrl = new URL(ovisUrlStr);
  let codingHubAuthResolver = typeof resolveCodingHubAuth === 'function' ? resolveCodingHubAuth : null;
  const setCodingHubAuthResolver = (fn) => {
    codingHubAuthResolver = typeof fn === 'function' ? fn : null;
  };
  let strictWebBrowserChecker = typeof strictWebBrowserCheckOption === 'function' ? strictWebBrowserCheckOption : null;
  const setStrictWebBrowserCheck = (fn) => {
    strictWebBrowserChecker = typeof fn === 'function' ? fn : null;
  };
  const isStrictWebBrowser = (req) => {
    try { return typeof strictWebBrowserChecker === 'function' ? Boolean(strictWebBrowserChecker(req)) : false; } catch { return false; }
  };

  function queryUpstreamHealth(req) {
    return new Promise((resolve) => {
      const upReq = http.request(
        {
          hostname: targetUrl.hostname,
          port: Number(targetUrl.port || 80),
          method: 'GET',
          path: '/api/health',
          headers: buildUpstreamHeaders(req, targetUrl, { strictWebBrowser: strictWebBrowserChecker }),
          timeout: 1500,
        },
        (upRes) => {
          let body = '';
          upRes.setEncoding('utf8');
          upRes.on('data', (c) => { if (body.length < 16384) body += c; });
          upRes.on('end', () => {
            try { resolve(JSON.parse(body)); } catch { resolve(null); }
          });
        }
      );
      upReq.on('timeout', () => { upReq.destroy(); resolve(null); });
      upReq.on('error', () => resolve(null));
      upReq.end();
    });
  }

  /**
   * 核验请求是否已通过 Ovis 原生鉴权（或本地令牌/设备配对库）：
   * 1) CODINGHUB_AUTH=0 / MULTI_CLI_AUTH=0 时显式免鉴权（仅供隔离单测）；
   * 2) 校验 Cookie (ovis_token / herdr_web_token) 或 Authorization: Bearer 与 OVIS_TOKEN 比对；
   * 3) 校验 Cookie (ovis_device / herdr_web_device) 或 Authorization: Device 的 SHA-256 与 ~/.config/ovis/devices.json 比对；
   * 4) 若携带凭据但本地未命中（如刚配对尚未落盘的 unconfirmedFirstPairs），向 Ovis /api/health 实时复核。
   */
  async function verifyRequestAuth(req) {
    const authEnv = process.env.CODINGHUB_AUTH ?? process.env.MULTI_CLI_AUTH;
    if (authEnv === '0') {
      return { required: false, authenticated: true, via: 'disabled', role: 'drive' };
    }
    const token = readOvisToken();
    const devState = readOvisDevices();
    const required = Boolean(token || devState.gated || authEnv === '1');
    if (!required) {
      return { required: false, authenticated: true, via: 'open', role: 'drive' };
    }

    const cookies = parseCookies(req.headers?.cookie);
    const cookieToken =
      cookies.get('ch_ovis_token') ??
      cookies.get('mc_ovis_token') ??
      cookies.get('ovis_token') ??
      cookies.get('ch_herdr_web_token') ??
      cookies.get('mc_herdr_web_token') ??
      cookies.get('herdr_web_token');
    const cookieDevice =
      cookies.get('ch_ovis_device') ??
      cookies.get('mc_ovis_device') ??
      cookies.get('ovis_device') ??
      cookies.get('ch_herdr_web_device') ??
      cookies.get('mc_herdr_web_device') ??
      cookies.get('herdr_web_device');
    const authHdr = String(req.headers?.authorization || '').trim();
    const bearerToken = /^bearer\s+(.+)$/i.exec(authHdr)?.[1]?.trim() ?? null;
    const deviceHdr = /^device\s+(.+)$/i.exec(authHdr)?.[1]?.trim() ?? null;

    if (token) {
      if ((cookieToken && safeEqualStr(cookieToken, token)) || (bearerToken && safeEqualStr(bearerToken, token))) {
        return { required: true, authenticated: true, via: 'token', role: 'drive' };
      }
    }

    const deviceCandidates = [cookieDevice, deviceHdr, bearerToken].filter(Boolean);
    for (const cand of deviceCandidates) {
      const candHash = sha256Hex(cand);
      for (const d of devState.devices) {
        if (d?.token_hash && safeEqualStr(candHash, String(d.token_hash))) {
          return {
            required: true,
            authenticated: true,
            via: 'device',
            role: d.role || 'drive',
            deviceId: d.id,
            label: d.label,
          };
        }
      }
    }

    if (req.headers?.cookie || req.headers?.authorization) {
      const up = await queryUpstreamHealth(req);
      // 上游未启鉴权（via === 'open' 或 required === false）时绝不放行，避免任意 Cookie 免密绕过；
      // 仅上游明确已鉴权才透传，且仅上游明确返回 'drive' 才授 'drive'，其余一律 'watch'。
      if (up?.auth?.authenticated === true && up?.auth?.required !== false && up?.auth?.via !== 'open') {
        return { required: true, authenticated: true, via: 'ovis_upstream', role: up.auth.role === 'drive' ? 'drive' : 'watch' };
      }
    }

    return {
      required: true,
      authenticated: false,
      reason: token ? 'token_required' : 'pairing_required',
    };
  }

  /** 已鉴权用户请求生成 Ovis 10 分钟一次性新设备配对码（调用 Ovis /api/devices/pair/start）。 */
  function startDevicePairing(req) {
    return new Promise((resolve) => {
      const headers = buildUpstreamHeaders(req, targetUrl, { forceInjectToken: true, resolveCodingHubAuth: codingHubAuthResolver, strictWebBrowser: strictWebBrowserChecker });
      headers['content-type'] = 'application/json';
      headers['x-herdr-machine'] = '1';
      delete headers['content-length'];
      const upReq = http.request(
        {
          hostname: targetUrl.hostname,
          port: Number(targetUrl.port || 80),
          method: 'POST',
          path: '/api/devices/pair/start',
          headers,
          timeout: 5000,
        },
        (upRes) => {
          let body = '';
          upRes.setEncoding('utf8');
          upRes.on('data', (c) => { if (body.length < 32768) body += c; });
          upRes.on('end', () => {
            let parsed = null;
            try { parsed = JSON.parse(body); } catch { /* ignore */ }
            if (upRes.statusCode === 200 && parsed?.code) {
              resolve({ ok: true, status: 200, data: parsed });
            } else {
              resolve({
                ok: false,
                status: upRes.statusCode || 502,
                error: parsed?.error?.message || body || `Ovis 返回 HTTP ${upRes.statusCode}`,
              });
            }
          });
        }
      );
      upReq.on('timeout', () => { upReq.destroy(); resolve({ ok: false, status: 504, error: 'Ovis 配对服务响应超时' }); });
      upReq.on('error', (err) => resolve({ ok: false, status: 502, error: `Ovis 不可达: ${err.message}` }));
      upReq.end('{}');
    });
  }

  function proxyHttp(req, res, targetPath) {
    if (!['GET', 'HEAD', 'OPTIONS'].includes(req.method || 'GET')) {
      const og = checkSameOrigin(req);
      if (!og.ok) {
        res.writeHead(403, { 'Content-Type': 'application/json; charset=utf-8' });
        res.end(JSON.stringify({ error: og.reason }));
        return;
      }
    }
    // 079 S5（D6）：gate 在场时先经 ws-gate HTTP 门禁——POST 窗格输入路径的 JSON 体 pane_id 处于
    // locked → 423 {ok:false, code:"mail_delivering"}；未拦截则按原字节回注续传（仅读取位置前移，
    // 字节序不变）。门禁自身异常时按旧行为透传（fail-open）。无 gate 与现状逐字节一致。
    if (!gate) {
      sendProxied(null);
      return;
    }
    gate.httpGuard(req).then(
      (guard) => {
        if (guard && guard.engaged && (guard.status === 413 || guard.code === 'payload_too_large')) {
          if (guard.rest) guard.rest.resume(); // 排空剩余请求体残流
          res.writeHead(413, { 'Content-Type': 'application/json; charset=utf-8' });
          res.end(JSON.stringify({ ok: false, code: 'payload_too_large', error: guard.error || '请求体超过 1 MiB 限制' }));
          return;
        }
        if (guard && guard.engaged && guard.locked) {
          if (guard.rest) guard.rest.resume(); // 丢弃剩余请求体
          res.writeHead(423, { 'Content-Type': 'application/json; charset=utf-8' });
          res.end(JSON.stringify({ ok: false, code: guard.code || 'mail_delivering' }));
          return;
        }
        sendProxied(guard);
      },
      () => sendProxied(null),
    );

    function sendProxied(guard) {
      const upReq = http.request(
        {
          hostname: targetUrl.hostname,
          port: Number(targetUrl.port || 80),
          method: req.method,
          path: targetPath,
          headers: buildUpstreamHeaders(req, targetUrl, { resolveCodingHubAuth: codingHubAuthResolver, strictWebBrowser: strictWebBrowserChecker }),
        },
        (upRes) => {
          res.writeHead(upRes.statusCode || 502, rewriteResponseHeaders(upRes.headers, { stripUpstreamAuthCookies: isStrictWebBrowser(req) }));
          upRes.pipe(res);
        }
      );
      upReq.on('error', (err) => {
        if (!res.headersSent) res.writeHead(502, { 'Content-Type': 'text/plain; charset=utf-8' });
        res.end(`Ovis 上游不可达 (${targetUrl.origin}): ${err.message}`);
      });
      if (guard && guard.engaged) {
        // 门禁已消费请求体前缀：先按原字节回注前缀，再管道剩余流（顺序不变、字节不变）
        if (guard.prefix && guard.prefix.length) upReq.write(guard.prefix);
        if (guard.rest) guard.rest.pipe(upReq);
        else upReq.end();
      } else {
        req.pipe(upReq);
      }
    }
  }

  function attachUpgrade(req, clientSocket, head) {
    const og = checkSameOrigin(req);
    if (!og.ok) {
      clientSocket.write('HTTP/1.1 403 Forbidden\r\nConnection: close\r\n\r\n');
      clientSocket.destroy();
      return;
    }
    const url = new URL(req.url || '/', 'http://x');
    const upgradeHeaders = buildUpstreamHeaders(req, targetUrl, { resolveCodingHubAuth: codingHubAuthResolver, strictWebBrowser: strictWebBrowserChecker });
    // 079 S5（D6）：gate 在场时剥离 sec-websocket-extensions（禁压缩，保证代理层可见明文帧）；
    // 无 gate 时保持现状原样转发。
    if (gate) delete upgradeHeaders['sec-websocket-extensions'];
    const upReq = http.request({
      hostname: targetUrl.hostname,
      port: Number(targetUrl.port || 80),
      method: 'GET',
      path: url.pathname + url.search,
      headers: upgradeHeaders,
    });

    upReq.on('upgrade', (upRes, upSocket, upHead) => {
      let raw = `HTTP/1.1 ${upRes.statusCode || 101} ${upRes.statusMessage || 'Switching Protocols'}\r\n`;
      for (let i = 0; i < upRes.rawHeaders.length; i += 2) {
        raw += `${upRes.rawHeaders[i]}: ${upRes.rawHeaders[i + 1]}\r\n`;
      }
      raw += '\r\n';
      clientSocket.write(raw);
      if (gate) {
        // 079 S5（D6）：接入双向 RFC6455 帧解析 / locked 拦截 / 在看登记；解析错由 gate 内部
        // fail-open 退回原始透传。握手后首包（head/upHead）一并移交 gate 处理。
        gate.wrapUpgrade(clientSocket, upSocket, head, upHead);
        return;
      }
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

  /** 若运行中 Ovis 可达，同步撤销其内存与磁盘中的指定设备（清理历史同步过去的副本）。 */
  function revokeDeviceInOvis(deviceId) {
    if (!deviceId) return Promise.resolve(false);
    const token = readOvisToken();
    return new Promise((resolve) => {
      const headers = {
        host: targetUrl.host,
        origin: targetUrl.origin,
        'x-herdr-machine': '1',
        ...(token ? { authorization: `Bearer ${token}` } : {}),
      };
      const req = http.request(
        {
          hostname: targetUrl.hostname,
          port: Number(targetUrl.port || 80),
          method: 'DELETE',
          path: `/api/devices/${encodeURIComponent(deviceId)}`,
          headers,
          timeout: 3000,
        },
        (res) => {
          res.resume();
          resolve(res.statusCode >= 200 && res.statusCode < 300);
        }
      );
      req.on('timeout', () => { req.destroy(); resolve(false); });
      req.on('error', () => resolve(false));
      req.end();
    });
  }

  /** 内部代理转发只读 JSON GET 给上游 Ovis（供混合 agy + 非 agy 的 /api/pane/summary 合并响应使用）。 */
  function fetchUpstreamJson(req, targetPath, timeoutMs = 2000) {
    return new Promise((resolve) => {
      const upReq = http.request(
        {
          hostname: targetUrl.hostname,
          port: Number(targetUrl.port || 80),
          method: 'GET',
          path: targetPath,
          headers: buildUpstreamHeaders(req, targetUrl, { resolveCodingHubAuth: codingHubAuthResolver, strictWebBrowser: strictWebBrowserChecker }),
          timeout: timeoutMs,
        },
        (upRes) => {
          let body = '';
          upRes.setEncoding('utf8');
          upRes.on('data', (c) => { if (body.length < 256 * 1024) body += c; });
          upRes.on('end', () => {
            let parsed = null;
            try { parsed = JSON.parse(body); } catch { /* ignore */ }
            resolve({ status: upRes.statusCode || 0, json: parsed });
          });
        }
      );
      upReq.on('timeout', () => { upReq.destroy(); resolve(null); });
      upReq.on('error', () => resolve(null));
      upReq.end();
    });
  }

  return {
    ovisOrigin: targetUrl.origin,
    get authConfigured() {
      return Boolean(readOvisToken() || readOvisDevices().gated);
    },
    checkSameOrigin,
    verifyRequestAuth,
    startDevicePairing,
    revokeDeviceInOvis,
    fetchUpstreamJson,
    setCodingHubAuthResolver,
    setStrictWebBrowserCheck,
    proxyHttp,
    attachUpgrade,
  };
}
