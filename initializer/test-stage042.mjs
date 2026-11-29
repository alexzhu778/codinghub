#!/usr/bin/env node
/**
 * 阶段 042（I-047 / I-029 / I-030 / I-031）联合集成单测（契约 S5 · 验收标准第 4 条）：
 * - [1/5] I-047：engines.json/engines.mjs kimi 引擎纳管——hcAgent "kimi-code" 识别与别名、kimiWire
 *         三级反查（锁文件宽松解析 → /proc/<pid>/fd wire.jsonl → session_index.jsonl 按 state.json
 *         mtime 降序）、nativeFileExists/nativeCwd、measureSessionStorage、extractSessionRuntimeConfig
 *         （kimi/claude/codex/pi 的 fgArgv 直取与 transcript 尾部倒扫、agy settings.json 防显示名注入
 *         护栏）、build/strip 模型与思考参数原语（kimi 自动跳过 effort）
 * - [2/5] I-029：rotate.mjs 双模式会话重生手术——跨引擎 claude→kimi 与 pi→claude（--prepare 写锁
 *         target、忽略旧 run-session.sh、注入目标 --model/--effort、kimi 不带 effort、roster 第 2/4 列
 *         原子回写、清除旧 4 个 agent_panel.* 隔离标签、LATEST previous_engine）；按原 Agent 隔离实例
 *         （run-session.sh env 行逐字零触碰、继承模型注入 exec 行、roster 仅第 4 列）；CLI 值校验退出码
 * - [3/5] I-030：归档自动生成 archive/INDEX.md（表头逐字 + 行格式）与 rotate.mjs <role> --search
 *         检索（--json 稳定结构、命中倒序、片段 ≤160 截断、--limit、无命中、用法退出码）
 * - [4/5] I-029/I-031：server.mjs /_init/api/rotate/capabilities（鉴权 401、watch 放行、双路径别名、
 *         panel TCP 优先、快照回退逐字、零数据空清单）与 /_init/api/rotate/trigger（target* 白名单
 *         校验非法 400 且零子进程、合法 --engine/--model/--effort 全透传、空串=未提供）与
 *         /_portal/api/rotate/active（门户鉴权、活跃新生清单形状逐字、仅 rotating/rotating_blocked、
 *         无锁项目零 hc 调用）
 * - [5/5] 隐私红线自检（自身源码零绝对家目录路径硬编码、邮箱仅 example.com 域）
 *
 * 隔离红线（沿 I-027 / test-stage021 头注释）：全程 mkdtemp 隔离目录 + 假 hc（HC_BIN 注入，状态路径
 * 内嵌于假 hc 源码）；起临时 server.mjs 显式传入临时 HOME / 随机 INITIALIZER_PORT（绝不为 7320）/
 * INITIALIZER_ALLOWED_ROOTS / 临时 CODINGHUB_AUTH_FILE·DEVICES_FILE·PROJECTS_FILE·BACKUP_DIR·
 * ROTATE_SETTINGS_FILE / AGENT_PANEL_MANAGED=0 / AGENT_PANEL_UNIX_SOCKET（临时路径）/
 * CODINGHUB_PANEL_AUTOSTART=0 / AGENT_PANEL_DATA_DIR（能力快照回退用临时目录）；时钟与等待经
 * ROTATE_* 环境变量注入；所有子进程在 finally 全部收割；绝不触碰宿主机现网 7320 / ~/.agent-panel /
 * 真 hc / ~/.kimi-code；/proc 反查全部走临时 fake procRoot。必须先于任何 repo 模块 import 把
 * process.env.HOME 指到临时目录（hc.mjs 在 import 时刻固化 CLEAN_ENV.HOME；engines.mjs 的
 * expandTilde 每次读 homedir()）。
 */
import assert from 'node:assert/strict';
import { spawn, spawnSync } from 'node:child_process';
import {
  chmodSync,
  existsSync,
  mkdirSync,
  mkdtempSync,
  readdirSync,
  readFileSync,
  rmSync,
  symlinkSync,
  utimesSync,
  writeFileSync,
} from 'node:fs';
import http from 'node:http';
import { tmpdir } from 'node:os';
import { dirname, join } from 'node:path';
import { fileURLToPath, pathToFileURL } from 'node:url';
import { createHash } from 'node:crypto';

const HERE = dirname(fileURLToPath(import.meta.url)); // repo/initializer
const REPO_ROOT = dirname(HERE); // repo/
const SCRIPTS = join(REPO_ROOT, 'scripts');
const ENGINES_MJS = join(SCRIPTS, 'engines.mjs');
const ROTATE_MJS = join(SCRIPTS, 'rotate.mjs');
const SERVER_MJS = join(HERE, 'src', 'server.mjs');

const RUN = mkdtempSync(join(tmpdir(), 'codinghub-s042-test-'));
const HOME_SHARED = join(RUN, 'home-shared');
mkdirSync(HOME_SHARED, { recursive: true });
// 必须先于任何 repo 模块 import：hc.mjs 在 import 时刻固化 CLEAN_ENV.HOME，engines.mjs 的
// expandTilde 每次读 homedir()。全进程 HOME 收口进运行目录，绝不读宿主真实会话库。
process.env.HOME = HOME_SHARED;
process.env.CODINGHUB_ROTATE_SETTINGS_FILE = join(RUN, 'rotate-settings-inproc.json');

const {
  loadEngines,
  getEngineSpec,
  engineFromHcAgent,
  extractIdFromArgv,
  lookupNativeIdByEngine,
  nativeFileExists,
  nativeCwd,
  measureSessionStorage,
  extractSessionRuntimeConfig,
  stripModelEffortArgs,
  buildModelEffortArgs,
  resumeArgv,
} = await import(pathToFileURL(ENGINES_MJS).href);

// ---------------- 断言骨架（沿用 test-stage021：逐项 PASS <id> <名称>，失败不中断） ----------------

let passed = 0;
const failures = [];
async function check(name, fn) {
  try {
    await fn();
    passed += 1;
    console.log(`PASS ${name}`);
  } catch (e) {
    failures.push(`${name}: ${e.message}`);
    console.log(`FAIL ${name}: ${e.message}`);
  }
}
const sleep = (ms) => new Promise((r) => setTimeout(r, ms));
const readText = (p) => readFileSync(p, 'utf8');
const readJson = (p) => JSON.parse(readText(p));
const cpCount = (s) => [...String(s)].length; // Unicode 码点数（snippet ≤160 字红线）

function runScript(script, args, env, timeout = 120_000) {
  const childEnv = { ...env };
  if (!childEnv.HC_TERMINAL_ID) delete childEnv.HC_TERMINAL_ID; // 无终端 → rotate 身份解析为 human（全权）
  return spawnSync(process.execPath, [script, ...args], {
    encoding: 'utf8',
    timeout,
    env: childEnv,
    cwd: childEnv.__CWD__ || RUN,
  });
}

// ---------------- HTTP / 服务脚手架（沿用 test-stage021 [9/9] 段范式） ----------------

function httpReq(port, { method = 'GET', path = '/', headers = {}, body = null } = {}) {
  return new Promise((resolve, reject) => {
    const req = http.request({ hostname: '127.0.0.1', port, method, path, headers }, (res) => {
      let data = '';
      res.setEncoding('utf8');
      res.on('data', (c) => { data += c; });
      res.on('end', () => resolve({ status: res.statusCode, headers: res.headers, body: data }));
    });
    req.on('error', reject);
    if (body !== null) req.write(body);
    req.end();
  });
}

function listenServer(server) {
  return new Promise((resolve) => {
    server.listen(0, '127.0.0.1', () => resolve(server.address().port));
  });
}

async function waitForHealth(port, timeoutMs = 15_000) {
  const deadline = Date.now() + timeoutMs;
  while (Date.now() < deadline) {
    try {
      const r = await httpReq(port, { path: '/_portal/health' });
      if (r.status === 200) return;
    } catch { /* retry */ }
    await sleep(150);
  }
  throw new Error(`server on ${port} not healthy in time`);
}

/** 取一个空闲 TCP 端口并立刻释放（临时 server 用；绝不复用现网 7320）。 */
async function freePort() {
  const probe = http.createServer();
  const port = await listenServer(probe);
  probe.close();
  assert.notEqual(port, 7320, '临时服务端口绝不能是现网 7320');
  return port;
}

// ---------------- 进程收割（finally 全量兜底） ----------------

const CHILD_PROCS = new Set();
const HTTP_SERVERS = new Set();

function sweepLeftovers() {
  for (const child of CHILD_PROCS) {
    try { child.kill('SIGKILL'); } catch { /* 已退 */ }
  }
  CHILD_PROCS.clear();
  for (const srv of HTTP_SERVERS) {
    try { srv.close(); } catch { /* ignore */ }
  }
  HTTP_SERVERS.clear();
  // 兜底：命令行含本测试运行目录的残留子进程一律 SIGKILL（rotate 手术/watchdog tick/假引擎）
  let entries = [];
  try { entries = readdirSync('/proc'); } catch { return; }
  for (const d of entries) {
    if (!/^\d+$/.test(d)) continue;
    let cmd = '';
    try { cmd = readFileSync(join('/proc', d, 'cmdline'), 'utf8').replace(/\0/g, ' ').trim(); } catch { continue; }
    if (!cmd.includes(RUN)) continue;
    if (cmd.includes('rotate.mjs') || cmd.includes('watchdog.mjs') || cmd.includes('fake-hc') || cmd.includes('server.mjs')) {
      try { process.kill(Number(d), 'SIGKILL'); } catch { /* 已退 */ }
    }
  }
}

// =====================================================================
console.log('==> [1/5] I-047 engines.json/engines.mjs：kimi 引擎纳管（隔离临时 HOME + 假 /proc）');
// ---------------- kimi wire 反查夹具（全落 HOME_SHARED/.kimi-code 与 RUN/proc） ----------------

const OLD_CLAUDE = '11111111-2222-3333-4444-555555555555';
const NEW_CLAUDE = 'aaaaaaaa-bbbb-cccc-dddd-eeeeeeeeeeee';
const NEW_CLAUDE_2 = 'bbbb2222-3333-4444-5555-666677778888';
const NEW_KIMI = 'session_48faf008-3bcb-401e-82bb-c3e902291c64';
const PI_OLD = 'pi-sess-old-1';
const KIMI_LOCK_OLD = 'session_5a6b7c8d-1111-2222-3333-444455556666';
const KIMI_LOCK_NEW = 'session_5a6b7c8d-9999-8888-7777-666655554444';
const KIMI_FD = 'session_9f8e7d6c-1111-2222-3333-444455556666';
const KIMI_IDX_NEW = 'session_7c8d9e0f-1111-2222-3333-444455556666';
const KIMI_IDX_OLD = 'session_6b7c8d9e-1111-2222-3333-444455556666';
const KIMI_NO_STATE = 'session_fb0e1d2c-1111-2222-3333-444455556666';

