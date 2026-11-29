#!/usr/bin/env node
/**
 * 阶段 045（I-059 / I-060 / I-057 / I-058）集成单测（契约 S5 · T165 · 验收标准 AT5）：
 * - [A 组·I-059 脚本层] SHELL_PTY_RESET_SEQ 11 项复位 token（鼠标/焦点/bracketed paste/Kitty
 *   keyboard/modifyOtherKeys/备屏/光标）齐备；wrapShellResetCommand 纯 ASCII（零裸 0x1B，\\033 交由
 *   bash 内 printf 解释）、`;` 串联（零 &&）、前导空格保留；resetShellPty 经 deps.writePty /
 *   deps.signalPid 注入实证「向 PTY 直写完整复位序列 + SIGINT 丢弃 readline 脏行」序列（临时文件模拟
 *   PTY 逐字比对）、守门（pid≤1 / NaN / 自身进程零调用）、ROTATE_DISABLE_PTY_WRITE=1 只禁写、
 *   HC_BIN 置位默认路径零副作用；revive.sendShellCommandClean(shellPid) 同样零 hc keys 且带新前缀
 * - [B 组·I-060 手术期自救] CLI 子进程驱动 rotate.mjs --prepare/--exec --inline + 状态机假 hc
 *   （范本 test-stage043 I1–I3）：B1 首次拉新卡空闲 shell、第 2 次 send 才翻前台 → 二次 PTY 复位重试
 *   成功切 awaiting_new；B2 两次拉新均卡空闲 shell → 默认 defaultRollbackViaRevive（真实 revive.mjs
 *   子进程）回滚复活原会话：exit 7 + rolledBack 告警逐字、清 .rotate.lock 与 lifecycle 标签、
 *   LATEST.md/archive/ 保留、手术期 send 恰 2 发零首句、假 hc 日志可见 revive 复活 send（壳夹具
 *   status=null——revive needsHeal 对 live 空闲壳依赖 status===null 才触发 heal，S1 叶夹具语义提示）；
 *   B3 回滚亦失败（旧原生 id 不可达）→ 兜底写 blocked:true 锁 + codinghub.lifecycle=rotating_blocked；
 *   B4 status_not_ready（新引擎前台运行仅 status 卡 working）→ 零重发、零回滚（I-052 不变式）
 * - [C 组·I-057/I-058 契约校验] vendorRegistry.ts：kimi 无 payg-cn/payg-global、6 个官方 Coding
 *   Plan 短 ID 元数据数值、coding-cn/coding-global 区段零 kimi-k3 前缀、KIMI_COMPAT/DEEPSEEK_COMPAT
 *   导出、OpenCode Go 的 KIMI_K31_PRO_META 副本未受损；ModelCapabilitiesEditor.tsx 三 preset 同源
 *   引用、三态 <option value="">跟随默认</option>、中文引导与「高级兼容开关（仅排障用）」；
 *   types/api.ts::PiModelCompat 含 requiresReasoningContentOnAssistantMessages
 * - [Z1] 隐私红线自检（自身源码零绝对家目录路径硬编码、邮箱仅 example.com 域、无真实凭据值）
 *
 * 隔离红线（沿 test-stage021 / test-stage042 / test-stage043 头注释）：全程 mkdtemp 隔离目录 + 假 hc
 * （HC_BIN 注入；进程内 import 任何 repo 模块前先设 process.env.HOME/HC_BIN——hc.mjs 在 import 时刻
 * 固化 CLEAN_ENV.HOME 与 HC_BIN；B 组 CLI 子进程各自注入独立状态机假 hc）；手术子进程全部显式
 * --project-root 指向临时根；ROTATE_* 时钟与等待全部环境变量注入；resetShellPty 实证只经
 * deps.writePty/deps.signalPid 注入（HC_BIN 置位时默认路径零 /proc 写、零信号）；收尾
 * sweepLeftovers 全量收割残留进程；绝不触碰宿主机现网 7320 / ~/.agent-panel / ~/.kimi-code / ~/.pi /
 * 真 hc；绝不向真实 pid 发信号。
 */
