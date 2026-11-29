#!/usr/bin/env node
/**
 * 阶段 048（I-064 / I-065）集成单测（契约 S4 第 1 步 · T175 · 验收标准 AT4 测试侧）：
 * - [K0 纯辅助钉死] rotate.mjs I-065 新缝导出面：isTargetEngineRunning 的 argv 命中 / status.app
 *   大小写不敏感命中 hcAgent / 别名命中三路与 error/空 app 不命中；isConfirmedIdleShell 的
 *   「无错 + status==null +（fgPid==pid 或 shell argv）」四态（status 非空即不放行）
 * - [K1 引擎注册表] engines.json/engines.mjs：isEngineArgv('kimi-code') === true、
 *   isEngineArgv('/home/u/.kimi-code/bin/kimi --auto') === true；负例 'kimix' / 'kimi-code-foo' /
 *   '/x/kimic' 均 false；getEngineSpec('kimi') 的 hcAgent='kimi-code'、别名 ['kimi']、kind=herdrNative、
 *   matchArgv 字面量逐字等于契约值 (?:^|[\s/])kimi(?:-code)?(?:\s|$)、sessionStore.locksDir 接缝
 * - [K2 kimiWire PID 精确反查（I-065）] 真格式 <sessionId>.lock（JSON 仅 {"pid": N}，无 sessionId 字段；
 *   文件名裸 uuid 与 session_ 前缀各一）在同 cwd 双 Kimi 进程夹具下按 pid 精确区分各自 ID 绝不撞号
 *   （how='kimi 锁文件 pid精确'，假 procRoot 提供 stat/environ）；KIMI_CODE_HOME 隔离锁目录优先、
 *   宿主默认锁目录并存互不串扰；兼容路径零回归：无 pid 锁回退 042 E3 旧格式宽松解析（how='kimi 锁文件'）、
 *   锁内 pid 已死（stat 状态 Z）或 /proc 目录缺失时不走 PID 精确路径
 * - [K3 首轮即过（CLI 子进程 + 状态机假 hc，范本 test-stage045 B 组）] --prepare --engine kimi 后
 *   --exec --inline：send 第 1 发启动命令即翻前台（fgArgv 'kimi-code --session <id>' +
 *   status={app:'kimi-code',state:'idle'}）→ 手术成功 exit 0、启动命令恰 1 发、stdout 零「二次 PTY
 *   复位重试」、锁 awaiting_new、roster 第 2/4 列与 LATEST.md 更新；缺陷②根因子例：壳包装 argv 不命中
 *   matchArgv 但 status.app='Kimi-Code'（大小写不敏感）或别名 'kimi' → 同样首轮通过恰 1 发
 * - [K4 活 TUI 绝不二次贴命令] send 第 1 发后前台常驻非空闲 shell 异种进程（fgPid≠pid、argv 非 shell
 *   非目标、status null）或 status={app:'kimi-code',state:'working'} 常驻 → 超时后 exit 7 且
 *   stage=status_not_ready（stderr 含「status 未就绪」且零 fg_not_started 文案「前台未就绪（」）、
 *   启动命令 send 恰 1 发零重发零首句、锁留 switching 无 blocked、lifecycle 标签仍 rotating
 *   （沿 045 B4 断言语义）
 * - [K5 保底回滚安全前置] 两次拉新均失败进入保底回滚，且回滚前前台留残留异种进程（htop，status null，
 *   假 hc 状态机在第二次 send 后第 3 次 get 一次性翻转）→ 假 hc 日志（带 Date.now() 时间戳）先出现
 *   「停旧/中断」调用使前台回到空闲壳、之后才出现回滚拉起（reviveLaunches needle --resume）；
 *   stdout 含「回滚前前台仍有非 shell 进程」、exit 7 rolledBack 告警「已自动回滚复活原会话」、
 *   清 .rotate.lock 与 lifecycle 标签、手术期零接棒首句
 * - [P1 静态/契约核验] vendorRegistry.ts 按绑定对象块扫描（providerId 所在对象字面量内）：
 *   zai-coding-cn / zai / kimi-coding / deepseek / opencode-go 的 Pi 绑定均同时含
 *   piNativeBuiltin: true 与 piExclusiveProvider: false 且 id 入 PI_NATIVE_BUILTIN_IDS
 *   （智谱按量 PaaS zhipu 保持 piNativeBuiltin: false 非回归）；ProfileFormModal.tsx 含
 *   isPiNativeSimpleMode 定义（piNativeBuiltin === 'true' + PI_NATIVE_BUILTIN_IDS 守门）与折叠区标题
 *   「高级设置与自定义覆写」；隐私红线：git diff 新增行（排除 *.snap）+ 未跟踪新文件全文 +
 *   本测试源码自身，零绝对家目录路径硬编码（needle 运行时拼接）
 *
 * 隔离红线（沿 test-stage021 / test-stage042 / test-stage045 头注释）：全程 mkdtempSync 隔离目录；
 * 任何 repo 模块 import 之前先把 process.env.HOME 指到临时目录、process.env.HC_BIN 指到假 hc 可执行
 * （hc.mjs 在 import 时刻固化 CLEAN_ENV.HOME 与 HC_BIN；engines.mjs expandTilde 每次按 HOME 展开）；
 * kimi 锁目录 = <HOME>/.kimi-code/locks/sessions；K2 反查全部走临时假 procRoot（<procRoot>/<pid>/stat
 * 的存活位与 environ），绝不读真实 /proc；K3–K5 一律 CLI 子进程 node scripts/rotate.mjs agent
 * --prepare/--exec --inline --project-root <临时项目根>（绝不触碰真实项目根），env 显式注入
 * HOME/PATH/HC_BIN/CODINGHUB_ROTATE_SETTINGS_FILE/ROTATE_POLL_MS/ROTATE_ENGINE_WAIT_MS/ROTATE_*；
 * 绝不触碰宿主机真实 ~/.pi / ~/.kimi-code / ~/.agent-panel / work/handoffs/** / .rotate*.lock、
 * 绝不重启服务、绝不碰 :7320、绝不对真实 hc 终端发命令、绝不 import server.mjs；收尾
 * sweepLeftovers 全量收割残留进程 + fs.rmSync 清理临时目录（清理失败保留现场）。
 */