const KIMI_HOME = join(HOME_SHARED, '.kimi-code');
const KIMI_SESSIONS = join(KIMI_HOME, 'sessions');
const KIMI_LOCKS = join(KIMI_HOME, 'locks', 'sessions');
const PROJ_X = join(RUN, 'kproj-x'); // 锁命中项目
const PROJ_V = join(RUN, 'kproj-v'); // 异项目锁（应被 PROJ_X/PROJ_W/PROJ_Z 反查跳过）
const PROJ_W = join(RUN, 'kproj-w'); // fd 命中项目（无锁）+ index 兜底（无 state.json）
const PROJ_Z = join(RUN, 'kproj-z'); // index 兜底项目
const FAKE_PROC = join(RUN, 'proc');
const FD_WIRE = join(KIMI_SESSIONS, 'wd_xxxx', KIMI_FD, 'agents', 'main', 'wire.jsonl');
mkdirSync(KIMI_LOCKS, { recursive: true });
mkdirSync(join(KIMI_SESSIONS, 'wd_xxxx', KIMI_LOCK_OLD, 'agents', 'main'), { recursive: true });
mkdirSync(join(KIMI_SESSIONS, 'wd_xxxx', KIMI_FD, 'agents', 'main'), { recursive: true });
mkdirSync(join(KIMI_SESSIONS, 'wd_zzzz', KIMI_IDX_NEW), { recursive: true });
mkdirSync(join(KIMI_SESSIONS, 'wd_zzzz', KIMI_IDX_OLD), { recursive: true });
mkdirSync(join(KIMI_SESSIONS, 'wd_wwww', KIMI_NO_STATE), { recursive: true });
for (const p of [PROJ_X, PROJ_V, PROJ_W, PROJ_Z]) mkdirSync(p, { recursive: true });
writeFileSync(join(KIMI_SESSIONS, 'wd_xxxx', KIMI_LOCK_OLD, 'agents', 'main', 'wire.jsonl'), '{}\n');
writeFileSync(FD_WIRE, [
  JSON.stringify({ type: 'metadata', ts: 1 }),
  JSON.stringify({ type: 'usage.record', model: 'kimi-k2-turbo', tokens: 10 }),
  JSON.stringify({ type: 'context.append_message', message: { role: 'user', content: [{ type: 'text', text: '联调问题' }] } }),
  '',
].join('\n'));
writeFileSync(join(KIMI_SESSIONS, 'wd_xxxx', KIMI_FD, 'state.json'), JSON.stringify({ cwd: PROJ_W }));
writeFileSync(join(KIMI_SESSIONS, 'wd_zzzz', KIMI_IDX_NEW, 'state.json'), JSON.stringify({ cwd: PROJ_Z }));
writeFileSync(join(KIMI_SESSIONS, 'wd_zzzz', KIMI_IDX_OLD, 'state.json'), JSON.stringify({ cwd: PROJ_Z }));
// 锁文件：两条同项目锁（取 mtime 最新）、一条异项目锁、一条坏 JSON、一条无 sid/wd 均应正确取舍
writeFileSync(join(KIMI_LOCKS, 'lock-a.lock'), JSON.stringify({ sessionId: KIMI_LOCK_OLD, workDir: PROJ_X }));
writeFileSync(join(KIMI_LOCKS, 'lock-b.lock'), JSON.stringify({ session_id: KIMI_LOCK_NEW, workDir: PROJ_X }));
writeFileSync(join(KIMI_LOCKS, 'lock-c.lock'), JSON.stringify({ sessionId: 'session_deadbeef-cafe-babe-feed-000000000000', workDir: PROJ_V }));
writeFileSync(join(KIMI_LOCKS, 'lock-bad.lock'), '不是 JSON');
writeFileSync(join(KIMI_LOCKS, 'lock-empty.lock'), JSON.stringify({ pid: 1 }));
utimesSync(join(KIMI_LOCKS, 'lock-a.lock'), new Date(1_700_000_000_000), new Date(1_700_000_000_000));
utimesSync(join(KIMI_LOCKS, 'lock-b.lock'), new Date(1_700_000_060_000), new Date(1_700_000_060_000));
utimesSync(join(KIMI_SESSIONS, 'wd_zzzz', KIMI_IDX_OLD, 'state.json'), new Date(1_700_000_000_000), new Date(1_700_000_000_000));
utimesSync(join(KIMI_SESSIONS, 'wd_zzzz', KIMI_IDX_NEW, 'state.json'), new Date(1_700_000_060_000), new Date(1_700_000_060_000));
writeFileSync(join(KIMI_HOME, 'session_index.jsonl'), [
  JSON.stringify({ sessionId: KIMI_IDX_OLD, sessionDir: join(KIMI_SESSIONS, 'wd_zzzz', KIMI_IDX_OLD), workDir: PROJ_Z }),
  '坏行不是 JSON',
  JSON.stringify({ sessionId: KIMI_NO_STATE, sessionDir: join(KIMI_SESSIONS, 'wd_wwww', KIMI_NO_STATE), workDir: PROJ_W }),
  JSON.stringify({ sessionId: KIMI_IDX_NEW, sessionDir: join(KIMI_SESSIONS, 'wd_zzzz', KIMI_IDX_NEW), workDir: PROJ_Z }),
  '',
].join('\n'));

/** 伪造 /proc/<pid>（stat 存活位 + environ + 可选 fd 符号链接），供反查与 agy environ 注入。 */
function makeFakePid(pid, { environ = null, fdTarget = null, comm = 'kimi' } = {}) {
  const pdir = join(FAKE_PROC, String(pid));
  mkdirSync(join(pdir, 'fd'), { recursive: true });
  writeFileSync(join(pdir, 'stat'), `${pid} (${comm}) S 1 ${pid} ${pid} 0 -1 4194304 0 0 0 0 0 0 0 0 20 0 1 0 1 0 0 0\n`);
  if (environ) writeFileSync(join(pdir, 'environ'), `${environ.map(([k, v]) => `${k}=${v}`).join('\0')}\0`);
  if (fdTarget) symlinkSync(fdTarget, join(pdir, 'fd', '9'));
}

await check('E1 kimi 引擎注册表：hcAgent=kimi-code 与别名 kimi / herdrNative / --model / effortFlag=null / 五引擎旗标表', () => {
  loadEngines();
  const k = getEngineSpec('kimi');
  assert.ok(k, 'engines.json 应收录 kimi');
  assert.equal(k.hcAgent, 'kimi-code');
  assert.deepEqual(k.hcAgentAliases, ['kimi']);
  assert.equal(k.kind, 'herdrNative');
  assert.equal(k.modelFlag, '--model');
  assert.equal(k.effortFlag, null);
  assert.deepEqual(k.sessionStore, {
    type: 'kimiWire',
    homeDir: '~/.kimi-code',
    sessionsDir: '~/.kimi-code/sessions',
    indexFile: '~/.kimi-code/session_index.jsonl',
    locksDir: '~/.kimi-code/locks/sessions',
  });
  assert.equal(k.liveness.type, 'kimiProc');
  assert.equal(engineFromHcAgent('kimi-code'), 'kimi', 'hcAgent 识别');
  assert.equal(engineFromHcAgent('kimi'), 'kimi', '别名识别');
  assert.equal(engineFromHcAgent('claude-code'), 'claude', '既有映射零回归');
  const flags = ['claude', 'codex', 'agy', 'pi', 'kimi'].map((e) => [e, getEngineSpec(e).modelFlag, getEngineSpec(e).effortFlag]);
  assert.deepEqual(flags, [
    ['claude', '--model', '--effort'],
    ['codex', '--model', '-c model_reasoning_effort='],
    ['agy', '--model', '--effort'],
    ['pi', '--model', '--thinking'],
    ['kimi', '--model', null],
  ], `五引擎 modelFlag/effortFlag 契约：${JSON.stringify(flags)}`);
});

await check('E2 kimi 会话 id 提取与 resume 模板：argv 四形状 / sessionArgsFor / resumeArgv', () => {
  assert.equal(extractIdFromArgv('kimi', `kimi --auto --session ${NEW_KIMI}`), NEW_KIMI);
  assert.equal(extractIdFromArgv('kimi', 'kimi --session 48faf008-3bcb-401e-82bb-c3e902291c64'), '48faf008-3bcb-401e-82bb-c3e902291c64', '裸 uuid 形状');
  assert.equal(extractIdFromArgv('kimi', 'kimi --session=session_abcdef00-1111-2222-3333-444444444444'), 'session_abcdef00-1111-2222-3333-444444444444', '=连写形状');
  assert.equal(extractIdFromArgv('kimi', 'kimi -S session_abcdef00-1111-2222-3333-444444444444'), 'session_abcdef00-1111-2222-3333-444444444444', '-S 短旗标形状');
  assert.equal(extractIdFromArgv('kimi', 'kimi --session notasession'), null, '非法 id 不误吞');
  assert.equal(extractIdFromArgv('claude', 'claude --resume abc123'), 'abc123', 'claude 零回归');
  assert.deepEqual(resumeArgv('kimi', NEW_KIMI, false).split(/\s+/), ['kimi', '--session', NEW_KIMI], 'standard 模板');
  assert.deepEqual(resumeArgv('kimi', NEW_KIMI, true).split(/\s+/), ['kimi', '--auto', '--session', NEW_KIMI], 'fullAccess 模板');
});

await check('E3 kimiWire 一级反查：锁文件宽松解析（同项目取 mtime 最新；异项目/坏 JSON/无 id 锁跳过）', () => {
  const r = lookupNativeIdByEngine('kimi', { cwd: PROJ_X });
  assert.deepEqual(r, { nativeId: KIMI_LOCK_NEW, how: 'kimi 锁文件' }, `实得 ${JSON.stringify(r)}`);
});

await check('E4 kimiWire 二级反查：/proc/<pid>/fd 的 wire.jsonl 精确命中（假 procRoot，锁未命中时）', () => {
  makeFakePid(777002, { fdTarget: FD_WIRE });
  const r = lookupNativeIdByEngine('kimi', { cwd: PROJ_W, pid: 777002, procRoot: FAKE_PROC });
  assert.deepEqual(r, { nativeId: KIMI_FD, how: 'proc fd wire.jsonl 精确' }, `实得 ${JSON.stringify(r)}`);
});

await check('E5 kimiWire 三级反查：session_index.jsonl cwd 过滤 + state.json mtime 降序 + 未命中兜底', () => {
  const r = lookupNativeIdByEngine('kimi', { cwd: PROJ_Z });
  assert.deepEqual(r, { nativeId: KIMI_IDX_NEW, how: 'index cwd 降序兑底' }, `实得 ${JSON.stringify(r)}`);
  const miss = lookupNativeIdByEngine('kimi', { cwd: join(RUN, 'kproj-nowhere') });
  assert.equal(miss.nativeId, '?', `无命中应回落 '?'：${JSON.stringify(miss)}`);
});

