#!/usr/bin/env node
/**
 * 阶段 135 S3a：launch-defaults 全局启动默认配置独立测试。
 * 隔离红线：全部文件落 os.tmpdir() 临时根，路径经 CODINGHUB_PROJECTS_FILE 覆盖，
 * 家目录 / 鉴权存储 / 注册表 / 登记簿全部隔离，零触碰真实用户配置目录。
 * 覆盖：路径跟随（含回落）、空/缺失默认、读写持久化与原子覆写、非法 payload 校验，
 * 以及真实 server.mjs HTTP 服务的 GET/PUT、watch 403、400 校验、405 方法不允许。
 */
import './test-mode.mjs';
import assert from 'node:assert/strict';
import { spawn } from 'node:child_process';
import { createHash } from 'node:crypto';
import fs from 'node:fs';
import http from 'node:http';
import net from 'node:net';
import os from 'node:os';
import path from 'node:path';
import { fileURLToPath } from 'node:url';
import {
  readLaunchDefaults,
  resolveLaunchDefaultsPath,
  validateLaunchDefaultsPayload,
  writeLaunchDefaults,
} from './src/launch-defaults.mjs';

const HERE = path.dirname(fileURLToPath(import.meta.url));
const REPO_ROOT = path.resolve(HERE, '..');
const SERVER_MJS = path.join(HERE, 'src', 'server.mjs');

const RUN = fs.mkdtempSync(path.join(os.tmpdir(), 'launch-defaults-run-'));
const ISO_HOME = path.join(RUN, 'home');
const ISO_XDG = path.join(RUN, 'xdg');
const ISO_TMP = path.join(RUN, 'tmp');
const ISO_RUNTIME = path.join(RUN, 'runtime');
const CFG_DIR = path.join(RUN, 'cfg');
const STORE_DIR = path.join(RUN, 'store');
const PROJECTS_FILE = path.join(CFG_DIR, 'projects.json');
const WORKSPACES_FILE = path.join(CFG_DIR, 'workspaces.json');
const AUTH_FILE = path.join(STORE_DIR, 'auth.json');
const DEVICES_FILE = path.join(STORE_DIR, 'devices.json');
const OVIS_FILE = path.join(RUN, 'ovis', 'devices.json');
const OVIS_ENV_EMPTY = path.join(RUN, 'ovis-env-empty');
const HC_LOG_FILE = path.join(RUN, 'fake-calls.log');
const FAKE_HC_BIN = path.join(RUN, 'fake-term.cjs');
const LAUNCH_FILE = path.join(CFG_DIR, 'launch-defaults.json');

for (const dir of [ISO_HOME, ISO_XDG, ISO_TMP, ISO_RUNTIME, CFG_DIR, STORE_DIR, path.dirname(OVIS_FILE)]) {
  fs.mkdirSync(dir, { recursive: true });
}
fs.writeFileSync(PROJECTS_FILE, `${JSON.stringify({ version: 2, projects: [] }, null, 2)}\n`, { mode: 0o600 });
fs.writeFileSync(OVIS_ENV_EMPTY, '# isolated: no upstream token\n');
fs.writeFileSync(OVIS_FILE, `${JSON.stringify({ gate_closed_at: null, devices: [] }, null, 2)}\n`, { mode: 0o600 });
fs.writeFileSync(HC_LOG_FILE, '');
fs.writeFileSync(
  FAKE_HC_BIN,
  `#!${process.execPath}\n`
  + `const fs = require('node:fs');\n`
  + `const args = process.argv.slice(2);\n`
  + `try { fs.appendFileSync(${JSON.stringify(HC_LOG_FILE)}, args.join(' ') + '\\n'); } catch { /* ignore */ }\n`
  + `if (args[0] === 'ls' || args[0] === 'list') { console.log(JSON.stringify({ terminals: [] })); process.exit(0); }\n`
  + `if (args[0] === 'get') { console.log(JSON.stringify({ name: args[1] || '', address: args[1] || '', labels: {}, state: 'live' })); process.exit(0); }\n`
  + `console.log('{}');\n`,
  { mode: 0o755 },
);

