#!/usr/bin/env node
/**
 * 阶段 043（I-052 / I-053 / I-050）联合集成单测（契约 S5 · 验收标准 AT3/AT4）：
 * - [1/4] I-052：rotate.mjs herdrNative 慢启动就绪门——fgArgv 命中后 status=starting×3 轮 → idle +
 *         settle（300ms）后才发接棒首句（启动期零抢发，首句时间戳 − 首次 idle get 时间戳 ≥ 250ms）；
 *         status 持续 working 至 ENGINE_WAIT 耗尽 → 手术 exit 7 +「status 未就绪」+ 首句零发送；
 *         无 status 字段的旧 mock hc 向后兼容（pollMs≤50 测试注入保护窗：≤3 次 get 内放行且绝不 settle）
 * - [2/4] I-053：wrapShellResetCommand 前缀逐字（` printf '\033[<u\033[?2004l' && `，恰 2 个真实 ESC，
 *         cmd 前导空格保留）；rotate 手术全程零 `hc keys … ctrl+u`；revive.mjs::sendShellCommandClean
 *         进程内直调假 hc 同样带复位前缀且零 keys
 * - [3/4] I-050：portal.html 静态校验——保留 #rotateLiveBadge（DOM + 双态 CSS）、.stage 内
 *         #rotateStageOverlay 的 DOM 顺序（nav < alertBar < stage < overlay < script）、双主文案逐字、
 *         动效作用域（.rotating 有 / .rotating_blocked 无）、switchTab 与 renderRotateLiveBadge
 *         双路径联动、401/空列表隐藏路径、<script> 提取后 node --check 可解析
 * - [4/4] 隐私红线自检（自身源码零绝对家目录路径硬编码、邮箱仅 example.com 域、无真实凭据值）
 *
 * 隔离红线（沿 I-027 / test-stage021 / test-stage042 头注释）：全程 mkdtemp 隔离目录 + 假 hc
 * （HC_BIN 注入；rotate 手术子进程各自注入状态机假 hc（get/send/keys 全带 Date.now() 时间戳入日志，
 * I-052 实证依赖时间戳）；进程内直调注入 logger-only 假 hc——hc.mjs 在 import 时刻固化
 * CLEAN_ENV.HOME 与 HC_BIN，必须先设 process.env.HOME/HC_BIN 再 import 任何 repo 模块）；
 * 手术子进程全部显式 --project-root 指向临时根；ROTATE_* 时钟与等待全部环境变量注入；收尾
 * sweepLeftovers 全量收割残留进程；绝不触碰宿主机现网 7320 / ~/.agent-panel / 真 hc / ~/.kimi-code。
 */
import assert from 'node:assert/strict';
import { spawnSync } from 'node:child_process';
import {
  chmodSync,
  mkdirSync,
  mkdtempSync,
  readdirSync,
  readFileSync,
  rmSync,
  unlinkSync,
  writeFileSync,
} from 'node:fs';
import { tmpdir } from 'node:os';
import { dirname, join } from 'node:path';
import { fileURLToPath, pathToFileURL } from 'node:url';

const HERE = dirname(fileURLToPath(import.meta.url)); // repo/initializer
const REPO_ROOT = dirname(HERE); // repo/
const SCRIPTS = join(REPO_ROOT, 'scripts');
const ROTATE_MJS = join(SCRIPTS, 'rotate.mjs');
const REVIVE_MJS = join(SCRIPTS, 'revive.mjs');
const PORTAL_HTML = join(REPO_ROOT, 'initializer', 'web', 'portal.html');