await check('E6 kimi 会话文件定位：nativeFileExists / nativeCwd（state.json 优先、index workDir 兜底）/ measureSessionStorage', () => {
  assert.equal(nativeFileExists('kimi', KIMI_FD), true, 'agents/main/wire.jsonl 存在应命中');
  assert.equal(nativeFileExists('kimi', 'nosuch-0000-ffff'), false);
  assert.equal(nativeCwd('kimi', KIMI_FD), PROJ_W, 'state.json cwd 优先');
  assert.equal(nativeCwd('kimi', KIMI_NO_STATE), PROJ_W, '无 state.json 时 index workDir 兜底');
  const m = measureSessionStorage('kimi', { nativeId: KIMI_FD });
  assert.ok(m.jsonlBytes > 0, `jsonlBytes 应大于 0：${JSON.stringify(m)}`);
  assert.ok(m.jsonlPath.endsWith('wire.jsonl'), `jsonlPath 应指向 wire.jsonl：${m.jsonlPath}`);
  assert.match(m.displayLabel, /^\d+\.\d MB$/, `displayLabel 形状：${m.displayLabel}`);
  const empty = measureSessionStorage('kimi', { nativeId: '?' });
  assert.deepEqual(empty, { jsonlBytes: null, jsonlPath: null, displayLabel: null });
});

await check('E7 extractSessionRuntimeConfig：kimi/claude/codex/pi 的 fgArgv 直取与 transcript 尾部倒扫继承', () => {
  assert.deepEqual(
    extractSessionRuntimeConfig('kimi', { fgArgv: 'kimi --model kimi-k2 --session s1' }),
    { model: 'kimi-k2', effort: null },
    'kimi fgArgv 直取（effortFlag=null 恒 null）',
  );
  assert.deepEqual(
    extractSessionRuntimeConfig('kimi', { fgArgv: 'kimi --auto', jsonlPath: FD_WIRE }),
    { model: 'kimi-k2-turbo', effort: null },
    'kimi wire.jsonl 倒扫 usage.record.model',
  );
  const claudeF = join(RUN, 'fx-claude.jsonl');
  writeFileSync(claudeF, [
    JSON.stringify({ type: 'user', message: { role: 'user', content: 'q' } }),
    JSON.stringify({ type: 'assistant', message: { role: 'assistant', model: 'claude-opus-4-6', content: [] } }),
    '',
  ].join('\n'));
  assert.deepEqual(extractSessionRuntimeConfig('claude', { jsonlPath: claudeF }), { model: 'claude-opus-4-6', effort: null });
  assert.deepEqual(
    extractSessionRuntimeConfig('claude', { fgArgv: 'claude --model opus-4 --effort high --resume x1' }),
    { model: 'opus-4', effort: 'high' },
    'claude fgArgv 直取',
  );
  const codexF = join(RUN, 'fx-codex.jsonl');
  writeFileSync(codexF, [
    JSON.stringify({ type: 'response_item', payload: { type: 'message', role: 'user', content: [] } }),
    JSON.stringify({ type: 'turn_context', payload: { cwd: '/x', model: 'gpt-5.1-codex', effort: 'medium' } }),
    '',
  ].join('\n'));
  assert.deepEqual(extractSessionRuntimeConfig('codex', { jsonlPath: codexF }), { model: 'gpt-5.1-codex', effort: 'medium' });
  assert.deepEqual(
    extractSessionRuntimeConfig('codex', { fgArgv: 'codex resume -m gpt-5.1 -c model_reasoning_effort=high' }),
    { model: 'gpt-5.1', effort: 'high' },
    'codex -m/-c 前缀形直取',
  );
  assert.deepEqual(
    extractSessionRuntimeConfig('pi', { fgArgv: 'pi --model pi-m --thinking low --session x' }),
    { model: 'pi-m', effort: 'low' },
    'pi --thinking 直取',
  );
});

await check('E8 agy settings.json 防显示名注入护栏：显示名拒绝 / 合法 slug 放行 / fgArgv 优先 / /proc environ HOME 注入', () => {
  const agyCfg = join(HOME_SHARED, '.gemini', 'antigravity-cli', 'settings.json');
  mkdirSync(dirname(agyCfg), { recursive: true });
  writeFileSync(agyCfg, JSON.stringify({ model: 'Gemini 4 Neon (High)' }));
  assert.deepEqual(
    extractSessionRuntimeConfig('agy', { fgArgv: 'agy --conversation abc' }),
    { model: null, effort: null },
    '显示名（含空格/括号）绝不得作为 --model 输出',
  );
  writeFileSync(agyCfg, JSON.stringify({ model: 'gemini-4-neon' }));
  assert.deepEqual(extractSessionRuntimeConfig('agy', { fgArgv: 'agy --conversation abc' }), { model: 'gemini-4-neon', effort: null }, '合法 slug 放行');
  assert.deepEqual(
    extractSessionRuntimeConfig('agy', { fgArgv: 'agy --model gemini-4-pro --effort high' }),
    { model: 'gemini-4-pro', effort: 'high' },
    'fgArgv 直取优先于 settings',
  );
  const agyHome2 = join(RUN, 'agy-home2');
  mkdirSync(join(agyHome2, '.gemini', 'antigravity-cli'), { recursive: true });
  writeFileSync(join(agyHome2, '.gemini', 'antigravity-cli', 'settings.json'), JSON.stringify({ model: 'gemini-4-flash' }));
  makeFakePid(777003, { environ: [['HOME', agyHome2]], comm: 'agy' });
  assert.deepEqual(
    extractSessionRuntimeConfig('agy', { fgArgv: 'agy --conversation abc', fgPid: 777003, procRoot: FAKE_PROC }),
    { model: 'gemini-4-flash', effort: null },
    '/proc/<fgPid>/environ HOME 注入的隔离实例 settings 可读',
  );
});

await check('E9 模型/思考参数原语：buildModelEffortArgs（kimi 跳过 effort、codex 前缀形）/ stripModelEffortArgs 对称', () => {
  assert.deepEqual(buildModelEffortArgs('kimi', { model: 'kimi-k2', effort: 'high' }), ['--model', 'kimi-k2'], 'kimi 无 effortFlag 必须跳过');
  assert.deepEqual(buildModelEffortArgs('kimi', { model: null, effort: 'high' }), []);
  assert.deepEqual(buildModelEffortArgs('claude', { model: 'opus', effort: 'medium' }), ['--model', 'opus', '--effort', 'medium']);
  assert.deepEqual(buildModelEffortArgs('pi', { model: 'm', effort: 'low' }), ['--model', 'm', '--thinking', 'low']);
  assert.deepEqual(buildModelEffortArgs('codex', { model: 'gpt-5.1', effort: 'high' }), ['--model', 'gpt-5.1', '-c', 'model_reasoning_effort=high']);
  assert.deepEqual(stripModelEffortArgs('kimi', ['kimi', '--session', 'old1', '--model', 'k2']), ['kimi', '--session', 'old1'], 'kimi 仅剥模型参（会话参归 stripSessionArgs）');
  assert.deepEqual(stripModelEffortArgs('claude', ['claude', '--model=x', '--effort=low', '-p', 'y']), ['claude', '-p', 'y'], '=连写形状剥除');
  assert.deepEqual(
    stripModelEffortArgs('codex', ['codex', '-m', 'gpt-5.1', '-c', 'model_reasoning_effort=high', '-c', 'sandbox_mode=x']),
    ['codex', '-c', 'sandbox_mode=x'],
    'codex 非 effort 的 -c 配置键必须保留',
  );
  for (const eng of ['claude', 'codex', 'agy', 'pi']) {
    const built = buildModelEffortArgs(eng, { model: 'mm', effort: 'high' });
    assert.deepEqual(stripModelEffortArgs(eng, ['base', ...built]), ['base'], `${eng} build/strip 应严格对称`);
  }
});

// =====================================================================
console.log('==> [2/5] I-029 rotate.mjs 双模式会话重生手术（假 hc 状态机 + 临时 HOME）');
// ---------------- 假 hc（状态机 + wx 抢锁串行 + 原子落盘；send 首次命中 needle 切换前台 argv） ----------------

function writeRotateFakeHc(dir, name, cfg) {
  const p = join(dir, `${name}-fake-hc.cjs`);
  const code = `#!/usr/bin/env node
'use strict';
// 阶段 042 集成测试假 hc：状态机 + wx 抢锁串行 + 同目录 tmp+rename 原子落盘（CLEAN_ENV 剥环境，状态路径内嵌）
const fs = require('node:fs');
const STATE = ${JSON.stringify(cfg.statePath)};
const LOG = ${JSON.stringify(cfg.logPath)};
const CFG = ${JSON.stringify(cfg.embed)};
const sleepMs = (ms) => { if (ms > 0) Atomics.wait(new Int32Array(new SharedArrayBuffer(4)), 0, 0, ms); };
function pidAlive(pid) { try { process.kill(pid, 0); return true; } catch (e) { return e.code === 'EPERM'; } }
function acquire() {
  const lf = STATE + '.lock';
  const deadline = Date.now() + 20000;
  for (;;) {
    let fd = null;
    try { fd = fs.openSync(lf, 'wx'); } catch (e) {
      if (e.code !== 'EEXIST') { console.error('hc-fake: ' + (e.message || e)); process.exit(3); }
      let holder = NaN;
      try { holder = Number(fs.readFileSync(lf, 'utf8')); } catch { /* 锁刚被释放 */ }
      if (!Number.isInteger(holder) || !pidAlive(holder)) { try { fs.unlinkSync(lf); } catch { /* 重抢 */ } }
      if (Date.now() > deadline) { console.error('hc-fake: state lock timeout'); process.exit(3); }
      sleepMs(5);
      continue;
    }
    try { fs.writeSync(fd, String(process.pid)); } finally { fs.closeSync(fd); }
    return;
  }
}
function release() { try { fs.unlinkSync(STATE + '.lock'); } catch { /* 已释放 */ } }
function save(s) {
  const tmp = STATE + '.tmp-' + process.pid + '-' + Date.now() + '-' + Math.random().toString(16).slice(2);
  fs.writeFileSync(tmp, JSON.stringify(s));
  fs.renameSync(tmp, STATE);
}
function init() {
  const s = { terminals: {}, fired: {}, sends: [] };
  for (const name of Object.keys(CFG.terminals)) {
    const t = CFG.terminals[name];
    s.terminals[name] = {
      address: name, name, state: 'live', pid: t.pid, fgPid: t.fgPid,
      fgArgv: (t.fgArgv || ['/bin/bash']).slice(), labels: Object.assign({}, t.labels || {}),
      cwd: t.cwd || CFG.cwd, agent: '', status: { state: 'idle', msg: '' }, statusMs: 1000,
    };
  }
  return s;
}
function load() {
  for (let i = 0; i < 50; i++) {
    if (!fs.existsSync(STATE)) { const s = init(); save(s); return s; }
    try {
      const s = JSON.parse(fs.readFileSync(STATE, 'utf8'));
      if (s && s.terminals && Array.isArray(s.sends)) return s;
    } catch { /* 对端 rename 前瞬时窗口 */ }
    sleepMs(20);
  }
  console.error('hc-fake: state unparseable, abort WITHOUT overwrite');
  process.exit(3);
}
function rawOf(t) {
  return { address: t.address, name: t.name, state: t.state, pid: t.pid, foreground: { pid: t.fgPid, argv: t.fgArgv }, labels: t.labels, cwd: t.cwd, agent: t.agent, status: t.status, status_ms: t.statusMs };
}
acquire();
try {
  const args = process.argv.slice(2);
  const cmd = args[0] || '';
  const s = load();
  const t = s.terminals[args[1]] || null;
  if (cmd === 'get') {
    if (!t) { console.error('terminal not found'); process.exitCode = 1; }
    else console.log(JSON.stringify(rawOf(t)));
  } else if (cmd === 'ls') {
    console.log(JSON.stringify({ terminals: Object.values(s.terminals).map(rawOf) }));
  } else if (cmd === 'label') {
    for (const kv of args.slice(2)) {
      const i = kv.indexOf('=');
      const k = i >= 0 ? kv.slice(0, i) : kv;
      const v = i >= 0 ? kv.slice(i + 1) : '';
      if (t) { if (v === '') delete t.labels[k]; else t.labels[k] = v; }
    }
    fs.appendFileSync(LOG, 'label ' + args.slice(1).join(' ') + '\\n');
  } else if (cmd === 'send') {
    const rest = args.slice(1).filter((a) => a !== '--wait' && a !== '--json');
    const term = rest[0];
    const text = rest.slice(1).join(' ');
    s.sends.push(text);
    fs.appendFileSync(LOG, 'send ' + term + ' :: ' + text.slice(0, 200) + '\\n');
    const tt = s.terminals[term];
    if (tt && !s.fired[term]) {
      const hit = (CFG.launches || []).find((l) => text.indexOf(l.needle) >= 0);
      if (hit) { tt.fgPid = hit.pid; tt.fgArgv = hit.argv.slice(); s.fired[term] = 1; }
    }
  } else if (cmd === 'keys') {
    fs.appendFileSync(LOG, 'keys ' + args.slice(1).join(' ') + '\\n');
  } else if (cmd === 'interrupt') {
    if (t) { t.fgPid = t.pid; t.fgArgv = ['/bin/bash']; }
    fs.appendFileSync(LOG, 'interrupt ' + args[1] + '\\n');
  } else if (cmd === 'read') {
    console.log(JSON.stringify({ text: 'Type a prompt' }));
  }
  save(s);
} finally {
  release();
}
process.exit(process.exitCode || 0);
`;
  writeFileSync(p, code);
  chmodSync(p, 0o755);
  return p;
}