const sha256 = (s) => createHash('sha256').update(String(s), 'utf8').digest('hex');
const DRIVE_TOKEN = 'launch135-drive-token-9f2c41ab7e';
const WATCH_TOKEN = 'launch135-watch-token-51bd08e3aa';
fs.writeFileSync(DEVICES_FILE, `${JSON.stringify({
  version: 1,
  devices: [
    { id: 'dev-drive-135', label: 'Test Drive', role: 'drive', source: 'codinghub', token_hash: sha256(DRIVE_TOKEN), created_at: '2026-12-12T00:00:00Z' },
    { id: 'dev-watch-135', label: 'Test Watch', role: 'watch', source: 'codinghub', token_hash: sha256(WATCH_TOKEN), created_at: '2026-12-12T00:00:00Z' },
  ],
  revoked: [],
}, null, 2)}\n`, { mode: 0o600 });

let passed = 0;
let failed = 0;
const failures = [];

async function check(name, fn) {
  try {
    await fn();
    passed += 1;
    console.log(`PASS ${name}`);
  } catch (error) {
    failed += 1;
    failures.push({ name, error });
    console.error(`FAIL ${name}: ${error?.message ?? error}`);
  }
}

function sleep(ms) {
  return new Promise((resolvePromise) => setTimeout(resolvePromise, ms));
}

function getFreePort() {
  return new Promise((resolvePromise, reject) => {
    const srv = net.createServer();
    srv.unref();
    srv.on('error', reject);
    srv.listen(0, '127.0.0.1', () => {
      const addr = srv.address();
      const port = typeof addr === 'object' && addr ? addr.port : 0;
      srv.close(() => resolvePromise(port));
    });
  });
}

function httpReq({ port, method = 'GET', reqPath = '/', headers = {}, body = null }) {
  return new Promise((resolvePromise, reject) => {
    const bodyBuf = body === null ? null : Buffer.from(String(body), 'utf8');
    const reqHeaders = {
      Connection: 'close',
      ...headers,
      ...(bodyBuf !== null ? { 'Content-Length': String(bodyBuf.length) } : {}),
    };
    const req = http.request(
      { hostname: '127.0.0.1', port, method, path: reqPath, headers: reqHeaders, timeout: 20_000 },
      (res) => {
        const chunks = [];
        res.on('data', (c) => chunks.push(c));
        res.on('end', () => {
          const text = Buffer.concat(chunks).toString('utf8');
          let json = null;
          try { json = JSON.parse(text); } catch { /* non-json */ }
          resolvePromise({ status: res.statusCode ?? 0, headers: res.headers, text, json });
        });
      },
    );
    req.on('timeout', () => req.destroy(new Error(`HTTP timeout ${method} ${reqPath}`)));
    req.on('error', reject);
    if (bodyBuf !== null) req.write(bodyBuf);
    req.end();
  });
}

async function stopProcess(proc) {
  if (!proc || proc.exitCode !== null) return;
  try { proc.kill('SIGTERM'); } catch { /* ignore */ }
  await Promise.race([
    new Promise((resolvePromise) => proc.once('exit', resolvePromise)),
    sleep(3_000),
  ]);
  if (proc.exitCode === null) {
    try { proc.kill('SIGKILL'); } catch { /* ignore */ }
    await sleep(300);
  }
}

