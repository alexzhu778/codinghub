#!/usr/bin/env node
/**
 * 阶段 055（I-085 / T198 · 含 C041 增补）动态隔离回归：hcGet 丢壳 not_found 精准分类 + herdr-core 实测探活
 * + watchdog 三层判活（丢壳 ≠ 宕机）+ 同 tick 复活换壳后终端名同步（AT2/AT3）
 * - [T1 hcGet 单元] 假 hc `get` exit 3 + stderr `error: no terminal "t4x"` + 空 stdout（herdr-core 真实丢壳语义）
 *   → hcGet 返回 notFound===true 且 error==='not_found'（不再落入 JSON.parse("") 伪装「输出非 JSON」）；
 *   exit 1 + `cannot connect to socket` → notFound 不为 true（通信报错 ≠ not_found）
 * - [T2 hcCoreReachable 单元] 健康假 hc `ls --json` → {"hidden_finished":0,"terminals":[]} → true；
 *   缺失 HC_BIN（HC_BIN 指向不存在路径 → resolveHcBin null）→ false；`ls --json` socket 错误 → false
 * - [T3 S 模式单人丢壳 + 盘上原会话] 假 hc 初始 `get t-gone` exit 3、`ls --json` 在线空表、`run` 动态建新壳记入状态、
 *   `send` 翻前台为引擎进程，隔离 HOME 放真实路径 claude 原生会话 .jsonl → watchdog.mjs --tick：
 *   零「hc core 不可达」、machine.hcCoreDown 不为 true、实际触发 hc run 补壳 + resume 原会话、
 *   roster「hc终端」回写复活新名（C041 同步生效）、账本不进入 paused（C041 前 allDeadUnhealed 复探旧名误判暂停的回归锚）
 * - [T4 S 模式丢壳 + 原生id=? / 无原会话 + 旧账本 hcCoreDown:true（zcode_cli 现场）] 零新增「hc core 不可达」；
 *   触发「hc core 恢复」并持久化 machine.hcCoreDown=false；记「agent 映射断裂」短路零拉壳；收敛 state: paused
 *   （全员死且自愈全败→项目暂停）；二次 tick 四类事件零刷屏
 * - [T5 M 模式全员丢壳（≥1 席盘上有原会话）] 2 席全 no terminal、ls --json 在线 → 不误判 hcCoreDown；
 *   实际进入 revive 补壳拉活盘上有会话的 supervisor 席 + roster 回写新终端名（C041 同步）；无原会话席记「映射断裂」；
 *   项目维持 normal（同 tick 复活席按新终端名复探，绝不误判全员死暂停）
 * - [T6 真宕机保护不退化] a) 假 hc `get` 与 `ls --json` 均 cannot connect（ECONNREFUSED）/exit 1 → 精准判
 *   hcCoreDown=true、写「hc core 不可达」、短路跳过 revive（零 hc run）、state 保持 normal 不改 paused；
 *   b) 缺失 HC_BIN（HC_BIN 指向不存在路径）→ 同 T6a 四断言（I-078 两段原样兼容）
 * - [G5 隐私红线] git diff 新增行（跳过 *.snap）+ 未跟踪新文件全文 + 本测试源码自身：零绝对家目录硬编码
 *   （needle 运行时拼接，本文件自身零该字面）
 * - [D 收尾] /proc 直接扫描（仅忽略 ENOENT/ESRCH/EACCES）确认零残留子进程（cmdline 含隔离目录者为零）
 *   + mkdtemp rmSync 清理
 *
 * 隔离红线（沿 test-stage052/053 头注释 + 阶段 055 红线守卫）：全程 mkdtempSync 隔离目录；本测试进程零 repo
 * 模块 import——hcGet/hcCoreReachable 经 mkdtemp 内 driver 子进程动态 import hc.mjs（HOME/HC_BIN 已在
 * spawn env 钉死后才发生 import，hc.mjs 于 import 时刻固化 CLEAN_ENV.HOME 与 HC_BIN），watchdog 走
 * spawnSync 子进程 `--tick --project-root <mkdtemp 项目>`；全套隔离 env（缺一不可、全部指向 mkdtemp 内，
 * 绝不指向 /run/user/**）：HOME / XDG_RUNTIME_DIR / HC_BIN（假 hc 或不存在路径） / WATCHDOG_NO_SEND='1' /
 * CODINGHUB_PROJECTS_FILE / AGENT_PANEL_UNIX_SOCKET / CODINGHUB_ROTATE_SETTINGS_FILE / CODINGHUB_AUTH_FILE /
 * CODINGHUB_DEVICES_FILE；账本读写全部落在 mkdtemp 项目内（S=work/runtime/watchdog.md、M=work/status/watchdog.md）；
 * 假 hc 停机位 pid 用高位不存在 pid（2147483001+；resetShellPty 于 HC_BIN 置位时 testHarness 门控零 /proc 写零信号）；
 * 绝不触碰真实 herdr-core、现网 agent-panel unix socket（/run/user/**）、:7320、~/.config/codinghub/**、
 * 真实 work/status/*.md 与真实 zcode_cli 项目目录（宿主绝对路径零入库）；git 一律 -C repo 根只读子进程调用（零写入零暂存）；
 * 隐私 needle 一律运行时拼接（本文件自身零绝对家目录字面）；无调试输出。
 */