// ---------------- rotate 手术场景脚手架（临时项目根 + roster + 假 HOME + 隔离实例 + 假 hc） ----------------

const ROTATE_KNOBS = {
  ROTATE_POLL_MS: '30',
  ROTATE_STOP_TIMEOUT_MS: '1500',
  ROTATE_ENGINE_WAIT_MS: '5000',
  ROTATE_NEWID_TIMEOUT_MS: '6000',
};
const PENDING_HANDOFF = [
  '## 目标与精确断点',
  '接棒断点：续跑 042 联调收尾。',
  '## 口头偏好',
  '偏好：测试先行，回报先结论。',
  '## 已改与验证',
  '已改联调测试并通过 node --check。',
  '## 硬护栏',
  '护栏：严禁重启服务，严禁触碰白名单外文件。',
].join('\n');

function makeRotateScenario(name, opts = {}) {
  const {
    engine = 'claude',
    oldId = OLD_CLAUDE,
    fgArgv = ['claude', '--resume', oldId],
    transcriptModel = null,
    instance = null, // { envLines, execLine, withLabel }
    extraLabels = {},
    git = false,
    launches = [],
    withHc = true,
  } = opts;
  const proj = join(RUN, name);
  const home = join(RUN, `${name}-home`);
  mkdirSync(join(proj, 'ledger'), { recursive: true });
  const handoffDir = join(proj, 'work', 'handoffs', 'agent');
  mkdirSync(join(handoffDir, 'archive'), { recursive: true });
  mkdirSync(join(handoffDir, '.inbox'), { recursive: true });
  writeFileSync(join(proj, 'ledger', 'roster.md'), [
    '# roster', '', 'mode: S', 'full_access: true', '',
    '| 职位 | 引擎 | hc终端 | 原生会话id | 主目录 | space | 状态 | 备注 |',
    '|---|---|---|---|---|---|---|---|',
    '| human | — | — | — | — | — | — | 决策者 |',
    `| agent | ${engine} | t1 | ${oldId} | ${proj} | sp-1 | 🟢 |  |`,
    '',
  ].join('\n'));
  writeFileSync(join(proj, 'AGENTS.md'), '# t\n');
  if (git) {
    spawnSync('git', ['--no-optional-locks', '-C', proj, 'init', '-b', 'main'], { encoding: 'utf8' });
    spawnSync('git', ['--no-optional-locks', '-C', proj, 'config', 'user.email', 'rot-test@example.com'], { encoding: 'utf8' });
    spawnSync('git', ['--no-optional-locks', '-C', proj, 'config', 'user.name', 'stage042-tester'], { encoding: 'utf8' });
    writeFileSync(join(proj, 'seed.txt'), 'seed\n');
    spawnSync('git', ['--no-optional-locks', '-C', proj, 'add', '.'], { encoding: 'utf8' });
    spawnSync('git', ['--no-optional-locks', '-C', proj, 'commit', '-m', 'seed'], { encoding: 'utf8' });
  }
  if (transcriptModel) {
    mkdirSync(join(home, '.claude', 'projects', 'p1'), { recursive: true });
    writeFileSync(join(home, '.claude', 'projects', 'p1', `${oldId}.jsonl`), [
      JSON.stringify({ type: 'user', message: { role: 'user', content: '联调问题' } }),
      JSON.stringify({ type: 'assistant', message: { role: 'assistant', model: transcriptModel, content: [{ type: 'text', text: '已定位。' }] } }),
      '',
    ].join('\n'));
  }
  let instDir = null;
  let runSessionText = null;
  const labels = { ...extraLabels };
  if (instance) {
    instDir = join(proj, 'instance');
    mkdirSync(instDir, { recursive: true });
    runSessionText = [
      '#!/usr/bin/env bash',
      ...(instance.envLines ?? []),
      `cd ${proj} || exit 1`,
      `exec ${instance.execLine}`,
      '',
    ].join('\n');
    writeFileSync(join(instDir, 'run-session.sh'), runSessionText);
    chmodSync(join(instDir, 'run-session.sh'), 0o755);
    if (instance.withLabel !== false) labels['agent_panel.instance_dir'] = instDir;
  }
  const statePath = join(RUN, `${name}-hcstate.json`);
  const logPath = join(RUN, `${name}-hclog.txt`);
  let fakeHc = null;
  if (withHc) {
    fakeHc = writeRotateFakeHc(RUN, name, {
      statePath,
      logPath,
      embed: { cwd: proj, launches, terminals: { t1: { pid: 888001, fgPid: 999002, fgArgv, labels } } },
    });
  }
  const env = {
    HOME: home,
    PATH: process.env.PATH,
    ...(fakeHc ? { HC_BIN: fakeHc } : { HC_BIN: join(RUN, 'no-such-hc') }),
    CODINGHUB_ROTATE_SETTINGS_FILE: join(RUN, `${name}-settings.json`),
    ...ROTATE_KNOBS,
  };
  return {
    name, proj, home, statePath, logPath, instDir, handoffDir, env,
    lockPath: join(handoffDir, '.rotate.lock'),
    rosterPath: join(proj, 'ledger', 'roster.md'),
    runSessionText,
  };
}

const rotateCli = (args, sc) => runScript(ROTATE_MJS, ['agent', ...args, '--project-root', sc.proj], sc.env);
const readHcState = (sc) => readJson(sc.statePath);

await check('R1 跨引擎重生 claude→kimi：锁 target / 忽略旧隔离壳 / --model 注入且无 effort / roster 第 2&4 列 / 清 4 个 agent_panel.* 标签 / LATEST previous_engine', () => {
  const sc = makeRotateScenario('rot-xa', {
    engine: 'claude',
    oldId: OLD_CLAUDE,
    fgArgv: ['claude', '--resume', OLD_CLAUDE],
    transcriptModel: 'claude-opus-4',
    instance: { envLines: [`export ANTHROPIC_AUTH_TOKEN='xa-iso-token'`, `export CLAUDE_CONFIG_DIR='PLACEHOLDER/claude'`], execLine: `claude --dangerously-skip-permissions --resume ${OLD_CLAUDE}` },
    extraLabels: {
      'agent_panel.managed': '1',
      'agent_panel.profile_id': 'pf-1',
      'agent_panel.profile_name': 'PF One',
      'agent_panel.session_id': OLD_CLAUDE,
    },
    git: true,
    launches: [{ needle: 'kimi', pid: 777010, argv: ['kimi', '--auto', '--model', 'kimi-2.0-turbo', '--session', NEW_KIMI] }],
  });
  // 修正 envLines 里的占位（构造器拼接后逐字替换为真实隔离目录，便于逐字断言 env 行零触碰）
  const instRunSession = join(sc.instDir, 'run-session.sh');
  writeFileSync(instRunSession, [
    '#!/usr/bin/env bash',
    `export ANTHROPIC_AUTH_TOKEN='xa-iso-token'`,
    `export CLAUDE_CONFIG_DIR='${sc.instDir}/claude'`,
    `cd ${sc.proj} || exit 1`,
    `exec claude --dangerously-skip-permissions --resume ${OLD_CLAUDE}`,
    '',
  ].join('\n'));
  chmodSync(instRunSession, 0o755);
  const scriptBefore = readText(instRunSession);

  const r1 = rotateCli(['--prepare', '--engine', 'kimi', '--model', 'kimi-2.0-turbo', '--effort', 'high'], sc);
  assert.equal(r1.status, 0, `--prepare 应 exit 0（实得 ${r1.status}：${r1.stderr.slice(0, 300)}）`);
  const lock1 = readJson(sc.lockPath);
  assert.deepEqual(lock1.target, { engine: 'kimi', model: 'kimi-2.0-turbo', effort: 'high' }, `--prepare 应写锁 target：${JSON.stringify(lock1.target)}`);
  assert.equal(lock1.engine, 'claude', '锁 engine 记原引擎');
  assert.equal(lock1.oldNativeId, OLD_CLAUDE, '锁 oldNativeId 记 argv 直提旧 id');
  assert.equal(lock1.phase, 'preparing');
  assert.equal(readHcState(sc).terminals.t1.labels['codinghub.lifecycle'], 'rotating', 'prepare 应挂 rotating 标签');

  writeFileSync(join(sc.handoffDir, '.pending-handoff.md'), PENDING_HANDOFF);
  const r2 = rotateCli(['--exec', '--inline'], sc);
  assert.equal(r2.status, 0, `--exec 应 exit 0（实得 ${r2.status}：${r2.stderr.slice(0, 300)}）`);

  const roster = readText(sc.rosterPath);
  assert.ok(roster.includes(`| agent | kimi | t1 | ${NEW_KIMI} |`), `roster 第 2&4 列应原子回写：\n${roster.split('\n').find((l) => l.startsWith('| agent'))}`);
  assert.ok(!roster.includes(OLD_CLAUDE), '旧 claude 会话 id 应从 roster 消失');
  const st = readHcState(sc);
  const labels1 = st.terminals.t1.labels;
  assert.equal(labels1['agent_panel.agent'], 'kimi', '应设新 agent 标签');
  assert.equal(labels1['agent_panel.session_id'], NEW_KIMI, '应设新 session_id 标签');
  for (const k of ['agent_panel.managed', 'agent_panel.profile_id', 'agent_panel.profile_name', 'agent_panel.instance_dir']) {
    assert.ok(!(k in labels1), `旧隔离标签 ${k} 应被清除（实得 ${JSON.stringify(labels1)}）`);
  }
  const launch = st.sends[0];
  assert.ok(launch.includes(`'kimi' '--auto'`), `启动命令应为 kimi freshLaunch 模板：${launch}`);
  assert.ok(launch.includes(`'--model' 'kimi-2.0-turbo'`), '应注入目标 --model');
  assert.ok(!launch.includes('effort'), 'kimi 绝不带 effort 旗标');
  assert.ok(!launch.includes('run-session'), '跨引擎必须忽略旧 run-session.sh 隔离壳');
  assert.equal(readText(instRunSession), scriptBefore, '跨引擎重生绝不改写旧引擎的 run-session.sh');

  const latest = readText(join(sc.handoffDir, 'LATEST.md'));
  assert.ok(latest.includes("engine: 'kimi'"), 'LATEST YAML 应记 engine: kimi');
  assert.ok(latest.includes("previous_engine: 'claude'"), 'LATEST YAML 应记 previous_engine: claude');
  assert.ok(latest.includes(`new_session_id: '${NEW_KIMI}'`), 'LATEST YAML new_session_id 应回填');

  const idx = readText(join(sc.handoffDir, 'archive', 'INDEX.md'));
  const idxLines = idx.split('\n');
  assert.equal(idxLines[2], '| ts | id8 | engine | git_head | topic | handoff |', `INDEX 表头必须逐字：${idxLines[2]}`);
  const dataRow = idxLines.find((l) => /^\| \d{4}-/.test(l));
  assert.ok(dataRow, `INDEX 应有数据行：\n${idx}`);
  assert.match(
    dataRow,
    /^\| \d{4}-\d{2}-\d{2}-\d{4} \| 11111111 \| claude \| [0-9a-f]{7,40} \| 接棒断点：[^|]* \| \d{4}-\d{2}-\d{2}-\d{4}-11111111-handoff\.md \|$/,
    `INDEX 行格式（engine 列=被归档旧会话原引擎；git_head 列取真实短哈希）：${dataRow}`,
  );
  assert.ok(existsSync(join(sc.handoffDir, 'archive', `${dataRow.split('|')[7].trim()}`)), 'INDEX 指向的归档快照文件应存在');

  const lock2 = readJson(sc.lockPath);
  assert.equal(lock2.phase, 'awaiting_new', '手术完成应切 awaiting_new');
  assert.equal(lock2.engine, 'kimi', '锁 engine 应随目标更新');
  assert.equal(lock2.newNativeId, NEW_KIMI, '锁应记新原生 id');
  assert.ok(!existsSync(join(sc.handoffDir, '.pending-handoff.md')), '质检草稿应被清除');
});

