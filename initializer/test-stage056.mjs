#!/usr/bin/env node
/**
 * 阶段 056（I-090 / I-086 / I-088 / I-091 · T202 S4）全隔离回归：通用 PTY 锁屏连招 + 会话新生全链加固
 * + Codex 守护配套（S1–S3 交付物联合回归 + 阶段 059 G9 草稿抓存/无回车还回；至少 9 组实证）
 * - [G1 pty-lock 连招] 常量/消毒/TTL 解析 + acquire→clearTerminalDraft(shell/tui)→sendWithPtyLock
 *   （75s > draft_wait 60s、发送后自动解锁、keepLock 保留、异常 finally 解锁、tui 零 ctrl+c）
 *   + 独立 CLI（--lock/--unlock/--send/--tui/--keep-lock）
 * - [G2 I-090 后端] rotate.log 落盘与 >256 KiB 截尾；hc send 首败进入二次复位重试与保底回滚
 *   （CLI --exec --inline + 假 hc 首发失败/恒败）；.pending-handoff.md 拉新失败保留 & 成功后删除；
 *   --force 复用同 oldId8 近期完整主观归档（须含主观热记忆标记；无标记照常硬兜底）；
 *   revive sendShellCommandClean 默认 75s 且 HC_BIN 夹具下零 hc keys（唯一 send 不变式）
 * - [G3 I-086 跨引擎快照] listEngineSessionIds 枚举六类 sessionStore（codexRollout 文件名+首行
 *   session_meta / claudeJson+claudeConfigDir / agyDb / piSessions / kimiWire 索引+锁 / sqlite）；
 *   captureNewNativeId 跳过 excludeIds 既有旧 ID 仅接受全新诞生的 ID（CLI 端到端 kimi 翻面前台）；
 *   旧 ID 恒在前台 → 捕获超时绝不误抓（exit 7）
 * - [G4 I-088 五门禁删老会话] evaluateOldSessionCleanupGates 五门禁逐条破坏均 { ok:false }；
 *   deleteOldNativeSessionViaPanel 对 tempdir 假 Unix socket HTTP 服务端 POST /api/v1/sessions/delete
 *   严格体校验（{ items:[{ agent, sessionId }] } 键集恰 agent+sessionId、出现 session_id 即 FAIL、
 *   agy→antigravity 映射、非 200/离线仅 { ok:false }）；--complete 子进程端到端：门禁全过恰一次删除，
 *   门禁破坏（缺锁/非 awaiting_new/新会话不存在/oldId===newId/老进程仍存活/快照缺失）零删除调用且 exit 0
 * - [G5 I-090 前端 & /_portal/api/rotate/active] collectActivePtyLocks locks 形状键集与 TTL（driver
 *   注入 runHc）；活体 server（随机空闲端口，绝不为 7320）active 既有 10 键集逐字兼容（042 V8 写法）
 *   + locks 集成；portal.html 全覆盖锁屏静态（.ch-pty-lock-overlay / data-ch-pty-locked /
 *   绝不自动切页（059 去强制切 Chat/顶栏拦截） / rotating_blocked 放开 / postMessage 两类型与 ev.origin 校验 /
 *   末 <script> node --check）+ 行为 harness（syncOvisPaneLocks 上锁/解锁/rescueTerminalDraftToComposer
 *   ovis:terminal-line:* → ovis:composer-draft:* 不覆写原草稿、去重、单次 ctrl+u）；index.html
 *   rotate-started/rotate-refresh 发送点
 * - [G6 I-091 对账提醒过滤] tempdir 自建同形夹具：已闭环提交/契约/请示三类 → false，未闭环 → true，
 *   非对账行 → true；collectWatchdogAlerts 集成（已闭环消警 / 未闭环保留）
 * - [G7 安全与隐私·两态]（C046 方案 B：历史区间锚定 912aca0..4ef3669，防后续阶段工作树/HEAD 漂移永久误挂）
 *   G7a：历史区间新增行 + 白名单 12 文件当前本体 + 本测试源码隐私扫描，脏树加扫 git diff -- 12 白名单
 *   文件新增行（不再全文本体误扫非 056 后续阶段改动文件）；G7b：脏树全局 diff --check 0 + 历史区间
 *   完整性，干净树历史区间完整性 + 最新提交 HEAD~1..HEAD diff --check 0
 *   （verifyCommittedStage056 可独立触发 --g7-clean）——零绝对家目录/零邮箱/零明文密钥
 * - [G9 阶段 059·T205 草稿抓存/清空/无回车还回] extractPromptDraftFromScreen 五引擎全矩阵（pi/agy/kimi/
 *   codex/claude + 多行 + ANSI 去色 + 空占位/系统行反例）；writeStashedDraft 0o600 原子暂存与
 *   「空屏二次清理不覆写已有暂存」不变式；captureAndClearTerminalDraft read→暂存→keys ctrl+u（零 ctrl+c）；
 *   pasteTextNoEnter 真 Unix Socket 假 herdr-core framed 服务端线协议逐帧断言（hello→terminal.get→
 *   terminal.attach 零改尺寸→KIND_DATA bracketed-paste→KIND_CLOSE）+ HC_BIN 隔离守卫零出网；
 *   rotate.mjs --cancel/--complete 暂存还回闭环（跳过保留原文且 exit 0 / 成功还回自动删除暂存）+
 *   auto trigger → 暂存 → --cancel 端到端
 *
 * 隔离红线（G-019 / I-082，硬红线；沿 test-stage052/053/055 头注释）：
 *   全程 mkdtempSync 隔离目录；本测试进程与全部子进程先钉死隔离 env 再 import/执行任何 repo 模块：
 *   HOME / XDG_RUNTIME_DIR 钉 mkdtemp（绝不指向真实家目录与 /run/user/**）；PATH 钉
 *   '/usr/local/bin:/usr/bin:/bin'（无任何个人路径，杜绝经 PATH 误拉真实 hc）；凡会调用 hc 的脚本
 *   （pty-lock.mjs / rotate.mjs / revive.mjs / server.mjs）一律 HC_BIN=<mkdtemp 内假 hc>（假 hc
 *   shebang 用 process.execPath 绝对路径，零 PATH 依赖）；涉及 server.mjs 的动态子进程必须钉死
 *   CODINGHUB_NO_LISTEN=1 · AGENT_PANEL_MANAGED=0 · CODINGHUB_PANEL_AUTOSTART=0 ·
 *   CODINGHUB_WATCHDOG_REGISTRY=<tmp> · CODINGHUB_PROJECTS_FILE=<tmp> · AGENT_PANEL_DATA_DIR=<tmp> ·
 *   AGENT_PANEL_UNIX_SOCKET=<tmp.sock>；活体 server 用例为唯一监听例外（沿 test-stage053 D3 先例：
 *   仅去掉 CODINGHUB_NO_LISTEN、绑随机空闲端口绝不为 7320，其余隔离 env 全数保留）；resetShellPty 在
 *   HC_BIN 置位下 testHarness 门控零 /proc 写零信号；假 hc 停机位 pid 用高位不存在 pid；对账提醒夹具
 *   用 tempdir 自建同形文件（绝不依赖/修改真实 work/status/watchdog.md）；现网
 *   /run/user/<uid>/codinghub-agent-panel.sock 只 stat 绝不连接（前后 stat 对比断言零变化）；git 一律
 *   -C repo 根只读子进程调用（diff/ls-files/--check，零写入零暂存）；隐私 needle 一律运行时拼接
 *   （本文件自身零绝对家目录字面）；收尾 /proc 扫描确认零残留子进程 + mkdtemp 清理；无调试输出。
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
  statSync,
  unlinkSync,
  utimesSync,
  writeFileSync,
} from 'node:fs';
import { tmpdir } from 'node:os';
import net from 'node:net';
import http from 'node:http';
import { createRequire } from 'node:module';
import { basename, dirname, join } from 'node:path';
import { fileURLToPath, pathToFileURL } from 'node:url';

const HERE = dirname(fileURLToPath(import.meta.url)); // repo/initializer
const REPO_ROOT = dirname(HERE); // repo/
const SCRIPTS = join(REPO_ROOT, 'scripts');
const SERVER_MJS = join(HERE, 'src', 'server.mjs');
const PORTAL_HTML = join(REPO_ROOT, 'initializer', 'web', 'portal.html');
const INDEX_HTML = join(REPO_ROOT, 'initializer', 'web', 'index.html');
const PTY_LOCK_MJS = join(SCRIPTS, 'pty-lock.mjs');
const ROTATE_MJS = join(SCRIPTS, 'rotate.mjs');
const ENGINES_MJS = join(SCRIPTS, 'engines.mjs');
const REVIVE_MJS = join(SCRIPTS, 'revive.mjs');

// ---------------- 隔离运行根（收尾 rmSync）与现网 .sock 只读 stat ----------------

const RUN = mkdtempSync(join(tmpdir(), 's056-s4-'));
const ISO_HOME = join(RUN, 'home-iso');
mkdirSync(ISO_HOME, { recursive: true });
mkdirSync(join(RUN, 'run'), { recursive: true }); // XDG_RUNTIME_DIR 落点（绝不指向 /run/user/**）
const REAL_SOCK = join(`/run/user/${process.getuid()}`, 'codinghub-agent-panel.sock'); // 只 stat 绝不连接

/** 现网 .sock 状态快照（'ino mtime秒'；不存在为 'missing'）——测试前后必须零变化。 */
const sockStat = () => {
  try {
    const st = statSync(REAL_SOCK);
    return `${st.ino} ${Math.round(st.mtimeMs / 1000)}`;
  } catch {
    return 'missing';
  }
};
const SOCK_BEFORE = sockStat();

// ---------------- 隔离 env：先钉死本进程，再动态 import 任何 repo 模块（hc.mjs 于 import 时刻
// 固化 CLEAN_ENV.HOME 与 HC_BIN；expandTilde 走调用时 homedir） ----------------

/** 全新隔离 env（防调用方篡改共享对象；全部指向 mkdtemp，绝不指向 /run/user/** 或真实家目录）。 */
const isolationEnv = () => ({
  HOME: ISO_HOME,
  XDG_RUNTIME_DIR: join(RUN, 'run'),
  PATH: '/usr/local/bin:/usr/bin:/bin', // 钉死无个人路径系统 PATH（杜绝经 PATH 误拉真实 hc）
  CODINGHUB_NO_LISTEN: '1',
  AGENT_PANEL_MANAGED: '0',
  CODINGHUB_PANEL_AUTOSTART: '0',
  CODINGHUB_WATCHDOG_REGISTRY: join(RUN, 'wd-registry.json'),
  CODINGHUB_PROJECTS_FILE: join(RUN, 'projects.json'),
  AGENT_PANEL_DATA_DIR: join(RUN, 'panel-data'),
  AGENT_PANEL_UNIX_SOCKET: join(RUN, 'agent-panel.sock'),
  CODINGHUB_ROTATE_SETTINGS_FILE: join(RUN, 'rotate-settings.json'),
  CODINGHUB_AUTH_FILE: join(RUN, 'auth.json'),
  CODINGHUB_DEVICES_FILE: join(RUN, 'devices.json'),
  CODINGHUB_BACKUP_DIR: join(RUN, 'backups'),
  HC_BIN: join(RUN, 'no-such-hc'), // 缺省=不存在路径；动态用例按场景覆盖为假 hc
  WATCHDOG_NO_SEND: '1',
});
for (const [k, v] of Object.entries(isolationEnv())) process.env[k] = v;
writeFileSync(process.env.CODINGHUB_PROJECTS_FILE, JSON.stringify({ version: 3, projects: [] }));
writeFileSync(process.env.CODINGHUB_ROTATE_SETTINGS_FILE, JSON.stringify({ warnEnabled: false }));

// 本进程 HC_BIN 缺省指向日志假 hc（进程内用例全部 deps.hc 注入 mock；此假 hc 仅作 sendShellCommandClean
// 模块级 hc 发送路径的落盘观察点与 hc.mjs import 时的 existsSync 占位）
const INPROC_HC_LOG = join(RUN, 'inproc-hc.log');
const INPROC_HC = join(RUN, 'inproc-fake-hc.cjs');
writeFileSync(INPROC_HC, [
  `#!${process.execPath}`,
  `'use strict';`,
  `const fs = require('node:fs');`,
  `const LOG = ${JSON.stringify(INPROC_HC_LOG)};`,
  `const a = process.argv.slice(2);`,
  `try { fs.appendFileSync(LOG, a.join(' ') + '\\n'); } catch { /* 尽力而为 */ }`,
  `if (a[0] === 'ls') console.log(JSON.stringify({ terminals: [] }));`,
  `process.exit(0);`,
  '',
].join('\n'));
chmodSync(INPROC_HC, 0o755);
process.env.HC_BIN = INPROC_HC;

// ---------------- G7 共享：阶段白名单 12 文件 + 两态（脏树/干净树）校验器（git 一律 -C repo 只读子进程调用，零写操作） ----------------

const STAGE_056_BASE_COMMIT = '912aca0'; // 阶段 056 基线提交（055 交付）
const STAGE_056_END_COMMIT = '4ef3669'; // 阶段 056–059 已收口终态（C046 方案 B：历史区间锚定终点，防随 HEAD 漂移永久误挂）
const STAGE_056_WHITELIST_12 = [
  'scripts/pty-lock.mjs',
  'scripts/engines.mjs',
  'scripts/rotate.mjs',
  'scripts/revive.mjs',
  'initializer/src/scaffold.mjs',
  'agent-panel/src/providers/codex.rs',
  'agent-panel/src/herdr.rs',
  'agent-panel/src/api/instances.rs',
  'initializer/src/server.mjs',
  'initializer/web/portal.html',
  'initializer/web/index.html',
  'initializer/test-stage056.mjs',
];

const gitRepo = (args) => spawnSync('git', ['-C', REPO_ROOT, ...args], { encoding: 'utf8', timeout: 30_000 });

/** 工作树改动/未跟踪清单（porcelain -uall 全状态；rename 取 -> 后目标路径）。非空 = 脏树态。 */
const collectWorktreeChanges = () => {
  const st = gitRepo(['status', '--porcelain', '-uall']);
  if (st.status !== 0) throw new Error(`git status --porcelain 应成功：${st.stderr.slice(0, 200)}`);
  return st.stdout.split('\n').filter(Boolean).map((l) => {
    const p = l.slice(3);
    const i = p.indexOf(' -> ');
    return i >= 0 ? p.slice(i + 4) : p;
  });
};

const addedLinesFromDiff = (stdout) =>
  stdout.split('\n').filter((l) => l.startsWith('+') && !l.startsWith('+++')).map((l) => l.slice(1));

/** 隐私扫描（零绝对家目录字面 / 零 example.com 域外邮箱 / 零明文密钥形状）；返回违规清单（空 = 通过）。 */
const privacyFindings = (pools) => {
  const homeNeedle = `/home/${'alex'}`; // 运行时拼接，本文件自身零该字面
  const genericNeedles = [homeNeedle, '/home/' + 'alexander', '/' + 'Users' + '/' + 'alex'];
  const emailRe = /[A-Za-z0-9._%+-]+@[A-Za-z0-9.-]+\.[A-Za-z]{2,}/g;
  const keyRe = /(?:sk|pk)[-_][A-Za-z0-9]{20,}/;
  const bad = [];
  for (const [label, lines] of pools) {
    for (const line of lines) {
      for (const needle of genericNeedles) {
        if (line.includes(needle)) bad.push(`${label} 出现绝对家目录字面：${line.slice(0, 120)}`);
      }
      const emails = line.match(emailRe) ?? [];
      for (const e of emails) {
        if (!e.endsWith('example.com')) bad.push(`${label} 邮箱非 example.com 域：${e}`);
      }
      if (keyRe.test(line)) bad.push(`${label} 内嵌明文密钥形状：${line.slice(0, 120)}`);
    }
  }
  return bad;
};

/** 历史阶段范围完整性：912aca0..4ef3669（C046 方案 B 锚定终点，不随 HEAD 漂移）恰含白名单 12 文件（集合相等）+ git diff --check 0；返回失败清单。 */
const verifyCommittedRangeIntegrity = () => {
  const failures = [];
  const range = `${STAGE_056_BASE_COMMIT}..${STAGE_056_END_COMMIT}`;
  const names = gitRepo(['diff', '--name-only', range]);
  if (names.status !== 0) {
    failures.push(`git diff --name-only ${range} 应成功：${names.stderr.slice(0, 200)}`);
    return failures;
  }
  const got = names.stdout.split('\n').filter(Boolean).sort();
  const want = [...STAGE_056_WHITELIST_12].sort();
  if (JSON.stringify(got) !== JSON.stringify(want)) {
    failures.push(`${range} 应恰含白名单 12 文件（集合相等；越界=${JSON.stringify(got.filter((f) => !want.includes(f)))} 缺失=${JSON.stringify(want.filter((f) => !got.includes(f)))}）`);
  }
  const chk = gitRepo(['diff', '--check', range]);
  if (chk.status !== 0) failures.push(`git diff --check ${range} 应为 0（实得 ${chk.status}：${chk.stdout.slice(0, 200)}）`);
  return failures;
};

/** 干净树态（已提交）全套校验器：范围完整性 + 912aca0..HEAD 新增行与白名单 12 文件本体隐私扫描；返回失败清单。 */
const verifyCommittedStage056 = () => {
  const failures = verifyCommittedRangeIntegrity();
  const range = `${STAGE_056_BASE_COMMIT}..HEAD`;
  const diff = gitRepo(['diff', range]);
  if (diff.status !== 0) {
    failures.push(`git diff ${range} 应成功：${diff.stderr.slice(0, 200)}`);
    return failures;
  }
  const pools = [
    [`git diff ${range} 新增行`, addedLinesFromDiff(diff.stdout)],
    ...STAGE_056_WHITELIST_12.map((f) => [`白名单文件 ${f}`, readFileSync(join(REPO_ROOT, f), 'utf8').split('\n')]),
    ['本测试源码', readFileSync(fileURLToPath(import.meta.url), 'utf8').split('\n')],
  ];
  failures.push(...privacyFindings(pools));
  return failures;
};

// 独立触发入口：node repo/initializer/test-stage056.mjs --g7-clean → 仅跑干净树态校验后退出（返工提交后 supervisor 亲跑实证）
if (process.argv.includes('--g7-clean')) {
  const bad = verifyCommittedStage056();
  console.log(`G7-CLEAN ${STAGE_056_BASE_COMMIT}..HEAD 干净树态校验（白名单 12 集合相等 + diff --check 0 + 隐私 0）：${bad.length === 0 ? 'PASS' : `FAIL ${bad.length} 项`}`);
  for (const f of bad) console.log(`  ✗ ${f}`);
  console.log(`SUMMARY passed=${bad.length === 0 ? 1 : 0} failed=${bad.length} total=1`);
  try { rmSync(RUN, { recursive: true, force: true }); } catch { /* 尽力清理隔离目录 */ }
  process.exit(bad.length === 0 ? 0 : 1);
}

// ---------------- 动态 import（env 已钉死后才发生） ----------------

const ptyLock = await import(pathToFileURL(PTY_LOCK_MJS).href);
const rotate = await import(pathToFileURL(ROTATE_MJS).href);
const engines = await import(pathToFileURL(ENGINES_MJS).href);
const revive = await import(pathToFileURL(REVIVE_MJS).href);

// ---------------- 断言骨架（沿 test-stage053/055：逐项 PASS，失败不中断） ----------------

let passed = 0;
const failures = [];
const CHILD_PROCS = new Set();
const HTTP_SERVERS = new Set();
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
const readText = (p) => readFileSync(p, 'utf8');
const readJson = (p) => JSON.parse(readText(p));
const sleep = (ms) => new Promise((r) => setTimeout(r, ms));

// ---------------- 假 hc（状态机 + wx 抢锁串行 + 原子落盘；范本 test-stage045；shebang 绝对路径零 PATH 依赖） ----------------

const HIGH_PID_SHELL = 2147483001;
const HIGH_PID_ENGINE = 2147483002;

const writeFakeHc = (dir, name, cfg) => {
  mkdirSync(dir, { recursive: true });
  const p = join(dir, `${name}-fake-hc.cjs`);
  const code = `#!${process.execPath}
'use strict';
// 阶段 056 隔离假 hc：状态机 + wx 抢锁串行 + 同目录 tmp+rename 原子落盘（范本 test-stage045）。
// 扩展夹具：sendFailCount=前 N 次 send 以 exit 1 失败（不入 sends，实证 I-090 首败重试）；
// flipAfterGets={after,argv2}=翻台后第 N 次 get 将前台翻为新 argv（实证 I-086 只接受新 ID）。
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
  const s = { terminals: {}, fired: {}, hits: {}, sends: [], getsAfterFire: {}, flipped: {} };
  for (const name of Object.keys(CFG.terminals)) {
    const t = CFG.terminals[name];
    s.terminals[name] = {
      address: name, name, state: 'live', pid: t.pid, fgPid: t.fgPid,
      fgArgv: (t.fgArgv || ['/bin/bash']).slice(), labels: Object.assign({}, t.labels || {}),
      cwd: t.cwd || CFG.cwd, agent: '', statusMs: 1000,
      status: CFG.statusNull ? null : { state: 'idle', msg: '' },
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
  return { address: t.address, name: t.name, state: t.state, pid: t.pid, foreground: { pid: t.fgPid, argv: t.fgArgv }, labels: t.labels, cwd: t.cwd, agent: t.agent, status_ms: t.statusMs, status: t.status };
}
acquire();
try {
  const args = process.argv.slice(2);
  const cmd = args[0] || '';
  const s = load();
  const t = s.terminals[args[1]] || null;
  const log = (line) => { try { fs.appendFileSync(LOG, line + '\\n'); } catch { /* 尽力而为 */ } };
  if (cmd === 'get') {
    if (!t) { console.error('terminal not found'); process.exitCode = 1; }
    else {
      if (s.fired[t.name]) {
        s.getsAfterFire[t.name] = (s.getsAfterFire[t.name] || 0) + 1;
        if (CFG.flipAfterGets && !s.flipped[t.name] && s.getsAfterFire[t.name] >= CFG.flipAfterGets.after) {
          t.fgArgv = CFG.flipAfterGets.argv2.slice();
          t.status = { state: 'idle', msg: '' };
          s.flipped[t.name] = 1;
          log('flip ' + t.name + ' argv=' + t.fgArgv.join(' ') + ' ts=' + Date.now());
        }
      }
      log('get ' + t.name + ' ts=' + Date.now() + ' status=' + (t.status ? (t.status.state || 'idle') : 'null') + ' fg=' + t.fgArgv.join(' '));
      console.log(JSON.stringify(rawOf(t)));
    }
  } else if (cmd === 'ls') {
    console.log(JSON.stringify({ terminals: Object.values(s.terminals).map(rawOf) }));
  } else if (cmd === 'label') {
    for (const kv of args.slice(2)) {
      const i = kv.indexOf('=');
      const k = i >= 0 ? kv.slice(0, i) : kv;
      const v = i >= 0 ? kv.slice(i + 1) : '';
      if (t) { if (v === '') delete t.labels[k]; else t.labels[k] = v; }
    }
    log('label ' + args.slice(1).join(' ') + ' ts=' + Date.now());
  } else if (cmd === 'send') {
    const rest = args.slice(1).filter((a) => a !== '--wait' && a !== '--json');
    const term = rest[0];
    const text = rest.slice(1).join(' ');
    if (CFG.sendFailCount && (s.failSends || 0) < CFG.sendFailCount) {
      s.failSends = (s.failSends || 0) + 1; // 独立失败计数（失败 send 不入 sends，仅按次数前 N 次失败）
      log('send FAIL(' + (s.failSends - 1) + ') ' + term + ' :: ' + text.slice(0, 80));
      console.error('simulated send failure (stage056 fixture)');
      save(s);
      process.exit(1);
    }
    s.sends.push(text);
    log('send ' + term + ' ts=' + Date.now() + ' :: ' + text.slice(0, 160).replace(/[\\n\\r]/g, '⏎'));
    const tt = s.terminals[term];
    if (tt && !s.fired[term]) {
      const hit = (CFG.launches || []).concat(CFG.reviveLaunches || []).find((l) => text.indexOf(l.needle) >= 0);
      if (hit) {
        s.hits[term] = (s.hits[term] || 0) + 1;
        if (s.hits[term] >= (hit.hit || 1)) {
          tt.fgPid = hit.pid;
          tt.fgArgv = hit.argv.slice();
          tt.status = { state: hit.statusState || 'idle', msg: '' };
          s.fired[term] = 1;
          log('fire ' + term + ' needle=' + hit.needle + ' hitNo=' + s.hits[term] + ' ts=' + Date.now());
        }
      }
    }
  } else if (cmd === 'keys') {
    log('keys ' + args.slice(1).join(' ') + ' ts=' + Date.now());
  } else if (cmd === 'interrupt') {
    if (t) { t.fgPid = t.pid; t.fgArgv = ['/bin/bash']; if (!s.fired[t.name]) t.status = CFG.statusNull ? null : { state: 'idle', msg: '' }; }
    log('interrupt ' + args[1] + ' ts=' + Date.now());
  } else if (cmd === 'read') {
    log('read ' + args.slice(1).join(' ') + ' ts=' + Date.now());
    console.log(CFG.readScreen ? CFG.readScreen : JSON.stringify({ text: 'Type a prompt' }));
  } else if (cmd === 'kill' || cmd === 'rm') {
    if (t) delete s.terminals[t.name];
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
};

/** 极简日志假 hc（pty-lock 独立 CLI 用：任意命令记录 argv 后 exit 0）。 */
const writeLoggingHc = (dir, name, logPath) => {
  mkdirSync(dir, { recursive: true });
  const p = join(dir, `${name}-loghc.cjs`);
  writeFileSync(p, [
    `#!${process.execPath}`,
    `'use strict';`,
    `const fs = require('node:fs');`,
    `const LOG = ${JSON.stringify(logPath)};`,
    `const a = process.argv.slice(2);`,
    `try { fs.appendFileSync(LOG, a.join(' ') + '\\n'); } catch { /* 尽力而为 */ }`,
    `process.exit(0);`,
    '',
  ].join('\n'));
  chmodSync(p, 0o755);
  return p;
};

// ---------------- rotate CLI 场景脚手架（mkdtemp 项目 + roster + 假 hc + 钉死隔离 env） ----------------

const PENDING_HANDOFF = [
  '## 目标与精确断点',
  '接棒断点：续跑 056 集成回归收尾。',
  '## 口头偏好',
  '偏好：测试先行，回报先结论。',
  '## 已改与验证',
  '已改联调测试并通过 node --check。',
  '## 死胡同与被否方案',
  '被否：直接改既有测试断言（契约零预授权）。',
  '## 硬护栏',
  '护栏：严禁重启服务，严禁触碰白名单外文件。',
].join('\n');

