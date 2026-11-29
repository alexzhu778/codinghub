#!/usr/bin/env node
/**
 * 阶段 021（D-014）综合自动化测试（契约 S6 / 验收标准第 2 条）：
 * - S1: rotate-config.mjs 全局配置读写/重置/环境变量覆盖/原子写/越界钳制/严格类型拒绝
 * - S2: engines.mjs measureSessionStorage 五引擎返回形状与只读性；rotate.mjs 纯函数（锁三态/死锁判据/
 *       质检/清洗归档/YAML 拼装/权限真值表/信箱 FIFO/会话参数剥离）；rotate.mjs CLI 全流程
 *       （--prepare/--exec 质检打回/--exec --inline 与 detached 手术/YAML 漂移头/LATEST 原子替换/
 *       隔离 run-session.sh 与 roster 第 4 列回写且隔离目录不改名/--complete 接棒门禁/--force 硬兜底/
 *       --cancel/--hard-fallback 宿主限制/CLI 权限矩阵/用法退出码）
 * - S3: protocol.mjs rotate_warn/rotate_blocked 模板逐字；send.mjs 0 秒 .inbox 入队/FIFO/--wait 超时转队列/
 *       --bypass-rotate-queue 生效范围；revive.mjs rotating 拒止与 rotating_blocked 放行保标签；
 *       watchdog.mjs 体积警示/冷却/3 分钟超时同壳复活×2→rotating_blocked/force 硬切/死锁保护/停手/
 *       恢复解除与遗留 .inbox 补发
 * - S5: server.mjs /_init/api/rotate/* 鉴权(401)/同源 CSRF(403)/只读 watch(403)/settings 读写重置/
 *       trigger 非法入参 400 与白名单外 403/auto·cancel 真实结果/force 立即返回/成员新生态三字段/
 *       steer zcode·pi→esc/阻塞告警识别与自动解除
 * - 终验返工回归（第 1 轮终验 stage_reject 三项）：S 模式宿主机/面板 trigger 权限（宿主一律 human）、
 *       S 模式 agent 终端内 force/cancel 仍拒 4、S 模式 watchdog rotate_warn/rotate_retry 经 hc send
 *       直投代理 PTY（正文与 buildProtocolMessage.signed 全等）而 rotate_blocked 仅写账本、
 *       非隔离 + 空 fgArgv 时 roster.fullAccess 透传 standard/fullAccess 启动模板档位
 *
 * 隔离红线（I-027）：全程 mkdtemp 隔离目录 + 假 hc（HC_BIN 注入）；起临时 server.mjs 显式传入
 * 临时 HOME / 随机 INITIALIZER_PORT（绝不为 7320）/ INITIALIZER_ALLOWED_ROOTS / 临时
 * CODINGHUB_AUTH_FILE·DEVICES_FILE·PROJECTS_FILE·BACKUP_DIR·ROTATE_SETTINGS_FILE /
 * AGENT_PANEL_MANAGED=0 / AGENT_PANEL_UNIX_SOCKET（临时路径）/ CODINGHUB_PANEL_AUTOSTART=0。
 * 所有脚本调用显式 --project-root <临时根>；所有子进程（detached rotate 手术进程、force 子进程、
 * 假引擎 sleep）在 finally 全部收割；时钟与等待全部经环境变量注入。
 */
import assert from 'node:assert/strict';
import { spawn, spawnSync } from 'node:child_process';
import {
  chmodSync,
  existsSync,
  mkdirSync,
  mkdtempSync,
  readFileSync,
  readdirSync,
  readlinkSync,
  renameSync,
  rmSync,
  statSync,
  symlinkSync,
  writeFileSync,
} from 'node:fs';
import http from 'node:http';
import { tmpdir } from 'node:os';
import { dirname, join } from 'node:path';
import { pathToFileURL, fileURLToPath } from 'node:url';
import { createHash } from 'node:crypto';

const HERE = dirname(fileURLToPath(import.meta.url)); // repo/initializer
const REPO_ROOT = dirname(HERE); // repo/
const SCRIPTS = join(REPO_ROOT, 'scripts');
const ROTATE_MJS = join(SCRIPTS, 'rotate.mjs');
const ENGINES_MJS = join(SCRIPTS, 'engines.mjs');
const ROTATE_CONFIG_MJS = join(SCRIPTS, 'rotate-config.mjs');
const PROTOCOL_MJS = join(SCRIPTS, 'protocol.mjs');
const SEND_MJS = join(SCRIPTS, 'send.mjs');
const REVIVE_MJS = join(SCRIPTS, 'revive.mjs');
const WATCHDOG_MJS = join(SCRIPTS, 'watchdog.mjs');
const SERVER_MJS = join(HERE, 'src', 'server.mjs');

const RUN = mkdtempSync(join(tmpdir(), 'codinghub-s021-test-'));
const HOME_SHARED = join(RUN, 'home-shared');
mkdirSync(HOME_SHARED, { recursive: true });
// 必须先于任何 repo 模块 import：hc.mjs 在 import 时刻固化 CLEAN_ENV.HOME（假 hc 状态键），
// engines.mjs 的 expandTilde 每次读 homedir()（POSIX 取 $HOME）。全进程 HOME 收口进运行目录，
// 绝不读宿主真实会话库。
process.env.HOME = HOME_SHARED;
process.env.CODINGHUB_ROTATE_SETTINGS_FILE = join(RUN, 'rotate-settings-inproc.json');

const {
  DEFAULT_ROTATE_SETTINGS,
  getRotateSettingsPath,
  readRotateSettings,
  writeRotateSettings,
  resetRotateSettings,
} = await import(pathToFileURL(ROTATE_CONFIG_MJS).href);
const { measureSessionStorage } = await import(pathToFileURL(ENGINES_MJS).href);
const rotate = await import(pathToFileURL(ROTATE_MJS).href);
const { buildProtocolMessage } = await import(pathToFileURL(PROTOCOL_MJS).href);

// ---------------- 基础设施 ----------------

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
function writeState(file, obj) {
  // 运行器侧原子写（同目录 tmp + rename），与假 hc 的原子落盘对齐，杜绝半截 JSON 竞态
  const tmp = `${file}.tmp-${process.pid}-${Date.now()}-${Math.random().toString(16).slice(2)}`;
  writeFileSync(tmp, JSON.stringify(obj));
  renameSync(tmp, file);
}

function writeSettings(file, patch = {}) {
  const full = {
    warnEnabled: true,
    agyDbMb: 50,
    agyJsonlMb: 8,
    jsonlMb: 16,
    zcodeRssMb: 2000,
    warnCooldownMin: 60,
    prepareTimeoutMin: 3,
    maxPrepareRetries: 2,
    switchDeadlockMin: 5,
    ...patch,
  };
  mkdirSync(dirname(file), { recursive: true });
  writeFileSync(file, JSON.stringify(full));
  return full;
}

function runScript(script, args, env, timeout = 120_000) {
  const childEnv = { ...env };
  delete childEnv.__CWD__;
  if (!env.HC_TERMINAL_ID) delete childEnv.HC_TERMINAL_ID; // 显式传入即模拟 hc 终端内代理
  return spawnSync(process.execPath, [script, ...args], {
    encoding: 'utf8',
    timeout,
    env: childEnv,
    cwd: env.__CWD__ || RUN,
  });
}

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

// ---------------- 进程收割（finally 全量兜底） ----------------

const CHILD_PROCS = new Set();
const PIDS_LOGS = []; // 假 hc 引擎（真实 sleep 进程）pid 日志

function pidAlive(pid) {
  try { process.kill(Number(pid), 0); return true; } catch (e) { return e.code === 'EPERM'; }
}

function listProcCmdlines() {
  const out = [];
  let entries = [];
  try { entries = readdirSync('/proc'); } catch { return out; }
  for (const d of entries) {
    if (!/^\d+$/.test(d)) continue;
    try {
      const cmd = readFileSync(join('/proc', d, 'cmdline'), 'utf8').replace(/\0/g, ' ').trim();
      out.push({ pid: Number(d), cmd });
    } catch { /* 已退出 */ }
  }
  return out;
}

/** 杀掉本测试拉起的所有残留：假引擎 sleep、detached rotate 手术进程、watchdog tick 子进程、临时 server。 */
function sweepLeftovers() {
  for (const log of PIDS_LOGS) {
    let text = '';
    try { text = readText(log); } catch { /* 无 */ }
    for (const m of text.matchAll(/ENGINE (\d+)/g)) {
      const pid = Number(m[1]);
      if (!pidAlive(pid)) continue;
      let cmd = '';
      try { cmd = readFileSync(join('/proc', String(pid), 'cmdline'), 'utf8').replace(/\0/g, ' ').trim(); } catch { continue; }
      if (/^sleep \d+$/.test(cmd)) { try { process.kill(pid, 'SIGKILL'); } catch { /* 已退 */ } }
    }
  }
  for (const { pid, cmd } of listProcCmdlines()) {
    if (!cmd.includes(RUN)) continue;
    if (cmd.includes('rotate.mjs') || cmd.includes('watchdog.mjs') || cmd.includes('fake-hc.cjs') || cmd.includes('server.mjs')) {
      try { process.kill(pid, 'SIGKILL'); } catch { /* 已退 */ }
    }
  }
  for (const child of CHILD_PROCS) {
    try { child.kill('SIGKILL'); } catch { /* 已退 */ }
  }
}

/** 等待匹配 filter 的进程全部退场（供 detached 手术路径断言零遗留）。 */
async function waitNoProcess(filter, timeoutMs = 25_000) {
  const deadline = Date.now() + timeoutMs;
  let leftover = [];
  for (;;) {
    leftover = listProcCmdlines().filter((p) => filter(p.cmd));
    if (leftover.length === 0 || Date.now() >= deadline) break;
    await sleep(250);
  }
  return leftover;
}

// ---------------- 假 hc（wx 抢锁串行 + 原子 rename 落盘 + 解析失败重试不回写空态） ----------------

let pidCursor = 0;
function nextPid() {
  if (!pidCursor) {
    let last = 400_000;
    try { last = Number(readFileSync('/proc/sys/kernel/ns_last_pid', 'utf8').trim()) || last; } catch { /* 只读失败回退 */ }
    pidCursor = last + 5000 + Math.floor(Math.random() * 2000);
  }
  let p = pidCursor;
  while (existsSync(join('/proc', String(p)))) p += 1;
  pidCursor = p + 1;
  return p;
}

function writeFakeHc(dir, cfg) {
  const p = join(dir, 'fake-hc.cjs');
  const code = `#!/usr/bin/env node
'use strict';
// 阶段 021 综合测试假 hc：状态机 + wx 抢锁串行 + 同目录 tmp+rename 原子落盘 + 解析失败重试绝不回写空态
// （S3 夹具竞态教训）；引擎前台用真实 sleep 进程模拟（可被真实信号杀死；pid 记入 PIDS 日志供收割）。
const fs = require('node:fs');
const { spawn } = require('node:child_process');
const STATE = ${JSON.stringify(cfg.statePath)};
const LOG = ${JSON.stringify(cfg.logPath)};
const PIDS = ${JSON.stringify(cfg.pidsPath)};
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
function spawnEngine() {
  const c = spawn('sleep', ['600'], { detached: true, stdio: 'ignore' });
  c.unref();
  try { fs.appendFileSync(PIDS, 'ENGINE ' + c.pid + '\\n'); } catch { /* 收割日志尽力而为 */ }
  return c.pid;
}
function save(s) {
  const tmp = STATE + '.tmp-' + process.pid + '-' + Date.now() + '-' + Math.random().toString(16).slice(2);
  fs.writeFileSync(tmp, JSON.stringify(s));
  fs.renameSync(tmp, STATE);
}
function initTerminals() {
  const s = { terminals: {}, log: [], sendCount: {} };
  for (const name of Object.keys(CFG.terminals)) {
    const spec = CFG.terminals[name];
    const main = spec.realMain ? spawnEngine() : spec.pid;
    const fg = spec.engineArgv ? spawnEngine() : (spec.fgPidFix || spec.pid);
    s.terminals[name] = {
      address: name, name, state: spec.state || 'live', pid: main, fgPid: fg,
      fgArgv: spec.engineArgv || spec.fgArgv || ['bash'],
      labels: Object.assign({}, spec.labels || {}), cwd: spec.cwd || CFG.cwd,
      agent: spec.agent || '', status: spec.status || { state: 'idle', msg: '' }, statusMs: 1000,
    };
  }
  return s;
}
function load() {
  for (let i = 0; i < 50; i++) {
    if (!fs.existsSync(STATE)) { const s = initTerminals(); save(s); return s; }
    try {
      const s = JSON.parse(fs.readFileSync(STATE, 'utf8'));
      if (s && s.terminals && Array.isArray(s.log)) return s;
    } catch { /* 对端 rename 前的瞬时窗口，重读 */ }
    sleepMs(20);
  }
  console.error('hc-fake: state unparseable after retries, abort WITHOUT overwrite');
  process.exit(3);
}
function rawOf(t) {
  return { address: t.address, name: t.name, state: t.state, pid: t.pid, foreground: { pid: t.fgPid, argv: t.fgArgv }, labels: t.labels, cwd: t.cwd, agent: t.agent, status: t.status, status_ms: t.statusMs };
}
acquire();
let exitCode = 0;
try {
  const args = process.argv.slice(2);
  const cmd = args[0] || '';
  const s = load();
  const t = s.terminals[args[1]] || null;
  const log = (line) => { s.log.push(line); try { fs.appendFileSync(LOG, line + '\\n'); } catch { /* 尽力而为 */ } };
  if (cmd === 'get') {
    if (CFG.getFail.indexOf(args[1]) >= 0) { console.error('terminal not found'); exitCode = 1; }
    else if (t) console.log(JSON.stringify(rawOf(t)));
    else console.log(JSON.stringify({ address: args[1], name: args[1], state: 'live', pid: CFG.ghostPid, foreground: { pid: null, argv: [] }, labels: {}, cwd: CFG.cwd, agent: '', status: null, status_ms: null }));
  } else if (cmd === 'ls') {
    console.log(JSON.stringify({ terminals: Object.values(s.terminals).map(rawOf) }));
  } else if (cmd === 'label') {
    for (const kv of args.slice(2)) {
      const i = kv.indexOf('=');
      const k = i >= 0 ? kv.slice(0, i) : kv;
      const v = i >= 0 ? kv.slice(i + 1) : '';
      if (t) { if (v === '') delete t.labels[k]; else t.labels[k] = v; }
      log('label ' + args[1] + ' ' + kv);
    }
  } else if (cmd === 'send') {
    const rest = args.slice(1).filter((a) => a !== '--wait' && a !== '--json');
    const term = rest[0];
    const text = rest.slice(1).join(' ');
    log('send ' + term + ' :: ' + text);
    s.sendCount[term] = (s.sendCount[term] || 0) + 1;
    try { fs.writeFileSync(STATE + '.send-' + term + '-' + s.sendCount[term] + '.txt', text); } catch { /* 尽力而为 */ }
    const tt = s.terminals[term] || null;
    if (tt && text.indexOf(CFG.launchNeedle) >= 0) {
      if (tt.fgPid && Number(tt.fgPid) !== Number(tt.pid)) { try { process.kill(Number(tt.fgPid), 'SIGKILL'); } catch { /* 已退 */ } }
      tt.fgPid = spawnEngine();
      tt.fgArgv = CFG.newArgv.slice();
    }
  } else if (cmd === 'keys') {
    log('keys ' + args.slice(1).join(' '));
  } else if (cmd === 'interrupt') {
    if (t && t.fgPid && Number(t.fgPid) !== Number(t.pid)) { try { process.kill(Number(t.fgPid), 'SIGKILL'); } catch { /* 已退 */ } }
    if (t) { t.fgPid = t.pid; t.fgArgv = CFG.weirdShell ? ['/opt/custom-weird-shell', '--login'] : ['/bin/bash']; }
    log('interrupt ' + args[1]);
  } else if (cmd === 'read') {
    console.log(JSON.stringify({ text: '' }));
  } else if (cmd === 'run') {
    const a = args.slice(1);
    let name = null; let cwd = null; const labels = {};
    for (let i = 0; i < a.length; i++) {
      if (a[i] === '--name') name = a[++i];
      else if (a[i] === '--cwd') cwd = a[++i];
      else if (a[i] === '--label') { const kv = a[++i]; const eq = kv.indexOf('='); if (eq >= 0) labels[kv.slice(0, eq)] = kv.slice(eq + 1); }
    }
    log('run --name ' + name + ' cwd=' + cwd + ' labels=' + JSON.stringify(labels));
    s.terminals[name] = { address: name, name, state: 'live', pid: CFG.runPid, fgPid: CFG.runPid, fgArgv: ['bash'], labels: labels, cwd: cwd || CFG.cwd, agent: '', status: { state: 'idle', msg: '' }, statusMs: 1000 };
  } else if (cmd === 'kill' || cmd === 'rm') {
    log(cmd + ' ' + args[1]);
    if (t) delete s.terminals[t.name];
  }
  save(s);
} finally {
  release();
}
process.exit(exitCode);
`;
  writeFileSync(p, code);
  chmodSync(p, 0o755);
  return p;
}

// ---------------- 场景脚手架 ----------------

const OLDID = '11111111-2222-3333-4444-555555555555';
const NEWID = 'aaaaaaaa-bbbb-cccc-dddd-eeeeeeeeeeee';
const POLL_ENV = {
  ROTATE_POLL_MS: '40',
  ROTATE_STOP_TIMEOUT_MS: '4000',
  ROTATE_ENGINE_WAIT_MS: '5000',
  ROTATE_NEWID_TIMEOUT_MS: '9000',
};
const BIG_TOOL = 'X'.repeat(5000);
const LONG_ANSWER = '分析结论：' + '。'.repeat(2000);
const VALID_PENDING = [
  '## 目标与精确断点',
  '正在完成阶段 021 综合测试；断点：S6 全量回归进行到一半。',
  '## 口头偏好',
  '提交信息用中文，回复先结论后细节。',
  '## 已改文件与验证现状',
  'repo/initializer/test-stage021.mjs 已过 node --check；其余阶段成果勿动。',
  '## 死胡同与被否方案',
  '曾考虑在测试里改实现凑通过，被否（契约红线：只许如实上报）。',
  '## 未决问题与硬护栏',
  '硬护栏：严禁触碰真实终端与宿主机配置；严禁向非本测试拉起的进程发信号。',
].join('\n');

function rosterFile(dir, rows, mode = 'M', fullAccess = true) {
  return [
    `mode: ${mode}`,
    `full_access: ${fullAccess ? 'true' : 'false'}`,
    '| 职位 | 引擎 | hc终端 | 原生会话id | 主目录 | space | 状态 | 备注 |',
    '|---|---|---|---|---|---|---|---|',
    '| human | — | — | — | — | — | — | 决策者 |',
    ...rows,
    '',
  ].join('\n');
}

/**
 * 伪造项目根 + roster + 伪 HOME（含 claude 旧 transcript）+ 隔离实例 + 假 hc。
 * 全部落在 RUN 内；env 一律显式注入 HOME/HC_BIN/CODINGHUB_ROTATE_SETTINGS_FILE/计时旋钮。
 */