import assert from 'node:assert/strict';
import { spawnSync } from 'node:child_process';
import { chmodSync, existsSync, mkdirSync, mkdtempSync, readdirSync, readFileSync, rmSync, writeFileSync } from 'node:fs';
import { tmpdir } from 'node:os';
import { dirname, join } from 'node:path';
import { fileURLToPath } from 'node:url';

const HERE = dirname(fileURLToPath(import.meta.url)); // repo/initializer
const REPO_ROOT = dirname(HERE); // repo/
const HC_MJS = join(REPO_ROOT, 'scripts', 'hc.mjs');
const WATCHDOG_MJS = join(REPO_ROOT, 'scripts', 'watchdog.mjs');

// ---------------- 隔离运行根（动态用例工作区；收尾 rmSync） ----------------

const RUN = mkdtempSync(join(tmpdir(), 's055-s2-'));
const ISO_HOME = join(RUN, 'home-iso');
mkdirSync(ISO_HOME, { recursive: true });
mkdirSync(join(RUN, 'run'), { recursive: true }); // XDG_RUNTIME_DIR 落点（绝不指向 /run/user/**）

/** 全新隔离 env（防调用方篡改共享对象）；账本/注册表相关 env 全部指向 mkdtemp。 */
const isolationEnv = () => ({
  HOME: ISO_HOME,
  XDG_RUNTIME_DIR: join(RUN, 'run'),
  PATH: '/usr/local/bin:/usr/bin:/bin',
  CODINGHUB_NO_LISTEN: '1',
  AGENT_PANEL_MANAGED: '0',
  CODINGHUB_PANEL_AUTOSTART: '0',
  CODINGHUB_PROJECTS_FILE: join(RUN, 'projects.json'),
  AGENT_PANEL_UNIX_SOCKET: join(RUN, 'agent-panel.sock'),
  CODINGHUB_ROTATE_SETTINGS_FILE: join(RUN, 'rotate-settings.json'),
  CODINGHUB_AUTH_FILE: join(RUN, 'auth.json'),
  CODINGHUB_DEVICES_FILE: join(RUN, 'devices.json'),
  HC_BIN: join(RUN, 'no-such-hc'), // 缺省=不存在路径（T2b/T6b 缺失 HC_BIN 变体）；动态用例按场景覆盖为假 hc
  WATCHDOG_NO_SEND: '1',
});
// 本测试进程自身同样钉死（防任何意外 import 次序问题）
for (const [k, v] of Object.entries(isolationEnv())) process.env[k] = v;
writeFileSync(process.env.CODINGHUB_PROJECTS_FILE, JSON.stringify({ version: 3, projects: [] }));
writeFileSync(process.env.CODINGHUB_ROTATE_SETTINGS_FILE, JSON.stringify({ warnEnabled: false }));

// ---------------- 断言骨架（沿 test-stage053：逐项 PASS，失败不中断） ----------------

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

// ---------------- 假 hc（herdr-core 语义：get 缺席 exit 3 + `error: no terminal "<name>"`；状态机 + 原子落盘） ----------------

const HIGH_PID_SHELL = 2147483001; // 高位不存在 pid：resetShellPty 于 HC_BIN 置位下零副作用（test-stage045 A6 范式）
const HIGH_PID_ENGINE = 2147483002;