const makeScenario = (name, opts = {}) => {
  const {
    engine = 'claude',
    oldId = '11111111-2222-3333-4444-555555555555',
    fgArgv = null,
    launches = [],
    reviveLaunches = [],
    statusNull = false,
    stuckStatus = null,
    sendFailCount = 0, // 前 N 次 send 以 exit 1 失败（实证 I-090 首败重试）
    flipAfterGets = null, // 翻台后第 N 次 get 将前台翻为 argv2（实证 I-086 只接受新 ID）
    readScreen = '', // 059：hc read 应答的整屏文本（空 = 维持既有 JSON 占位应答；G8b/G9e 注入草稿屏）
    labels = { 'ovis.tab': 'agent', 'ovis.workspace': 'proj' },
    withNativeFile = true,
    envExtra = {},
  } = opts;
  const proj = join(RUN, name);
  const home = join(RUN, `${name}-home`);
  mkdirSync(join(proj, 'ledger'), { recursive: true });
  const handoffDir = join(proj, 'work', 'handoffs', 'agent');
  mkdirSync(join(handoffDir, 'archive'), { recursive: true });
  mkdirSync(join(handoffDir, '.inbox'), { recursive: true });
  mkdirSync(home, { recursive: true });
  writeFileSync(join(proj, 'ledger', 'roster.md'), [
    '# roster', '', 'mode: S', 'full_access: true', '',
    '| 职位 | 引擎 | hc终端 | 原生会话id | 主目录 | space | 状态 | 备注 |',
    '|---|---|---|---|---|---|---|---|',
    '| human | — | — | — | — | — | — | 决策者 |',
    `| agent | ${engine} | t1 | ${oldId} | ${proj} | sp-1 | 🟢 |  |`,
    '',
  ].join('\n'));
  writeFileSync(join(proj, 'AGENTS.md'), '# t\n');
  if (withNativeFile) {
    const pdir = join(home, '.claude', 'projects', 'proj');
    mkdirSync(pdir, { recursive: true });
    writeFileSync(join(pdir, `${oldId}.jsonl`), `${JSON.stringify({ type: 'user', message: { role: 'user', content: '断点续跑' }, sessionId: oldId, cwd: proj, timestamp: '2026-01-01T00:00:00.000Z' })}\n`);
  }
  const statePath = join(RUN, `${name}-hcstate.json`);
  const logPath = join(RUN, `${name}-hclog.txt`);
  const fakeHc = writeFakeHc(RUN, name, {
    statePath,
    logPath,
    embed: {
      cwd: proj,
      launches,
      reviveLaunches,
      statusNull,
      stuckStatus,
      sendFailCount,
      flipAfterGets,
      readScreen,
      terminals: { t1: { pid: HIGH_PID_SHELL + 1, fgPid: HIGH_PID_ENGINE + 1, fgArgv: fgArgv ?? ['claude', '--resume', oldId], labels } },
    },
  });
  const env = {
    ...isolationEnv(),
    HOME: home, // 场景家目录钉到 mkdtemp（expandTilde 会话库夹具落点）
    HC_BIN: fakeHc,
    ROTATE_POLL_MS: '20',
    ROTATE_STOP_TIMEOUT_MS: '1500',
    ROTATE_ENGINE_WAIT_MS: '1200',
    ROTATE_NEWID_TIMEOUT_MS: '6000',
    ROTATE_READY_SETTLE_MS: '50',
    ...envExtra,
  };
  return {
    name, proj, home, statePath, logPath, handoffDir, env, fakeHc,
    lockPath: join(handoffDir, '.rotate.lock'),
    latestPath: join(handoffDir, 'LATEST.md'),
    archiveDir: join(handoffDir, 'archive'),
    pendingPath: join(handoffDir, '.pending-handoff.md'),
    rotateLogPath: join(handoffDir, 'rotate.log'),
    rosterPath: join(proj, 'ledger', 'roster.md'),
  };
};

/** rotate CLI 子进程（隔离 env 全套 + 场景 HC_BIN + 钉死 HOME/PATH；无 HC_TERMINAL_ID → 身份解析为 human 全权）。 */
const rotateCli = (args, sc) => {
  const env = { ...sc.env };
  delete env.HC_TERMINAL_ID;
  return spawnSync(process.execPath, [ROTATE_MJS, 'agent', ...args, '--project-root', sc.proj], {
    encoding: 'utf8', timeout: 120_000, env, cwd: RUN,
  });
};

// ---------------- server.mjs driver（mkdtemp 内运行时生成；先钉 env 再动态 import，本文件不 import server.mjs） ----------------

const DRIVER_MJS = join(RUN, 's056-driver.mjs');
writeFileSync(DRIVER_MJS, [
  '// 阶段 056 server.mjs 隔离 driver（运行时生成于 mkdtemp 内；spawn env 已钉死全套隔离 env 后才 import）',
  `'use strict';`,
  `import fs from 'node:fs';`,
  `const task = JSON.parse(fs.readFileSync(process.argv[3], 'utf8'));`,
  `const mod = await import(process.argv[2]);`,
  `if (task.op === 'ptylocks') {`,
  `  const runHc = async (args) => { const r = (task.hc || {})[args[0]]; return r === undefined ? { out: '' } : r; };`,
  `  const locks = await mod.collectActivePtyLocks({ now: task.now, runHc });`,
  `  process.stdout.write('LOCKS_JSON:' + JSON.stringify(locks));`,
  `} else if (task.op === 'reconcile') {`,
  `  const out = task.rows.map((r) => mod.isReconcileAlertStillActive(r.dir, r.row));`,
  `  process.stdout.write('RECONCILE_JSON:' + JSON.stringify(out));`,
  `} else if (task.op === 'alerts') {`,
  `  const alerts = await mod.collectWatchdogAlerts();`,
  `  process.stdout.write('ALERTS_JSON:' + JSON.stringify(alerts));`,
  `} else { process.stdout.write('BAD_OP'); }`,
  '',
].join('\n'));

const runDriver = (task, envExtra = {}) => {
  const taskPath = join(RUN, `driver-task-${Math.random().toString(16).slice(2)}.json`);
  writeFileSync(taskPath, JSON.stringify(task));
  try {
    const r = spawnSync(process.execPath, [DRIVER_MJS, SERVER_MJS, taskPath], {
      env: { ...isolationEnv(), ...envExtra },
      encoding: 'utf8',
      timeout: 60_000,
    });
    return r;
  } finally {
    try { unlinkSync(taskPath); } catch { /* 已删 */ }
  }
};
const driverJson = (r, marker) => {
  const i = r.stdout.indexOf(marker);
  assert.ok(i >= 0, `driver 应输出 ${marker}（stderr: ${(r.stderr || '').slice(0, 240)}）`);
  return JSON.parse(r.stdout.slice(i + marker.length));
};

// ---------------- 假 agent-panel Unix socket HTTP 服务端（严格校验 I-088 删除请求体） ----------------

const makePanelServer = (sockPath, { status = 200 } = {}) => new Promise((resolve, reject) => {
  const hits = [];
  const server = http.createServer((req, res) => {
    const chunks = [];
    req.on('data', (c) => chunks.push(c));
    req.on('end', () => {
      const raw = Buffer.concat(chunks).toString('utf8');
      let body = null;
      try { body = JSON.parse(raw); } catch { /* 坏体照记 */ }
      const item = body && Array.isArray(body.items) ? body.items[0] : null;
      hits.push({
        method: req.method,
        url: req.url,
        contentType: String(req.headers['content-type'] ?? ''),
        bodyKeys: body && typeof body === 'object' ? Object.keys(body).sort() : null,
        agent: item && typeof item === 'object' ? String(item.agent ?? '') : null,
        sessionId: item && typeof item === 'object' ? String(item.sessionId ?? '') : null,
        itemKeys: item && typeof item === 'object' ? Object.keys(item).sort() : null,
        raw,
        status,
      });
      res.writeHead(status, { 'Content-Type': 'application/json' });
      res.end(JSON.stringify(status === 200 ? { ok: true, deleted: 1 } : { error: 'boom（stage056 假服务端非 200 夹具）' }));
    });
  });
  try { rmSync(sockPath, { force: true }); } catch { /* 首次不存在 */ }
  server.once('error', reject);
  server.listen(sockPath, () => resolve({
    server,
    hits,
    close: async () => {
      await new Promise((r) => server.close(r));
      // 清空 keep-alive 连接池（防下一个同路径服务端实例命中陈旧复用 socket → write EPIPE 假象）
      http.globalAgent.destroy();
      try { rmSync(sockPath, { force: true }); } catch { /* 已清 */ }
    },
  }));
});

/** 空闲 TCP 端口（活体 server 用；绝不复用现网 7320）。 */
const freePort = () => new Promise((resolve, reject) => {
  const probe = net.createServer();
  probe.unref();
  probe.listen(0, '127.0.0.1', () => {
    const { port } = probe.address();
    probe.close(() => resolve(port));
  });
  probe.on('error', reject);
});

const httpReq = (port, { method = 'GET', path = '/', headers = {}, body = null } = {}) => new Promise((resolve, reject) => {
  const req = http.request({ host: '127.0.0.1', port, method, path, headers }, (res) => {
    const chunks = [];
    res.on('data', (c) => chunks.push(c));
    res.on('end', () => resolve({ status: res.statusCode, body: Buffer.concat(chunks).toString('utf8') }));
  });
  req.on('error', reject);
  if (body !== null) req.write(body);
  req.end();
});

/** LATEST.md YAML 头夹具（parseLatestYamlHead 同形：单引号标量 + --- 包围）。 */
const writeLatest = (sc, fields) => {
  const lines = ['---'];
  for (const [k, v] of Object.entries(fields)) lines.push(`${k}: '${v}'`);
  lines.push('---', '', '# 会话新生交接 · agent（stage056 夹具）', '');
  writeFileSync(sc.latestPath, lines.join('\n'));
};

// =====================================================================
console.log('==> [G1] pty-lock.mjs 通用锁屏连招（I-090）');

await check('G1a 常量与消毒/TTL 解析：五个导出常量逐字 + sanitizeLockValue 折叠控制符/截断 + parsePtyLockFromLabels TTL 过期 null / 无时间戳有效 / 空标签 null', () => {
  assert.equal(ptyLock.PTY_LOCK_LABEL, 'codinghub.pty_lock');
  assert.equal(ptyLock.PTY_LOCK_MSG_LABEL, 'codinghub.pty_lock_msg');
  assert.equal(ptyLock.PTY_LOCK_AT_LABEL, 'codinghub.pty_lock_at');
  assert.equal(ptyLock.PTY_LOCK_DEFAULT_TTL_MS, 10 * 60_000);
  assert.equal(ptyLock.PTY_SEND_TIMEOUT_MS, 75_000);
  assert.ok(ptyLock.PTY_SEND_TIMEOUT_MS > 60_000, '发送超时须严格大于 herdr-core draft_wait=60s');
  assert.equal(ptyLock.sanitizeLockValue('a\nb\r\nc\x1b[31md'), 'a b c [31md');
  assert.equal(ptyLock.sanitizeLockValue('  x   y  '), 'x y');
  assert.equal(ptyLock.sanitizeLockValue('abcdefgh', 4), 'abcd');
  const now = 1_700_000_000_000;
  assert.equal(ptyLock.parsePtyLockFromLabels({ 'codinghub.pty_lock': 'r' }, now).reason, 'r');
  assert.equal(ptyLock.parsePtyLockFromLabels({ 'codinghub.pty_lock': 'r', 'codinghub.pty_lock_at': String(now - ptyLock.PTY_LOCK_DEFAULT_TTL_MS - 1) }, now), null, 'TTL 过期应视为无锁');
  const live = ptyLock.parsePtyLockFromLabels({ 'codinghub.pty_lock': 'r', 'codinghub.pty_lock_msg': 'm', 'codinghub.pty_lock_at': String(now - 1000) }, now);
  assert.deepEqual([live.reason, live.message, live.lockedAt], ['r', 'm', now - 1000]);
  const noAt = ptyLock.parsePtyLockFromLabels({ 'codinghub.pty_lock': 'r' }, now);
  assert.equal(noAt.lockedAt, null, '无时间戳默认锁有效且 lockedAt=null');
  assert.equal(ptyLock.parsePtyLockFromLabels({}, now), null);
  assert.equal(ptyLock.parsePtyLockFromLabels({ 'codinghub.pty_lock': '   ' }, now), null);
});

await check('G1b acquire/release：单条 hc label 原子写三标签 + reason 消毒回退 + 空值清除解锁', () => {
  const calls = [];
  const deps = { hc: (args, timeout) => { calls.push({ args, timeout }); return { status: 0, out: '', err: '' }; } };
  const r = ptyLock.acquirePtyLock('t1', { reason: 'x\ny  z', message: '', deps });
  assert.equal(r.ok, true);
  assert.equal(r.reason, 'x y z');
  assert.equal(calls.length, 1, '应恰一条 hc label 调用');
  assert.equal(calls[0].args[0], 'label');
  assert.equal(calls[0].args[1], 't1');
  assert.ok(calls[0].args[2].startsWith('codinghub.pty_lock=x y z'));
  assert.ok(calls[0].args[3].startsWith('codinghub.pty_lock_msg='));
  assert.ok(calls[0].args[4].startsWith('codinghub.pty_lock_at='));
  assert.equal(calls[0].timeout, 15_000);
  calls.length = 0;
  const ru = ptyLock.releasePtyLock('t1', { deps });
  assert.equal(ru.ok, true);
  assert.deepEqual(calls[0].args.slice(2), ['codinghub.pty_lock=', 'codinghub.pty_lock_msg=', 'codinghub.pty_lock_at=']);
  const rf = ptyLock.acquirePtyLock('t1', { reason: '', deps });
  assert.equal(rf.reason, 'pty_lock', 'reason 空应回退 pty_lock');
});

await check('G1c clearTerminalDraft：shell 模式 hc keys ctrl+c + resetFn(shellPid, deps) 先行 + skipKeys 零调用 + tui 模式仅 ctrl+u 零 ctrl+c + 异常吞掉返回错误形状', () => {
  const calls = [];
  const deps = { hc: (args, timeout) => { calls.push({ args, timeout }); return { status: 0, out: '', err: '' }; } };
  let resetCalls = 0;
  ptyLock.clearTerminalDraft('t1', { mode: 'shell', shellPid: 4242, resetFn: (pid, d) => { resetCalls += 1; assert.equal(pid, 4242); assert.equal(d, deps); }, deps });
  assert.equal(resetCalls, 1, 'resetFn 应先于 keys 调用一次');
  assert.deepEqual(calls[0].args, ['keys', 't1', 'ctrl+c']);
  assert.equal(calls[0].timeout, 10_000);
  calls.length = 0;
  assert.equal(ptyLock.clearTerminalDraft('t1', { mode: 'shell', skipKeys: true, deps }), null, 'skipKeys 应返回 null 且零 hc 调用');
  assert.equal(calls.length, 0);
  calls.length = 0;
  ptyLock.clearTerminalDraft('t1', { mode: 'tui', deps });
  assert.equal(calls.length, 1);
  assert.deepEqual(calls[0].args, ['keys', 't1', 'ctrl+u'], 'tui 模式仅单发 ctrl+u 清输入行');
  assert.ok(!calls.some((c) => c.args.includes('ctrl+c')), 'tui 模式严禁 ctrl+c（防误退出活 CLI）');
  const boom = ptyLock.clearTerminalDraft('t1', { mode: 'shell', deps: { hc: () => { throw new Error('hc 爆炸'); } } });
  assert.equal(boom.status, -1, '异常应吞掉返回 status:-1 错误形状，绝不抛出');
});

await check('G1d sendWithPtyLock：挂锁→清草稿→75s 发送→finally 自动解锁四步序列；keepLock 保留锁；send 异常仍解锁', () => {
  const calls = [];
  const deps = { hc: (args, timeout) => {
    calls.push({ args, timeout });
    if (args[0] === 'send' && opts.throwOnSend) throw new Error('send 爆炸');
    return { status: 0, out: '', err: '' };
  } };
  const opts = { throwOnSend: false };
  const r = ptyLock.sendWithPtyLock('t1', '你好', { reason: '测试', message: '副文案', deps });
  assert.equal(r.status, 0);
  assert.deepEqual(calls.map((c) => c.args[0]), ['label', 'keys', 'send', 'label'], '四步连招序列：挂锁→清草稿→发送→解锁');
  const send = calls.find((c) => c.args[0] === 'send');
  assert.equal(send.timeout, 75_000, 'send 超时应为 PTY_SEND_TIMEOUT_MS=75s');
  assert.equal(send.args[1], 't1');
  assert.equal(send.args[2], '你好');
  assert.ok(r.lock.kept === false, '默认发送后自动解锁');
  assert.deepEqual(calls.at(-1).args.slice(2), ['codinghub.pty_lock=', 'codinghub.pty_lock_msg=', 'codinghub.pty_lock_at='], '最后一步应为空值清除解锁');
  calls.length = 0;
  opts.throwOnSend = true;
  assert.throws(() => ptyLock.sendWithPtyLock('t1', 'x', { deps }), 'send 异常应向上抛出');
  assert.deepEqual(calls.at(-1).args[0], 'label', '异常路径 finally 仍应解锁');
  assert.ok(calls.at(-1).args[2].endsWith('pty_lock='), '解锁为空值清除');
  calls.length = 0;
  opts.throwOnSend = false;
  const r2 = ptyLock.sendWithPtyLock('t1', 'x', { deps, keepLock: true });
  assert.equal(r2.lock.kept, true);
  assert.deepEqual(calls.map((c) => c.args[0]), ['label', 'keys', 'send'], 'keepLock 应保留锁（零解锁调用）');
});

await check('G1e pty-lock 独立 CLI（子进程 + 钉死隔离 env）：--lock/--unlock/--send shell 恰 keys ctrl+c / --tui 零 ctrl+c / --keep-lock 零解锁 / 失败 hc exit 1', async () => {
  const dir = join(RUN, 'g1e-bin');
  const logPath = join(RUN, 'g1e-hc.log');
  const fakeHc = writeLoggingHc(dir, 'g1e', logPath);
  const env = { ...isolationEnv(), HC_BIN: fakeHc };
  const run = (args) => spawnSync(process.execPath, [PTY_LOCK_MJS, ...args], { encoding: 'utf8', timeout: 30_000, env, cwd: RUN });
  const r1 = run(['--lock', 't1', '--reason', 'r1', '--message', 'm1']);
  assert.equal(r1.status, 0, `--lock 应 exit 0（stderr: ${r1.stderr.slice(0, 120)}）`);
  const r2 = run(['--unlock', 't1']);
  assert.equal(r2.status, 0);
  const r3 = run(['--send', 't1', 'hello shell', '--reason', '部署']);
  assert.equal(r3.status, 0, `--send shell 应 exit 0（stderr: ${r3.stderr.slice(0, 120)}）`);
  const r4 = run(['--send', 't1', 'hello tui', '--tui', '--keep-lock']);
  assert.equal(r4.status, 0);
  const lines = readText(logPath).split('\n').filter(Boolean);
  assert.ok(lines.some((l) => l.startsWith('label t1 codinghub.pty_lock=r1 ')), `--lock 应落锁标签（实得：${lines.slice(0, 2).join(' ⏎ ')}）`);
  assert.ok(lines.some((l) => /^label t1 codinghub\.pty_lock= /.test(l)), '--unlock 应空值清除');
  const sendIdxs = lines.map((l, i) => (l.startsWith('send t1') ? i : -1)).filter((i) => i >= 0);
  assert.equal(sendIdxs.length, 2, `应恰两次 send（实得 ${JSON.stringify(lines.filter((l) => l.startsWith('send')))}`);
  const firstSend = sendIdxs[0];
  const lastSend = sendIdxs.at(-1);
  const keysBeforeFirstSend = lines.slice(0, firstSend).filter((l) => l.startsWith('keys t1'));
  assert.deepEqual(keysBeforeFirstSend.map((l) => l.split(' ').slice(0, 3).join(' ')), ['keys t1 ctrl+c'], '首轮 --send 默认 shell 模式应发 ctrl+c 破草稿锁');
  const keysBetweenSends = lines.slice(firstSend + 1, lastSend).filter((l) => l.startsWith('keys t1'));
  assert.deepEqual(keysBetweenSends.map((l) => l.split(' ').slice(0, 3).join(' ')), ['keys t1 ctrl+u'], '二次 --send --tui 应仅发 ctrl+u 清输入行');
  assert.ok(!lines.some((l) => l.startsWith('keys') && l.includes('ctrl+c') && lines.indexOf(l) > firstSend), '--tui 分支零 ctrl+c');
  const afterLastSend = lines.slice(lastSend + 1);
  assert.ok(!afterLastSend.some((l) => /^label t1 codinghub\.pty_lock= /.test(l)), '--keep-lock 发送后不得解锁');
  const releaseIdxs = lines.map((l, i) => (/^label t1 codinghub\.pty_lock= /.test(l) ? i : -1)).filter((i) => i >= 0);
  assert.equal(releaseIdxs.length, 2, `空值清除（--unlock 与首轮 --send 自动解锁）共两次（实得 ${releaseIdxs.length}）`);
  const deadHc = join(dir, 'dead-hc.cjs');
  writeFileSync(deadHc, [`#!${process.execPath}`, 'process.exit(7);', ''].join('\n'));
  chmodSync(deadHc, 0o755);
  const r5 = run(['--send', 't1', 'x', '--timeout-ms', '1000']);
  assert.equal(r5.status, 0);
  const r6 = spawnSync(process.execPath, [PTY_LOCK_MJS, '--send', 't1', 'x'], { encoding: 'utf8', timeout: 30_000, env: { ...env, HC_BIN: deadHc } });
  assert.equal(r6.status, 1, 'hc 调用失败应 exit 1');
  const r7 = spawnSync(process.execPath, [PTY_LOCK_MJS, '--bogus'], { encoding: 'utf8', timeout: 30_000, env });
  assert.equal(r7.status, 2, '用法错误应 exit 2');
});

// =====================================================================
console.log('==> [G2] I-090 后端：rotate.log 落盘/截尾 + 首败重试与保底回滚 + .pending-handoff.md 保全 + --force 主观归档复用 + revive 75s');

await check('G2a appendRotateLog：落盘 work/handoffs/<role>/rotate.log 带角色标签；超 262144 字节原地保留尾部 131072；异常静默不抛', () => {
  const root = join(RUN, 'g2a-root');
  const role = 'agent';
  assert.equal(rotate.appendRotateLog(root, role, '手术开始', '第一行'), true);
  const file = join(root, 'work', 'handoffs', role, 'rotate.log');
  const first = readText(file);
  assert.ok(first.includes(`[${role}] 手术开始: 第一行`), `日志行应含角色与内容（实得：${first}）`);
  writeFileSync(file, `HEAD-MARKER-${'x'.repeat(300_011)}-TAIL-MARKER`);
  assert.equal(rotate.appendRotateLog(root, role, '第二行', '截尾后追加'), true);
  const size = statSync(file).size;
  assert.ok(size > 131_072 && size < 131_072 + 400, `截尾后应≈131072 字节+新行（实得 ${size}）`);
  const tail = readText(file);
  assert.ok(tail.includes('第二行: 截尾后追加'), '截尾后新行应保留');
  assert.ok(tail.includes('TAIL-MARKER'), '尾部内容应保留');
  assert.ok(!tail.includes('HEAD-MARKER'), '头部 300KB 应被截掉');
  assert.equal(rotate.appendRotateLog(join(RUN, 'g2a-root2'), 'agent', '', 'detail'), true, 'tag/detail 为空异常静默吞掉绝不拋出');
  assert.equal(rotate.appendRotateLog(join(RUN, 'g2a-root2'), '', 'tag', 'detail'), false, '非法角色名应静默返回 false（绝不拋出阻塞主流程）');
});

await check('G2b hc send 首败进入二次复位重试成功（CLI --exec --inline）：逐字日志「首次发送启动命令失败，转入二次复位重试与回滚保护」+ awaiting_new + 接棒首句 + .pending-handoff.md 成功后删除 + rotate.log 落盘', () => {
  const sc = makeScenario('g2b-send-fail-retry', {
    launches: [{ needle: 'kimi', hit: 1, pid: 777020, argv: ['kimi', '--auto', '--model', 'kimi-2.0-turbo', '--session', 'session_48faf008-3bcb-401e-82bb-c3e902291c64'] }],
    statusNull: true, // I-065 重试门要求空闲壳 status=null
    sendFailCount: 1, // 首发以 exit 1 失败（I-090 首败重试实证）
    envExtra: { ROTATE_NULL_STATUS_WAIT_MS: '400' },
  });
  const p = rotateCli(['--prepare', '--engine', 'kimi', '--model', 'kimi-2.0-turbo'], sc);
  assert.equal(p.status, 0, `--prepare 应 exit 0（实得 ${p.status}：${p.stderr.slice(0, 200)}）`);
  writeFileSync(sc.pendingPath, PENDING_HANDOFF);
  const r = rotateCli(['--exec', '--inline'], sc);
  assert.equal(r.status, 0, `--exec --inline 应 exit 0（实得 ${r.status}：stdout=${r.stdout.slice(0, 200)} stderr=${r.stderr.slice(0, 240)}）`);
  assert.ok(r.stdout.includes('首次发送启动命令失败，转入二次复位重试与回滚保护'), `stdout 应含逐字自救日志（实得：${r.stdout.slice(0, 400)}）`);
  const st = readJson(sc.statePath);
  assert.ok(st.sends.length >= 2, `重试后应记录启动命令与接棒首句（实得 ${st.sends.length}）`);
  assert.ok(st.sends[0].includes("'kimi' '--auto'"), `首发成功（第 2 次尝试）应为 kimi 启动命令：${JSON.stringify(st.sends[0].slice(0, 90))}`);
  assert.ok(st.sends.at(-1).includes('[会话新生]'), '末发应为接棒首句');
  assert.ok(readText(sc.logPath).includes('send FAIL(0)'), '假 hc 日志应实证首发确实 exit 1 失败');
  const lock = readJson(sc.lockPath);
  assert.equal(lock.phase, 'awaiting_new', '重试成功应切 awaiting_new');
  assert.ok(!existsSync(sc.pendingPath), 'I-090：拉新成功写完 awaiting_new 后 .pending-handoff.md 应删除');
  const rlog = readText(sc.rotateLogPath);
  assert.ok(rlog.includes('首次发送启动命令失败，转入二次复位重试与回滚保护'), 'rotate.log 应落盘首发失败自救行');
  assert.ok(rlog.includes('会话新生手术完成'), 'rotate.log 应落盘手术完成行');
});

await check('G2c 首发与重试均失败 → I-060 保底回滚复活原会话（exit 7）+ .pending-handoff.md 保留（I-090 拉新失败不删）+ LATEST/archive 保留 + rotate.log 双行', () => {
  const sc = makeScenario('g2c-send-fail-rollback', {
    statusNull: true, // revive heal 依赖空闲壳 status=null
    sendFailCount: 2, // 首发与二次重试均以 exit 1 失败 → I-060 保底回滚
    reviveLaunches: [{ needle: '--resume', hit: 1, pid: 777030, argv: ['claude', '--dangerously-skip-permissions', '--resume', '11111111-2222-3333-4444-555555555555'] }],
    envExtra: { ROTATE_ENGINE_WAIT_MS: '700', ROTATE_NULL_STATUS_WAIT_MS: '400' },
  });
  const p = rotateCli(['--prepare', '--engine', 'kimi', '--model', 'kimi-2.0-turbo'], sc);
  assert.equal(p.status, 0, `--prepare 应 exit 0（实得 ${p.status}：${p.stderr.slice(0, 200)}）`);
  writeFileSync(sc.pendingPath, PENDING_HANDOFF);
  const r = rotateCli(['--exec', '--inline'], sc);
  assert.equal(r.status, 7, `两次首发均失败且回滚成功应 exit 7（实得 ${r.status}：stdout=${r.stdout.slice(0, 300)}）`);
  assert.ok(r.stdout.includes('首次发送启动命令失败，转入二次复位重试与回滚保护'), 'stdout 应含首发失败逐字日志');
  assert.ok(r.stderr.includes('已自动回滚复活原会话'), `stderr 应含逐字回滚告警（实得：${r.stderr.slice(0, 300)}）`);
  const st = readJson(sc.statePath);
  assert.ok(st.sends.length === 1 && st.sends[0].includes('--resume'), `仅 revive 复活 send 应成功入账（实得 ${JSON.stringify(st.sends.map((s) => s.slice(0, 60)))}）`);
  assert.ok(st.sends[0].includes('11111111-2222-3333-4444-555555555555'), '复活 send 应 resume 原会话');
  assert.ok(existsSync(sc.pendingPath), 'I-090：拉新失败路径 .pending-handoff.md 必须保留（绝不提前删）');
  assert.ok(existsSync(sc.latestPath), 'LATEST.md 应保留');
  assert.ok(!existsSync(sc.lockPath), '回滚成功应清除 .rotate.lock');
  const rlog = readText(sc.rotateLogPath);
  assert.ok(rlog.includes('首次发送启动命令失败，转入二次复位重试与回滚保护') && rlog.includes('已自动回滚复活原会话'), 'rotate.log 应含首发失败与回滚双行');
  assert.ok(!rlog.includes('会话新生手术完成'), '失败路径零手术完成行');
});