await check('R2 跨引擎重生 pi→claude：目标 --model/--effort 注入 / roster 第 2&4 列 / INDEX engine 列记原引擎 pi', () => {
  const sc = makeRotateScenario('rot-xb', {
    engine: 'pi',
    oldId: PI_OLD,
    fgArgv: ['pi', '--approve', '--session', PI_OLD],
    extraLabels: { 'agent_panel.session_id': PI_OLD },
    launches: [{ needle: 'claude', pid: 777011, argv: ['claude', '--dangerously-skip-permissions', '--model', 'claude-opus-4-6', '--effort', 'medium', '--resume', NEW_CLAUDE_2] }],
  });
  const r1 = rotateCli(['--prepare', '--engine', 'claude', '--model', 'claude-opus-4-6', '--effort', 'medium'], sc);
  assert.equal(r1.status, 0, `--prepare 应 exit 0（${r1.stderr.slice(0, 200)}）`);
  writeFileSync(join(sc.handoffDir, '.pending-handoff.md'), PENDING_HANDOFF);
  const r2 = rotateCli(['--exec', '--inline'], sc);
  assert.equal(r2.status, 0, `--exec 应 exit 0（实得 ${r2.status}：${r2.stderr.slice(0, 300)}）`);
  const roster = readText(sc.rosterPath);
  assert.ok(roster.includes(`| agent | claude | t1 | ${NEW_CLAUDE_2} |`), `roster 第 2&4 列应回写：\n${roster.split('\n').find((l) => l.startsWith('| agent'))}`);
  const st = readHcState(sc);
  const launch = st.sends[0];
  assert.ok(launch.includes(`'claude' '--dangerously-skip-permissions'`), `应为 claude fullAccess 模板：${launch}`);
  assert.ok(launch.includes(`'--model' 'claude-opus-4-6'`), '应注入目标 --model');
  assert.ok(launch.includes(`'--effort' 'medium'`), 'claude 应注入目标 --effort');
  assert.ok(!launch.includes('--session'), '跨引擎不得携带旧 pi --session 参数');
  const latest = readText(join(sc.handoffDir, 'LATEST.md'));
  assert.ok(latest.includes("engine: 'claude'") && latest.includes("previous_engine: 'pi'"), 'LATEST YAML 应记 engine/previous_engine');
  const idx = readText(join(sc.handoffDir, 'archive', 'INDEX.md'));
  const dataRow = idx.split('\n').find((l) => /^\| \d{4}-/.test(l));
  const cells = dataRow.split('|').map((c) => c.trim());
  assert.match(cells[1], /^\d{4}-\d{2}-\d{2}-\d{4}$/, `INDEX 行 ts 列：${dataRow}`);
  assert.equal(cells[3], 'pi', `INDEX 行 engine 列应记被归档旧会话原引擎 pi：${dataRow}`);
  assert.equal(cells[4], '', '无 git 仓时 git_head 列为空');
  assert.ok(cells[6].endsWith('-handoff.md'), `INDEX 行 handoff 列：${dataRow}`);
  const labels1 = st.terminals.t1.labels;
  assert.equal(labels1['agent_panel.agent'], 'claude');
  assert.equal(labels1['agent_panel.session_id'], NEW_CLAUDE_2);
});

await check('R3 按原 Agent 隔离实例重生：run-session.sh env 行逐字零触碰 / 继承模型注入 exec 行 / roster 仅第 4 列', () => {
  const sc = makeRotateScenario('rot-xc', {
    engine: 'claude',
    oldId: OLD_CLAUDE,
    fgArgv: ['claude', '--dangerously-skip-permissions', '--resume', OLD_CLAUDE],
    transcriptModel: 'claude-opus-4', // 继承源：transcript 倒扫（fgArgv 无 --model）
    instance: { envLines: [`export FAKE_ISOLATION_TOKEN='xc-iso-keep'`], execLine: `claude --dangerously-skip-permissions --resume ${OLD_CLAUDE}` },
    extraLabels: { 'agent_panel.session_id': OLD_CLAUDE },
    launches: [{ needle: 'run-session.sh', pid: 777012, argv: ['claude', '--dangerously-skip-permissions', '--model', 'claude-opus-4', '--resume', NEW_CLAUDE] }],
  });
  const r1 = rotateCli(['--prepare'], sc);
  assert.equal(r1.status, 0, `--prepare 应 exit 0（${r1.stderr.slice(0, 200)}）`);
  const lock1 = readJson(sc.lockPath);
  assert.equal(lock1.target, undefined, '无显式目标不得写锁 target');
  writeFileSync(join(sc.handoffDir, '.pending-handoff.md'), PENDING_HANDOFF);
  const r2 = rotateCli(['--exec', '--inline'], sc);
  assert.equal(r2.status, 0, `--exec 应 exit 0（实得 ${r2.status}：${r2.stderr.slice(0, 300)}）`);
  const script = readText(join(sc.instDir, 'run-session.sh'));
  assert.ok(script.includes(`export FAKE_ISOLATION_TOKEN='xc-iso-keep'`), '隔离 env export 行必须逐字零触碰');
  assert.ok(script.includes(`cd ${sc.proj} || exit 1`), 'cd 行零触碰（隔离目录原位未改名）');
  assert.match(script, /^exec 'claude' '--dangerously-skip-permissions' '--resume' 'aaaaaaaa-bbbb-cccc-dddd-eeeeeeeeeeee' '--model' 'claude-opus-4'$/m, `exec 行应回写新 id 并注入继承模型：\n${script}`);
  assert.ok(!script.includes(OLD_CLAUDE), '旧会话 id 必须剥除');
  const st = readHcState(sc);
  assert.ok(st.sends[0].includes('run-session.sh'), '必须经原隔离壳重跑');
  assert.ok(!st.sends[0].includes('--model'), '模型注入只发生在脚本 exec 行，bash 启动命令不得重复携带');
  const roster = readText(sc.rosterPath);
  assert.ok(roster.includes(`| agent | claude | t1 | ${NEW_CLAUDE} |`), `同引擎仅第 4 列回写：\n${roster.split('\n').find((l) => l.startsWith('| agent'))}`);
  const labels1 = st.terminals.t1.labels;
  assert.equal(labels1['agent_panel.session_id'], NEW_CLAUDE, '同引擎仅回写 session_id 标签');
  assert.ok(!('agent_panel.agent' in labels1), '同引擎不得新增 agent 标签');
  assert.ok(!('agent_panel.managed' in labels1), '同引擎不清隔离标签');
  const latest = readText(join(sc.handoffDir, 'LATEST.md'));
  assert.ok(latest.includes("engine: 'claude'") && latest.includes("previous_engine: ''"), '同引擎 YAML 无 previous_engine');
});

await check('R4 rotate CLI 值校验退出码：--engine 白名单 / --model·--effort 正则 / --search 组合·缺关键词·--limit', () => {
  const sc = makeRotateScenario('rot-xd', { withHc: false });
  const cases = [
    [['--prepare', '--engine', 'zcode'], 2, '--engine 不在 claude|codex|agy|pi|kimi'],
    [['--prepare', '--engine', 'fo o'], 2, '--engine 带空格'],
    [['--prepare', '--model', 'bad;drop'], 2, '--model 非法字符'],
    [['--prepare', '--model', 'x'.repeat(129)], 2, '--model 超 128 字'],
    [['--prepare', '--effort', "hi';drop"], 2, '--effort 带引号分号'],
    [['--search'], 2, '--search 缺关键词'],
    [['--search', 'kw', '--prepare'], 2, '--search 与动作组合'],
    [['--search', 'kw', '--limit', '0'], 2, '--limit 0'],
    [['--search', 'kw', '--limit', 'abc'], 2, '--limit 非整数'],
  ];
  for (const [args, want, why] of cases) {
    const r = rotateCli(args, sc);
    assert.equal(r.status, want, `（${why}）实得 ${r.status}：${r.stderr.slice(0, 120)}`);
  }
});

// =====================================================================
console.log('==> [3/5] I-030 归档轻量索引与 --search 只读检索');