// ---------- 单元：路径解析 ----------
await check('路径跟随 CODINGHUB_PROJECTS_FILE 所在目录（含 MULTI_CLI 兼容与 HOME 回落）', () => {
  assert.equal(resolveLaunchDefaultsPath({ CODINGHUB_PROJECTS_FILE: PROJECTS_FILE }), LAUNCH_FILE);
  assert.equal(resolveLaunchDefaultsPath({ MULTI_CLI_PROJECTS_FILE: PROJECTS_FILE }), LAUNCH_FILE);
  const otherDir = path.join(RUN, 'other-cfg');
  const otherProjects = path.join(otherDir, 'my-projects.json');
  assert.equal(
    resolveLaunchDefaultsPath({ MULTI_CLI_PROJECTS_FILE: otherProjects }),
    path.join(otherDir, 'launch-defaults.json'),
  );
  // CODINGHUB_PROJECTS_FILE 优先于 MULTI_CLI_PROJECTS_FILE
  assert.equal(
    resolveLaunchDefaultsPath({ CODINGHUB_PROJECTS_FILE: PROJECTS_FILE, MULTI_CLI_PROJECTS_FILE: otherProjects }),
    LAUNCH_FILE,
  );
  // 无 projects 文件时回落 HOME/.config/codinghub/
  assert.equal(
    resolveLaunchDefaultsPath({ HOME: ISO_HOME }),
    path.join(ISO_HOME, '.config', 'codinghub', 'launch-defaults.json'),
  );
  assert.equal(
    resolveLaunchDefaultsPath({ HOME: ISO_HOME, CODINGHUB_PROJECTS_FILE: '   ', MULTI_CLI_PROJECTS_FILE: '' }),
    path.join(ISO_HOME, '.config', 'codinghub', 'launch-defaults.json'),
  );
  // 嵌套目录原样推导
  const nested = path.join(RUN, 'a', 'b', 'projects.json');
  assert.equal(resolveLaunchDefaultsPath({ CODINGHUB_PROJECTS_FILE: nested }), path.join(RUN, 'a', 'b', 'launch-defaults.json'));
});

await check('缺失/空白/损坏文件返回默认且读不自动落盘', () => {
  assert.equal(fs.existsSync(LAUNCH_FILE), false);
  assert.deepEqual(readLaunchDefaults({ CODINGHUB_PROJECTS_FILE: PROJECTS_FILE }), { version: 1, agents: {} });
  assert.equal(fs.existsSync(LAUNCH_FILE), false, '读缺失文件绝不自动落盘');

  fs.writeFileSync(LAUNCH_FILE, '', { mode: 0o600 });
  assert.deepEqual(readLaunchDefaults({ CODINGHUB_PROJECTS_FILE: PROJECTS_FILE }), { version: 1, agents: {} });

  fs.writeFileSync(LAUNCH_FILE, '   \n\t  ', { mode: 0o600 });
  assert.deepEqual(readLaunchDefaults({ CODINGHUB_PROJECTS_FILE: PROJECTS_FILE }), { version: 1, agents: {} });

  fs.writeFileSync(LAUNCH_FILE, '{broken-json', { mode: 0o600 });
  assert.deepEqual(readLaunchDefaults({ CODINGHUB_PROJECTS_FILE: PROJECTS_FILE }), { version: 1, agents: {} });

  fs.rmSync(LAUNCH_FILE, { force: true });
});

// ---------- 单元：读写持久化、原子覆写、归一 ----------
await check('读写持久化、0600 权限、原子覆写无残留、多余换行归一', () => {
  const env = { CODINGHUB_PROJECTS_FILE: PROJECTS_FILE };
  const payload = {
    version: 1,
    agents: {
      claude: { fullAccess: true, extraArgs: '' },
      codex: { fullAccess: false, extraArgs: '--foo bar' },
    },
  };
  const saved = writeLaunchDefaults(payload, env);
  assert.deepEqual(saved, payload);
  assert.equal(fs.existsSync(LAUNCH_FILE), true);
  assert.equal(fs.statSync(LAUNCH_FILE).mode & 0o777, 0o600, '落盘文件权限须为 0600');
  assert.deepEqual(JSON.parse(fs.readFileSync(LAUNCH_FILE, 'utf8')), payload);
  assert.deepEqual(readLaunchDefaults(env), payload);

  // 原子覆写：整体替换而非合并
  const payload2 = {
    version: 1,
    agents: { agy: { fullAccess: true, extraArgs: '  --x\n--y  \n\n --z\tkeep  ' } },
  };
  const saved2 = writeLaunchDefaults(payload2, env);
  assert.deepEqual(saved2, { version: 1, agents: { agy: { fullAccess: true, extraArgs: '--x --y --z\tkeep' } } });
  assert.deepEqual(readLaunchDefaults(env), saved2);
  assert.equal(fs.statSync(LAUNCH_FILE).mode & 0o777, 0o600);
  const leftovers = fs.readdirSync(CFG_DIR).filter((n) => n.includes('.tmp-'));
  assert.deepEqual(leftovers, [], `原子写不得残留临时文件（实得 ${leftovers.join(',')}）`);

  // 自动创建不存在的父目录
  const deepProjects = path.join(RUN, 'deep', 'nested', 'projects.json');
  const deepEnv = { CODINGHUB_PROJECTS_FILE: deepProjects };
  const deepSaved = writeLaunchDefaults({ agents: { pi: { fullAccess: false, extraArgs: '' } } }, deepEnv);
  assert.deepEqual(deepSaved, { version: 1, agents: { pi: { fullAccess: false, extraArgs: '' } } });
  assert.equal(fs.existsSync(path.join(RUN, 'deep', 'nested', 'launch-defaults.json')), true);
  assert.deepEqual(readLaunchDefaults(deepEnv), deepSaved);
});