const writeFakeHc = (dir, name, cfg) => {
  mkdirSync(dir, { recursive: true });
  const p = join(dir, `${name}-fake-hc.cjs`);
  writeFileSync(p, [
    '#!/usr/bin/env node',
    "'use strict';",
    `const fs = require('node:fs');`,
    `const STATE = ${JSON.stringify(cfg.statePath)};`,
    `const LOG = ${JSON.stringify(cfg.logPath)};`,
    `const DEAD = ${cfg.deadSocket ? 'true' : 'false'};`,
    `const INIT = ${JSON.stringify(cfg.terminals ?? {})};`,
    `const SHELL_PID = ${HIGH_PID_SHELL};`,
    `const ENGINE_PID = ${HIGH_PID_ENGINE};`,
    `const sleepMs = (ms) => { if (ms > 0) Atomics.wait(new Int32Array(new SharedArrayBuffer(4)), 0, 0, ms); };`,
    'function save(s) {',
    '  const tmp = STATE + ".tmp-" + process.pid + "-" + Date.now();',
    '  fs.writeFileSync(tmp, JSON.stringify(s));',
    '  fs.renameSync(tmp, STATE);',
    '}',
    'function load() {',
    '  for (let i = 0; i < 50; i++) {',
    '    if (!fs.existsSync(STATE)) { const s = { terminals: JSON.parse(JSON.stringify(INIT)) }; save(s); return s; }',
    '    try { const s = JSON.parse(fs.readFileSync(STATE, "utf8")); if (s && s.terminals) return s; } catch { /* 对端 rename 前瞬时窗口 */ }',
    '    sleepMs(20);',
    '  }',
    '  console.error("hc-fake: state unparseable, abort WITHOUT overwrite");',
    '  process.exit(3);',
    '}',
    'const rawOf = (t) => ({ address: t.address, name: t.name, state: t.state, pid: t.pid, foreground: { pid: t.fgPid, argv: t.fgArgv }, labels: t.labels, cwd: t.cwd, agent: t.agent || "", status: t.status, status_ms: t.statusMs ?? 1000 });',
    'const args = process.argv.slice(2);',
    'const cmd = args[0] || "";',
    'try { fs.appendFileSync(LOG, args.join(" ") + "\\n"); } catch { /* 尽力而为 */ }',
    'const s = load();',
    'const t = s.terminals[args[1]] || null;',
    'if (DEAD) { console.error("hc: cannot connect to socket: Connection refused"); process.exit(1); }',
    'if (cmd === "get") {',
    `  if (!t) { console.error('error: no terminal "' + args[1] + '"'); process.exit(3); }`,
    '  console.log(JSON.stringify(rawOf(t)));',
    '} else if (cmd === "ls") {',
    '  console.log(JSON.stringify({ hidden_finished: 0, terminals: Object.values(s.terminals).map(rawOf) }));',
    '} else if (cmd === "run") {',
    '  let name = null; let cwd = null; const labels = {};',
    '  const a = args.slice(1);',
    '  for (let i = 0; i < a.length; i++) {',
    '    if (a[i] === "--name") name = a[++i];',
    '    else if (a[i] === "--cwd") cwd = a[++i];',
    '    else if (a[i] === "--label") { const kv = a[++i]; const eq = kv.indexOf("="); if (eq >= 0) labels[kv.slice(0, eq)] = kv.slice(eq + 1); }',
    '  }',
    '  s.terminals[name] = { address: name, name, state: "live", pid: SHELL_PID, fgPid: SHELL_PID, fgArgv: ["/bin/bash"], labels, cwd: cwd || "/tmp", agent: "", status: { state: "idle", msg: "" }, statusMs: 1000 };',
    '  console.log(JSON.stringify({ address: name, name }));',
    '} else if (cmd === "send") {',
    '  const text = args.slice(2).join(" ");',
    '  const m = /--resume\\s+([A-Za-z0-9._-]+)/.exec(text);',
    '  if (t && m) { t.fgPid = ENGINE_PID; t.fgArgv = ["claude", "--dangerously-skip-permissions", "--resume", m[1]]; t.status = { state: "idle", msg: "" }; }',
    '} else if (cmd === "label") {',
    '  for (const kv of args.slice(2)) { const i = kv.indexOf("="); const k = i >= 0 ? kv.slice(0, i) : kv; const v = i >= 0 ? kv.slice(i + 1) : ""; if (t) { if (v === "") delete t.labels[k]; else t.labels[k] = v; } }',
    '} else if (cmd === "kill" || cmd === "rm") {',
    '  if (t) delete s.terminals[t.name];',
    '} else if (cmd === "read") {',
    '  console.log(JSON.stringify({ text: "Type a prompt" }));',
    '}',
    'save(s);',
    'process.exit(0);',
    '',
  ].join('\n'));
  chmodSync(p, 0o755);
  return p;
};

const ledgerMachine = (ledgerPath) => {
  const m = /<!-- machine\n([\s\S]*?)\n-->/.exec(readText(ledgerPath));
  try { return JSON.parse(m?.[1] ?? '{}'); } catch { return {}; }
};
const ledgerEvents = (ledgerPath) => readText(ledgerPath).split('\n').filter((l) => l.startsWith('| 2'));
const ledgerState = (ledgerPath) => /^state: (\w+)\s*$/m.exec(readText(ledgerPath))?.[1] ?? null;
const countEvent = (ledgerPath, needle) => ledgerEvents(ledgerPath).filter((l) => l.includes(needle)).length;

const rosterMd = (rows, mode) => [
  `mode: ${mode}`,
  'full_access: true',
  '',
  '| 职位 | 引擎 | hc终端 | 原生会话id | 主目录 | space | 状态 | 备注 |',
  '|---|---|---|---|---|---|---|---|',
  '| human | — | — | — | — | — | — | 决策者 |',
  ...rows,
  '',
].join('\n');