const RUN = mkdtempSync(join(tmpdir(), 's043-s5-'));
const HOME_SHARED = join(RUN, 'home-shared');
mkdirSync(HOME_SHARED, { recursive: true });
// 必须先于任何 repo 模块 import：hc.mjs 在 import 时刻固化 CLEAN_ENV.HOME 与 HC_BIN（假 hc 可执行）。
process.env.HOME = HOME_SHARED;
process.env.CODINGHUB_ROTATE_SETTINGS_FILE = join(RUN, 'rotate-settings-inproc.json');
// 进程内直调（sendShellCommandClean）用 logger-only 假 hc；子进程场景各自注入状态机假 hc。
const REVIVE_HC_LOG = join(RUN, 'k5-revive-hc.log');
const REVIVE_FAKE_HC = join(RUN, 'revive-fake-hc.cjs');
writeFileSync(REVIVE_FAKE_HC, [
  '#!' + process.execPath,
  "const fs = require('node:fs');",
  `const LOG = ${JSON.stringify(REVIVE_HC_LOG)};`,
  'const a = process.argv.slice(2);',
  'try { fs.appendFileSync(LOG, a.join(" ") + "\\n"); } catch { /* 尽力而为 */ }',
  '',
].join('\n'));
chmodSync(REVIVE_FAKE_HC, 0o755);
process.env.HC_BIN = REVIVE_FAKE_HC;

const { wrapShellResetCommand } = await import(pathToFileURL(ROTATE_MJS).href);
const { sendShellCommandClean } = await import(pathToFileURL(REVIVE_MJS).href);

// ---------------- 断言骨架（沿 test-stage021 / test-stage042：逐项 PASS，失败不中断） ----------------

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

function runScript(script, args, env, timeout = 120_000) {
  const childEnv = { ...env };
  if (!childEnv.HC_TERMINAL_ID) delete childEnv.HC_TERMINAL_ID; // 无终端 → rotate 身份解析为 human（全权）
  return spawnSync(process.execPath, [script, ...args], {
    encoding: 'utf8',
    timeout,
    env: childEnv,
    cwd: RUN,
  });
}

// ---------------- 进程收割（收尾全量兜底，沿 042 范式） ----------------

function sweepLeftovers() {
  let entries = [];
  try { entries = readdirSync('/proc'); } catch { return; }
  for (const d of entries) {
    if (!/^\d+$/.test(d)) continue;
    let cmd = '';
    try { cmd = readFileSync(join('/proc', d, 'cmdline'), 'utf8').replace(/\0/g, ' ').trim(); } catch { continue; }
    if (!cmd.includes(RUN)) continue;
    if (cmd.includes('rotate.mjs') || cmd.includes('fake-hc')) {
      try { process.kill(Number(d), 'SIGKILL'); } catch { /* 已退 */ }
    }
  }
}

// =====================================================================
console.log('==> [1/4] I-052 rotate.mjs herdrNative 慢启动就绪门（隔离临时项目根 + 状态机假 hc，get/send/keys 全带时间戳）');
// ---------------- 假 hc（状态机 + wx 抢锁串行 + 原子落盘；launch needle 命中后慢启动三态） ----------------