await check('G2d --force 复用同 oldId8 近期完整主观归档：含主观热记忆标记的快照 → 「复用近期完整主观归档」+ 主观正文进 LATEST + 零「客观简报（脚本硬兜底自动生成）」+ 手术成功 awaiting_new', async () => {
  const OLD = 'aaaa1111-2222-3333-4444-555555555555';
  const sc = makeScenario('g2d-force-reuse', {
    oldId: OLD,
    launches: [{ needle: 'claude', hit: 1, pid: 777040, argv: ['claude', '--dangerously-skip-permissions', '--resume', 'bbbb2222-3333-4444-5555-666666666666'] }],
    envExtra: { ROTATE_FORCE_WAIT_MS: '500', ROTATE_NULL_STATUS_WAIT_MS: '400' },
  });
  const body = [PENDING_HANDOFF, '', '独门暗号：蓝色猎豹凌晨起飞。'].join('\n');
  const snapName = '2026-01-01-0900-aaaa1111-handoff.md';
  writeFileSync(join(sc.archiveDir, snapName), [
    '---',
    `generated_at: '2026-01-01T09:00:00.000Z'`,
    "rotate_mode: 'auto'",
    "role: 'agent'",
    "engine: 'claude'",
    `old_session_id: '${OLD}'`,
    `handoff_snapshot: '${snapName}'`,
    '---',
    '',
    '# 会话新生交接 · agent · 2026-01-01-0900',
    '',
    '<!-- 以下为上一班会话自写的主观热记忆（来自 .pending-handoff.md，质检吸收后原文保留） -->',
    '',
    body,
    '',
    '## 归档索引（最近 5 班；按需 grep、永不整篇加载）',
    '',
    '（暂无更早归档）',
    '',
  ].join('\n'));
  const r = rotateCli(['--force'], sc);
  assert.equal(r.status, 0, `--force 应 exit 0（实得 ${r.status}：stdout=${r.stdout.slice(0, 300)} stderr=${r.stderr.slice(0, 240)}）`);
  assert.ok(r.stdout.includes('复用近期完整主观归档'), `stdout 应含逐字复用日志（实得：${r.stdout.slice(0, 400)}）`);
  assert.ok(r.stdout.includes(snapName), '复用日志应含快照名');
  assert.ok(r.stdout.includes('（主观交接已吸收）'), 'produced 路径应报「主观交接已吸收」');
  const latest = readText(sc.latestPath);
  assert.ok(latest.includes('蓝色猎豹凌晨起飞'), '主观正文应随吸收进 LATEST.md');
  assert.ok(latest.includes('<!-- 以下为上一班会话自写的主观热记忆'), 'LATEST 应保留主观热记忆标记');
  assert.ok(!latest.includes('客观简报（脚本硬兜底自动生成）'), '复用路径绝不应出现硬兜底客观简报');
  assert.equal(readJson(sc.lockPath).phase, 'awaiting_new', '手术成功应切 awaiting_new');
  assert.ok(!existsSync(sc.pendingPath), '手术成功后 .pending-handoff.md 已吸收删除');
  // findRecentSubjectiveArchive 纯函数边界：近期命中最新同 id8 含标记快照 / 全部过期 16 分钟 → null / id8 不匹配 → null / 无标记 → null
  const now = Date.now();
  const hit = rotate.findRecentSubjectiveArchive(sc.handoffDir, 'aaaa1111', now);
  assert.ok(hit && /-aaaa1111-handoff\.md$/.test(hit.name) && hit.text.includes('蓝色猎豹凌晨起飞'), `近期同 id8 含标记快照应命中（实得 ${hit?.name ?? 'null'}）`);
  for (const f of readdirSync(sc.archiveDir)) {
    if (f.endsWith('-aaaa1111-handoff.md')) utimesSync(join(sc.archiveDir, f), now - 16 * 60_000, now - 16 * 60_000);
  }
  assert.equal(rotate.findRecentSubjectiveArchive(sc.handoffDir, 'aaaa1111', Date.now()), null, '超 15 分钟应视为过期');
  assert.equal(rotate.findRecentSubjectiveArchive(sc.handoffDir, 'zzzz9999', Date.now()), null, 'id8 不匹配应 null');
  writeFileSync(join(sc.archiveDir, '2026-01-01-0930-bbbb2222-handoff.md'), '无标记的硬兜底代笔快照');
  assert.equal(rotate.findRecentSubjectiveArchive(sc.handoffDir, 'bbbb2222', Date.now()), null, '无主观热记忆标记的快照不得复用');
});

await check('G2d- 反例：archive 快照无主观热记忆标记（硬兜底代笔）→ 不复用，照常硬兜底（LATEST 出现「客观简报（脚本硬兜底自动生成）」）', () => {
  const OLD = 'cccc3333-2222-3333-4444-555555555555';
  const sc = makeScenario('g2d-force-noreuse', {
    oldId: OLD,
    launches: [{ needle: 'claude', hit: 1, pid: 777041, argv: ['claude', '--dangerously-skip-permissions', '--resume', 'dddd4444-3333-4444-5555-666666666666'] }],
    envExtra: { ROTATE_FORCE_WAIT_MS: '500', ROTATE_NULL_STATUS_WAIT_MS: '400' },
  });
  writeFileSync(join(sc.archiveDir, '2026-01-01-0900-cccc3333-handoff.md'), [
    '---', "engine: 'claude'", `old_session_id: '${OLD}'`, '---', '',
    '## 客观简报（脚本硬兜底自动生成）', '',
    '上一班未在限时内产出合格 `.pending-handoff.md`（硬兜底代笔，无主观热记忆标记）。',
    '',
    '## 归档索引（最近 5 班）', '',
  ].join('\n'));
  const r = rotateCli(['--force'], sc);
  assert.equal(r.status, 0, `--force 硬兜底应 exit 0（stderr: ${r.stderr.slice(0, 200)}）`);
  assert.ok(!r.stdout.includes('复用近期完整主观归档'), '无标记快照绝不得复用');
  assert.ok(r.stdout.includes('（硬兜底'), `produced=false 应报硬兜底（实得：${r.stdout.slice(-200)}）`);
  const latest = readText(sc.latestPath);
  assert.ok(latest.includes('客观简报（脚本硬兜底自动生成）'), '硬兜底路径 LATEST 应含客观简报');
  assert.ok(!latest.includes('蓝色猎豹凌晨起飞'), '零主观正文');
});