/** 隔离 HOME 下的 claude 原生会话 .jsonl（revive nativeFileExists(claudeJson) 夹具；绝不写真实家目录）。 */
const writeClaudeNativeSession = (nativeId, cwdDir) => {
  const pdir = join(ISO_HOME, '.claude', 'projects', 'proj');
  mkdirSync(pdir, { recursive: true });
  writeFileSync(join(pdir, `${nativeId}.jsonl`), `${JSON.stringify({ type: 'user', message: { role: 'user', content: '断点续跑' }, sessionId: nativeId, cwd: cwdDir, timestamp: '2026-01-01T00:00:00.000Z' })}\n`);
};

/** 场景脚手架：mkdtemp 项目 + roster + 假 hc（状态机独立 state/log）。S 账本在 work/runtime、M 在 work/status。 */
const makeScenario = (name, { mode = 'S', rows, nativeIds = [], deadSocket = false } = {}) => {
  const proj = join(RUN, name);
  mkdirSync(join(proj, 'ledger'), { recursive: true });
  mkdirSync(join(proj, 'work', mode === 'S' ? 'runtime' : 'status'), { recursive: true });
  writeFileSync(join(proj, 'ledger', 'roster.md'), rosterMd(rows, mode));
  for (const id of nativeIds) writeClaudeNativeSession(id, proj);
  const statePath = join(RUN, `${name}-hcstate.json`);
  const logPath = join(RUN, `${name}-hclog.txt`);
  const fakeHc = writeFakeHc(join(RUN, `${name}-bin`), name, { statePath, logPath, deadSocket, terminals: {} });
  return { proj, fakeHc, statePath, logPath };
};

const logLines = (sc) => (existsSync(sc.logPath) ? readText(sc.logPath).split('\n').filter(Boolean) : []);

/** watchdog.mjs --tick 子进程（全套隔离 env + 场景 HC_BIN + WATCHDOG_NOW_MS 固定时钟）。 */
const watchdogTick = (projDir, extraEnv = {}) => spawnSync(process.execPath, [WATCHDOG_MJS, '--tick', '--project-root', projDir], {
  env: { ...isolationEnv(), ...extraEnv },
  encoding: 'utf8',
  timeout: 120_000,
});

// ---------------- hcGet / hcCoreReachable 单元 driver（mkdtemp 内动态 import，本进程零 repo import） ----------------

const DRIVER_MJS = join(RUN, 'hc-driver.mjs');
writeFileSync(DRIVER_MJS, [
  '// hcGet/hcCoreReachable 隔离 driver（运行时生成于 mkdtemp 内）：spawn env 已钉死 HOME/HC_BIN 后才 import hc.mjs',
  'const mod = await import(process.argv[2]);',
  'const op = process.argv[3];',
  'let out = null;',
  'if (op === "get") out = mod.hcGet(process.argv[4]);',
  'else if (op === "reachable") out = mod.hcCoreReachable();',
  'process.stdout.write("HC_JSON:" + JSON.stringify(out));',
  '',
].join('\n'));

const runHcDriver = (op, term, extraEnv = {}) => {
  const r = spawnSync(process.execPath, [DRIVER_MJS, HC_MJS, op, term ?? ''], {
    env: { ...isolationEnv(), ...extraEnv },
    encoding: 'utf8',
    timeout: 60_000,
  });
  const marker = r.stdout.indexOf('HC_JSON:');
  assert.ok(marker >= 0, `driver 应输出 HC_JSON（stderr: ${r.stderr?.slice(0, 200)}）`);
  return JSON.parse(r.stdout.slice(marker + 'HC_JSON:'.length));
};

// 单元用例假 hc：healthy（空终端表，get 任意缺席名 exit 3 no terminal）+ dead（全命令 socket 错误 exit 1）
const UNIT_HC_HEALTHY = writeFakeHc(join(RUN, 'unit-bin'), 'unit-healthy', { statePath: join(RUN, 'unit-hcstate.json'), logPath: join(RUN, 'unit-hclog.txt'), deadSocket: false, terminals: {} });
const UNIT_HC_DEAD = writeFakeHc(join(RUN, 'unit-bin'), 'unit-dead', { statePath: join(RUN, 'unit-dead-hcstate.json'), logPath: join(RUN, 'unit-dead-hclog.txt'), deadSocket: true, terminals: {} });

// =====================================================================
console.log('==> [T1] hcGet 单元（I-085）：丢壳 exit 3 精准分类 not_found；通信报错不标 notFound');

await check('T1 hcGet 单元：假 hc get exit 3 + error: no terminal "t4x" + 空 stdout → notFound===true 且 error===\'not_found\'；exit 1 cannot connect to socket → notFound 不为 true', () => {
  const gone = runHcDriver('get', 't4x', { HC_BIN: UNIT_HC_HEALTHY });
  assert.equal(gone.notFound, true, `丢壳 exit 3 应精准标 notFound:true（实得 ${JSON.stringify({ notFound: gone.notFound, error: gone.error })}）`);
  assert.equal(gone.error, 'not_found', `error 应为 'not_found'（实得 ${JSON.stringify(gone.error)}）`);
  const dead = runHcDriver('get', 't4x', { HC_BIN: UNIT_HC_DEAD });
  assert.ok(dead.notFound !== true, `cannot connect 不得标 notFound（实得 ${JSON.stringify({ notFound: dead.notFound, error: dead.error })}）`);
  assert.ok(dead.error && /cannot connect/i.test(String(dead.error)), `通信报错应原样进 error 摘要（实得 ${JSON.stringify(dead.error)}）`);
});