import assert from 'node:assert/strict';
import { spawnSync } from 'node:child_process';
import {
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
const ENGINES_MJS = join(SCRIPTS, 'engines.mjs');
const ROTATE_MJS = join(SCRIPTS, 'rotate.mjs');
const VENDOR_REGISTRY_TS = join(REPO_ROOT, 'agent-panel', 'web', 'src', 'constants', 'vendorRegistry.ts');
const PROFILE_FORM_TSX = join(REPO_ROOT, 'agent-panel', 'web', 'src', 'components', 'modals', 'ProfileFormModal.tsx');

const RUN = mkdtempSync(join(tmpdir(), 's048-s4-'));
const HOME_SHARED = join(RUN, 'home-shared');
mkdirSync(HOME_SHARED, { recursive: true });
// 必须先于任何 repo 模块 import：hc.mjs 在 import 时刻固化 CLEAN_ENV.HOME 与 HC_BIN。
process.env.HOME = HOME_SHARED;
const IMPORT_TIME_HC_LOG = join(RUN, 'import-time-hc.log');
const IMPORT_TIME_FAKE_HC = join(RUN, 'import-time-fake-hc.cjs');
writeFileSync(IMPORT_TIME_FAKE_HC, [
  `#!${process.execPath}`,
  "const fs = require('node:fs');",
  `const LOG = ${JSON.stringify(IMPORT_TIME_HC_LOG)};`,
  'try { fs.appendFileSync(LOG, process.argv.slice(2).join(" ") + "\\n"); } catch { /* 尽力而为 */ }',
  '',
].join('\n'));
chmodSync(IMPORT_TIME_FAKE_HC, 0o755);
process.env.HC_BIN = IMPORT_TIME_FAKE_HC;

const { getEngineSpec, isEngineArgv, extractIdFromArgv, lookupNativeIdByEngine } = await import(
  pathToFileURL(ENGINES_MJS).href
);
const { isTargetEngineRunning, isConfirmedIdleShell } = await import(pathToFileURL(ROTATE_MJS).href);

// ---------------- 断言骨架（沿 test-stage047 / test-stage045：逐项 PASS，失败不中断） ----------------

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

// ---------------- 进程收割（收尾全量兜底，沿 043 / 045 范式） ----------------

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
console.log('==> [K0/K1] I-065 纯辅助导出面钉死 + engines.json/engines.mjs kimi 识别契约（隔离临时 HOME）');

await check('K0 纯辅助钉死：isTargetEngineRunning argv / status.app 大小写不敏感 hcAgent / 别名三路命中与不命中；isConfirmedIdleShell 无错+status==null+（fgPid==pid 或 shell argv）四态', () => {
  const spec = getEngineSpec('kimi');
  assert.ok(spec, 'kimi spec 应存在');
  // argv 路：命中 matchArgv 即真，与 status 无关
  assert.equal(isTargetEngineRunning({ error: null, fgArgv: 'kimi-code --session s1', status: null }, spec), true, 'argv 命中 → true');
  assert.equal(isTargetEngineRunning({ error: null, fgArgv: '/opt/kc/bin/kimi --auto', status: null }, spec), true, 'argv 路径形式命中 → true');
  // app 路：herdrNative 专属；大小写不敏感命中 hcAgent / 别名
  assert.equal(isTargetEngineRunning({ error: null, fgArgv: 'bash -lc exec kimi_wrapper --session s1', status: { app: 'Kimi-Code', state: 'working' } }, spec), true, 'status.app 大小写不敏感命中 hcAgent → true');
  assert.equal(isTargetEngineRunning({ error: null, fgArgv: 'bash -lc exec kimi_wrapper --session s1', status: { app: 'kimi', state: 'idle' } }, spec), true, 'status.app 命中别名 kimi → true');
  assert.equal(isTargetEngineRunning({ error: null, fgArgv: 'bash -lc exec kimi_wrapper --session s1', status: { app: 'claude-code', state: 'idle' } }, spec), false, 'status.app 异种 → false');
  assert.equal(isTargetEngineRunning({ error: null, fgArgv: 'bash -lc exec kimi_wrapper --session s1', status: null }, spec), false, '包装 argv 不命中 + status 空 app → false');
  assert.equal(isTargetEngineRunning({ error: '终端失联', fgArgv: 'kimi-code --session s1', status: null }, spec), false, 'error 短路 → false');
  // isConfirmedIdleShell：status 非空一律不放行
  assert.equal(isConfirmedIdleShell({ error: null, pid: 100, fgPid: 100, status: null, fgArgv: 'whatever' }), true, 'fgPid==pid → true');
  assert.equal(isConfirmedIdleShell({ error: null, pid: 100, fgPid: 200, status: null, fgArgv: '/bin/bash' }), true, 'argv 是 shell → true');
  assert.equal(isConfirmedIdleShell({ error: null, pid: 100, fgPid: 200, status: null, fgArgv: 'vim notes.txt' }), false, '异种前台 → false');
  assert.equal(isConfirmedIdleShell({ error: null, pid: 100, fgPid: 100, status: { state: 'idle' }, fgArgv: '/bin/bash' }), false, 'status 非空即不放行 → false');
  assert.equal(isConfirmedIdleShell({ error: 'x', pid: 100, fgPid: 100, status: null, fgArgv: '/bin/bash' }), false, 'error → false');
});

await check('K1 引擎注册表：isEngineArgv kimi-code 与 /home/u 路径样例为 true、kimix/kimi-code-foo//x/kimic 负例 false；hcAgent=kimi-code、别名 [kimi]、kind=herdrNative、matchArgv 字面量逐字等于契约值、locksDir 接缝', () => {
  assert.equal(isEngineArgv('kimi-code'), true, "isEngineArgv('kimi-code') 应为 true");
  assert.equal(isEngineArgv('/home/u/.kimi-code/bin/kimi --auto'), true, "isEngineArgv('/home/u/.kimi-code/bin/kimi --auto') 应为 true（契约样例占位路径）");
  assert.equal(isEngineArgv('kimix'), false, "负例 'kimix' 不得命中任何引擎");
  assert.equal(isEngineArgv('kimi-code-foo'), false, "负例 'kimi-code-foo' 不得命中任何引擎");
  assert.equal(isEngineArgv('/x/kimic'), false, "负例 '/x/kimic' 不得命中任何引擎");
  const k = getEngineSpec('kimi');
  assert.ok(k, 'engines.json 应收录 kimi');
  assert.equal(k.hcAgent, 'kimi-code', "getEngineSpec('kimi').hcAgent 应为 'kimi-code'");
  assert.deepEqual(k.hcAgentAliases, ['kimi'], 'hcAgentAliases 应为 [kimi]');
  assert.equal(k.kind, 'herdrNative', 'kind 应为 herdrNative（status.app 识别路的前置）');
  assert.equal(k.matchArgv, '(?:^|[\\s/])kimi(?:-code)?(?:\\s|$)', 'matchArgv 字面量应逐字等于契约值');
  assert.ok(k.argvRe instanceof RegExp, 'argvRe 应已编译为 RegExp');
  assert.equal(k.sessionStore.locksDir, '~/.kimi-code/locks/sessions', 'sessionStore.locksDir 接缝（K2 夹具依赖）');
  assert.equal(extractIdFromArgv('kimi', 'kimi-code --session session_48faf008-3bcb-401e-82bb-c3e902291c64'), 'session_48faf008-3bcb-401e-82bb-c3e902291c64', 'argvIdRegex 应从 --session 提取 id（K3 捕获依赖）');
});

// =====================================================================
console.log('==> [K2] kimiWire PID 精确锁反查（假 procRoot；锁目录 = <HOME>/.kimi-code/locks/sessions）');
// ---------------- 假 /proc 夹具（范本 test-stage042 makeFakePid） ----------------

const FAKE_PROC = join(RUN, 'proc');

/** 伪造 <procRoot>/<pid>（stat 存活位 + 可选 environ），供 kimiWire PID 精确反查。 */
function makeFakePid(pid, { state = 'S', environ = null } = {}) {
  const pdir = join(FAKE_PROC, String(pid));
  mkdirSync(pdir, { recursive: true });
  writeFileSync(join(pdir, 'stat'), `${pid} (kimi) ${state} 1 ${pid} ${pid} 0 -1 4194304 0 0 0 0 0 0 0 0 20 0 1 0 1 0 0 0\n`);
  if (environ) writeFileSync(join(pdir, 'environ'), `${environ.map(([k, v]) => `${k}=${v}`).join('\0')}\0`);
}

const KIMI_LOCKS = join(HOME_SHARED, '.kimi-code', 'locks', 'sessions');
mkdirSync(KIMI_LOCKS, { recursive: true });
const K2_PROJ = join(RUN, 'k2-proj');
const K2_PROJ2 = join(RUN, 'k2-proj-2');
mkdirSync(K2_PROJ, { recursive: true });
mkdirSync(K2_PROJ2, { recursive: true });
// 真格式锁：文件名为合法 UUID（裸 uuid 与 session_ 前缀各一），JSON 仅含 pid、无 sessionId 字段
const SID_A = '1a2b3c4d-0001-4002-8003-00000000000a'; // 裸 uuid
const SID_B = 'session_e5f6a7b8-0002-4002-8003-00000000000b'; // session_ 前缀
const PID_A = 777101;
const PID_B = 777102;
writeFileSync(join(KIMI_LOCKS, `${SID_A}.lock`), JSON.stringify({ pid: PID_A }));
writeFileSync(join(KIMI_LOCKS, `${SID_B}.lock`), JSON.stringify({ pid: PID_B }));
// 兼容场景夹具：旧格式锁（042 E3 形态：sessionId+workDir、无 pid 字段）
const SID_LEGACY = 'session_9a8b7c6d-0003-4002-8003-00000000000c';
writeFileSync(join(KIMI_LOCKS, 'legacy.lock'), JSON.stringify({ sessionId: SID_LEGACY, workDir: K2_PROJ }));
// 已死/缺失 pid 的真格式锁（文件名合法 UUID；若错误走 PID 精确路将返回这些 sid）
const SID_DEAD = 'session_dead0000-0004-4002-8003-00000000000d'; // stat 状态 Z
const SID_GONE = 'session_gone0000-0005-4002-8003-00000000000e'; // 无 /proc 目录
const PID_DEAD = 777106;
const PID_GONE = 777107;
writeFileSync(join(KIMI_LOCKS, `${SID_DEAD}.lock`), JSON.stringify({ pid: PID_DEAD }));
writeFileSync(join(KIMI_LOCKS, `${SID_GONE}.lock`), JSON.stringify({ pid: PID_GONE }));
// 旧格式锁 #2（供死 pid 场景回退命中，workDir=K2_PROJ2 与主项目隔离）
const SID_LEGACY2 = 'session_0f1e2d3c-0006-4002-8003-00000000000f';
writeFileSync(join(KIMI_LOCKS, 'legacy2.lock'), JSON.stringify({ sessionId: SID_LEGACY2, workDir: K2_PROJ2 }));
// KIMI_CODE_HOME 隔离场景：pidC 的锁只在隔离家，默认锁目录另有 pidD 的锁
const K2_ISO_HOME = join(RUN, 'k2-iso-home');
const K2_ISO_LOCKS = join(K2_ISO_HOME, 'locks', 'sessions');
mkdirSync(K2_ISO_LOCKS, { recursive: true });
const SID_C = 'session_c0d0e0f0-0007-4002-8003-000000000010';
const SID_D = 'session_d1d1d1d1-0008-4002-8003-000000000011';
const PID_C = 777103;
const PID_D = 777104;
writeFileSync(join(K2_ISO_LOCKS, `${SID_C}.lock`), JSON.stringify({ pid: PID_C }));
writeFileSync(join(KIMI_LOCKS, `${SID_D}.lock`), JSON.stringify({ pid: PID_D }));
makeFakePid(PID_A);
makeFakePid(PID_B);
makeFakePid(PID_C, { environ: [['HOME', HOME_SHARED], ['KIMI_CODE_HOME', K2_ISO_HOME]] });
makeFakePid(PID_D, { environ: [['HOME', HOME_SHARED]] });
makeFakePid(PID_DEAD, { state: 'Z' }); // 僵尸：isPidAlive 必须判死
// PID_GONE：故意不建 /proc 目录

await check('K2a 真格式 <sessionId>.lock（仅 {"pid": N} 无 sessionId 字段）同 cwd 双 Kimi 进程按 pid 精确区分绝不撞号：裸 uuid 与 session_ 前缀各一，how=kimi 锁文件 pid精确', () => {
  const ra = lookupNativeIdByEngine('kimi', { cwd: K2_PROJ, pid: PID_A, procRoot: FAKE_PROC });
  assert.deepEqual(ra, { nativeId: SID_A, how: 'kimi 锁文件 pid精确' }, `pidA 应精确反查 sidA：${JSON.stringify(ra)}`);
  const rb = lookupNativeIdByEngine('kimi', { cwd: K2_PROJ, pid: PID_B, procRoot: FAKE_PROC });
  assert.deepEqual(rb, { nativeId: SID_B, how: 'kimi 锁文件 pid精确' }, `pidB 应精确反查 sidB：${JSON.stringify(rb)}`);
  assert.notEqual(ra.nativeId, rb.nativeId, '双进程反查绝不撞号');
});

await check('K2b KIMI_CODE_HOME 隔离锁目录优先 + 宿主默认锁目录并存互不串扰：pidC 只见隔离家锁、pidD 只见默认锁', () => {
  const rc = lookupNativeIdByEngine('kimi', { cwd: K2_PROJ, pid: PID_C, procRoot: FAKE_PROC });
  assert.deepEqual(rc, { nativeId: SID_C, how: 'kimi 锁文件 pid精确' }, `隔离家 pidC 应反查 sidC：${JSON.stringify(rc)}`);
  const rd = lookupNativeIdByEngine('kimi', { cwd: K2_PROJ, pid: PID_D, procRoot: FAKE_PROC });
  assert.deepEqual(rd, { nativeId: SID_D, how: 'kimi 锁文件 pid精确' }, `默认锁目录 pidD 应反查 sidD：${JSON.stringify(rd)}`);
});

await check('K2c 兼容路径零回归：无 pid 锁回退 042 E3 旧格式宽松解析（how=kimi 锁文件）；锁内 pid 已死（stat Z）或 /proc 目录缺失均不走 PID 精确路径', () => {
  // 无 pid 字段的旧格式锁：PID 精确路跳过 → 宽松解析按 cwd 命中（042 E3 语义）
  const rLegacy = lookupNativeIdByEngine('kimi', { cwd: K2_PROJ, pid: 777105, procRoot: FAKE_PROC });
  assert.deepEqual(rLegacy, { nativeId: SID_LEGACY, how: 'kimi 锁文件' }, `旧格式锁应按原 how 返回：${JSON.stringify(rLegacy)}`);
  // 锁内 pid 僵尸（stat 状态 Z）：不走 PID 精确（否则会返回 SID_DEAD），回退旧格式锁 #2
  const rDead = lookupNativeIdByEngine('kimi', { cwd: K2_PROJ2, pid: PID_DEAD, procRoot: FAKE_PROC });
  assert.deepEqual(rDead, { nativeId: SID_LEGACY2, how: 'kimi 锁文件' }, `僵尸 pid 应排除 PID 精确路并回退旧格式：${JSON.stringify(rDead)}`);
  assert.notEqual(rDead.nativeId, SID_DEAD, '僵尸 pid 的真格式锁绝不被 PID 精确路采纳');
  // 锁内 pid 无 /proc 目录：同样排除 PID 精确路，回退主项目旧格式锁
  const rGone = lookupNativeIdByEngine('kimi', { cwd: K2_PROJ, pid: PID_GONE, procRoot: FAKE_PROC });
  assert.deepEqual(rGone, { nativeId: SID_LEGACY, how: 'kimi 锁文件' }, `缺失 pid 目录应排除 PID 精确路并回退旧格式：${JSON.stringify(rGone)}`);
  assert.notEqual(rGone.nativeId, SID_GONE, '缺失 pid 目录的真格式锁绝不被 PID 精确路采纳');
});

// =====================================================================
console.log('==> [K3–K5] rotate.mjs CLI 子进程手术：首轮即过 / 活 TUI 禁重发 / 保底回滚安全前置（状态机假 hc，范本 test-stage045 B 组）');
// ---------------- 状态机假 hc（wx 抢锁串行 + tmp+rename 原子落盘；launch needle 命中计数；K5 一次性翻转） ----------------

function writeS048FakeHc(dir, name, cfg) {
  const p = join(dir, `${name}-fake-hc.cjs`);
  const code = `#!${process.execPath}
'use strict';
// 阶段 048 集成测试假 hc：状态机 + wx 抢锁串行 + 同目录 tmp+rename 原子落盘（范本 test-stage045）。
// 048 扩展：fire 支持 statusApp（status.app 识别路）/statusNullAfterFire（翻前台后 status 仍 null）；
// flip = 第二次 send 后第 sinceGets 次 get 一次性翻转前台为异种残留进程（K5 回滚前安全前置实证），
// getsSinceLastSend 每次发送清零、每次 get 自增；get/send/label/interrupt/flip 全记日志且带 Date.now() 时间戳。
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
  const s = { terminals: {}, fired: {}, hits: {}, sends: [], getsSinceLastSend: 0, flipped: 0 };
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
      // K5 一次性翻转：第二次 send 后第 N 次 get 才把前台翻成异种残留进程（先自增再判定）
      const flip = CFG.flip;
      s.getsSinceLastSend = (s.getsSinceLastSend || 0) + 1;
      if (flip && !s.flipped && s.sends.length >= flip.afterSends && s.getsSinceLastSend >= flip.sinceGets) {
        s.flipped = 1;
        t.fgPid = flip.fgPid;
        t.fgArgv = flip.fgArgv.slice();
        log('flip ' + t.name + ' ts=' + Date.now() + ' fg=' + flip.fgArgv.join(' '));
      }
      if (!s.fired[t.name]) t.status = CFG.statusNull ? null : { state: 'idle', msg: '' };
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
    s.getsSinceLastSend = 0;
    s.sends.push(text);
    log('send ' + term + ' ts=' + Date.now() + ' :: ' + text.slice(0, 320).replace(/[\\n\\r]/g, '⏎'));
    const tt = s.terminals[term];
    if (tt && !s.fired[term]) {
      const hit = (CFG.launches || []).concat(CFG.reviveLaunches || []).find((l) => text.indexOf(l.needle) >= 0);
      if (hit) {
        s.hits[term] = (s.hits[term] || 0) + 1;
        if (s.hits[term] >= (hit.hit || 1)) {
          tt.fgPid = hit.pid;
          tt.fgArgv = hit.argv.slice();
          tt.status = hit.statusNull
            ? null
            : Object.assign({ state: hit.statusState || 'idle', msg: '' }, hit.statusApp ? { app: hit.statusApp } : {});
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

// ---------------- rotate 手术场景脚手架（临时项目根 + roster + 假 hc；跨引擎 claude→kimi，同 043/045） ----------------

const OLD_CLAUDE = '11111111-2222-3333-4444-555555555555';
const NEW_KIMI = 'session_48faf008-3bcb-401e-82bb-c3e902291c64';
const KIMI_CODE_SESSION_ARGV = ['kimi-code', '--session', NEW_KIMI];
const KIMI_WRAPPER_SESSION_ARGV = ['bash', '-lc', `exec kimi_wrapper --session ${NEW_KIMI}`]; // 不命中 matchArgv（K1 已核）
const KIMI_RESUME_ARGV = ['kimi', '--auto', '--model', 'kimi-2.0-turbo', '--session', NEW_KIMI];
const CLAUDE_RESUME_ARGV = ['claude', '--dangerously-skip-permissions', '--resume', OLD_CLAUDE];
const PENDING_HANDOFF = [
  '## 目标与精确断点',
  '接棒断点：续跑 048 集成回归收尾。',
  '## 口头偏好',
  '偏好：测试先行，回报先结论。',
  '## 已改与验证',
  '已改联调测试并通过 node --check。',
  '## 硬护栏',
  '护栏：严禁重启服务，严禁触碰白名单外文件。',
].join('\n');

function makeS048Scenario(name, opts = {}) {
  const {
    engine = 'claude',
    oldId = OLD_CLAUDE,
    fgArgv = ['claude', '--resume', oldId],
    launches = [],
    reviveLaunches = [],
    statusNull = true, // 空闲壳 status=null（I-065 重试门与 revive needsHeal 均要求；沿 045 B1–B3 夹具语义）
    labels = { 'ovis.tab': 'agent', 'ovis.workspace': 'proj' }, // ovis 标签使壳对 revive 壳扫描（corpse）可见
    flip = null, // K5 一次性翻转：{ afterSends, sinceGets, fgPid, fgArgv }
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
  // revive nativeFileExists(claudeJson) 夹具：落在场景 HOME（绝不在真实家目录）
  const pdir = join(home, '.claude', 'projects', 'proj');
  mkdirSync(pdir, { recursive: true });
  writeFileSync(join(pdir, `${oldId}.jsonl`), `${JSON.stringify({ type: 'user', message: { role: 'user', content: '断点续跑' }, sessionId: oldId, cwd: proj, timestamp: '2026-01-01T00:00:00.000Z' })}\n`);
  const statePath = join(RUN, `${name}-hcstate.json`);
  const logPath = join(RUN, `${name}-hclog.txt`);
  const fakeHc = writeS048FakeHc(RUN, name, {
    statePath,
    logPath,
    embed: {
      cwd: proj,
      launches,
      reviveLaunches,
      statusNull,
      flip,
      terminals: { t1: { pid: 888001, fgPid: 999002, fgArgv, labels } },
    },
  });
  const env = {
    HOME: home,
    PATH: process.env.PATH,
    HC_BIN: fakeHc,
    CODINGHUB_ROTATE_SETTINGS_FILE: join(RUN, `${name}-settings.json`),
    ROTATE_STOP_TIMEOUT_MS: '1500',
    ROTATE_NEWID_TIMEOUT_MS: '6000',
    ROTATE_READY_SETTLE_MS: '50',
  };
  return {
    name, proj, home, statePath, logPath, handoffDir, env,
    lockPath: join(handoffDir, '.rotate.lock'),
    latestPath: join(handoffDir, 'LATEST.md'),
    rosterPath: join(proj, 'ledger', 'roster.md'),
  };
}

const rotateCli = (args, sc, envExtra = {}) => runScript(ROTATE_MJS, ['agent', ...args, '--project-root', sc.proj], { ...sc.env, ...envExtra });
const resetPrefixRe = /^ printf '\\033\[/;

function prepareAndWriteHandoff(sc, envExtra = {}) {
  const p = rotateCli(['--prepare', '--engine', 'kimi', '--model', 'kimi-2.0-turbo'], sc, envExtra);
  assert.equal(p.status, 0, `--prepare 应 exit 0（实得 ${p.status}：${p.stderr.slice(0, 300)}）`);
  writeFileSync(join(sc.handoffDir, '.pending-handoff.md'), PENDING_HANDOFF);
}

await check('K3 首轮即过：send 第 1 发后 fgArgv=kimi-code --session <id> + status={app:kimi-code,state:idle} → exit 0、启动命令恰 1 发、stdout 零「二次 PTY 复位重试」、锁 awaiting_new、roster/LATEST 更新', () => {
  const sc = makeS048Scenario('k3-first-pass', {
    launches: [{ needle: 'kimi', hit: 1, pid: 777031, argv: KIMI_CODE_SESSION_ARGV, statusState: 'idle', statusApp: 'kimi-code' }],
  });
  prepareAndWriteHandoff(sc, { ROTATE_ENGINE_WAIT_MS: '1200', ROTATE_POLL_MS: '30' });
  const r = rotateCli(['--exec', '--inline'], sc, { ROTATE_ENGINE_WAIT_MS: '1200', ROTATE_POLL_MS: '30' });
  assert.equal(r.status, 0, `--exec --inline 应 exit 0（实得 ${r.status}：stdout=${r.stdout.slice(0, 200)} stderr=${r.stderr.slice(0, 300)}）`);
  assert.ok(!r.stdout.includes('二次 PTY 复位重试'), '首轮即过绝不允许出现「二次 PTY 复位重试」自救日志');
  const st = readJson(sc.statePath);
  assert.equal(st.sends.length, 2, `应恰 2 次 send（启动×1 + 接棒首句×1）：${st.sends.length}`);
  assert.ok(resetPrefixRe.test(st.sends[0]) && st.sends[0].includes("'kimi' '--auto'"), `第 1 发应为带复位前缀的 kimi freshLaunch：${JSON.stringify(st.sends[0].slice(0, 90))}`);
  assert.ok(st.sends[1].includes('[会话新生]'), '第 2 发应为接棒首句');
  assert.equal(st.fired.t1, 1, '恰在第 1 发启动命令即翻前台（hitNo=1）');
  const lines = readText(sc.logPath).split('\n').filter(Boolean);
  assert.equal(lines.filter((l) => /^fire t1 needle=kimi hitNo=1 /.test(l)).length, 1, '日志应恰一条「第 1 次命中即翻前台」fire 记录');
  const lock = readJson(sc.lockPath);
  assert.equal(lock.phase, 'awaiting_new', '手术成功应切 awaiting_new');
  assert.equal(st.terminals.t1.labels['agent_panel.agent'], 'kimi', '跨引擎应设新 agent 标签');
  assert.equal(st.terminals.t1.labels['agent_panel.session_id'], NEW_KIMI, '跨引擎应设新 session_id 标签');
  assert.ok(readText(sc.rosterPath).includes(`| agent | kimi | t1 | ${NEW_KIMI}`), 'roster 第 2/4 列应原子回写为新引擎与新会话 id');
  const latest = readText(sc.latestPath);
  assert.ok(latest.includes(NEW_KIMI), 'LATEST.md 应更新（YAML 头 new_session_id 指向新 id）');
  assert.ok(latest.includes('kimi'), 'LATEST.md 应记录新引擎 kimi');
});

await check('K3b 缺陷②根因路径：壳包装 argv 不命中 matchArgv + status.app=Kimi-Code（大小写不敏感）→ 仍首轮通过恰 1 发', () => {
  assert.equal(getEngineSpec('kimi').argvRe.test('bash -lc exec kimi_wrapper --session x'), false, '夹具自检：包装 argv 不得命中 matchArgv');
  const sc = makeS048Scenario('k3b-app-case', {
    launches: [{ needle: 'kimi', hit: 1, pid: 777032, argv: KIMI_WRAPPER_SESSION_ARGV, statusState: 'idle', statusApp: 'Kimi-Code' }],
  });
  prepareAndWriteHandoff(sc, { ROTATE_ENGINE_WAIT_MS: '1200', ROTATE_POLL_MS: '30' });
  const r = rotateCli(['--exec', '--inline'], sc, { ROTATE_ENGINE_WAIT_MS: '1200', ROTATE_POLL_MS: '30' });
  assert.equal(r.status, 0, `status.app 大小写不敏感识别下应首轮通过 exit 0（实得 ${r.status}：stderr=${r.stderr.slice(0, 300)}）`);
  assert.ok(!r.stdout.includes('二次 PTY 复位重试'), '首轮即过零「二次 PTY 复位重试」');
  const st = readJson(sc.statePath);
  assert.equal(st.sends.length, 2, `应恰 2 次 send（启动×1 + 首句×1）：${st.sends.length}`);
  const lock = readJson(sc.lockPath);
  assert.equal(lock.phase, 'awaiting_new', '应切 awaiting_new');
});

await check('K3c 别名路径：壳包装 argv 不命中 + status.app=kimi（hcAgentAliases）→ 同样首轮通过恰 1 发', () => {
  const sc = makeS048Scenario('k3c-app-alias', {
    launches: [{ needle: 'kimi', hit: 1, pid: 777033, argv: KIMI_WRAPPER_SESSION_ARGV, statusState: 'idle', statusApp: 'kimi' }],
  });
  prepareAndWriteHandoff(sc, { ROTATE_ENGINE_WAIT_MS: '1200', ROTATE_POLL_MS: '30' });
  const r = rotateCli(['--exec', '--inline'], sc, { ROTATE_ENGINE_WAIT_MS: '1200', ROTATE_POLL_MS: '30' });
  assert.equal(r.status, 0, `别名识别下应首轮通过 exit 0（实得 ${r.status}：stderr=${r.stderr.slice(0, 300)}）`);
  assert.ok(!r.stdout.includes('二次 PTY 复位重试'), '首轮即过零「二次 PTY 复位重试」');
  const st = readJson(sc.statePath);
  assert.equal(st.sends.length, 2, `应恰 2 次 send（启动×1 + 首句×1）：${st.sends.length}`);
});

await check('K4 活 TUI 绝不二次贴命令（异种前台 + status null）：exit 7、stage=status_not_ready（stderr 含「status 未就绪」且零「前台未就绪（」fg_not_started 文案）、send 恰 1 发、锁留 switching 无 blocked、标签仍 rotating', () => {
  const sc = makeS048Scenario('k4-foreign-fg', {
    launches: [{ needle: 'kimi', hit: 1, pid: 777041, argv: ['vim', 'notes.txt'], statusNull: true }],
  });
  prepareAndWriteHandoff(sc, { ROTATE_ENGINE_WAIT_MS: '400', ROTATE_POLL_MS: '30' });
  const r = rotateCli(['--exec', '--inline'], sc, { ROTATE_ENGINE_WAIT_MS: '400', ROTATE_POLL_MS: '30' });
  assert.equal(r.status, 7, `异种前台常驻应 exit 7（实得 ${r.status}：stdout=${r.stdout.slice(0, 200)} stderr=${r.stderr.slice(0, 300)}）`);
  assert.ok(r.stderr.includes('status 未就绪'), `stderr 应含 status_not_ready 语义「status 未就绪」：${r.stderr.slice(0, 300)}`);
  assert.ok(!r.stderr.includes('前台未就绪（'), '绝不允许回落 fg_not_started 文案（stage 必为 status_not_ready）');
  assert.ok(!r.stdout.includes('二次 PTY 复位重试'), '活 TUI 在前台严禁二次复位重试（I-052/I-065：不得向活 TUI 粘贴启动命令）');
  const st = readJson(sc.statePath);
  assert.equal(st.sends.length, 1, `仅启动命令一发，零重发零首句（实得 ${st.sends.length}）`);
  const lock = readJson(sc.lockPath);
  assert.equal(lock.phase, 'switching', '锁应留 switching 交 watchdog 死锁检测');
  assert.equal(lock.blocked, undefined, 'status_not_ready 不得写 blocked 锁（零回滚痕迹）');
  assert.equal(st.terminals.t1.labels['codinghub.lifecycle'], 'rotating', '标签应仍 rotating（不得转 rotating_blocked）');
  assert.ok(!st.sends.some((s) => s.includes('--resume')), '零 revive 复活 send（严禁回滚杀活进程）');
  assert.ok(!st.sends.some((s) => s.includes('[会话新生]')), '零接棒首句');
});

await check('K4b 活 TUI 绝不二次贴命令（status={app:kimi-code,state:working} 常驻）：exit 7、stage=status_not_ready、send 恰 1 发、锁留 switching 无 blocked、标签仍 rotating', () => {
  const sc = makeS048Scenario('k4b-status-working', {
    launches: [{ needle: 'kimi', hit: 1, pid: 777042, argv: KIMI_RESUME_ARGV, statusState: 'working', statusApp: 'kimi-code' }],
  });
  prepareAndWriteHandoff(sc, { ROTATE_ENGINE_WAIT_MS: '800', ROTATE_POLL_MS: '30' });
  const r = rotateCli(['--exec', '--inline'], sc, { ROTATE_ENGINE_WAIT_MS: '800', ROTATE_POLL_MS: '30' });
  assert.equal(r.status, 7, `status 永不就绪应 exit 7（实得 ${r.status}：stdout=${r.stdout.slice(0, 200)} stderr=${r.stderr.slice(0, 300)}）`);
  assert.ok(r.stderr.includes('status 未就绪'), `stderr 应含「status 未就绪」：${r.stderr.slice(0, 300)}`);
  assert.ok(!r.stderr.includes('前台未就绪（'), '绝不允许回落 fg_not_started 文案');
  assert.ok(!r.stdout.includes('二次 PTY 复位重试'), 'status_not_ready 严禁二次复位重试');
  const st = readJson(sc.statePath);
  assert.equal(st.sends.length, 1, `仅启动命令一发（实得 ${st.sends.length}）`);
  const lock = readJson(sc.lockPath);
  assert.equal(lock.phase, 'switching', '锁应留 switching');
  assert.equal(lock.blocked, undefined, 'status_not_ready 不得写 blocked 锁');
  assert.equal(st.terminals.t1.labels['codinghub.lifecycle'], 'rotating', '标签应仍 rotating');
});

await check('K5 保底回滚安全前置：两次拉新均失败且回滚前前台残留异种进程（htop）→ 假 hc 日志先出现「停旧/中断」回空闲壳、之后才出现 revive 拉起；exit 7 rolledBack 告警、清锁解标、stdout 含「回滚前前台仍有非 shell 进程」', () => {
  const sc = makeS048Scenario('k5-rollback-prestop', {
    launches: [{ needle: 'kimi', hit: 99, pid: 0, argv: [] }], // 恒不命中：两次拉新均卡空闲 shell
    reviveLaunches: [{ needle: '--resume', hit: 1, pid: 777051, argv: CLAUDE_RESUME_ARGV, statusState: 'idle' }],
    // 第二次 send 后第 3 次 get（= gBeforeRb 复查）一次性翻转前台为异种残留进程；
    // 等待窗内（waitMs=350 < pollMs=400）恰 2 次 get 均保持空闲 shell，分类必为 fg_not_started
    flip: { afterSends: 2, sinceGets: 3, fgPid: 999555, fgArgv: ['htop', '-u', 'fixterm'] },
  });
  prepareAndWriteHandoff(sc, { ROTATE_ENGINE_WAIT_MS: '350', ROTATE_POLL_MS: '400' });
  const r = rotateCli(['--exec', '--inline'], sc, { ROTATE_ENGINE_WAIT_MS: '350', ROTATE_POLL_MS: '400' });
  assert.equal(r.status, 7, `回滚成功手术仍应 exit 7（实得 ${r.status}：stdout=${r.stdout.slice(0, 300)} stderr=${r.stderr.slice(0, 300)}）`);
  assert.ok(r.stderr.includes('已自动回滚复活原会话'), `stderr 应含逐字告警「已自动回滚复活原会话」：${r.stderr.slice(0, 300)}`);
  assert.ok(r.stdout.includes('回滚前前台仍有非 shell 进程，先停旧退回空闲 shell'), `stdout 应含安全前置 onLog（实得 stdout 尾部=${r.stdout.slice(-300)}）`);
  assert.ok(readText(sc.logPath).includes('flip t1'), '假 hc 日志应记录翻转事件（异种残留进程夹具生效）');
  assert.ok(!existsSync(sc.lockPath), '回滚成功应清除 .rotate.lock');
  const st = readJson(sc.statePath);
  assert.equal(st.terminals.t1.labels['codinghub.lifecycle'], undefined, '回滚成功应清除 codinghub.lifecycle= 标签');
  assert.equal(st.sends.length, 3, `应恰 3 次 send（启动×2 + revive 复活×1）：${st.sends.length}`);
  assert.ok(!st.sends.some((s) => s.includes('[会话新生]')), '手术失败回滚路径零接棒首句');
  assert.ok(st.sends[2].includes('--resume') && st.sends[2].includes(OLD_CLAUDE), `第 3 发应为 revive 复活 send（resume 原会话）：${JSON.stringify(st.sends[2].slice(0, 110))}`);
  // 日志时序（带时间戳）：第 2 发启动 send 之后必先出现一次 interrupt（停旧退回空闲壳），之后才出现 revive 拉起
  const lines = readText(sc.logPath).split('\n').filter(Boolean);
  const tsOf = (l) => Number(/ts=(\d+)/.exec(l)?.[1] ?? 0);
  const launchIdx = [];
  for (let i = 0; i < lines.length; i++) if (/^send t1 ts=\d+ :: /.test(lines[i]) && lines[i].includes("'kimi'")) launchIdx.push(i);
  assert.equal(launchIdx.length, 2, `日志应恰 2 条 kimi 启动 send（实得 ${launchIdx.length}）：${JSON.stringify(lines.filter((l) => l.startsWith('send')))}`);
  const iLaunch2 = launchIdx[1];
  let iStop = -1;
  for (let i = iLaunch2 + 1; i < lines.length; i++) if (/^interrupt t1 ts=\d+/.test(lines[i])) { iStop = i; break; }
  assert.ok(iStop > iLaunch2, '第 2 次启动 send 之后应出现一次停旧 interrupt');
  let iRb = -1;
  for (let i = iStop + 1; i < lines.length; i++) if (/^send t1 ts=\d+ :: /.test(lines[i]) && lines[i].includes('--resume')) { iRb = i; break; }
  assert.ok(iRb > iStop, `revive 复活 send 必须晚于停旧 interrupt（iStop=${iStop}, iRb=${iRb}）`);
  assert.ok(tsOf(lines[iStop]) <= tsOf(lines[iRb]), `停旧时间戳应不晚于回滚拉起时间戳（${tsOf(lines[iStop])} vs ${tsOf(lines[iRb])}）`);
  assert.ok(readText(sc.rosterPath).includes(`| agent | claude | t1 | ${OLD_CLAUDE}`), '回滚成功后 roster 应保持原引擎与原会话 id');
  const flippedGet = lines.find((l) => /^get t1 ts=\d+ .*fg=htop/.test(l));
  assert.ok(flippedGet, 'gBeforeRb 复查 get 应观察到异种前台（fg=htop），证明安全前置确有触发条件');
});

// =====================================================================
console.log('==> [P1] 静态/契约核验：vendorRegistry Pi 原生绑定块扫描 + ProfileFormModal 极简模式 + 隐私红线');

/** 提取全部 pi: 绑定对象块（词边界 pi:\s*{ 起花括号配平到匹配 }；claude/codex/generic 块的
 *  providerId 不带 Pi 旗标，绝不可混入扫描）。 */
function piBindingBlocks(src) {
  const blocks = [];
  const re = /(^|[^\w$])pi:\s*\{/g;
  let m;
  while ((m = re.exec(src)) !== null) {
    const open = src.indexOf('{', m.index);
    let depth = 0;
    let end = -1;
    for (let i = open; i < src.length; i++) {
      if (src[i] === '{') depth += 1;
      else if (src[i] === '}') { depth -= 1; if (depth === 0) { end = i; break; } }
    }
    if (end < 0) throw new Error(`pi 绑定块未闭合（idx=${open}）`);
    blocks.push(src.slice(open, end + 1));
    re.lastIndex = end; // 从块尾继续（块内无嵌套 pi:）
  }
  return blocks;
}

await check('P1a vendorRegistry Pi 绑定块扫描：zai-coding-cn/zai/kimi-coding/deepseek/opencode-go 的 Pi 绑定均 piNativeBuiltin:true + piExclusiveProvider:false 且入 PI_NATIVE_BUILTIN_IDS；智谱按量 zhipu 保持 false 非回归', () => {
  const vreg = readText(VENDOR_REGISTRY_TS);
  const piIds = ['zai-coding-cn', 'zai', 'kimi-coding', 'deepseek', 'opencode-go'];
  const setBlock = vreg.match(/export const PI_NATIVE_BUILTIN_IDS: ReadonlySet<string> = new Set\(\[([\s\S]*?)\]\);/);
  assert.ok(setBlock, 'PI_NATIVE_BUILTIN_IDS 集合应存在');
  const blocks = piBindingBlocks(vreg);
  assert.ok(blocks.length >= 6, `应至少扫到 6 个 pi 绑定块（实得 ${blocks.length}）`);
  for (const id of piIds) {
    assert.ok(setBlock[1].includes(`'${id}'`), `PI_NATIVE_BUILTIN_IDS 应含 '${id}'`);
    const hits = blocks.filter((b) => b.includes(`providerId: '${id}'`));
    assert.ok(hits.length >= 1, `providerId '${id}' 应至少出现在一个 Pi 绑定块中（实得 ${hits.length}）`);
    for (const b of hits) {
      assert.ok(b.includes('piNativeBuiltin: true'), `providerId '${id}' 的 Pi 绑定块应含 piNativeBuiltin: true（块=${b.slice(0, 160)}…）`);
      assert.ok(b.includes('piExclusiveProvider: false'), `providerId '${id}' 的 Pi 绑定块应含 piExclusiveProvider: false`);
    }
  }
  // kimi-coding 国内/国际两个变体均应为原生绑定（恰 2 块是 S2 契约形态）
  const kimiBlocks = blocks.filter((b) => b.includes("providerId: 'kimi-coding'"));
  assert.equal(kimiBlocks.length, 2, `kimi-coding 应恰 2 个 Pi 绑定块（国内+国际，实得 ${kimiBlocks.length}）`);
  // 非回归：智谱按量 PaaS zhipu 保持自定义（piNativeBuiltin: false）
  const zhipuBlocks = blocks.filter((b) => b.includes("providerId: 'zhipu'"));
  assert.ok(zhipuBlocks.length >= 1, "应保留智谱按量 PaaS 自定义 provider 'zhipu' 的 Pi 绑定");
  for (const b of zhipuBlocks) {
    assert.ok(b.includes('piNativeBuiltin: false'), 'zhipu 的 Pi 绑定块应保持 piNativeBuiltin: false（按量 PaaS 非原生）');
  }
});

await check('P1b ProfileFormModal：isPiNativeSimpleMode 定义（非快照 + pi + piNativeBuiltin===true + PI_NATIVE_BUILTIN_IDS 守门）与折叠区标题「高级设置与自定义覆写」', () => {
  const tsx = readText(PROFILE_FORM_TSX);
  assert.ok(tsx.includes('const isPiNativeSimpleMode ='), '应定义 isPiNativeSimpleMode');
  const defIdx = tsx.indexOf('const isPiNativeSimpleMode =');
  const defBlock = tsx.slice(defIdx, defIdx + 400);
  assert.ok(defBlock.includes("agent === 'pi'"), 'isPiNativeSimpleMode 应含 agent === pi 守门');
  assert.ok(defBlock.includes("providerOptions.piNativeBuiltin === 'true'"), 'isPiNativeSimpleMode 应含 piNativeBuiltin === true 守门');
  assert.ok(defBlock.includes('PI_NATIVE_BUILTIN_IDS.has'), 'isPiNativeSimpleMode 应含 PI_NATIVE_BUILTIN_IDS.has 守门');
  assert.ok(tsx.includes('高级设置与自定义覆写'), '应含折叠区标题「高级设置与自定义覆写」');
  assert.ok(tsx.includes('{isPiNativeSimpleMode ?'), '主视区应按 isPiNativeSimpleMode 分支渲染极简形态');
});

await check('P1c 隐私红线：git diff 新增行（排除 *.snap）+ 未跟踪新文件全文 + 本测试源码 零绝对家目录硬编码', () => {
  const needle = `/home/${'alex'}`; // 运行时拼 needle，避免本文件自身字面出现该绝对路径
  const diff = spawnSync('git', ['-C', REPO_ROOT, 'diff', '--unified=0'], { encoding: 'utf8' });
  assert.equal(diff.status, 0, `git diff 应 exit 0（stderr: ${diff.stderr?.slice(0, 120)}）`);
  let addedLines = 0;
  let currentFile = '';
  let skippedSnap = false;
  for (const line of diff.stdout.split('\n')) {
    const h = /^\+\+\+ b\/(.+)$/.exec(line);
    if (h) { currentFile = h[1]; continue; }
    if (currentFile.endsWith('.snap')) { skippedSnap = true; continue; }
    if (line.startsWith('+') && !line.startsWith('+++')) {
      addedLines += 1;
      assert.ok(!line.includes(needle), `git diff 新增行含隐私硬编码（${currentFile}）：${line.slice(0, 120)}`);
    }
  }
  const untracked = spawnSync('git', ['-C', REPO_ROOT, 'ls-files', '--others', '--exclude-standard'], { encoding: 'utf8' });
  assert.equal(untracked.status, 0, 'git ls-files --others 应 exit 0');
  for (const f of untracked.stdout.split('\n').filter(Boolean)) {
    const content = readFileSync(join(REPO_ROOT, f), 'utf8');
    assert.ok(!content.includes(needle), `未跟踪新文件 ${f} 含隐私硬编码`);
  }
  const self = readFileSync(fileURLToPath(import.meta.url), 'utf8');
  assert.ok(!self.includes(needle), '本测试源码零绝对家目录硬编码（一律 mkdtemp + HOME 注入；契约样例用 /home/u/... 占位）');
  console.log(`  · P1c 扫描范围：diff 新增 ${addedLines} 行${skippedSnap ? '（含 *.snap 跳过）' : ''} + 未跟踪 ${untracked.stdout.split('\n').filter(Boolean).length} 文件`);
});

// ---------------- 收尾：全量进程收割 + 汇总横幅 ----------------

sweepLeftovers();

const total = passed + failures.length;
console.log('');
console.log(`SUMMARY passed=${passed} failed=${failures.length} total=${total}`);
if (failures.length > 0) {
  console.log(`STAGE_048_TESTS_FAILED：失败 ${failures.length} / 共 ${total}`);
  for (const f of failures) console.log(`  ✗ ${f}`);
  try { rmSync(RUN, { recursive: true, force: true }); } catch { console.log(`（失败现场保留：${RUN}）`); }
  process.exit(1);
}
try {
  rmSync(RUN, { recursive: true, force: true });
} catch {
  console.log(`（提示：运行目录清理失败，保留现场：${RUN}）`);
}
console.log(`✓ STAGE_048_TESTS_ALL_GREEN：共 ${total} 项全部通过（隔离目录 ${RUN} 已清理，零残留进程）`);