// ---------- 单元：非法 payload 校验 ----------
await check('非法 payload 校验拒绝且绝不改动已落盘文件', () => {
  const env = { CODINGHUB_PROJECTS_FILE: PROJECTS_FILE };
  const before = fs.readFileSync(LAUNCH_FILE, 'utf8');
  const validEntry = { fullAccess: true, extraArgs: '' };
  const invalidPayloads = [
    ['null', null],
    ['数组顶层', []],
    ['字符串顶层', 'nope'],
    ['数字顶层', 42],
    ['agents 为数组', { version: 1, agents: [] }],
    ['agents 为字符串', { agents: 'x' }],
    ['version 非 1', { version: 2, agents: {} }],
    ['version 为字符串', { version: '1', agents: {} }],
    ['未知顶层键', { version: 1, agents: {}, bogus: 1 }],
    ['fullAccess 非布尔（字符串）', { agents: { claude: { fullAccess: 'yes', extraArgs: '' } } }],
    ['fullAccess 非布尔（数字）', { agents: { claude: { fullAccess: 1, extraArgs: '' } } }],
    ['extraArgs 非字符串（数字）', { agents: { claude: { fullAccess: true, extraArgs: 42 } } }],
    ['extraArgs 非字符串（对象）', { agents: { claude: { fullAccess: true, extraArgs: {} } } }],
    ['缺 fullAccess', { agents: { claude: { extraArgs: '' } } }],
    ['缺 extraArgs', { agents: { claude: { fullAccess: true } } }],
    ['条目为 null', { agents: { claude: null } }],
    ['条目为字符串', { agents: { claude: 'x' } }],
    ['agent 名含斜杠', { agents: { 'bad/name': validEntry } }],
    ['agent 名含空格', { agents: { 'bad name': validEntry } }],
    ['agent 名为空', { agents: { '': validEntry } }],
    ['条目含未知键', { agents: { claude: { ...validEntry, bogus: 1 } } }],
    ['extraArgs 含控制字符', { agents: { claude: { fullAccess: true, extraArgs: 'a\0b' } } }],
  ];
  for (const [label, payload] of invalidPayloads) {
    const result = validateLaunchDefaultsPayload(payload);
    assert.equal(result.ok, false, `${label} 须校验拒绝`);
    assert.equal(typeof result.error, 'string', `${label} 须带错误信息`);
    assert.throws(
      () => writeLaunchDefaults(payload, env),
      (err) => err?.statusCode === 400 && err?.code === 'invalid_launch_defaults',
      `${label} 写入须抛 400`,
    );
    assert.equal(fs.readFileSync(LAUNCH_FILE, 'utf8'), before, `${label} 被拒后文件须逐字节不变`);
  }

  // 合法形态：缺省 version/agents 归一
  assert.deepEqual(
    validateLaunchDefaultsPayload({ agents: { claude: validEntry } }).value,
    { version: 1, agents: { claude: validEntry } },
  );
  assert.deepEqual(validateLaunchDefaultsPayload({}).value, { version: 1, agents: {} });
  assert.deepEqual(validateLaunchDefaultsPayload({ version: 1 }).value, { version: 1, agents: {} });
  assert.equal(fs.readFileSync(LAUNCH_FILE, 'utf8'), before, '纯校验绝不触碰落盘文件');
});