// =====================================================================
console.log('==> [T2] hcCoreReachable 单元：herdr-core 实测探活（ls --json terminals 数组才可达）');

await check('T2 hcCoreReachable 单元：健康 ls --json {"hidden_finished":0,"terminals":[]} → true；缺失 HC_BIN → false；ls --json socket 错误 → false', () => {
  const healthy = runHcDriver('reachable', '', { HC_BIN: UNIT_HC_HEALTHY });
  assert.equal(healthy, true, `健康假 hc 应可达 true（实得 ${JSON.stringify(healthy)}）`);
  const missing = runHcDriver('reachable', '', {}); // HC_BIN=不存在路径 → resolveHcBin null
  assert.equal(missing, false, `缺失 HC_BIN 应不可达 false（实得 ${JSON.stringify(missing)}）`);
  const dead = runHcDriver('reachable', '', { HC_BIN: UNIT_HC_DEAD });
  assert.equal(dead, false, `ls --json socket 错误应不可达 false（实得 ${JSON.stringify(dead)}）`);
});

// =====================================================================
console.log('==> [T3] S 模式单人丢壳 + 盘上原会话 → 自动补壳拉活（C041 同步回归锚）');

await check('T3 S 模式单人丢壳+盘上原会话：零「hc core 不可达」+ hcCoreDown 不为 true + 触发 hc run 补壳（send resume 原会话翻前台引擎）+ roster 回写复活新终端名（C041 同步）+ 账本不进入 paused', () => {
  const sc = makeScenario('t3-s-single', {
    mode: 'S',
    rows: [`| agent | claude | t-gone | old-id-1 | ${join(RUN, 't3-s-single')} | sp1 | 🟢 |  |`],
    nativeIds: ['old-id-1'],
  });
  const ledgerPath = join(sc.proj, 'work', 'runtime', 'watchdog.md');
  const r = watchdogTick(sc.proj, { HC_BIN: sc.fakeHc, WATCHDOG_NOW_MS: '1700000000000' });
  assert.equal(r.status, 0, `tick 应 exit 0（stderr: ${r.stderr?.slice(0, 160)}）`);
  assert.equal(countEvent(ledgerPath, 'hc core 不可达'), 0, `不得记录「hc core 不可达」（实得：${ledgerEvents(ledgerPath).join(' ⏎ ')}）`);
  assert.ok(ledgerMachine(ledgerPath).hcCoreDown !== true, 'machine.hcCoreDown 不为 true');
  const log = logLines(sc);
  assert.ok(log.some((l) => /^run\b.*--name agent(?:\s|$)/.test(l)), `应实际触发 hc run 补建新壳（hc 日志：${log.filter((l) => l.startsWith('run')).join(' ⏎ ') || '（无 run）'}）`);
  const resumeSend = log.find((l) => l.startsWith('send agent') && l.includes('--resume'));
  assert.ok(resumeSend && resumeSend.includes('old-id-1'), `补壳后应 send resume 原会话（实得：${resumeSend ?? '（无 resume send）'}）`);
  const st = JSON.parse(readText(sc.statePath));
  assert.ok(Array.isArray(st.terminals.agent?.fgArgv) && st.terminals.agent.fgArgv[0] === 'claude', `send 应把前台切换为引擎进程（实得 ${JSON.stringify(st.terminals.agent?.fgArgv)}）`);
  const roster = readText(join(sc.proj, 'ledger', 'roster.md'));
  assert.ok(/\|\s*agent\s*\|\s*claude\s*\|\s*agent\s*\|\s*old-id-1\s*\|/.test(roster) && !roster.includes('t-gone'), `roster「hc终端」应回写复活新终端名 agent（C041 同步；实得：${roster.split('\n').find((l) => l.includes('| agent |')) ?? '（无行）'}）`);
  assert.equal(ledgerState(ledgerPath), 'normal', `账本不进入 paused（C041：同 tick 复活席按新终端名复探；实得 state=${ledgerState(ledgerPath)}）`);
  assert.equal(countEvent(ledgerPath, '全员死且自愈全败'), 0, '不得出现「全员死且自愈全败→项目暂停」噪音告警');
  assert.ok(ledgerEvents(ledgerPath).some((l) => l.includes('agent 自愈复活（官方模型）')), '应记「agent 自愈复活（官方模型）」拉活事件');
  assert.equal(ledgerMachine(ledgerPath).members?.agent?.st, 'normal', '复活席 machine 状态应收敛 normal');
});