function makeScenario(name, opts = {}) {
  const {
    mode = 'M',
    git = false,
    isolated = true,
    weird = false,
    settings = {},
    engine = 'claude',
    oldId = OLDID,
    supervisorLabels = {},
    supervisorState = 'live',
    supervisorFgPidFix = null,
    supervisorFgArgv = null,
    newId = NEWID,
    fullAccess = true,
    launchNeedle = 'run-session.sh',
  } = opts;
  const dir = join(RUN, name);
  mkdirSync(join(dir, 'ledger'), { recursive: true });
  mkdirSync(join(dir, 'work', 'status'), { recursive: true });
  const instLabels = isolated
    ? { 'agent_panel.instance_dir': join(dir, 'instance'), 'agent_panel.session_id': oldId }
    : {};
  const rows = mode === 'M'
    ? [
        `| leader | claude | t-lead | id-lead-old | ${dir} | sp1 | 🟢 |  |`,
        `| supervisor | ${engine} | t-sup | ${oldId} | ${dir} | sp1 | 🟢 |  |`,
        `| verifier | claude | t-ver | id-ver-old | ${dir} | sp1 | 🟢 |  |`,
      ]
    : [`| agent | ${engine} | t-agent | ${oldId} | ${dir} | sp1 | 🟢 |  |`];
  writeFileSync(join(dir, 'ledger', 'roster.md'), rosterFile(dir, rows, mode, fullAccess));
  if (git) {
    spawnSync('git', ['--no-optional-locks', '-C', dir, 'init', '-b', 'main'], { encoding: 'utf8' });
    spawnSync('git', ['--no-optional-locks', '-C', dir, 'config', 'user.email', 's6@example.invalid'], { encoding: 'utf8' });
    spawnSync('git', ['--no-optional-locks', '-C', dir, 'config', 'user.name', 'stage021-tester'], { encoding: 'utf8' });
    writeFileSync(join(dir, 'seed.txt'), 'seed\n');
    spawnSync('git', ['--no-optional-locks', '-C', dir, 'add', '.'], { encoding: 'utf8' });
    spawnSync('git', ['--no-optional-locks', '-C', dir, 'commit', '-m', 'seed'], { encoding: 'utf8' });
    writeFileSync(join(dir, 'rotated.txt'), 'dirty\n'); // 未提交漂移（YAML 漂移锚点断言用）
  }
  const fakeHome = join(dir, 'home');
  mkdirSync(join(fakeHome, '.claude', 'projects', 'p1'), { recursive: true });
  if (engine === 'claude') {
    writeFileSync(join(fakeHome, '.claude', 'projects', 'p1', `${oldId}.jsonl`), [
      JSON.stringify({ type: 'user', message: { role: 'user', content: '请帮我修复登录 bug' }, cwd: dir }),
      JSON.stringify({ type: 'assistant', message: { role: 'assistant', content: [{ type: 'text', text: LONG_ANSWER }] } }),
      JSON.stringify({ type: 'user', message: { role: 'user', content: [{ type: 'tool_result', content: BIG_TOOL }] } }),
    ].join('\n') + '\n');
  }
  const instanceDir = join(dir, 'instance');
  mkdirSync(instanceDir, { recursive: true });
  writeFileSync(join(instanceDir, 'run-session.sh'), [
    '#!/usr/bin/env bash',
    'unset ANTHROPIC_API_KEY ANTHROPIC_AUTH_TOKEN',
    `export CLAUDE_CONFIG_DIR='${instanceDir}/claude'`,
    `export FAKE_ISOLATION_TOKEN='iso-secret-token'`,
    `cd ${dir} || exit 1`,
    `exec claude --dangerously-skip-permissions --resume ${oldId}`,
    '',
  ].join('\n'));
  const statePath = join(dir, 'fake-hc-state.json');
  const logPath = join(dir, 'fake-hc.log');
  const pidsPath = join(dir, 'fake-hc-pids.log');
  const supervisorTerm = {
    pid: nextPid(),
    engineArgv: supervisorFgPidFix ? undefined : (supervisorFgArgv ?? ['claude', '--dangerously-skip-permissions', '--resume', oldId]),
    fgArgv: supervisorFgPidFix ? (supervisorFgArgv ?? ['claude', '--dangerously-skip-permissions', '--resume', oldId]) : undefined,
    fgPidFix: supervisorFgPidFix || undefined,
    labels: { ...instLabels, ...supervisorLabels },
    state: supervisorState,
    realMain: weird,
  };
  const terminals = mode === 'M'
    ? {
        't-lead': { pid: nextPid(), engineArgv: ['claude', '--resume', 'id-lead-old'], labels: {} },
        't-sup': supervisorTerm,
        't-ver': { pid: nextPid(), engineArgv: ['claude', '--resume', 'id-ver-old'], labels: {} },
      }
    : { 't-agent': supervisorTerm };
  const fakeHc = writeFakeHc(dir, {
    statePath,
    logPath,
    pidsPath,
    embed: {
      cwd: dir,
      newArgv: ['claude', '--dangerously-skip-permissions', '--resume', newId],
      launchNeedle,
      ghostPid: nextPid(),
      runPid: nextPid(),
      getFail: [],
      weirdShell: weird,
      terminals,
    },
  });
  PIDS_LOGS.push(pidsPath);
  const settingsFile = join(dir, 'rotate-settings.json');
  writeSettings(settingsFile, settings);
  const role = mode === 'M' ? 'supervisor' : 'agent';
  const env = {
    HOME: fakeHome,
    PATH: process.env.PATH,
    HC_BIN: fakeHc,
    CODINGHUB_ROTATE_SETTINGS_FILE: settingsFile,
    REVIVE_STARTUP_POLLS: '2',
    REVIVE_STARTUP_POLL_MS: '20',
    ...POLL_ENV,
    __CWD__: dir,
  };
  const handoffDir = join(dir, 'work', 'handoffs', role);
  return {
    name, dir, env, fakeHc, statePath, logPath, pidsPath, fakeHome, instanceDir,
    settingsFile, handoffDir, role,
    lockPath: join(handoffDir, '.rotate.lock'),
    inboxDir: join(handoffDir, '.inbox'),
    ledgerPath: join(dir, 'work', 'status', 'watchdog.md'),
    ledgerPathS: join(dir, 'work', 'runtime', 'watchdog.md'), // S 模式账本（watchdog IS_S_MODE → runtime）
    rosterPath: join(dir, 'ledger', 'roster.md'),
  };
}

const readStateFile = (sc) => JSON.parse(readText(sc.statePath));
const readLog = (sc) => { try { return readText(sc.logPath); } catch { return ''; } };
const ledgerEvents = (sc, path = sc.ledgerPath) => (existsSync(path) ? readText(path).split('\n').filter((l) => l.startsWith('| 2')) : []);
function ledgerMachine(sc, path = sc.ledgerPath) {
  if (!existsSync(path)) return {};
  const m = /<!-- machine\n([\s\S]*?)\n-->/.exec(readText(path));
  try { return JSON.parse(m?.[1] ?? '{}'); } catch { return {}; }
}
const rotateCli = (args, env, extraEnv = {}) => runScript(ROTATE_MJS, args, { ...env, ...extraEnv });
const warmupState = (sc) => spawnSync(sc.fakeHc, ['ls'], { encoding: 'utf8' });

// =====================================================================
console.log('==> [1/9] S1 全局配置：默认值 / 环境变量覆盖 / 读写 / 钳制 / 严格类型拒绝 / 重置');
{
  const settingsFile = join(RUN, 's1', 'rotate-settings.json');
  process.env.CODINGHUB_ROTATE_SETTINGS_FILE = settingsFile;

  await check('A1 DEFAULT_ROTATE_SETTINGS 键集与契约逐键一致', () => {
    assert.deepEqual(Object.keys(DEFAULT_ROTATE_SETTINGS).sort(), [
      'agyDbMb', 'agyJsonlMb', 'jsonlMb', 'maxPrepareRetries', 'prepareTimeoutMin',
      'switchDeadlockMin', 'warnCooldownMin', 'warnEnabled', 'zcodeRssMb',
    ]);
    assert.deepEqual({ ...DEFAULT_ROTATE_SETTINGS }, {
      warnEnabled: true, agyDbMb: 50, agyJsonlMb: 8, jsonlMb: 16, zcodeRssMb: 2000,
      warnCooldownMin: 60, prepareTimeoutMin: 3, maxPrepareRetries: 2, switchDeadlockMin: 5,
    });
  });
  await check('A2 CODINGHUB_ROTATE_SETTINGS_FILE 覆盖路径生效', () => {
    assert.equal(getRotateSettingsPath(), settingsFile);
  });
  await check('A3 未覆盖时默认路径 = $HOME/.config/codinghub/rotate-settings.json', () => {
    const saved = process.env.CODINGHUB_ROTATE_SETTINGS_FILE;
    delete process.env.CODINGHUB_ROTATE_SETTINGS_FILE;
    try {
      assert.equal(getRotateSettingsPath(), join(HOME_SHARED, '.config', 'codinghub', 'rotate-settings.json'));
    } finally {
      process.env.CODINGHUB_ROTATE_SETTINGS_FILE = saved;
    }
  });
  await check('A4 缺文件读回默认值', () => {
    assert.deepEqual(readRotateSettings(), { ...DEFAULT_ROTATE_SETTINGS });
  });
  await check('A5 writeRotateSettings patch 合并 + 落盘 + 返回完整配置', () => {
    const r = writeRotateSettings({ agyDbMb: 66, warnEnabled: false });
    assert.equal(r.agyDbMb, 66);
    assert.equal(r.warnEnabled, false);
    assert.equal(r.jsonlMb, 16, '未触碰键保持默认');
    const onDisk = readJson(settingsFile);
    assert.equal(onDisk.agyDbMb, 66);
    assert.equal(onDisk.warnEnabled, false);
  });
  await check('A6 越界数值钳制到上下限', () => {
    const r = writeRotateSettings({ prepareTimeoutMin: 0, maxPrepareRetries: -3, agyDbMb: 1e9, zcodeRssMb: 1 });
    assert.equal(r.prepareTimeoutMin, 1);
    assert.equal(r.maxPrepareRetries, 0);
    assert.equal(r.agyDbMb, 4096);
    assert.equal(r.zcodeRssMb, 128);
  });
  await check('A7 严格类型门：非法 patch 一律拒绝且文件字节不变', () => {
    const before = readText(settingsFile);
    const badPatches = [
      [{ agyDbMb: '50' }, '数值键传字符串'],
      [{ agyJsonlMb: null }, '数值键传 null'],
      [{ jsonlMb: true }, '数值键传布尔'],
      [{ nope: 1 }, '未知键'],
      [{ warnEnabled: 'yes' }, 'warnEnabled 非布尔'],
      [[1, 2], 'patch 为数组'],
      ['x', 'patch 为字符串'],
    ];
    for (const [patch, why] of badPatches) {
      assert.throws(() => writeRotateSettings(patch), () => true, `应拒绝：${why}`);
      assert.equal(readText(settingsFile), before, `拒绝后文件字节不变（${why}）`);
    }
  });
  await check('A8 resetRotateSettings 恢复默认并落盘', () => {
    const r = resetRotateSettings();
    assert.deepEqual(r, { ...DEFAULT_ROTATE_SETTINGS });
    assert.deepEqual(readJson(settingsFile), { ...DEFAULT_ROTATE_SETTINGS });
  });
  await check('A9 坏 JSON 读回默认（fail-safe 不抛错）', () => {
    writeFileSync(settingsFile, '{ not json');
    assert.deepEqual(readRotateSettings(), { ...DEFAULT_ROTATE_SETTINGS });
  });
  await check('A10 读取侧消毒：坏值/缺键静默回落与钳制', () => {
    writeFileSync(settingsFile, JSON.stringify({ agyDbMb: 'xxx', jsonlMb: 99999, warnEnabled: 'bad', zcodeRssMb: 300 }));
    const r = readRotateSettings();
    assert.equal(r.agyDbMb, 50, '坏值回落默认');
    assert.equal(r.jsonlMb, 4096, '越界钳制');
    assert.equal(r.warnEnabled, true, '坏布尔回落默认');
    assert.equal(r.zcodeRssMb, 300, '合法值保留');
  });
}

// =====================================================================
console.log('==> [2/9] S2-a measureSessionStorage：五引擎返回形状与只读性');
{
  const M = 1024 * 1024;
  const K = 1024;
  const AGY_ID = '54b4c77b-1111-4222-8333-aaaa11112222';
  const AGY_ID2 = '54b4c77b-1111-4222-8333-bbbb11112222';
  const CLAUDE_ID = '9f1c2a3b-0001-4002-8003-000000000001';
  const CODEX_ID = '0e2d3c4b-0002-4003-8004-000000000002';
  const PI_ID = '1a3b4c5d-0003-4004-8005-000000000003';
  const MISSING_ID = 'ffff0000-0000-4000-8000-00000000ffff';
  const fakeProc = join(HOME_SHARED, 's2-fake-proc');
  const agyRoot = join(HOME_SHARED, '.gemini', 'antigravity-cli');
  const put = (d, n, bytes) => { mkdirSync(d, { recursive: true }); writeFileSync(join(d, n), bytes); };

  put(join(agyRoot, 'conversations'), `${AGY_ID}.db`, Buffer.alloc(2 * M, 7));
  put(join(agyRoot, 'conversations'), `${AGY_ID}.db-wal`, Buffer.alloc(1 * M, 8));
  put(join(agyRoot, 'brain', AGY_ID, '.system_generated', 'logs'), 'transcript_full.jsonl', Buffer.alloc(512 * K, 9));
  mkdirSync(join(agyRoot, 'presence'), { recursive: true });
  put(join(agyRoot, 'presence'), `${AGY_ID}.lock`, Buffer.from('lk'));
  put(join(HOME_SHARED, '.claude', 'projects', '-s021-s2'), `${CLAUDE_ID}.jsonl`, Buffer.alloc(3 * M, 1));
  put(join(HOME_SHARED, '.codex', 'sessions', '2026', '11', '25'), `rollout-2026-11-25T10-00-00-${CODEX_ID}.jsonl`, Buffer.alloc(2 * M, 2));
  put(join(HOME_SHARED, '.pi', 'agent', 'sessions', '--s021-s2--'), `2026-11-25T10-00-00_${PI_ID}.jsonl`, Buffer.alloc(1 * M, 3));
  const instClaude = join(HOME_SHARED, 's2-inst-claude');
  put(join(instClaude, 'projects', '-iso-proj'), `${CLAUDE_ID}.jsonl`, Buffer.alloc(4 * M, 6));
  const instRoot = join(HOME_SHARED, 's2-inst-agy', '.gemini', 'antigravity-cli');
  put(join(instRoot, 'presence'), `${AGY_ID2}.lock`, Buffer.from('lk2'));
  put(join(instRoot, 'conversations'), `${AGY_ID2}.db`, Buffer.alloc(768 * K, 4));
  put(join(instRoot, 'brain', AGY_ID2, '.system_generated', 'logs'), 'transcript_full.jsonl', Buffer.alloc(256 * K, 5));

  const fakeProcDir = (pid, { statusKb, environ, fds }) => {
    const pdir = join(fakeProc, String(pid));
    mkdirSync(join(pdir, 'fd'), { recursive: true });
    writeFileSync(join(pdir, 'stat'), `${pid} (agy) S 1 ${pid} ${pid} 0 -1 4194560 0 0 0 0 0 0 0 0 0 0 0 0 0 0 0 0 0 0 0 0 0 0 0 0 0 0 0 0 0 0 0 0 0 0\n`);
    if (statusKb) writeFileSync(join(pdir, 'status'), `Name:\tagy\nVmRSS:\t${statusKb} kB\n`);
    if (environ) writeFileSync(join(pdir, 'environ'), environ);
    for (const [fd, target] of Object.entries(fds || {})) symlinkSync(target, join(pdir, 'fd', fd));
  };
  const lockHome = join(agyRoot, 'presence', `${AGY_ID}.lock`);
  const lockInst = join(instRoot, 'presence', `${AGY_ID2}.lock`);
  fakeProcDir(4242, { statusKb: 204800, environ: Buffer.from(`PATH=/usr/bin\0CLAUDE_CONFIG_DIR=${instClaude}\0`), fds: { 3: lockHome } });
  fakeProcDir(4243, { fds: { 3: lockInst } });

  function snapshot(root) {
    const out = new Map();
    const visit = (d) => {
      let es; try { es = readdirSync(d, { withFileTypes: true }); } catch { return; }
      for (const e of es) {
        const full = join(d, e.name);
        if (e.isDirectory()) { out.set(full, 'dir'); visit(full); }
        else if (e.isSymbolicLink()) out.set(full, `link:${readlinkSync(full)}`);
        else out.set(full, `file:${statSync(full).size}`);
      }
    };
    visit(root);
    return out;
  }
  const before = snapshot(HOME_SHARED);

  await check('B1 agy：dbBytes 含 -wal 累计 + jsonl + displayLabel「x MB / DB y MB」', () => {
    const r = measureSessionStorage('agy', { nativeId: AGY_ID, fgPid: 4242, procRoot: fakeProc });
    assert.equal(r.dbBytes, 3 * M);
    assert.equal(r.jsonlBytes, 512 * K);
    assert.equal(r.dbPath, join(agyRoot, 'conversations', `${AGY_ID}.db`));
    assert.equal(r.jsonlPath, join(agyRoot, 'brain', AGY_ID, '.system_generated', 'logs', 'transcript_full.jsonl'));
    assert.equal(r.displayLabel, `0.5 MB / DB ${(3 * M / M).toFixed(1)} MB`);
  });
  await check('B2 agy 隔离实例：fd 锁推导实例根', () => {
    const r = measureSessionStorage('agy', { nativeId: AGY_ID2, fgPid: 4243, procRoot: fakeProc });
    assert.equal(r.dbBytes, 768 * K);
    assert.equal(r.dbPath, join(instRoot, 'conversations', `${AGY_ID2}.db`));
    assert.equal(r.jsonlPath, join(instRoot, 'brain', AGY_ID2, '.system_generated', 'logs', 'transcript_full.jsonl'));
  });
  await check('B3 claude：宿主 projects 命中 + CLAUDE_CONFIG_DIR 隔离实例优先 + 缺失全 null', () => {
    const r = measureSessionStorage('claude', { nativeId: CLAUDE_ID });
    assert.equal(r.jsonlBytes, 3 * M);
    assert.equal(r.jsonlPath, join(HOME_SHARED, '.claude', 'projects', '-s021-s2', `${CLAUDE_ID}.jsonl`));
    assert.equal(r.displayLabel, '3.0 MB');
    assert.deepEqual(Object.keys(r).sort(), ['displayLabel', 'jsonlBytes', 'jsonlPath']);
    const rIso = measureSessionStorage('claude', { nativeId: CLAUDE_ID, fgPid: 4242, procRoot: fakeProc });
    assert.equal(rIso.jsonlPath, join(instClaude, 'projects', '-iso-proj', `${CLAUDE_ID}.jsonl`));
    assert.equal(rIso.jsonlBytes, 4 * M);
    const rMiss = measureSessionStorage('claude', { nativeId: MISSING_ID });
    assert.equal(rMiss.jsonlBytes, null);
    assert.equal(rMiss.jsonlPath, null);
    assert.equal(rMiss.displayLabel, null);
  });
  await check('B4 codex / pi：rollout 与 sessions 路径形状', () => {
    const r = measureSessionStorage('codex', { nativeId: CODEX_ID });
    assert.equal(r.jsonlBytes, 2 * M);
    assert.ok(r.jsonlPath.endsWith(`rollout-2026-11-25T10-00-00-${CODEX_ID}.jsonl`));
    assert.equal(r.displayLabel, '2.0 MB');
    const rP = measureSessionStorage('pi', { nativeId: PI_ID });
    assert.equal(rP.jsonlBytes, 1 * M);
    assert.ok(rP.jsonlPath.includes('.pi/agent/sessions'));
    assert.equal(measureSessionStorage('codex', { nativeId: MISSING_ID }).displayLabel, null);
    assert.equal(measureSessionStorage('pi', { nativeId: MISSING_ID }).jsonlBytes, null);
  });
  await check('B5 zcode：readPidRssMb（伪造 /proc VmRSS）+ 进程缺失 → null', () => {
    const r = measureSessionStorage('zcode', { fgPid: 4242, procRoot: fakeProc });
    assert.equal(r.rssMb, 200);
    assert.equal(r.displayLabel, 'RSS 200 MB');
    assert.deepEqual(Object.keys(r).sort(), ['displayLabel', 'rssMb']);
    const rDead = measureSessionStorage('zcode', { fgPid: 999999, procRoot: fakeProc });
    assert.equal(rDead.rssMb, null);
    assert.equal(rDead.displayLabel, null);
  });
  await check('B6 未知引擎返回全 null 六键超集，绝不抛错', () => {
    const r = measureSessionStorage('nosuchengine', { nativeId: 'x', fgPid: 4242, procRoot: fakeProc });
    assert.deepEqual(r, { dbBytes: null, jsonlBytes: null, jsonlPath: null, dbPath: null, rssMb: null, displayLabel: null });
  });
  await check('B7 只读性：调用前后伪造目录树逐对象零漂移', () => {
    const after = snapshot(HOME_SHARED);
    let drift = 0;
    for (const [k, v] of before) if (after.get(k) !== v) { drift += 1; console.log(`    DRIFT ${k}`); }
    for (const k of after.keys()) if (!before.has(k)) { drift += 1; console.log(`    ADDED ${k}`); }
    assert.equal(drift, 0, `伪造树零漂移（快照 ${before.size} 个对象）`);
  });
}