// ---------- 活体 HTTP 服务 ----------
const serverPort = await getFreePort();
const deadOvisPort = await getFreePort();
const origin = `http://127.0.0.1:${serverPort}`;
let serverProc = null;
let serverLog = '';

function buildChildEnv() {
  const env = { ...process.env };
  for (const key of [
    'OVIS_DEVICES_FILE',
    'OVIS_TOKEN',
    'CODINGHUB_TOKEN',
    'MULTI_CLI_TOKEN',
    'CODINGHUB_LEGACY_PORTAL',
    'CODINGHUB_NO_LISTEN',
    'MULTI_CLI_NO_LISTEN',
    'CODINGHUB_AUTH_FILE',
    'CODINGHUB_DEVICES_FILE',
    'MULTI_CLI_AUTH_FILE',
    'MULTI_CLI_DEVICES_FILE',
    'CODINGHUB_PORTAL_AUTH_SCOPE',
    'CODINGHUB_WEB_DIST_DIR',
    'CODINGHUB_AUTH',
    'MULTI_CLI_AUTH',
    'INITIALIZER_ALLOWED_ROOTS',
    'AGENT_PANEL_URL',
    'AGENT_PANEL_TOKEN',
  ]) {
    delete env[key];
  }
  return {
    ...env,
    CODINGHUB_TEST: '1',
    HOME: ISO_HOME,
    XDG_CONFIG_HOME: ISO_XDG,
    TMPDIR: ISO_TMP,
    XDG_RUNTIME_DIR: ISO_RUNTIME,
    CODINGHUB_PROJECTS_FILE: PROJECTS_FILE,
    MULTI_CLI_PROJECTS_FILE: PROJECTS_FILE,
    CODINGHUB_WORKSPACES_FILE: WORKSPACES_FILE,
    CODINGHUB_ROTATE_SETTINGS_FILE: path.join(RUN, 'rotate-settings.json'),
    CODINGHUB_AUTH_FILE: AUTH_FILE,
    CODINGHUB_DEVICES_FILE: DEVICES_FILE,
    CODINGHUB_BACKUP_DIR: path.join(RUN, 'backups'),
    CODINGHUB_WEB_ONLY: '1',
    CODINGHUB_MAIL_COURIER: '0',
    CODINGHUB_WATCHDOG_SCHEDULER: '0',
    CODINGHUB_CORE_RPC: '0',
    CODINGHUB_PANEL_AUTOSTART: '0',
    AGENT_PANEL_MANAGED: '0',
    AGENT_PANEL_UNIX_SOCKET: path.join(RUN, 'panel-placeholder.sock'),
    OVIS_DEVICES_FILE: OVIS_FILE,
    OVIS_ENV_FILE: OVIS_ENV_EMPTY,
    OVIS_URL: `http://127.0.0.1:${deadOvisPort}`,
    HC_BIN: FAKE_HC_BIN,
    INITIALIZER_HOST: '127.0.0.1',
    INITIALIZER_PORT: String(serverPort),
  };
}

async function startServer() {
  const proc = spawn(process.execPath, [SERVER_MJS], {
    cwd: REPO_ROOT,
    env: buildChildEnv(),
    stdio: ['ignore', 'pipe', 'pipe'],
  });
  proc.stdout.on('data', (d) => { serverLog = (serverLog + String(d)).slice(-20000); });
  proc.stderr.on('data', (d) => { serverLog = (serverLog + String(d)).slice(-20000); });
  const deadline = Date.now() + 20_000;
  while (Date.now() < deadline) {
    if (proc.exitCode !== null) break;
    try {
      const r = await httpReq({ port: serverPort, reqPath: '/_portal/api/auth/status' });
      if (r.status === 200) return proc;
    } catch { /* retry */ }
    await sleep(150);
  }
  await stopProcess(proc);
  throw new Error(`隔离 server.mjs 未就绪：${serverLog}`);
}