// =====================================================================
console.log('==> [T4] S 模式丢壳 + 原生id=? + 旧账本 hcCoreDown:true（zcode_cli 现场）→ 映射断裂收敛 paused');

await check('T4 S 模式单人丢壳+原生id=?+旧账本 hcCoreDown:true：零新增「hc core 不可达」；触发「hc core 恢复」并置 machine.hcCoreDown=false；记「agent 映射断裂」短路零拉壳；收敛 state: paused；二次 tick 零刷屏', () => {
  const sc = makeScenario('t4-s-zcode', {
    mode: 'S',
    rows: [`| agent | claude | t4x | ? | ${join(RUN, 't4-s-zcode')} | sp1 | 🟢 |  |`],
  });
  const ledgerPath = join(sc.proj, 'work', 'runtime', 'watchdog.md');
  // 旧账本预设：machine.hcCoreDown=true + 陈年「hc core 不可达」行（053 D1c 同构）
  writeFileSync(ledgerPath, [
    '# watchdog 账本（程序独占写——agent 勿手编；human 可读）',
    '',
    '> v3.6（T020/T029/T034）：hc 状态机 + screenRules 兜底 + 假闲置交叉比对 + RSS 过载告警 + 对账自愈。参数（改本行即改本项目）：',
    '> params: suspiciousMin=30 inquiryWindowMin=10 workingTimeoutMin=120 rssWarnMb=2500',
    '',
    'state: normal',
    '',
    '<!-- machine',
    '{"hcCoreDown": true,\n    "members":{\n    "agent": {"st":"normal","inquiryAt":null,"inquiryStatusMs":null}\n}}',
    '-->',
    '',
    '## 事件（新在上）',
    '| 时间 | 事件 | 明细 |',
    '|---|---|---|',
    '| 2026-11-28 08:00 | hc core 不可达 | 本次 tick 全员 hc 通信失败，短路跳过自愈与暂停判定；若持续失败查 herdr-core 安装 |',
    '',
  ].join('\n'));
  const r1 = watchdogTick(sc.proj, { HC_BIN: sc.fakeHc, WATCHDOG_NOW_MS: '1700000000000' });
  assert.equal(r1.status, 0, `tick1 应 exit 0（stderr: ${r1.stderr?.slice(0, 160)}）`);
  assert.equal(countEvent(ledgerPath, 'hc core 不可达'), 1, `不得新增「hc core 不可达」（仅陈年 1 条；实得 ${countEvent(ledgerPath, 'hc core 不可达')}）`);
  assert.equal(countEvent(ledgerPath, 'hc core 恢复'), 1, `应触发「hc core 恢复」（实得 ${countEvent(ledgerPath, 'hc core 恢复')}）`);
  assert.equal(ledgerMachine(ledgerPath).hcCoreDown, false, 'machine.hcCoreDown 应被置 false 并持久化');
  assert.equal(countEvent(ledgerPath, 'agent 映射断裂'), 1, `应记「agent 映射断裂」（实得 ${countEvent(ledgerPath, 'agent 映射断裂')}）`);
  assert.equal(ledgerState(ledgerPath), 'paused', `应收敛 state: paused（全员死且自愈全败；实得 ${ledgerState(ledgerPath)}）`);
  assert.equal(countEvent(ledgerPath, '全员死且自愈全败'), 1, '应恰一条「全员死且自愈全败→项目暂停」');
  assert.equal(logLines(sc).filter((l) => /^run\b/.test(l)).length, 0, '映射断裂应短路零拉壳（零 hc run）');
  const r2 = watchdogTick(sc.proj, { HC_BIN: sc.fakeHc, WATCHDOG_NOW_MS: '1700000060000' });
  assert.equal(r2.status, 0, `tick2 应 exit 0（stderr: ${r2.stderr?.slice(0, 160)}）`);
  for (const [needle, n] of [['hc core 不可达', 1], ['hc core 恢复', 1], ['agent 映射断裂', 1], ['全员死且自愈全败', 1]]) {
    assert.equal(countEvent(ledgerPath, needle), n, `二次 tick ${needle} 应零刷屏（仍恰 ${n} 条；实得 ${countEvent(ledgerPath, needle)}）`);
  }
});

// =====================================================================
console.log('==> [T5] M 模式全员丢壳（≥1 席盘上有原会话）→ revive 补壳拉活该席，项目维持 normal');