function makeSearchFixture(name) {
  const proj = join(RUN, name);
  mkdirSync(join(proj, 'ledger'), { recursive: true });
  writeFileSync(join(proj, 'ledger', 'roster.md'), [
    '# roster', '', 'mode: S', 'full_access: true', '',
    '| 职位 | 引擎 | hc终端 | 原生会话id | 主目录 | space | 状态 | 备注 |',
    '|---|---|---|---|---|---|---|---|',
    '| human | — | — | — | — | — | — | 决策者 |',
    `| agent | claude | t1 | ${OLD_CLAUDE} | ${proj} | sp-1 | 🟢 |  |`,
    '',
  ].join('\n'));
  const archive = join(proj, 'work', 'handoffs', 'agent', 'archive');
  mkdirSync(archive, { recursive: true });
  writeFileSync(join(archive, 'INDEX.md'), [
    '# 归档轻量索引（一行一班次；rotate.mjs 归档时自动追加，最新在底部；--search 倒序按需检索，永不整篇加载）',
    '',
    '| ts | id8 | engine | git_head | topic | handoff |',
    '| 2026-01-02-0101 | aaaa1111 | claude | | 首班主题含关键词针眼 | 2026-01-02-0101-aaaa1111-handoff.md |',
    '| 2026-01-03-0101 | bbbb2222 | kimi | | 二班无针 | 2026-01-03-0101-bbbb2222-handoff.md |',
    '',
  ].join('\n'));
  const longLine = `关键词针眼 ${'很'.repeat(200)} 尾部内容`;
  writeFileSync(join(archive, '2026-01-02-0101-aaaa1111-handoff.md'), `# 快照\n\n正文行一。\n${longLine}\n`);
  writeFileSync(join(archive, '2026-01-03-0101-bbbb2222-handoff.md'), '# 快照二\n\n无关行。\n');
  return { proj, env: { HOME: HOME_SHARED, PATH: process.env.PATH, HC_BIN: join(RUN, 'no-such-hc') } };
}

await check('SC1 --search --json 稳定结构：keyword/limit/hits 倒序 / snippet ≤160 截断带省略号 / INDEX 优先命中', () => {
  const fx = makeSearchFixture('srch-a');
  const r = runScript(ROTATE_MJS, ['agent', '--search', '关键词针眼', '--limit', '10', '--json', '--project-root', fx.proj], fx.env);
  assert.equal(r.status, 0, `--search --json 应 exit 0（${r.stderr.slice(0, 200)}）`);
  const j = JSON.parse(r.stdout);
  assert.equal(j.keyword, '关键词针眼');
  assert.equal(j.limit, 10);
  assert.ok(Array.isArray(j.hits) && j.hits.length === 2, `hits=${JSON.stringify(j.hits)}`);
  const [h1, h2] = j.hits;
  assert.equal(h1.file, 'INDEX.md', 'INDEX.md 优先扫描');
  assert.equal(h1.line, 4, 'INDEX 命中行号（1-based）');
  assert.equal(h2.file, '2026-01-02-0101-aaaa1111-handoff.md', '明细文件命中（文件名不含路径分隔符）');
  assert.equal(h2.line, 4);
  for (const h of [h1, h2]) {
    assert.ok(Number.isInteger(h.line) && h.line >= 1);
    assert.ok(!h.file.includes('/'), `file 必须是归档内文件名：${h.file}`);
    assert.ok(cpCount(h.snippet) <= 160, `snippet 码点必须 ≤160（实得 ${cpCount(h.snippet)}）`);
  }
  assert.ok(h2.snippet.includes('…'), '超长行截断必须带省略号');
  assert.ok(h2.snippet.includes('关键词针眼'), '片段必须含命中词上下文');
});

await check('SC2 --search 纯文本输出：file:line: snippet + 汇总行 + 无命中提示', () => {
  const fx = makeSearchFixture('srch-b');
  const r = runScript(ROTATE_MJS, ['agent', '--search', '关键词针眼', '--project-root', fx.proj], fx.env);
  assert.equal(r.status, 0);
  const out = r.stdout;
  assert.ok(out.includes('INDEX.md:4: '), `应为 file:line: snippet 逐行：\n${out}`);
  assert.ok(out.includes('2026-01-02-0101-aaaa1111-handoff.md:4: '), '明细文件命中行');
  assert.ok(out.includes('（共 2 条命中'), `应有汇总行：${out.split('\n').pop()}`);
  const rMiss = runScript(ROTATE_MJS, ['agent', '--search', '绝不存在的词', '--project-root', fx.proj], fx.env);
  assert.equal(rMiss.status, 0);
  assert.ok(rMiss.stdout.includes('无命中'), `无命中提示：${rMiss.stdout}`);
});

await check('SC3 --limit 生效与 --json 零命中空数组', () => {
  const fx = makeSearchFixture('srch-c');
  const r1 = runScript(ROTATE_MJS, ['agent', '--search', '关键词针眼', '--limit', '1', '--json', '--project-root', fx.proj], fx.env);
  assert.equal(r1.status, 0);
  const j1 = JSON.parse(r1.stdout);
  assert.equal(j1.limit, 1);
  assert.equal(j1.hits.length, 1, '命中数达 limit 即停');
  const r2 = runScript(ROTATE_MJS, ['agent', '--search', '无此词', '--json', '--project-root', fx.proj], fx.env);
  assert.equal(r2.status, 0);
  assert.deepEqual(JSON.parse(r2.stdout), { keyword: '无此词', limit: 20, hits: [] });
});