const driveHeaders = () => ({ Cookie: `ch_device=${DRIVE_TOKEN}` });
const watchHeaders = () => ({ Cookie: `ch_device=${WATCH_TOKEN}` });

function api(method, reqPath, { headers = {}, body = null, rawBody = null } = {}) {
  const finalHeaders = { ...headers };
  let finalBody = rawBody;
  if (body !== null) {
    finalBody = JSON.stringify(body);
    if (!Object.keys(finalHeaders).some((k) => k.toLowerCase() === 'content-type')) {
      finalHeaders['Content-Type'] = 'application/json';
    }
  }
  return httpReq({ port: serverPort, method, reqPath, headers: finalHeaders, body: finalBody });
}

try {
  // HTTP 用例从干净默认态起步（单元用例写过的文件在此清掉，改由 HTTP 链路落盘）
  fs.rmSync(LAUNCH_FILE, { force: true });
  serverProc = await startServer();

  await check('HTTP 未鉴权 GET 返回 401、已鉴权 GET 返回默认配置', async () => {
    const unauth = await api('GET', '/_portal/api/launch-defaults');
    assert.equal(unauth.status, 401, `未鉴权 GET 须 401（实际 ${unauth.status}）：${unauth.text}`);

    const driveGet = await api('GET', '/_portal/api/launch-defaults', { headers: driveHeaders() });
    assert.equal(driveGet.status, 200, `drive GET 须 200：${driveGet.text}`);
    assert.deepEqual(driveGet.json, { version: 1, agents: {} });

    const watchGet = await api('GET', '/_portal/api/launch-defaults', { headers: watchHeaders() });
    assert.equal(watchGet.status, 200, `watch GET 须放行 200：${watchGet.text}`);
    assert.deepEqual(watchGet.json, { version: 1, agents: {} });
    assert.equal(fs.existsSync(LAUNCH_FILE), false, 'GET 缺文件绝不自动落盘');
  });

  await check('HTTP drive PUT 保存并回读、落盘于 projects 同目录且 0600', async () => {
    const payload = {
      version: 1,
      agents: {
        claude: { fullAccess: true, extraArgs: '' },
        codex: { fullAccess: false, extraArgs: '--foo bar' },
      },
    };
    const put = await api('PUT', '/_portal/api/launch-defaults', {
      headers: { ...driveHeaders(), Origin: origin },
      body: payload,
    });
    assert.equal(put.status, 200, `drive PUT 须 200：${put.text}`);
    assert.deepEqual(put.json, payload);
    assert.equal(fs.existsSync(LAUNCH_FILE), true, 'PUT 须沿 CODINGHUB_PROJECTS_FILE 目录落盘');
    assert.deepEqual(JSON.parse(fs.readFileSync(LAUNCH_FILE, 'utf8')), payload);
    assert.equal(fs.statSync(LAUNCH_FILE).mode & 0o777, 0o600);

    const get = await api('GET', '/_portal/api/launch-defaults', { headers: driveHeaders() });
    assert.equal(get.status, 200);
    assert.deepEqual(get.json, payload);
  });

  await check('HTTP watch PUT 返回 403 forbidden_watch_role 且文件不变', async () => {
    const before = fs.readFileSync(LAUNCH_FILE, 'utf8');
    const put = await api('PUT', '/_portal/api/launch-defaults', {
      headers: { ...watchHeaders(), Origin: origin },
      body: { version: 1, agents: { claude: { fullAccess: false, extraArgs: '--evil' } } },
    });
    assert.equal(put.status, 403, `watch PUT 须 403（实际 ${put.status}）：${put.text}`);
    assert.equal(put.json?.code, 'forbidden_watch_role');
    assert.equal(fs.readFileSync(LAUNCH_FILE, 'utf8'), before);
  });

  await check('HTTP 非法 payload / 坏 JSON 返回 400 且文件不变', async () => {
    const before = fs.readFileSync(LAUNCH_FILE, 'utf8');
    const invalidBodies = [
      { version: 1, agents: { claude: { fullAccess: 'yes', extraArgs: '' } } },
      { version: 1, agents: { claude: { fullAccess: true, extraArgs: 42 } } },
      { version: 2, agents: {} },
      { agents: [] },
      ['array-body'],
    ];
    for (const body of invalidBodies) {
      const put = await api('PUT', '/_portal/api/launch-defaults', {
        headers: { ...driveHeaders(), Origin: origin },
        body,
      });
      assert.equal(put.status, 400, `非法体 ${JSON.stringify(body)} PUT 须 400（实际 ${put.status}）：${put.text}`);
      assert.equal(fs.readFileSync(LAUNCH_FILE, 'utf8'), before, '被拒 PUT 绝不改动落盘文件');
    }

    const badJson = await api('PUT', '/_portal/api/launch-defaults', {
      headers: { ...driveHeaders(), Origin: origin, 'Content-Type': 'application/json' },
      rawBody: '{not-json',
    });
    assert.equal(badJson.status, 400, `坏 JSON PUT 须 400（实际 ${badJson.status}）：${badJson.text}`);
    assert.equal(fs.readFileSync(LAUNCH_FILE, 'utf8'), before);
  });

  await check('HTTP 非 GET/PUT 方法返回 405、未鉴权 PUT 返回 401', async () => {
    for (const method of ['POST', 'DELETE', 'PATCH']) {
      const res = await api(method, '/_portal/api/launch-defaults', {
        headers: { ...driveHeaders(), Origin: origin },
        body: method === 'DELETE' ? null : { version: 1, agents: {} },
      });
      assert.equal(res.status, 405, `${method} 须 405（实际 ${res.status}）：${res.text}`);
      assert.equal(res.json?.code, 'method_not_allowed');
    }
    const unauthPut = await api('PUT', '/_portal/api/launch-defaults', {
      headers: { Origin: origin },
      body: { version: 1, agents: {} },
    });
    assert.equal(unauthPut.status, 401, `未鉴权 PUT 须 401（实际 ${unauthPut.status}）：${unauthPut.text}`);
  });

  await check('HTTP PUT 多余换行归一后保存、再次 GET 一致', async () => {
    const put = await api('PUT', '/_portal/api/launch-defaults', {
      headers: { ...driveHeaders(), Origin: origin },
      body: { version: 1, agents: { claude: { fullAccess: true, extraArgs: '  --alpha\n--beta  \n\n --gamma ' } } },
    });
    assert.equal(put.status, 200, `归一 PUT 须 200：${put.text}`);
    assert.deepEqual(put.json, { version: 1, agents: { claude: { fullAccess: true, extraArgs: '--alpha --beta --gamma' } } });
    const get = await api('GET', '/_portal/api/launch-defaults', { headers: watchHeaders() });
    assert.equal(get.status, 200);
    assert.deepEqual(get.json, put.json);
  });
} catch (error) {
  failed += 1;
  failures.push({ name: '隔离 server 启动', error });
  console.error(`FAIL 隔离 server 启动: ${error?.message ?? error}\n${serverLog.slice(-2000)}`);
} finally {
  if (serverProc) await stopProcess(serverProc);
}

try { fs.rmSync(RUN, { recursive: true, force: true }); } catch { /* ignore */ }

if (failed > 0) {
  console.error(`\nLAUNCH_DEFAULTS_TESTS_FAILED (${failed} FAIL / ${passed} PASS)`);
  for (const f of failures) console.error(`- ${f.name}: ${f.error?.message ?? f.error}`);
  process.exitCode = 1;
} else {
  console.log(`\nLAUNCH_DEFAULTS_TESTS_ALL_GREEN (${passed} PASS)`);
}