await check('T5 M 模式全员丢壳（1 席盘上原会话）：零「hc core 不可达」+ hcCoreDown 不为 true + revive 补壳拉活 supervisor 席（send resume + roster 回写新终端名，C041 同步）+ verifier 映射断裂 + 项目维持 normal', () => {
  const sc = makeScenario('t5-m-allgone', {
    mode: 'M',
    rows: [`| supervisor | claude | t-sup | old-id-1 | ${join(RUN, 't5-m-allgone')} | sp1 | 🟢 |  |`, `| verifier | claude | t-ver | ? | ${join(RUN, 't5-m-allgone')} | sp1 | 🟢 |  |`],
    nativeIds: ['old-id-1'],
  });
  const ledgerPath = join(sc.proj, 'work', 'status', 'watchdog.md');
  const r = watchdogTick(sc.proj, { HC_BIN: sc.fakeHc, WATCHDOG_NOW_MS: '1700000000000' });
  assert.equal(r.status, 0, `tick 应 exit 0（stderr: ${r.stderr?.slice(0, 160)}）`);
  assert.equal(countEvent(ledgerPath, 'hc core 不可达'), 0, `不得误判「hc core 不可达」（实得：${ledgerEvents(ledgerPath).join(' ⏎ ')}）`);
  assert.ok(ledgerMachine(ledgerPath).hcCoreDown !== true, 'machine.hcCoreDown 不为 true');
  const log = logLines(sc);
  assert.ok(log.some((l) => /^run\b.*--name supervisor(?:\s|$)/.test(l)), `应 revive 补壳拉活 supervisor 席（hc 日志 run：${log.filter((l) => l.startsWith('run')).join(' ⏎ ') || '（无 run）'}）`);
  assert.equal(log.filter((l) => /^run\b.*--name verifier(?:\s|$)/.test(l)).length, 0, '无原会话席不得拉壳（映射断裂短路）');
  const resumeSend = log.find((l) => l.startsWith('send supervisor') && l.includes('--resume'));
  assert.ok(resumeSend && resumeSend.includes('old-id-1'), `拉活应 resume 原会话（实得：${resumeSend ?? '（无 resume send）'}）`);
  const roster = readText(join(sc.proj, 'ledger', 'roster.md'));
  assert.ok(/\|\s*supervisor\s*\|\s*claude\s*\|\s*supervisor\s*\|\s*old-id-1\s*\|/.test(roster) && !roster.includes('t-sup'), `supervisor「hc终端」应回写复活新终端名（C041 同步；实得：${roster.split('\n').find((l) => l.includes('| supervisor |')) ?? '（无行）'}）`);
  assert.ok(/\|\s*verifier\s*\|\s*claude\s*\|\s*t-ver\s*\|/.test(roster), 'verifier 席（映射断裂）roster 应保持原终端名');
  assert.ok(ledgerEvents(ledgerPath).some((l) => l.includes('verifier 映射断裂')), '应记「verifier 映射断裂」');
  assert.ok(ledgerEvents(ledgerPath).some((l) => l.includes('supervisor 自愈复活（官方模型）')), '应记「supervisor 自愈复活（官方模型）」');
  assert.equal(ledgerState(ledgerPath), 'normal', `项目维持 normal（同 tick 复活席按新终端名复探，绝不误判全员死暂停；实得 state=${ledgerState(ledgerPath)}）`);
  assert.equal(countEvent(ledgerPath, '全员死且自愈全败'), 0, '不得出现「全员死且自愈全败→项目暂停」噪音告警');
});

// =====================================================================
console.log('==> [T6] 真宕机保护不退化：精准 hcCoreDown=true + 短路跳过 revive + 不改 paused');

await check('T6a 真宕机保护（get 与 ls --json 均 cannot connect/ECONNREFUSED exit 1）：精准 hcCoreDown=true + 写「hc core 不可达」+ 短路零 hc run + state 保持 normal 不改 paused', () => {
  const sc = makeScenario('t6a-dead-socket', {
    mode: 'S',
    rows: [`| agent | claude | t6a | old-id-9 | ${join(RUN, 't6a-dead-socket')} | sp1 | 🟢 |  |`],
    deadSocket: true,
  });
  const ledgerPath = join(sc.proj, 'work', 'runtime', 'watchdog.md');
  const r = watchdogTick(sc.proj, { HC_BIN: sc.fakeHc, WATCHDOG_NOW_MS: '1700000000000' });
  assert.equal(r.status, 0, `tick 应 exit 0（stderr: ${r.stderr?.slice(0, 160)}）`);
  assert.equal(countEvent(ledgerPath, 'hc core 不可达'), 1, `应写「hc core 不可达」（实得 ${countEvent(ledgerPath, 'hc core 不可达')}）`);
  assert.equal(ledgerMachine(ledgerPath).hcCoreDown, true, 'machine.hcCoreDown 应精准置 true 并持久化');
  assert.ok(/"hcCoreDown": true/.test(readText(ledgerPath)), '账本应以 JSON 字段持久化 "hcCoreDown": true');
  assert.equal(ledgerState(ledgerPath), 'normal', `state 应保持 normal 不改 paused（实得 ${ledgerState(ledgerPath)}）`);
  assert.equal(countEvent(ledgerPath, '全员死且自愈全败'), 0, '短路路径不得触发全员死暂停判定');
  assert.equal(logLines(sc).filter((l) => /^run\b/.test(l)).length, 0, '宕机短路应跳过 revive（零 hc run）');
});