await check('G2e revive sendShellCommandClean：默认超时 75_000（签名默认值 + 两处调用点吃满新默认）；HC_BIN 夹具下默认 skipKeys（零 hc keys，唯一 send 不变式）；skipKeys:false + deps.hc 注入 → keys ctrl+c 先于 send', () => {
  // 静态：默认参数逐字 ≥ 75_000，且 healMember 两处壳复用/新壳调用点传 undefined 吃满新默认（不再显式 30_000）
  const reviveSrc = readText(REVIVE_MJS);
  assert.ok(reviveSrc.includes('export function sendShellCommandClean(addr, cmd, timeoutMs = 75_000, opts = {})'), '默认超时应为 75_000');
  assert.equal((reviveSrc.match(/sendShellCommandClean\([^\n]*30_000/g) || []).length, 0, '调用点不得残留显式 30_000');
  assert.equal((reviveSrc.match(/sendShellCommandClean\([^\n]*undefined,\s*\{ shellPid/g) || []).length, 2, '两处调用点应传 undefined 吃满默认 75s');
  // 动态：deps.hc 注入观察清草稿 keys；send 经模块级 hc（HC_BIN 日志假 hc 落盘观察）
  try { unlinkSync(INPROC_HC_LOG); } catch { /* 无日志 */ }
  const calls = [];
  const deps = { hc: (args, timeout) => { calls.push({ args, timeout }); return { status: 0, out: '', err: '' }; } };
  const r = revive.sendShellCommandClean('t1', 'claude --resume x', undefined, { skipKeys: false, deps });
  assert.equal(r.status, 0);
  assert.deepEqual(calls.map((c) => c.args[0]), ['keys'], '显式 skipKeys:false 应先发 hc keys ctrl+c 破 60s 草稿锁');
  assert.deepEqual(calls[0].args, ['keys', 't1', 'ctrl+c']);
  const inprocLog = readText(INPROC_HC_LOG).split('\n').filter(Boolean);
  const sendLine = inprocLog.find((l) => l.startsWith('send t1 '));
  assert.ok(sendLine, `send 应经模块级 hc（HC_BIN 日志假 hc）发出（实得：${inprocLog.join(' ⏎ ')}`);
  assert.ok(sendLine.includes('printf'), 'send 文本应带 I-059 复位前缀');
  try { unlinkSync(INPROC_HC_LOG); } catch { /* 无日志 */ }
  calls.length = 0;
  const r2 = revive.sendShellCommandClean('t1', 'echo hi', undefined, { deps });
  assert.equal(r2.status, 0);
  assert.deepEqual(calls, [], 'HC_BIN 已置位进程内默认 skipKeys：零 hc keys（唯一 send 不变式）');
  const log2 = readText(INPROC_HC_LOG).split('\n').filter(Boolean);
  assert.equal(log2.filter((l) => l.startsWith('send t1 ')).length, 1, `唯一 send（实得：${log2.join(' ⏎ ')}）`);
  assert.ok(log2.every((l) => !l.startsWith('keys')), '零 hc keys 落盘');
});

// =====================================================================
console.log('==> [G3] I-086 跨引擎快照：listEngineSessionIds 六类枚举 + captureNewNativeId 只接受全新 ID');

await check('G3a listEngineSessionIds：codexRollout 文件名+首行 session_meta / claudeJson（含 claudeConfigDir 双目录）/ agyDb / piSessions / kimiWire（索引+锁）/ sqlite 全枚举；未知引擎空 Set 永不抛', async () => {
  const home = join(RUN, 'g3a-home');
  mkdirSync(join(home, '.codex', 'sessions', '2026', '01', '01'), { recursive: true });
  const rollA = '0e0e0e0e-1111-2222-3333-444444444444';
  const rollB = '0f0f0f0f-1111-2222-3333-444444444444';
  writeFileSync(join(home, '.codex', 'sessions', '2026', '01', '01', `rollout-2026-01-01T09-00-00-${rollA}.jsonl`), `${JSON.stringify({ type: 'session_meta', payload: { id: rollB } })}\n${JSON.stringify({ type: 'response_item', payload: {} })}\n`);
  const cdir1 = join(home, '.claude', 'projects', 'projA');
  const cdir2 = join(home, '.claude', 'projects', 'projB');
  mkdirSync(cdir1, { recursive: true });
  mkdirSync(cdir2, { recursive: true });
  writeFileSync(join(cdir1, 'c1a1a1a1-2222-3333-4444-555555555555.jsonl'), '{}\n');
  writeFileSync(join(cdir2, 'c2b2b2b2-2222-3333-4444-555555555555.jsonl'), '{}\n');
  const isoClaude = join(RUN, 'g3a-claude-iso', 'projects', 'projC');
  mkdirSync(isoClaude, { recursive: true });
  writeFileSync(join(isoClaude, 'c3c3c3c3-2222-3333-4444-555555555555.jsonl'), '{}\n');
  mkdirSync(join(home, '.gemini', 'antigravity-cli', 'conversations'), { recursive: true });
  writeFileSync(join(home, '.gemini', 'antigravity-cli', 'conversations', 'agy1111-2222-3333-4444-555555555555.db'), 'x');
  const piDir = join(home, '.pi', 'agent', 'sessions', '--tmp-proj--');
  mkdirSync(piDir, { recursive: true });
  writeFileSync(join(piDir, '2026-01-01_09-00-00__--tmp-proj--_9a999999-2222-3333-4444-555555555555.jsonl'), '{}\n'); // 文件名末尾 _<uuid>.jsonl 直提
  writeFileSync(join(piDir, 'meta-8a888888-2222-3333-4444-555555555555.jsonl'), `${JSON.stringify({ type: 'session', id: '8a888888-2222-3333-4444-555555555555' })}\n`); // 文件名不命中 _<uuid> 后缀 → 回落首行 session id
  const kimiHome = join(home, '.kimi-code');
  mkdirSync(join(kimiHome, 'locks', 'sessions'), { recursive: true });
  writeFileSync(join(kimiHome, 'session_index.jsonl'), [
    JSON.stringify({ sessionId: '1a1a1a1a-2222-3333-4444-555555555555', sessionDir: join(kimiHome, 'sessions', 'wd_x', 'session_1a1a1a1a-2222-3333-4444-555555555555'), workDir: '/tmp' }),
    '坏行不是 JSON',
    '',
  ].join('\n'));
  writeFileSync(join(kimiHome, 'locks', 'sessions', '2b2b2b2b-2222-3333-4444-555555555555.lock'), '{}');
  const zdb = join(home, '.zcode', 'cli', 'db', 'db.sqlite');
  mkdirSync(dirname(zdb), { recursive: true });
  const req = createRequire(import.meta.url);
  const { DatabaseSync } = req('node:sqlite');
  const db = new DatabaseSync(zdb);
  db.exec('CREATE TABLE session (id TEXT, directory TEXT, time_updated TEXT, time_deleted TEXT, parent_id TEXT, task_type TEXT)');
  const ins = db.prepare('INSERT INTO session VALUES (?,?,?,?,?,?)');
  ins.run('zcode-1', '/tmp', '', '', null, 'interactive');
  ins.run('zcode-2', '/tmp', '', '', null, null);
  db.close();

  const withHome = (fn) => {
    const prev = process.env.HOME;
    process.env.HOME = home; // expandTilde 走调用时 homedir，运行时切换隔离家目录
    try { return fn(); } finally { process.env.HOME = prev; }
  };
  const codex = withHome(() => engines.listEngineSessionIds('codex'));
  assert.ok(codex.has(rollA) && codex.has(rollB), `codexRollout 应含文件名 UUID 与首行 session_meta id（实得 ${[...codex]}）`);
  const claude = withHome(() => engines.listEngineSessionIds('claude'));
  assert.ok(claude.has('c1a1a1a1-2222-3333-4444-555555555555') && claude.has('c2b2b2b2-2222-3333-4444-555555555555'), `claudeJson 应扫全部项目目录（实得 ${[...claude]}）`);
  const claudeIso = withHome(() => engines.listEngineSessionIds('claude', { claudeConfigDir: join(RUN, 'g3a-claude-iso') }));
  assert.ok(claudeIso.has('c3c3c3c3-2222-3333-4444-555555555555'), 'opts.claudeConfigDir 隔离目录应并入扫描');
  const agy = withHome(() => engines.listEngineSessionIds('agy'));
  assert.ok(agy.has('agy1111-2222-3333-4444-555555555555'), `agyDb 应枚举 conversations/<uuid>.db（实得 ${[...agy]}）`);
  const pi = withHome(() => engines.listEngineSessionIds('pi'));
  assert.ok(pi.has('9a999999-2222-3333-4444-555555555555') && pi.has('8a888888-2222-3333-4444-555555555555'), `piSessions 应含文件名 UUID 与首行 session id（实得 ${[...pi]}）`);
  const kimi = withHome(() => engines.listEngineSessionIds('kimi'));
  assert.ok(kimi.has('1a1a1a1a-2222-3333-4444-555555555555') && kimi.has('2b2b2b2b-2222-3333-4444-555555555555'), `kimiWire 应含索引行与锁文件 ID（实得 ${[...kimi]}）`);
  const zcode = withHome(() => engines.listEngineSessionIds('zcode'));
  assert.ok(zcode.has('zcode-1') && zcode.has('zcode-2'), `sqlite 只读全表应枚举 idCol（实得 ${[...zcode]}）`);
  assert.equal(withHome(() => engines.listEngineSessionIds('no-such-engine')).size, 0, '未知引擎返回空 Set');
  assert.equal(withHome(() => engines.listEngineSessionIds('claude', { claudeConfigDir: join(home, 'no-such-dir') })).has('c1a1a1a1-2222-3333-4444-555555555555'), true, '不存在的 claudeConfigDir 不阻塞默认目录扫描');
});

await check('G3b captureNewNativeId 跳过 excludeIds 既有旧 ID 仅接受全新 ID（CLI 端到端，kimi 翻面前台）：既有 kimi 会话在前台 → 「跳过目标引擎既有旧会话 ID」→ 翻面新 ID 才接受 + awaiting_new 新 ID 回写', () => {
  const OLD_KIMI = '1a2b3c4d-2222-3333-4444-555555555555';
  const NEW_KIMI = '5e6f7a8b-3333-4444-5555-666666666666';
  const sc = makeScenario('g3b-capture-skip-old', {
    launches: [{ needle: 'kimi', hit: 1, pid: 777050, argv: ['kimi', '--auto', '--model', 'kimi-2.0-turbo', '--session', OLD_KIMI] }],
    flipAfterGets: { after: 4, argv2: ['kimi', '--auto', '--model', 'kimi-2.0-turbo', '--session', NEW_KIMI] }, // 翻台后第 4 次 get 翻新 session（waitEngineForeground 恰消耗 2 次，capture 首查仍见旧 ID → 落跳过日志）
    envExtra: { ROTATE_NULL_STATUS_WAIT_MS: '400' },
  });
  // 目标引擎既有会话 ID 夹具（kimiWire 索引 + 锁文件）：excludeIds 快照将含 OLD_KIMI
  const kimiHome = join(sc.home, '.kimi-code');
  mkdirSync(join(kimiHome, 'sessions', 'wd_x', `session_${OLD_KIMI}`, 'agents', 'main'), { recursive: true });
  mkdirSync(join(kimiHome, 'locks', 'sessions'), { recursive: true });
  writeFileSync(join(kimiHome, 'session_index.jsonl'), `${JSON.stringify({ sessionId: OLD_KIMI, sessionDir: join(kimiHome, 'sessions', 'wd_x', `session_${OLD_KIMI}`), workDir: sc.proj })}\n`);
  writeFileSync(join(kimiHome, 'sessions', 'wd_x', `session_${OLD_KIMI}`, 'agents', 'main', 'wire.jsonl'), '{}\n');
  const p = rotateCli(['--prepare', '--engine', 'kimi', '--model', 'kimi-2.0-turbo'], sc);
  assert.equal(p.status, 0, `--prepare 应 exit 0（stderr: ${p.stderr.slice(0, 200)}）`);
  writeFileSync(sc.pendingPath, PENDING_HANDOFF);
  const r = rotateCli(['--exec', '--inline'], sc);
  assert.equal(r.status, 0, `--exec --inline 应 exit 0（实得 ${r.status}：stdout=${r.stdout.slice(0, 300)} stderr=${r.stderr.slice(0, 240)}）`);
  assert.ok(r.stdout.includes('跳过目标引擎既有旧会话 ID'), `应逐字落「跳过目标引擎既有旧会话 ID」（实得：${r.stdout.slice(0, 500)}）`);
  assert.ok(r.stdout.includes(OLD_KIMI.slice(0, 12)), '跳过日志应含被排除的旧 ID 前缀');
  const lock = readJson(sc.lockPath);
  assert.equal(lock.phase, 'awaiting_new');
  assert.equal(lock.newNativeId, NEW_KIMI, `只应接受全新诞生的 ID（实得 ${lock.newNativeId}）`);
  const roster = readText(sc.rosterPath);
  assert.ok(roster.includes(`| agent | kimi | t1 | ${NEW_KIMI} `), `roster 第 2/4 列应回写新引擎与新 ID（实得：${roster.split('\n').find((l) => l.includes('| agent |')) ?? ''}）`);
  assert.ok(!roster.includes(OLD_KIMI), 'roster 不得回写被排除的旧 ID');
});

await check('G3c 旧 ID 恒在前台 → captureNewNativeId 绝不误抓（捕获超时 exit 7 + 零 roster 回写 + 跳过日志实证排除逻辑生效）', () => {
  const OLD_KIMI = '9e8d7c6b-2222-3333-4444-555555555555';
  const sc = makeScenario('g3c-capture-never-old', {
    launches: [{ needle: 'kimi', hit: 1, pid: 777051, argv: ['kimi', '--auto', '--model', 'kimi-2.0-turbo', '--session', OLD_KIMI] }],
    envExtra: { ROTATE_NEWID_TIMEOUT_MS: '1200' },
  });
  const kimiHome = join(sc.home, '.kimi-code');
  mkdirSync(join(kimiHome, 'sessions', 'wd_x', `session_${OLD_KIMI}`, 'agents', 'main'), { recursive: true });
  writeFileSync(join(kimiHome, 'session_index.jsonl'), `${JSON.stringify({ sessionId: OLD_KIMI, sessionDir: join(kimiHome, 'sessions', 'wd_x', `session_${OLD_KIMI}`), workDir: sc.proj })}\n`);
  writeFileSync(join(kimiHome, 'sessions', 'wd_x', `session_${OLD_KIMI}`, 'agents', 'main', 'wire.jsonl'), '{}\n');
  const p = rotateCli(['--prepare', '--engine', 'kimi'], sc);
  assert.equal(p.status, 0, `--prepare 应 exit 0（stderr: ${p.stderr.slice(0, 200)}）`);
  writeFileSync(sc.pendingPath, PENDING_HANDOFF);
  const r = rotateCli(['--exec', '--inline'], sc);
  assert.equal(r.status, 7, `仅旧 ID 在前台应捕获超时 exit 7（实得 ${r.status}：stdout=${r.stdout.slice(0, 240)}）`);
  assert.ok(r.stderr.includes('捕获新原生 ID 超时'), `stderr 应含超时原因（实得：${r.stderr.slice(0, 200)}）`);
  assert.ok(r.stdout.includes('跳过目标引擎既有旧会话 ID'), '等待期应逐字落排除日志（I-086 快照排除实证）');
  const lock = readJson(sc.lockPath);
  assert.equal(lock.phase, 'switching', '失败锁应留 switching');
  assert.equal(lock.newNativeId, undefined, '零新 ID 回写');
  const roster = readText(sc.rosterPath);
  assert.ok(!roster.includes(OLD_KIMI), 'roster 绝不回写被排除旧 ID');
  assert.ok(roster.includes('11111111-2222-3333-4444-555555555555'), 'roster 保持旧 claude 会话 ID');
});

// =====================================================================
console.log('==> [G4] I-088 五门禁删老会话：单元矩阵 + 假 Unix socket 严格体校验 + --complete 端到端');

await check('G4a evaluateOldSessionCleanupGates：全过 { ok:true }；五门禁逐条破坏（缺锁/非 awaiting_new、新会话不存在、oldId===newId、终端不在线/引擎非前台/老进程仍存活、快照缺失）均 { ok:false } 且 reason 可读', () => {
  const handoffDir = join(RUN, 'g4a-handoff');
  mkdirSync(join(handoffDir, 'archive'), { recursive: true });
  writeFileSync(join(handoffDir, 'archive', 'snap.md'), '非空归档快照');
  const base = {
    state: 'rotating',
    lock: { phase: 'awaiting_new', blocked: false },
    latestMeta: { handoff_snapshot: 'snap.md', engine: 'claude', previous_engine: 'claude', old_session_id: 'old-1', new_session_id: 'new-1' },
    g: { error: null, state: 'live', fgArgv: 'claude --resume new-1', fgPid: 100, pid: 90 },
    oldEngine: 'claude',
    oldId: 'old-1',
    newEngine: 'claude',
    newId: 'new-1',
    handoffDir,
    deps: { nativeFileExists: () => true, nativeProcessAlive: () => false },
  };
  const ok = rotate.evaluateOldSessionCleanupGates(base);
  assert.deepEqual(ok, { ok: true, reason: '' }, `全过应 ok（实得 ${JSON.stringify(ok)}）`);
  const broken = (over, needle) => {
    const r = rotate.evaluateOldSessionCleanupGates({ ...base, ...over, deps: over.deps ?? base.deps });
    assert.equal(r.ok, false, `应不通过（实得 ${JSON.stringify(r)}）`);
    assert.ok(r.reason.includes(needle), `reason 应含「${needle}」（实得 ${r.reason}）`);
    return r;
  };
  broken({ lock: null }, '锁态非 awaiting_new'); // 缺锁
  broken({ lock: { phase: 'switching' } }, '锁态非 awaiting_new'); // 非 awaiting_new
  broken({ lock: { phase: 'awaiting_new', blocked: true } }, '锁态非 awaiting_new');
  broken({ state: 'rotating_blocked' }, '锁态非 awaiting_new');
  broken({ deps: { nativeFileExists: () => false, nativeProcessAlive: () => false } }, '盘上不存在'); // 新会话不存在
  broken({ newId: '?' }, 'new_session_id 为空');
  broken({ oldId: 'new-1' }, '相同'); // oldId === newId
  broken({ oldId: null }, 'old_session_id 为空');
  broken({ g: { error: 'terminal gone', state: null } }, '终端不在线'); // ④ 终端不在线
  broken({ g: { error: null, state: 'live', fgArgv: '/bin/bash' } }, '未在前台运行'); // ④ 新引擎非前台
  broken({ deps: { nativeFileExists: () => true, nativeProcessAlive: () => true } }, '仍存活'); // ④ 老进程仍存活
  broken({ latestMeta: { handoff_snapshot: '' } }, 'handoff_snapshot'); // ⑤ 快照缺失
  broken({ latestMeta: { handoff_snapshot: 'no-such.md' } }, '归档快照');
  broken({ latestMeta: { handoff_snapshot: '../escape.md' } }, 'handoff_snapshot');
  writeFileSync(join(handoffDir, 'archive', 'empty.md'), '');
  broken({ latestMeta: { handoff_snapshot: 'empty.md' } }, '不存在或为空');
});

const SOCK = join(RUN, 'agent-panel.sock'); // 与 AGENT_PANEL_UNIX_SOCKET 钉死同一路径（仅 mkdtemp 内）

await check('G4b deleteOldNativeSessionViaPanel（单元）：agy→antigravity 映射 + 严格体 { items:[{agent,sessionId}] } 键集恰 agent+sessionId 且出现 session_id 即 FAIL + 非 200/离线/白名单外/空 ID 仅 { ok:false } + deps 注入', async () => {
  const panel = await makePanelServer(SOCK, { status: 200 });
  HTTP_SERVERS.add(panel.server);
  try {
    const okAgy = await rotate.deleteOldNativeSessionViaPanel('agy', 'agyold-1-2345', {});
    assert.equal(okAgy.ok, true, `agy 应删除成功（实得 ${JSON.stringify(okAgy)}）`);
    assert.equal(panel.hits.length, 1);
    const h = panel.hits[0];
    assert.equal(h.method, 'POST');
    assert.equal(h.url, '/api/v1/sessions/delete');
    assert.ok(h.contentType.includes('application/json'), 'Content-Type 应为 application/json');
    assert.deepEqual(h.bodyKeys, ['items'], `体顶层键集应恰 items（实得 ${JSON.stringify(h.bodyKeys)}）`);
    assert.deepEqual(h.itemKeys, ['agent', 'sessionId'], `条目键集应恰 agent+sessionId，出现 session_id 即 FAIL（实得 ${JSON.stringify(h.itemKeys)}）`);
    assert.ok(!h.raw.includes('session_id'), `raw 体不得出现 snake_case session_id（实得 ${h.raw}）`);
    assert.equal(h.agent, 'antigravity', 'agy 应映射为 antigravity');
    assert.equal(h.sessionId, 'agyold-1-2345');
    const okClaude = await rotate.deleteOldNativeSessionViaPanel('claude', 'claude-old-1', {});
    assert.equal(okClaude.ok, true);
    assert.equal(panel.hits[1].agent, 'claude');
    assert.ok(panel.hits.every((x) => !x.raw.includes('session_id')), '全部请求 raw 体零 session_id');
  } finally {
    await panel.close();
    HTTP_SERVERS.delete(panel.server);
  }
  // 非 200：仅 { ok:false } 不抛错
  const boom = await makePanelServer(SOCK, { status: 500 });
  HTTP_SERVERS.add(boom.server);
  try {
    const r = await rotate.deleteOldNativeSessionViaPanel('claude', 'x1', {});
    assert.equal(r.ok, false);
    assert.ok((r.reason ?? '').includes('500'), `非 200 应带 HTTP 码原因（实得 ${JSON.stringify(r)}）`);
    assert.equal(boom.hits.length, 1);
  } finally {
    await boom.close();
    HTTP_SERVERS.delete(boom.server);
  }
  // 离线 socket：仅 { ok:false }
  const prevSock = process.env.AGENT_PANEL_UNIX_SOCKET;
  process.env.AGENT_PANEL_UNIX_SOCKET = join(RUN, 'no-such-panel.sock');
  try {
    const off = await rotate.deleteOldNativeSessionViaPanel('claude', 'x1', {});
    assert.equal(off.ok, false);
    assert.ok((off.reason ?? '').includes('不可达'), `离线应报 socket 不可达（实得 ${JSON.stringify(off)}）`);
  } finally {
    process.env.AGENT_PANEL_UNIX_SOCKET = prevSock;
  }
  // 白名单外 / 空 ID：零请求快速失败
  const wl = await rotate.deleteOldNativeSessionViaPanel('zcode', 'z-1', {});
  assert.equal(wl.ok, false);
  assert.ok((wl.reason ?? '').includes('白名单'), `非白名单引擎应拒绝（实得 ${JSON.stringify(wl)}）`);
  const empty = await rotate.deleteOldNativeSessionViaPanel('claude', '?', {});
  assert.equal(empty.ok, false);
  // deps.deleteOldSession 注入：成功透传 / 异常吞掉 / 假值归 false
  const seen = [];
  const inj = await rotate.deleteOldNativeSessionViaPanel('agy', 'agyold-2', { deps: { deleteOldSession: async (agent, id) => { seen.push([agent, id]); return { ok: true }; } } });
  assert.equal(inj.ok, true);
  assert.deepEqual(seen, [['antigravity', 'agyold-2']], '注入实现仍应收到映射后 agent');
  const injErr = await rotate.deleteOldNativeSessionViaPanel('claude', 'x', { deps: { deleteOldSession: () => { throw new Error('注入爆炸'); } } });
  assert.equal(injErr.ok, false);
  assert.ok((injErr.reason ?? '').includes('注入爆炸'));
  const injFalse = await rotate.deleteOldNativeSessionViaPanel('claude', 'x', { deps: { deleteOldSession: () => false } });
  assert.equal(injFalse.ok, false);
});

// 独立进程假 agent-panel（G4 CLI 端到端专用）：rotateCli 的 spawnSync 会阻塞本进程事件循环，
// in-process socket 服务端无法应答；故监听/严格记录均在独立 helper 子进程完成，请求摘要按行落盘。
const PANEL_HELPER = join(RUN, 's056-fake-panel.cjs');
writeFileSync(PANEL_HELPER, [
  `#!${process.execPath}`,
  `'use strict';`,
  `const fs = require('node:fs');`,
  `const http = require('node:http');`,
  `const SOCK = process.argv[2];`,
  `const MODE = process.argv[3]; // ok | boom（500）`,
  `const HITS = process.argv[4];`,
  `try { fs.rmSync(SOCK, { force: true }); } catch {}`,
  `const server = http.createServer((req, res) => {`,
  `  const chunks = [];`,
  `  req.on('data', (c) => chunks.push(c));`,
  `  req.on('end', () => {`,
  `    const raw = Buffer.concat(chunks).toString('utf8');`,
  `    let body = null; try { body = JSON.parse(raw); } catch {}`,
  `    const item = body && Array.isArray(body.items) ? body.items[0] : null;`,
  `    const hit = { method: req.method, url: req.url, contentType: String(req.headers['content-type'] ?? ''), bodyKeys: body && typeof body === 'object' ? Object.keys(body).sort() : null, agent: item && typeof item === 'object' ? String(item.agent ?? '') : null, sessionId: item && typeof item === 'object' ? String(item.sessionId ?? '') : null, itemKeys: item && typeof item === 'object' ? Object.keys(item).sort() : null, raw };`,
  `    try { fs.appendFileSync(HITS, JSON.stringify(hit) + '\\n'); } catch {}`,
  `    const status = MODE === 'boom' ? 500 : 200;`,
  `    res.writeHead(status, { 'Content-Type': 'application/json' });`,
  `    res.end(JSON.stringify(status === 200 ? { ok: true, deleted: 1 } : { error: 'boom（stage056 假服务端非 200 夹具）' }));`,
  `  });`,
  `});`,
  `server.listen(SOCK, () => { process.stdout.write('PANEL_READY'); });`,
  '',
].join('\n'));
chmodSync(PANEL_HELPER, 0o755);

/** 启动独立假 panel 子进程（等待 socket 文件出现即就绪）；返回 readHits/close。 */
const startPanelHelper = async (mode) => {
  const hitsFile = join(RUN, `panel-hits-${Math.random().toString(16).slice(2)}.jsonl`);
  writeFileSync(hitsFile, '');
  const proc = spawn(process.execPath, [PANEL_HELPER, SOCK, mode, hitsFile], { stdio: ['ignore', 'ignore', 'pipe'] });
  CHILD_PROCS.add(proc);
  let err = '';
  proc.stderr.on('data', (c) => { err += c.toString(); });
  const deadline = Date.now() + 8000;
  while (Date.now() < deadline && !existsSync(SOCK)) await sleep(50);
  assert.ok(existsSync(SOCK), `假 panel 子进程应就绪（stderr: ${err.slice(0, 200)}）`);
  return {
    proc,
    readHits: () => readText(hitsFile).split('\n').filter(Boolean).map((l) => JSON.parse(l)),
    close: async () => {
      try { proc.kill('SIGKILL'); } catch { /* 已退 */ }
      CHILD_PROCS.delete(proc);
      await sleep(100);
      try { rmSync(SOCK, { force: true }); } catch { /* 已清 */ }
    },
  };
};

/** 启动独立假 panel 子进程（等待 socket 文件出现即就绪）；返回 readHits/close。 */
const makeCompleteScenario = (name, opts = {}) => {
  const { engine = 'claude', oldId, newId, snapName = '2026-01-01-0900-snap-handoff.md', snapBody = '非空归档快照正文', withNewOnDisk = true, oldProcessAlive = false } = opts;
  const sc = makeScenario(name, {
    engine: 'claude',
    fgArgv: engine === 'agy' ? ['agy', '--conversation', newId] : ['claude', '--resume', newId],
    labels: { 'codinghub.lifecycle': 'rotating' },
    withNativeFile: false,
  });
  const now = Date.now();
  writeRotateLockFixture(sc, {
    pid: 2147483001, startedAt: now - 60_000, phaseStartedAt: now - 30_000,
    mode: 'auto', phase: opts.lockPhase ?? 'awaiting_new', retryCount: 0,
    oldNativeId: oldId, hcTerm: 't1', engine,
    ...(opts.lockOver ?? {}),
  });
  writeLatest(sc, {
    generated_at: '2026-01-01T09:00:00.000Z',
    rotate_mode: 'auto',
    role: 'agent',
    engine,
    previous_engine: engine,
    old_session_id: oldId,
    new_session_id: opts.latestNewId ?? newId,
    handoff_snapshot: snapName,
  });
  if (snapBody !== null) writeFileSync(join(sc.archiveDir, snapName), snapBody);
  const home = sc.home;
  if (engine === 'claude') {
    if (withNewOnDisk) {
      const pdir = join(home, '.claude', 'projects', 'proj');
      mkdirSync(pdir, { recursive: true });
      writeFileSync(join(pdir, `${newId}.jsonl`), '{}\n');
      if (opts.latestNewId) writeFileSync(join(pdir, `${opts.latestNewId}.jsonl`), '{}\n'); // same-id 变体：门禁③ 判定前门禁② 须先过
    }
    if (oldProcessAlive) {
      // claudeSocket liveness 夹具：pid=本测试进程（必活）+ messagingSocketPath 实存 → 老原生进程判定存活
      const sdir = join(home, '.claude', 'sessions');
      mkdirSync(sdir, { recursive: true });
      const sockFile = join(sdir, 'messaging.sock');
      writeFileSync(sockFile, '');
      writeFileSync(join(sdir, 'entry-old.json'), JSON.stringify({ sessionId: oldId, pid: process.pid, messagingSocketPath: sockFile }));
    }
  } else if (engine === 'agy' && withNewOnDisk) {
    const conv = join(home, '.gemini', 'antigravity-cli', 'conversations');
    mkdirSync(conv, { recursive: true });
    writeFileSync(join(conv, `${newId}.db`), 'x');
  }
  return sc;
};

/** .rotate.lock 夹具直写（writeRotateLock 同构 JSON）。 */
const writeRotateLockFixture = (sc, lock) => {
  writeFileSync(sc.lockPath, `${JSON.stringify(lock, null, 2)}\n`);
};

await check('G4c --complete 端到端全过（claude）：恰一次 POST /api/v1/sessions/delete + 体键集恰 agent+sessionId + 「老原生会话已彻底删除」+ exit 0', async () => {
  const panel = await startPanelHelper('ok');
  try {
    const sc = makeCompleteScenario('g4c-complete-ok', { oldId: 'old-cccc-1', newId: 'new-dddd-1' });
    const r = rotateCli(['--complete'], sc);
    assert.equal(r.status, 0, `--complete 应 exit 0（实得 ${r.status}：stdout=${r.stdout.slice(0, 400)} stderr=${r.stderr.slice(0, 240)}）`);
    const hits = panel.readHits();
    assert.equal(hits.length, 1, `门禁全过应恰一次删除调用（实得 ${hits.length}；stdout=${r.stdout.slice(0, 400)}）`);
    const h = hits[0];
    assert.equal(h.method, 'POST');
    assert.equal(h.url, '/api/v1/sessions/delete');
    assert.deepEqual(h.bodyKeys, ['items']);
    assert.deepEqual(h.itemKeys, ['agent', 'sessionId']);
    assert.ok(!h.raw.includes('session_id'), `raw 体零 snake_case session_id（实得 ${h.raw}）`);
    assert.equal(h.agent, 'claude');
    assert.equal(h.sessionId, 'old-cccc-1');
    assert.ok(r.stdout.includes('老原生会话已彻底删除'), `stdout 应含删除成功行（实得：${r.stdout.slice(0, 300)}）`);
    assert.ok(readText(sc.rotateLogPath).includes('老原生会话已彻底删除'), 'rotate.log 应落盘删除行');
    assert.ok(!existsSync(sc.lockPath), '--complete 应解标删锁');
    assert.equal(readJson(sc.statePath).terminals.t1.labels['codinghub.lifecycle'], undefined, 'lifecycle 标签应清除');
  } finally {
    await panel.close();
  }
});

await check('G4d --complete 端到端门禁全过（agy）：agent 映射 antigravity + 新会话盘上校验走隔离账号 conversations/<id>.db', async () => {
  const panel = await startPanelHelper('ok');
  try {
    const sc = makeCompleteScenario('g4d-complete-agy', { engine: 'agy', oldId: 'agyold-aaaa-1', newId: 'agynew-bbbb-1' });
    const r = rotateCli(['--complete'], sc);
    assert.equal(r.status, 0, `--complete 应 exit 0（stderr: ${r.stderr.slice(0, 200)}）`);
    const hits = panel.readHits();
    assert.equal(hits.length, 1, `应恰一次删除调用（实得 ${hits.length}；stdout=${r.stdout.slice(0, 400)}）`);
    assert.equal(hits[0].agent, 'antigravity', 'agy 应映射为 antigravity');
    assert.equal(hits[0].sessionId, 'agyold-aaaa-1');
  } finally {
    await panel.close();
  }
});

await check('G4e --complete 五门禁逐条破坏（缺锁/非 awaiting_new/新会话不存在/oldId===newId/老进程仍存活/快照缺失）→ 零删除调用 + 「老原生会话删除跳过」落 rotate.log + exit 0', async () => {
  const panel = await startPanelHelper('ok');
  const variants = [
    ['g4e-no-lock', { lockOver: { __deleteLock: true } }, '锁态非 awaiting_new'],
    ['g4e-phase-switching', { lockPhase: 'switching' }, '锁态非 awaiting_new'],
    ['g4e-new-missing', { withNewOnDisk: false }, '盘上不存在'],
    ['g4e-same-id', { latestNewId: 'old-cccc-2' }, '相同'],
    ['g4e-old-alive', { oldProcessAlive: true }, '仍存活'],
    ['g4e-snap-missing', { snapBody: null }, '归档快照'],
  ];
  try {
    const baseline = panel.readHits().length;
    for (const [name, over, needle] of variants) {
      const sc = makeCompleteScenario(name, { oldId: 'old-cccc-2', newId: 'new-dddd-2', ...over });
      if (over.lockOver?.__deleteLock) { try { unlinkSync(sc.lockPath); } catch { /* 已无 */ } }
      const r = rotateCli(['--complete'], sc);
      assert.equal(r.status, 0, `${name}：门禁破坏 --complete 仍应 exit 0（实得 ${r.status}：stdout=${r.stdout.slice(0, 200)} stderr=${r.stderr.slice(0, 200)}）`);
      const hits = panel.readHits();
      assert.equal(hits.length, baseline, `${name}：必须零删除调用（实得 ${hits.length - baseline} 次新调用）`);
      assert.ok(r.stdout.includes('老原生会话删除跳过'), `${name}：stdout 应含跳过行（实得：${r.stdout.slice(0, 300)}）`);
      assert.ok(r.stdout.includes(needle), `${name}：跳过原因应含「${needle}」（实得：${r.stdout.split('\n').find((l) => l.includes('删除跳过')) ?? ''}）`);
      assert.ok(readText(sc.rotateLogPath).includes('老原生会话删除跳过'), `${name}：rotate.log 应落盘跳过行`);
      assert.ok(!existsSync(sc.lockPath), `${name}：--complete 正常解标删锁不受门禁影响`);
    }
  } finally {
    await panel.close();
  }
});

await check('G4f --complete 门禁全过但 agent-panel 返回 500 → 仅 { ok:false } 落跳过行 + 零二次调用 + exit 0（绝不阻塞解标）', async () => {
  const panel = await startPanelHelper('boom');
  try {
    const sc = makeCompleteScenario('g4f-complete-500', { oldId: 'old-eeee-1', newId: 'new-ffff-1' });
    const r = rotateCli(['--complete'], sc);
    assert.equal(r.status, 0, `删除失败仍应 exit 0（stderr: ${r.stderr.slice(0, 200)}）`);
    const hits = panel.readHits();
    assert.equal(hits.length, 1, '应恰一次删除尝试');
    assert.ok(r.stdout.includes('老原生会话删除跳过') && r.stdout.includes('500'), `应落非 200 跳过原因（实得：${r.stdout.slice(0, 300)}）`);
    assert.ok(readText(sc.rotateLogPath).includes('老原生会话删除跳过'));
  } finally {
    await panel.close();
  }
});

// =====================================================================
console.log('==> [G5] I-090 前端 & /_portal/api/rotate/active：collectActivePtyLocks + active 键集兼容 + portal/index 行为');

await check('G5a collectActivePtyLocks（driver 子进程动态 import）：locks 形状键集恰 [hcTerm,address,name,reason,message,lockedAt] + TTL 过期跳过 / 无时间戳有效 / 空 reason 跳过 / 缺 labels 回落单终端 hc get', () => {
  const now = 1_700_000_050_000;
  const t = (address, labels, extra = {}) => ({ address, name: address, state: 'live', labels, ...extra });
  const task = {
    op: 'ptylocks',
    now,
    hc: {
      ls: { out: JSON.stringify({ terminals: [
        t('t_lock', { 'codinghub.pty_lock': '部署中', 'codinghub.pty_lock_msg': 'msg-x', 'codinghub.pty_lock_at': String(now - 60_000) }),
        t('t_expired', { 'codinghub.pty_lock': '过期锁', 'codinghub.pty_lock_at': String(now - 11 * 60_000) }),
        t('t_noat', { 'codinghub.pty_lock': '无时间戳' }),
        t('t_empty', { 'codinghub.pty_lock': '   ' }),
        { address: 't_nolabels', name: 't_nolabels', state: 'live' },
      ] }) },
      get: { out: JSON.stringify({ address: 't_nolabels', name: 't_nolabels', labels: { 'codinghub.pty_lock': '回落锁' } }) },
    },
  };
  const r = runDriver(task);
  const locks = driverJson(r, 'LOCKS_JSON:');
  assert.equal(locks.length, 3, `TTL 过期与空 reason 应跳过（实得 ${JSON.stringify(locks)}）`);
  const names = locks.map((l) => l.hcTerm).sort();
  assert.deepEqual(names, ['t_lock', 't_noat', 't_nolabels']);
  const lock = locks.find((l) => l.hcTerm === 't_lock');
  assert.deepEqual(
    Object.keys(lock),
    ['hcTerm', 'address', 'name', 'reason', 'message', 'lockedAt'],
    `locks 项字段集合逐字（实得 ${JSON.stringify(Object.keys(lock))}）`,
  );
  assert.deepEqual([lock.reason, lock.message, lock.lockedAt], ['部署中', 'msg-x', now - 60_000]);
  assert.equal(lock.address, 't_lock');
  const noat = locks.find((l) => l.hcTerm === 't_noat');
  assert.deepEqual([noat.reason, noat.message, noat.lockedAt], ['无时间戳', null, null], '无时间戳默认有效且 message 归 null');
  const nolabels = locks.find((l) => l.hcTerm === 't_nolabels');
  assert.equal(nolabels.reason, '回落锁', '缺 labels 应回落单终端 hc get');
});

await check('G5b 活体 server /_portal/api/rotate/active：active 项 10 键集逐字兼容（042 V8 写法）+ locks 数组集成（PTY 锁标签终端）+ rotating 判定', async () => {
  const projR = join(RUN, 'proj-active');
  mkdirSync(join(projR, 'ledger'), { recursive: true });
  mkdirSync(join(projR, 'work', 'runtime'), { recursive: true });
  mkdirSync(join(projR, 'work', 'handoffs', 'leader'), { recursive: true });
  writeFileSync(join(projR, 'ledger', 'roster.md'), [
    '# roster', '', 'mode: S', 'full_access: true', '',
    '| 职位 | 引擎 | hc终端 | 原生会话id | 主目录 | space | 状态 | 备注 |',
    '|---|---|---|---|---|---|---|---|',
    '| human | — | — | — | — | — | — | 决策者 |',
    `| leader | claude | t1 | leader-old-1 | ${projR} | sp | 🟢 |  |`,
    '',
  ].join('\n'));
  writeFileSync(join(projR, 'work', 'runtime', 'watchdog.md'), 'state: normal\n<!-- machine {"hcCoreDown":false} -->\n');
  const now = Date.now();
  writeFileSync(join(projR, 'work', 'handoffs', 'leader', '.rotate.lock'), `${JSON.stringify({ pid: 2147483001, startedAt: now - 120_000, phaseStartedAt: now - 60_000, mode: 'auto', phase: 'awaiting_new', retryCount: 0, oldNativeId: 'leader-old-1', hcTerm: 't1', engine: 'claude' }, null, 2)}\n`);
  const scHc = writeFakeHc(RUN, 'g5b', {
    statePath: join(RUN, 'g5b-hcstate.json'),
    logPath: join(RUN, 'g5b-hclog.txt'),
    embed: { cwd: projR, terminals: {
      t1: { pid: 2147483010, fgPid: 2147483011, fgArgv: ['claude', '--resume', 'leader-new-1'], labels: { 'codinghub.lifecycle': 'rotating' } },
      t2: { pid: 2147483012, fgPid: 2147483012, fgArgv: ['/bin/bash'], labels: { 'codinghub.pty_lock': '构建投递中', 'codinghub.pty_lock_msg': '稍候', 'codinghub.pty_lock_at': String(now - 30_000) } },
    } },
  });
  const authFile = join(RUN, 'g5b-auth.json');
  const devicesFile = join(RUN, 'g5b-devices.json');
  const driveToken = 's056-drive-token-abcdef123456';
  const { createHash } = await import('node:crypto');
  writeFileSync(devicesFile, JSON.stringify({ version: 1, devices: [
    { id: 'dev-drive-1', label: 'Test Drive', role: 'drive', source: 'codinghub', token_hash: createHash('sha256').update(driveToken).digest('hex'), created_at: '2026-11-28T00:00:00Z' },
  ], revoked: {} }));
  writeFileSync(authFile, '{}');
  writeFileSync(process.env.CODINGHUB_PROJECTS_FILE, JSON.stringify({ version: 3, projects: [{ dir: projR, mode: 'S', time: '2026-11-28T00:00:00Z' }] }));
  const port = await freePort();
  assert.notEqual(port, 7320, '临时服务端口绝不能是现网 7320');
  const serverEnv = {
    ...isolationEnv(),
    CODINGHUB_NO_LISTEN: undefined, // 活体 server 唯一监听例外（沿 test-stage053 D3 先例）
    CODINGHUB_AUTH_FILE: authFile,
    CODINGHUB_DEVICES_FILE: devicesFile,
    INITIALIZER_PORT: String(port),
    INITIALIZER_ALLOWED_ROOTS: RUN,
    HC_BIN: scHc,
  };
  delete serverEnv.CODINGHUB_NO_LISTEN;
  const proc = spawn(process.execPath, [SERVER_MJS], { cwd: RUN, env: serverEnv, stdio: ['ignore', 'pipe', 'pipe'] });
  CHILD_PROCS.add(proc);
  let serverErr = '';
  proc.stderr.on('data', (c) => { serverErr += c.toString(); });
  try {
    const deadline = Date.now() + 15_000;
    let healthy = false;
    while (Date.now() < deadline && !healthy) {
      try { const h = await httpReq(port, { path: '/_portal/health' }); healthy = h.status === 200; } catch { /* retry */ }
      if (!healthy) await sleep(150);
    }
    assert.ok(healthy, `server 应在 15s 内健康（stderr: ${serverErr.slice(0, 240)}）`);
    await sleep(2500); // 等启动期在册项目 watchdog --tick 收尾（HC_BIN 假 hc + WATCHDOG_NO_SEND，零外部副作用）
    const r = await httpReq(port, { path: '/_portal/api/rotate/active', headers: { Cookie: `ch_device=${driveToken}`, Host: `127.0.0.1:${port}` } });
    assert.equal(r.status, 200, `应 200（实得 ${r.status}：${r.body.slice(0, 160)}）`);
    const j = JSON.parse(r.body);
    assert.equal(j.ok, true);
    assert.equal(j.active.length, 1, `rotating 锁项应恰 1（实得 ${JSON.stringify(j.active)}）`);
    const sup = j.active[0];
    assert.deepEqual(
      Object.keys(sup),
      ['project', 'dir', 'role', 'hcTerm', 'address', 'engine', 'lifecycle', 'phase', 'mode', 'startedAt'],
      `active 既有字段集合逐字（042 V8 兼容；实得 ${JSON.stringify(Object.keys(sup))}）`,
    );
    assert.equal(sup.role, 'leader');
    assert.equal(sup.hcTerm, 't1');
    assert.equal(sup.lifecycle, 'rotating');
    assert.equal(sup.phase, 'awaiting_new');
    assert.equal(sup.engine, 'claude');
    assert.equal(sup.startedAt, now - 120_000);
    assert.ok(Array.isArray(j.locks), 'locks 应为数组');
    assert.equal(j.locks.length, 1, `PTY 锁终端应恰 1（实得 ${JSON.stringify(j.locks)}）`);
    const lk = j.locks[0];
    assert.deepEqual(Object.keys(lk), ['hcTerm', 'address', 'name', 'reason', 'message', 'lockedAt']);
    assert.equal(lk.hcTerm, 't2');
    assert.equal(lk.reason, '构建投递中');
    assert.equal(lk.message, '稍候');
    assert.equal(lk.lockedAt, now - 30_000);
  } finally {
    try { proc.kill('SIGTERM'); } catch { /* 已退 */ }
    await sleep(300);
    try { proc.kill('SIGKILL'); } catch { /* 已退 */ }
    CHILD_PROCS.delete(proc);
  }
});

/** 从 src 提取 anchor 所在函数体（体开括号取首行末个 '{'，花括号配平）。 */
const extractBalanced = (src, anchor) => {
  const i = src.indexOf(anchor);
  assert.ok(i >= 0, `源码应含 ${JSON.stringify(anchor)}`);
  const lineEnd = src.indexOf('\n', i);
  const open = src.lastIndexOf('{', lineEnd);
  assert.ok(open > i, `应能在签名行内定位体开括号（anchor=${anchor}）`);
  let depth = 0;
  for (let j = open; j < src.length; j++) {
    if (src[j] === '{') depth += 1;
    else if (src[j] === '}') {
      depth -= 1;
      if (depth === 0) return src.slice(i, j + 1);
    }
  }
  throw new Error(`花括号未闭合（anchor=${anchor}）`);
};

/** 迷你 DOM 节点（支撑 syncOvisPaneLocks 行为 harness 的 querySelector/createElement/事件面）。 */
const makeNode = (tag = 'div') => {
  const node = {
    tagName: tag, className: '', id: '', style: {}, textContent: '', children: [], attrs: {}, parent: null,
    value: '', events: [], clicked: 0, blurred: false,
    appendChild(c) { c.parent = node; node.children.push(c); return c; },
    removeChild(c) { const i = node.children.indexOf(c); if (i >= 0) node.children.splice(i, 1); c.parent = null; },
    replaceChildren(...cs) { for (const c of node.children) c.parent = null; node.children = cs; for (const c of cs) c.parent = node; },
    setAttribute(k, v) { node.attrs[k] = String(v); },
    getAttribute(k) { return k in node.attrs ? node.attrs[k] : null; },
    hasAttribute(k) { return k in node.attrs; },
    removeAttribute(k) { delete node.attrs[k]; },
    remove() { if (node.parent) node.parent.removeChild(node); },
    click() { node.clicked += 1; },
    blur() { node.blurred = true; },
    dispatchEvent(ev) { node.events.push(ev); return true; },
    walk(fn) {
      if (fn(node)) return node;
      for (const c of node.children) { const h = c.walk ? c.walk(fn) : null; if (h) return h; }
      return null;
    },
    descendants() { const out = []; node.walk((n) => { out.push(n); return false; }); return out; },
    contains(x) { return node === x || node.descendants().includes(x); },
    querySelector(sel) {
      const m = /^([a-z-]*)(?:\.([\w-]+))?(?:\[([a-z-]+)="([^"]*)"\])?$/.exec(sel);
      assert.ok(m, `harness 仅支持简单选择器（实得 ${sel}）`);
      const [, tag, cls, attr, attrVal] = m;
      return node.descendants().find((n) => n !== node
        && (!tag || n.tagName === tag)
        && (!cls || String(n.className).split(/\s+/).includes(cls))
        && (!attr || n.attrs[attr] === attrVal)) || null;
    },
  };
  return node;
};

/** portal.html 行为 harness：提取锁屏相关函数并注入 mock document/window（同步执行、零浏览器依赖）。 */
const makePortalHarness = ({ detectPane = 't1', fetchCalls = [] } = {}) => {
  const src = readText(PORTAL_HTML);
  const start = src.indexOf('function collectLockedTerms');
  const end = src.indexOf("window.addEventListener('message'");
  assert.ok(start >= 0 && end > start, 'portal.html 应含锁屏函数区段');
  const body = [
    'const OPTIMISTIC_LOCK_TTL_MS = 15000;',
    'const optimisticLocks = new Map();',
    'const rescuedDraftSigByTerm = new Map();',
    'let activeRotates = [];',
    'let activePtyLocks = [];',
    src.slice(start, end),
    'return { collectLockedTerms, rescueTerminalDraftToComposer, syncOvisPaneLocks, optimisticLocks, rescuedDraftSigByTerm, setRows: (rotates, locks) => { activeRotates = rotates; activePtyLocks = locks; } };',
  ].join('\n');
  // 外层 document：getElementById(frameOvis / rotateStageOverlay)
  const stageEl = makeNode('div');
  stageEl.style.display = 'none';
  const outerDoc = {
    getElementById(id) {
      if (id === 'frameOvis') return { contentDocument: innerDoc, contentWindow: win };
      if (id === 'rotateStageOverlay') return stageEl;
      return null;
    },
  };
  // 内层 doc：Ovis iframe 文档
  const innerDoc = {
    head: makeNode('head'),
    documentElement: makeNode('html'),
    activeElement: null,
    __chPtyLockHooked: undefined,
    listeners: {},
    createElement(tag) { return makeNode(tag); },
    getElementById(id) { return this._ids?.[id] ?? null; },
    addEventListener(type, fn) { if (!innerDoc.listeners[type]) innerDoc.listeners[type] = []; innerDoc.listeners[type].push(fn); },
    querySelectorAll(sel) { return String(sel).includes('pane-frame') ? innerDoc._panes : []; },
    _ids: {},
    _panes: [],
  };
  // 假 win：localStorage/sessionStorage + StorageEvent/Event + getComputedStyle
  const mkStore = () => {
    const m = new Map();
    return {
      getItem: (k) => (m.has(k) ? m.get(k) : null),
      setItem: (k, v) => m.set(k, String(v)),
      removeItem: (k) => m.delete(k),
      key: (i) => [...m.keys()][i] ?? null,
      get length() { return m.size; },
      _m: m,
    };
  };
  const win = {
    localStorage: mkStore(),
    sessionStorage: mkStore(),
    StorageEvent: class { constructor(type, init) { this.type = type; Object.assign(this, init ?? {}); } },
    Event: class { constructor(type, init) { this.type = type; Object.assign(this, init ?? {}); } },
    dispatched: [],
    dispatchEvent(ev) { win.dispatched.push(ev); return true; },
    getComputedStyle() { return { position: 'absolute' }; },
    HTMLTextAreaElement: { prototype: {} },
  };
  const fetchMock = async (url, opts) => { fetchCalls.push({ url, opts }); return { ok: true }; };
  const api = new Function('document', 'detectActiveOvisPaneId', 'fetch', `'use strict';\n${body}`)(outerDoc, () => detectPane, fetchMock);
  const makePane = (term, { withToggle = true, withTextarea = null } = {}) => {
    const pane = makeNode('div');
    pane.tagName = 'div';
    pane.attrs['data-layout-pane'] = term;
    pane.className = 'pane-frame';
    if (withToggle) {
      const toggle = makeNode('button');
      toggle.className = 'lens-toggle';
      toggle.attrs['data-view'] = 'terminal';
      pane.appendChild(toggle);
    }
    if (withTextarea) pane.appendChild(withTextarea);
    innerDoc._panes.push(pane);
    return pane;
  };
  return { api, win, innerDoc, stageEl, makePane, setPanes: (arr) => { innerDoc._panes = arr; } };
};

await check('G5c portal.html 静态：.ch-pty-lock-overlay CSS 与捕获拦截器 / data-ch-pty-locked / lens-toggle[data-view="terminal"] / rotating_blocked 放开 / rescue 函数与存储键 / postMessage 双类型与 ev.origin 校验 / 轮询 2000ms 存储 j.active+j.locks / #rotateLiveBadge 与 #rotateStageOverlay 保留 / 末 <script> node --check', () => {
  const src = readText(PORTAL_HTML);
  assert.ok(src.includes('.ch-pty-lock-overlay { position: absolute; inset: 0; z-index: 9999;'), '全覆盖遮罩应撑满 pane（absolute+inset0+z9999）');
  assert.ok(src.includes(`'.pane-frame[data-ch-pty-locked="1"] { cursor: not-allowed; }'`), '锁定 pane 应有禁用光标样式');
  assert.ok(src.includes(`ev.target?.closest?.('.pane-frame[data-ch-pty-locked="1"]')`), '捕获拦截器应严格限定锁定 pane 内部事件');
  for (const type of ['click', 'pointerdown', 'mousedown', 'keydown', 'keypress', 'beforeinput', 'input', 'paste']) {
    assert.ok(src.includes(`'${type}'`), `捕获拦截应覆盖 ${type}`);
  }
  // 阶段 059 正向断言：058 强制切 Chat / 顶栏拦截已彻底移除——锁屏绝不自动切页、绝不写顶栏锁标记、绝不拦顶栏与快捷键
  for (const gone of ['data-ch-active-pane-locked', '__chAllowInternalClick', '__chHeaderSwitchAt', '__chAllowHeaderSwitch', 'headerSwitchBtn', 'lens-toggle', 'lens-option', 'view-switch', 'is-chat', 'is-terminal', '禁切终端']) {
    assert.ok(!src.includes(gone), `058 强制切页/顶栏拦截痕迹应彻底移除（绝不自动切页/绝不拦顶栏）：${gone}`);
  }
  assert.ok(src.includes('已锁定本会话界面（禁输入），完成后自动恢复（终端未发草稿将在解锁后自动还回输入框）'), '锁屏副标题应为 059 契约新文案（用户留在当前视图）');
  assert.ok(src.includes(`if (a?.lifecycle !== 'rotating') continue; // rotating_blocked 必须解锁`), 'rotating_blocked 必须放开切终端排障');
  assert.ok(src.includes('function rescueTerminalDraftToComposer('), 'rescueTerminalDraftToComposer 应在位');
  for (const needle of ['ovis:terminal-line:', 'ovis:terminal-draft:', 'ovis:composer-draft:', "'/_portal/api/pane/keys'", "'ctrl+u'", 'new win.StorageEvent(', 'new win.Event(']) {
    assert.ok(src.includes(needle), `rescue 路径应含 ${needle}`);
  }
  assert.ok(src.includes('rescuedDraftSigByTerm.get(term) === draftText'), '同草稿签名去重（防 2 秒轮询重复搬运）');
  assert.ok(src.includes('OPTIMISTIC_LOCK_TTL_MS = 15000'), '乐观锁 15s 有效期');
  const msgBlock = src.slice(src.indexOf("window.addEventListener('message'"), src.indexOf('/** 顶部中央大号悬浮重生提示牌'));
  assert.ok(msgBlock.includes("ev.origin !== window.location.origin"), 'message 必须校验 ev.origin 同源');
  assert.ok(msgBlock.includes("'codinghub:rotate-started'") && msgBlock.includes("'codinghub:rotate-refresh'"), '应同时处理两种消息类型');
  assert.ok(msgBlock.includes('optimisticLocks.set(d.hcTerm') && msgBlock.includes('renderRotateLiveBadge()') && msgBlock.includes('pollActiveRotates()'), 'rotate-started 应 0 秒写乐观锁并同步上锁+刷新');
  assert.ok(msgBlock.includes('optimisticLocks.delete(d.hcTerm') && msgBlock.includes('optimisticLocks.clear()'), 'rotate-refresh 应清理乐观锁');
  assert.ok(src.includes('activePtyLocks = Array.isArray(j.locks) ? j.locks : [];'), '轮询应存储 j.locks');
  assert.ok(src.includes('activeRotates = Array.isArray(j.active) ? j.active : [];'), '轮询应存储 j.active');
  assert.ok(src.includes('setInterval(pollActiveRotates, 2000)'), '轮询间隔应缩至 2000ms');
  assert.ok(/id="rotateLiveBadge"/.test(src), '#rotateLiveBadge 保留（043 P1 兼容）');
  assert.ok(/#rotateLiveBadge\s*\{/.test(src) && /#rotateLiveBadge\.rotating_blocked\s*\{/.test(src), '#rotateLiveBadge 双态 CSS 保留');
  assert.ok(/id="rotateStageOverlay"/.test(src), '#rotateStageOverlay 保留');
  assert.ok(src.includes('已将终端未发草稿暂存至聊天输入框'), '遮罩副标题应含草稿搬运追加句');
  assert.ok(src.includes('可随时点击左侧栏切换到其他会话继续工作'), '遮罩提示条文案');
  const iNav = src.indexOf('<nav');
  const iStage = src.indexOf('class="stage"') >= 0 ? src.indexOf('class="stage"') : src.indexOf('<main');
  const iOverlay = src.indexOf('id="rotateStageOverlay"');
  const iScript = src.lastIndexOf('<script>');
  assert.ok(iNav > 0 && iNav < iOverlay && iOverlay < iScript, `DOM 顺序 nav<overlay<script（实得 ${JSON.stringify({ iNav, iStage, iOverlay, iScript })}）`);
  const scripts = [...src.matchAll(/<script>([\s\S]*?)<\/script>/g)].map((m) => m[1]);
  const js = scripts.at(-1) || '';
  assert.ok(js.length > 0, '应存在 <script> 块');
  const tmp = join(RUN, `portal-check-${process.pid}.js`);
  try {
    writeFileSync(tmp, js);
    const r = spawnSync(process.execPath, ['--check', tmp], { encoding: 'utf8' });
    assert.equal(r.status, 0, `末 <script> node --check 应通过：${(r.stderr || '').slice(0, 300)}`);
  } finally {
    try { unlinkSync(tmp); } catch { /* 已删 */ }
  }
});

await check('G5d portal.html 行为（harness）：rotating 命中 pane 绝不自动切页（lens-toggle 零点击） + data-ch-pty-locked + 撑满遮罩（图标/主标题/元信息）+ 未命中 pane 零侵扰 + 重复同步零点击 + rotating_blocked 放开（遮罩移除且悬浮牌照常）+ 乐观锁 0 秒上锁', () => {
  const fetchCalls = [];
  const h = makePortalHarness({ detectPane: 't1', fetchCalls });
  const ta1 = makeNode('textarea');
  ta1.className = 'composer-text';
  const pane1 = h.makePane('t1', { withTextarea: ta1 });
  const pane2 = h.makePane('t2');
  h.api.setRows([{ hcTerm: 't1', lifecycle: 'rotating', project: 'projR', role: 'leader', engine: 'claude', phase: 'awaiting_new' }], []);
  h.innerDoc.activeElement = ta1;
  h.stageEl.style.display = 'flex';
  h.api.syncOvisPaneLocks();
  assert.equal(pane1.attrs['data-ch-pty-locked'], '1', '命中 pane 应置锁定标记');
  const ov = pane1.querySelector('.ch-pty-lock-overlay');
  assert.ok(ov, '命中 pane 应挂全覆盖遮罩');
  const icon = ov.querySelector('.ch-pty-icon');
  const main = ov.querySelector('.ch-pty-main');
  const sub = ov.querySelector('.ch-pty-sub');
  const hint = ov.querySelector('.ch-pty-hint');
  const meta = ov.querySelector('.ch-pty-meta');
  assert.equal(icon.textContent, '🔄', 'rotating 遮罩图标应为 🔄');
  assert.equal(main.textContent, '当前会话正在重生中', 'rotating 主标题');
  assert.ok(!sub.textContent.includes('已将终端未发草稿暂存至聊天输入框'), '零草稿搬运时副标题不含追加句');
  assert.equal(hint.textContent, '可随时点击左侧栏切换到其他会话继续工作');
  assert.equal(meta.textContent, 'projR · leader · claude · awaiting_new', `元信息胶囊 project·role·engine·phase（实得 ${meta.textContent}）`);
  assert.equal(pane1.querySelector('button.lens-toggle[data-view="terminal"]').clicked, 0, '锁屏命中 pane 绝不自动点击 lens-toggle（059 去强制切页）');
  assert.equal(h.innerDoc.documentElement.attrs['data-ch-active-pane-locked'], undefined, '锁屏绝不写 data-ch-active-pane-locked');
  assert.equal(ta1.blurred, true, 'pane 内焦点元素应失焦');
  assert.equal(pane2.attrs['data-ch-pty-locked'], undefined, '未命中 pane 不得上锁');
  assert.equal(pane2.querySelector('.ch-pty-lock-overlay'), null, '未命中 pane 零遮罩');
  assert.equal(pane2.querySelector('button.lens-toggle[data-view="terminal"]').clicked, 0, '未命中 pane 不点击');
  assert.equal(h.stageEl.style.display, 'none', '活跃 pane 已挂全覆盖遮罩时应隐藏悬浮牌防重影');
  h.api.syncOvisPaneLocks();
  assert.equal(pane1.querySelector('button.lens-toggle[data-view="terminal"]').clicked, 0, '重复同步仍绝不自动点击（零自动切页）');
  assert.ok(pane1.children.filter((c) => String(c.className) === 'ch-pty-lock-overlay').length === 1, '幂等：不重复挂遮罩');
  // rotating_blocked：必须解锁放开切终端排障，遮罩移除，悬浮牌恢复显示
  h.api.setRows([{ hcTerm: 't1', lifecycle: 'rotating_blocked', project: 'projR', role: 'leader', engine: 'claude', phase: 'switching' }], []);
  h.stageEl.style.display = 'flex';
  h.api.syncOvisPaneLocks();
  assert.equal(pane1.attrs['data-ch-pty-locked'], undefined, 'rotating_blocked 应移除锁定标记');
  assert.equal(pane1.querySelector('.ch-pty-lock-overlay'), null, 'rotating_blocked 应移除全覆盖遮罩');
  assert.equal(h.stageEl.style.display, 'flex', 'rotating_blocked 时悬浮牌照常显示');
  // 乐观锁：message 未到的 0 秒空窗兜底
  h.api.optimisticLocks.set('t2', Date.now() + 15_000);
  h.api.syncOvisPaneLocks();
  assert.equal(pane2.attrs['data-ch-pty-locked'], '1', '未过期乐观锁应驱动上锁');
  const ov2 = pane2.querySelector('.ch-pty-lock-overlay');
  assert.equal(ov2.querySelector('.ch-pty-icon').textContent, '🔒', '通用锁屏图标 🔒');
  h.api.optimisticLocks.delete('t2');
  h.api.syncOvisPaneLocks();
  assert.equal(pane2.attrs['data-ch-pty-locked'], undefined, '乐观锁清除即解锁');
});

await check('G5e portal.html 行为（harness）：rescueTerminalDraftToComposer 将 ovis:terminal-line:*/terminal-draft:* 搬入 ovis:composer-draft:* 不覆写原草稿 + 同步填聊天 textarea + 移除原键 + 单次 ctrl+u 清 PTY + 二次轮询去重零重复', () => {
  const fetchCalls = [];
  const h = makePortalHarness({ detectPane: 't1', fetchCalls });
  const ta1 = makeNode('textarea');
  ta1.className = 'composer-text';
  ta1.value = '原有聊天草稿C';
  const pane1 = h.makePane('t1', { withTextarea: ta1 });
  h.win.localStorage.setItem('ovis:terminal-line:proj:t1', '终端行草稿A');
  h.win.localStorage.setItem('ovis:terminal-draft:proj:t1', JSON.stringify({ text: '终端框草稿B' }));
  h.win.localStorage.setItem('ovis:composer-draft:proj:t1', '原有聊天草稿C');
  h.api.setRows([{ hcTerm: 't1', lifecycle: 'rotating', project: 'projR', role: 'leader', engine: 'claude', phase: 'awaiting_new' }], []);
  h.api.syncOvisPaneLocks();
  const composer = h.win.localStorage.getItem('ovis:composer-draft:proj:t1');
  assert.equal(composer, '原有聊天草稿C\n\n终端行草稿A\n\n终端框草稿B', `应以 \\n\\n 追加合并且绝不覆盖原聊天草稿（实得 ${JSON.stringify(composer)}）`);
  assert.equal(h.win.localStorage.getItem('ovis:terminal-line:proj:t1'), null, '原 terminal-line 键应移除');
  assert.equal(h.win.localStorage.getItem('ovis:terminal-draft:proj:t1'), null, '原 terminal-draft 键应移除');
  assert.ok(ta1.value.includes('终端行草稿A') && ta1.value.includes('原有聊天草稿C'), `textarea 应填入合并文本（实得 ${JSON.stringify(ta1.value)}）`);
  assert.ok(ta1.events.some((e) => e.type === 'input'), '应派发 input 事件通知受控组件');
  assert.ok(h.win.dispatched.some((e) => e.type === 'storage' && String(e.key).startsWith('ovis:composer-draft:')), '应派发 storage 事件');
  assert.equal(fetchCalls.length, 1, `搬出非空草稿应恰一次清 PTY（实得 ${fetchCalls.length}）`);
  assert.equal(fetchCalls[0].url, '/_portal/api/pane/keys');
  assert.deepEqual(JSON.parse(fetchCalls[0].opts.body), { pane_id: 't1', action: 'key', key: 'ctrl+u' }, '清 PTY 应单次 ctrl+u');
  const sub = pane1.querySelector('.ch-pty-lock-overlay').querySelector('.ch-pty-sub');
  assert.ok(sub.textContent.includes('已将终端未发草稿暂存至聊天输入框'), '搬运后遮罩副标题应含追加句');
  // 二次轮询：同一套草稿（同签名）去重，零重复追加、零重复 ctrl+u、原键保留
  h.win.localStorage.setItem('ovis:terminal-line:proj:t1', '终端行草稿A');
  h.win.localStorage.setItem('ovis:terminal-draft:proj:t1', JSON.stringify({ text: '终端框草稿B' }));
  h.api.syncOvisPaneLocks();
  assert.equal(fetchCalls.length, 1, '去重后不得重复触发清 PTY');
  assert.equal(h.win.localStorage.getItem('ovis:composer-draft:proj:t1'), composer, '去重后不得重复追加');
  assert.equal(h.win.localStorage.getItem('ovis:terminal-line:proj:t1'), '终端行草稿A', '去重命中时原键保留');
  assert.equal(h.win.localStorage.getItem('ovis:terminal-draft:proj:t1'), JSON.stringify({ text: '终端框草稿B' }), '去重命中时 draft 原键保留');
  // 纯空白草稿不搬运
  const fetchCalls2 = [];
  const h2 = makePortalHarness({ detectPane: 't2', fetchCalls: fetchCalls2 });
  h2.makePane('t2'); // pane 注册进 harness（同步以 data-layout-pane=t2 命中）
  h2.win.localStorage.setItem('ovis:terminal-line:proj:t2', '   \n  ');
  h2.api.setRows([{ hcTerm: 't2', lifecycle: 'rotating', project: 'p', role: 'r', engine: 'e', phase: 'awaiting_new' }], []);
  h2.api.syncOvisPaneLocks();
  assert.equal(fetchCalls2.length, 0, '纯空白草稿不触发搬运与清 PTY');
  assert.ok(!h2.win.localStorage._m.has('ovis:composer-draft:proj:t2'), '零 composer 键写入');
});

await check('G5e2 portal.html 锁屏交互正向补证：锁屏绝不自动点击 lens-toggle/is-chat、不写 data-ch-active-pane-locked、不拦截顶栏切换与 Mod+Shift+J（pane 内拦截与未锁 pane 零侵扰保持）；草稿搬运 ≈80ms 复查把已搬运草稿补写进后挂载 textarea.composer-text 并派发 input（未含才写）；第 2 轮去重 rescued=false 副标题仍含暂存提示、解锁后清除', async () => {
  // ① 059 正向断言：锁屏绝不自动点击 lens-toggle/is-chat、不写 data-ch-active-pane-locked、
  //    不拦截顶栏切换与 Mod+Shift+J；pane 内拦截与未锁 pane 零侵扰保持
  {
    const h1 = makePortalHarness({ detectPane: 't1', fetchCalls: [] });
    const pane1 = h1.makePane('t1');
    h1.api.setRows([{ hcTerm: 't1', lifecycle: 'rotating', project: 'projR', role: 'leader', engine: 'claude', phase: 'awaiting_new' }], []);
    h1.api.syncOvisPaneLocks();
    const toggle1 = pane1.querySelector('button.lens-toggle[data-view="terminal"]');
    assert.equal(toggle1.clicked, 0, '锁屏同步绝不自动点击 lens-toggle（059 去强制切页）');
    assert.equal(pane1.__chAllowInternalClick, undefined, '__chAllowInternalClick 自动切页窗口期标记应随 058 一并移除');
    assert.equal(h1.innerDoc.documentElement.attrs['data-ch-active-pane-locked'], undefined, '锁屏绝不写 data-ch-active-pane-locked');
    h1.api.syncOvisPaneLocks();
    assert.equal(toggle1.clicked, 0, '重复同步仍绝不自动点击（零自动切页）');
    const clickGuard = h1.innerDoc.listeners.click[0];
    const keyGuard = h1.innerDoc.listeners.keydown[0];
    assert.equal(typeof clickGuard, 'function', '捕获拦截 click guard 应已注册');
    assert.equal(typeof keyGuard, 'function', '捕获拦截 keydown guard 应已注册');
    const mkEv = (type, closestHit) => {
      const ev = { type, target: { closest: () => (closestHit && closestHit.attrs['data-ch-pty-locked'] === '1' ? closestHit : null) }, stopped: 0, prevented: 0 }; // 仿 Element.closest('.pane-frame[data-ch-pty-locked="1"]')：仅锁定 pane 命中
      ev.stopPropagation = () => { ev.stopped += 1; };
      ev.preventDefault = () => { ev.prevented += 1; };
      return ev;
    };
    const headerClick = mkEv('click', null);
    clickGuard(headerClick);
    assert.equal(headerClick.stopped + headerClick.prevented, 0, '顶栏切换点击不拦截（pane 外零侵扰）');
    const modJ = mkEv('keydown', null);
    modJ.ctrlKey = true;
    modJ.shiftKey = true;
    modJ.key = 'J';
    keyGuard(modJ);
    assert.equal(modJ.stopped + modJ.prevented, 0, 'Mod+Shift+J 不拦截（顶栏快捷键放行）');
    const paneClick = mkEv('click', pane1);
    clickGuard(paneClick);
    assert.equal(paneClick.stopped + paneClick.prevented, 2, '锁定 pane 内普通 click 仍全拦（stopPropagation+preventDefault 保持）');
    const pane9 = h1.makePane('t9');
    const other = mkEv('click', pane9);
    clickGuard(other);
    assert.equal(other.stopped + other.prevented, 0, '未锁定 pane 零侵扰');
  }
  // ② toggle.click() 后 ≈80ms 复查：textarea 后挂载也补写 + 派发 input；已含草稿则零重写零 input
  {
    const fetchCalls3 = [];
    const h3 = makePortalHarness({ detectPane: 't3', fetchCalls: fetchCalls3 });
    const pane3 = h3.makePane('t3'); // 终端视图：聊天 <textarea> 尚未挂载
    h3.win.localStorage.setItem('ovis:terminal-line:proj:t3', '延迟补写草稿D');
    h3.api.setRows([{ hcTerm: 't3', lifecycle: 'rotating', project: 'proj', role: 'r', engine: 'e', phase: 'awaiting_new' }], []);
    h3.api.syncOvisPaneLocks();
    assert.equal(fetchCalls3.length, 1, '草稿已搬运（单次 ctrl+u 已发）');
    const ta3 = makeNode('textarea');
    ta3.className = 'composer-text';
    pane3.appendChild(ta3); // 模拟 toggle.click() 切回聊天页后聊天框才挂载
    await sleep(150); // > 80ms 延迟复查窗口
    assert.equal(ta3.value, '延迟补写草稿D', `≈80ms 复查应把已搬运草稿补写进已挂载 textarea（实得 ${JSON.stringify(ta3.value)}）`);
    assert.ok(ta3.events.some((e) => e.type === 'input'), '补写应派发 input 事件');
    const fetchCalls4 = [];
    const h4 = makePortalHarness({ detectPane: 't4', fetchCalls: fetchCalls4 });
    const pane4 = h4.makePane('t4');
    h4.win.localStorage.setItem('ovis:terminal-line:proj:t4', '已含草稿E');
    h4.api.setRows([{ hcTerm: 't4', lifecycle: 'rotating', project: 'proj', role: 'r', engine: 'e', phase: 'awaiting_new' }], []);
    h4.api.syncOvisPaneLocks();
    const ta4 = makeNode('textarea');
    ta4.className = 'composer-text';
    ta4.value = '前置内容\n\n已含草稿E';
    pane4.appendChild(ta4);
    await sleep(150);
    assert.equal(ta4.value, '前置内容\n\n已含草稿E', 'textarea 已含草稿时 ≈80ms 复查不得重写');
    assert.equal(ta4.events.length, 0, '未含才写：已含草稿复查零 input 事件');
    assert.equal(fetchCalls4.length, 1, '搬运恰一次 ctrl+u');
  }
  // ③ 第 2 轮去重 rescued=false → 副标题仍含暂存提示；解锁后遮罩与去重记录清理
  {
    const fetchCalls5 = [];
    const h5 = makePortalHarness({ detectPane: 't5', fetchCalls: fetchCalls5 });
    const pane5 = h5.makePane('t5');
    h5.win.localStorage.setItem('ovis:terminal-line:proj:t5', '副标题持续草稿F');
    h5.api.setRows([{ hcTerm: 't5', lifecycle: 'rotating', project: 'p5', role: 'r5', engine: 'e5', phase: 'awaiting_new' }], []);
    h5.api.syncOvisPaneLocks();
    const sub5 = pane5.querySelector('.ch-pty-lock-overlay').querySelector('.ch-pty-sub');
    assert.ok(sub5.textContent.includes('已将终端未发草稿暂存至聊天输入框'), '首轮 rescued=true 副标题含暂存提示');
    h5.win.localStorage.setItem('ovis:terminal-line:proj:t5', '副标题持续草稿F');
    h5.api.syncOvisPaneLocks(); // 同签名去重 → rescued=false
    assert.equal(fetchCalls5.length, 1, '去重零重复 ctrl+u');
    const sub5b = pane5.querySelector('.ch-pty-lock-overlay').querySelector('.ch-pty-sub');
    assert.ok(sub5b.textContent.includes('已将终端未发草稿暂存至聊天输入框'), '第 2 轮去重 rescued=false 时副标题仍含暂存提示');
    h5.api.setRows([], []);
    h5.api.syncOvisPaneLocks();
    assert.equal(pane5.querySelector('.ch-pty-lock-overlay'), null, '解锁后遮罩移除');
    assert.equal(h5.api.rescuedDraftSigByTerm.has('t5'), false, '解锁后清理去重记录（提示随之消失）');
  }
});

await check('G5f index.html：triggerRotate 的 postMessage 发送点——auto/force 发 rotate-started、cancel/失败/异常发 rotate-refresh、window.parent.postMessage 带 origin', () => {
  const src = readText(INDEX_HTML);
  const fnStart = src.indexOf('async function triggerRotate(');
  assert.ok(fnStart >= 0, 'triggerRotate 应在位');
  const fn = extractBalanced(src, 'async function triggerRotate(');
  assert.ok(fn.includes("postParentRotateMsg('codinghub:rotate-started')"), 'auto/force 请求前应通知顶层 0 秒上锁');
  assert.ok(/if \(mode === 'auto' \|\| mode === 'force'\) postParentRotateMsg\('codinghub:rotate-started'\);\n\s*else if \(mode === 'cancel'\) postParentRotateMsg\('codinghub:rotate-refresh'\);/.test(fn), 'auto/force → started；cancel → refresh');
  assert.ok((fn.match(/postParentRotateMsg\('codinghub:rotate-refresh'\)/g) || []).length >= 3, '失败与异常路径亦应发 rotate-refresh（共 ≥3 处）');
  assert.ok(fn.includes('window.parent?.postMessage({ type, hcTerm, role, dir, mode }, window.location.origin)'), 'postMessage 应带 window.location.origin');
  assert.ok(fn.includes("const hcTerm = m?.hcTerm && m.hcTerm !== '—' ? m.hcTerm : null;"), 'hcTerm 应从总台注册表快照查得');
});

// =====================================================================
console.log('==> [G6] I-091 对账提醒过滤：isReconcileAlertStillActive 矩阵 + collectWatchdogAlerts 集成（tempdir 自建同形夹具）');

/** mtime 夹具：utimesSync 数值参数为 POSIX 秒（非毫秒）；确定性回溯防同毫秒写入平局。 */
const backdate = (p, ms) => utimesSync(p, ms / 1000, ms / 1000);

await check('G6a isReconcileAlertStillActive 矩阵（driver）：已闭环提交（mtime/验收结论/目录消失/更大序号）→ false；未闭环提交 → true；已闭环契约（execution 存在）→ false；未闭环契约 → true；已闭环请示（reply 更新）→ false；未闭环请示/非对账行/未知结构 → true', () => {
  // 每个变体独立目录（更大序号阶段判定按同项目 work/stages 全目录，须互不污染）
  const mkStageRoot = (name) => {
    const dir = join(RUN, name);
    mkdirSync(join(dir, 'work', 'stages'), { recursive: true });
    mkdirSync(join(dir, 'work', 'coordination'), { recursive: true });
    return dir;
  };
  // dirA：提交类四个变体（049-alpha mtime 闭环 / 048-beta 验收结论闭环 / 099-gone 目录消失 / 050-stale 更大序号闭环）
  const dirA = mkStageRoot('g6a-a');
  {
    const s = join(dirA, 'work', 'stages', '049-alpha');
    mkdirSync(s, { recursive: true });
    writeFileSync(join(s, 'submission.md'), '提交正文');
    writeFileSync(join(s, 'contract.md'), '# 049 契约\n\n（无验收结论段）\n');
    backdate(join(s, 'submission.md'), Date.now() - 60_000); // submission 更旧 → contract mtime ≥ submission → mtime 闭环
    const s2 = join(dirA, 'work', 'stages', '048-beta');
    mkdirSync(s2, { recursive: true });
    writeFileSync(join(s2, 'contract.md'), '# 048 契约\n\n## 验收结论\n\n（待阶段 048 交付后由 leader 填写）\n通过：全部验收标准达标，见 work/verification/R1.md。\n');
    const s3 = join(dirA, 'work', 'stages', '050-stale');
    mkdirSync(s3, { recursive: true });
    writeFileSync(join(s3, 'submission.md'), '更旧提交');
    writeFileSync(join(s3, 'contract.md'), '# 050 契约\n');
    backdate(join(s3, 'submission.md'), Date.now() - 60_000); // 无验收结论 + submission 更旧；仍因更大序号不存在…（050 为最大序号）
  }
  // dirB：未闭环提交（020-open 为唯一/最大序号阶段，submission 新于 contract，无验收结论）
  const dirB = mkStageRoot('g6a-b');
  {
    const s = join(dirB, 'work', 'stages', '020-open');
    mkdirSync(s, { recursive: true });
    writeFileSync(join(s, 'contract.md'), '# 020 契约\n');
    writeFileSync(join(s, 'submission.md'), '新于 contract 的提交正文（尚待验收）');
    backdate(join(s, 'contract.md'), Date.now() - 60_000); // contract 确定性更旧（防同毫秒平局误判闭环）
  }
  // dirC：已闭环契约（034-gamma execution.md 存在）
  const dirC = mkStageRoot('g6a-c');
  {
    const s = join(dirC, 'work', 'stages', '034-gamma');
    mkdirSync(s, { recursive: true });
    writeFileSync(join(s, 'contract.md'), '# 034 契约\n');
    writeFileSync(join(s, 'execution.md'), '# 034 执行（内容超过模板大小）\n');
  }
  // dirD：未闭环契约（018-delta 唯一/最大序号阶段，无 execution.md）
  const dirD = mkStageRoot('g6a-d');
  mkdirSync(join(dirD, 'work', 'stages', '018-delta'), { recursive: true });
  writeFileSync(join(dirD, 'work', 'stages', '018-delta', 'contract.md'), '# 018 契约\n');
  // dirE：请示两变体
  const dirE = mkStageRoot('g6a-e');
  writeFileSync(join(dirE, 'work', 'coordination', 'C015-request.md'), '问询');
  writeFileSync(join(dirE, 'work', 'coordination', 'C015-reply.md'), '答复');
  writeFileSync(join(dirE, 'work', 'coordination', 'C016-request.md'), '问询（未答复）');
  // dirF…dirK（I-095 反例）：唯一且最大序号阶段 + submission 更新 + contract 验收结论仅纯待填占位 →
  // isReconcileAlertStillActive 必须仍 true（不误消警）；真实定稿（✅ 通过 / 已通过，待部署）→ 已闭环 false。
  // 每变体独立目录（更大序号判定按同项目 work/stages 全目录，须互不污染）；contract 确定性更旧 → 走验收结论定稿判定分支。
  const mkPendingOrDone = (dirName, slug, conclusionBody) => {
    const dir = mkStageRoot(dirName);
    const s = join(dir, 'work', 'stages', slug);
    mkdirSync(s, { recursive: true });
    writeFileSync(join(s, 'contract.md'), `# ${slug} 契约\n\n## 验收结论\n\n${conclusionBody}\n`);
    writeFileSync(join(s, 'submission.md'), '新于 contract 的提交正文（尚待验收）');
    backdate(join(s, 'contract.md'), Date.now() - 60_000);
    return dir;
  };
  const dirF = mkPendingOrDone('g6a-f', '071-open', '（待）');
  const dirG = mkPendingOrDone('g6a-g', '072-open', '（待填）');
  const dirH = mkPendingOrDone('g6a-h', '073-open', '(待)');
  const dirI = mkPendingOrDone('g6a-i', '074-open', '<!-- comment -->\nTBD');
  const dirJ = mkPendingOrDone('g6a-j', '075-done', '- **终验结果**：✅ 通过');
  const dirK = mkPendingOrDone('g6a-k', '076-done', '已通过，待部署');
  const row = (detail) => `| 2026-11-28 05:32 | leader 待办对账提醒 | ${detail} |`;
  const task = {
    op: 'reconcile',
    rows: [
      { dir: dirA, row: row('049-alpha/submission.md 新于 contract.md——自动补发提醒'), expect: false }, // mtime 闭环
      { dir: dirA, row: row('048-beta/submission.md 新于 contract.md——自动补发提醒'), expect: false }, // 验收结论闭环（submission 实际更新）
      { dir: dirA, row: row('099-gone/submission.md 新于 contract.md——自动补发提醒'), expect: false }, // 目录消失闭环
      { dir: dirA, row: row('019-nosuch/submission.md 新于 contract.md——自动补发提醒'), expect: false }, // 更大序号 049/048/050 → 闭环
      { dir: dirB, row: row('020-open/submission.md 新于 contract.md——自动补发提醒'), expect: true }, // 未闭环
      { dir: dirC, row: row('034-gamma/contract.md 已立项但 execution.md 仍未初始化'), expect: false }, // execution 存在 → 闭环
      { dir: dirD, row: row('018-delta/contract.md 已立项但 execution.md 仍未初始化'), expect: true }, // 未闭环
      { dir: dirE, row: row('C015-request.md 已落盘超过 7min 但未见 C015-reply.md'), expect: false }, // reply 已存在 → 闭环
      { dir: dirE, row: row('C016-request.md 已落盘超过 7min 但未见 C016-reply.md'), expect: true }, // 未闭环
      { dir: dirE, row: '| 2026-11-28 05:40 | agent 内存占用偏高 | RSS 4.2GB 超阈值 |', expect: true }, // 非对账行 → 恒 true
      { dir: dirE, row: '| 2026-11-28 05:41 | supervisor 待办对账提醒 | 自由文本无已知结构引用 |', expect: true }, // 对账但未知结构 → 保守 true
      { dir: dirF, row: row('071-open/submission.md 新于 contract.md——自动补发提醒'), expect: true }, // I-095：验收结论仅（待）纯占位 → 非定稿，仍活跃
      { dir: dirG, row: row('072-open/submission.md 新于 contract.md——自动补发提醒'), expect: true }, // I-095：仅（待填）纯占位 → 仍活跃
      { dir: dirH, row: row('073-open/submission.md 新于 contract.md——自动补发提醒'), expect: true }, // I-095：仅(待)半角括号纯占位 → 仍活跃
      { dir: dirI, row: row('074-open/submission.md 新于 contract.md——自动补发提醒'), expect: true }, // I-095：仅 HTML 注释 + TBD 纯占位 → 仍活跃
      { dir: dirJ, row: row('075-done/submission.md 新于 contract.md——自动补发提醒'), expect: false }, // 真实定稿「- **终验结果**：✅ 通过」→ 已闭环
      { dir: dirK, row: row('076-done/submission.md 新于 contract.md——自动补发提醒'), expect: false }, // 真实定稿「已通过，待部署」→ 已闭环
    ],
  };
  const r = runDriver(task);
  const out = driverJson(r, 'RECONCILE_JSON:');
  assert.deepEqual(out, task.rows.map((x) => x.expect), `矩阵应逐项吻合（实得 ${JSON.stringify(out)}）`);
});

await check('G6b collectWatchdogAlerts 集成（driver）：已闭环提交对账提醒消警（零告警）；未闭环保留告警（event 含对账提醒 + 明细透传）', () => {
  const mkProj = (name, closed) => {
    const dir = join(RUN, name);
    const stages = join(dir, 'work', 'stages');
    mkdirSync(join(dir, 'ledger'), { recursive: true });
    mkdirSync(join(dir, 'work', 'runtime'), { recursive: true });
    mkdirSync(join(stages, '049-alpha'), { recursive: true });
    writeFileSync(join(dir, 'ledger', 'roster.md'), [
      '# roster', '', 'mode: S', 'full_access: true', '',
      '| 职位 | 引擎 | hc终端 | 原生会话id | 主目录 | space | 状态 | 备注 |',
      '|---|---|---|---|---|---|---|---|',
      '| human | — | — | — | — | — | — | 决策者 |',
      `| leader | claude | t-${name} | id-${name} | ${dir} | sp | 🟢 |  |`,
      '',
    ].join('\n'));
    if (closed) {
      writeFileSync(join(stages, '049-alpha', 'submission.md'), '提交正文');
      writeFileSync(join(stages, '049-alpha', 'contract.md'), '# 049 契约\n\n## 验收结论\n\n通过：已闭环。\n');
    } else {
      writeFileSync(join(stages, '049-alpha', 'contract.md'), '# 049 契约\n');
      writeFileSync(join(stages, '049-alpha', 'submission.md'), '提交正文（contract 更旧，未验收）');
      // 确定性 mtime：contract 更旧、submission 更新（防同毫秒写入平局误判闭环）
      backdate(join(stages, '049-alpha', 'contract.md'), Date.now() - 60_000);
      backdate(join(stages, '049-alpha', 'submission.md'), Date.now() - 30_000);
    }
    writeFileSync(join(dir, 'work', 'runtime', 'watchdog.md'), [
      'state: normal',
      '<!-- machine {"hcCoreDown": false} -->',
      `| 2026-11-28 05:32 | leader 待验收提交对账提醒 | 049-alpha/submission.md 新于 contract.md 且 leader 空闲——自动补发提醒 |`,
      '',
    ].join('\n'));
    return dir;
  };
  const closedDir = mkProj('g6b-closed', true);
  const openDir = mkProj('g6b-open', false);
  writeFileSync(process.env.CODINGHUB_PROJECTS_FILE, JSON.stringify({
    version: 3,
    projects: [
      { dir: closedDir, mode: 'S', time: '2026-11-28T00:00:00Z' },
      { dir: openDir, mode: 'S', time: '2026-11-28T00:00:00Z' },
    ],
  }));
  const r = runDriver({ op: 'alerts' });
  const alerts = driverJson(r, 'ALERTS_JSON:');
  assert.equal(alerts.length, 1, `已闭环项目应消警，仅未闭环项目保留 1 条（实得 ${JSON.stringify(alerts)}）`);
  assert.equal(alerts[0].dir, openDir);
  assert.ok(alerts[0].event.includes('对账提醒'), `event 应含对账提醒（实得 ${alerts[0].event}）`);
  assert.ok(alerts[0].detail.includes('049-alpha/submission.md'), '明细应透传');
});

await check('G6b-2 I-095 collectWatchdogAlerts 集成（driver）：contract 验收结论仅 （待） 纯占位 + submission 更新 → 待验收提交对账提醒保留在告警结果中（不被误消警）', () => {
  // 夹具同形复刻既有 G6b（roster + S 模式 work/runtime/watchdog.md + 在册表独立 tempdir），零改动既有 G6b 断言
  const dir = join(RUN, 'g6b-pending');
  const stages = join(dir, 'work', 'stages', '049-alpha');
  mkdirSync(join(dir, 'ledger'), { recursive: true });
  mkdirSync(join(dir, 'work', 'runtime'), { recursive: true });
  mkdirSync(stages, { recursive: true });
  writeFileSync(join(dir, 'ledger', 'roster.md'), [
    '# roster', '', 'mode: S', 'full_access: true', '',
    '| 职位 | 引擎 | hc终端 | 原生会话id | 主目录 | space | 状态 | 备注 |',
    '|---|---|---|---|---|---|---|---|',
    '| human | — | — | — | — | — | — | 决策者 |',
    `| leader | claude | t-g6b-pending | id-g6b-pending | ${dir} | sp | 🟢 |  |`,
    '',
  ].join('\n'));
  writeFileSync(join(stages, 'contract.md'), '# 049 契约\n\n## 验收结论\n\n（待）\n');
  writeFileSync(join(stages, 'submission.md'), '新于 contract 的提交正文（尚待验收）');
  // 确定性 mtime：contract 更旧、submission 更新（防同毫秒写入平局误判闭环）
  backdate(join(stages, 'contract.md'), Date.now() - 60_000);
  backdate(join(stages, 'submission.md'), Date.now() - 30_000);
  writeFileSync(join(dir, 'work', 'runtime', 'watchdog.md'), [
    'state: normal',
    '<!-- machine {"hcCoreDown": false} -->',
    `| 2026-11-28 05:32 | leader 待验收提交对账提醒 | 049-alpha/submission.md 新于 contract.md 且 leader 空闲——自动补发提醒 |`,
    '',
  ].join('\n'));
  const pendingProjectsFile = join(RUN, 'g6b-pending-projects.json');
  writeFileSync(pendingProjectsFile, JSON.stringify({
    version: 3,
    projects: [{ dir, mode: 'S', time: '2026-11-28T00:00:00Z' }],
  }));
  const r = runDriver({ op: 'alerts' }, { CODINGHUB_PROJECTS_FILE: pendingProjectsFile });
  const alerts = driverJson(r, 'ALERTS_JSON:');
  assert.equal(alerts.length, 1, `（待） 纯占位未闭环：对账提醒应保留 1 条告警不被误消警（实得 ${JSON.stringify(alerts)}）`);
  assert.equal(alerts[0].dir, dir, '告警应属该 pending 项目');
  assert.ok(alerts[0].event.includes('对账提醒'), `event 应含对账提醒（实得 ${alerts[0].event}）`);
  assert.ok(alerts[0].detail.includes('049-alpha/submission.md'), '明细应透传');
});

// =====================================================================
console.log('==> [G7] 安全与隐私扫描');

await check('G7a 隐私扫描（C046 方案 B）：历史区间 912aca0..4ef3669 新增行 + 白名单 12 文件当前本体 + 本测试源码，脏树加扫 git diff -- 12 白名单文件新增行——零绝对家目录/零邮箱/零明文密钥（不再全文本体误扫非 056 后续阶段改动文件）', () => {
  const histRange = `${STAGE_056_BASE_COMMIT}..${STAGE_056_END_COMMIT}`;
  const pools = [];
  const hist = gitRepo(['diff', histRange]);
  assert.equal(hist.status, 0, `git diff ${histRange} 应成功（${hist.stderr.slice(0, 120)}）`);
  pools.push([`git diff ${histRange} 新增行`, addedLinesFromDiff(hist.stdout)]);
  for (const f of STAGE_056_WHITELIST_12) pools.push([`白名单文件 ${f}`, readText(join(REPO_ROOT, f)).split('\n')]);
  if (collectWorktreeChanges().length > 0) {
    const dirtyDiff = gitRepo(['diff', '--', ...STAGE_056_WHITELIST_12]);
    assert.equal(dirtyDiff.status, 0, `git diff -- 白名单 12 文件应成功（${dirtyDiff.stderr.slice(0, 120)}）`);
    pools.push(['脏树 git diff -- 白名单 12 文件新增行', addedLinesFromDiff(dirtyDiff.stdout)]);
  }
  pools.push(['本测试源码', readText(fileURLToPath(import.meta.url)).split('\n')]);
  const bad = privacyFindings(pools);
  assert.equal(bad.length, 0, `隐私扫描应零违规（实得 ${bad.length} 项：${bad.slice(0, 3).join(' ／ ')}）`);
});

await check('G7b 两态校验（C046 方案 B）：脏树全局 git diff --check 0 且历史区间 912aca0..4ef3669 完整性通过；干净树历史区间完整性通过且最新提交 HEAD~1..HEAD git diff --check 0（不再要求后续阶段工作树 ⊆ 056 12 文件）', () => {
  const histRange = `${STAGE_056_BASE_COMMIT}..${STAGE_056_END_COMMIT}`;
  if (collectWorktreeChanges().length > 0) {
    const chk = gitRepo(['diff', '--check']);
    assert.equal(chk.status, 0, `git diff --check 应为 0（实得 ${chk.status}：${chk.stdout.slice(0, 200)}）`);
    const bad = verifyCommittedRangeIntegrity();
    assert.deepEqual(bad, [], `脏树态历史区间 ${histRange} 校验应全过（实得 ${bad.length} 项：${bad.slice(0, 3).join(' ／ ')}）`);
  } else {
    const bad = verifyCommittedRangeIntegrity();
    assert.deepEqual(bad, [], `干净树态历史区间 ${histRange} 校验应全过（实得 ${bad.length} 项：${bad.slice(0, 3).join(' ／ ')}）`);
    const last = gitRepo(['diff', '--check', 'HEAD~1..HEAD']);
    assert.equal(last.status, 0, `最新提交 HEAD~1..HEAD git diff --check 应为 0（实得 ${last.status}：${last.stdout.slice(0, 200)}）`);
  }
});

// =====================================================================
console.log('==> [G8] I-097 锁屏连招实机补丁（S2 回归 + 059 草稿抓存接线）：sendAutoRotateShout read 抓存 .stashed-draft.txt → keys ctrl+u → 75s 喊话严格顺序（G8a 单测 / G8b 真 HTTP 集成）+ portal 锁屏绝不自动切页、绝不写 data-ch-active-pane-locked、不拦顶栏与 Mod+Shift+J（G8c 行为 / G8d 语法）');

// G8a driver：sendAutoRotateShout 注入 mock runHc（运行时生成于 mkdtemp 内；spawn env 钉死全套隔离 env 后才 import server.mjs；mock 注入后零真实 hc 调用）
const G8_DRIVER_MJS = join(RUN, 's058-g8-driver.mjs');
writeFileSync(G8_DRIVER_MJS, [
  '// 阶段 058 S2 G8a driver：sendAutoRotateShout mock runHc 注入（spawn env 已钉死全套隔离 env）',
  `'use strict';`,
  `import fs from 'node:fs';`,
  `const task = JSON.parse(fs.readFileSync(process.argv[3], 'utf8'));`,
  `const mod = await import(process.argv[2]);`,
  `if (task.op === 'sendAutoRotateShout') {`,
  `  const calls = [];`,
  `  const runHc = async (args, timeoutMs) => {`,
  `    calls.push({ args: [...args], timeoutMs });`,
  `    const step = task.steps[calls.length - 1] || {};`,
  `    if (step.throw) throw new Error(step.throw);`,
  `    return step.ret !== undefined ? step.ret : { out: '', status: 0 };`,
  `  };`,
  `  const result = await mod.sendAutoRotateShout(task.term, task.role, { runHc, projectRoot: task.projectRoot ?? null, engine: task.engine ?? '' });`,
  `  process.stdout.write('G8A_JSON:' + JSON.stringify({ calls, result }));`,
  `} else { process.stdout.write('BAD_OP'); }`,
  '',
].join('\n'));

const runG8Driver = (task) => {
  const taskPath = join(RUN, `g8-driver-task-${Math.random().toString(16).slice(2)}.json`);
  writeFileSync(taskPath, JSON.stringify(task));
  try {
    return spawnSync(process.execPath, [G8_DRIVER_MJS, SERVER_MJS, taskPath], {
      env: { ...isolationEnv() }, // 钉死隔离 env（HC_BIN 缺省为不存在路径；mock runHc 注入后零真实 hc 调用）
      encoding: 'utf8',
      timeout: 60_000,
    });
  } finally {
    try { unlinkSync(taskPath); } catch { /* 已删 */ }
  }
};
const g8DriverJson = (r, marker) => {
  const i = r.stdout.indexOf(marker);
  assert.ok(i >= 0, `driver 应输出 ${marker}（stderr: ${(r.stderr || '').slice(0, 240)}）`);
  return JSON.parse(r.stdout.slice(i + marker.length));
};

/** 从 server.mjs 源码原样提取 buildRotateShout（喊话文案权威生成器，未导出；测试进程内仅作期望值对照）。 */
const buildRotateShoutRef = new Function(`'use strict';return ${extractBalanced(readText(SERVER_MJS), 'function buildRotateShout(')}`)();

await check('G8a sendAutoRotateShout（driver 注入 mock runHc）：严格顺序 read(8s) → 落盘 .stashed-draft.txt(0o600，内容=抽取草稿) → keys ctrl+u(10s) → send 喊话(75s) 且零 ctrl+c；空屏零暂存仍清行+发送；keys 失败/读屏异常静默容错不阻断 send 仍 ok:true', () => {
  assert.equal(ptyLock.PTY_SEND_TIMEOUT_MS, 75_000, 'PTY_SEND_TIMEOUT_MS 应为 75000（75s > herdr-core draft_wait 60s）');
  const expectShout = buildRotateShoutRef('leader');
  assert.ok(expectShout.startsWith('# 🔄 正在进行会话新生'), '提取器 sanity：喊话首行大字');
  const stashRoot = join(RUN, 'g8a-stash-proj');
  const stashPath = join(stashRoot, 'work', 'handoffs', 'leader', ptyLock.STASHED_DRAFT_FILENAME);
  assert.equal(basename(stashPath), '.stashed-draft.txt', '暂存文件名应逐字 = STASHED_DRAFT_FILENAME');
  const DRAFT_SCREEN = '▸ 上一轮输出\n> 部署演练草稿G\n? for shortcuts';
  const assertCallShape = (calls, result, { draft = '', stashed = false, cleared = true } = {}) => {
    assert.equal(calls.length, 3, `应恰三次 hc 调用（read→keys→send；实得 ${calls.length}：${JSON.stringify(calls.map((c) => c.args[0]))}）`);
    assert.deepEqual(calls[0].args, ['read', 't59'], '第一步应 read 抓屏（059 草稿抓存）');
    assert.equal(calls[0].timeoutMs, 8_000, 'read 步超时应为 8s');
    assert.deepEqual(calls[1].args, ['keys', 't59', 'ctrl+u'], '第二步应 keys ctrl+u 清活 TUI 当前行（严禁 ctrl+c）');
    assert.equal(calls[1].timeoutMs, 10_000, 'keys 步超时应为 10s');
    assert.deepEqual(calls[2].args, ['send', 't59', buildRotateShoutRef('leader')], '第三步 send 文本应逐字等于 buildRotateShout(role)');
    assert.equal(calls[2].timeoutMs, ptyLock.PTY_SEND_TIMEOUT_MS, 'send 超时应等于 PTY_SEND_TIMEOUT_MS（默认注入 75_000）');
    for (const c of calls) assert.ok(c.args.every((a) => !String(a).includes('ctrl+c')), '零 ctrl+c（活 TUI 只清行不中断）');
    assert.equal(result.ok, true, 'send 成功时应返回 ok:true');
    assert.equal(result.cleared, cleared, `cleared 应为 ${cleared}（keys status 0 口径）`);
    assert.equal(result.draftStashed, stashed, `draftStashed 应为 ${stashed}`);
    if (stashed) {
      assert.ok(existsSync(stashPath), '草稿应落盘 .stashed-draft.txt');
      assert.equal(readText(stashPath), draft, '暂存内容应等于抽取的草稿');
      assert.equal(statSync(stashPath).mode & 0o777, 0o600, '暂存权限应恰 0o600');
    } else {
      assert.ok(!existsSync(stashPath), '无草稿不得落暂存');
    }
  };
  // ① 全成功：read 抓到草稿 → 原子暂存 0o600 → keys ctrl+u → send 75s
  const j1 = g8DriverJson(runG8Driver({ op: 'sendAutoRotateShout', term: 't59', role: 'leader', projectRoot: stashRoot, engine: 'pi', steps: [{ ret: { out: DRAFT_SCREEN, status: 0 } }, { ret: { status: 0 } }, { ret: { status: 0 } }] }), 'G8A_JSON:');
  assertCallShape(j1.calls, j1.result, { draft: '部署演练草稿G', stashed: true });
  // ② 空屏：零暂存，仍 keys ctrl+u + send（先删 ① 暂存验证「零暂存」口径）
  try { rmSync(stashPath, { force: true }); } catch { /* 已无 */ }
  const j2 = g8DriverJson(runG8Driver({ op: 'sendAutoRotateShout', term: 't59', role: 'leader', projectRoot: stashRoot, engine: 'pi', steps: [{ ret: { out: '普通输出行甲\n普通输出行乙', status: 0 } }, { ret: { status: 0 } }, { ret: { status: 0 } }] }), 'G8A_JSON:');
  assertCallShape(j2.calls, j2.result);
  // ③ keys 返回错误形状（{ error }）→ 暂存照写，不阻断 send，仍 ok:true（cleared=false）
  const j3 = g8DriverJson(runG8Driver({ op: 'sendAutoRotateShout', term: 't59', role: 'leader', projectRoot: stashRoot, engine: 'pi', steps: [{ ret: { out: DRAFT_SCREEN, status: 0 } }, { ret: { error: '模拟 keys 失败' } }, { ret: { status: 0 } }] }), 'G8A_JSON:');
  assertCallShape(j3.calls, j3.result, { draft: '部署演练草稿G', stashed: true, cleared: false });
  // ④ read 抛异常 → 静默容错按无草稿处理（零暂存），仍 keys + send
  try { rmSync(stashPath, { force: true }); } catch { /* 已无 */ }
  const j4 = g8DriverJson(runG8Driver({ op: 'sendAutoRotateShout', term: 't59', role: 'leader', projectRoot: stashRoot, engine: 'pi', steps: [{ throw: '模拟读屏异常' }, { ret: { status: 0 } }, { ret: { status: 0 } }] }), 'G8A_JSON:');
  assertCallShape(j4.calls, j4.result);
});

await check('G8b POST /api/rotate/trigger mode:auto（活体 server 真 HTTP + 假 HC_BIN 顺序日志；全套隔离 env，活体监听唯一例外沿 053 D3 先例）：严格顺序 read t59 抓屏 → 落盘 .stashed-draft.txt(0o600) → keys t59 ctrl+u → send t59 # 🔄 正在进行会话新生，响应 ok:true 且 shoutSent:true 且 draftStashed:true', async () => {
  const projG = join(RUN, 'g8b-proj');
  mkdirSync(join(projG, 'ledger'), { recursive: true });
  mkdirSync(join(projG, 'work', 'status'), { recursive: true });
  mkdirSync(join(projG, 'work', 'runtime'), { recursive: true });
  mkdirSync(join(projG, 'work', 'handoffs', 'leader'), { recursive: true });
  writeFileSync(join(projG, 'ledger', 'roster.md'), [
    '# roster', '', 'mode: S', 'full_access: true', '',
    '| 职位 | 引擎 | hc终端 | 原生会话id | 主目录 | space | 状态 | 备注 |',
    '|---|---|---|---|---|---|---|---|',
    '| human | — | — | — | — | — | — | 决策者 |',
    `| leader | claude | t59 | leader-old-9 | ${projG} | sp | 🟢 |  |`,
    '',
  ].join('\n'));
  const g8bStatePath = join(RUN, 'g8b-hcstate.json');
  const g8bLogPath = join(RUN, 'g8b-hclog.txt');
  const g8bHc = writeFakeHc(RUN, 'g8b', {
    statePath: g8bStatePath,
    logPath: g8bLogPath,
    embed: { cwd: projG, readScreen: '❯ 部署喊话草稿H\n? for shortcuts', terminals: { t59: { pid: 2147483020, fgPid: 2147483021, fgArgv: ['pi', '--session', 'leader-old-9'] } } }, // 屏幕提示符与 roster 引擎 claude（❯）同型：已知引擎仅用其正则（C043）
  });
  const authFile = join(RUN, 'g8b-auth.json');
  const devicesFile = join(RUN, 'g8b-devices.json');
  const driveToken = 's058-g8b-drive-token-abcdef123456';
  const { createHash } = await import('node:crypto');
  writeFileSync(devicesFile, JSON.stringify({ version: 1, devices: [
    { id: 'dev-g8b-1', label: 'G8 Drive', role: 'drive', source: 'codinghub', token_hash: createHash('sha256').update(driveToken).digest('hex'), created_at: '2026-11-28T00:00:00Z' },
  ], revoked: {} }));
  writeFileSync(authFile, '{}');
  writeFileSync(process.env.CODINGHUB_PROJECTS_FILE, JSON.stringify({ version: 3, projects: [{ dir: projG, mode: 'S', time: '2026-11-28T00:00:00Z' }] }));
  const port = await freePort();
  assert.notEqual(port, 7320, '临时服务端口绝不能是现网 7320');
  const serverEnv = {
    ...isolationEnv(),
    CODINGHUB_NO_LISTEN: undefined, // 活体 server 唯一监听例外（沿 test-stage053 D3 先例）；其余隔离 env 全数保留
    CODINGHUB_AUTH_FILE: authFile,
    CODINGHUB_DEVICES_FILE: devicesFile,
    CODINGHUB_WATCHDOG_INTERVAL_MS: '3600000', // 调度间隔拉长，杜绝测试期间后台 tick 干扰（沿 021 先例）
    INITIALIZER_PORT: String(port),
    INITIALIZER_ALLOWED_ROOTS: RUN,
    HC_BIN: g8bHc,
  };
  delete serverEnv.CODINGHUB_NO_LISTEN;
  const proc = spawn(process.execPath, [SERVER_MJS], { cwd: RUN, env: serverEnv, stdio: ['ignore', 'pipe', 'pipe'] });
  CHILD_PROCS.add(proc);
  let serverErr = '';
  proc.stderr.on('data', (c) => { serverErr += c.toString(); });
  try {
    const deadline = Date.now() + 15_000;
    let healthy = false;
    while (Date.now() < deadline && !healthy) {
      try { const h = await httpReq(port, { path: '/_portal/health' }); healthy = h.status === 200; } catch { /* retry */ }
      if (!healthy) await sleep(150);
    }
    assert.ok(healthy, `server 应在 15s 内健康（stderr: ${serverErr.slice(0, 240)}）`);
    await sleep(2500); // 等启动期在册项目 watchdog --tick 收尾（假 hc + WATCHDOG_NO_SEND，零外部副作用）
    const r = await httpReq(port, {
      method: 'POST',
      path: '/_init/api/rotate/trigger',
      headers: {
        Cookie: `ch_device=${driveToken}`,
        Host: `127.0.0.1:${port}`,
        Origin: `http://127.0.0.1:${port}`,
        'Sec-Fetch-Site': 'same-origin',
        'Content-Type': 'application/json',
      },
      body: JSON.stringify({ dir: projG, role: 'leader', mode: 'auto' }),
    });
    assert.equal(r.status, 200, `trigger 应 200（实得 ${r.status}：${r.body.slice(0, 240)}）`);
    const j = JSON.parse(r.body);
    assert.equal(j.ok, true, `响应应 ok:true（实得 ${JSON.stringify(j).slice(0, 240)}）`);
    assert.equal(j.exitCode, 0, `真 rotate.mjs --prepare 应退出 0（实得 ${JSON.stringify(j).slice(0, 240)}）`);
    assert.equal(j.hcTerm, 't59', '响应应回显 hcTerm=t59');
    assert.equal(j.shoutSent, true, `响应应 shoutSent:true（实得 ${JSON.stringify(j).slice(0, 240)}）`);
    assert.equal(j.draftStashed, true, `响应应 draftStashed:true（059：read 抓到草稿并落盘暂存；实得 ${JSON.stringify(j).slice(0, 240)}）`);
    const stashPath = join(projG, 'work', 'handoffs', 'leader', ptyLock.STASHED_DRAFT_FILENAME);
    assert.ok(existsSync(stashPath), 'auto 喊话应先落盘 work/handoffs/leader/.stashed-draft.txt');
    assert.equal(readText(stashPath), '部署喊话草稿H', '暂存内容应等于 read 抓屏抽取的草稿');
    assert.equal(statSync(stashPath).mode & 0o777, 0o600, '暂存权限应恰 0o600');
    assert.ok(!r.body.includes('部署喊话草稿H'), 'HTTP 响应零草稿原文（仅 draftStashed 布尔）');
    const lines = readText(g8bLogPath).split('\n');
    const iRead = lines.findIndex((l) => l.startsWith('read t59 '));
    const iKeys = lines.findIndex((l) => l.startsWith('keys t59 ctrl+u '));
    const iSend = lines.findIndex((l) => l.startsWith('send t59 ts=') && l.includes(':: # 🔄 正在进行会话新生'));
    assert.ok(iRead >= 0, `假 HC_BIN 应记录 read t59 抓屏（日志前 40 行：${lines.slice(0, 40).join(' ⏎ ').slice(0, 400)}）`);
    assert.ok(iKeys >= 0, `假 HC_BIN 应记录 keys t59 ctrl+u（日志前 40 行：${lines.slice(0, 40).join(' ⏎ ').slice(0, 400)}）`);
    assert.ok(iSend >= 0, '假 HC_BIN 应记录 send t59 # 🔄 正在进行会话新生 喊话');
    assert.ok(iRead < iKeys && iKeys < iSend, `严格顺序 read → keys ctrl+u → send（read@行${iRead} keys@行${iKeys} send@行${iSend}）`);
    assert.ok(lines.every((l) => !l.includes('ctrl+c')), '全程零 ctrl+c（活 TUI 只清行不中断）');
  } finally {
    try { proc.kill('SIGTERM'); } catch { /* 已退 */ }
    await sleep(300);
    try { proc.kill('SIGKILL'); } catch { /* 已退 */ }
    CHILD_PROCS.delete(proc);
  }
});

await check('G8c portal.html 顶栏与快捷键正向断言（harness，.pane-frame 外部 <header>）：① 锁定活跃 t59 绝不自动点击 .lens-option.is-chat / lens-toggle、绝不写 data-ch-active-pane-locked、pane 内拦截保持；② 人工 is-terminal 不拦截；③ Ctrl/Meta+Shift+J 不拦截（defaultPrevented === false）；④ 移动端 lens-toggle 不拦截且无窗口期语义；⑤ 侧栏与 is-chat 不拦；⑥ 切未锁/解锁后标记不存在、遮罩移除、放行恢复', () => {
  // —— 迷你选择器引擎（makeNode 仅支持单段简单选择器；G8c 顶栏查询需要后代链 + 逗号组，仅挂在本用例 harness 实例上） ——
  const g8Part = (n, part) => {
    const m = /^([a-z-]*)((?:\.[\w-]+)*)((?:\[[a-zA-Z-]+="[^"]*"\])*)$/.exec(part);
    if (!m) throw new Error(`G8c 选择器段不支持：${part}`);
    const [, tag, classes, attrs] = m;
    if (tag && n.tagName !== tag) return false;
    if (classes && classes.slice(1).split('.').some((c) => !String(n.className || '').split(/\s+/).includes(c))) return false;
    const re = /\[([a-zA-Z-]+)="([^"]*)"\]/g;
    let am;
    while ((am = re.exec(attrs)) !== null) if ((n.attrs || {})[am[1]] !== am[2]) return false;
    return true;
  };
  const g8Matches = (n, sel) => String(sel).split(',').map((s) => s.trim()).filter(Boolean).some((alt) => {
    const parts = alt.split(/\s+/);
    const from = (node, i) => {
      if (!node || !g8Part(node, parts[i])) return false;
      if (i === 0) return true;
      for (let p = node.parent; p; p = p.parent) if (from(p, i - 1)) return true;
      return false;
    };
    return from(n, parts.length - 1);
  });
  const g8Closest = (n, sel) => { for (let c = n; c; c = c.parent) if (g8Matches(c, sel)) return c; return null; }; // 自节点沿 parent 链向上探测选择器命中（仿 Element.closest）
  const g8QueryAllDoc = (doc, sel) => {
    const roots = [...new Set([doc.documentElement, doc.body, doc.head].filter(Boolean))];
    const out = [];
    for (const root of roots) for (const n of root.descendants()) if (n !== root && g8Matches(n, sel) && !out.includes(n)) out.push(n);
    return out;
  };
  const g8QueryDoc = (doc, sel) => g8QueryAllDoc(doc, sel)[0] || null;
  // 顶栏/侧栏/移动端按钮 DOM（全部位于 .pane-frame 外部，挂 innerDoc.documentElement 下）
  const withClosest = (n) => { n.closest = (sel) => g8Closest(n, sel); return n; }; // guard 经 ev.target?.closest?. 探测，mock 节点必须带 closest
  const buildChrome = (h) => {
    // 挂实例级通用查询面（不触碰 makeNode 原型；body 别名 documentElement 以兼容 doc.querySelector / doc.body.querySelector / doc.querySelectorAll 三种挂载形状）
    h.innerDoc.body = h.innerDoc.documentElement;
    h.innerDoc.querySelector = (sel) => g8QueryDoc(h.innerDoc, sel);
    h.innerDoc.querySelectorAll = (sel) => (String(sel).includes('pane-frame') ? h.innerDoc._panes : g8QueryAllDoc(h.innerDoc, sel));
    h.innerDoc.documentElement.querySelector = (sel) => g8QueryDoc(h.innerDoc, sel);
    const header = withClosest(makeNode('header'));
    const viewSwitch = withClosest(makeNode('div'));
    viewSwitch.className = 'view-switch';
    viewSwitch.attrs['data-view'] = 'terminal';
    const chatBtn = withClosest(makeNode('button'));
    chatBtn.className = 'lens-option is-chat';
    const termBtn = withClosest(makeNode('button'));
    termBtn.className = 'lens-option is-terminal';
    viewSwitch.appendChild(chatBtn);
    viewSwitch.appendChild(termBtn);
    header.appendChild(viewSwitch);
    const sidebar = withClosest(makeNode('button'));
    sidebar.className = 'sidebar-item';
    const mobileToggle = withClosest(makeNode('button'));
    mobileToggle.className = 'lens-toggle';
    mobileToggle.attrs['data-view'] = 'terminal';
    const root = h.innerDoc.documentElement;
    root.appendChild(header);
    root.appendChild(sidebar);
    root.appendChild(mobileToggle);
    return { header, viewSwitch, chatBtn, termBtn, sidebar, mobileToggle };
  };
  const g8Ev = (type, target, extra = {}) => {
    const ev = { type, target, stopped: 0, prevented: 0, defaultPrevented: false, ctrlKey: false, metaKey: false, shiftKey: false, key: '', ...extra };
    ev.stopPropagation = () => { ev.stopped += 1; };
    ev.preventDefault = () => { ev.prevented += 1; ev.defaultPrevented = true; };
    return ev;
  };
  const guardRegistered = (h, type) => {
    const list = h.innerDoc.listeners[type] || [];
    assert.ok(list.length >= 1 && list.every((g) => typeof g === 'function'), `捕获拦截 guard 应已注册（${type}）`);
    return list;
  };
  const fireAll = (h, type, ev) => {
    for (const g of guardRegistered(h, type)) g(ev);
    return ev;
  };
  // ① 锁定活跃 t59：pane 上锁（既有口径）但绝不自动切页、绝不写顶栏锁标记、重复同步零点击；pane 内拦截保持
  const hA = makePortalHarness({ detectPane: 't59', fetchCalls: [] });
  const chromeA = buildChrome(hA);
  const paneT59 = hA.makePane('t59');
  hA.makePane('t5w');
  hA.api.setRows([{ hcTerm: 't59', lifecycle: 'rotating', project: 'projR', role: 'pi', engine: 'pi', phase: 'awaiting_new' }], []);
  hA.api.syncOvisPaneLocks();
  assert.equal(paneT59.attrs['data-ch-pty-locked'], '1', 't59 pane 上锁（既有口径不变）');
  assert.equal(hA.innerDoc.documentElement.attrs['data-ch-active-pane-locked'], undefined, '活跃会话锁定绝不写 data-ch-active-pane-locked（059 去顶栏锁标记）');
  assert.equal(chromeA.chatBtn.clicked, 0, '锁屏绝不自动点击桌面 .view-switch is-chat（用户留在当前视图）');
  assert.equal(chromeA.termBtn.clicked, 0, '绝不点击 is-terminal');
  assert.equal(chromeA.mobileToggle.clicked, 0, '绝不回落点击文档级移动端 lens-toggle');
  assert.equal(hA.innerDoc.__chAllowHeaderSwitch, undefined, '__chAllowHeaderSwitch 窗口期标记应随 058 拦截一并移除');
  hA.api.syncOvisPaneLocks();
  assert.equal(chromeA.chatBtn.clicked, 0, '重复同步仍绝不自动切页');
  assert.equal(chromeA.mobileToggle.clicked, 0, '重复同步仍不点击移动端 lens-toggle');
  const paneTarget = withClosest(paneT59);
  const paneEv = fireAll(hA, 'click', g8Ev('click', paneTarget));
  assert.equal(paneEv.stopped + paneEv.prevented, 2, '锁定 pane 内 click 仍全拦（.pane-frame 捕获拦截保持）');
  const paneKey = fireAll(hA, 'keydown', g8Ev('keydown', paneTarget, { ctrlKey: true, shiftKey: true, key: 'J' }));
  assert.equal(paneKey.stopped + paneKey.prevented, 2, '锁定 pane 内 Mod+Shift+J 仍全拦');
  // ② 人工点击 .lens-option.is-terminal 不拦截（顶栏切视图放行）
  const evT = fireAll(hA, 'click', g8Ev('click', chromeA.termBtn));
  assert.equal(evT.defaultPrevented, false, '人工点击 .lens-option.is-terminal 不拦截（defaultPrevented === false）');
  assert.equal(evT.stopped + evT.prevented, 0, '顶栏切换零 stopPropagation/preventDefault');
  // ③ Ctrl+Shift+J 与 Meta+Shift+J 均不拦截（仅锁定 pane 内的同类键才拦，见 ①）
  const evK1 = fireAll(hA, 'keydown', g8Ev('keydown', chromeA.termBtn, { ctrlKey: true, shiftKey: true, key: 'j' }));
  const evK2 = fireAll(hA, 'keydown', g8Ev('keydown', chromeA.header, { metaKey: true, shiftKey: true, key: 'J' }));
  assert.equal(evK1.defaultPrevented, false, 'Ctrl+Shift+J 不拦截');
  assert.equal(evK2.defaultPrevented, false, 'Meta+Shift+J 不拦截');
  // ④ 文档级移动端 lens-toggle：人工点击不拦截（无 __chAllowHeaderSwitch 窗口语义，零旁路）
  const evM = fireAll(hA, 'click', g8Ev('click', chromeA.mobileToggle));
  assert.equal(evM.defaultPrevented, false, '文档级移动端 button.lens-toggle 人工点击不拦截（059 去拦截分支）');
  assert.equal(evM.stopped + evM.prevented, 0, '移动端 lens-toggle 零侵扰');
  // ④b 无桌面 .view-switch 的移动端形态：syncOvisPaneLocks 绝不回落自动切页、绝不写顶栏锁标记
  const hC = makePortalHarness({ detectPane: 't59', fetchCalls: [] });
  const chromeC = buildChrome(hC);
  chromeC.viewSwitch.remove(); // 仅保留文档级移动端 lens-toggle
  hC.makePane('t59');
  hC.api.setRows([{ hcTerm: 't59', lifecycle: 'rotating', project: 'projR', role: 'pi', engine: 'pi', phase: 'awaiting_new' }], []);
  hC.api.syncOvisPaneLocks();
  assert.equal(hC.innerDoc.documentElement.attrs['data-ch-active-pane-locked'], undefined, '移动端形态同样绝不写顶栏锁标记');
  assert.equal(chromeC.mobileToggle.clicked, 0, '无桌面 view-switch 时绝不回落自动切页');
  assert.equal(chromeC.chatBtn.clicked, 0, '绝不点击不存在的 is-chat');
  // ⑤ 侧栏按钮与 .lens-option.is-chat 不被拦截（硬红线）
  const evS = fireAll(hA, 'click', g8Ev('click', chromeA.sidebar));
  const evC = fireAll(hA, 'click', g8Ev('click', chromeA.chatBtn));
  assert.equal(evS.stopped + evS.prevented, 0, '侧栏按钮不拦');
  assert.equal(evC.stopped + evC.prevented, 0, '.view-switch is-chat 不拦（保留用户手动切聊天页）');
  // ⑥a 切到未锁定会话 t5w（t59 pane 仍锁定）：无顶栏锁标记、零自动切页、is-terminal 与 Ctrl+Shift+J 放行
  const hB = makePortalHarness({ detectPane: 't5w', fetchCalls: [] });
  const chromeB = buildChrome(hB);
  const paneB59 = hB.makePane('t59');
  hB.makePane('t5w');
  hB.api.setRows([{ hcTerm: 't59', lifecycle: 'rotating', project: 'projR', role: 'pi', engine: 'pi', phase: 'awaiting_new' }], []);
  hB.api.syncOvisPaneLocks();
  assert.equal(hB.innerDoc.documentElement.attrs['data-ch-active-pane-locked'], undefined, '活跃 pane 未锁定 → 顶栏锁标记不存在');
  assert.equal(paneB59.attrs['data-ch-pty-locked'], '1', 't59 pane 仍上锁（既有口径）');
  assert.equal(chromeB.chatBtn.clicked, 0, '未锁定活跃会话亦零自动切页');
  const evBT = fireAll(hB, 'click', g8Ev('click', chromeB.termBtn));
  assert.equal(evBT.stopped + evBT.prevented, 0, '切到未锁定 t5w：is-terminal 放行');
  const evBK = fireAll(hB, 'keydown', g8Ev('keydown', chromeB.termBtn, { ctrlKey: true, shiftKey: true, key: 'j' }));
  assert.equal(evBK.stopped + evBK.prevented, 0, '切到未锁定 t5w：Ctrl+Shift+J 放行');
  // ⑥b 解除 t59 锁（活跃 pane 不变）：遮罩移除、放行恢复、零自动切页
  hA.api.setRows([], []);
  hA.api.syncOvisPaneLocks();
  assert.equal(hA.innerDoc.documentElement.attrs['data-ch-active-pane-locked'], undefined, '解锁后顶栏锁标记不存在');
  assert.equal(chromeA.chatBtn.clicked, 0, '解锁后仍零自动切页');
  assert.equal(paneT59.attrs['data-ch-pty-locked'], undefined, 't59 pane 解锁（既有口径）');
  assert.equal(paneT59.querySelector('.ch-pty-lock-overlay'), null, '解锁后全覆盖遮罩移除');
  const evT2 = fireAll(hA, 'click', g8Ev('click', chromeA.termBtn));
  assert.equal(evT2.stopped + evT2.prevented, 0, '解锁后 is-terminal 恢复放行');
  const evK3 = fireAll(hA, 'keydown', g8Ev('keydown', chromeA.termBtn, { ctrlKey: true, shiftKey: true, key: 'j' }));
  assert.equal(evK3.stopped + evK3.prevented, 0, '解锁后 Ctrl+Shift+J 恢复放行');
});

await check('G8d portal.html <script> 语法自检：提取末 <script> 经 node --check 退出码 0', () => {
  const src = readText(PORTAL_HTML);
  const scripts = [...src.matchAll(/<script>([\s\S]*?)<\/script>/g)].map((m) => m[1]);
  const js = scripts.at(-1) || '';
  assert.ok(js.length > 0, '应存在 <script> 块');
  const tmp = join(RUN, `portal-check-g8-${process.pid}.js`);
  try {
    writeFileSync(tmp, js);
    const r = spawnSync(process.execPath, ['--check', tmp], { encoding: 'utf8' });
    assert.equal(r.status, 0, `portal.html <script> node --check 应通过：${(r.stderr || '').slice(0, 300)}`);
  } finally {
    try { unlinkSync(tmp); } catch { /* 已删 */ }
  }
});

// =====================================================================
console.log('==> [G9] 阶段 059（T205）：五引擎草稿抽取矩阵 + 原子暂存不变式 + pasteTextNoEnter 真 Unix Socket framed 线协议 + rotate.mjs --cancel/--complete 暂存还回闭环 + auto trigger → 暂存 → --cancel 端到端');

/** 编码 herdr-core framed 帧（测试侧假服务端回复用，线格式对齐 pty-lock.mjs/herdr.rs）：ch(u32 LE)+kind(u8)+len(u32 LE)+payload。 */
const herdrFrame = (ch, kind, payload = null) => {
  const body = payload ?? Buffer.alloc(0);
  const hdr = Buffer.alloc(9);
  hdr.writeUInt32LE(ch >>> 0, 0);
  hdr.writeUInt8(kind, 4);
  hdr.writeUInt32LE(body.length, 5);
  return Buffer.concat([hdr, body]);
};

/** 假 herdr-core framed 服务端（mkdtemp 内 net.createServer；逐帧记录线协议供精确断言）：hello 行式应答
 *  framed:true；terminal.get → {cols,rows}；terminal.attach → {channel}；KIND_DATA/KIND_CLOSE 仅记录。 */
const makeHerdrFakeServer = (sockPath, { cols = 153, rows = 41, channel = 7 } = {}) => new Promise((resolve, reject) => {
  const frames = [];
  const conns = [];
  let hello = null;
  try { rmSync(sockPath, { force: true }); } catch { /* 首次不存在 */ }
  const server = net.createServer((c) => {
    conns.push(c);
    let buf = Buffer.alloc(0);
    let phase = 'hello';
    c.on('data', (chunk) => {
      buf = Buffer.concat([buf, chunk]);
      for (;;) {
        if (phase === 'hello') {
          const nl = buf.indexOf(0x0a);
          if (nl < 0) return;
          const line = buf.subarray(0, nl).toString('utf8');
          buf = buf.subarray(nl + 1);
          try { hello = JSON.parse(line); } catch { hello = { bad: line.slice(0, 80) }; }
          c.write(`${JSON.stringify({ jsonrpc: '2.0', id: 0, result: { framed: true } })}\n`);
          phase = 'frames';
          continue;
        }
        if (buf.length < 9) return;
        const ch = buf.readUInt32LE(0);
        const kind = buf.readUInt8(4);
        const len = buf.readUInt32LE(5);
        if (buf.length < 9 + len) return;
        const payload = Buffer.from(buf.subarray(9, 9 + len));
        buf = buf.subarray(9 + len);
        frames.push({ ch, kind, payload });
        if (ch === 0 && kind === 0) {
          let msg = null;
          try { msg = JSON.parse(payload.toString('utf8')); } catch { msg = null; }
          if (msg?.method === 'terminal.get') c.write(herdrFrame(0, 0, Buffer.from(JSON.stringify({ jsonrpc: '2.0', id: msg.id, result: { cols, rows } }), 'utf8')));
          else if (msg?.method === 'terminal.attach') c.write(herdrFrame(0, 0, Buffer.from(JSON.stringify({ jsonrpc: '2.0', id: msg.id, result: { channel } }), 'utf8')));
        }
      }
    });
  });
  server.once('error', reject);
  server.listen(sockPath, () => resolve({
    server,
    frames,
    helloRef: () => hello,
    connCount: () => conns.length,
    close: async () => {
      for (const c of conns) { try { c.destroy(); } catch { /* 已断开 */ } }
      await new Promise((r) => server.close(r));
      try { rmSync(sockPath, { force: true }); } catch { /* 已清 */ }
    },
  }));
});

await check('G9a extractPromptDraftFromScreen 五引擎全矩阵：pi/agy(>) 与 kimi(│ > │ 剥框线)、codex(›)、claude(❯) 提示符 + 多行续行合并（遇横线/底框/↳/状态栏即止、内部空行保留）+ ANSI 去色 + 16384 上限 + 已知 engine 仅用其提示符正则（空/未知遍历全部）+ 自底向上锁定底部首条提示符行绝不穿透捞历史（C043 返工对抗断言①②③）+ 全套空占位/系统行反例一律空串', () => {
  const ex = ptyLock.extractPromptDraftFromScreen;
  assert.equal(ex('pi shell 欢迎语\n> 修复登录超时\n  续行内容甲\n──────────\n? for shortcuts'), '修复登录超时\n续行内容甲', 'pi(>) 提示符 + 续行合并至横线止');
  assert.equal(ex('agy shell\n> agy草稿A\n  第二行A\n↳ 引用行', 'agy'), 'agy草稿A\n第二行A', 'agy(>) 同型提示符 + ↳ 终止');
  assert.equal(ex('╭─┬─╮\n│ > 框内草稿 │\n│ 框内续行乙 │\n╰───╯\n底部状态栏', 'kimi'), '框内草稿\n框内续行乙', 'kimi 带框线提示符剥边 + 底框终止');
  assert.equal(ex('$ codex --ask\n› 多行草稿丙\n第二行丙\n  ctrl+ retry', 'codex'), '多行草稿丙\n第二行丙', 'codex(›) 提示符 + ctrl+ 状态栏终止');
  assert.equal(ex('❯ 单行草稿丁'), '单行草稿丁', 'claude(❯) 提示符');
  assert.equal(ex('\x1b[2m旧输出\x1b[0m\n\x1b[36m›\x1b[0m \x1b[33m彩色草稿戊\x1b[0m'), '彩色草稿戊', 'ANSI 去色后识别提示符');
  const kimiScreen = '│ > 框内草稿 │\n╰───╯';
  assert.equal(ex(kimiScreen, 'kimi'), ex(kimiScreen), 'engine=kimi 不改变识别结果');
  assert.equal(ex(kimiScreen, 'claude'), '', 'engine=claude 仅用 ❯ 正则：kimi 框线屏绝不跨界误匹配（已知引擎不遍历全部）');
  assert.equal(ex('> 首行己\n\n尾行庚'), '首行己\n\n尾行庚', '续行内部空行保留');
  assert.equal(ex('> ' + '字'.repeat(20_000)), '字'.repeat(16_384), '草稿上限 16384 字符');
  for (const [label, screen] of [
    ['空屏', ''],
    ['纯日志无提示符', 'plain output\nno prompt here'],
    ['裸提示符 >', '>'],
    ['裸框线提示符', '│ > │'],
    ['codex 占位', '› Ask Codex to do anything'],
    ['kimi 占位', '│ > Type your message │'],
    ['claude 占位', '❯ Send a message'],
    ['pi 占位', '> Enter a prompt'],
    ['Ask anything', '> Ask anything'],
    ['Auto mode 行', '› Auto mode: plan'],
    ['已终止', '❯ 已终止'],
    ['单光标块 █', '> █'],
    ['单光标块 ▌', '❯ ▌'],
    ['协议行 [from:', '> [from: supervisor] 转告'],
    ['协议行 # 🔄', '> # 🔄 正在进行会话新生'],
    ['协议行 [会话新生]', '› [会话新生] 标题'],
    ['协议行 [强制重生]', '❯ [强制重生] 指令'],
  ]) {
    assert.equal(ex(screen), '', `反例「${label}」必须返回空串（绝不误存空占位/系统提示）`);
  }
  // C043 返工对抗断言：自底向上锁定真实输入框，绝不向上穿透捞历史
  assert.equal(ex('› 上一轮旧提示\n中间输出行\n› 当前未发草稿'), '当前未发草稿', '对抗① 上方旧轮提示 + 底部当前草稿：必须锁底部草稿，绝不返旧提示');
  assert.equal(ex('> 历史引用行\n› 旧轮消息\n>'), '', '对抗②a 底部真实输入框为空 >：绝不穿透捞上方历史引用/旧轮消息');
  assert.equal(ex('> 历史引用行\n› 旧轮消息\n│ > │'), '', '对抗②b 底部真实输入框为空 │ > │：绝不穿透捞历史');
  assert.equal(ex('> 历史引用行\n› 旧轮消息\n›'), '', '对抗②c 底部真实输入框为空 ›：绝不穿透捞历史');
  assert.equal(ex('> 历史引用行\n› 旧轮消息\n❯'), '', '对抗②d 底部真实输入框为空 ❯：绝不穿透捞历史');
  assert.equal(ex('> markdown quote\n› Ask Codex to do anything', 'codex'), '', '对抗③ engine=codex 仅用 › 正则：底部空占位立即定空，绝不穿透上方 markdown quote');
});

await check('G9b captureAndClearTerminalDraft + writeStashedDraft：read(8s) 抓屏抽取 → 暂存 .stashed-draft.txt 0o600 原子落盘 → keys ctrl+u(10s) 清行（零 ctrl+c）；空屏二次清理 stashed:false 且已有暂存逐字保留不覆写；read 抛错容错不抛；writeStashedDraft 空串 no-op / 已有非空暂存拒绝覆盖 / 零 .tmp 残留 / clear 幂等', () => {
  const stashPath = join(RUN, 'g9b', 'agent', ptyLock.STASHED_DRAFT_FILENAME);
  const calls = [];
  const deps = { hc: (args, timeout) => { calls.push({ args, timeout }); return { status: 0, out: '> 部署演练草稿D\n? for shortcuts', err: '' }; } };
  const r1 = ptyLock.captureAndClearTerminalDraft('t9b', { mode: 'tui', deps, engine: 'pi', stashPath });
  assert.deepEqual([r1.draft, r1.stashed], ['部署演练草稿D', true], `抓存组合应抽取并暂存（实得 ${JSON.stringify({ draft: r1.draft, stashed: r1.stashed })}）`);
  assert.ok(r1.cleared !== null, 'cleared 应为 clearTerminalDraft 原始结果');
  assert.deepEqual(calls.map((c) => [c.args[0], c.timeout]), [['read', 8_000], ['keys', 10_000]], '严格顺序 read(8s) → keys ctrl+u(10s)');
  assert.deepEqual(calls[1].args, ['keys', 't9b', 'ctrl+u'], '清行仅 ctrl+u');
  assert.ok(calls.every((c) => c.args.every((a) => !String(a).includes('ctrl+c'))), '零 ctrl+c');
  assert.equal(readText(stashPath), '部署演练草稿D', '暂存内容应等于抽取草稿');
  assert.equal(statSync(stashPath).mode & 0o777, 0o600, '暂存权限应恰 0o600');
  // 空屏二次清理：stashed:false 且已有暂存逐字保留（绝不覆写）
  calls.length = 0;
  const deps2 = { hc: (args, timeout) => { calls.push({ args, timeout }); return { status: 0, out: '普通输出行甲\n普通输出行乙', err: '' }; } };
  const r2 = ptyLock.captureAndClearTerminalDraft('t9b', { mode: 'tui', deps: deps2, stashPath });
  assert.equal(r2.draft, '', '空屏应抽取空串');
  assert.equal(r2.stashed, false, '空屏不得暂存');
  assert.equal(readText(stashPath), '部署演练草稿D', '已有暂存必须逐字保留（空屏二次清理不覆写）');
  assert.deepEqual(calls.map((c) => c.args[0]), ['read', 'keys'], '空屏二次清理仍应 read + keys ctrl+u');
  // read 抛错容错：绝不抛出、不暂存、不炸主流程
  const r3 = ptyLock.captureAndClearTerminalDraft('t9b', { mode: 'tui', deps: { hc: () => { throw new Error('读屏爆炸'); } }, stashPath });
  assert.equal(r3.stashed, false, '读屏异常不得暂存');
  assert.equal(readText(stashPath), '部署演练草稿D', '读屏异常后已有暂存仍保留');
  // writeStashedDraft 直项：空串 no-op / 覆写拒绝 / 零 tmp 残留 / clear 幂等
  assert.equal(ptyLock.writeStashedDraft(join(stashPath, 'x'), 'a'), false, '非法路径异常静默 false');
  assert.equal(ptyLock.writeStashedDraft(stashPath, '   \n  '), false, '纯空白 no-op false');
  assert.equal(readText(stashPath), '部署演练草稿D', '纯空白 no-op 不触碰已有暂存');
  assert.equal(ptyLock.writeStashedDraft(stashPath, '试图覆写的新草稿'), false, '已有非空暂存严禁覆盖');
  assert.equal(readText(stashPath), '部署演练草稿D', '覆盖拒绝后内容不变');
  assert.equal(ptyLock.writeStashedDraft(stashPath, ''), false, '空串 no-op false');
  const stashPath2 = join(RUN, 'g9b', 'nested', 'dir', ptyLock.STASHED_DRAFT_FILENAME);
  assert.equal(ptyLock.writeStashedDraft(stashPath2, '第二份草稿'), true, '目录缺失应递归创建后落盘');
  assert.equal(statSync(stashPath2).mode & 0o777, 0o600, '第二份暂存权限恰 0o600');
  assert.equal(readdirSync(dirname(stashPath2)).filter((f) => f.includes('.tmp-')).length, 0, '零 .tmp-* 原子写残留');
  assert.equal(ptyLock.readStashedDraft(stashPath2), '第二份草稿', '读回逐字一致');
  assert.equal(ptyLock.clearStashedDraft(stashPath2), true, '清除应 true');
  assert.equal(ptyLock.clearStashedDraft(stashPath2), false, '二次清除 false（幂等不抛）');
  assert.equal(ptyLock.readStashedDraft(stashPath2), '', '清除后读回空串');
  assert.equal(ptyLock.readStashedDraft(join(RUN, 'no-such.stashed.txt')), '', '缺失读回空串');
});

await check('G9c pasteTextNoEnter 真 Unix Socket 假 herdr-core framed 服务端（mkdtemp 内 net.createServer）：精确线协议顺序 hello {framed:true} → terminal.get → terminal.attach（精确复用现行 cols/rows 零改尺寸）→ KIND_DATA bracketed-paste（ESC 剥除、CR 转 LF、零回车零裸 CR）→ KIND_CLOSE；pasteFn 注入 / 空文本 skip / 不可达报错 / 超时报错 / HC_BIN 隔离守卫零出网（显式 socketPath 才放行）', async () => {
  const sock = join(RUN, 'g9c-herdr.sock');
  const srv = await makeHerdrFakeServer(sock, { cols: 153, rows: 41, channel: 7 });
  try {
    const raw = '还回\x1b[201~注入\r\n行二\r行三\x1b';
    const clean = '还回[201~注入\n行二\n行三';
    const res = await ptyLock.pasteTextNoEnter('t9c', raw, { socketPath: sock }); // HC_BIN 已置位：显式 socketPath 为 S1 守卫唯一放行通道
    assert.equal(res.ok, true, `真 socket 还回应成功（实得 ${JSON.stringify(res)}）`);
    assert.deepEqual([res.cols, res.rows], [153, 41], '应精确复用服务端现行 cols/rows（零改尺寸）');
    assert.equal(res.bytes, Buffer.byteLength(clean, 'utf8'), 'bytes 应为消毒文本字节数');
    const hello = srv.helloRef();
    assert.deepEqual([hello?.jsonrpc, hello?.id, hello?.method, hello?.params], ['2.0', 0, 'hello', { framed: true }], 'hello 行式 JSON-RPC {framed:true}');
    assert.deepEqual(srv.frames.map((f) => [f.ch, f.kind]), [[0, 0], [0, 0], [7, 0], [7, 2]], '线序恰 4 帧：get(ch0) → attach(ch0) → DATA(ch7,kind0) → CLOSE(ch7,kind2)');
    const getMsg = JSON.parse(srv.frames[0].payload.toString('utf8'));
    assert.deepEqual([getMsg.id, getMsg.method, getMsg.params], [1, 'terminal.get', { terminal: 't9c' }], 'terminal.get 帧参数');
    const attachMsg = JSON.parse(srv.frames[1].payload.toString('utf8'));
    assert.equal(attachMsg.id, 2, 'attach 请求 id 应为 2');
    assert.equal(attachMsg.method, 'terminal.attach', '第二帧应为 terminal.attach');
    assert.deepEqual(attachMsg.params, { terminal: 't9c', observe: false, history: 0, resize_notifications: false, cols: 153, rows: 41 }, 'attach 应精确复用现行 cols/rows 且参数逐字（绝不改尺寸）');
    assert.equal(srv.frames[2].payload.toString('utf8'), `\x1b[200~${clean}\x1b[201~`, 'KIND_DATA 应为 bracketed-paste 消毒文本（ESC 剥除、CR 全转 LF）');
    assert.ok(!srv.frames[2].payload.includes('\r'), '零裸 CR（绝不触发回车提交）');
    assert.equal(srv.frames[3].payload.length, 0, 'KIND_CLOSE 空 payload');
  } finally {
    await srv.close();
  }
  // 空文本 skip / pasteFn 注入 / 不可达 / 超时
  assert.deepEqual(await ptyLock.pasteTextNoEnter('t1', '  \n ', {}), { ok: false, skipped: true, reason: 'empty' }, '空文本 skip');
  const seen = [];
  const rInj = await ptyLock.pasteTextNoEnter('t1', '注入\r\n文本\x1b', { pasteFn: async (term, cleanText) => { seen.push([term, cleanText]); return { ok: true, bytes: 12 }; } });
  assert.deepEqual(seen, [['t1', '注入\n文本']], 'pasteFn 注入应收到消毒文本');
  assert.deepEqual([rInj.ok, rInj.bytes], [true, 12], 'pasteFn 返回透传');
  const rMiss = await ptyLock.pasteTextNoEnter('t1', '不可达文本', { socketPath: join(RUN, 'no-such-herdr.sock') });
  assert.equal(rMiss.ok, false, 'socket 不存在应 {ok:false}');
  assert.ok(rMiss.error, '应带错误原因');
  const hangSock = join(RUN, 'g9c-hang.sock');
  const hangConns = [];
  const hangSrv = await new Promise((resolve) => {
    try { rmSync(hangSock, { force: true }); } catch { /* 首次不存在 */ }
    const s = net.createServer((c) => hangConns.push(c)); // 故意不应答 hello
    s.listen(hangSock, () => resolve(s));
  });
  try {
    const rHang = await ptyLock.pasteTextNoEnter('t1', '超时文本', { socketPath: hangSock, timeoutMs: 300 });
    assert.equal(rHang.ok, false, 'hello 挂起应超时 {ok:false}');
    assert.ok(String(rHang.error).includes('超时'), `应带超时原因（实得 ${JSON.stringify(rHang)}）`);
  } finally {
    for (const c of hangConns) { try { c.destroy(); } catch { /* 已断 */ } }
    await new Promise((r) => hangSrv.close(r));
    try { rmSync(hangSock, { force: true }); } catch { /* 已清 */ }
  }
  // HC_BIN 隔离守卫：HC_BIN 置位且无显式 socketPath ⇒ mock_hc_env 跳过，且零连接（绝不碰宿主机真实 sock）
  const guardSrv = await makeHerdrFakeServer(join(RUN, 'g9c-guard.sock'));
  const prevHerdr = process.env.HERDR_CORE_SOCKET;
  process.env.HERDR_CORE_SOCKET = join(RUN, 'g9c-guard.sock'); // 守卫必须先于任何 socket 解析生效（HERDR_CORE_SOCKET 也不得被咨询）
  try {
    const rGuard = await ptyLock.pasteTextNoEnter('t1', '守卫文本', {});
    assert.deepEqual(rGuard, { ok: false, skipped: true, reason: 'mock_hc_env' }, 'HC_BIN 置位且无显式 socketPath 必须被 S1 隔离守卫跳过');
    assert.equal(guardSrv.connCount(), 0, '守卫生效：零连接（连 mkdtemp 假服务端都不碰，宿主机真实 default.sock 更不可能）');
  } finally {
    process.env.HERDR_CORE_SOCKET = prevHerdr;
    await guardSrv.close();
  }
});

await check('G9d rotate.mjs --cancel/--complete 暂存还回闭环：CLI 端到端还回被 HC_BIN 守卫跳过 ⇒ 暂存保留原文不丢数据且 exit 0、rotate.log 记跳过原因（仅字符数、零原文）；成功还回（显式 socketPath 假 herdr-core，rotate.mjs 成功分支同序）⇒ 暂存自动删除；失败分支暂存保留；rotate.mjs 还回接线源码钉死', async () => {
  const STASH_NAME = ptyLock.STASHED_DRAFT_FILENAME;
  // —— CLI --cancel：守卫跳过 ⇒ 保留暂存、exit 0 ——
  const scC = makeScenario('g9d-cancel', { labels: { 'codinghub.lifecycle': 'rotating', 'ovis.tab': 'agent', 'ovis.workspace': 'proj' } });
  writeRotateLockFixture(scC, { pid: 2147483001, startedAt: Date.now() - 60_000, phaseStartedAt: Date.now() - 30_000, mode: 'auto', phase: 'switching', retryCount: 0, oldNativeId: '11111111-2222-3333-4444-555555555555', hcTerm: 't1', engine: 'claude' });
  const stashC = join(scC.handoffDir, STASH_NAME);
  assert.equal(ptyLock.writeStashedDraft(stashC, '取消前未发草稿Z'), true);
  const rC = rotateCli(['--cancel'], scC);
  assert.equal(rC.status, 0, `--cancel 应 exit 0（实得 ${rC.status}：stdout=${rC.stdout.slice(0, 240)} stderr=${rC.stderr.slice(0, 200)}）`);
  assert.equal(readJson(scC.statePath).terminals.t1.labels['codinghub.lifecycle'], undefined, 'cancel 应清除 lifecycle 标签');
  assert.ok(!existsSync(scC.lockPath), 'cancel 应删除锁');
  assert.ok(existsSync(stashC), '还回未完成：暂存必须保留（不丢数据）');
  assert.equal(readText(stashC), '取消前未发草稿Z', '暂存内容逐字保留');
  const rlogC = readText(scC.rotateLogPath);
  assert.ok(rlogC.includes('PTY 草稿还回未完成'), 'rotate.log 应落「PTY 草稿还回未完成」');
  assert.ok(rlogC.includes('跳过（mock_hc_env）'), `失败/跳过原因应落盘（实得：${rlogC.split('\n').find((l) => l.includes('还回未完成')) ?? ''}）`);
  assert.ok(rlogC.includes('暂存保留（8 字符）'), '日志应仅记字符数（零原文）');
  assert.ok(!rlogC.includes('取消前未发草稿Z') && !rC.stdout.includes('取消前未发草稿Z') && !rC.stderr.includes('取消前未发草稿Z'), '日志与输出零草稿原文（隐私红线）');
  // —— CLI --complete：解标冲刷与老会话清理之后同样走到还回（守卫跳过 ⇒ 保留）——
  const scF = makeCompleteScenario('g9d-complete', { oldId: 'old-g9d-1', newId: 'new-g9d-2', snapBody: null }); // 门禁⑤快照缺失 → 删除跳过（G4e 已覆盖删除矩阵）
  const stashF = join(scF.handoffDir, STASH_NAME);
  assert.equal(ptyLock.writeStashedDraft(stashF, '完成前未发草稿W'), true);
  const rF = rotateCli(['--complete'], scF);
  assert.equal(rF.status, 0, `--complete 应 exit 0（实得 ${rF.status}：stdout=${rF.stdout.slice(0, 240)} stderr=${rF.stderr.slice(0, 200)}）`);
  assert.equal(readJson(scF.statePath).terminals.t1.labels['codinghub.lifecycle'], undefined, 'complete 应解标');
  assert.ok(!existsSync(scF.lockPath), 'complete 应删锁');
  assert.ok(existsSync(stashF) && readText(stashF) === '完成前未发草稿W', 'complete 路径暂存同样保留原文');
  const rlogF = readText(scF.rotateLogPath);
  assert.ok(rlogF.includes('PTY 草稿还回未完成') && rlogF.includes('跳过（mock_hc_env）'), 'complete 路径 rotate.log 应落跳过原因');
  assert.ok(!rlogF.includes('完成前未发草稿W') && !rF.stdout.includes('完成前未发草稿W'), 'complete 路径日志零草稿原文');
  // —— 成功还回后自动删除（显式 socketPath 假 herdr-core；rotate.mjs restoreStashedDraftIfAny 成功分支同序：ok ⇒ clearStashedDraft + 仅字符数日志）——
  const compSock = join(RUN, 'g9d-restore.sock');
  const srvD = await makeHerdrFakeServer(compSock, { cols: 200, rows: 50, channel: 9 });
  const stashS = join(RUN, 'g9d-comp', 'agent', STASH_NAME);
  try {
    mkdirSync(dirname(stashS), { recursive: true });
    assert.equal(ptyLock.writeStashedDraft(stashS, '还回成功草稿Y\n第二行'), true);
    const stashed = ptyLock.readStashedDraft(stashS);
    assert.equal(stashed, '还回成功草稿Y\n第二行', '暂存应可读回');
    const res = await ptyLock.pasteTextNoEnter('t9d', stashed, { socketPath: compSock });
    assert.equal(res.ok, true, `显式 socketPath 假服务端还回应成功（实得 ${JSON.stringify(res)}）`);
    assert.deepEqual([res.cols, res.rows], [200, 50], '还回应精确复用现行终端尺寸（零改尺寸）');
    const dataFrame = srvD.frames.find((f) => f.kind === 0 && f.ch === 9);
    assert.ok(dataFrame, '应发出 KIND_DATA 帧');
    assert.equal(dataFrame.payload.toString('utf8'), `\x1b[200~${stashed}\x1b[201~`, 'KIND_DATA 应为 bracketed-paste 全文（零回车追加）');
    assert.ok(!dataFrame.payload.includes('\r'), '零裸 CR（绝不触发回车提交）');
    assert.ok(srvD.frames.some((f) => f.kind === 2 && f.ch === 9), 'settle 后应发 KIND_CLOSE');
    assert.equal(ptyLock.clearStashedDraft(stashS), true, '成功分支删除暂存');
    assert.ok(!existsSync(stashS), '成功还回后 .stashed-draft.txt 自动删除');
    // 失败分支：socket 不可达 ⇒ 不删暂存（不丢数据）
    assert.equal(ptyLock.writeStashedDraft(stashS, '失败保留草稿V'), true);
    const res2 = await ptyLock.pasteTextNoEnter('t9d', ptyLock.readStashedDraft(stashS), { socketPath: join(RUN, 'no-such-herdr.sock') });
    assert.equal(res2.ok, false, '不可达 socket 应失败');
    assert.ok(existsSync(stashS) && readText(stashS) === '失败保留草稿V', '还回失败：暂存保留不丢数据');
  } finally {
    await srvD.close();
  }
  // —— rotate.mjs 还回接线源码钉死（restoreStashedDraftIfAny 未导出：静态钉住顺序与隐私口径）——
  const rotateSrc = readText(ROTATE_MJS);
  assert.equal((rotateSrc.match(/await restoreStashedDraftIfAny\(root, role, member\.hcTerm, deps, onLog\);/g) || []).length, 4, '四处接线：cmdExec/cmdForce 回滚分支 + cmdComplete + cmdCancel');
  const fnBody = extractBalanced(rotateSrc, 'async function restoreStashedDraftIfAny(');
  assert.ok(fnBody.includes('readStashedDraft(stashPath)'), '先读暂存');
  assert.ok(fnBody.includes('pasteTextNoEnter(term, stashed, { pasteFn: deps.pasteNoEnter, socketPath: deps.herdrSocketPath })'), '经 pasteTextNoEnter（注入/socket 双通道）无回车还回');
  assert.ok(fnBody.includes('if (res?.ok) {') && fnBody.includes('clearStashedDraft(stashPath)'), 'ok ⇒ 删除暂存');
  assert.ok(fnBody.includes('已无回车还回 PTY 草稿') && fnBody.includes('${stashed.length} 字符'), '成功日志仅字符数');
  assert.ok(fnBody.includes('PTY 草稿还回未完成') && fnBody.includes('暂存保留'), '失败 ⇒ 保留暂存并记因');
});

await check('G9e auto trigger → 暂存 → --cancel 端到端闭环（活体 server 真 HTTP + 假 HC_BIN）：POST /api/rotate/trigger mode:auto 先 read 抓存草稿（响应 draftStashed:true + .stashed-draft.txt 0o600 + read→keys ctrl+u→send 严格顺序）→ 真 rotate.mjs --cancel 后暂存保留原文且 exit 0', async () => {
  const sc9 = makeScenario('g9e-auto-trigger-cancel', { engine: 'pi', fgArgv: ['pi', '--session', '11111111-2222-3333-4444-555555555555'], readScreen: '> 触发暂存草稿E\n? for shortcuts' });
  const authFile = join(RUN, 'g9e-auth.json');
  const devicesFile = join(RUN, 'g9e-devices.json');
  const driveToken = 's059-g9e-drive-token-abcdef123456';
  const { createHash } = await import('node:crypto');
  writeFileSync(devicesFile, JSON.stringify({ version: 1, devices: [
    { id: 'dev-g9e-1', label: 'G9 Drive', role: 'drive', source: 'codinghub', token_hash: createHash('sha256').update(driveToken).digest('hex'), created_at: '2026-11-28T00:00:00Z' },
  ], revoked: {} }));
  writeFileSync(authFile, '{}');
  writeFileSync(process.env.CODINGHUB_PROJECTS_FILE, JSON.stringify({ version: 3, projects: [{ dir: sc9.proj, mode: 'S', time: '2026-11-28T00:00:00Z' }] }));
  const port = await freePort();
  assert.notEqual(port, 7320, '临时服务端口绝不能是现网 7320');
  const serverEnv = {
    ...isolationEnv(),
    CODINGHUB_NO_LISTEN: undefined, // 活体 server 唯一监听例外（沿 test-stage053 D3 先例）；其余隔离 env 全数保留
    CODINGHUB_AUTH_FILE: authFile,
    CODINGHUB_DEVICES_FILE: devicesFile,
    CODINGHUB_WATCHDOG_INTERVAL_MS: '3600000', // 调度间隔拉长，杜绝测试期间后台 tick 干扰（沿 021 先例）
    INITIALIZER_PORT: String(port),
    INITIALIZER_ALLOWED_ROOTS: RUN,
    HC_BIN: sc9.fakeHc,
  };
  delete serverEnv.CODINGHUB_NO_LISTEN;
  const proc = spawn(process.execPath, [SERVER_MJS], { cwd: RUN, env: serverEnv, stdio: ['ignore', 'pipe', 'pipe'] });
  CHILD_PROCS.add(proc);
  let serverErr = '';
  proc.stderr.on('data', (c) => { serverErr += c.toString(); });
  const STASH_NAME = ptyLock.STASHED_DRAFT_FILENAME;
  const stash9 = join(sc9.proj, 'work', 'handoffs', 'agent', STASH_NAME);
  try {
    const deadline = Date.now() + 15_000;
    let healthy = false;
    while (Date.now() < deadline && !healthy) {
      try { const h = await httpReq(port, { path: '/_portal/health' }); healthy = h.status === 200; } catch { /* retry */ }
      if (!healthy) await sleep(150);
    }
    assert.ok(healthy, `server 应在 15s 内健康（stderr: ${serverErr.slice(0, 240)}）`);
    await sleep(2500); // 等启动期在册项目 watchdog --tick 收尾（假 hc + WATCHDOG_NO_SEND，零外部副作用）
    const r = await httpReq(port, {
      method: 'POST',
      path: '/_init/api/rotate/trigger',
      headers: {
        Cookie: `ch_device=${driveToken}`,
        Host: `127.0.0.1:${port}`,
        Origin: `http://127.0.0.1:${port}`,
        'Sec-Fetch-Site': 'same-origin',
        'Content-Type': 'application/json',
      },
      body: JSON.stringify({ dir: sc9.proj, role: 'agent', mode: 'auto' }),
    });
    assert.equal(r.status, 200, `trigger 应 200（实得 ${r.status}：${r.body.slice(0, 240)}）`);
    const j = JSON.parse(r.body);
    assert.equal(j.ok, true, `响应应 ok:true（实得 ${JSON.stringify(j).slice(0, 240)}）`);
    assert.equal(j.exitCode, 0, `真 rotate.mjs --prepare 应退出 0（实得 ${JSON.stringify(j).slice(0, 240)}）`);
    assert.equal(j.hcTerm, 't1', '响应应回显 hcTerm=t1');
    assert.equal(j.shoutSent, true, `响应应 shoutSent:true（实得 ${JSON.stringify(j).slice(0, 240)}）`);
    assert.equal(j.draftStashed, true, `响应应 draftStashed:true（实得 ${JSON.stringify(j).slice(0, 240)}）`);
    assert.ok(existsSync(stash9), 'auto 喊话应先落盘 work/handoffs/agent/.stashed-draft.txt');
    assert.equal(readText(stash9), '触发暂存草稿E', '暂存内容应等于 read 抓屏抽取的草稿');
    assert.equal(statSync(stash9).mode & 0o777, 0o600, '暂存权限应恰 0o600');
    assert.ok(!r.body.includes('触发暂存草稿E'), 'HTTP 响应零草稿原文');
    const lines = readText(sc9.logPath).split('\n');
    const iRead = lines.findIndex((l) => l.startsWith('read t1 '));
    const iKeys = lines.findIndex((l) => l.startsWith('keys t1 ctrl+u '));
    const iSend = lines.findIndex((l) => l.startsWith('send t1 ts=') && l.includes(':: # 🔄 正在进行会话新生'));
    assert.ok(iRead >= 0 && iKeys >= 0 && iSend >= 0, `假 HC_BIN 应记录 read/keys/send（read@${iRead} keys@${iKeys} send@${iSend}；前 40 行：${lines.slice(0, 40).join(' ⏎ ').slice(0, 400)}）`);
    assert.ok(iRead < iKeys && iKeys < iSend, `严格顺序 read → keys ctrl+u → send（read@行${iRead} keys@行${iKeys} send@行${iSend}）`);
    // ↓ 同一项目真 rotate.mjs --cancel：还回被守卫跳过 ⇒ 暂存保留原文、exit 0
    const rc = rotateCli(['--cancel'], sc9);
    assert.equal(rc.status, 0, `--cancel 应 exit 0（实得 ${rc.status}：stdout=${rc.stdout.slice(0, 240)} stderr=${rc.stderr.slice(0, 200)}）`);
    assert.equal(readJson(sc9.statePath).terminals.t1.labels['codinghub.lifecycle'], undefined, 'cancel 应清除 lifecycle 标签');
    assert.ok(!existsSync(sc9.lockPath), 'cancel 应删除 --prepare 留下的锁');
    assert.ok(existsSync(stash9) && readText(stash9) === '触发暂存草稿E', '触发→暂存→cancel 闭环：暂存保留原文（还回跳过）不丢数据');
    const rlog9 = readText(sc9.rotateLogPath);
    assert.ok(rlog9.includes('PTY 草稿还回未完成') && rlog9.includes('跳过（mock_hc_env）'), 'cancel 路径 rotate.log 应落跳过原因');
    assert.ok(!rlog9.includes('触发暂存草稿E') && !rc.stdout.includes('触发暂存草稿E'), 'cancel 路径日志零草稿原文');
  } finally {
    try { proc.kill('SIGTERM'); } catch { /* 已退 */ }
    await sleep(300);
    try { proc.kill('SIGKILL'); } catch { /* 已退 */ }
    CHILD_PROCS.delete(proc);
  }
});

// ---------------- 收尾：进程收割 + 现网 .sock 零变化 + 零残留 + 汇总横幅 ----------------

const killAllChildren = async () => {
  for (const child of CHILD_PROCS) {
    try { child.kill('SIGTERM'); } catch { /* 已退 */ }
  }
  await sleep(300);
  for (const child of CHILD_PROCS) {
    try { child.kill('SIGKILL'); } catch { /* 已退 */ }
  }
  CHILD_PROCS.clear();
  for (const srv of HTTP_SERVERS) {
    try { srv.close(); } catch { /* 已关 */ }
  }
  HTTP_SERVERS.clear();
};

/** /proc 扫描：cmdline 含隔离目录路径的进程必须为零（本测试与子进程全部收尾后）。 */
const leftoverProcs = () => {
  const hits = [];
  let entries = [];
  try { entries = readdirSync('/proc'); } catch { return hits; }
  for (const d of entries) {
    if (!/^\d+$/.test(d)) continue;
    let cmd = '';
    try { cmd = readFileSync(`/proc/${d}/cmdline`, 'utf8').replace(/\0/g, ' '); } catch { continue; }
    if (cmd.includes(RUN)) hits.push({ pid: d, cmd: cmd.slice(0, 120) });
  }
  return hits;
};

await killAllChildren();
let leftovers = leftoverProcs();
for (let i = 0; i < 20; i++) {
  if (leftovers.length === 0) break;
  await sleep(200);
  leftovers = leftoverProcs();
}
const SOCK_AFTER = sockStat();

const total = passed + failures.length;
let cleaned = false;
try {
  rmSync(RUN, { recursive: true, force: true });
  cleaned = !existsSync(RUN);
} catch {
  console.log(`（提示：隔离目录清理失败，保留现场：${RUN}）`);
}
console.log('');
console.log(`现网 ${basename(REAL_SOCK)} stat 前后对比（只 stat 绝不连接）：before=(${SOCK_BEFORE}) after=(${SOCK_AFTER}) ${SOCK_BEFORE === SOCK_AFTER ? '（零变化 ✓）' : '（变化 ✗）'}`);
console.log(`零残留子进程（/proc 扫描 cmdline 含隔离目录）：${leftovers.length === 0 ? '0 个 ✓' : JSON.stringify(leftovers)}`);
console.log('');
console.log(`SUMMARY passed=${passed} failed=${failures.length} total=${total}`);
let exitCode = 0;
if (SOCK_BEFORE !== SOCK_AFTER) {
  console.log('STAGE_056_SOCK_CHANGED：现网 .sock inode/mtime 发生变化（红线）');
  exitCode = 1;
}
if (leftovers.length > 0) {
  console.log('STAGE_056_LEFTOVER_PROCS：检测到残留测试进程（红线）');
  exitCode = 1;
}
if (failures.length > 0) {
  console.log(`STAGE_056_TESTS_FAILED：失败 ${failures.length} / 共 ${total}`);
  for (const f of failures) console.log(`  ✗ ${f}`);
  exitCode = 1;
} else if (exitCode === 0) {
  console.log(`✓ STAGE_056_TESTS_ALL_GREEN：共 ${total} 项全部通过（9 组实证；隔离 env 全套钉死 mkdtemp；现网 .sock 零变化；零残留子进程；隔离目录${cleaned ? '已清理' : '清理失败保留现场'}）`);
}
process.exit(exitCode);