// =====================================================================
console.log('==> [4/5] I-029/I-031 server.mjs 双入口三级联动与门户活跃新生标（隔离 socket/data_dir/假 hc）');
{
  const SRV = join(RUN, 'srv');
  const projA = join(SRV, 'proj-active'); // M 项目：两把活跃锁（rotating / rotating_blocked）+ 一把无标签锁（应排除）
  const projB = join(SRV, 'proj-no-lock'); // S 项目：零锁 → active 端点必须零 hc get
  const projC = join(SRV, 'proj-own'); // M 项目：项目自有假 rotate.mjs → trigger 透传实证
  for (const p of [projA, projB, projC]) {
    mkdirSync(join(p, 'ledger'), { recursive: true });
    mkdirSync(join(p, 'work', 'status'), { recursive: true });
  }
  for (const role of ['leader', 'supervisor', 'verifier']) mkdirSync(join(projA, 'work', 'handoffs', role), { recursive: true });
  mkdirSync(join(projC, 'scripts'), { recursive: true });

  const rosterFile = (rows, mode = 'M') => [
    `mode: ${mode}`,
    'full_access: true',
    '| 职位 | 引擎 | hc终端 | 原生会话id | 主目录 | space | 状态 | 备注 |',
    '|---|---|---|---|---|---|---|---|',
    '| human | — | — | — | — | — | — | 决策者 |',
    ...rows,
    '',
  ].join('\n');
  writeFileSync(join(projA, 'ledger', 'roster.md'), rosterFile([
    '| leader | claude | t_pl | t_pl-native | — | — | 🟢 |  |',
    '| supervisor | claude | t_ps | t_ps-native | — | — | 🟢 |  |',
    '| verifier | codex | t_pv | t_pv-native | — | — | 🟢 |  |',
  ]));
  writeFileSync(join(projB, 'ledger', 'roster.md'), rosterFile([
    '| agent | claude | t_pb | t_pb-native | — | — | 🟢 |  |',
  ], 'S'));
  writeFileSync(join(projC, 'ledger', 'roster.md'), rosterFile([
    '| leader | claude | t_pc1 | t_pc1-native | — | — | 🟢 |  |',
    '| supervisor | claude | t_pc2 | t_pc2-native | — | — | 🟢 |  |',
  ]));

  // 项目自有假 rotate.mjs：记录 argv 即退（trigger 透传与零子进程归因）
  const FAKE_ROTATE_LOG = join(SRV, 'fake-rotate.log');
  writeFileSync(join(projC, 'scripts', 'rotate.mjs'), [
    '// 伪造项目本地 rotate.mjs（阶段 042 集成测试专用，位于隔离临时目录）：记录 argv 即退',
    "import { appendFileSync } from 'node:fs';",
    `appendFileSync(${JSON.stringify(FAKE_ROTATE_LOG)}, JSON.stringify(process.argv.slice(2)) + "\\n");`,
    '',
  ].join('\n'));

  // 假 hc：get 只读内嵌态；label/send/keys 只记日志零副作用（防 watchdog tick 干扰归因断言）
  const HC_LOG = join(SRV, 'fake-hc.log');
  const nextPid = (() => { let n = 40000; return () => ++n; })();
  const TERM = {
    t_pl: { address: 't_pl', name: 't_pl', state: 'live', pid: process.pid, foreground: { pid: nextPid(), argv: ['claude', '--resume', 't_pl-native'] }, labels: {}, cwd: projA, agent: 'claude-code', status: { state: 'idle', msg: '' }, status_ms: 1000 },
    t_ps: { address: 't_ps', name: 't_ps', state: 'live', pid: process.pid, foreground: { pid: nextPid(), argv: ['claude', '--resume', 't_ps-native'] }, labels: { 'codinghub.lifecycle': 'rotating' }, cwd: projA, agent: 'claude-code', status: { state: 'idle', msg: '' }, status_ms: 1000 },
    t_pv: { address: 't_pv', name: 't_pv', state: 'live', pid: process.pid, foreground: { pid: nextPid(), argv: ['codex', 'resume', 't_pv-native'] }, labels: { 'codinghub.lifecycle': 'rotating_blocked' }, cwd: projA, agent: 'codex', status: { state: 'idle', msg: '' }, status_ms: 1000 },
    t_pb: { address: 't_pb', name: 't_pb', state: 'live', pid: process.pid, foreground: { pid: nextPid(), argv: ['claude', '--resume', 't_pb-native'] }, labels: {}, cwd: projB, agent: 'claude-code', status: { state: 'idle', msg: '' }, status_ms: 1000 },
    t_pc1: { address: 't_pc1', name: 't_pc1', state: 'live', pid: process.pid, foreground: { pid: nextPid(), argv: ['claude', '--resume', 't_pc1-native'] }, labels: {}, cwd: projC, agent: 'claude-code', status: { state: 'idle', msg: '' }, status_ms: 1000 },
    t_pc2: { address: 't_pc2', name: 't_pc2', state: 'live', pid: process.pid, foreground: { pid: nextPid(), argv: ['claude', '--resume', 't_pc2-native'] }, labels: {}, cwd: projC, agent: 'claude-code', status: { state: 'idle', msg: '' }, status_ms: 1000 },
  };
  const fakeHcPath = join(SRV, 'fake-hc.cjs');
  writeFileSync(fakeHcPath, [
    '#!/usr/bin/env node',
    "const fs = require('node:fs');",
    `const TERM = ${JSON.stringify(TERM)};`,
    `const LOG = ${JSON.stringify(HC_LOG)};`,
    'const args = process.argv.slice(2);',
    'const cmd = args[0] || "";',
    'try { fs.appendFileSync(LOG, cmd + (args[1] ? " " + args[1] : "") + "\\n"); } catch {}',
    'if (cmd === "get") {',
    '  const t = TERM[args[1]];',
    '  if (t) console.log(JSON.stringify(t));',
    '  else { console.error("terminal not found"); process.exit(1); }',
    '} else if (cmd === "ls") {',
    '  console.log(JSON.stringify({ terminals: Object.values(TERM) }));',
    '}',
    '// label/send/keys：只记日志零副作用，恒退 0',
    '',
  ].join('\n'));
  chmodSync(fakeHcPath, 0o755);

  // 鉴权装置（drive + watch 白名单 Token）与总台注册表
  const authFile = join(SRV, 'auth.json');
  const devicesFile = join(SRV, 'devices.json');
  const projectsFile = join(SRV, 'projects.json');
  const ovisDevicesFile = join(SRV, 'ovis-devices.json');
  const ovisEnvFile = join(SRV, 'ovis-env');
  writeFileSync(ovisEnvFile, '');
  writeFileSync(ovisDevicesFile, JSON.stringify({ devices: [] }));
  writeFileSync(projectsFile, JSON.stringify({
    version: 1,
    projects: [
      { dir: projA, mode: 'M', time: '2026-11-27T00:00:00Z' },
      { dir: projB, mode: 'S', time: '2026-11-27T00:00:00Z' },
      { dir: projC, mode: 'M', time: '2026-11-27T00:00:00Z' },
    ],
  }));
  const driveToken = 's042-drive-token-abcdef123456';
  const watchToken = 's042-watch-token-abcdef123456';
  writeFileSync(devicesFile, JSON.stringify({
    version: 1,
    devices: [
      { id: 'dev-drive-1', label: 'Test Drive', role: 'drive', source: 'codinghub', token_hash: createHash('sha256').update(driveToken).digest('hex'), created_at: '2026-11-27T00:00:00Z' },
      { id: 'dev-watch-1', label: 'Test Watch', role: 'watch', source: 'codinghub', token_hash: createHash('sha256').update(watchToken).digest('hex'), created_at: '2026-11-27T00:00:00Z' },
    ],
    revoked: {},
  }));

  // mock Ovis + mock agent-panel（TCP；仅 V10 用）
  const mockOvis = http.createServer((req, res) => {
    res.writeHead(200, { 'Content-Type': 'text/plain; charset=utf-8' });
    res.end(`MOCK_OVIS:${req.url}`);
  });
  const ovisPort = await listenServer(mockOvis);
  HTTP_SERVERS.add(mockOvis);

  // 快照夹具（camelCase 逐字按契约 1 Schema；updatedAt 与 panel 夹具不同以区分来源）
  const SNAPSHOT_FIXTURE = {
    updatedAt: '2026-11-26T07:00:00Z',
    agents: [
      {
        agent: 'claude', engine: 'claude', label: 'Claude Code', binary: 'claude', installed: true,
        profileId: 'uuid-claude-1', profileName: '主力档案', authKind: 'oauth',
        defaultModel: 'claude-opus-4-6', defaultEffort: 'high', supportsEffortCli: true,
        models: [{ id: 'claude-opus-4-6', label: 'Claude Opus 4.6', efforts: ['low', 'medium', 'high', 'max'], defaultEffort: 'high' }],
      },
      {
        agent: 'kimi', engine: 'kimi', label: 'Kimi Code', binary: 'kimi', installed: true,
        profileId: 'uuid-kimi-1', profileName: 'Kimi Plus', authKind: 'api',
        defaultModel: 'kimi-2.0-turbo', defaultEffort: null, supportsEffortCli: false,
        models: [{ id: 'kimi-2.0-turbo', label: 'Kimi 2.0 Turbo', efforts: [], defaultEffort: null }],
      },
    ],
  };
  const SNAPSHOT_DIR = join(SRV, 'agent-panel-data');
  mkdirSync(SNAPSHOT_DIR, { recursive: true });

  const PANEL_FIXTURE = {
    updatedAt: '2026-11-27T08:30:00Z',
    agents: [{
      agent: 'codex', engine: 'codex', label: 'Codex CLI', binary: 'codex', installed: true,
      profileId: 'uuid-codex-1', profileName: '面板档案', authKind: 'api',
      defaultModel: 'gpt-5.1-codex', defaultEffort: 'medium', supportsEffortCli: true,
      models: [{ id: 'gpt-5.1-codex', label: 'GPT-5.1 Codex', efforts: ['low', 'medium', 'high'], defaultEffort: 'medium' }],
    }],
  };
  const PANEL_HITS_FILE = join(SRV, 'panel-hits');
  const mockPanel = http.createServer((req, res) => {
    try { writeFileSync(PANEL_HITS_FILE, String(Number(readText(PANEL_HITS_FILE) || 0) + 1)); } catch { writeFileSync(PANEL_HITS_FILE, '1'); }
    if (req.url === '/api/v1/system/rotate-capabilities') {
      res.writeHead(200, { 'Content-Type': 'application/json' });
      res.end(JSON.stringify(PANEL_FIXTURE));
    } else {
      res.writeHead(404, { 'Content-Type': 'application/json' });
      res.end(JSON.stringify({ error: 'not found' }));
    }
  });
  const panelPort = await listenServer(mockPanel);
  HTTP_SERVERS.add(mockPanel);

  function buildEnv(extra = {}) {
    return {
      ...process.env,
      HOME: SRV, // 临时 HOME（expandTilde / 会话库全落隔离目录）
      INITIALIZER_ALLOWED_ROOTS: SRV,
      CODINGHUB_WATCHDOG_INTERVAL_MS: '3600000',
      WATCHDOG_NO_SEND: '1',
      OVIS_URL: `http://127.0.0.1:${ovisPort}`,
      OVIS_ENV_FILE: ovisEnvFile,
      OVIS_DEVICES_FILE: ovisDevicesFile,
      CODINGHUB_AUTH_FILE: authFile,
      CODINGHUB_DEVICES_FILE: devicesFile,
      CODINGHUB_PROJECTS_FILE: projectsFile,
      CODINGHUB_BACKUP_DIR: join(SRV, 'backups'),
      CODINGHUB_ROTATE_SETTINGS_FILE: join(SRV, 'rotate-settings.json'),
      AGENT_PANEL_MANAGED: '0',
      CODINGHUB_PANEL_AUTOSTART: '0',
      HC_BIN: fakeHcPath,
      ...extra,
    };
  }

  async function startServer(extraEnv) {
    const port = await freePort();
    const proc = spawn(process.execPath, [SERVER_MJS], {
      cwd: SRV,
      env: buildEnv({ INITIALIZER_PORT: String(port), ...extraEnv }),
      stdio: ['ignore', 'pipe', 'pipe'],
    });
    CHILD_PROCS.add(proc);
    let err = '';
    proc.stderr.on('data', (c) => { err += c.toString(); });
    proc.stdout.on('data', () => {});
    await waitForHealth(port);
    return { port, proc, stderr: () => err };
  }

  const hdrs = (port, token) => ({
    Host: `127.0.0.1:${port}`,
    Origin: `http://127.0.0.1:${port}`,
    'Sec-Fetch-Site': 'same-origin',
    'Content-Type': 'application/json',
    ...(token ? { Cookie: `ch_device=${token}` } : {}),
  });
  const post = (port, path, body, token = driveToken) =>
    httpReq(port, { method: 'POST', path, headers: hdrs(port, token), body: JSON.stringify(body) });

  const srv1 = await startServer({
    AGENT_PANEL_DATA_DIR: SNAPSHOT_DIR, // 快照初始不存在 → 先空清单；测试中落盘 → 回退逐字
    AGENT_PANEL_UNIX_SOCKET: join(SRV, 'no-such-panel.sock'), // 不存在的 socket → fetchJson 必然失败
  });
  await sleep(2000); // 等启动期在册项目 watchdog --tick 收尾，消除 hc 日志归因干扰
  const P1 = srv1.port;

  await check('V1 capabilities 鉴权：未鉴权 401 / watch 只读放行', async () => {
    const r401 = await httpReq(P1, { path: '/_init/api/rotate/capabilities' });
    assert.equal(r401.status, 401, `实得 ${r401.status}`);
    const rWatch = await httpReq(P1, { path: '/_init/api/rotate/capabilities', headers: hdrs(P1, watchToken) });
    assert.equal(rWatch.status, 200, `watch GET 应放行（实得 ${rWatch.status}）`);
    assert.equal(JSON.parse(rWatch.body).ok, true);
  });

  await check('V2 capabilities 双路径同名路由 + panel 不可达且无快照 → { ok:true, updatedAt:null, agents:[] }', async () => {
    const r1 = await httpReq(P1, { path: '/_init/api/rotate/capabilities', headers: hdrs(P1, driveToken) });
    assert.equal(r1.status, 200);
    const j1 = JSON.parse(r1.body);
    assert.deepEqual(j1, { ok: true, updatedAt: null, agents: [] }, `零数据应回落空清单：${r1.body.slice(0, 200)}`);
    const r2 = await httpReq(P1, { path: '/api/rotate/capabilities', headers: hdrs(P1, driveToken) });
    assert.equal(r2.status, 200, '/api/rotate/capabilities 别名应同路由');
    assert.deepEqual(JSON.parse(r2.body), j1);
  });

  await check('V3 capabilities 快照回退：落盘快照后逐字一致（契约 1 Schema 键集）', async () => {
    writeFileSync(join(SNAPSHOT_DIR, 'rotate-capabilities.json'), JSON.stringify(SNAPSHOT_FIXTURE));
    const r = await httpReq(P1, { path: '/_init/api/rotate/capabilities', headers: hdrs(P1, driveToken) });
    assert.equal(r.status, 200);
    const j = JSON.parse(r.body);
    assert.deepEqual(j, { ok: true, updatedAt: SNAPSHOT_FIXTURE.updatedAt, agents: SNAPSHOT_FIXTURE.agents }, `应与快照逐字一致：${r.body.slice(0, 300)}`);
    assert.deepEqual(Object.keys(j).sort(), ['agents', 'ok', 'updatedAt']);
    const kimi = j.agents.find((a) => a.agent === 'kimi');
    assert.ok(kimi, '快照应含 kimi');
    assert.equal(kimi.supportsEffortCli, false, 'kimi supportsEffortCli=false');
    assert.deepEqual(kimi.models[0].efforts, [], 'kimi 模型 efforts 空数组=无档位');
    assert.deepEqual(Object.keys(kimi).sort(), ['agent', 'authKind', 'binary', 'defaultEffort', 'defaultModel', 'engine', 'installed', 'label', 'models', 'profileId', 'profileName', 'supportsEffortCli'], '契约 1 Schema 键集');
  });

  await check('V4 trigger 非法 target*：400×6（code=invalid_target_*）且零子进程', async () => {
    const before = existsSync(FAKE_ROTATE_LOG) ? readText(FAKE_ROTATE_LOG) : '';
    const bad = [
      [{ dir: projC, role: 'leader', mode: 'auto', targetEngine: 'fo o' }, 'engine 带空格'],
      [{ dir: projC, role: 'leader', mode: 'auto', targetEngine: 'gemini' }, 'engine 不在五引擎集合'],
      [{ dir: projC, role: 'leader', mode: 'auto', targetEngine: 'claude', targetModel: 'm m' }, 'model 带空格'],
      [{ dir: projC, role: 'leader', mode: 'auto', targetEngine: 'claude', targetModel: 'x'.repeat(129) }, 'model 超 128'],
      [{ dir: projC, role: 'leader', mode: 'auto', targetEffort: "hi';drop" }, 'effort 带引号分号'],
      [{ dir: projC, role: 'leader', mode: 'auto', targetEffort: 'y'.repeat(200) }, 'effort 超长'],
    ];
    for (const [body, why] of bad) {
      const r = await post(P1, '/_init/api/rotate/trigger', body);
      assert.equal(r.status, 400, `（${why}）实得 ${r.status}: ${r.body.slice(0, 120)}`);
      assert.match(JSON.parse(r.body).code, /^invalid_target_/);
    }
    const after = existsSync(FAKE_ROTATE_LOG) ? readText(FAKE_ROTATE_LOG) : '';
    assert.equal(after, before, '400 校验路径绝不能拉起 rotate 子进程');
  });

  await check('V5 trigger 合法 target* 全透传：--engine/--model/--effort + --prepare + 喊话成功（kimi 三级联动样例）', async () => {
    const r = await post(P1, '/_init/api/rotate/trigger', { dir: projC, role: 'leader', mode: 'auto', targetEngine: 'kimi', targetModel: 'kimi-2.0-turbo', targetEffort: 'medium' });
    assert.equal(r.status, 200, r.body.slice(0, 200));
    const j = JSON.parse(r.body);
    assert.equal(j.ok, true);
    assert.equal(j.shoutSent, true, `喊话应经假 hc 投递成功：${r.body.slice(0, 200)}`);
    const lines = readText(FAKE_ROTATE_LOG).trim().split('\n');
    assert.equal(lines.length, 1, `应恰一次子进程调用：${JSON.stringify(lines)}`);
    const argv = JSON.parse(lines[0]);
    assert.equal(argv[0], 'leader');
    const flagAt = (f) => argv.indexOf(f);
    assert.notEqual(flagAt('--engine'), -1);
    assert.equal(argv[flagAt('--engine') + 1], 'kimi');
    assert.notEqual(flagAt('--model'), -1);
    assert.equal(argv[flagAt('--model') + 1], 'kimi-2.0-turbo');
    assert.notEqual(flagAt('--effort'), -1);
    assert.equal(argv[flagAt('--effort') + 1], 'medium');
    assert.notEqual(flagAt('--prepare'), -1, 'auto 模式应带 --prepare');
    assert.notEqual(flagAt('--project-root'), -1);
  });

  await check('V6 trigger 不带/空串 target*：不透传（按原 Agent 重生）', async () => {
    const r1 = await post(P1, '/_init/api/rotate/trigger', { dir: projC, role: 'supervisor', mode: 'auto' });
    assert.equal(r1.status, 200);
    assert.equal(JSON.parse(r1.body).ok, true);
    const r2 = await post(P1, '/_init/api/rotate/trigger', { dir: projC, role: 'leader', mode: 'auto', targetEngine: '', targetModel: '', targetEffort: '' });
    assert.equal(r2.status, 200);
    assert.equal(JSON.parse(r2.body).ok, true, '空串应视同未提供');
    const lines = readText(FAKE_ROTATE_LOG).trim().split('\n');
    assert.equal(lines.length, 3, `应累计三次调用：${JSON.stringify(lines)}`);
    for (const i of [1, 2]) {
      const argv = JSON.parse(lines[i]);
      assert.equal(argv.includes('--engine'), false, `第 ${i + 1} 次调用不应透传 --engine：${JSON.stringify(argv)}`);
      assert.equal(argv.includes('--model'), false);
      assert.equal(argv.includes('--effort'), false);
    }
  });

  // active 端点夹具锁（启动期 tick 已收尾后再写）
  const NOW0 = Date.now();
  const lockOf = (over) => ({
    pid: process.pid, startedAt: NOW0 - 120_000, phaseStartedAt: NOW0 - 60_000,
    mode: 'auto', phase: 'preparing', retryCount: 1, oldNativeId: 'old-x', hcTerm: '', engine: 'claude', ...over,
  });
  writeFileSync(join(projA, 'work', 'handoffs', 'supervisor', '.rotate.lock'), `${JSON.stringify(lockOf({ hcTerm: 't_ps', engine: 'claude', startedAt: NOW0 - 300_000 }))}\n`);
  writeFileSync(join(projA, 'work', 'handoffs', 'verifier', '.rotate.lock'), `${JSON.stringify(lockOf({ hcTerm: 't_pv', engine: 'codex', phase: 'switching' }))}\n`);
  writeFileSync(join(projA, 'work', 'handoffs', 'leader', '.rotate.lock'), `${JSON.stringify(lockOf({ hcTerm: 't_pl' }))}\n`);

  await check('V7 active 门户鉴权：未鉴权 401 / POST 405 / watch 放行', async () => {
    const r401 = await httpReq(P1, { path: '/_portal/api/rotate/active' });
    assert.equal(r401.status, 401, `实得 ${r401.status}`);
    const r405 = await post(P1, '/_portal/api/rotate/active', {});
    assert.equal(r405.status, 405, `POST 应 405（实得 ${r405.status}）`);
    const rWatch = await httpReq(P1, { path: '/_portal/api/rotate/active', headers: hdrs(P1, watchToken) });
    assert.equal(rWatch.status, 200, `watch GET 应放行（实得 ${rWatch.status}）`);
    assert.equal(JSON.parse(rWatch.body).ok, true);
  });

  await check('V8 active 形状逐字：字段集合精确 / 仅 rotating·rotating_blocked / 无标签锁排除', async () => {
    const r = await httpReq(P1, { path: '/_portal/api/rotate/active', headers: hdrs(P1, driveToken) });
    assert.equal(r.status, 200);
    const j = JSON.parse(r.body);
    assert.equal(j.ok, true);
    assert.equal(j.active.length, 2, `应恰 2 项（无标签 leader 锁应排除）：${JSON.stringify(j.active)}`);
    const sup = j.active.find((a) => a.role === 'supervisor');
    const ver = j.active.find((a) => a.role === 'verifier');
    assert.ok(sup && ver, `应含 supervisor 与 verifier：${JSON.stringify(j.active)}`);
    for (const item of [sup, ver]) {
      assert.deepEqual(
        Object.keys(item),
        ['project', 'dir', 'role', 'hcTerm', 'address', 'engine', 'lifecycle', 'phase', 'mode', 'startedAt'],
        `活跃项字段集合逐字：${JSON.stringify(Object.keys(item))}`,
      );
    }
    assert.equal(sup.project, 'proj-active');
    assert.equal(sup.dir, projA);
    assert.equal(sup.hcTerm, 't_ps');
    assert.equal(sup.address, 't_ps');
    assert.equal(sup.engine, 'claude');
    assert.equal(sup.lifecycle, 'rotating');
    assert.equal(sup.phase, 'preparing');
    assert.equal(sup.mode, 'auto');
    assert.equal(sup.startedAt, NOW0 - 300_000, 'startedAt 应透传锁内时间戳');
    assert.equal(ver.lifecycle, 'rotating_blocked');
    assert.equal(ver.phase, 'switching');
    assert.equal(ver.engine, 'codex');
  });

  await check('V9 active 无锁项目零 hc get（清空日志后按调用归因）', async () => {
    writeFileSync(HC_LOG, '');
    const r = await httpReq(P1, { path: '/_portal/api/rotate/active', headers: hdrs(P1, driveToken) });
    assert.equal(r.status, 200);
    assert.equal(JSON.parse(r.body).active.length, 2);
    const gets = readText(HC_LOG).split('\n').filter((l) => l.startsWith('get ')).map((l) => l.slice(4).trim());
    assert.deepEqual(
      [...new Set(gets)].sort(),
      ['t_pl', 't_ps', 't_pv'],
      `仅命中锁的角色应触发 hc get（projB/projC 零锁零调用）：${JSON.stringify(gets)}`,
    );
  });

  await check('V10 capabilities panel TCP 优先于快照（mock panel 经 AGENT_PANEL_URL）', async () => {
    const srv2 = await startServer({
      AGENT_PANEL_URL: `http://127.0.0.1:${panelPort}`,
      AGENT_PANEL_DATA_DIR: SNAPSHOT_DIR,
    });
    try {
      const r = await httpReq(srv2.port, { path: '/_init/api/rotate/capabilities', headers: hdrs(srv2.port, driveToken) });
      assert.equal(r.status, 200);
      const j = JSON.parse(r.body);
      assert.deepEqual(j, { ok: true, updatedAt: PANEL_FIXTURE.updatedAt, agents: PANEL_FIXTURE.agents }, `panel 数据应优先于快照：${r.body.slice(0, 200)}`);
      assert.ok(Number(readText(PANEL_HITS_FILE)) >= 1, 'mock panel 应收到请求');
    } finally {
      try { srv2.proc.kill('SIGTERM'); } catch { /* ignore */ }
      CHILD_PROCS.delete(srv2.proc);
      await sleep(300);
      try { srv2.proc.kill('SIGKILL'); } catch { /* 已退 */ }
    }
  });

  // 收尾：先杀服务再交给全局 sweep
  try { srv1.proc.kill('SIGTERM'); } catch { /* ignore */ }
  await sleep(300);
  try { srv1.proc.kill('SIGKILL'); } catch { /* 已退 */ }
  CHILD_PROCS.delete(srv1.proc);
}