// =====================================================================
console.log('==> [3/9] S2-b rotate.mjs 纯函数：锁 / 三态 / 质检 / 清洗 / 拼装 / 真值表 / 信箱 / 剥参');
{
  await check('C1 getHandoffDir 与路径穿越拒绝', () => {
    const root = join(RUN, 'u1');
    mkdirSync(join(root, 'work', 'handoffs', 'supervisor'), { recursive: true });
    assert.equal(rotate.getHandoffDir(root, 'supervisor'), join(root, 'work', 'handoffs', 'supervisor'));
    assert.throws(() => rotate.getHandoffDir(root, '../escape'));
    assert.throws(() => rotate.getHandoffDir(root, 'a/b'));
  });
  await check('C2 readRotateLock 容错 + writeRotateLock 原子落盘与 patch 合并', () => {
    const root = join(RUN, 'u2');
    mkdirSync(join(root, 'work', 'handoffs', 'supervisor'), { recursive: true });
    assert.equal(rotate.readRotateLock(root, 'supervisor'), null, '锁缺失 → null');
    writeFileSync(join(root, 'work', 'handoffs', 'supervisor', '.rotate.lock'), '{ not json');
    assert.equal(rotate.readRotateLock(root, 'supervisor'), null, '坏 JSON 锁 → null');
    const lock = { pid: 4242, startedAt: 1, phaseStartedAt: 2, mode: 'auto', phase: 'preparing', retryCount: 0, oldNativeId: OLDID, hcTerm: 't-sup', engine: 'claude' };
    rotate.writeRotateLock(root, 'supervisor', lock);
    const got = rotate.readRotateLock(root, 'supervisor');
    assert.equal(got.pid, 4242);
    assert.equal(got.mode, 'auto');
    rotate.writeRotateLock(root, 'supervisor', { retryCount: 2, phase: 'switching' });
    const got2 = rotate.readRotateLock(root, 'supervisor');
    assert.equal(got2.retryCount, 2);
    assert.equal(got2.pid, 4242, 'patch 合并不丢既有字段');
  });
  await check('C3 isRoleRotating 三态 + 死锁判据 + 标签为对外真源', () => {
    const base = { now: 1_000_000, settings: { switchDeadlockMin: 5 }, isPidAlive: () => true, lockReader: () => null };
    assert.equal(rotate.isRoleRotating('/r', 'supervisor', { 'codinghub.lifecycle': 'rotating' }, base), 'rotating');
    assert.equal(rotate.isRoleRotating('/r', 'supervisor', { 'codinghub.lifecycle': 'rotating_blocked' }, base), 'rotating_blocked');
    assert.equal(rotate.isRoleRotating('/r', 'supervisor', {}, base), null, '无标签（遗留锁也不算）');
    assert.equal(rotate.isRoleRotating('/r', 'supervisor', null, base), null);
    const liveLock = { phase: 'switching', pid: 999, phaseStartedAt: 1_000_000 - 6 * 60_000 };
    assert.equal(rotate.isRoleRotating('/r', 'supervisor', { 'codinghub.lifecycle': 'rotating' }, { ...base, lockReader: () => liveLock }), 'rotating', 'switching 超时但持锁进程活着');
    assert.equal(rotate.isRoleRotating('/r', 'supervisor', { 'codinghub.lifecycle': 'rotating' }, { ...base, lockReader: () => liveLock, isPidAlive: () => false }), 'rotating_blocked', 'switching 超时且持锁死 → 死锁');
    const prepLock = { phase: 'preparing', pid: 999, phaseStartedAt: 1_000_000 - 60 * 60_000 };
    assert.equal(rotate.isRoleRotating('/r', 'supervisor', { 'codinghub.lifecycle': 'rotating' }, { ...base, lockReader: () => prepLock, isPidAlive: () => false }), 'rotating', 'preparing 超时归 watchdog retryCount 领域');
    const awaitLock = { phase: 'awaiting_new', pid: 999, phaseStartedAt: 1_000_000 - 6 * 60_000 };
    assert.equal(rotate.isRoleRotating('/r', 'supervisor', { 'codinghub.lifecycle': 'rotating' }, { ...base, lockReader: () => awaitLock, isPidAlive: () => false }), 'rotating_blocked');
    assert.equal(rotate.isRoleRotating('/r', 'supervisor', { 'codinghub.lifecycle': 'rotating' }, { ...base, lockReader: () => ({ phase: 'switching', pid: 1, phaseStartedAt: 0, blocked: true }) }), 'rotating_blocked', '锁 blocked:true（watchdog 已判）');
  });
  await check('C4 validatePendingHandoff 质检（空 / 超限 / 缺核心段 / 5 段通过）', () => {
    const r1 = rotate.validatePendingHandoff('');
    assert.equal(r1.ok, false);
    assert.ok(r1.reasons.some((x) => x.includes('为空')));
    const big = '目标与断点、偏好、已改、死胡同、硬护栏\n' + 'x'.repeat(25_000);
    const r2 = rotate.validatePendingHandoff(big);
    assert.equal(r2.ok, false);
    assert.ok(r2.reasons.some((x) => x.includes('24')));
    const r3 = rotate.validatePendingHandoff('还没想好写什么。');
    assert.equal(r3.ok, false);
    assert.ok(r3.reasons.some((x) => x.includes('核心主题段落')));
    const r4 = rotate.validatePendingHandoff(VALID_PENDING);
    assert.equal(r4.ok, true);
    assert.equal(r4.hits.length, 5);
  });
  await check('C5 cleanTranscriptToMarkdown：claude 与 agy 清洗 + 工具输出截尾 + 优雅降级', () => {
    const projDir = join(HOME_SHARED, '.claude', 'projects', '-s021-clean');
    mkdirSync(projDir, { recursive: true });
    const f = join(projDir, 'x.jsonl');
    writeFileSync(f, [
      JSON.stringify({ type: 'user', message: { role: 'user', content: '人话一' } }),
      JSON.stringify({ type: 'assistant', message: { role: 'assistant', content: [{ type: 'text', text: LONG_ANSWER }] } }),
      JSON.stringify({ type: 'user', message: { role: 'user', content: [{ type: 'tool_result', content: BIG_TOOL }] } }),
      JSON.stringify({ type: 'assistant', message: { role: 'assistant', content: [{ type: 'thinking', thinking: '内部思考不上稿' }] } }),
      'not-json-garbage',
    ].join('\n') + '\n');
    const md = rotate.cleanTranscriptToMarkdown('claude', f);
    assert.ok(md, 'claude 清洗出非 null');
    assert.ok(md.includes('**user**: 人话一'));
    assert.ok(md.includes(LONG_ANSWER), '长人话正文不截断');
    assert.ok(md.includes('…[工具输出已剥离'));
    assert.ok(md.includes('X'.repeat(100)) && !md.includes('X'.repeat(900)), '工具输出仅保留 ≤800 头部');
    assert.ok(!md.includes('内部思考不上稿'), 'thinking 块剥离');
    const agyF = join(projDir, 'agy.jsonl');
    writeFileSync(agyF, [
      JSON.stringify({ type: 'USER_INPUT', status: 'DONE', content: '<USER_REQUEST>agy 人话</USER_REQUEST>\n<ADDITIONAL_METADATA>x</ADDITIONAL_METADATA>' }),
      JSON.stringify({ type: 'USER_INPUT', status: 'RUNNING', content: '不可见步骤跳过' }),
      JSON.stringify({ type: 'PLANNER_RESPONSE', status: 'DONE', content: 'agy 回答', tool_calls: [{ name: 'read_file' }] }),
      JSON.stringify({ type: 'GENERIC', status: 'DONE', content: 'Y'.repeat(3000) }),
      JSON.stringify({ type: 'SYSTEM_MESSAGE', status: 'DONE', content: '系统通知不上稿' }),
    ].join('\n') + '\n');
    const agyMd = rotate.cleanTranscriptToMarkdown('agy', agyF);
    assert.ok(agyMd.includes('**user**: agy 人话'), 'agy 信封剥离保留');
    assert.ok(!agyMd.includes('不可见步骤跳过'), 'agy 非 DONE 步骤跳过（零碰 .db）');
    assert.ok(agyMd.includes('**assistant**: agy 回答'));
    assert.ok(agyMd.includes('…[工具输出已剥离') && !agyMd.includes('Y'.repeat(900)));
    assert.ok(!agyMd.includes('系统通知不上稿'));
    assert.equal(rotate.cleanTranscriptToMarkdown('claude', join(projDir, 'nope.jsonl')), null, '文件缺失 → null');
  });
  await check('C6 assembleHandoffMarkdown：YAML 头 / 归档索引 5 班 / ≤16KiB / 截断 / 硬兜底简报', () => {
    const dir = join(RUN, 'u5');
    const archiveDir = join(dir, 'work', 'handoffs', 'supervisor', 'archive');
    mkdirSync(archiveDir, { recursive: true });
    for (let i = 1; i <= 7; i++) {
      const st = `2026-01-0${i}-0101-rrrr${i}aaa`;
      writeFileSync(join(archiveDir, `${st}-handoff.md`), 'h'.repeat(i * 100));
      writeFileSync(join(archiveDir, `${st}-transcript.md`), 't'.repeat(i * 1000));
    }
    const md = rotate.assembleHandoffMarkdown({
      ts: '2026-11-25-1200', iso: '2026-11-25T12:00:00.000Z', role: 'supervisor', engine: 'claude',
      mode: 'auto', oldSessionId: OLDID, newSessionId: '', jsonlPath: '/fake/path/x.jsonl',
      storage: { displayLabel: '1.2 MB', dbBytes: null, jsonlBytes: 1258291 },
      git: { dir, branch: 'main', head: 'abc1234', status: ' M a.txt', diffStat: ' a.txt | 2 +-' },
      subjective: VALID_PENDING, hardFallback: false,
      handoffDir: join(dir, 'work', 'handoffs', 'supervisor'), archiveDir,
      handoffFile: '2026-11-25-1200-11111111-handoff.md', transcriptFile: '2026-11-25-1200-11111111-transcript.md',
    });
    const yamlHead = md.slice(0, md.indexOf('\n---', 4));
    assert.ok(yamlHead.includes("role: 'supervisor'") && yamlHead.includes("engine: 'claude'"));
    assert.ok(yamlHead.includes(`old_session_id: '${OLDID}'`));
    assert.ok(yamlHead.includes("new_session_id: ''"));
    assert.ok(yamlHead.includes("old_jsonl_path: '/fake/path/x.jsonl'"));
    assert.ok(yamlHead.includes("git_branch: 'main'") && yamlHead.includes("git_head: 'abc1234'"));
    assert.ok(md.includes('目标与精确断点'), '主观正文嵌入');
    const idx = md.split('\n').filter((l) => l.startsWith('- 2026-'));
    assert.equal(idx.length, 5, `归档索引仅最近 5 班（实际 ${idx.length}）`);
    assert.ok(idx[0].startsWith('- 2026-01-07'), '新班在前');
    assert.ok(Buffer.byteLength(md, 'utf8') <= 16 * 1024, `≤16KiB（实际 ${Buffer.byteLength(md, 'utf8')}）`);
    const bigSubjective = '目标与断点。\n' + '很'.repeat(20_000);
    const md2 = rotate.assembleHandoffMarkdown({
      ts: '2026-11-25-1201', iso: 'x', role: 'r', engine: 'claude', mode: 'auto',
      oldSessionId: OLDID, newSessionId: '', jsonlPath: '', storage: null, git: {},
      subjective: bigSubjective, hardFallback: false, handoffDir: dir, archiveDir, handoffFile: 'h.md', transcriptFile: 't.md',
    });
    assert.ok(Buffer.byteLength(md2, 'utf8') <= 16 * 1024, '超大主观正文截断后仍 ≤16KiB');
    assert.ok(md2.includes('主观正文超长已截断'));
    const md3 = rotate.assembleHandoffMarkdown({
      ts: '2026-11-25-1202', iso: 'x', role: 'supervisor', engine: 'claude', mode: 'force',
      oldSessionId: OLDID, newSessionId: '', jsonlPath: '', storage: null, git: {},
      subjective: '', hardFallback: true, handoffDir: dir, archiveDir, handoffFile: 'h.md', transcriptFile: 't.md',
    });
    assert.ok(md3.includes('客观简报（脚本硬兜底自动生成）'));
    assert.ok(md3.includes('--complete'), '硬兜底指引补写后 --complete');
  });
  await check('C7 canIntervene 完整真值表（对照 D-014 分级介入铁律）', () => {
    const M = 'M';
    const S = 'S';
    const cases = [];
    const add = (from, inHc, target, mode, life, action, expect, why) => cases.push([from, inHc, target, mode, life, action, expect, why]);
    for (const life of ['rotating', 'rotating_blocked', null]) {
      for (const action of ['prepare', 'exec', 'complete', 'force', 'cancel']) {
        add('human', false, 'supervisor', M, life, action, true, '宿主机 human 全权');
        add('human', false, 'leader', M, life, action, true, '宿主机 human 全权');
      }
      for (const action of ['prepare', 'exec', 'complete']) {
        add('supervisor', true, 'supervisor', M, life, action, true, '目标角色自身');
        add('agent', true, 'agent', S, life, action, true, 'S 模式 agent 自身');
        add('leader', true, 'supervisor', M, life, action, false, 'leader 无权代他人 prepare/exec/complete');
        add('supervisor', true, 'leader', M, life, action, false, 'supervisor 无权动 leader');
        add('verifier', true, 'supervisor', M, life, action, false, 'verifier 无权动他人');
      }
      add('agent', false, 'agent', S, life, 'exec', true, 'S 模式宿主 watchdog 视作 agent 自身');
    }
    add('supervisor', true, 'supervisor', M, 'rotating', 'force', false, '自身 force 亦拒绝');
    add('supervisor', true, 'supervisor', M, 'rotating_blocked', 'cancel', false, 'supervisor 永无权解除任何席位（含自身）');
    add('verifier', true, 'verifier', M, 'rotating_blocked', 'force', false, 'verifier 永无权解除任何席位（含自身）');
    add('leader', true, 'supervisor', M, 'rotating', 'force', false, 'rotating 中 leader 拒止');
    add('leader', true, 'supervisor', M, 'rotating', 'cancel', false, 'rotating 中 leader 拒止');
    add('leader', true, 'supervisor', M, 'rotating_blocked', 'force', true, 'blocked 下属：leader 可强切');
    add('leader', true, 'supervisor', M, 'rotating_blocked', 'cancel', true, 'blocked 下属：leader 可解标');
    add('leader', true, 'verifier', M, 'rotating_blocked', 'cancel', true, 'blocked 下属 verifier：leader 可介入');
    add('leader', true, 'supervisor', M, null, 'force', false, '正常态 leader 无权强制重生（仅 human）');
    add('leader', true, 'supervisor', M, null, 'cancel', false, '正常态 leader 无权取消');
    add('leader', true, 'leader', M, 'rotating_blocked', 'force', false, 'leader 不能强切 leader');
    add('supervisor', true, 'verifier', M, 'rotating_blocked', 'force', false, 'supervisor 无权强切 verifier');
    add('verifier', true, 'leader', M, 'rotating_blocked', 'cancel', false, 'verifier 无权解除 leader');
    add('leader', true, 'supervisor', S, 'rotating_blocked', 'force', false, 'S 模式无 leader 分级介入');
    let bad = 0;
    for (const [from, inHc, target, mode, life, action, expect] of cases) {
      if (rotate.canIntervene(from, inHc, target, mode, life, action) !== expect) bad += 1;
    }
    assert.equal(bad, 0, `真值表 ${cases.length} 例全部符合`);
  });
  await check('C8 flushInboxQueue：FIFO 字典序 / 坏信让路 / 失败停冲保零丢信', () => {
    const root = join(RUN, 'u7');
    const dir = join(root, 'work', 'handoffs', 'supervisor');
    mkdirSync(join(dir, '.inbox'), { recursive: true });
    const mk = (n, obj) => writeFileSync(join(dir, '.inbox', n), JSON.stringify(obj));
    mk('2026-01-01-0900-1-leader.json', { ts: '1', from: 'leader', to: 'supervisor', signed: 'MSG-ONE', rawType: 'stage_pass' });
    mk('2026-01-01-0901-2-leader.json', { ts: '2', from: 'leader', to: 'supervisor', signed: 'MSG-TWO', rawType: null });
    writeFileSync(join(dir, '.inbox', '2026-01-01-0902-3-xxx.json'), '{ 坏信');
    mk('2026-01-01-0903-4-leader.json', { ts: '4', from: 'leader', to: 'supervisor', signed: 'MSG-THREE', rawType: null });
    const delivered = [];
    const r = rotate.flushInboxQueue(root, 'supervisor', 't-sup', { deliver: (term, text) => { delivered.push([term, text]); return { status: 0 }; } });
    assert.deepEqual(delivered, [['t-sup', 'MSG-ONE'], ['t-sup', 'MSG-TWO'], ['t-sup', 'MSG-THREE']]);
    assert.equal(r.flushed, 3);
    assert.equal(r.corrupt, 1);
    assert.ok(existsSync(join(dir, '.inbox', '2026-01-01-0902-3-xxx.json.corrupt')), '坏信改名 .corrupt');
    assert.equal(readdirSync(join(dir, '.inbox')).filter((f) => f.endsWith('.json') && !f.startsWith('.')).length, 0, '已投文件删除');
    mk('a.json', { signed: 'A' });
    mk('b.json', { signed: 'B' });
    const calls = [];
    const r2 = rotate.flushInboxQueue(root, 'supervisor', 't-sup', { deliver: (t2, text) => { calls.push(text); return calls.length === 1 ? { status: 0 } : { status: 1, err: 'boom' }; } });
    assert.equal(r2.flushed, 1);
    assert.equal(r2.failed, 1);
    assert.equal(r2.remaining, 1, '失败即停冲保 FIFO');
    assert.ok(existsSync(join(dir, '.inbox', 'b.json')), '未投文件保留交 watchdog 补发');
  });
  await check('C9 stripSessionArgs / sessionArgsFor 各引擎形状', () => {
    assert.deepEqual(rotate.stripSessionArgs('claude', ['claude', '--dangerously-skip-permissions', '--resume', OLDID]), ['claude', '--dangerously-skip-permissions']);
    assert.deepEqual(rotate.stripSessionArgs('claude', ['claude', `--resume=${OLDID}`]), ['claude']);
    assert.deepEqual(rotate.stripSessionArgs('agy', ['agy', '--conversation', OLDID, '--flag']), ['agy', '--flag']);
    assert.deepEqual(rotate.stripSessionArgs('codex', ['codex', 'resume', '--dangerously-x', OLDID, '-C', 'dir']), ['codex', '--dangerously-x', '-C', 'dir']);
    assert.deepEqual(rotate.stripSessionArgs('codex', ['codex', 'resume', OLDID]), ['codex']);
    assert.deepEqual(rotate.stripSessionArgs('pi', ['pi', '--approve', '--session', OLDID]), ['pi', '--approve']);
    assert.deepEqual(rotate.sessionArgsFor('claude', NEWID), ['--resume', NEWID]);
    assert.deepEqual(rotate.sessionArgsFor('agy', NEWID), ['--conversation', NEWID]);
    assert.deepEqual(rotate.sessionArgsFor('codex', NEWID), ['resume', NEWID]);
  });
}