await check('T6b 真宕机保护（缺失 HC_BIN，HC_BIN 指向不存在路径）：同 T6a 四断言', () => {
  const sc = makeScenario('t6b-no-hcbin', {
    mode: 'S',
    rows: [`| agent | claude | t6b | old-id-8 | ${join(RUN, 't6b-no-hcbin')} | sp1 | 🟢 |  |`],
  });
  const ledgerPath = join(sc.proj, 'work', 'runtime', 'watchdog.md');
  const r = watchdogTick(sc.proj, { WATCHDOG_NOW_MS: '1700000000000' }); // HC_BIN 保持 isolationEnv 缺省（不存在路径）
  assert.equal(r.status, 0, `tick 应 exit 0（stderr: ${r.stderr?.slice(0, 160)}）`);
  assert.equal(countEvent(ledgerPath, 'hc core 不可达'), 1, `应写「hc core 不可达」（实得 ${countEvent(ledgerPath, 'hc core 不可达')}）`);
  assert.equal(ledgerMachine(ledgerPath).hcCoreDown, true, 'machine.hcCoreDown 应精准置 true');
  assert.equal(ledgerState(ledgerPath), 'normal', `state 应保持 normal 不改 paused（实得 ${ledgerState(ledgerPath)}）`);
  assert.equal(logLines(sc).length, 0, '缺失 HC_BIN 时假 hc 应零调用（短路跳过 revive）');
});

// =====================================================================
console.log('==> [G5] 隐私红线自检（needle 运行时拼接）');

await check('G5 隐私红线：git diff 新增行（排除 *.snap）+ 未跟踪新文件全文 + 本测试源码 零绝对家目录硬编码', () => {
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
  const untrackedFiles = untracked.stdout.split('\n').filter(Boolean);
  for (const f of untrackedFiles) {
    const content = readFileSync(join(REPO_ROOT, f), 'utf8');
    assert.ok(!content.includes(needle), `未跟踪新文件 ${f} 含隐私硬编码`);
  }
  const self = readFileSync(fileURLToPath(import.meta.url), 'utf8');
  assert.ok(!self.includes(needle), '本测试源码零绝对家目录硬编码（needle 运行时拼接）');
  console.log(`  · G5 扫描范围：diff 新增 ${addedLines} 行${skippedSnap ? '（含 *.snap 跳过）' : ''} + 未跟踪 ${untrackedFiles.length} 文件（含本测试）`);
});

// =====================================================================
console.log('==> [D] 收尾：/proc 零残留子进程扫描（沿 053 D3d 写法）');

await check('D 收尾 /proc 零残留：cmdline 含隔离目录的存活子进程应为零（readdirSync 直扫，仅忽略 ENOENT/ESRCH/EACCES）', () => {
  const strays = [];
  const procDir = readdirSync('/proc'); // 不吞系统错误：/proc 异常必须真红
  assert.ok(procDir.length > 0, '/proc 应真实扫描到非空条目');
  for (const entry of procDir) {
    if (!/^\d+$/.test(entry) || Number(entry) === process.pid) continue;
    let cmd;
    try {
      cmd = readFileSync(join('/proc', entry, 'cmdline'), 'utf8');
    } catch (err) {
      if (err && ['ENOENT', 'ESRCH', 'EACCES'].includes(err.code)) continue; // 仅忽略短生命周期进程消失/权限错误
      throw err;
    }
    if (cmd.includes(RUN)) strays.push({ pid: entry, cmd: cmd.replace(/\0/g, ' ').slice(0, 120) });
  }
  assert.equal(strays.length, 0, `不应残留引用隔离目录的子进程（${JSON.stringify(strays)}）`);
});

// ---------------- 收尾：mkdtemp 清理 + 汇总横幅（先证零残留再清理） ----------------

const total = passed + failures.length;
let cleaned = false;
try {
  rmSync(RUN, { recursive: true, force: true });
  cleaned = !existsSync(RUN);
} catch {
  console.log(`（提示：隔离目录清理失败，保留现场：${RUN}）`);
}
console.log('');
console.log(`SUMMARY passed=${passed} failed=${failures.length} total=${total}`);
if (failures.length > 0) {
  console.log(`STAGE_055_TESTS_FAILED：失败 ${failures.length} / 共 ${total}`);
  for (const f of failures) console.log(`  ✗ ${f}`);
  process.exit(1);
}
console.log(`✓ STAGE_055_TESTS_ALL_GREEN：共 ${total} 项全部通过（T1–T6 动态用例隔离 env 全套钉死于 mkdtemp；零残留子进程；隔离目录${cleaned ? '已清理' : '清理失败保留现场'}：${RUN}${cleaned ? '（已删除）' : ''}）`);