// =====================================================================
console.log('==> [5/5] 隐私红线自检');

await check('Z1 隐私红线自检：本测试源码零绝对家目录路径硬编码 / 邮箱仅 example.com 域 / 无真实凭据键', () => {
  const self = readText(fileURLToPath(import.meta.url));
  const homeNeedle = `/home/${'alex'}`; // 运行时拼 needle，避免本文件自身字面出现该绝对路径
  assert.ok(!self.includes(homeNeedle), '严禁家目录绝对路径硬编码（一律 mkdtemp + HOME 注入）');
  const emails = self.match(/[A-Za-z0-9._%+-]+@[A-Za-z0-9.-]+\.[A-Za-z]{2,}/g) ?? [];
  for (const e of emails) assert.ok(e.endsWith('example.com'), `夹具邮箱仅允许 example.com 域（实得 ${e}）`);
  for (const k of ['access_token', 'refresh_token', 'ANTHROPIC_API_KEY=sk-']) {
    assert.ok(!self.includes(`${k}='`) || !self.includes('sk-'), `不得内嵌真实凭据值：${k}`);
  }
});

// ---------------- 收尾：全量进程收割 + 汇总横幅 ----------------

sweepLeftovers();
await sleep(200);
sweepLeftovers();

const total = passed + failures.length;
console.log('');
if (failures.length > 0) {
  console.log(`STAGE_042_TESTS_FAILED：失败 ${failures.length} / 共 ${total}`);
  for (const f of failures) console.log(`  ✗ ${f}`);
  try { rmSync(RUN, { recursive: true, force: true }); } catch { console.log(`（失败现场保留：${RUN}）`); }
  process.exit(1);
}
try {
  rmSync(RUN, { recursive: true, force: true });
} catch {
  console.log(`（提示：运行目录清理失败，保留现场：${RUN}）`);
}
console.log(`✓ STAGE_042_TESTS_ALL_GREEN：共 ${total} 项全部通过（隔离目录 ${RUN} 已清理，零残留进程）`);