function writeS043FakeHc(dir, name, cfg) {
  const p = join(dir, `${name}-fake-hc.cjs`);
  const code = `#!${process.execPath}
'use strict';
// 阶段 043 集成测试假 hc：状态机 + wx 抢锁串行 + 同目录 tmp+rename 原子落盘。
// I-052 实证依赖：get/send/keys 全部记日志且带 Date.now() 时间戳；launch needle 命中后
// startingLeft = slowStartGets，每 get 递减归零转 idle（stuckStatus 常驻态 / noStatusField
// 完全省略 status 键 = 旧 mock hc 兼容路径）。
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
      cwd: t.cwd || CFG.cwd, agent: '', statusMs: 1000, startingLeft: 0,
      status: CFG.noStatusField ? null : { state: 'idle', msg: '' },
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
  const o = { address: t.address, name: t.name, state: t.state, pid: t.pid, foreground: { pid: t.fgPid, argv: t.fgArgv }, labels: t.labels, cwd: t.cwd, agent: t.agent, status_ms: t.statusMs };
  if (!CFG.noStatusField) o.status = t.status;
  return o;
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
      let stateName = 'idle';
      if (CFG.stuckStatus) stateName = CFG.stuckStatus;
      else if (t.startingLeft > 0) { t.startingLeft -= 1; stateName = CFG.slowStartStatus || 'starting'; }
      else if (CFG.noStatusField) stateName = 'null';
      t.status = CFG.noStatusField ? null : { state: stateName, msg: '' };
      log('get ' + t.name + ' ts=' + Date.now() + ' status=' + stateName);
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
    s.sends.push(text);
    log('send ' + term + ' ts=' + Date.now() + ' :: ' + text.slice(0, 160).replace(/[\\n\\r]/g, '⏎'));
    const tt = s.terminals[term];
    if (tt && !s.fired[term]) {
      const hit = (CFG.launches || []).find((l) => text.indexOf(l.needle) >= 0);
      if (hit) {
        tt.fgPid = hit.pid;
        tt.fgArgv = hit.argv.slice();
        s.fired[term] = 1;
        if (CFG.slowStartGets > 0) tt.startingLeft = CFG.slowStartGets;
      }
    }
  } else if (cmd === 'keys') {
    log('keys ' + args.slice(1).join(' ') + ' ts=' + Date.now());
  } else if (cmd === 'interrupt') {
    if (t) { t.fgPid = t.pid; t.fgArgv = ['/bin/bash']; }
    log('interrupt ' + args[1] + ' ts=' + Date.now());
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

// ---------------- rotate 手术场景脚手架（临时项目根 + roster + 假 hc；跨引擎 claude→kimi） ----------------

const OLD_CLAUDE = '11111111-2222-3333-4444-555555555555';
const NEW_KIMI = 'session_48faf008-3bcb-401e-82bb-c3e902291c64';
const KIMI_LAUNCH = [{ needle: 'kimi', pid: 777020, argv: ['kimi', '--auto', '--model', 'kimi-2.0-turbo', '--session', NEW_KIMI] }];
const PENDING_HANDOFF = [
  '## 目标与精确断点',
  '接棒断点：续跑 043 联调收尾。',
  '## 口头偏好',
  '偏好：测试先行，回报先结论。',
  '## 已改与验证',
  '已改联调测试并通过 node --check。',
  '## 硬护栏',
  '护栏：严禁重启服务，严禁触碰白名单外文件。',
].join('\n');

function makeS043Scenario(name, opts = {}) {
  const {
    engine = 'claude',
    oldId = OLD_CLAUDE,
    fgArgv = ['claude', '--resume', oldId],
    launches = KIMI_LAUNCH,
    embedExtra = {},
    envExtra = {},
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
  const statePath = join(RUN, `${name}-hcstate.json`);
  const logPath = join(RUN, `${name}-hclog.txt`);
  const fakeHc = writeS043FakeHc(RUN, name, {
    statePath,
    logPath,
    embed: { cwd: proj, launches, terminals: { t1: { pid: 888001, fgPid: 999002, fgArgv, labels: {} } }, ...embedExtra },
  });
  const env = {
    HOME: home,
    PATH: process.env.PATH,
    HC_BIN: fakeHc,
    CODINGHUB_ROTATE_SETTINGS_FILE: join(RUN, `${name}-settings.json`),
    ROTATE_POLL_MS: '30',
    ROTATE_STOP_TIMEOUT_MS: '1500',
    ROTATE_ENGINE_WAIT_MS: '8000',
    ROTATE_NEWID_TIMEOUT_MS: '6000',
    ...envExtra,
  };
  return {
    name, proj, home, statePath, logPath, handoffDir, env,
    lockPath: join(handoffDir, '.rotate.lock'),
    rosterPath: join(proj, 'ledger', 'roster.md'),
  };
}

const rotateCli = (args, sc) => runScript(ROTATE_MJS, ['agent', ...args, '--project-root', sc.proj], sc.env);
const tsOf = (line) => Number(/^get t1 ts=(\d+)/.exec(line)?.[1] ?? /^send t1 ts=(\d+)/.exec(line)?.[1] ?? 0);

let k1 = null; // K1 场景产物（sc/state/log 行），供 [2/4] I-053 复用

await check('I1 I-052 慢启动就绪门：launch 后 status=starting 恰 3 轮 → idle + settle 后才发接棒首句（启动期零抢发）', () => {
  const sc = makeS043Scenario('k1-slow-start', {
    embedExtra: { slowStartGets: 3, slowStartStatus: 'starting' },
    envExtra: { ROTATE_READY_SETTLE_MS: '300' },
  });
  const p = rotateCli(['--prepare', '--engine', 'kimi', '--model', 'kimi-2.0-turbo'], sc);
  assert.equal(p.status, 0, `--prepare 应 exit 0（实得 ${p.status}：${p.stderr.slice(0, 300)}）`);
  writeFileSync(join(sc.handoffDir, '.pending-handoff.md'), PENDING_HANDOFF);
  const r = rotateCli(['--exec', '--inline'], sc);
  assert.equal(r.status, 0, `--exec --inline 应 exit 0（实得 ${r.status}：${r.stderr.slice(0, 300)}）`);

  const st = readJson(sc.statePath);
  assert.equal(st.sends.length, 2, `应恰 2 次 send（启动命令 + 接棒首句）：${st.sends.length}`);
  assert.ok(st.sends[0].includes(`'kimi' '--auto'`) && st.sends[0].includes(`'--model' 'kimi-2.0-turbo'`), `第 1 发应为 kimi freshLaunch：${JSON.stringify(st.sends[0].slice(0, 120))}`);
  assert.ok(st.sends[1].includes('[会话新生]'), '第 2 发应为接棒首句');
  assert.equal(st.terminals.t1.labels['agent_panel.agent'], 'kimi', '跨引擎应设新 agent 标签');
  assert.equal(st.terminals.t1.labels['agent_panel.session_id'], NEW_KIMI, '跨引擎应设新 session_id 标签');
  assert.equal(readJson(sc.lockPath).phase, 'awaiting_new', '手术完成应切 awaiting_new');

  const lines = readText(sc.logPath).split('\n').filter(Boolean);
  const iLaunch = lines.findIndex((l) => /^send t1 ts=\d+ :: /.test(l));
  const iSentence = lines.findIndex((l) => /^send t1 ts=\d+ :: \[会话新生\]/.test(l));
  assert.ok(iLaunch >= 0, '日志应有启动命令 send 行');
  assert.ok(iSentence > iLaunch, '接棒首句应在启动命令之后');
  const startingIdx = [];
  let firstIdleIdx = -1;
  for (let i = iLaunch + 1; i < lines.length; i++) {
    const m = /^get t1 ts=\d+ status=([a-z]+)/.exec(lines[i]);
    if (!m) continue;
    if (m[1] === 'starting') startingIdx.push(i);
    else if (m[1] === 'idle' && firstIdleIdx < 0) firstIdleIdx = i;
  }
  assert.equal(startingIdx.length, 3, `starting 应恰 3 轮（实得 ${startingIdx.length}）：\n${lines.filter((l) => l.startsWith('get t1')).join('\n')}`);
  assert.ok(firstIdleIdx > startingIdx[startingIdx.length - 1], '首次 idle get 应晚于最后一个 starting get');
  for (let i = iLaunch + 1; i < firstIdleIdx; i++) {
    assert.ok(!lines[i].startsWith('send '), `starting 阶段零抢发（第 ${i - iLaunch} 行不应为 send）：${lines[i].slice(0, 60)}`);
  }
  const gap = tsOf(lines[iSentence]) - tsOf(lines[firstIdleIdx]);
  assert.ok(gap >= 250, `接棒首句距首次 idle get 应 ≥250ms（settle=300，实得 ${gap}ms）`);
  k1 = { sc, st, lines };
});

await check('I2 I-052 负路径：status 持续 working 至 ENGINE_WAIT 耗尽 → 手术 exit 7 +「status 未就绪」+ 首句零发送', () => {
  const sc = makeS043Scenario('k2-stuck-working', {
    embedExtra: { stuckStatus: 'working' },
    envExtra: { ROTATE_ENGINE_WAIT_MS: '1500' },
  });
  const p = rotateCli(['--prepare', '--engine', 'kimi', '--model', 'kimi-2.0-turbo'], sc);
  assert.equal(p.status, 0, `--prepare 应 exit 0（实得 ${p.status}：${p.stderr.slice(0, 200)}）`);
  writeFileSync(join(sc.handoffDir, '.pending-handoff.md'), PENDING_HANDOFF);
  const r = rotateCli(['--exec', '--inline'], sc);
  assert.equal(r.status, 7, `status 永不就绪应 exit 7（实得 ${r.status}：stdout=${r.stdout.slice(0, 120)} stderr=${r.stderr.slice(0, 200)}）`);
  assert.ok(r.stderr.includes('status 未就绪'), `stderr 应含「status 未就绪」：${r.stderr.slice(0, 200)}`);
  const st = readJson(sc.statePath);
  assert.equal(st.sends.length, 1, `仅启动命令一发，接棒首句零发送（实得 ${st.sends.length}）`);
  assert.ok(!readText(sc.logPath).includes('[会话新生]'), '日志不得出现接棒首句');
  assert.equal(readJson(sc.lockPath).phase, 'switching', '锁应留 switching 交 watchdog 死锁检测');
});

await check('I3 I-052 无 status 字段旧 mock 兼容：pollMs≤50 未显式设保护窗 → ≤3 次 get 内放行且绝不 settle', () => {
  const sc = makeS043Scenario('k3-no-status', {
    embedExtra: { noStatusField: true },
    envExtra: { ROTATE_READY_SETTLE_MS: '5000' }, // 刻意巨大：null 路径若误走 settle 将远超 1500ms 上限
  });
  const p = rotateCli(['--prepare', '--engine', 'kimi', '--model', 'kimi-2.0-turbo'], sc);
  assert.equal(p.status, 0, `--prepare 应 exit 0（实得 ${p.status}：${p.stderr.slice(0, 200)}）`);
  writeFileSync(join(sc.handoffDir, '.pending-handoff.md'), PENDING_HANDOFF);
  const r = rotateCli(['--exec', '--inline'], sc);
  assert.equal(r.status, 0, `无 status 字段应向后兼容放行（实得 ${r.status}：${r.stderr.slice(0, 300)}）`);
  const st = readJson(sc.statePath);
  assert.equal(st.sends.length, 2, `应放行并发出接棒首句（实得 ${st.sends.length}）`);
  assert.ok(st.sends[1].includes('[会话新生]'), '第 2 发应为接棒首句');
  const lines = readText(sc.logPath).split('\n').filter(Boolean);
  const iLaunch = lines.findIndex((l) => /^send t1 ts=\d+ :: /.test(l));
  const iSentence = lines.findIndex((l) => /^send t1 ts=\d+ :: \[会话新生\]/.test(l));
  assert.ok(iLaunch >= 0 && iSentence > iLaunch, '启动命令与接棒首句日志序正确');
  const getsBetween = lines.slice(iLaunch + 1, iSentence).filter((l) => /^get t1 /.test(l));
  assert.ok(getsBetween.length <= 3, `放行前 get 应 ≤3（fgArgv 门 1 + null 保护窗 2，实得 ${getsBetween.length}）`);
  const gap = tsOf(lines[iSentence]) - tsOf(lines[iLaunch]);
  assert.ok(gap < 1500, `null 路径不得触发 settle（ROTATE_READY_SETTLE_MS=5000 未生效，实得 ${gap}ms）`);
});

// =====================================================================
console.log('==> [2/4] I-053 无 ctrl+u 污染 + printf 复位前缀（wrapShellResetCommand 单元 + 手术日志 + revive 直调）');

await check('N1 I-059：wrapShellResetCommand 纯 ASCII 前缀逐字（\\033 + ; 串联）且保留 cmd 前导空格；I1 手术日志零 ctrl+u、启动命令零真实 ESC、接棒首句无前缀', () => {
  assert.ok(k1, '前置 I1 场景应已产出');
  const ARG = '\\033[?1000l\\033[?1002l\\033[?1003l\\033[?1006l\\033[?1004l\\033[?2004l\\033[=0;1u\\033[<99u\\033[>4;0m\\033[?1049l\\033[?25h';
  const PREFIX = ` printf '${ARG}' ; `;
  assert.equal(wrapShellResetCommand('kimi --auto'), `${PREFIX}kimi --auto`, '前缀应逐字');
  assert.equal(wrapShellResetCommand(' kimi --auto'), `${PREFIX} kimi --auto`, 'cmd 前导空格必须保留（防命令进 ~/.bash_history）');
  assert.ok(!/\u001b/.test(PREFIX), '前缀必须零真实 ESC（0x1B，纯 ASCII \\033 交由 bash printf 解释）');
  assert.ok(!PREFIX.includes('&&') && PREFIX.includes("' ; "), '前缀应以 ; 串联（零 &&）');
  const { sc, st } = k1;
  assert.ok(!/keys t1 ctrl\+u/.test(readText(sc.logPath)), '手术全程不得出现 hc keys … ctrl+u（I-053）');
  assert.ok(st.sends[0].startsWith(PREFIX), `启动命令应以 printf 复位前缀开头：${JSON.stringify(st.sends[0].slice(0, 60))}`);
  assert.equal((st.sends[0].match(/\u001b/g) || []).length, 0, '启动命令应零真实 ESC（0x1B）');
  assert.ok(!st.sends[1].includes(PREFIX), '接棒首句为纯文本，不得带复位前缀');
});

await check('N2 I-059 revive.sendShellCommandClean 进程内直调（logger-only 假 hc）：唯一 send 带纯 ASCII 复位前缀 / 零 keys / cmd trimStart', () => {
  const r = sendShellCommandClean('t9', 'echo hi', 10_000);
  assert.equal(r.status, 0, `sendShellCommandClean 应经假 hc exit 0（实得 ${r.status}：${r.err.slice(0, 120)}）`);
  const lines = readText(REVIVE_HC_LOG).split('\n').filter(Boolean);
  assert.equal(lines.length, 1, `应恰一条 hc 调用：${JSON.stringify(lines)}`);
  const ARG = '\\033[?1000l\\033[?1002l\\033[?1003l\\033[?1006l\\033[?1004l\\033[?2004l\\033[=0;1u\\033[<99u\\033[>4;0m\\033[?1049l\\033[?25h';
  assert.ok(lines[0] === `send t9  printf '${ARG}' ;  echo hi`, `send 行应带逐字纯 ASCII 复位前缀：${JSON.stringify(lines[0])}`);
  assert.equal((lines[0].match(/\u001b/g) || []).length, 0, 'revive 发送文本应零真实 ESC（0x1B，\\033 交由 bash printf 解释）');
  assert.ok(!lines[0].includes('&&'), 'revive 发送文本应以 ; 串联（零 &&）');
  assert.ok(!lines.some((l) => l.startsWith('keys ')), 'revive 直调零 hc keys（I-053）');
  const r2 = sendShellCommandClean('t9', '   echo two', 10_000);
  assert.equal(r2.status, 0);
  const lines2 = readText(REVIVE_HC_LOG).split('\n').filter(Boolean);
  assert.equal(lines2.length, 2, '第二次直调应追加一条');
  assert.ok(lines2[1].endsWith(';  echo two'), `cmd 前导空白应被 trimStart：${JSON.stringify(lines2[1])}`);
});

// =====================================================================
console.log('==> [3/4] I-050 portal.html 顶部中央大号悬浮重生牌（静态结构 + 字面 + 联动 + 语法）');

const html = readText(PORTAL_HTML);
const iNav = html.indexOf('<nav>');
const iAlert = html.indexOf('id="alertBar"');
const iStage = html.indexOf('<div class="stage">');
const iOverlay = html.indexOf('id="rotateStageOverlay"');
const iScript = html.lastIndexOf('<script>');

await check('P1 结构：保留 #rotateLiveBadge（DOM + 双态 CSS）/ .stage 内 #rotateStageOverlay / DOM 顺序 nav<alertBar<stage<overlay<script', () => {
  assert.ok(/id="rotateLiveBadge"/.test(html), '#rotateLiveBadge 按钮必须保留');
  assert.ok(/#rotateLiveBadge\s*\{/.test(html) && /#rotateLiveBadge\.rotating_blocked\s*\{/.test(html), '#rotateLiveBadge 双态 CSS 必须保留');
  assert.ok(iNav > 0 && iNav < iAlert && iAlert < iStage && iStage < iOverlay && iOverlay < iScript,
    `DOM 顺序应 nav<alertBar<stage<overlay<script：${JSON.stringify({ iNav, iAlert, iStage, iOverlay, iScript })}`);
  assert.ok(!/\n\s*<\/div>\s*\n\s*<\/div>/.test(html.slice(iStage, iOverlay)), '#rotateStageOverlay 必须仍在 .stage 容器内部');
});

await check('P2 样式：overlay 主规则字面（absolute/居中/z30/pointer-events:none）+ 动效作用域（.rotating 有 / .rotating_blocked 无）', () => {
  const cssStart = html.indexOf('#rotateStageOverlay {');
  assert.ok(cssStart >= 0, '#rotateStageOverlay 主 CSS 规则存在');
  const cssEnd = html.indexOf('}', cssStart);
  const squash = html.slice(cssStart, cssEnd).replace(/\s+/g, '');
  for (const lit of [
    'position:absolute', 'top:14px', 'left:50%', 'transform:translateX(-50%)', 'z-index:30', 'pointer-events:none',
    'width:min(440px,calc(100%-32px))', 'min-height:136px', 'backdrop-filter:blur(10px)',
  ]) {
    assert.ok(squash.includes(lit), `overlay 主规则应含 ${lit}`);
  }
  const rotRule = (html.match(/#rotateStageOverlay\.rotating\s*\{[^}]*\}/) || [''])[0];
  const blkRule = (html.match(/#rotateStageOverlay\.rotating_blocked\s*\{[^}]*\}/) || [''])[0];
  assert.ok(rotRule && /animation:/.test(rotRule) && /border:2px solid/.test(rotRule), '.rotating 应有动效与 2px 边框');
  assert.ok(blkRule && !/animation/.test(blkRule) && /border:2px solid/.test(blkRule), '.rotating_blocked 应无动效（限 #rotateStageOverlay 作用域）');
  assert.ok(/rot-stage-icon[^{]*\{\s*font-size:32px/.test(html), '图标 32px');
  assert.ok(/rot-stage-main\s*\{\s*font-size:17px;\s*font-weight:700/.test(html), '主文案 17px 粗体');
  assert.ok(/rot-stage-sub\s*\{\s*font-size:12px/.test(html), '副行 12px');
});

await check('P3 文案逐字与联动：双主文案 / 副行字段顺序（|| 兜底）/ switchTab 联动 / renderRotateLiveBadge 双路径 / 隐藏路径齐备', () => {
  assert.ok(html.includes('当前会话正在重生中，请等待完成后进行其他操作'), 'rotating 主文案逐字');
  assert.ok(html.includes('当前会话重生已阻塞，请前往项目配置面板介入处理'), 'rotating_blocked 主文案逐字');
  assert.ok(/\$\{mine\.project\} · \$\{mine\.role\} · \$\{mine\.engine[^}]*\} · \$\{mine\.phase/.test(html), '副行字段顺序 project·role·engine·phase（|| 兜底兼容）');
  const switchTab = (html.match(/function switchTab\(name\) \{[\s\S]*?\n\}/) || [''])[0];
  assert.ok(switchTab.includes('renderRotateStageOverlay('), 'switchTab 应联动 renderRotateStageOverlay');
  const render = (html.match(/function renderRotateStageOverlay\(mine\) \{[\s\S]*?\n\}/) || [''])[0];
  assert.ok(render.includes("getElementById('frameOvis')?.classList.contains('on')") && /!\s*ovisOn\s*\|\|\s*!mine/.test(render), '门控：仅 Ovis Tab 且当前选中终端命中新生才显示');
  assert.ok(render.includes("display = 'none'") && render.includes("className = ''") && render.includes("display = 'flex'"), '隐藏/显示路径齐备（display none/flex + className 清空）');
  const liveBadge = (html.match(/function renderRotateLiveBadge\(\) \{[\s\S]*?\n\}/) || [''])[0];
  assert.ok((liveBadge.match(/renderRotateStageOverlay\(/g) || []).length >= 2, 'renderRotateLiveBadge 应在空列表早退与主路径都联动悬浮牌');
  assert.ok(/hideRotateBadge\(\);\s*\n\s*renderRotateStageOverlay\(null\)/.test(html), '401/空列表路径应显式隐藏悬浮牌');
});

await check('P4 <script> 可解析：提取最后一个 <script> 写临时文件后 node --check 通过', () => {
  const scripts = [...html.matchAll(/<script>([\s\S]*?)<\/script>/g)].map((m) => m[1]);
  const js = scripts.at(-1) || '';
  assert.ok(js.length > 0, `应存在 <script> 块（实得 ${scripts.length} 个）`);
  const tmp = join(tmpdir(), `s043-s5-portal-${process.pid}.js`);
  try {
    writeFileSync(tmp, js);
    const r = spawnSync(process.execPath, ['--check', tmp], { encoding: 'utf8' });
    assert.equal(r.status, 0, `node --check 应通过：${(r.stderr || '').slice(0, 300)}`);
  } finally {
    try { unlinkSync(tmp); } catch { /* 已删 */ }
  }
});

// =====================================================================
console.log('==> [4/4] 隐私红线自检');

await check('Z1 隐私红线自检：本测试源码零绝对家目录路径硬编码 / 邮箱仅 example.com 域 / 无真实凭据值', () => {
  const self = readText(fileURLToPath(import.meta.url));
  const homeNeedle = `/home/${'alex'}`; // 运行时拼 needle，避免本文件自身字面出现该绝对路径
  assert.ok(!self.includes(homeNeedle), '严禁家目录绝对路径硬编码（一律 mkdtemp + HOME 注入）');
  const emails = self.match(/[A-Za-z0-9._%+-]+@[A-Za-z0-9.-]+\.[A-Za-z]{2,}/g) ?? [];
  for (const e of emails) assert.ok(e.endsWith('example.com'), `夹具邮箱仅允许 example.com 域（实得 ${e}）`);
  assert.ok(!self.includes('ANTHROPIC_API_KEY=' + 'sk-'), '不得内嵌真实凭据值');
});

// ---------------- 收尾：全量进程收割 + 汇总横幅 ----------------

sweepLeftovers();
await sleep(200);
sweepLeftovers();

const total = passed + failures.length;
console.log('');
if (failures.length > 0) {
  console.log(`STAGE_043_TESTS_FAILED：失败 ${failures.length} / 共 ${total}`);
  for (const f of failures) console.log(`  ✗ ${f}`);
  try { rmSync(RUN, { recursive: true, force: true }); } catch { console.log(`（失败现场保留：${RUN}）`); }
  process.exit(1);
}
try {
  rmSync(RUN, { recursive: true, force: true });
} catch {
  console.log(`（提示：运行目录清理失败，保留现场：${RUN}）`);
}
console.log(`✓ STAGE_043_TESTS_ALL_GREEN：共 ${total} 项全部通过（隔离目录 ${RUN} 已清理，零残留进程）`);