// =====================================================================
console.log('==> [4/9] S2 rotate.mjs CLI 全流程 / 接棒门禁 / hard-fallback / 权限矩阵 / 用法');
{
  await check('D1 全流程：--prepare → 质检打回 → --exec --inline 手术 → --complete 冲刷', async () => {
    const sc = makeScenario('d1-happy', { git: true });
    const R = sc.role;
    const self = { HC_TERMINAL_ID: 't-sup' };
    warmupState(sc);
    const p = rotateCli([R, '--prepare', '--project-root', sc.dir], sc.env, self);
    assert.equal(p.status, 0, `--prepare 退出码 0（实际 ${p.status}：${p.stderr.trim().slice(0, 160)}）`);
    const lock1 = rotate.readRotateLock(sc.dir, R);
    assert.equal(lock1.phase, 'preparing');
    assert.equal(lock1.mode, 'auto');
    assert.equal(lock1.retryCount, 0);
    assert.equal(lock1.oldNativeId, OLDID);
    assert.equal(lock1.hcTerm, 't-sup');
    assert.equal(lock1.engine, 'claude');
    assert.ok(Number.isInteger(lock1.pid));
    assert.equal(readStateFile(sc).terminals['t-sup'].labels['codinghub.lifecycle'], 'rotating', '标签已设');
    const p2 = rotateCli([R, '--prepare', '--project-root', sc.dir], sc.env, self);
    assert.equal(p2.status, 5, `重复 --prepare 冲突退出码 5（实际 ${p2.status}）`);
    const e0 = rotateCli([R, '--exec', '--inline', '--project-root', sc.dir], sc.env, self);
    assert.equal(e0.status, 6, `无草稿 --exec 打回退出码 6（实际 ${e0.status}）`);
    writeFileSync(join(sc.handoffDir, '.pending-handoff.md'), '还没想好。');
    const e1 = rotateCli([R, '--exec', '--inline', '--project-root', sc.dir], sc.env, self);
    assert.equal(e1.status, 6, `不合格草稿打回退出码 6（实际 ${e1.status}）`);
    assert.ok(e1.stderr.includes('质检打回'));
    const stAfterReject = readStateFile(sc).terminals['t-sup'];
    assert.ok(stAfterReject.fgArgv.join(' ').includes(OLDID), '打回后旧进程未停');
    assert.equal(stAfterReject.labels['codinghub.lifecycle'], 'rotating', '打回后标签未动');
    writeFileSync(join(sc.handoffDir, '.pending-handoff.md'), VALID_PENDING);
    const oldEnginePid = readStateFile(sc).terminals['t-sup'].fgPid;
    const e2 = rotateCli([R, '--exec', '--inline', '--project-root', sc.dir], sc.env, self);
    assert.equal(e2.status, 0, `--exec --inline 退出码 0（实际 ${e2.status}：${e2.stderr.trim().slice(0, 200)}）`);
    const st2 = readStateFile(sc).terminals['t-sup'];
    assert.ok(st2.fgArgv.join(' ').includes(NEWID), '新引擎前台带新会话 ID');
    let oldDead = false;
    try { process.kill(oldEnginePid, 0); } catch { oldDead = true; }
    assert.ok(oldDead, '旧引擎前台进程已被真实信号停掉');
    assert.ok(pidAlive(st2.fgPid), '新引擎前台进程真实存活');
    const files = readdirSync(join(sc.handoffDir, 'archive'));
    const trans = files.find((f) => f.endsWith('-transcript.md'));
    const hand = files.find((f) => f.endsWith('-handoff.md'));
    assert.ok(trans && trans.includes('11111111'), `清洗稿命名 <ts>-<old_id8>-transcript.md（${trans}）`);
    const transMd = readText(join(sc.handoffDir, 'archive', trans));
    assert.ok(transMd.includes('请帮我修复登录 bug') && transMd.includes('…[工具输出已剥离'));
    assert.ok(hand && hand.includes('11111111'), '交接快照归档');
    assert.ok(readText(join(sc.handoffDir, 'archive', hand)).includes('硬护栏：严禁触碰真实终端与宿主机配置'));
    assert.ok(!existsSync(join(sc.handoffDir, '.pending-handoff.md')), '.pending-handoff.md 已删');
    const latestPath = join(sc.handoffDir, 'LATEST.md');
    assert.ok(existsSync(latestPath), 'LATEST.md 已生成');
    const latest = readText(latestPath);
    const yamlHead = latest.slice(0, latest.indexOf('\n---', 4));
    assert.ok(yamlHead.includes("git_branch: 'main'"), 'YAML 漂移头 git_branch');
    assert.ok(yamlHead.includes('rotated.txt'), 'YAML status 含未提交漂移文件');
    assert.ok(/^git_head: '[0-9a-f]{7,}'/m.test(yamlHead), 'YAML git_head 短 SHA');
    assert.ok(yamlHead.includes(`old_session_id: '${OLDID}'`));
    assert.ok(yamlHead.includes(`new_session_id: '${NEWID}'`), 'YAML new_session_id 已回填');
    assert.ok(yamlHead.includes('old_jsonl_path:') && yamlHead.includes('.jsonl'));
    assert.ok(Buffer.byteLength(latest, 'utf8') <= 16 * 1024, `LATEST ≤16KiB（${Buffer.byteLength(latest, 'utf8')}）`);
    const rsPath = join(sc.instanceDir, 'run-session.sh');
    const rs = readText(rsPath);
    assert.equal(dirname(rsPath), sc.instanceDir, '隔离目录 instance_dir 未改名');
    assert.ok(rs.includes('FAKE_ISOLATION_TOKEN'), 'run-session.sh 隔离 env 行零触碰');
    const rsPlain = rs.replace(/'/g, '');
    assert.ok(/^exec claude --dangerously-skip-permissions --resume aaaa/m.test(rsPlain), 'exec 行回写新 --resume');
    assert.ok(!rs.includes(OLDID), '旧会话 ID 已从 exec 行剥除');
    const rosterText = readText(sc.rosterPath);
    assert.ok(rosterText.includes(`| supervisor | claude | t-sup | ${NEWID} |`), 'roster.md 第 4 列已原子回写新 ID');
    assert.equal(st2.labels['agent_panel.session_id'], NEWID, 'hc 标签 session_id 已回写');
    assert.equal(st2.labels['codinghub.lifecycle'], 'rotating', 'lifecycle 仍 rotating（待 --complete 解标）');
    const lock2 = rotate.readRotateLock(sc.dir, R);
    assert.equal(lock2.phase, 'awaiting_new');
    assert.equal(lock2.newNativeId, NEWID);
    const logLines = readLog(sc).split('\n').filter(Boolean);
    const iInterrupt = logLines.findIndex((l) => l.startsWith('interrupt t-sup'));
    const iLabelRot = logLines.findIndex((l) => l.startsWith('label t-sup codinghub.lifecycle=rotating'));
    const iFirstSend = logLines.findIndex((l) => l.startsWith('send t-sup'));
    const iLaunch = logLines.findIndex((l) => l.includes('run-session.sh') && l.startsWith('send t-sup'));
    const iSentence = logLines.findIndex((l) => l.includes('会话新生') && l.startsWith('send t-sup'));
    assert.ok(iLabelRot >= 0, 'prepare 落标签有痕');
    assert.ok(iInterrupt > iLabelRot, 'interrupt 发生在 prepare 标签之后');
    assert.ok(iLaunch === iFirstSend && iInterrupt < iLaunch, '先停旧后拉新（第一发 send 即启动命令）');
    assert.ok(iSentence > iLaunch, '接棒首句在启动命令之后');
    assert.ok(!/keys t-sup ctrl\+u/.test(readLog(sc)), 'I-053：停旧回壳后绝不再发 hc keys ctrl+u 清草稿');
    assert.ok(readLog(sc).includes(`send t-sup ::  printf '\\033[?1000l\\033[?1002l\\033[?1003l\\033[?1006l\\033[?1004l\\033[?2004l\\033[=0;1u\\033[<99u\\033[>4;0m\\033[?1049l\\033[?25h' ; `), '启动命令带 printf 纯 ASCII PTY 彻底复位前缀（I-059：\\033 交由 bash printf 解释、; 串联、零真实 0x1B，取代旧 ctrl+u）');
    assert.ok(logLines.some((l) => l.startsWith('label t-sup agent_panel.session_id=' + NEWID)));
    assert.ok(logLines.some((l) => l.includes('# ✅ 会话新生完成，已接棒就绪')), '首句要求大字喊话');
    assert.ok(logLines.some((l) => new RegExp(`node '[^']+rotate\\.mjs' ${R} --project-root '[^']+' --complete`).test(l)), '首句 complete 命令为脚本自身绝对路径且带单引号');
    assert.ok(logLines.some((l) => l.includes('AGENTS.md')) && logLines.some((l) => l.includes('ledger/tasks.md')) && logLines.some((l) => l.includes('LATEST.md')), '首句指明读取三件套');
    const inbox = sc.inboxDir;
    mkdirSync(inbox, { recursive: true });
    writeFileSync(join(inbox, '2026-01-01-0900-1-leader.json'), JSON.stringify({ ts: '1', from: 'leader', to: R, signed: 'QUEUED-FIRST', rawType: 'stage_pass' }));
    writeFileSync(join(inbox, '2026-01-01-0901-2-verifier.json'), JSON.stringify({ ts: '2', from: 'verifier', to: R, signed: 'QUEUED-SECOND', rawType: 'notify' }));
    const cp = rotateCli([R, '--complete', '--project-root', sc.dir], sc.env, self);
    assert.equal(cp.status, 0, `--complete（awaiting_new 新会话自调）退出码 0（实际 ${cp.status}：${cp.stderr.trim().slice(0, 160)}）`);
    const st3 = readStateFile(sc).terminals['t-sup'];
    assert.ok(!('codinghub.lifecycle' in st3.labels), 'lifecycle 标签已清除');
    assert.equal(rotate.readRotateLock(sc.dir, R), null, '锁已删除');
    const logAfter = readLog(sc);
    const iQ1 = logAfter.indexOf('QUEUED-FIRST');
    const iQ2 = logAfter.indexOf('QUEUED-SECOND');
    assert.ok(iQ1 >= 0 && iQ2 > iQ1, '信箱 FIFO 顺序冲刷投递');
    assert.equal(readdirSync(inbox).filter((f) => f.endsWith('.json')).length, 0, '已投信箱文件删除（零丢信）');
    const leftover = await waitNoProcess((c) => c.includes('rotate.mjs') && c.includes(sc.dir), 15_000);
    assert.deepEqual(leftover, [], '手术相关进程零遗留');
  });

  await check('D2 --exec 默认 detached 脱离拉起：父进程秒回，后台手术完成全量回写', async () => {
    const sc = makeScenario('d2-detach');
    const R = sc.role;
    const self = { HC_TERMINAL_ID: 't-sup' };
    warmupState(sc);
    assert.equal(rotateCli([R, '--prepare', '--project-root', sc.dir], sc.env, self).status, 0);
    writeFileSync(join(sc.handoffDir, '.pending-handoff.md'), VALID_PENDING);
    const t0 = Date.now();
    const e = rotateCli([R, '--exec', '--project-root', sc.dir], sc.env, self);
    const parentMs = Date.now() - t0;
    assert.equal(e.status, 0, `--exec 父进程退出码 0（实际 ${e.status}）`);
    assert.ok(parentMs < 15_000, `父进程快速返回未阻塞（${parentMs}ms）`);
    assert.ok(e.stdout.includes('后台手术进程已脱离拉起'));
    let done = false;
    for (let i = 0; i < 120 && !done; i++) {
      const lock = rotate.readRotateLock(sc.dir, R);
      done = !!lock && lock.phase === 'awaiting_new';
      if (!done) await sleep(250);
    }
    assert.ok(done, 'detached worker 完成手术（锁切 awaiting_new）');
    assert.ok(readText(join(sc.instanceDir, 'run-session.sh')).includes(NEWID), '隔离脚本回写新 ID');
    assert.ok(readText(sc.rosterPath).includes(`| supervisor | claude | t-sup | ${NEWID} |`), 'roster 第 4 列回写');
    const leftover = await waitNoProcess((c) => c.includes('rotate.mjs') && c.includes(sc.dir), 15_000);
    assert.deepEqual(leftover, [], 'detached 手术进程零遗留');
  });

  await check('D3 --force 超时硬兜底：interrupt → 写作指令 → 硬切（不进 blocked）→ complete 解标', async () => {
    const sc = makeScenario('d3-force-timeout');
    const R = sc.role;
    warmupState(sc);
    const f = rotateCli([R, '--force', '--project-root', sc.dir], sc.env, { ROTATE_FORCE_WAIT_MS: '1000' });
    assert.equal(f.status, 0, `--force（无草稿超时硬兜底）退出码 0（实际 ${f.status}：${f.stderr.trim().slice(0, 200)}）`);
    const lines = readLog(sc).split('\n').filter(Boolean);
    const iInterrupt = lines.findIndex((l) => l.startsWith('interrupt t-sup'));
    const iInstruct = lines.findIndex((l) => l.includes('# 🔄 正在进行会话新生'));
    assert.ok(iInterrupt >= 0, 'force 先 hc interrupt 强停当前任务');
    assert.ok(iInstruct > iInterrupt, 'interrupt 后下发仅 1 次写作指令（带大字喊话）');
    const st = readStateFile(sc).terminals['t-sup'];
    assert.ok(st.fgArgv.join(' ').includes(NEWID), '超时后硬切拉起新会话');
    assert.equal(st.labels['codinghub.lifecycle'], 'rotating', '硬兜底不进 rotating_blocked');
    const latest = readText(join(sc.handoffDir, 'LATEST.md'));
    assert.ok(latest.includes('客观简报（脚本硬兜底自动生成）'));
    assert.ok(latest.includes(`rotate_mode: 'force'`));
    const lock = rotate.readRotateLock(sc.dir, R);
    assert.equal(lock.mode, 'force');
    assert.equal(lock.phase, 'awaiting_new');
    assert.ok(readdirSync(join(sc.handoffDir, 'archive')).some((x) => x.endsWith('-transcript.md')), '硬兜底仍清洗归档旧 JSONL');
    assert.ok(readText(sc.rosterPath).includes(`| supervisor | claude | t-sup | ${NEWID} |`), 'roster 回写');
    const cp = rotateCli([R, '--complete', '--project-root', sc.dir], sc.env, { HC_TERMINAL_ID: 't-sup' });
    assert.equal(cp.status, 0, '新会话 --complete 解标（退出码 0）');
    assert.ok(!('codinghub.lifecycle' in readStateFile(sc).terminals['t-sup'].labels), '解标后标签清除');
    const leftover = await waitNoProcess((c) => c.includes('rotate.mjs') && c.includes(sc.dir), 15_000);
    assert.deepEqual(leftover, [], '手术进程零遗留');
  });

  await check('D4 --force 限时内产出合格草稿 → 走正常主观交接', async () => {
    const sc = makeScenario('d4-force-pending');
    const R = sc.role;
    warmupState(sc);
    mkdirSync(sc.handoffDir, { recursive: true });
    writeFileSync(join(sc.handoffDir, '.pending-handoff.md'), VALID_PENDING);
    const f = rotateCli([R, '--force', '--project-root', sc.dir], sc.env, { ROTATE_FORCE_WAIT_MS: '1500' });
    assert.equal(f.status, 0, `--force（草稿合格）退出码 0（实际 ${f.status}：${f.stderr.trim().slice(0, 200)}）`);
    const latest = readText(join(sc.handoffDir, 'LATEST.md'));
    assert.ok(latest.includes('目标与精确断点'), '主观正文被吸收进 LATEST');
    assert.ok(!latest.includes('客观简报'), '未走硬兜底');
    const hand = readdirSync(join(sc.handoffDir, 'archive')).find((x) => x.endsWith('-handoff.md'));
    assert.ok(readText(join(sc.handoffDir, 'archive', hand)).includes('死胡同与被否方案'), '快照含完整主观五段');
    const leftover = await waitNoProcess((c) => c.includes('rotate.mjs') && c.includes(sc.dir), 15_000);
    assert.deepEqual(leftover, [], '手术进程零遗留');
  });

  await check('D5 状态冲突退出码 + --cancel 全量（标签清 / 锁删 / 草稿删 / .inbox 回投）', () => {
    const sc = makeScenario('d5-cancel');
    const R = sc.role;
    const self = { HC_TERMINAL_ID: 't-sup' };
    warmupState(sc);
    assert.equal(rotateCli([R, '--complete', '--project-root', sc.dir], sc.env, self).status, 4, '正常态自身 --complete → 4（仅新会话接棒后或 human）');
    assert.equal(rotateCli([R, '--complete', '--project-root', sc.dir], sc.env).status, 5, 'human 正常态 --complete 状态冲突 5');
    assert.equal(rotateCli([R, '--cancel', '--project-root', sc.dir], sc.env, self).status, 4, '正常态 --cancel 自身无介入权 → 4');
    assert.equal(rotateCli([R, '--cancel', '--project-root', sc.dir], sc.env).status, 5, 'human 正常态 --cancel 状态冲突 5');
    assert.equal(rotateCli([R, '--exec', '--inline', '--project-root', sc.dir], sc.env, self).status, 5, '正常态 --exec 冲突退出码 5');
    assert.equal(rotateCli([R, '--prepare', '--project-root', sc.dir], sc.env, self).status, 0, 'prepare 0');
    const inbox = sc.inboxDir;
    mkdirSync(inbox, { recursive: true });
    writeFileSync(join(inbox, '2026-01-01-0900-1-leader.json'), JSON.stringify({ ts: '1', from: 'leader', to: R, signed: 'CANCEL-FLUSH', rawType: null }));
    writeFileSync(join(sc.handoffDir, '.pending-handoff.md'), VALID_PENDING);
    const c = rotateCli([R, '--cancel', '--project-root', sc.dir], sc.env);
    assert.equal(c.status, 0, `--cancel（human）退出码 0（实际 ${c.status}）`);
    assert.ok(!('codinghub.lifecycle' in readStateFile(sc).terminals['t-sup'].labels), '取消后标签清除');
    assert.equal(rotate.readRotateLock(sc.dir, R), null, '取消后锁删除');
    assert.ok(!existsSync(join(sc.handoffDir, '.pending-handoff.md')), '取消后草稿删除');
    assert.ok(readLog(sc).includes('CANCEL-FLUSH'), '取消路径 .inbox 回投原会话');
  });

  await check('D6 CLI 权限矩阵：非授权身份拒绝（退出码 4）且零副作用', () => {
    const sc = makeScenario('d6-perm');
    const R = sc.role;
    warmupState(sc);
    const deny = (args, tid, label, opts2 = {}) => {
      const before = readText(sc.statePath);
      const r = rotateCli(args, sc.env, tid ? { HC_TERMINAL_ID: tid } : {});
      const after = readText(sc.statePath);
      assert.equal(r.status, 4, `${label} → 退出码 4（实际 ${r.status}：${r.stderr.trim().slice(0, 120)}）`);
      assert.ok(r.stderr.includes('权限拒绝'), `${label} 拒绝提示明确`);
      assert.equal(before, after, `${label} 零副作用（假 hc 状态字节不变）`);
      if (!opts2.lockMayExist) assert.equal(rotate.readRotateLock(sc.dir, R), null, `${label} 未产生锁文件`);
    };
    deny([R, '--prepare', '--project-root', sc.dir], 't-ver', 'verifier --prepare supervisor');
    deny([R, '--exec', '--inline', '--project-root', sc.dir], 't-lead', 'leader --exec supervisor');
    deny([R, '--complete', '--project-root', sc.dir], 't-ver', 'verifier --complete supervisor');
    deny([R, '--force', '--project-root', sc.dir], 't-ver', 'verifier --force supervisor（永无权）');
    deny([R, '--cancel', '--project-root', sc.dir], 't-ver', 'verifier --cancel（永无权）');
    deny(['leader', '--force', '--project-root', sc.dir], 't-sup', 'supervisor --force leader（无权）');
    deny(['leader', '--cancel', '--project-root', sc.dir], 't-sup', 'supervisor --cancel leader（无权）');
    deny([R, '--force', '--project-root', sc.dir], 't-lead', 'rotating 前 leader --force（仅 human）');
    deny([R, '--force', '--project-root', sc.dir], 't-ghost', '未映射终端 --force（不得视作 human）');
    assert.equal(rotateCli([R, '--prepare', '--project-root', sc.dir], sc.env, { HC_TERMINAL_ID: 't-sup' }).status, 0, '自身 prepare 0');
    deny([R, '--force', '--project-root', sc.dir], 't-lead', 'rotating 中 leader --force 仍拒（仅 human）', { lockMayExist: true });
    deny([R, '--complete', '--project-root', sc.dir], 't-lead', 'leader --complete 他人拒（仅新会话自身/human）', { lockMayExist: true });
    const hostForce = rotateCli([R, '--force', '--project-root', sc.dir], sc.env, { ROTATE_FORCE_WAIT_MS: '1000' });
    assert.equal(hostForce.status, 0, `宿主机 human --force 放行（实际 ${hostForce.status}：${hostForce.stderr.trim().slice(0, 160)}）`);
    const sc2 = makeScenario('d6b-blocked-leader');
    const R2 = sc2.role;
    warmupState(sc2);
    assert.equal(rotateCli([R2, '--prepare', '--project-root', sc2.dir], sc2.env, { HC_TERMINAL_ID: 't-sup' }).status, 0, 'sc2 prepare 0');
    spawnSync(sc2.fakeHc, ['label', 't-sup', 'codinghub.lifecycle=rotating_blocked'], { encoding: 'utf8' });
    const lf = rotateCli([R2, '--force', '--project-root', sc2.dir], sc2.env, { HC_TERMINAL_ID: 't-lead', ROTATE_FORCE_WAIT_MS: '1000' });
    assert.equal(lf.status, 0, `rotating_blocked 下 M 模式 leader --force 下属放行（实际 ${lf.status}：${lf.stderr.trim().slice(0, 160)}）`);
    assert.ok(readStateFile(sc2).terminals['t-sup'].fgArgv.join(' ').includes(NEWID), 'leader 强切完成（新会话拉起）');
  });

  await check('D7 用法错误与退出码（2 用法 / 3 无根无职位）', () => {
    const sc = makeScenario('d7-usage');
    assert.equal(rotateCli([], sc.env).status, 2, '无参数退出码 2');
    assert.equal(rotateCli([sc.role], sc.env).status, 2, '缺动作退出码 2');
    assert.equal(rotateCli([sc.role, '--fly'], sc.env).status, 2, '未知动作退出码 2');
    assert.equal(rotateCli([sc.role, '--prepare', '--project-root', sc.dir, '--bogus'], sc.env).status, 2, '未知选项退出码 2');
    assert.equal(rotateCli(['nobody', '--prepare', '--project-root', sc.dir], sc.env).status, 3, 'roster 无此职位退出码 3');
    assert.equal(rotateCli([sc.role, '--prepare', '--project-root', join(RUN, 'no-such-root')], sc.env).status, 3, '无项目根退出码 3');
  });

  await check('D8 自定义 shell 名回壳判定：终端主 shell（真实进程）任何情况下不收信号', async () => {
    const sc = makeScenario('d8-weird-shell', { weird: true });
    const R = sc.role;
    const self = { HC_TERMINAL_ID: 't-sup' };
    warmupState(sc);
    assert.equal(rotateCli([R, '--prepare', '--project-root', sc.dir], sc.env, self).status, 0);
    writeFileSync(join(sc.handoffDir, '.pending-handoff.md'), VALID_PENDING);
    const shellPid = readStateFile(sc).terminals['t-sup'].pid;
    assert.ok(pidAlive(shellPid), `终端主 shell 为真实进程（pid=${shellPid}）`);
    const e = rotateCli([R, '--exec', '--inline', '--project-root', sc.dir], sc.env, self);
    assert.equal(e.status, 0, `exec 成功（实际 ${e.status}：${e.stderr.trim().slice(0, 160)}）`);
    assert.ok(!e.stdout.includes('停旧升级 SIGKILL'), '未对终端主 shell 升级 SIGKILL');
    assert.ok(pidAlive(shellPid), `终端主 shell（自定义 shell 名回壳，pid=${shellPid}）未被误杀`);
    assert.ok(readStateFile(sc).terminals['t-sup'].fgArgv.join(' ').includes(NEWID), '停旧判定成功且新会话已拉起');
    assert.ok(readText(sc.rosterPath).includes(`| supervisor | claude | t-sup | ${NEWID} |`), 'roster 第 4 列回写');
  });

  await check('D9 --complete 接棒门禁：preparing/blocked 自调与 leader 介入均拒，human 任意态放行', async () => {
    const sc = makeScenario('d9-complete-gate');
    const R = sc.role;
    const self = { HC_TERMINAL_ID: 't-sup' };
    const lead = { HC_TERMINAL_ID: 't-lead' };
    warmupState(sc);
    assert.equal(rotateCli([R, '--prepare', '--project-root', sc.dir], sc.env, self).status, 0, 'prepare 0');
    {
      const before = JSON.stringify(readStateFile(sc).terminals['t-sup']);
      const r = rotateCli([R, '--complete', '--project-root', sc.dir], sc.env, self);
      const after = JSON.stringify(readStateFile(sc).terminals['t-sup']);
      assert.equal(r.status, 4, `preparing 期老会话自调 complete → 4（实际 ${r.status}）`);
      assert.ok(r.stderr.includes('仅新会话接棒后或宿主机 human 可解标'));
      assert.equal(before, after, 'preparing 自调拒绝零副作用');
      assert.ok(rotate.readRotateLock(sc.dir, R) !== null, '锁未动');
    }
    spawnSync(sc.fakeHc, ['label', 't-sup', 'codinghub.lifecycle=rotating_blocked'], { encoding: 'utf8' });
    assert.equal(rotateCli([R, '--complete', '--project-root', sc.dir], sc.env, self).status, 4, 'rotating_blocked 自调 complete → 4');
    assert.equal(rotateCli([R, '--complete', '--project-root', sc.dir], sc.env, lead).status, 4, 'M 模式 leader 对 blocked 下属 complete → 4（不在介入手段内）');
    const hcHuman = rotateCli([R, '--complete', '--project-root', sc.dir], sc.env);
    assert.equal(hcHuman.status, 0, `human 对 blocked 下属 complete → 0（实际 ${hcHuman.status}）`);
    assert.ok(!('codinghub.lifecycle' in readStateFile(sc).terminals['t-sup'].labels), 'human 解标生效');
  });

  await check('D10 --hard-fallback：hc 终端内调用方拒（退出码 4 零副作用），宿主调用方放行硬切', async () => {
    const sc = makeScenario('d10-hard-fallback', { git: true });
    const R = sc.role;
    const self = { HC_TERMINAL_ID: 't-sup' };
    warmupState(sc);
    assert.equal(rotateCli([R, '--prepare', '--project-root', sc.dir], sc.env, self).status, 0, '再次 prepare 0');
    {
      const before = readStateFile(sc).terminals['t-sup'].fgArgv.join(' ');
      const hfSelf = rotateCli([R, '--exec', '--inline', '--hard-fallback', '--project-root', sc.dir], sc.env, self);
      const after = readStateFile(sc).terminals['t-sup'].fgArgv.join(' ');
      assert.equal(hfSelf.status, 4, `自身带 --hard-fallback → 4（实际 ${hfSelf.status}）`);
      assert.ok(hfSelf.stderr.includes('--hard-fallback'));
      assert.equal(before, after, 'hard-fallback 拒绝零副作用（旧进程未动）');
      assert.equal(rotate.readRotateLock(sc.dir, R)?.phase, 'preparing', '锁仍 preparing');
    }
    const hfHost = rotateCli([R, '--exec', '--inline', '--hard-fallback', '--project-root', sc.dir], sc.env);
    assert.equal(hfHost.status, 0, `宿主 human --hard-fallback 放行（实际 ${hfHost.status}：${hfHost.stderr.trim().slice(0, 160)}）`);
    assert.ok(readStateFile(sc).terminals['t-sup'].fgArgv.join(' ').includes(NEWID), '硬兜底切换成功');
    const cpSelf = rotateCli([R, '--complete', '--project-root', sc.dir], sc.env, self);
    assert.equal(cpSelf.status, 0, `awaiting_new 新会话自调 complete → 0（实际 ${cpSelf.status}）`);
    assert.equal(rotate.readRotateLock(sc.dir, R), null, '自调 complete 后锁删除');
    const leftover = await waitNoProcess((c) => c.includes('rotate.mjs') && c.includes(sc.dir), 15_000);
    assert.deepEqual(leftover, [], '手术进程零遗留');
  });
}

// =====================================================================
console.log('==> [5/9] S3 protocol 模板逐字 + send.mjs 入队 / bypass / --wait / 正常态');
{
  await check('E1 rotate_warn 模板（含 metric 与「阈值」回退）逐字一致', () => {
    const r = buildProtocolMessage({
      root: RUN, fromRole: 'watchdog', toRole: 'leader', type: 'watchdog_alert',
      code: 'rotate_warn', role: 'supervisor', metric: '10.9 MB / DB 74.1 MB',
    });
    assert.equal(r.ok, true);
    assert.equal(r.signed, '[from: watchdog] [WATCHDOG 会话体积警示] supervisor 当前会话存储达 10.9 MB / DB 74.1 MB，建议在本轮任务告一段落后执行会话新生（rotate.mjs supervisor --prepare → 写 .pending-handoff.md → --exec）');
    const r2 = buildProtocolMessage({
      root: RUN, fromRole: 'watchdog', toRole: 'leader', type: 'watchdog_alert', code: 'rotate_warn', role: 'leader',
    });
    assert.ok(r2.signed.includes('[WATCHDOG 会话体积警示] leader 当前会话存储达 阈值，建议在本轮任务告一段落后执行会话新生（rotate.mjs leader --prepare → 写 .pending-handoff.md → --exec）'));
  });
  await check('E2 rotate_blocked 模板（无 / 含 metric 括注）逐字一致', () => {
    const r = buildProtocolMessage({
      root: RUN, fromRole: 'watchdog', toRole: 'human', type: 'watchdog_alert', code: 'rotate_blocked', role: 'leader',
    });
    assert.equal(r.signed, '[from: watchdog] [WATCHDOG 会话新生阻塞] leader rotating_blocked，已暂停自动重试待人工/leader 介入');
    const r2 = buildProtocolMessage({
      root: RUN, fromRole: 'watchdog', toRole: 'leader', type: 'watchdog_alert',
      code: 'rotate_blocked', role: 'supervisor', metric: 'preparing 超时且重试耗尽（2/2）',
    });
    assert.equal(r2.signed, '[from: watchdog] [WATCHDOG 会话新生阻塞] supervisor rotating_blocked（preparing 超时且重试耗尽（2/2）），已暂停自动重试待人工/leader 介入');
  });

  const inboxFiles = (sc) => (existsSync(sc.inboxDir) ? readdirSync(sc.inboxDir).filter((f) => f.endsWith('.json') && !f.startsWith('.')) : []);
  const seedStageDir = (sc) => {
    const stages = join(sc.dir, 'work', 'stages', '001-demo');
    mkdirSync(stages, { recursive: true });
    writeFileSync(join(stages, 'contract.md'), '# 001-demo\n## 目标\n会话新生联动测试阶段。\n## 验收结论\n待验收\n');
  };

  await check('F1 rotating 目标默认 0 秒入队并退出 0（提示语契约原文）', () => {
    const sc = makeScenario('f1-queue', { supervisorLabels: { 'codinghub.lifecycle': 'rotating' } });
    warmupState(sc);
    const out = runScript(SEND_MJS, [sc.role, '入队测试消息', '--project-root', sc.dir], sc.env);
    assert.equal(out.status, 0, `status=${out.status} stderr=${out.stderr}`);
    assert.ok(out.stdout.includes('⏳ 目标 supervisor 当前处于 rotating，消息已入队 .inbox/，新生完成后自动投递'), out.stdout);
  });
  await check('F2 入队文件名 / 字段 / FIFO 字典序与 seq 递增', () => {
    const sc = makeScenario('f2-queue-shape', { supervisorLabels: { 'codinghub.lifecycle': 'rotating' } });
    warmupState(sc);
    const o1 = runScript(SEND_MJS, [sc.role, '第一封排队', '--project-root', sc.dir], sc.env);
    assert.equal(o1.status, 0, o1.stderr);
    const files1 = inboxFiles(sc);
    assert.equal(files1.length, 1, JSON.stringify(files1));
    assert.match(files1[0], /^\d{13}-\d{6}-human\.json$/, files1[0]);
    const j = JSON.parse(readText(join(sc.inboxDir, files1[0])));
    assert.deepEqual(Object.keys(j).sort(), ['from', 'rawType', 'signed', 'to', 'ts']);
    assert.equal(j.from, 'human');
    assert.equal(j.to, sc.role);
    assert.equal(j.rawType, null);
    assert.equal(j.signed, '[from: human] 第一封排队');
    assert.equal(j.ts, Number(files1[0].slice(0, 13)));
    const o2 = runScript(SEND_MJS, [sc.role, '第二封排队', '--project-root', sc.dir], sc.env);
    assert.equal(o2.status, 0);
    const files = inboxFiles(sc).sort();
    assert.equal(files.length, 2);
    assert.ok(files[1] > files[0], '第二封字典序在后（FIFO）');
  });
  await check('F3 rotating_blocked 目标同样 0 秒入队', () => {
    const sc = makeScenario('f3-queue-blocked', { supervisorLabels: { 'codinghub.lifecycle': 'rotating_blocked' } });
    warmupState(sc);
    const o = runScript(SEND_MJS, [sc.role, '阻塞期入队', '--project-root', sc.dir], sc.env);
    assert.equal(o.status, 0, o.stderr);
    assert.ok(o.stdout.includes('⏳ 目标 supervisor 当前处于 rotating_blocked，消息已入队 .inbox/，新生完成后自动投递'), o.stdout);
    assert.equal(inboxFiles(sc).length, 1);
  });
  await check('G1 --bypass-rotate-queue：hc 终端内角色代理被拒（退出码 2 零入队）', () => {
    const sc = makeScenario('g1-bypass-agent', { supervisorLabels: { 'codinghub.lifecycle': 'rotating' } });
    warmupState(sc);
    seedStageDir(sc);
    const o = runScript(SEND_MJS, [sc.role, '--type', 'stage_dispatch', '--stage', '001', '--bypass-rotate-queue', '--project-root', sc.dir], { ...sc.env, HC_TERMINAL_ID: 't-lead' });
    assert.equal(o.status, 2, `status=${o.status} stdout=${o.stdout} stderr=${o.stderr}`);
    assert.ok(o.stderr.includes('--bypass-rotate-queue 仅供 watchdog 系统通道与宿主机 human'), o.stderr);
    assert.equal(inboxFiles(sc).length, 0, '拒发不得入队');
  });
  await check('G2 hc 终端内 leader 正常发 rotating 目标 → 照常入队', () => {
    const sc = makeScenario('g2-agent-queue', { supervisorLabels: { 'codinghub.lifecycle': 'rotating' } });
    warmupState(sc);
    seedStageDir(sc);
    const o = runScript(SEND_MJS, [sc.role, '--type', 'stage_dispatch', '--stage', '001', '--project-root', sc.dir], { ...sc.env, HC_TERMINAL_ID: 't-lead' });
    assert.equal(o.status, 0, o.stderr);
    assert.ok(o.stdout.includes('消息已入队 .inbox/'), o.stdout);
    assert.equal(inboxFiles(sc).length, 1);
    const j = JSON.parse(readText(join(sc.inboxDir, inboxFiles(sc)[0])));
    assert.equal(j.signed, '[from: leader] [STAGE 001] 新阶段契约已立，见 work/stages/001-demo/contract.md', '类型化消息签名正确');
    assert.equal(j.rawType, 'stage_dispatch');
  });
  await check('G3 watchdog 系统通道 bypass → 穿透直投不入队', () => {
    const sc = makeScenario('g3-bypass-watchdog', { supervisorLabels: { 'codinghub.lifecycle': 'rotating' } });
    warmupState(sc);
    const o = runScript(SEND_MJS, [sc.role, '--from', 'watchdog', '--type', 'watchdog_alert', '--code', 'reconcile', '--role', sc.role, '--metric', '待处理交付', '--bypass-rotate-queue', '--project-root', sc.dir], sc.env);
    assert.equal(o.status, 0, o.stderr);
    assert.ok(o.stdout.includes('⏩ 目标 supervisor 当前处于 rotating，--bypass-rotate-queue 系统通道穿透直投'), o.stdout);
    assert.equal(inboxFiles(sc).length, 0, '穿透路径零入队');
    assert.ok(readStateFile(sc).log.some((l) => l.startsWith('send t-sup') && l.includes('[WATCHDOG 对账提醒]')), '应直投假 hc');
  });
  await check('G4 宿主机 human bypass → 穿透直投不入队', () => {
    const sc = makeScenario('g4-bypass-host', { supervisorLabels: { 'codinghub.lifecycle': 'rotating' } });
    warmupState(sc);
    const o = runScript(SEND_MJS, [sc.role, '宿主自由正文穿透测试', '--bypass-rotate-queue', '--project-root', sc.dir], sc.env);
    assert.equal(o.status, 0, o.stderr);
    assert.ok(o.stdout.includes('⏩ 目标 supervisor'), o.stdout);
    assert.equal(inboxFiles(sc).length, 0);
  });
  await check('H1 --wait 轮询解标后正常投递（零入队）', async () => {
    const sc = makeScenario('h1-wait-unblock', { supervisorLabels: { 'codinghub.lifecycle': 'rotating' } });
    warmupState(sc);
    const child = spawn(process.execPath, [SEND_MJS, sc.role, '等待解标后投递', '--wait', '--project-root', sc.dir], {
      env: { ...sc.env, SEND_ROTATE_POLL_MS: '150' }, stdio: ['ignore', 'pipe', 'pipe'],
    });
    CHILD_PROCS.add(child);
    let stdout = '';
    let stderr = '';
    child.stdout.on('data', (d) => { stdout += d; });
    child.stderr.on('data', (d) => { stderr += d; });
    await sleep(600);
    const st = readStateFile(sc);
    delete st.terminals['t-sup'].labels['codinghub.lifecycle'];
    writeState(sc.statePath, st);
    const code = await Promise.race([
      new Promise((res) => child.on('close', res)),
      sleep(20_000).then(() => null),
    ]);
    CHILD_PROCS.delete(child);
    if (code === null) { try { child.kill('SIGKILL'); } catch { /* 已退 */ } }
    assert.equal(code, 0, `exit=${code} stderr=${stderr}`);
    assert.ok(stdout.includes('⏳ 目标 supervisor 当前处于 rotating（--wait 生效），轮询等待新生完成后投递'), stdout);
    assert.ok(stdout.includes('✓ 已投递 → supervisor'), stdout);
    assert.ok(readStateFile(sc).log.some((l) => l.startsWith('send t-sup') && l.includes('等待解标后投递')), '解标后应直投');
    assert.equal(inboxFiles(sc).length, 0, '--wait 不入队');
  });
  await check('H2 --wait 超时 → 转入 .inbox 排队并退出 0（零直投、FIFO 位置正确）', () => {
    const sc = makeScenario('h2-wait-timeout', { supervisorLabels: { 'codinghub.lifecycle': 'rotating' } });
    warmupState(sc);
    const first = runScript(SEND_MJS, [sc.role, '首封排队', '--project-root', sc.dir], sc.env);
    assert.equal(first.status, 0, first.stderr);
    const o = runScript(SEND_MJS, [sc.role, '等待超时转队列', '--wait', '--project-root', sc.dir], { ...sc.env, SEND_ROTATE_WAIT_MS: '800', SEND_ROTATE_POLL_MS: '100' });
    assert.equal(o.status, 0, `status=${o.status} stderr=${o.stderr}`);
    assert.ok(o.stdout.includes('⏳ 目标 supervisor 当前处于 rotating（--wait 生效），轮询等待新生完成后投递…'), o.stdout);
    assert.ok(o.stdout.includes('消息已转入 .inbox/ 排队，解标后自动投递'), o.stdout);
    const files = inboxFiles(sc).sort();
    assert.equal(files.length, 2, JSON.stringify(files));
    assert.ok(files.every((f) => /^\d{13}-\d{6}-human\.json$/.test(f)), files.join(','));
    const queued = JSON.parse(readText(join(sc.inboxDir, files[1])));
    assert.equal(queued.signed, '[from: human] 等待超时转队列');
    assert.ok(files[1] > files[0], '超时转队列文件排在先入队文件之后');
    assert.ok(!readStateFile(sc).log.some((l) => l.startsWith('send t-sup')), '超时路径不得直投');
  });
  await check('I1 正常态直投（不产生 handoffs 目录）+ bypass 旗标无影响', () => {
    const sc = makeScenario('i1-normal');
    warmupState(sc);
    const o = runScript(SEND_MJS, [sc.role, '普通消息', '--project-root', sc.dir], sc.env);
    assert.equal(o.status, 0, o.stderr);
    assert.ok(o.stdout.includes('✓ 已发往 supervisor'), o.stdout);
    assert.ok(!existsSync(join(sc.dir, 'work', 'handoffs')), '正常态不得创建 handoffs 目录');
    const o2 = runScript(SEND_MJS, [sc.role, '普通消息带旗标', '--bypass-rotate-queue', '--project-root', sc.dir], sc.env);
    assert.equal(o2.status, 0, o2.stderr);
    assert.ok(o2.stdout.includes('✓ 已发往 supervisor'), o2.stdout);
  });
}

// =====================================================================
console.log('==> [6/9] S3 revive.mjs：rotating 拒止 / blocked 放行保标签 / all 跳过');
{
  const blockedScenario = () => {
    const sc = makeScenario('j-revive-base');
    warmupState(sc);
    mkdirSync(join(sc.dir, 'work', 'handoffs', sc.role), { recursive: true });
    writeFileSync(sc.lockPath, `${JSON.stringify({
      pid: nextPid(), startedAt: 1, phaseStartedAt: 1, mode: 'auto', phase: 'preparing',
      retryCount: 0, oldNativeId: OLDID, hcTerm: 't-sup', engine: 'claude',
    }, null, 2)}\n`);
    // 死席（state finished）+ rotating 标签
    const st = readStateFile(sc);
    st.terminals['t-sup'].state = 'finished';
    st.terminals['t-sup'].status = null;
    st.terminals['t-sup'].labels['codinghub.lifecycle'] = 'rotating';
    writeState(sc.statePath, st);
    return sc;
  };
  await check('J1 CLI 单席 revive rotating → 退出码 4 + 规定提示语', () => {
    const sc = blockedScenario();
    const o = runScript(REVIVE_MJS, [sc.role, '--project-root', sc.dir], sc.env);
    assert.equal(o.status, 4, `status=${o.status} stdout=${o.stdout} stderr=${o.stderr}`);
    assert.ok(o.stderr.includes('当前处于 rotating 新生中，禁止重启/复活'), o.stderr);
  });
  await check('J2 CLI --recycle rotating → 同样退出码 4 拒止', () => {
    const sc = blockedScenario();
    const o = runScript(REVIVE_MJS, [sc.role, '--recycle', '--project-root', sc.dir], sc.env);
    assert.equal(o.status, 4, `status=${o.status} stderr=${o.stderr}`);
    assert.ok(o.stderr.includes('当前处于 rotating 新生中，禁止重启/复活'), o.stderr);
  });
  await check('J3 CLI all：rotating 席跳过且不算失败（退出码 0）', () => {
    const sc = blockedScenario();
    const o = runScript(REVIVE_MJS, ['all', '--project-root', sc.dir], sc.env);
    assert.equal(o.status, 0, `status=${o.status} stderr=${o.stderr}`);
    assert.ok(o.stdout.includes('当前处于 rotating 新生中，跳过自动复活'), o.stdout);
    assert.ok(o.stdout.includes('已在线'), o.stdout);
  });
  await check('J4 CLI revive rotating_blocked → 放行拉活且 lifecycle 标签原样保留（严禁清除）', () => {
    const sc = makeScenario('j4-blocked-allow');
    warmupState(sc);
    const st = readStateFile(sc);
    st.terminals['t-lead'] = {
      address: 't-lead', name: 't-lead', state: 'finished', pid: nextPid(), fgPid: nextPid(),
      fgArgv: ['claude', '--resume', 'id-lead-old'], status: null, statusMs: null,
      labels: { 'codinghub.lifecycle': 'rotating_blocked' }, cwd: sc.dir, agent: '',
    };
    st.terminals['t-sup'].fgArgv = ['bash'];
    st.terminals['t-sup'].engineArgv = undefined;
    writeState(sc.statePath, st);
    writeFileSync(join(sc.fakeHome, '.claude', 'projects', 'p1', 'id-lead-old.jsonl'), '{"type":"user","message":{"role":"user","content":"x"}}\n');
    const o = runScript(REVIVE_MJS, ['leader', '--project-root', sc.dir], sc.env);
    assert.equal(o.status, 0, `status=${o.status} stdout=${o.stdout} stderr=${o.stderr}`);
    assert.ok(o.stdout.includes('leader 复活完成'), o.stdout);
    const st2 = readStateFile(sc);
    const newLead = st2.terminals.leader;
    assert.ok(newLead, '应重建 leader 终端');
    assert.equal(newLead.labels['codinghub.lifecycle'], 'rotating_blocked', 'rotating_blocked 标签必须保留');
    assert.ok(st2.log.some((l) => l.startsWith('run --name leader') && l.includes('"codinghub.lifecycle":"rotating_blocked"')), 'run 建壳即带标签');
    assert.ok(st2.log.some((l) => l.startsWith('label leader codinghub.lifecycle=rotating_blocked')), '复活成功后应显式回贴标签');
    assert.equal(st2.log.filter((l) => /^label \S+ codinghub\.lifecycle=$/.test(l)).length, 0, '全程零清标签操作');
  });
}

// =====================================================================
console.log('==> [7/9] S3 watchdog --tick：新生接管 / 停手 / 恢复补发 / 分引擎体积警示与冷却');
{
  const runWatchdog = (sc, nowMs, extraEnv = {}) => runScript(WATCHDOG_MJS, ['--tick', '--project-root', sc.dir], {
    ...sc.env, ...extraEnv, WATCHDOG_NO_SEND: '1', WATCHDOG_NOW_MS: String(nowMs),
  });
  const WD_LOCK = (over = {}) => ({
    pid: nextPid(), startedAt: 1, phaseStartedAt: 1, mode: 'auto', phase: 'preparing',
    retryCount: 0, oldNativeId: OLDID, hcTerm: 't-sup', engine: 'claude', ...over,
  });

  await check('K1 preparing 未超时：跳过常规自愈且零动作', () => {
    const sc = makeScenario('k1-fresh');
    warmupState(sc);
    const NOW0 = Date.now();
    const st = readStateFile(sc);
    st.terminals['t-sup'].labels['codinghub.lifecycle'] = 'rotating';
    writeState(sc.statePath, st);
    mkdirSync(dirname(sc.lockPath), { recursive: true });
    writeFileSync(sc.lockPath, `${JSON.stringify(WD_LOCK({ phaseStartedAt: NOW0 - 60 * 1000 }))}\n`);
    const o = runWatchdog(sc, NOW0);
    assert.equal(o.status, 0, o.stderr);
    assert.equal(rotate.readRotateLock(sc.dir, sc.role).retryCount, 0, '不得递增 retryCount');
    assert.equal(readStateFile(sc).terminals['t-sup'].labels['codinghub.lifecycle'], 'rotating', '标签不得变');
    assert.ok(!readStateFile(sc).log.some((l) => l.startsWith('run --name')), '不得拉壳自愈');
    assert.equal(ledgerEvents(sc).length, 0, '零事件');
    assert.ok(!o.stdout.includes('watchdog_revived'), '不得走常规自愈');
  });

  await check('K2 auto preparing 超时：retryCount 递增 + 同壳重试 + 标签保持 rotating', () => {
    const sc = makeScenario('k2-auto-retry', { oldId: 'id-sup-retry2' });
    warmupState(sc);
    const NOW0 = Date.now();
    const st = readStateFile(sc);
    st.terminals['t-sup'].labels['codinghub.lifecycle'] = 'rotating';
    writeState(sc.statePath, st);
    mkdirSync(dirname(sc.lockPath), { recursive: true });
    writeFileSync(sc.lockPath, `${JSON.stringify(WD_LOCK({ phaseStartedAt: NOW0 - 4 * 60 * 1000, oldNativeId: 'id-sup-retry2' }))}\n`);
    writeFileSync(join(sc.fakeHome, '.claude', 'projects', 'p1', 'id-sup-retry2.jsonl'), '{"type":"user","message":{"role":"user","content":"x"}}\n');
    const o = runWatchdog(sc, NOW0);
    assert.equal(o.status, 0, `tick status=${o.status} signal=${o.signal ?? '-'} stderr=${o.stderr.slice(0, 300)} stdout=${o.stdout.slice(0, 300)}`);
    const lock = rotate.readRotateLock(sc.dir, sc.role);
    assert.equal(lock.retryCount, 1, `retryCount 应为 1：${JSON.stringify(lock)}`);
    assert.equal(lock.phaseStartedAt, NOW0, 'phaseStartedAt 应重置为 NOW');
    assert.equal(lock.phase, 'preparing', `phase 应保持 preparing（完整锁：${JSON.stringify(lock)}）`);
    const st2 = readStateFile(sc);
    assert.ok(st2.terminals.supervisor, '应同壳拉活重建 supervisor 终端');
    assert.equal(st2.terminals.supervisor.labels['codinghub.lifecycle'], 'rotating', '重试后标签保持 rotating');
    assert.ok(st2.log.some((l) => l.startsWith('run --name supervisor') && l.includes('"codinghub.lifecycle":"rotating"')), '重建壳带 rotating 标签');
    assert.ok(st2.log.some((l) => l.startsWith('label supervisor codinghub.lifecycle=rotating')), '复活成功后显式回贴标签');
    assert.ok(ledgerEvents(sc).some((l) => l.includes('新生写作超时→同壳重试') && l.includes('1/2')), ledgerEvents(sc).join('\n'));
    assert.ok(o.stdout.includes('--type watchdog_alert --code rotate_retry --role supervisor --metric 1/2'), o.stdout);
    assert.ok(!o.stdout.includes('rotating_blocked'), '重试路径不得切阻塞');
  });

  await check('K3 auto 重试耗尽：切 rotating_blocked + blocked 锁 + 账本事件 + 知会 leader；第二轮停手（不自动第 3 次）', () => {
    const sc = makeScenario('k3-retries-exhausted');
    warmupState(sc);
    const NOW0 = Date.now();
    const st = readStateFile(sc);
    st.terminals['t-sup'].labels['codinghub.lifecycle'] = 'rotating';
    writeState(sc.statePath, st);
    mkdirSync(dirname(sc.lockPath), { recursive: true });
    writeFileSync(sc.lockPath, `${JSON.stringify(WD_LOCK({ phaseStartedAt: NOW0 - 4 * 60 * 1000, retryCount: 2 }))}\n`);
    const o = runWatchdog(sc, NOW0);
    assert.equal(o.status, 0, o.stderr);
    const st2 = readStateFile(sc);
    assert.equal(st2.terminals['t-sup'].labels['codinghub.lifecycle'], 'rotating_blocked', '标签应切 rotating_blocked');
    const lock = rotate.readRotateLock(sc.dir, sc.role);
    assert.equal(lock.blocked, true, '锁应标 blocked:true');
    assert.equal(lock.retryCount, 2, '不得第 3 次重试');
    assert.equal(ledgerMachine(sc).members.supervisor.rotateBlocked, true);
    const evs = ledgerEvents(sc);
    assert.ok(evs.some((l) => l.includes('supervisor 会话新生阻塞（rotating_blocked）') && l.includes('blocked')), evs.join('\n'));
    assert.ok(o.stdout.includes('--type watchdog_alert --code rotate_blocked --role supervisor'), o.stdout, 'M 模式知会 leader');
    assert.ok(!st2.log.some((l) => l.startsWith('run --name')), '重试耗尽不得再拉壳');
    const evCountBefore = ledgerEvents(sc).length;
    const o2 = runWatchdog(sc, NOW0 + 60_000);
    assert.equal(o2.status, 0, o2.stderr);
    assert.equal(ledgerEvents(sc).length, evCountBefore, 'rotating_blocked 期间系统完全停手（零新事件）');
    assert.ok(!readStateFile(sc).log.some((l) => l.startsWith('run --name')), '停手期零自愈');
    assert.equal(ledgerMachine(sc).members.supervisor.rotateBlocked, true, 'rotateBlocked 维持 true');
  });

  await check('K4 force preparing 超时：宿主拉起 rotate --exec --hard-fallback（锁切 awaiting_new、零遗留进程、watchdog 不自行拉壳）', async () => {
    const sc = makeScenario('k4-force-hardfallback');
    warmupState(sc);
    const NOW0 = Date.now();
    const st = readStateFile(sc);
    st.terminals['t-sup'].labels['codinghub.lifecycle'] = 'rotating';
    writeState(sc.statePath, st);
    mkdirSync(dirname(sc.lockPath), { recursive: true });
    writeFileSync(sc.lockPath, `${JSON.stringify(WD_LOCK({ phaseStartedAt: NOW0 - 4 * 60 * 1000, mode: 'force' }))}\n`);
    const o = runWatchdog(sc, NOW0, { ROTATE_ENGINE_WAIT_MS: '400', ROTATE_POLL_MS: '50', ROTATE_STOP_TIMEOUT_MS: '200' });
    assert.equal(o.status, 0, o.stderr);
    assert.ok(ledgerEvents(sc).some((l) => l.includes('新生写作超时（force）')), ledgerEvents(sc).join('\n'));
    let phase = null;
    for (let i = 0; i < 120 && phase !== 'awaiting_new'; i++) {
      await sleep(250);
      phase = rotate.readRotateLock(sc.dir, sc.role)?.phase ?? null;
    }
    assert.equal(phase, 'awaiting_new', 'rotate --exec --hard-fallback 子进程应完成硬切手术（锁切 awaiting_new）');
    assert.ok(readStateFile(sc).terminals['t-sup'].fgArgv.join(' ').includes(NEWID), '硬兜底新会话已拉起');
    const leftover = await waitNoProcess((c) => c.includes('rotate.mjs') && c.includes(sc.dir), 20_000);
    assert.deepEqual(leftover, [], '不得遗留 rotate 子进程');
    assert.ok(!readStateFile(sc).log.some((l) => l.startsWith('run --name supervisor')), 'force 路径由 rotate 脚本手术，watchdog 不得自行拉壳');
  });

  await check('K5 switching 死锁（持锁进程死 + 超时）→ 切 rotating_blocked 并告警', () => {
    const sc = makeScenario('k5-switching-deadlock');
    warmupState(sc);
    const NOW0 = Date.now();
    const st = readStateFile(sc);
    st.terminals['t-sup'].labels['codinghub.lifecycle'] = 'rotating';
    writeState(sc.statePath, st);
    mkdirSync(dirname(sc.lockPath), { recursive: true });
    writeFileSync(sc.lockPath, `${JSON.stringify(WD_LOCK({ phase: 'switching', phaseStartedAt: NOW0 - 6 * 60 * 1000 }))}\n`);
    const o = runWatchdog(sc, NOW0);
    assert.equal(o.status, 0, o.stderr);
    assert.equal(readStateFile(sc).terminals['t-sup'].labels['codinghub.lifecycle'], 'rotating_blocked');
    assert.equal(rotate.readRotateLock(sc.dir, sc.role).blocked, true);
    assert.ok(ledgerEvents(sc).some((l) => l.includes('supervisor 会话新生阻塞（rotating_blocked）')), ledgerEvents(sc).join('\n'));
    assert.ok(o.stdout.includes('--type watchdog_alert --code rotate_blocked --role supervisor'), o.stdout);
    assert.equal(ledgerMachine(sc).members.supervisor.rotateBlocked, true);
  });

  await check('K6 blocked 死席完全停手；新生两态死席不计入全员死暂停', () => {
    const sc = makeScenario('k6-hands-off');
    warmupState(sc);
    const NOW0 = Date.now();
    const st = readStateFile(sc);
    st.terminals['t-sup'].state = 'finished';
    st.terminals['t-sup'].status = null;
    st.terminals['t-sup'].labels['codinghub.lifecycle'] = 'rotating';
    st.terminals['t-lead'] = {
      address: 't-lead', name: 't-lead', state: 'finished', pid: nextPid(), fgPid: nextPid(),
      fgArgv: ['claude', '--resume', 'id-lead-old'], status: null, statusMs: null,
      labels: { 'codinghub.lifecycle': 'rotating_blocked' }, cwd: sc.dir, agent: '',
    };
    writeState(sc.statePath, st);
    mkdirSync(dirname(sc.lockPath), { recursive: true });
    writeFileSync(sc.lockPath, `${JSON.stringify(WD_LOCK({ phaseStartedAt: NOW0 - 60 * 1000 }))}\n`);
    const o = runWatchdog(sc, NOW0);
    assert.equal(o.status, 0, o.stderr);
    const st2 = readStateFile(sc);
    assert.ok(!st2.log.some((l) => l.startsWith('run --name')), '不得自愈拉壳');
    assert.ok(!st2.log.some((l) => l.startsWith('label')), '不得改标签');
    assert.ok(!o.stdout.includes('all_paused'), '全员两态死席不计入全员死暂停');
    assert.ok(!o.stdout.includes('rotate_retry'), 'preparing 未超时不得重试');
    assert.equal(ledgerEvents(sc).length, 0);
    assert.equal(ledgerMachine(sc).members.leader.rotateBlocked, true, 'blocked 席（leader）维持 rotateBlocked=true');
    assert.ok(!ledgerMachine(sc).members.supervisor.rotateBlocked, 'rotating 席不置 rotateBlocked');
  });

  await check('K7 恢复正常态：解除 rotateBlocked + 记解除事件 + 遗留 .inbox 自动补发（坏信让路）', () => {
    const sc = makeScenario('k7-recovery');
    warmupState(sc);
    const NOW0 = Date.now();
    const st = readStateFile(sc);
    st.terminals['t-sup'].state = 'finished';
    st.terminals['t-sup'].status = null;
    st.terminals['t-sup'].labels['codinghub.lifecycle'] = 'rotating_blocked';
    writeState(sc.statePath, st);
    const o1 = runWatchdog(sc, NOW0); // 建立 rotateBlocked=true 基线
    assert.equal(o1.status, 0, o1.stderr);
    // 恢复正常：标签清除、终端复活、遗留信箱（1 封好信 + 1 封坏信）
    const st2 = readStateFile(sc);
    st2.terminals['t-sup'].state = 'live';
    st2.terminals['t-sup'].status = { state: 'idle', msg: '' };
    st2.terminals['t-sup'].labels = {};
    writeState(sc.statePath, st2);
    mkdirSync(sc.inboxDir, { recursive: true });
    writeFileSync(join(sc.inboxDir, '1737000000000-000000-leader.json'), `${JSON.stringify({ ts: 1737000000000, from: 'leader', to: sc.role, signed: '[from: leader] 补发我', rawType: 'nudge' })}\n`);
    writeFileSync(join(sc.inboxDir, '1737000000001-000000-leader.json'), 'not-json{{{');
    const o2 = runWatchdog(sc, NOW0 + 60_000);
    assert.equal(o2.status, 0, o2.stderr);
    assert.equal(ledgerMachine(sc).members.supervisor.rotateBlocked, false, 'rotateBlocked 应解除');
    const evs = ledgerEvents(sc);
    assert.ok(evs.some((l) => l.includes('supervisor 会话新生阻塞告警解除')), evs.join('\n'));
    assert.ok(evs.some((l) => l.includes('.inbox 遗留队列补发') && l.includes('投递 1 封') && l.includes('坏信让路 1')), evs.join('\n'));
    const left = readdirSync(sc.inboxDir);
    assert.equal(left.filter((f) => f.endsWith('.json')).length, 0, `好信应被投递删除，剩：${left.join(',')}`);
    assert.ok(left.some((f) => f.endsWith('.corrupt')), '坏信应改名让路');
    assert.ok(readStateFile(sc).log.some((l) => l.startsWith('send t-sup') && l.includes('补发我')), '补发应经 hc send 投递');
  });

  await check('L1 claude jsonl 超阈值 → rotate_warn；冷却期内不刷屏；冷却过期再报；warnEnabled=false 关闭', () => {
    const sc = makeScenario('l1-warn-cooldown', { oldId: 'idsupjsonlwarn001', settings: { jsonlMb: 1, warnCooldownMin: 60 } });
    writeFileSync(join(sc.fakeHome, '.claude', 'projects', 'p1', 'idsupjsonlwarn001.jsonl'), Buffer.alloc(1572864)); // 1.5 MB ≥ jsonlMb=1
    const NOW0 = Date.now();
    const o1 = runWatchdog(sc, NOW0);
    assert.equal(o1.status, 0, o1.stderr);
    assert.ok(o1.stdout.includes('--type watchdog_alert --code rotate_warn --role supervisor --metric 1.5 MB'), o1.stdout);
    assert.ok(ledgerEvents(sc).some((l) => l.includes('supervisor 会话体积超阈值') && l.includes('1.5 MB')), ledgerEvents(sc).join('\n'));
    const o2 = runWatchdog(sc, NOW0 + 30 * 60 * 1000); // 冷却内
    assert.equal(o2.status, 0, o2.stderr);
    assert.equal(ledgerEvents(sc).filter((l) => l.includes('会话体积超阈值')).length, 1, '冷却期内不得重复警示');
    const o3 = runWatchdog(sc, NOW0 + 61 * 60 * 1000); // 冷却过期
    assert.equal(o3.status, 0, o3.stderr);
    assert.equal(ledgerEvents(sc).filter((l) => l.includes('会话体积超阈值')).length, 2, '冷却过期应再报');
    const scOff = makeScenario('l1-warn-off', { oldId: 'idsupjsonlwarn002', settings: { jsonlMb: 1, warnEnabled: false } });
    const oOff = runWatchdog(scOff, NOW0);
    assert.equal(oOff.status, 0, oOff.stderr);
    assert.equal(ledgerEvents(scOff).filter((l) => l.includes('会话体积超阈值')).length, 0, 'warnEnabled=false 不报');
    assert.ok(!oOff.stdout.includes('rotate_warn'), oOff.stdout);
  });

  await check('L2 agy .db 超 agyDbMb → rotate_warn（伪造 /proc fd 推导 agy 根）', () => {
    const convId = '3f2b1c8e-1111-2222-3333-444455556666';
    const sc = makeScenario('l2-agy-db', {
      engine: 'agy', oldId: convId, supervisorFgPidFix: 50001,
      supervisorFgArgv: ['agy', '--conversation', convId],
      settings: { agyDbMb: 1, agyJsonlMb: 8 },
    });
    const NOW0 = Date.now();
    const procRoot = join(RUN, 'l2-agy-proc');
    const agyRoot = join(RUN, 'l2-agy-root');
    mkdirSync(join(procRoot, '50001', 'fd'), { recursive: true });
    mkdirSync(join(agyRoot, 'presence'), { recursive: true });
    mkdirSync(join(agyRoot, 'conversations'), { recursive: true });
    mkdirSync(join(agyRoot, 'brain', convId, '.system_generated', 'logs'), { recursive: true });
    writeFileSync(join(procRoot, '50001', 'stat'), '50001 (agy) S 1 50001 0 0 -1 0 0 0 0 0 0 0 0 0 0 20 0 1 0 1000 100 1 0 0 0 0 0 0 0 0 0 0 0 0 0 0 0 0 0 0 0 0 0 0 0\n');
    writeFileSync(join(agyRoot, 'presence', 'aaaaaaaa-bbbb-cccc-dddd-eeeeffffffff.lock'), '');
    symlinkSync(join(agyRoot, 'presence', 'aaaaaaaa-bbbb-cccc-dddd-eeeeffffffff.lock'), join(procRoot, '50001', 'fd', '3'));
    writeFileSync(join(agyRoot, 'conversations', `${convId}.db`), Buffer.alloc(1153433)); // 1.1 MB >= agyDbMb=1
    writeFileSync(join(agyRoot, 'brain', convId, '.system_generated', 'logs', 'transcript_full.jsonl'), Buffer.alloc(1048576)); // 1.0 MB < agyJsonlMb=8
    const o = runWatchdog(sc, NOW0, { WATCHDOG_PROC_ROOT: procRoot });
    assert.equal(o.status, 0, o.stderr);
    assert.ok(o.stdout.includes('--type watchdog_alert --code rotate_warn --role supervisor --metric 1.0 MB / DB 1.1 MB'), o.stdout);
    assert.ok(ledgerEvents(sc).some((l) => l.includes('会话体积超阈值') && l.includes('DB 1.1 MB')), ledgerEvents(sc).join('\n'));
  });

  await check('L3 zcode RSS 超 zcodeRssMb → rotate_warn（伪造 /proc status VmRSS）', () => {
    const sc = makeScenario('l3-zcode-rss', {
      engine: 'zcode', oldId: 'sess_zcodeold0001', supervisorFgPidFix: 50002,
      supervisorFgArgv: ['zcode', '--resume', 'sess_zcodeold0001'],
      settings: { zcodeRssMb: 200 },
    });
    const NOW0 = Date.now();
    const procRoot = join(RUN, 'l3-zcode-proc');
    mkdirSync(join(procRoot, '50002'), { recursive: true });
    writeFileSync(join(procRoot, '50002', 'stat'), '50002 (zcode) S 1 50002 0 0 -1 0 0 0 0 0 0 0 0 0 0 20 0 1 0 1000 100 1 0 0 0 0 0 0 0 0 0 0 0 0 0 0 0 0 0 0 0 0 0 0 0\n');
    writeFileSync(join(procRoot, '50002', 'status'), 'Name:\tzcode\nState:\tS (sleeping)\nVmRSS:\t  307200 kB\n');
    const o = runWatchdog(sc, NOW0, { WATCHDOG_PROC_ROOT: procRoot });
    assert.equal(o.status, 0, o.stderr);
    assert.ok(o.stdout.includes('--type watchdog_alert --code rotate_warn --role supervisor --metric RSS 300 MB'), o.stdout);
    assert.ok(ledgerEvents(sc).some((l) => l.includes('会话体积超阈值') && l.includes('RSS 300 MB')), ledgerEvents(sc).join('\n'));
  });
}

// =====================================================================
console.log('==> [8/9] 终验返工回归：S 模式宿主机身份 / 面板权限 / watchdog PTY 直投 / fullAccess 模板档位');
{
  await check('N1 S 模式宿主机（无 HC_TERMINAL_ID）：--prepare / --cancel / 阻塞态 --complete / --force 全部成功（身份修复回归）', async () => {
    const sc = makeScenario('n1-s-host', { mode: 'S' });
    const R = sc.role; // 'agent'
    warmupState(sc);
    const p = rotateCli([R, '--prepare', '--project-root', sc.dir], sc.env);
    assert.equal(p.status, 0, `宿主机 --prepare 退出码 0（实际 ${p.status}：${p.stderr.trim().slice(0, 160)}）`);
    assert.equal(readStateFile(sc).terminals['t-agent'].labels['codinghub.lifecycle'], 'rotating');
    assert.equal(rotate.readRotateLock(sc.dir, R).phase, 'preparing');
    const c = rotateCli([R, '--cancel', '--project-root', sc.dir], sc.env);
    assert.equal(c.status, 0, `宿主机 --cancel 退出码 0（实际 ${c.status}：${c.stderr.trim().slice(0, 160)}）`);
    assert.ok(!('codinghub.lifecycle' in readStateFile(sc).terminals['t-agent'].labels), 'cancel 后标签清除');
    assert.equal(rotate.readRotateLock(sc.dir, R), null, 'cancel 后锁删除');
    // 阻塞态：宿主机 human --complete 放行（修复前 S 模式宿主被误判 agent 遭 4 拒）
    assert.equal(rotateCli([R, '--prepare', '--project-root', sc.dir], sc.env).status, 0, '再次 prepare 0');
    spawnSync(sc.fakeHc, ['label', 't-agent', 'codinghub.lifecycle=rotating_blocked'], { encoding: 'utf8' });
    const cp = rotateCli([R, '--complete', '--project-root', sc.dir], sc.env);
    assert.equal(cp.status, 0, `宿主机阻塞态 --complete 退出码 0（实际 ${cp.status}：${cp.stderr.trim().slice(0, 160)}）`);
    assert.ok(!('codinghub.lifecycle' in readStateFile(sc).terminals['t-agent'].labels), '解标生效');
    assert.equal(rotate.readRotateLock(sc.dir, R), null, '锁已删');
    const f = rotateCli([R, '--force', '--project-root', sc.dir], sc.env, { ROTATE_FORCE_WAIT_MS: '1000' });
    assert.equal(f.status, 0, `宿主机 --force（超时硬兜底）退出码 0（实际 ${f.status}：${f.stderr.trim().slice(0, 200)}）`);
    assert.ok(readStateFile(sc).terminals['t-agent'].fgArgv.join(' ').includes(NEWID), '硬切拉起新会话');
    assert.ok(readText(sc.rosterPath).includes(`| agent | claude | t-agent | ${NEWID} |`), 'roster 第 4 列回写');
    const leftover = await waitNoProcess((cmd) => cmd.includes('rotate.mjs') && cmd.includes(sc.dir), 15_000);
    assert.deepEqual(leftover, [], '手术进程零遗留');
  });

  await check('N2 S 模式 agent 终端内（设 HC_TERMINAL_ID）：--force / --cancel 仍退出 4 零副作用，--prepare 放行，宿主 cancel 对照放行', () => {
    const sc = makeScenario('n2-s-agent-terminal', { mode: 'S' });
    const R = sc.role;
    warmupState(sc);
    const self = { HC_TERMINAL_ID: 't-agent' };
    const deny = (args, label) => {
      const before = readText(sc.statePath);
      const r = rotateCli(args, sc.env, self);
      const after = readText(sc.statePath);
      assert.equal(r.status, 4, `${label} → 退出码 4（实际 ${r.status}：${r.stderr.trim().slice(0, 120)}）`);
      assert.ok(r.stderr.includes('权限拒绝'), `${label} 拒绝提示明确`);
      assert.equal(before, after, `${label} 零副作用（假 hc 状态字节不变）`);
    };
    deny([R, '--force', '--project-root', sc.dir], '终端内 --force（正常态）');
    deny([R, '--cancel', '--project-root', sc.dir], '终端内 --cancel（正常态）');
    const p = rotateCli([R, '--prepare', '--project-root', sc.dir], sc.env, self);
    assert.equal(p.status, 0, `S 模式代理在自身终端内 --prepare 放行（实际 ${p.status}：${p.stderr.trim().slice(0, 160)}）`);
    assert.equal(rotate.readRotateLock(sc.dir, R).mode, 'auto');
    deny([R, '--cancel', '--project-root', sc.dir], '终端内 --cancel（rotating 态）');
    assert.equal(readStateFile(sc).terminals['t-agent'].labels['codinghub.lifecycle'], 'rotating', '拒绝后标签未动');
    const cHost = rotateCli([R, '--cancel', '--project-root', sc.dir], sc.env);
    assert.equal(cHost.status, 0, `对照：宿主机 --cancel 放行（实际 ${cHost.status}）`);
    assert.ok(!('codinghub.lifecycle' in readStateFile(sc).terminals['t-agent'].labels));
  });

  await check('N4 S 模式 rotate_warn：除写账本外经 hc send <agentTerm> 直投代理 PTY（正文与 buildProtocolMessage.signed 全等）', () => {
    const sc = makeScenario('n4-warn-pty', { mode: 'S', oldId: 'idwarnpty0001', settings: { jsonlMb: 1 } });
    writeFileSync(join(sc.fakeHome, '.claude', 'projects', 'p1', 'idwarnpty0001.jsonl'), Buffer.alloc(1572864)); // 1.5 MB ≥ 1
    warmupState(sc);
    const NOW0 = Date.now();
    const o = runScript(WATCHDOG_MJS, ['--tick', '--project-root', sc.dir], { ...sc.env, WATCHDOG_NOW_MS: String(NOW0) });
    assert.equal(o.status, 0, o.stderr);
    const expected = buildProtocolMessage({
      root: sc.dir, fromRole: 'watchdog', toRole: 'agent', type: 'watchdog_alert',
      code: 'rotate_warn', role: 'agent', metric: '1.5 MB',
    }).signed;
    const sends = readStateFile(sc).log.filter((l) => l.startsWith('send '));
    assert.equal(sends.length, 1, `应恰好一次 PTY 投递（实得：${JSON.stringify(sends)}）`);
    assert.match(sends[0], /^send t-agent :: /, '收件终端为 agent 在册 hc 终端');
    assert.ok(sends[0].endsWith(` :: ${expected}`), `PTY 正文与 protocol.mjs signed 全等\n    实得：${sends[0]}\n    期望：send … :: ${expected}`);
    assert.ok(o.stdout.includes('[报 human→账本] --type watchdog_alert --code rotate_warn --role agent --metric 1.5 MB'), '账本记录仍在（[报 human→账本]）');
    assert.ok(ledgerEvents(sc, sc.ledgerPathS).some((l) => l.includes('agent 会话体积超阈值') && l.includes('1.5 MB')), '账本事件已记');
  });

  await check('N5 S 模式 rotate_retry：同壳拉活后经 hc send <roster 最新 hcTerm> 投递 PTY 提醒（正文全等）', () => {
    const sc = makeScenario('n5-retry-pty', { mode: 'S', oldId: 'idsupretrypty001' });
    warmupState(sc);
    const NOW0 = Date.now();
    const st = readStateFile(sc);
    st.terminals['t-agent'].labels['codinghub.lifecycle'] = 'rotating';
    writeState(sc.statePath, st);
    mkdirSync(dirname(sc.lockPath), { recursive: true });
    writeFileSync(sc.lockPath, `${JSON.stringify({
      pid: nextPid(), startedAt: 1, phaseStartedAt: NOW0 - 4 * 60 * 1000, mode: 'auto', phase: 'preparing',
      retryCount: 0, oldNativeId: 'idsupretrypty001', hcTerm: 't-agent', engine: 'claude',
    })}\n`);
    writeFileSync(join(sc.fakeHome, '.claude', 'projects', 'p1', 'idsupretrypty001.jsonl'), '{"type":"user","message":{"role":"user","content":"x"}}\n');
    const o = runScript(WATCHDOG_MJS, ['--tick', '--project-root', sc.dir], { ...sc.env, WATCHDOG_NOW_MS: String(NOW0) });
    assert.equal(o.status, 0, o.stderr);
    const lock = rotate.readRotateLock(sc.dir, 'agent');
    assert.equal(lock.retryCount, 1, `retryCount 应递增为 1（实际 ${JSON.stringify(lock)}）`);
    assert.equal(lock.phaseStartedAt, NOW0, 'phaseStartedAt 重置为 NOW');
    assert.ok(ledgerEvents(sc, sc.ledgerPathS).some((l) => l.includes('新生写作超时→同壳重试') && l.includes('1/2')), ledgerEvents(sc, sc.ledgerPathS).join('\n'));
    assert.ok(o.stdout.includes('[报 human→账本] --type watchdog_alert --code rotate_retry --role agent --metric 1/2'), o.stdout);
    const expected = buildProtocolMessage({
      root: sc.dir, fromRole: 'watchdog', toRole: 'agent', type: 'watchdog_alert',
      code: 'rotate_retry', role: 'agent', metric: '1/2',
    }).signed;
    // 同壳拉活会原子回写 roster「hc终端」列（t-agent → agent），PTY 提醒须投到重读 roster 后的终端
    const sends = readStateFile(sc).log.filter((l) => l.startsWith('send '));
    assert.ok(
      sends.some((l) => l.endsWith(` :: ${expected}`)),
      `应有正文全等的 rotate_retry PTY 投递\n    实得：${JSON.stringify(sends, null, 1)}\n    期望结尾： :: ${expected}`,
    );
    assert.match(sends.find((l) => l.endsWith(` :: ${expected}`)), /^send (t-agent|agent) :: /);
  });

  await check('N6 S 模式 rotate_blocked：仅写账本，不发代理 PTY（零 hc send）', () => {
    const sc = makeScenario('n6-blocked-nopty', { mode: 'S', oldId: 'idsupblocked001' });
    warmupState(sc);
    const NOW0 = Date.now();
    const st = readStateFile(sc);
    st.terminals['t-agent'].labels['codinghub.lifecycle'] = 'rotating';
    writeState(sc.statePath, st);
    mkdirSync(dirname(sc.lockPath), { recursive: true });
    writeFileSync(sc.lockPath, `${JSON.stringify({
      pid: nextPid(), startedAt: 1, phaseStartedAt: NOW0 - 4 * 60 * 1000, mode: 'auto', phase: 'preparing',
      retryCount: 2, oldNativeId: 'idsupblocked001', hcTerm: 't-agent', engine: 'claude',
    })}\n`);
    const o = runScript(WATCHDOG_MJS, ['--tick', '--project-root', sc.dir], { ...sc.env, WATCHDOG_NOW_MS: String(NOW0) });
    assert.equal(o.status, 0, o.stderr);
    assert.equal(readStateFile(sc).terminals['t-agent'].labels['codinghub.lifecycle'], 'rotating_blocked', '标签切 blocked');
    assert.equal(rotate.readRotateLock(sc.dir, 'agent').blocked, true, '锁标 blocked:true');
    assert.equal(ledgerMachine(sc, sc.ledgerPathS).members.agent.rotateBlocked, true);
    assert.ok(o.stdout.includes('[报 human→账本] --type watchdog_alert --code rotate_blocked --role agent'), o.stdout);
    const sends = readStateFile(sc).log.filter((l) => l.startsWith('send '));
    assert.deepEqual(sends, [], `rotate_blocked 不得发代理 PTY（实得：${JSON.stringify(sends)}）`);
  });

  await check('N7 非隔离 + 空 fgArgv + full_access:false：按 standard 模板（无 --dangerously-skip-permissions）拉起新会话', async () => {
    const sc = makeScenario('n7-standard-tpl', { isolated: false, fullAccess: false, supervisorFgArgv: [], launchNeedle: "'claude" });
    const R = sc.role;
    const self = { HC_TERMINAL_ID: 't-sup' };
    warmupState(sc);
    assert.equal(rotateCli([R, '--prepare', '--project-root', sc.dir], sc.env, self).status, 0, 'prepare 0');
    writeFileSync(join(sc.handoffDir, '.pending-handoff.md'), VALID_PENDING);
    const e = rotateCli([R, '--exec', '--inline', '--project-root', sc.dir], sc.env, self);
    assert.equal(e.status, 0, `--exec --inline 退出码 0（实际 ${e.status}：${e.stderr.trim().slice(0, 200)}）`);
    const launchLine = readLog(sc).split('\n').find((l) => l.startsWith('send t-sup ::') && l.includes("'claude'"));
    assert.ok(launchLine, `应存在 standard 模板启动命令的 send 行（日志：${readLog(sc).split('\n').filter((l) => l.startsWith('send')).join(' ⏎ ')})`);
    assert.ok(launchLine.startsWith(`send t-sup ::`), '启动命令发给原壳终端 t-sup');
    assert.ok(!launchLine.includes('--dangerously-skip-permissions'), `standard 档不得带全权限参数（实得：${launchLine}）`);
    assert.ok(readStateFile(sc).terminals['t-sup'].fgArgv.join(' ').includes(NEWID), '新会话已拉起');
    assert.ok(readText(sc.rosterPath).includes(`| supervisor | claude | t-sup | ${NEWID} |`), 'roster 第 4 列回写');
    assert.equal(rotate.readRotateLock(sc.dir, R).phase, 'awaiting_new');
    const leftover = await waitNoProcess((cmd) => cmd.includes('rotate.mjs') && cmd.includes(sc.dir), 15_000);
    assert.deepEqual(leftover, [], '手术进程零遗留');
  });

  await check('N8 对照 full_access:true：同形状按 fullAccess 模板拉起（含 --dangerously-skip-permissions）', async () => {
    const sc = makeScenario('n8-fullaccess-tpl', { isolated: false, fullAccess: true, supervisorFgArgv: [], launchNeedle: "'claude" });
    const R = sc.role;
    const self = { HC_TERMINAL_ID: 't-sup' };
    warmupState(sc);
    assert.equal(rotateCli([R, '--prepare', '--project-root', sc.dir], sc.env, self).status, 0, 'prepare 0');
    writeFileSync(join(sc.handoffDir, '.pending-handoff.md'), VALID_PENDING);
    const e = rotateCli([R, '--exec', '--inline', '--project-root', sc.dir], sc.env, self);
    assert.equal(e.status, 0, `--exec --inline 退出码 0（实际 ${e.status}：${e.stderr.trim().slice(0, 200)}）`);
    const launchLine = readLog(sc).split('\n').find((l) => l.startsWith('send t-sup ::') && l.includes("'claude'"));
    assert.ok(launchLine, '应存在 fullAccess 模板启动命令的 send 行');
    assert.ok(launchLine.includes(`'claude' '--dangerously-skip-permissions'`), `fullAccess 档应带全权限参数（实得：${launchLine}）`);
    assert.ok(readStateFile(sc).terminals['t-sup'].fgArgv.join(' ').includes(NEWID), '新会话已拉起');
    const leftover = await waitNoProcess((cmd) => cmd.includes('rotate.mjs') && cmd.includes(sc.dir), 15_000);
    assert.deepEqual(leftover, [], '手术进程零遗留');
  });
}

// =====================================================================
console.log('==> [9/9] S5 server.mjs /_init/api/rotate/* 鉴权 / CSRF / watch / settings / trigger / 成员新生态 / steer / 告警');
{
  const SRV = join(RUN, 'srv');
  const projT = join(SRV, 'proj-toolbox'); // 无自有 scripts/ → rotate 路径回退工具箱本体（真 rotate.mjs 集成正路径）
  const projO = join(SRV, 'proj-own-scripts'); // M 项目带自有 scripts/rotate.mjs → 项目自有优先（force 用）
  const projS = join(SRV, 'proj-s-mode'); // S 模式项目：面板 trigger auto/cancel/force 全链路（宿主机身份修复回归）
  mkdirSync(join(projT, 'ledger'), { recursive: true });
  mkdirSync(join(projT, 'work', 'status'), { recursive: true });
  mkdirSync(join(projT, 'work', 'handoffs', 'verifier', '.inbox'), { recursive: true });
  mkdirSync(join(projO, 'ledger'), { recursive: true });
  mkdirSync(join(projO, 'scripts'), { recursive: true });
  mkdirSync(join(projO, 'work', 'status'), { recursive: true });
  mkdirSync(join(projS, 'ledger'), { recursive: true });
  mkdirSync(join(projS, 'work', 'status'), { recursive: true });
  mkdirSync(join(projS, 'work', 'runtime'), { recursive: true });
  const PROJ_S_OLD_ID = 'proj-s-agent-old';
  const projSInstance = join(projS, 'instance');
  mkdirSync(join(projSInstance, 'claude'), { recursive: true });
  writeFileSync(join(projS, 'ledger', 'roster.md'), rosterFile(projS, [
    `| agent | claude | t_sa | ${PROJ_S_OLD_ID} | — | — | 🟢 |  |`,
  ], 'S'));
  writeFileSync(join(projT, 'ledger', 'roster.md'), rosterFile(projT, [
    '| leader | claude | t_l | t_l-native | — | — | 🟢 |  |',
    '| supervisor | claude | t_s | t_s-native | — | — | 🟢 |  |',
    '| verifier | codex | t_v | t_v-native | — | — | 🟢 |  |',
    '| auditor | claude | t_x | t_x-native | — | — | 🟢 |  |',
  ]));
  writeFileSync(join(projO, 'ledger', 'roster.md'), rosterFile(projO, [
    '| leader | claude | t_o1 | t_o1-native | — | — | 🟢 |  |',
    '| supervisor | claude | t_o2 | t_o2-native | — | — | 🟢 |  |',
  ]));
  // S 项目隔离实例 run-session.sh（force 手术经原壳重跑该脚本拉起新会话；目录名绝不改名）
  writeFileSync(join(projSInstance, 'run-session.sh'), [
    '#!/usr/bin/env bash',
    `export CLAUDE_CONFIG_DIR='${projSInstance}/claude'`,
    `export FAKE_S_ISOLATION_TOKEN='iso-s-token'`,
    `cd ${projS} || exit 1`,
    `exec claude --dangerously-skip-permissions --resume ${PROJ_S_OLD_ID}`,
    '',
  ].join('\n'));
  writeFileSync(join(projT, 'work', 'handoffs', 'verifier', '.inbox', '0001-verifier.json'), JSON.stringify({ from: 'leader', signed: 'hi' }));
  writeFileSync(join(projT, 'work', 'handoffs', 'verifier', '.inbox', '.hidden.json'), '{}');
  writeFileSync(join(projT, 'work', 'handoffs', 'verifier', '.inbox', 'note.txt'), 'not counted');

  // 项目本地伪造 rotate.mjs（M 项目自有 scripts 优先的路径选择实证；force 用，记录 pid 后睡 60s 等测试收割）
  writeFileSync(join(projO, 'scripts', 'rotate.mjs'), [
    '// 伪造项目本地 rotate.mjs（测试专用，位于隔离临时目录）：验证 trigger force 的路径选择与 detached 拉起',
    "import { appendFileSync, writeFileSync } from 'node:fs';",
    `const st = ${JSON.stringify(SRV)};`,
    'appendFileSync(st + "/fake-rotate.log", "invoked " + JSON.stringify(process.argv.slice(2)) + "\\n");',
    'if (process.argv.includes("--force")) {',
    '  writeFileSync(st + "/fake-rotate.pid", String(process.pid));',
    '  setTimeout(() => process.exit(0), 60000);',
    '} else {',
    '  appendFileSync(st + "/fake-rotate.log", "unexpected-non-force-invocation\\n");',
    '  process.exit(9);',
    '}',
    '',
  ].join('\n'));

  // claude 假会话库：t_l-native.jsonl = 5 MiB → measureSessionStorage 应出 "5.0 MB"
  mkdirSync(join(SRV, '.claude', 'projects', 'fakeproj'), { recursive: true });
  writeFileSync(join(SRV, '.claude', 'projects', 'fakeproj', 't_l-native.jsonl'), Buffer.alloc(5 * 1024 * 1024, 'x'));

  // 假 hc（原子写 + 抢锁串行；getFail 含 t_x → 探测失败回落断言用）
  const srvStatePath = join(SRV, 'fake-hc-state.json');
  const srvLogPath = join(SRV, 'fake-hc.log');
  const srvPidsPath = join(SRV, 'fake-hc-pids.log');
  const fakeHcBin = writeFakeHc(SRV, {
    statePath: srvStatePath,
    logPath: srvLogPath,
    pidsPath: srvPidsPath,
    embed: {
      cwd: SRV,
      newArgv: ['claude', '--resume', 'new-native'],
      launchNeedle: 'run-session.sh', // 仅供 M11 force 手术（t_sa 经原壳 run-session.sh 拉新）；其余场景无手术路径 send
      ghostPid: nextPid(),
      runPid: nextPid(),
      getFail: ['t_x'],
      weirdShell: false,
      terminals: {
        t_l: { pid: nextPid(), fgArgv: ['claude', '--resume', 't_l-native'], labels: {} },
        t_s: { pid: nextPid(), fgArgv: ['claude', '--resume', 't_s-native'], labels: { 'codinghub.lifecycle': 'rotating' } },
        t_v: { pid: nextPid(), fgArgv: ['codex', 'resume', 't_v-native'], labels: { 'codinghub.lifecycle': 'rotating_blocked' } },
        t_zc: { pid: nextPid(), fgArgv: ['zcode', '--mode', 'yolo', '--resume', 'sess_zc0001'], agent: 'bash', labels: {} },
        t_pi: { pid: nextPid(), fgArgv: ['pi', '--session', 'pi-sess-1'], agent: 'pi', labels: {} },
        t_o1: { pid: nextPid(), fgArgv: ['claude', '--resume', 't_o1-native'], labels: {} },
        t_o2: { pid: nextPid(), fgArgv: ['claude', '--resume', 't_o2-native'], labels: {} },
        t_sa: {
          pid: nextPid(),
          fgArgv: ['claude', '--dangerously-skip-permissions', '--resume', PROJ_S_OLD_ID],
          labels: { 'agent_panel.instance_dir': projSInstance, 'agent_panel.session_id': PROJ_S_OLD_ID },
        },
      },
    },
  });
  PIDS_LOGS.push(srvPidsPath);

  // 鉴权装置（预置 drive + watch 白名单 Token）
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
      { dir: projT, mode: 'M', time: '2026-11-25T00:00:00Z' },
      { dir: projO, mode: 'M', time: '2026-11-25T00:00:00Z' },
      { dir: projS, mode: 'S', time: '2026-11-25T00:00:00Z' },
    ],
  }));
  const driveToken = 's021-s6-drive-token-abcdef123456';
  const watchToken = 's021-s6-watch-token-abcdef123456';
  writeFileSync(devicesFile, JSON.stringify({
    version: 1,
    devices: [
      { id: 'dev-drive-1', label: 'Test Drive', role: 'drive', source: 'codinghub', token_hash: createHash('sha256').update(driveToken).digest('hex'), created_at: new Date().toISOString() },
      { id: 'dev-watch-1', label: 'Test Watch', role: 'watch', source: 'codinghub', token_hash: createHash('sha256').update(watchToken).digest('hex'), created_at: new Date().toISOString() },
    ],
    revoked: {},
  }));

  const mockOvis = http.createServer((req, res) => {
    res.writeHead(200, { 'Content-Type': 'text/plain; charset=utf-8' });
    res.end(`MOCK_OVIS:${req.url}`);
  });
  const upstreamPort = await listenServer(mockOvis);
  const probeSrv = http.createServer();
  const port = await listenServer(probeSrv);
  probeSrv.close();
  assert.notEqual(port, 7320, '临时服务端口绝不能是现网 7320');

  let srvStderr = '';
  let serverProc = null;
  let forcePid = null;
  try {
    serverProc = spawn(process.execPath, [SERVER_MJS], {
      cwd: SRV,
      env: {
        ...process.env,
        HOME: SRV, // 临时 HOME（会话库 / expandTilde / 假 hc 状态全落隔离目录）
        INITIALIZER_PORT: String(port), // 随机端口，绝不为 7320
        INITIALIZER_ALLOWED_ROOTS: SRV, // 浏览/触发白名单圈定在隔离目录内
        CODINGHUB_WATCHDOG_INTERVAL_MS: '3600000', // 调度间隔拉长，杜绝测试期间后台 tick 干扰
        WATCHDOG_NO_SEND: '1', // 启动期在册项目 tick 不外发任何告警
        // rotate 子进程（trigger 拉起）继承的计时旋钮：S 项目 force 手术限时 1.5s + 各阶段快速轮询
        ROTATE_FORCE_WAIT_MS: '1500',
        ...POLL_ENV,
        OVIS_URL: `http://127.0.0.1:${upstreamPort}`,
        OVIS_ENV_FILE: ovisEnvFile,
        OVIS_DEVICES_FILE: ovisDevicesFile,
        CODINGHUB_AUTH_FILE: authFile,
        CODINGHUB_DEVICES_FILE: devicesFile,
        CODINGHUB_PROJECTS_FILE: projectsFile,
        CODINGHUB_BACKUP_DIR: join(SRV, 'backups'), // I-027 隔离清单
        CODINGHUB_ROTATE_SETTINGS_FILE: join(SRV, 'rotate-settings.json'),
        AGENT_PANEL_MANAGED: '0', // 不托管 agent-panel（防误删宿主机 socket）
        AGENT_PANEL_UNIX_SOCKET: join(SRV, 'agent-panel.sock'),
        CODINGHUB_PANEL_AUTOSTART: '0',
        HC_BIN: fakeHcBin,
      },
      stdio: ['ignore', 'pipe', 'pipe'],
    });
    CHILD_PROCS.add(serverProc);
    serverProc.stderr.on('data', (c) => { srvStderr += c.toString(); });
    serverProc.stdout.on('data', () => {});
    await waitForHealth(port);
    await sleep(1500); // 等启动期在册项目 watchdog --tick 子进程写完账本，消除并发干扰

    const sameOrigin = {
      Host: `127.0.0.1:${port}`,
      Origin: `http://127.0.0.1:${port}`,
      'Sec-Fetch-Site': 'same-origin',
      'Content-Type': 'application/json',
    };
    const authed = { ...sameOrigin, Cookie: `ch_device=${driveToken}` };
    const watchAuthed = { ...sameOrigin, Cookie: `ch_device=${watchToken}` };
    const post = (path, body, headers = authed) => httpReq(port, { method: 'POST', path, headers, body: JSON.stringify(body) });
    const rotateApi = (p) => `/_init${p}`;

    await check('M1 鉴权 401×4 / 跨站 CSRF 403×3 / watch 只读 403×3 / watch GET 放行 / 非 JSON 415', async () => {
      const rG = await httpReq(port, { path: rotateApi('/api/rotate/settings') });
      assert.equal(rG.status, 401, 'GET settings 未鉴权必须 401');
      for (const p of ['/api/rotate/settings', '/api/rotate/settings/reset', '/api/rotate/trigger']) {
        const r = await post(rotateApi(p), {}, sameOrigin);
        assert.equal(r.status, 401, `POST ${p} 未鉴权必须 401`);
      }
      for (const p of ['/api/rotate/settings', '/api/rotate/settings/reset', '/api/rotate/trigger']) {
        const r = await httpReq(port, {
          method: 'POST', path: rotateApi(p),
          headers: { ...sameOrigin, Cookie: `ch_device=${driveToken}`, 'Sec-Fetch-Site': 'cross-site' },
          body: '{}',
        });
        assert.equal(r.status, 403, `POST ${p} 跨站必须 403`);
      }
      for (const p of ['/api/rotate/settings', '/api/rotate/settings/reset', '/api/rotate/trigger']) {
        const r = await post(rotateApi(p), {}, watchAuthed);
        assert.equal(r.status, 403, `POST ${p} watch 只读角色必须 403`);
        assert.equal(JSON.parse(r.body).code, 'forbidden_watch_role');
      }
      const rWatchGet = await httpReq(port, { path: rotateApi('/api/rotate/settings'), headers: watchAuthed });
      assert.equal(rWatchGet.status, 200, 'watch 角色可读 settings');
      const rCt = await httpReq(port, { method: 'POST', path: rotateApi('/api/rotate/settings'), headers: { ...authed, 'Content-Type': 'text/plain' }, body: '{}' });
      assert.equal(rCt.status, 415, '非 JSON Content-Type 必须 415');
    });

    await check('M2 GET /api/rotate/settings 形状：{ ok, settings, defaults, path } 且 9 键齐全', async () => {
      const rS = await httpReq(port, { path: rotateApi('/api/rotate/settings'), headers: authed });
      assert.equal(rS.status, 200);
      const jS = JSON.parse(rS.body);
      assert.equal(jS.ok, true);
      assert.deepEqual(Object.keys(jS.settings).sort(), ['agyDbMb', 'agyJsonlMb', 'jsonlMb', 'maxPrepareRetries', 'prepareTimeoutMin', 'switchDeadlockMin', 'warnCooldownMin', 'warnEnabled', 'zcodeRssMb']);
      assert.deepEqual(jS.settings, jS.defaults, '新文件 settings 等于 defaults');
      assert.equal(jS.path, join(SRV, 'rotate-settings.json'));
    });

    await check('M3 POST settings 保存持久化 / 非法值 400 带原因 / 越界钳制 / reset 恢复默认', async () => {
      const rSave = await post(rotateApi('/api/rotate/settings'), { settings: { agyDbMb: 123, warnEnabled: false } });
      assert.equal(rSave.status, 200);
      const jSave = JSON.parse(rSave.body);
      assert.equal(jSave.ok, true);
      assert.equal(jSave.settings.agyDbMb, 123);
      assert.equal(jSave.settings.warnEnabled, false);
      const rAgain = JSON.parse((await httpReq(port, { path: rotateApi('/api/rotate/settings'), headers: authed })).body);
      assert.equal(rAgain.settings.agyDbMb, 123, '已持久化');
      assert.equal(readJson(join(SRV, 'rotate-settings.json')).agyDbMb, 123, '盘上文件已更新');
      for (const [bad, why] of [
        [{ agyDbMb: '50' }, '数值键传字符串'],
        [{ agyDbMb: null }, '数值键传 null'],
        [{ nope: 1 }, '未知键'],
        [{ warnEnabled: 'yes' }, 'warnEnabled 非布尔'],
      ]) {
        const r = await post(rotateApi('/api/rotate/settings'), { settings: bad });
        assert.equal(r.status, 400, `非法（${why}）必须 400`);
        assert.ok(JSON.parse(r.body).error.includes('失败'), `400 带原因（${why}）`);
      }
      const rStill = JSON.parse((await httpReq(port, { path: rotateApi('/api/rotate/settings'), headers: authed })).body);
      assert.equal(rStill.settings.agyDbMb, 123, '被拒写入后文件不变');
      const rClamp = await post(rotateApi('/api/rotate/settings'), { settings: { zcodeRssMb: 1 } });
      assert.equal(JSON.parse(rClamp.body).settings.zcodeRssMb, 128, '越界钳制到下限');
      const rReset = await post(rotateApi('/api/rotate/settings/reset'), {});
      assert.equal(rReset.status, 200);
      const jReset = JSON.parse(rReset.body);
      assert.equal(jReset.ok, true);
      assert.deepEqual(jReset.settings, jReset.defaults ?? rAgain.defaults, 'reset 返回默认值');
      const rResetWatch = await post(rotateApi('/api/rotate/settings/reset'), {}, watchAuthed);
      assert.equal(rResetWatch.status, 403, 'watch 角色无权 reset');
    });

    await check('M4 trigger 入参校验：非法 mode / 不在册角色 / human / 未初始化项目 → 400，白名单外目录 → 403', async () => {
      const bad = [
        [{ dir: projT, role: 'leader', mode: 'bogus' }, 400, '非法 mode'],
        [{ dir: projT, role: 'ghost', mode: 'auto' }, 400, '角色不在 roster'],
        [{ dir: projT, role: 'human', mode: 'auto' }, 400, 'human 角色'],
        [{ dir: '/etc', role: 'leader', mode: 'auto' }, 403, '白名单外目录'],
        [{ dir: join(SRV, 'empty-proj'), role: 'leader', mode: 'auto' }, 400, '未初始化项目'],
      ];
      for (const [b, want, why] of bad) {
        const r = await post(rotateApi('/api/rotate/trigger'), b);
        assert.equal(r.status, want, `trigger ${why} 必须 ${want}`);
      }
    });

    await check('M5 /api/watchdogs 成员新生态三字段：lifecycle / storageLabel / inboxCount（含探测失败回落）', async () => {
      const rW = await httpReq(port, { path: '/_init/api/watchdogs', headers: authed });
      assert.equal(rW.status, 200);
      const jW = JSON.parse(rW.body);
      const pT = jW.projects.find((p) => p.dir === projT);
      assert.ok(pT, 'projT 在册');
      const byRole = Object.fromEntries(pT.members.map((m) => [m.role, m]));
      for (const m of Object.values(byRole)) {
        for (const k of ['lifecycle', 'storageLabel', 'inboxCount']) assert.ok(k in m, `成员 ${m.role} 缺 ${k}`);
      }
      assert.equal(byRole.leader.lifecycle, null);
      assert.equal(byRole.leader.storageLabel, '5.0 MB', 'claude transcript 5MiB → 5.0 MB');
      assert.equal(byRole.leader.inboxCount, 0);
      assert.equal(byRole.supervisor.lifecycle, 'rotating');
      assert.equal(byRole.verifier.lifecycle, 'rotating_blocked');
      assert.equal(byRole.verifier.inboxCount, 1, '仅非隐藏 .json 计数');
      assert.deepEqual(
        { l: byRole.auditor.lifecycle, s: byRole.auditor.storageLabel, i: byRole.auditor.inboxCount },
        { l: null, s: null, i: 0 },
        'hc 探测失败回落 null/0 且不中断整表扫描',
      );
      const pO = jW.projects.find((p) => p.dir === projO);
      assert.ok(pO && pO.members.length === 2 && pO.members.every((m) => m.lifecycle === null && m.inboxCount === 0), 'projO 成员全正常态');
    });

    await check('M6 trigger auto：真 rotate --prepare 正路径（退出 0 + 锁 / 标签 / 大字喊话三实证 + 扫描转 rotating）', async () => {
      const t0 = Date.now();
      const rAuto = await post(rotateApi('/api/rotate/trigger'), { dir: projT, role: 'leader', mode: 'auto' });
      assert.equal(rAuto.status, 200);
      const jAuto = JSON.parse(rAuto.body);
      assert.equal(jAuto.ok, true, `auto ok：${jAuto.output || jAuto.error}`);
      assert.equal(jAuto.exitCode, 0);
      assert.equal(jAuto.shoutSent, true);
      assert.ok(jAuto.output.includes('已挂 rotating'), '真 rotate.mjs 输出');
      assert.ok(Date.now() - t0 < 25_000, `同步 prepare 有界（${Date.now() - t0}ms）`);
      const lockFile = join(projT, 'work', 'handoffs', 'leader', '.rotate.lock');
      assert.ok(existsSync(lockFile), '真 rotate.mjs 已写锁');
      assert.equal(readJson(lockFile).mode, 'auto');
      const calls = readText(srvLogPath);
      assert.ok(calls.includes('label t_l codinghub.lifecycle=rotating'), 'hc label 已设');
      const shout = readText(`${srvStatePath}.send-t_l-1.txt`);
      assert.ok(shout.startsWith('# 🔄 正在进行会话新生，请稍候约 1 分钟'), '喊话首行大字');
      assert.ok(shout.includes('work/handoffs/leader/.pending-handoff.md'), '喊话指明草稿路径');
      assert.ok(shout.includes('rotate.mjs leader --exec'), '喊话指明 --exec');
      const rW2 = JSON.parse((await httpReq(port, { path: '/_init/api/watchdogs', headers: authed })).body);
      const leader2 = rW2.projects.find((p) => p.dir === projT).members.find((m) => m.role === 'leader');
      assert.equal(leader2.lifecycle, 'rotating', '扫描转 rotating');
    });

    await check('M7 trigger cancel：真 rotate --cancel 正路径（标签清除 + 锁删 + 扫描回 null）', async () => {
      const rCancel = await post(rotateApi('/api/rotate/trigger'), { dir: projT, role: 'supervisor', mode: 'cancel' });
      assert.equal(rCancel.status, 200);
      const jCancel = JSON.parse(rCancel.body);
      assert.equal(jCancel.ok, true, `cancel ok：${jCancel.output || jCancel.error}`);
      assert.equal(jCancel.exitCode, 0);
      assert.ok(jCancel.output.includes('新生已取消'), '真 cancel 输出');
      const st = readStateFile({ statePath: srvStatePath });
      assert.ok(!st.terminals.t_s.labels['codinghub.lifecycle'], '标签已清除');
      assert.ok(readText(srvLogPath).includes('label t_s codinghub.lifecycle='), '清标签调用有痕');
      assert.ok(!existsSync(join(projT, 'work', 'handoffs', 'supervisor', '.rotate.lock')));
      const rW3 = JSON.parse((await httpReq(port, { path: '/_init/api/watchdogs', headers: authed })).body);
      const sup3 = rW3.projects.find((p) => p.dir === projT).members.find((m) => m.role === 'supervisor');
      assert.equal(sup3.lifecycle, null, 'supervisor 回正常态');
    });

    await check('M8 trigger force：detached 立即返回 started+pid / 项目自有 scripts 优先 / 409 防重 / 子进程可收割', async () => {
      const f0 = Date.now();
      const rForce = await post(rotateApi('/api/rotate/trigger'), { dir: projO, role: 'supervisor', mode: 'force' });
      const fElapsed = Date.now() - f0;
      assert.equal(rForce.status, 200);
      const jForce = JSON.parse(rForce.body);
      assert.equal(jForce.ok, true);
      assert.equal(jForce.started, true, 'force 立即返回已启动');
      assert.ok(Number.isInteger(jForce.pid), 'pid 在场');
      assert.ok(fElapsed < 10_000, `force 响应快速（${fElapsed}ms）`);
      const pidFile = join(SRV, 'fake-rotate.pid');
      for (let i = 0; i < 50 && !existsSync(pidFile); i++) await sleep(100);
      assert.ok(existsSync(pidFile), '项目自有 scripts/rotate.mjs 被调起（非工具箱本体）');
      forcePid = Number(readFileSync(pidFile, 'utf8'));
      assert.equal(forcePid, jForce.pid, 'spawn pid 一致');
      assert.ok(pidAlive(forcePid), 'force 子进程收割前存活');
      const rForce2 = await post(rotateApi('/api/rotate/trigger'), { dir: projO, role: 'supervisor', mode: 'force' });
      assert.equal(rForce2.status, 409, '重复 force 必须 409 防重');
      try { process.kill(forcePid, 'SIGKILL'); } catch { /* 已退 */ }
      await sleep(150);
      assert.ok(!pidAlive(forcePid), 'force 子进程已收割');
      forcePid = null;
      const flog = readText(join(SRV, 'fake-rotate.log'));
      assert.ok(flog.includes('--force'), '伪造脚本收到 --force');
      assert.ok(!flog.includes('--prepare'), '无误触发工具箱 --prepare');
    });

    await check('M9 steer 引擎映射：zcode 与 pi 均解析为 esc（/​_portal/api/pane/keys 正路径）', async () => {
      const rZc = await httpReq(port, {
        method: 'POST', path: '/_portal/api/pane/keys', headers: authed,
        body: JSON.stringify({ pane_id: 't_zc', action: 'steer' }),
      });
      assert.equal(rZc.status, 200);
      assert.deepEqual(JSON.parse(rZc.body), { ok: true, pane_id: 't_zc', engine: 'zcode', key: 'esc' });
      const rPi = await httpReq(port, {
        method: 'POST', path: '/_portal/api/pane/keys', headers: authed,
        body: JSON.stringify({ pane_id: 't_pi', action: 'steer' }),
      });
      assert.equal(rPi.status, 200);
      assert.deepEqual(JSON.parse(rPi.body), { ok: true, pane_id: 't_pi', engine: 'pi', key: 'esc' });
      const st = readStateFile({ statePath: srvStatePath });
      assert.ok(st.log.some((l) => l.startsWith('keys t_zc esc')), 'zcode 已发 esc 键');
      assert.ok(st.log.some((l) => l.startsWith('keys t_pi esc')), 'pi 已发 esc 键');
    });

    await check('M10 /api/alerts 阻塞事件识别与 rotateBlocked=false 自动解除', async () => {
      const wdFile = join(projT, 'work', 'status', 'watchdog.md');
      writeFileSync(wdFile, [
        'state: running',
        '<!-- machine {"members":{"supervisor":{"rotateBlocked":true},"verifier":{"rotateBlocked":true}}} -->',
        '| 2026-11-25 10:00:00 | supervisor 会话新生阻塞（rotating_blocked） | blocked｜preparing 超 3min |',
        '',
      ].join('\n'));
      const rA1 = JSON.parse((await httpReq(port, { path: '/_init/api/alerts', headers: authed })).body);
      const a1 = rA1.alerts.filter((a) => a.dir === projT);
      assert.equal(a1.length, 1, 'blocked 事件浮出为顶栏告警');
      assert.ok(a1[0].event.includes('会话新生阻塞'), `事件文本：${a1[0].event}`);
      assert.ok(a1[0].event.includes('rotating_blocked'));
      assert.ok(a1[0].detail.includes('blocked'));
      writeFileSync(wdFile, [
        'state: running',
        '<!-- machine {"members":{"supervisor":{"rotateBlocked":false},"verifier":{"rotateBlocked":false}}} -->',
        '| 2026-11-25 10:05:00 | supervisor 会话新生阻塞告警解除 | lifecycle 标签已清，恢复正常监控 |',
        '| 2026-11-25 10:00:00 | supervisor 会话新生阻塞（rotating_blocked） | blocked｜preparing 超 3min |',
        '',
      ].join('\n'));
      const rA2 = JSON.parse((await httpReq(port, { path: '/_init/api/alerts', headers: authed })).body);
      assert.equal(rA2.alerts.filter((a) => a.dir === projT).length, 0, 'rotateBlocked=false 自动解除过滤');
    });

    await check('M11 终验返工回归：trigger 对 S 模式项目 auto / cancel / force 全部成功（宿主机身份修复；force 走真 rotate.mjs 完成手术）', async () => {
      const sState = () => readStateFile({ statePath: srvStatePath });
      const sLog = () => { try { return readText(srvLogPath); } catch { return ''; } };
      const agentLock = join(projS, 'work', 'handoffs', 'agent', '.rotate.lock');
      const agentRoster = join(projS, 'ledger', 'roster.md');
      const agentTerm = () => sState().terminals.t_sa;
      const scanAgentLifecycle = async () => {
        const jW = JSON.parse((await httpReq(port, { path: '/_init/api/watchdogs', headers: authed })).body);
        const pS = jW.projects.find((p) => p.dir === projS);
        assert.ok(pS, 'projS 在册');
        return pS.members.find((m) => m.role === 'agent')?.lifecycle;
      };
      // —— auto：面板剥 HC_TERMINAL_ID → rotate.mjs 以宿主机 human 身份对 S 项目 --prepare（修复前误判 agent 遭 4 拒）
      const rAuto = await post(rotateApi('/api/rotate/trigger'), { dir: projS, role: 'agent', mode: 'auto' });
      assert.equal(rAuto.status, 200);
      const jAuto = JSON.parse(rAuto.body);
      assert.equal(jAuto.ok, true, `S 项目 auto ok：${jAuto.output || jAuto.error}`);
      assert.equal(jAuto.exitCode, 0);
      assert.equal(jAuto.shoutSent, true);
      assert.ok(jAuto.output.includes('已挂 rotating'), '真 rotate.mjs 输出');
      assert.equal(readJson(agentLock).mode, 'auto', '锁已写 mode=auto');
      assert.equal(agentTerm().labels['codinghub.lifecycle'], 'rotating', 'hc 标签已设 rotating');
      const shout = readText(`${srvStatePath}.send-t_sa-1.txt`);
      assert.ok(shout.startsWith('# 🔄 正在进行会话新生，请稍候约 1 分钟'), '大字喊话首行');
      assert.ok(shout.includes('work/handoffs/agent/.pending-handoff.md'), '喊话指明草稿路径');
      assert.ok(shout.includes('rotate.mjs agent --exec'), '喊话指明 --exec');
      assert.equal(await scanAgentLifecycle(), 'rotating', '扫描转 rotating');
      // —— cancel：宿主机 human 对 S 项目解标
      const rCancel = await post(rotateApi('/api/rotate/trigger'), { dir: projS, role: 'agent', mode: 'cancel' });
      assert.equal(rCancel.status, 200);
      const jCancel = JSON.parse(rCancel.body);
      assert.equal(jCancel.ok, true, `S 项目 cancel ok：${jCancel.output || jCancel.error}`);
      assert.equal(jCancel.exitCode, 0);
      assert.ok(jCancel.output.includes('新生已取消'));
      assert.ok(!('codinghub.lifecycle' in agentTerm().labels), '标签已清除');
      assert.ok(sLog().includes('label t_sa codinghub.lifecycle='), '清标签调用有痕');
      assert.ok(!existsSync(agentLock), '锁已删');
      assert.equal(await scanAgentLifecycle(), null, '扫描回正常态');
      // —— force：detached 真手术（宿主机 human 放行；ROTATE_FORCE_WAIT_MS=1.5s 超时硬兜底 → 经隔离 run-session.sh 拉新）
      const f0 = Date.now();
      const rForce = await post(rotateApi('/api/rotate/trigger'), { dir: projS, role: 'agent', mode: 'force' });
      const fElapsed = Date.now() - f0;
      assert.equal(rForce.status, 200);
      const jForce = JSON.parse(rForce.body);
      assert.equal(jForce.ok, true, `S 项目 force 启动：${jForce.error || ''}`);
      assert.equal(jForce.started, true);
      assert.ok(Number.isInteger(jForce.pid), 'pid 在场');
      assert.ok(fElapsed < 10_000, `force 立即返回（${fElapsed}ms）`);
      // 宿主机身份实证：force 子进程先落 rotating 标签（修复前 agent 身份在此即遭 4 拒、标签永不出现）；
      // 轮询只看 force 启动后的新增日志段（auto 阶段的历史标签行不得抢先命中）
      const logMark = sLog().length;
      let labeled = false;
      for (let i = 0; i < 150 && !labeled; i++) {
        await sleep(100);
        labeled = sLog().slice(logMark).includes('label t_sa codinghub.lifecycle=rotating');
      }
      assert.ok(labeled, `force 子进程（宿主机身份）成功挂 rotating（S 项目权限修复实证）；新增日志：${sLog().slice(logMark).slice(0, 400)}`);
      assert.equal(agentTerm().labels['codinghub.lifecycle'], 'rotating', 'force 后 t_sa 标签应为 rotating');
      // 手术完成实证：锁切 awaiting_new + 原壳标签回写新原生 ID + run-session.sh 换新 ID 且目录未改名
      let phase = null;
      for (let i = 0; i < 120 && phase !== 'awaiting_new'; i++) {
        await sleep(250);
        phase = existsSync(agentLock) ? (readJson(agentLock).phase ?? null) : null;
      }
      assert.equal(phase, 'awaiting_new', `force 手术完成（锁 phase 实际：${phase}；子进程输出见 srv 日志）`);
      assert.ok(agentTerm().fgArgv.join(' ').includes('new-native'), '新会话前台已拉起');
      assert.ok(readText(agentRoster).includes(`| agent | claude | t_sa | new-native |`), 'S 项目 roster 第 4 列回写新 ID');
      const sRs = readText(join(projSInstance, 'run-session.sh'));
      assert.equal(dirname(join(projSInstance, 'run-session.sh')), projSInstance, '隔离目录未改名');
      assert.ok(sRs.includes('FAKE_S_ISOLATION_TOKEN'), '隔离 env 行零触碰');
      const sRsPlain = sRs.replace(/'/g, '');
      assert.match(sRsPlain, /^exec claude --dangerously-skip-permissions --resume new-native$/m, `exec 行回写新会话 ID（实得：${sRsPlain.trim().split('\n').pop()}）`);
      assert.ok(!sRs.includes(PROJ_S_OLD_ID), '旧会话 ID 已剥除');
      assert.ok(sLog().includes('interrupt t_sa'), 'force 先强停当前任务');
      // 收割 detached force 子进程（手术已自然完成，兜底清扫）
      const leftover = await waitNoProcess((cmd) => cmd.includes('rotate.mjs') && cmd.includes(projS), 20_000);
      assert.deepEqual(leftover, [], 'force 子进程零遗留');
      if (existsSync(agentLock)) {
        // 手术完成后锁保留 awaiting_new 交新会话接棒；面板路径不删锁，测试收割时兜底清理
        rmSync(agentLock, { force: true });
      }
    });
  } finally {
    if (forcePid) { try { process.kill(forcePid, 'SIGKILL'); } catch { /* 已退 */ } }
    if (serverProc) {
      serverProc.kill('SIGTERM');
      await sleep(300);
      try { serverProc.kill('SIGKILL'); } catch { /* 已退 */ }
      CHILD_PROCS.delete(serverProc);
    }
    try { mockOvis.close(); } catch { /* ignore */ }
  }
}

// ---------------- 收尾：全量进程收割 + 汇总横幅 ----------------

sweepLeftovers();
await sleep(200);
sweepLeftovers();

const total = passed + failures.length;
console.log('');
if (failures.length > 0) {
  console.log(`STAGE_021_TESTS_FAILED：失败 ${failures.length} / 共 ${total}`);
  for (const f of failures) console.log(`  ✗ ${f}`);
  try { rmSync(RUN, { recursive: true, force: true }); } catch { console.log(`（失败现场保留：${RUN}）`); }
  process.exit(1);
}
try { rmSync(RUN, { recursive: true, force: true }); } catch (e) { console.log(`（提示：运行目录清理失败，保留现场：${RUN}）`); }
console.log(`✓ STAGE_021_TESTS_ALL_GREEN：共 ${total} 项全部通过（隔离目录 ${RUN} 已清理）`);