import assert from 'node:assert/strict';
import { spawnSync } from 'node:child_process';
import {
  appendFileSync,
  chmodSync,
  existsSync,
  mkdirSync,
  mkdtempSync,
  readdirSync,
  readFileSync,
  rmSync,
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
const VENDOR_REGISTRY_TS = join(REPO_ROOT, 'agent-panel', 'web', 'src', 'constants', 'vendorRegistry.ts');
const MODEL_CAPS_TSX = join(REPO_ROOT, 'agent-panel', 'web', 'src', 'components', 'modals', 'ModelCapabilitiesEditor.tsx');
const TYPES_API_TS = join(REPO_ROOT, 'agent-panel', 'web', 'src', 'types', 'api.ts');

const RUN = mkdtempSync(join(tmpdir(), 's045-s5-'));
const HOME_SHARED = join(RUN, 'home-shared');
mkdirSync(HOME_SHARED, { recursive: true });
// 必须先于任何 repo 模块 import：hc.mjs 在 import 时刻固化 CLEAN_ENV.HOME 与 HC_BIN（假 hc 可执行）。
process.env.HOME = HOME_SHARED;
process.env.CODINGHUB_ROTATE_SETTINGS_FILE = join(RUN, 'rotate-settings-inproc.json');
// 进程内直调（sendShellCommandClean）用 logger-only 假 hc；B 组子进程场景各自注入状态机假 hc。
const INPROC_HC_LOG = join(RUN, 'inproc-hc.log');
const INPROC_FAKE_HC = join(RUN, 'inproc-fake-hc.cjs');
writeFileSync(INPROC_FAKE_HC, [
  `#!${process.execPath}`,
  "const fs = require('node:fs');",
  `const LOG = ${JSON.stringify(INPROC_HC_LOG)};`,
  'const a = process.argv.slice(2);',
  'try { fs.appendFileSync(LOG, a.join(" ") + "\\n"); } catch { /* 尽力而为 */ }',
  '',
].join('\n'));
chmodSync(INPROC_FAKE_HC, 0o755);
process.env.HC_BIN = INPROC_FAKE_HC;

const { SHELL_PTY_RESET_SEQ, SHELL_RESET_PRINTF_ARG, wrapShellResetCommand, resetShellPty } = await import(
  pathToFileURL(ROTATE_MJS).href
);
const { sendShellCommandClean } = await import(pathToFileURL(REVIVE_MJS).href);

// ---------------- 断言骨架（沿 test-stage021 / test-stage042 / test-stage043：逐项 PASS，失败不中断） ----------------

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

// ---------------- 进程收割（收尾全量兜底，沿 043 范式） ----------------

function sweepLeftovers() {
  let entries = [];
  try { entries = readdirSync('/proc'); } catch { return; }
  for (const d of entries) {
    if (!/^\d+$/.test(d)) continue;
    let cmd = '';
    try { cmd = readFileSync(join('/proc', d, 'cmdline'), 'utf8').replace(/\0/g, ' ').trim(); } catch { continue; }
    if (!cmd.includes(RUN)) continue;
    if (cmd.includes('rotate.mjs') || cmd.includes('revive.mjs') || cmd.includes('fake-hc')) {
      try { process.kill(Number(d), 'SIGKILL'); } catch { /* 已退 */ }
    }
  }
}

// =====================================================================
console.log('==> [A 组] I-059 脚本层：复位序列契约 / wrapShellResetCommand 纯 ASCII / resetShellPty 注入实证 / sendShellCommandClean');

const RESET_TOKENS = ['?1000l', '?1002l', '?1003l', '?1006l', '?1004l', '?2004l', '=0;1u', '<99u', '>4;0m', '?1049l', '?25h'];
const PRINTF_ARG_LIT = '\\033[?1000l\\033[?1002l\\033[?1003l\\033[?1006l\\033[?1004l\\033[?2004l\\033[=0;1u\\033[<99u\\033[>4;0m\\033[?1049l\\033[?25h';
const RESET_PREFIX_LIT = ` printf '${PRINTF_ARG_LIT}' ; `;

await check('A1 I-059 复位序列契约：SHELL_PTY_RESET_SEQ 11 项复位 token 齐备且恰 11 个真实 ESC；SHELL_RESET_PRINTF_ARG 同构 \\033 四字符形态（零裸 ESC）', () => {
  for (const tok of RESET_TOKENS) assert.ok(SHELL_PTY_RESET_SEQ.includes(tok), `SHELL_PTY_RESET_SEQ 应含复位 token ${tok}`);
  assert.equal((SHELL_PTY_RESET_SEQ.match(/\u001b/g) || []).length, 11, `真实 ESC 应恰 11 个（实得 ${(SHELL_PTY_RESET_SEQ.match(/\u001b/g) || []).length}）`);
  for (const tok of RESET_TOKENS) assert.ok(SHELL_RESET_PRINTF_ARG.includes(tok), `SHELL_RESET_PRINTF_ARG 应含复位 token ${tok}`);
  assert.equal((SHELL_RESET_PRINTF_ARG.match(/\u001b/g) || []).length, 0, 'SHELL_RESET_PRINTF_ARG 必须零真实 ESC（纯 ASCII）');
  assert.ok(SHELL_RESET_PRINTF_ARG.startsWith(PrintfArgHead()), 'SHELL_RESET_PRINTF_ARG 应以 \\033[?1000l 开头（printf 形参形态）');
  function PrintfArgHead() { return '\\033[?1000l'; }
});

await check('A2 I-059 wrapShellResetCommand：前缀逐字（printf 形参 + ; 串联）/ 零裸 ESC / 零 && / cmd 前导空格保留', () => {
  assert.equal(wrapShellResetCommand('kimi --auto'), `${RESET_PREFIX_LIT}kimi --auto`, '前缀应逐字');
  assert.equal(wrapShellResetCommand(' echo hi'), `${RESET_PREFIX_LIT} echo hi`, 'cmd 前导空格必须保留（防命令进 ~/.bash_history）');
  const w = wrapShellResetCommand(' echo hi');
  assert.equal((w.match(/\u001b/g) || []).length, 0, '发送文本必须零真实 ESC（0x1B，纯 ASCII \\033 交由 bash 内 printf 解释）');
  assert.ok(!w.includes('&&'), '发送文本应以 ; 串联（零 &&，复位失败也不阻断启动）');
  assert.ok(w.includes("' ; "), "应含 `' ; ` 串联字面");
  assert.ok(w.startsWith(' printf '), '发送文本应以空格 + printf 开头（前导空格防进 ~/.bash_history）');
});

await check('A3 I-059 resetShellPty 注入实证：writePty(424242, 完整 SHELL_PTY_RESET_SEQ)（临时文件逐字比对）→ signalPid(424242, SIGINT) → sleep(0)（ptySettleMs 注入 0）', () => {
  const ptyFile = join(RUN, 'pty-sim.bin');
  const calls = [];
  const deps = {
    writePty: (pid, seq) => { calls.push(['write', pid, seq]); appendFileSync(ptyFile, seq, 'utf8'); },
    signalPid: (pid, sig) => calls.push(['signal', pid, sig]),
    sleep: (ms) => calls.push(['sleep', ms]),
    ptySettleMs: () => 0,
  };
  resetShellPty(424242, deps);
  assert.ok(existsSync(ptyFile), '注入 writePty 应已落临时文件（模拟 PTY slave）');
  assert.equal(readText(ptyFile), SHELL_PTY_RESET_SEQ, '临时文件应收到逐字完整 SHELL_PTY_RESET_SEQ');
  assert.deepEqual(
    calls,
    [['write', 424242, SHELL_PTY_RESET_SEQ], ['signal', 424242, 'SIGINT'], ['sleep', 0]],
    `注入调用序列应为 write→SIGINT→sleep(0)：${JSON.stringify(calls.map((c) => [c[0], c[1], c[0] === 'write' ? `<seq ${c[2].length}B>` : c[2]]))}`
  );
});

await check('A4 I-059 守门：pid 1 / 0 / NaN / 自身进程 → 注入 writePty/signalPid 零调用（绝不误伤非 shell 真实进程）', () => {
  const calls = [];
  const deps = {
    writePty: (pid, _seq) => calls.push(['write', pid]),
    signalPid: (pid, sig) => calls.push(['signal', pid, sig]),
    sleep: () => calls.push(['sleep']),
    ptySettleMs: () => 0,
  };
  for (const bad of [1, 0, NaN, process.pid]) resetShellPty(bad, deps);
  assert.deepEqual(calls, [], `守门 pid 应零调用：${JSON.stringify(calls)}`);
});

await check('A5 I-059 ROTATE_DISABLE_PTY_WRITE=1：注入 writePty 不被调用、signalPid 仍被调用（只禁写、不禁 SIGINT）', () => {
  const calls = [];
  const deps = {
    writePty: (pid, _seq) => calls.push(['write', pid]),
    signalPid: (pid, sig) => calls.push(['signal', pid, sig]),
    sleep: () => calls.push(['sleep']),
    ptySettleMs: () => 0,
  };
  process.env.ROTATE_DISABLE_PTY_WRITE = '1';
  try {
    resetShellPty(424242, deps);
  } finally {
    delete process.env.ROTATE_DISABLE_PTY_WRITE;
  }
  assert.deepEqual(calls.filter((c) => c[0] === 'write'), [], '禁写标志下注入 writePty 不得被调用');
  assert.deepEqual(calls.filter((c) => c[0] === 'signal'), [['signal', 424242, 'SIGINT']], '禁写标志下 signalPid 仍应被调用');
});

await check('A6 I-059 HC_BIN 置位默认路径零副作用：不存在高 pid + 默认 deps 直调不抛错、注入 sleep 零调用（零 /proc 写、零信号）', () => {
  assert.ok(process.env.HC_BIN, '本测试环境 HC_BIN 应已置位（默认路径整体跳过的前置）');
  assert.doesNotThrow(() => resetShellPty(2_147_483_000), '默认 deps 直调不存在高 pid 不应抛错');
  const sleeps = [];
  assert.doesNotThrow(() => resetShellPty(2_147_483_000, { sleep: (ms) => sleeps.push(ms) }), '部分注入 deps 直调不应抛错');
  assert.deepEqual(sleeps, [], 'HC_BIN 置位下 acted=false，注入 sleep 不应被调用（零副作用证明）');
});

await check('A7 I-059 revive.sendShellCommandClean（shellPid=424242 走默认路径，HC_BIN 下零副作用）：唯一 send 逐字前缀 / 零 keys / 零裸 ESC / trimStart', () => {
  const r = sendShellCommandClean('t9', 'echo hi', 10_000, { shellPid: 424242 });
  assert.equal(r.status, 0, `sendShellCommandClean 应经假 hc exit 0（实得 ${r.status}：${r.err.slice(0, 120)}）`);
  const lines = readText(INPROC_HC_LOG).split('\n').filter(Boolean);
  assert.equal(lines.length, 1, `应恰一条 hc 调用（shellPid 复位在 HC_BIN 下零 hc 副作用）：${JSON.stringify(lines)}`);
  assert.ok(lines[0] === `send t9  printf '${PRINTF_ARG_LIT}' ;  echo hi`, `send 行应带逐字纯 ASCII 复位前缀：${JSON.stringify(lines[0])}`);
  assert.equal((lines[0].match(/\u001b/g) || []).length, 0, 'revive 发送文本应零真实 ESC（0x1B）');
  assert.ok(!lines.some((l) => l.startsWith('keys ')), 'revive 直调零 hc keys（I-053→I-059：彻底取代 ctrl+u 清残余草稿）');
  const r2 = sendShellCommandClean('t9', '   echo two', 10_000, { shellPid: 424242 });
  assert.equal(r2.status, 0);
  const lines2 = readText(INPROC_HC_LOG).split('\n').filter(Boolean);
  assert.equal(lines2.length, 2, '第二次直调应追加一条');
  assert.ok(lines2[1].endsWith(';  echo two'), `cmd 前导空白应被 trimStart：${JSON.stringify(lines2[1])}`);
});

// =====================================================================
console.log('==> [B 组] I-060 手术期自救：CLI 子进程驱动 rotate.mjs --prepare/--exec --inline + 状态机假 hc（范本 test-stage043 I1–I3）');
// ---------------- 假 hc（状态机 + wx 抢锁串行 + 原子落盘；launch needle 命中计数 hit:N 第 N 次才翻前台） ----------------

function writeS045FakeHc(dir, name, cfg) {
  const p = join(dir, `${name}-fake-hc.cjs`);
  const code = `#!${process.execPath}
'use strict';
// 阶段 045 集成测试假 hc：状态机 + wx 抢锁串行 + 同目录 tmp+rename 原子落盘（范本 test-stage043）。
// B 组实证依赖：get/send/label/interrupt 全记日志且带 Date.now() 时间戳；launches/reviveLaunches
// needle 命中计数（hit:N 表示第 N 次含 needle 的 send 才翻前台，默认 1）；statusNull 场景空闲壳
// status=null（revive needsHeal 对 live 空闲壳依赖 status===null 才触发 heal——S1 叶夹具语义提示）；
// stuckStatus 场景翻前台后 status 常驻该值（I-052 status_not_ready 路径）。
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
  const s = { terminals: {}, fired: {}, hits: {}, sends: [] };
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
      if (!s.fired[t.name]) t.status = CFG.statusNull ? null : { state: 'idle', msg: '' };
      else if (CFG.stuckStatus) t.status = { state: CFG.stuckStatus, msg: '' };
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

// ---------------- rotate 手术场景脚手架（临时项目根 + roster + 假 hc；跨引擎 claude→kimi，同 t043 I1–I3） ----------------

const OLD_CLAUDE = '11111111-2222-3333-4444-555555555555';
const NEW_KIMI = 'session_48faf008-3bcb-401e-82bb-c3e902291c64';
const KIMI_LAUNCH_ARGV = ['kimi', '--auto', '--model', 'kimi-2.0-turbo', '--session', NEW_KIMI];
const CLAUDE_RESUME_ARGV = ['claude', '--dangerously-skip-permissions', '--resume', OLD_CLAUDE];
const PENDING_HANDOFF = [
  '## 目标与精确断点',
  '接棒断点：续跑 045 集成回归收尾。',
  '## 口头偏好',
  '偏好：测试先行，回报先结论。',
  '## 已改与验证',
  '已改联调测试并通过 node --check。',
  '## 硬护栏',
  '护栏：严禁重启服务，严禁触碰白名单外文件。',
].join('\n');

function makeS045Scenario(name, opts = {}) {
  const {
    engine = 'claude',
    oldId = OLD_CLAUDE,
    fgArgv = ['claude', '--resume', oldId],
    launches = [],
    reviveLaunches = [],
    statusNull = false,
    stuckStatus = null,
    labels = { 'ovis.tab': 'agent', 'ovis.workspace': 'proj' }, // ovis 标签使壳对 revive 壳扫描（corpse）可见
    withNativeFile = true, // B2 依赖：<home>/.claude/projects/<proj>/<oldId>.jsonl 使 revive nativeFileExists 命中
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
  if (withNativeFile) {
    // revive nativeFileExists(claudeJson) 夹具：expandTilde 落在场景 HOME（绝不在真实家目录）
    const pdir = join(home, '.claude', 'projects', 'proj');
    mkdirSync(pdir, { recursive: true });
    writeFileSync(join(pdir, `${oldId}.jsonl`), `${JSON.stringify({ type: 'user', message: { role: 'user', content: '断点续跑' }, sessionId: oldId, cwd: proj, timestamp: '2026-01-01T00:00:00.000Z' })}\n`);
  }
  const statePath = join(RUN, `${name}-hcstate.json`);
  const logPath = join(RUN, `${name}-hclog.txt`);
  const fakeHc = writeS045FakeHc(RUN, name, {
    statePath,
    logPath,
    embed: {
      cwd: proj,
      launches,
      reviveLaunches,
      statusNull,
      stuckStatus,
      terminals: { t1: { pid: 888001, fgPid: 999002, fgArgv, labels } },
    },
  });
  const env = {
    HOME: home,
    PATH: process.env.PATH,
    HC_BIN: fakeHc,
    CODINGHUB_ROTATE_SETTINGS_FILE: join(RUN, `${name}-settings.json`),
    ROTATE_POLL_MS: '30',
    ROTATE_STOP_TIMEOUT_MS: '1500',
    ROTATE_ENGINE_WAIT_MS: '1200',
    ROTATE_NEWID_TIMEOUT_MS: '6000',
    ...envExtra,
  };
  return {
    name, proj, home, statePath, logPath, handoffDir, env,
    lockPath: join(handoffDir, '.rotate.lock'),
    latestPath: join(handoffDir, 'LATEST.md'),
    archiveDir: join(handoffDir, 'archive'),
    rosterPath: join(proj, 'ledger', 'roster.md'),
  };
}

const rotateCli = (args, sc) => runScript(ROTATE_MJS, ['agent', ...args, '--project-root', sc.proj], sc.env);
const resetPrefixRe = /^ printf '\\033\[/;

await check('B1 I-060 二次 PTY 复位重试成功：首次拉新卡空闲 shell（第 2 次含 needle 的 send 才翻前台）→ 自动重试 1 次后成功切新且 awaiting_new（send 恰 3 发 = 启动×2 + 首句×1）', () => {
  const sc = makeS045Scenario('b1-retry-success', {
    launches: [{ needle: 'kimi', hit: 2, pid: 777020, argv: KIMI_LAUNCH_ARGV }],
    statusNull: true, // C031：I-065 重试门要求空闲壳 status=null（与 B2/B3 夹具对齐）
    envExtra: { ROTATE_ENGINE_WAIT_MS: '1000', ROTATE_READY_SETTLE_MS: '50' },
  });
  const p = rotateCli(['--prepare', '--engine', 'kimi', '--model', 'kimi-2.0-turbo'], sc);
  assert.equal(p.status, 0, `--prepare 应 exit 0（实得 ${p.status}：${p.stderr.slice(0, 300)}）`);
  writeFileSync(join(sc.handoffDir, '.pending-handoff.md'), PENDING_HANDOFF);
  const r = rotateCli(['--exec', '--inline'], sc);
  assert.equal(r.status, 0, `--exec --inline 应 exit 0（实得 ${r.status}：stdout=${r.stdout.slice(0, 200)} stderr=${r.stderr.slice(0, 300)}）`);
  assert.ok(r.stdout.includes('二次 PTY 复位重试'), `stdout 应含「二次 PTY 复位重试」自救日志：${r.stdout.slice(0, 300)}`);
  const st = readJson(sc.statePath);
  assert.equal(st.sends.length, 3, `应恰 3 次 send（启动×2 + 首句×1）：${st.sends.length}`);
  assert.ok(resetPrefixRe.test(st.sends[0]) && st.sends[0].includes("'kimi' '--auto'"), `第 1 发应为带复位前缀的 kimi freshLaunch：${JSON.stringify(st.sends[0].slice(0, 90))}`);
  assert.ok(resetPrefixRe.test(st.sends[1]) && st.sends[1].includes("'kimi' '--auto'"), `第 2 发（重试）同样应带复位前缀：${JSON.stringify(st.sends[1].slice(0, 90))}`);
  assert.ok(st.sends[2].includes('[会话新生]'), '第 3 发应为接棒首句');
  const lines = readText(sc.logPath).split('\n').filter(Boolean);
  assert.equal(lines.filter((l) => /^fire t1 needle=kimi hitNo=2 /.test(l)).length, 1, '日志应恰一条「第 2 次命中才翻前台」fire 记录（重试语义实证）');
  assert.equal(lines.filter((l) => l.includes('hitNo=1 ')).length, 0, '首次含 needle 的 send 不得翻前台');
  assert.equal(readJson(sc.lockPath).phase, 'awaiting_new', '重试成功应切 awaiting_new');
  assert.equal(st.terminals.t1.labels['agent_panel.agent'], 'kimi', '跨引擎应设新 agent 标签');
  assert.equal(st.terminals.t1.labels['agent_panel.session_id'], NEW_KIMI, '跨引擎应设新 session_id 标签');
});

await check('B2 I-060 保底回滚成功（默认 revive 路径，壳 status:null）：两次拉新均卡空闲 shell → 保留 LATEST/archive、清锁与 rotating 标签、自动复活原会话、exit 7 + rolledBack 告警、手术期 send 恰 2 发零首句、假 hc 日志可见 revive 复活 send', () => {
  const sc = makeS045Scenario('b2-rollback-success', {
    statusNull: true, // S1 夹具语义：live 空闲壳须 status=null 才触发 revive needsHeal heal（配 idle 会伪影成 no-op 回滚）
    reviveLaunches: [{ needle: '--resume', hit: 1, pid: 777030, argv: CLAUDE_RESUME_ARGV }],
  });
  const p = rotateCli(['--prepare', '--engine', 'kimi', '--model', 'kimi-2.0-turbo'], sc);
  assert.equal(p.status, 0, `--prepare 应 exit 0（实得 ${p.status}：${p.stderr.slice(0, 300)}）`);
  writeFileSync(join(sc.handoffDir, '.pending-handoff.md'), PENDING_HANDOFF);
  const r = rotateCli(['--exec', '--inline'], sc);
  assert.equal(r.status, 7, `回滚成功手术仍应 exit 7（实得 ${r.status}：stdout=${r.stdout.slice(0, 200)} stderr=${r.stderr.slice(0, 300)}）`);
  assert.ok(r.stderr.includes('已自动回滚复活原会话'), `stderr 应含逐字告警「已自动回滚复活原会话」：${r.stderr.slice(0, 300)}`);
  assert.ok(!existsSync(sc.lockPath), '回滚成功应清除 .rotate.lock');
  const st = readJson(sc.statePath);
  assert.equal(st.terminals.t1.labels['codinghub.lifecycle'], undefined, '回滚成功应清除 codinghub.lifecycle= 标签');
  assert.ok(existsSync(sc.latestPath), 'LATEST.md 应保留');
  const archived = existsSync(sc.archiveDir) ? readdirSync(sc.archiveDir).filter((f) => f.endsWith('.md')) : [];
  assert.ok(archived.length >= 1, `archive/ 应保留归档快照：${JSON.stringify(archived)}`);
  assert.equal(st.sends.length, 3, `应恰 3 次 send（手术期启动×2 + revive 复活×1）：${st.sends.length}`);
  assert.ok(resetPrefixRe.test(st.sends[0]) && st.sends[0].includes("'kimi' '--auto'"), `第 1 发应为 kimi freshLaunch：${JSON.stringify(st.sends[0].slice(0, 90))}`);
  assert.ok(resetPrefixRe.test(st.sends[1]) && st.sends[1].includes("'kimi' '--auto'"), `第 2 发为二次复位重试：${JSON.stringify(st.sends[1].slice(0, 90))}`);
  assert.ok(st.sends[2].includes('--resume') && st.sends[2].includes(OLD_CLAUDE) && resetPrefixRe.test(st.sends[2]), `第 3 发应为 revive 复活 send（resume 原会话 + 复位前缀）：${JSON.stringify(st.sends[2].slice(0, 110))}`);
  assert.ok(!st.sends.some((s) => s.includes('[会话新生]')), '手术失败回滚路径零接棒首句');
  const lines = readText(sc.logPath).split('\n').filter(Boolean);
  assert.ok(lines.some((l) => l.startsWith('send ') && l.includes('claude')), '假 hc 日志应可见 revive 的复活 send（resume 行含 claude 引擎）');
  assert.ok(lines.some((l) => /^fire t1 needle=--resume hitNo=1 /.test(l)), 'revive 复活 send 应命中 --resume needle 并翻前台（healed 复活实证）');
  assert.ok(readText(sc.rosterPath).includes(`| agent | claude | t1 | ${OLD_CLAUDE}`), '回滚成功后 roster 应保持原引擎与原会话 id');
});

await check('B3 I-060 回滚亦失败兜底：旧原生 id 不可达（盘上无原生会话文件）→ exit 7 +「自动回滚亦失败」+ blocked:true 锁（phase=switching）+ rotating_blocked 标签（不破 D-014）', () => {
  const sc = makeS045Scenario('b3-rollback-fail', {
    statusNull: true,
    withNativeFile: false, // revive nativeFileExists 不命中 → broken → 回滚失败
  });
  const p = rotateCli(['--prepare', '--engine', 'kimi', '--model', 'kimi-2.0-turbo'], sc);
  assert.equal(p.status, 0, `--prepare 应 exit 0（实得 ${p.status}：${p.stderr.slice(0, 300)}）`);
  writeFileSync(join(sc.handoffDir, '.pending-handoff.md'), PENDING_HANDOFF);
  const r = rotateCli(['--exec', '--inline'], sc);
  assert.equal(r.status, 7, `回滚失败应 exit 7（实得 ${r.status}：stdout=${r.stdout.slice(0, 200)} stderr=${r.stderr.slice(0, 300)}）`);
  assert.ok(r.stderr.includes('自动回滚亦失败'), `stderr 应含「自动回滚亦失败」：${r.stderr.slice(0, 400)}`);
  const lock = readJson(sc.lockPath);
  assert.equal(lock.phase, 'switching', '兜底锁应 phase=switching');
  assert.equal(lock.blocked, true, '兜底锁应 blocked:true（交 D-014 人工介入）');
  const st = readJson(sc.statePath);
  assert.equal(st.terminals.t1.labels['codinghub.lifecycle'], 'rotating_blocked', '兜底应贴 codinghub.lifecycle=rotating_blocked');
  assert.equal(st.sends.length, 2, `应恰 2 次 send（启动×2，revive broken 不发复活行）：${st.sends.length}`);
  assert.ok(!st.sends.some((s) => s.includes('--resume')), '回滚失败路径不得出现 revive 复活 send（state 全文判据）');
  assert.ok(!st.sends.some((s) => s.includes('[会话新生]')), '零接棒首句');
});

await check('B4 I-060/I-052 status_not_ready 不变式：新引擎已前台运行仅 status 卡 working → exit 7、send 恰 1 发零重发、锁留 switching 无 blocked、标签仍 rotating、零回滚痕迹', () => {
  const sc = makeS045Scenario('b4-status-not-ready', {
    launches: [{ needle: 'kimi', hit: 1, pid: 777020, argv: KIMI_LAUNCH_ARGV }],
    stuckStatus: 'working',
    envExtra: { ROTATE_ENGINE_WAIT_MS: '1500' },
  });
  const p = rotateCli(['--prepare', '--engine', 'kimi', '--model', 'kimi-2.0-turbo'], sc);
  assert.equal(p.status, 0, `--prepare 应 exit 0（实得 ${p.status}：${p.stderr.slice(0, 300)}）`);
  writeFileSync(join(sc.handoffDir, '.pending-handoff.md'), PENDING_HANDOFF);
  const r = rotateCli(['--exec', '--inline'], sc);
  assert.equal(r.status, 7, `status 永不就绪应 exit 7（实得 ${r.status}：stdout=${r.stdout.slice(0, 200)} stderr=${r.stderr.slice(0, 300)}）`);
  assert.ok(r.stderr.includes('status 未就绪'), `stderr 应含「status 未就绪」：${r.stderr.slice(0, 300)}`);
  assert.ok(!r.stdout.includes('二次 PTY 复位重试'), 'status_not_ready 严禁触发二次复位重试（I-052：不得向活 TUI 灌 bash 命令）');
  const st = readJson(sc.statePath);
  assert.equal(st.sends.length, 1, `仅启动命令一发，零重发零首句（实得 ${st.sends.length}）`);
  const lock = readJson(sc.lockPath);
  assert.equal(lock.phase, 'switching', '锁应留 switching 交 watchdog 死锁检测');
  assert.equal(lock.blocked, undefined, 'status_not_ready 不得写 blocked 锁（零回滚痕迹）');
  assert.equal(st.terminals.t1.labels['codinghub.lifecycle'], 'rotating', '标签应仍 rotating（不得转 rotating_blocked）');
  assert.ok(!st.sends.some((s) => s.includes('--resume')), '零 revive 复活 send（严禁回滚杀活进程；state 全文判据）');
  assert.ok(!st.sends.some((s) => s.includes('[会话新生]')), '零接棒首句');
});

// =====================================================================
console.log('==> [C 组] I-057 / I-058 契约校验：vendorRegistry Kimi Coding Plan 纯净预设 + ModelCapabilitiesEditor 三态 compat');

await check('C1 I-057 vendorRegistry：kimi 零 payg-cn/payg-global、6 官方短 ID 元数据数值齐备、coding-cn/coding-global 区段零 kimi-k3、KIMI_COMPAT/DEEPSEEK_COMPAT 导出、OpenCode Go KIMI_K31_PRO_META 副本未受损', () => {
  const vreg = readText(VENDOR_REGISTRY_TS);
  assert.ok(!vreg.includes('payg-cn') && !vreg.includes('payg-global'), 'kimi 按量付费变体 payg-cn/payg-global 必须彻底移除');
  assert.ok(/export const KIMI_COMPAT: PiModelCompat = \{/.test(vreg), '应导出 KIMI_COMPAT');
  assert.ok(/export const DEEPSEEK_COMPAT: PiModelCompat = \{/.test(vreg), '应导出 DEEPSEEK_COMPAT');
  assert.ok(/export const KIMI_COMPAT[\s\S]*?requiresReasoningContentOnAssistantMessages: true/.test(vreg), 'KIMI_COMPAT 应含 requiresReasoningContentOnAssistantMessages: true');
  const metaBlocks = {
    KIMI_CODING_K3_META: { id: "'k3'", contextWindow: 1048576, maxTokens: 1048576 },
    KIMI_CODING_K3_256K_META: { id: "'k3-256k'", contextWindow: 262144, maxTokens: 262144 },
    KIMI_CODING_K31_PRO_META: { id: "'k3.1-pro'", contextWindow: 1048576, maxTokens: 1048576 },
    KIMI_CODING_K31_PRO_HS_META: { id: "'k3.1-pro-highspeed'", contextWindow: 1048576, maxTokens: 1048576 },
    KIMI_FOR_CODING_META: { id: "'kimi-for-coding'", contextWindow: 1048576, maxTokens: 32768 },
    KIMI_FOR_CODING_HS_META: { id: "'kimi-for-coding-highspeed'", contextWindow: 262144, maxTokens: 32768 },
  };
  for (const [name, want] of Object.entries(metaBlocks)) {
    const m = vreg.match(new RegExp(`const ${name}: VendorModelMeta = \\{[\\s\\S]*?\\n\\};`));
    assert.ok(m, `应存在 ${name} 元数据常量`);
    assert.ok(m[0].includes(`id: ${want.id},`), `${name}.id 应为 ${want.id}：${m[0].slice(0, 200)}`);
    assert.ok(m[0].includes(`contextWindow: ${want.contextWindow},`), `${name}.contextWindow 应为 ${want.contextWindow}`);
    assert.ok(m[0].includes(`maxTokens: ${want.maxTokens},`), `${name}.maxTokens 应为 ${want.maxTokens}`);
  }
  const hs = vreg.match(/const KIMI_FOR_CODING_HS_META: VendorModelMeta = \{[\s\S]*?\n\};/)[0];
  assert.ok(hs.includes('thinkingLevelMap: { off: null }'), 'kimi-for-coding-highspeed 应 thinkingLevelMap { off: null }');
  assert.ok(hs.includes('compat: KIMI_HIGHSPEED_COMPAT'), 'kimi-for-coding-highspeed 应挂 KIMI_HIGHSPEED_COMPAT');
  const hsCompat = vreg.match(/const KIMI_HIGHSPEED_COMPAT: PiModelCompat = \{[\s\S]*?\n\};/)[0];
  assert.ok(hsCompat.includes('supportsReasoningEffort: false'), 'KIMI_HIGHSPEED_COMPAT 应 supportsReasoningEffort: false');
  // kimi 供应商区段（id: 'kimi', → id: 'deepseek',）：variants 仅 coding-cn / coding-global，零按量前缀
  const kimiStart = vreg.indexOf(`id: 'kimi',`);
  const kimiEnd = vreg.indexOf(`id: 'deepseek',`);
  assert.ok(kimiStart > 0 && kimiEnd > kimiStart, `kimi/deepseek 供应商区段定位失败：${kimiStart}/${kimiEnd}`);
  const kimiSlice = vreg.slice(kimiStart, kimiEnd);
  assert.ok(kimiSlice.includes(`id: 'coding-cn'`) && kimiSlice.includes(`id: 'coding-global'`), 'kimi variants 应含 coding-cn 与 coding-global');
  assert.ok(!kimiSlice.includes('payg'), 'kimi 供应商区段必须零 payg 变体');
  assert.ok(!kimiSlice.includes('kimi-k3'), 'coding-cn/coding-global 区段不得残留按量前缀 ID kimi-k3*');
  for (const meta of Object.keys(metaBlocks)) assert.ok(kimiSlice.includes(meta), `kimi models 应挂入 ${meta}`);
  assert.ok(kimiSlice.includes("defaultModel: 'kimi-for-coding'"), 'coding 变体 claude/codex/pi/generic 默认模型应为 kimi-for-coding');
  assert.ok(kimiSlice.includes('https://api.kimi.com/coding/'), 'coding-cn 应指向 api.kimi.com/coding/');
  assert.ok(kimiSlice.includes('https://api.kimi.ai/coding/'), 'coding-global 应指向 api.kimi.ai/coding/');
  // OpenCode Go 区段：按量旧前缀 ID 副本独立保留不受破坏
  const goStart = vreg.indexOf(`id: 'opencode',`);
  const goEnd = vreg.indexOf(`id: 'volcengine',`);
  assert.ok(goStart > 0 && goEnd > goStart, `OpenCode Go 区段定位失败：${goStart}/${goEnd}`);
  const goSlice = vreg.slice(goStart, goEnd);
  assert.ok(goSlice.includes('KIMI_K31_PRO_META'), 'OpenCode Go 应保留 KIMI_K31_PRO_META builtinInherit 副本引用');
  assert.ok(goSlice.includes("'kimi-k3.1-pro'"), 'OpenCode Go pi/generic 目录应保留 kimi-k3.1-pro 端点 ID');
});

await check('C2 I-058 ModelCapabilitiesEditor：KIMI/DEEPSEEK/ZAI_GLM 三 preset 同源引用、三态下拉（跟随默认/开启/关闭）、中文引导与「高级兼容开关（仅排障用）」、types/api.ts PiModelCompat 新字段', () => {
  const tsx = readText(MODEL_CAPS_TSX);
  assert.ok(tsx.includes('from \'../../constants/vendorRegistry\''), '应从 vendorRegistry 同源引用');
  for (const preset of ['DEEPSEEK_COMPAT', 'KIMI_COMPAT', 'ZAI_GLM_COMPAT']) {
    assert.ok(tsx.includes(preset), `应引用 ${preset}（预设初始加载即命中标签，不再误显「自定义」）`);
  }
  assert.ok(tsx.includes('BOOLEAN_COMPAT_FIELDS'), '应存在 BOOLEAN_COMPAT_FIELDS 三态开关定义');
  assert.ok(/BOOLEAN_COMPAT_FIELDS[\s\S]*?requiresReasoningContentOnAssistantMessages/.test(tsx), '布尔字段清单应含 requiresReasoningContentOnAssistantMessages');
  assert.ok(tsx.includes('<option value="">跟随默认</option>'), '布尔开关应为三态下拉且含「跟随默认」空值档（防误点写死 false）');
  assert.ok(tsx.includes('<option value="true">') && tsx.includes('<option value="false">'), '三态下拉应含开启/关闭档');
  assert.ok(tsx.includes('选好上方厂商预设即可，非接口报错无需展开微调'), '应含醒目中文引导语（逐字）');
  assert.ok(tsx.includes('高级兼容开关（仅排障用）'), '展开区标题应为「高级兼容开关（仅排障用）」（逐字）');
  assert.ok(tsx.includes('恢复默认（自动）'), '应含一键恢复默认按钮');
  const types = readText(TYPES_API_TS);
  assert.ok(types.includes('requiresReasoningContentOnAssistantMessages?: boolean;'), 'types/api.ts::PiModelCompat 应正式纳入 requiresReasoningContentOnAssistantMessages?: boolean');
});

// =====================================================================
console.log('==> [Z1] 隐私红线自检');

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
  console.log(`STAGE_045_TESTS_FAILED：失败 ${failures.length} / 共 ${total}`);
  for (const f of failures) console.log(`  ✗ ${f}`);
  try { rmSync(RUN, { recursive: true, force: true }); } catch { console.log(`（失败现场保留：${RUN}）`); }
  process.exit(1);
}
try {
  rmSync(RUN, { recursive: true, force: true });
} catch {
  console.log(`（提示：运行目录清理失败，保留现场：${RUN}）`);
}
console.log(`✓ STAGE_045_TESTS_ALL_GREEN：共 ${total} 项全部通过（隔离目录 ${RUN} 已清理，零残留进程）`);
