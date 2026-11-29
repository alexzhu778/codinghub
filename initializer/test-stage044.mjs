#!/usr/bin/env node
/**
 * 阶段 044（I-055 + R1 文案观察）集成单测（契约 S3 · 验收标准 AT3/AT4）：
 * - [1/3] I-055 后端：initializer/src/scaffold.mjs::resolveMembersFromList 进程内直调（HC_BIN 假 hc +
 *         临时 HOME）——同终端换引擎（claude→pi）argv 直提命中时采用新引擎 id、绝不沿用旧 claude
 *         UUID；同终端换引擎且反查未命中时降级 '?'、仍绝不沿用旧 UUID 且 note 含「id 反查」；
 *         同终端同引擎（启发式未命中）时既有 nativeId 与 note 保留不受破坏；同引擎 argv 直提精确
 *         命中时直提 id 优先于既有值（isExact 优先既有语义）
 * - [2/3] I-055 前端 + R1 文案：initializer/web/index.html 静态校验——renderRoleSlots 漂移检测
 *         （engineDrifted）与实时引擎优先渲染（metaEngine 同时用于 iconHtml 与名称）、漂移 chip
 *         配色与文案逐字、换 Agent 弹窗新文案存在且全文件不再含「保留原终端隔离壳」、最后一个
 *         <script> 提取写临时文件后 node --check 可解析
 * - [3/3] 隐私红线自检（自身源码零绝对家目录路径硬编码、邮箱仅 example.com 域、无真实凭据值）
 *
 * 隔离红线（沿 I-027 / test-stage021 / test-stage042 / test-stage043 头注释）：全程 mkdtemp 隔离目录
 * + 假 hc（HC_BIN 注入；只响应 ls/get 且状态内嵌于场景文件，其余命令仅记日志）。sessions.mjs 在
 * import 时刻固化 CLEAN_ENV.HOME、engines.mjs 的 expandTilde 每次读 homedir()，必须先设
 * process.env.HOME/HC_BIN 再 import 任何 repo 模块，否则会读到真实 ~/.pi/agent/sessions 等宿主
 * 会话库；假 hc 由被测链路同步 spawnSync 拉起、自然退出，收尾 sweepLeftovers 全量兜底；绝不触碰
 * 宿主机现网 7320 / ~/.agent-panel / 真 hc / ~/.kimi-code / 真实 ~/.pi/agent/sessions。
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
const SCAFFOLD_MJS = join(HERE, 'src', 'scaffold.mjs');
const INDEX_HTML = join(HERE, 'web', 'index.html');

const RUN = mkdtempSync(join(tmpdir(), 's044-s3-'));
const HOME_SHARED = join(RUN, 'home-shared');
mkdirSync(HOME_SHARED, { recursive: true });
// 必须先于任何 repo 模块 import：sessions.mjs 在 import 时刻固化 CLEAN_ENV.HOME，engines.mjs 的
// expandTilde 每次读 homedir()。全进程 HOME 收口进运行目录，绝不读宿主真实会话库。
process.env.HOME = HOME_SHARED;

// ---------------- 假 hc（HC_BIN 注入；无状态机，场景文件每调用即时重读——被测链路全同步串行零并发） ----------------

const HC_LOG = join(RUN, 'fake-hc.log');
const HC_STATE = join(RUN, 'fake-hc-scenario.json');
const FAKE_HC = join(RUN, 'fake-hc.cjs');
writeFileSync(
  FAKE_HC,
  [
    '#!' + process.execPath,
    "'use strict';",
    '// 阶段 044 集成测试假 hc：只响应 ls/get（JSON 输出），其余命令仅记日志；场景文件每调用即时重读（同步串行，零并发无锁）。',
    "const fs = require('node:fs');",
    `const STATE = ${JSON.stringify(HC_STATE)};`,
    `const LOG = ${JSON.stringify(HC_LOG)};`,
    'const a = process.argv.slice(2);',
    'let s = {};',
    "try { s = JSON.parse(fs.readFileSync(STATE, 'utf8')); } catch { /* 首调前无场景 */ }",
    "if (a[0] === 'ls') {",
    '  console.log(JSON.stringify({ terminals: s.terminals ?? [] }));',
    "} else if (a[0] === 'get') {",
    '  const t = (s.gets ?? {})[a[1]];',
    "  if (t == null) { console.error('terminal not found'); process.exitCode = 1; }",
    '  else console.log(JSON.stringify(t));',
    '}',
    "try { fs.appendFileSync(LOG, JSON.stringify(a) + '\\n'); } catch { /* 日志尽力而为 */ }",
  ].join('\n'),
);
chmodSync(FAKE_HC, 0o755);
process.env.HC_BIN = FAKE_HC;

const { resolveMembersFromList } = await import(pathToFileURL(SCAFFOLD_MJS).href);

// ---------------- 断言骨架（沿 test-stage021 / 042 / 043：逐项 PASS <id> <名称>，失败不中断） ----------------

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

function setScenario(scenario) {
  writeFileSync(HC_STATE, JSON.stringify(scenario));
}

// ---------------- 进程收割（收尾全量兜底，沿 042 / 043 范式） ----------------

function sweepLeftovers() {
  let entries = [];
  try { entries = readdirSync('/proc'); } catch { return; }
  for (const d of entries) {
    if (!/^\d+$/.test(d)) continue;
    let cmd = '';
    try { cmd = readFileSync(join('/proc', d, 'cmdline'), 'utf8').replace(/\0/g, ' ').trim(); } catch { continue; }
    if (!cmd.includes(RUN)) continue;
    if (cmd.includes('fake-hc')) {
      try { process.kill(Number(d), 'SIGKILL'); } catch { /* 已退 */ }
    }
  }
}

// =====================================================================
console.log('==> [1/3] I-055 后端：resolveMembersFromList 同终端绑定漂移纠错（进程内直调 + 假 hc + 临时 HOME）');

const PROJ_DIR = join(RUN, 'proj'); // 假 hc 终端 cwd（临时目录内，反查链路零读宿主真实路径）
mkdirSync(PROJ_DIR, { recursive: true });
const OLD_UUID = '11111111-2222-3333-4444-555555555555'; // 旧 claude 引擎的原生会话 id 夹具
// 假 hc ls 原始终端（agent:'pi' → engines.json hcAgent 映射引擎 pi；有 engine 故 hcLs 不丢弃、不回落 hc get）
const rawTerm = () => ({ name: 't1', address: 't1', state: 'live', agent: 'pi', cwd: PROJ_DIR });
// 假 hc get 原始载荷（pid=null ⇒ piSessions 反查零读 /proc，行为全由临时 HOME 与 argv 决定）
const rawGet = (argv) => ({ labels: {}, foreground: { pid: null, argv } });

await check('B1 I-055 漂移（claude→pi）argv 直提命中：采用 pi 直提 id，绝不沿用旧 claude UUID', () => {
  setScenario({ terminals: [rawTerm()], gets: { t1: rawGet(['pi', '--session', 'session_pi_1']) } });
  const members = resolveMembersFromList('S', [{ key: 'agent', id: 't1' }], [
    { role: 'agent', engine: 'claude', hcTerm: 't1', nativeId: OLD_UUID, status: '🟢' },
  ]);
  const hcCalls = readText(HC_LOG);
  assert.ok(hcCalls.includes('"ls"') && hcCalls.includes('"get"'), '假 hc 应被真实调用（ls + get）');
  assert.equal(members.length, 1, '应恰解析出 1 名成员');
  const m = members[0];
  assert.equal(m.role, 'agent');
  assert.equal(m.hcTerm, 't1');
  assert.equal(m.engine, 'pi', '引擎应取实时值 pi');
  assert.equal(m.nativeId, 'session_pi_1', `应采用 pi argv 直提 id（实得 ${m.nativeId}）`);
  assert.notEqual(m.nativeId, OLD_UUID, '严禁沿用旧 claude UUID');
  assert.ok(m.note.includes('id 反查') && m.note.includes('argv直提'), `note 应含「id 反查：argv直提」（实得 ${m.note}）`);
  assert.equal(m.status, '🟢', '既有状态应保留');
  assert.equal(m.home, PROJ_DIR, '主目录应取终端实时 cwd');
  assert.ok(!('_heuristic' in m), '_heuristic 内部标记应被清除');
});

await check('B2 I-055 漂移（claude→pi）反查未命中：降级 ?，仍绝不沿用旧 claude UUID，note 含「id 反查」', () => {
  setScenario({ terminals: [rawTerm()], gets: { t1: rawGet(['pi']) } }); // argv 无会话 id；临时 HOME 无 session store
  const members = resolveMembersFromList('S', [{ key: 'agent', id: 't1' }], [
    { role: 'agent', engine: 'claude', hcTerm: 't1', nativeId: OLD_UUID, status: '🟢' },
  ]);
  const m = members[0];
  assert.equal(m.engine, 'pi', '引擎应取实时值 pi');
  assert.equal(m.nativeId, '?', `反查未命中应降级 ?（实得 ${m.nativeId}）`);
  assert.notEqual(m.nativeId, OLD_UUID, '未命中也严禁沿用旧 claude UUID');
  assert.ok(m.note.includes('id 反查'), `note 应含「id 反查」（实得 ${m.note}）`);
});

await check('B3 I-055 同终端同引擎（pi）：启发式未命中时既有 nativeId 与 note 保留不受破坏', () => {
  setScenario({ terminals: [rawTerm()], gets: { t1: rawGet(['pi']) } });
  const members = resolveMembersFromList('S', [{ key: 'agent', id: 't1' }], [
    { role: 'agent', engine: 'pi', hcTerm: 't1', nativeId: 'pi-keep-0001', note: '保留既有原生会话 id', status: '🟢' },
  ]);
  const m = members[0];
  assert.equal(m.engine, 'pi');
  assert.equal(m.nativeId, 'pi-keep-0001', `同绑定既有 id 应保留（实得 ${m.nativeId}）`);
  assert.equal(m.note, '保留既有原生会话 id', '既有 note 应保留');
});

await check('B4 I-055 同引擎 argv 直提精确命中：直提 id 优先于既有值（isExact 优先既有语义）', () => {
  setScenario({ terminals: [rawTerm()], gets: { t1: rawGet(['pi', '--session', 'session_pi_2']) } });
  const members = resolveMembersFromList('S', [{ key: 'agent', id: 't1' }], [
    { role: 'agent', engine: 'pi', hcTerm: 't1', nativeId: 'pi-keep-0002', status: '🟢' },
  ]);
  const m = members[0];
  assert.equal(m.nativeId, 'session_pi_2', `isExact 直提应优先于既有值（实得 ${m.nativeId}）`);
  assert.ok(m.note.includes('id 反查') && m.note.includes('argv直提'), `note 应含「id 反查：argv直提」（实得 ${m.note}）`);
});

// =====================================================================
console.log('==> [2/3] I-055 前端 + R1 文案：web/index.html 静态校验 + <script> 语法');

const html = readText(INDEX_HTML);

await check('F1 漂移检测与实时引擎优先渲染：engineDrifted/metaEngine 定义且 metaEngine 用于 iconHtml 与名称', () => {
  assert.ok(
    html.includes('const engineDrifted = Boolean(matchedSess?.engine && cur.engine && matchedSess.engine !== cur.engine);'),
    'engineDrifted 漂移检测定义应逐字存在（renderRoleSlots 同终端分支）',
  );
  assert.ok(
    html.includes("const metaEngine = engineDrifted ? matchedSess.engine : (cur.engine || matchedSess?.engine || '?');"),
    'metaEngine 应实时引擎优先、台账兜底',
  );
  assert.ok(html.includes('${iconHtml(metaEngine, 14)}'), 'metaEngine 应用于 iconHtml（实时引擎优先渲染）');
  assert.ok(html.includes('<span>${esc(metaEngine)}</span>'), 'metaEngine 应应用于名称展示');
});

await check('F2 漂移 chip 配色与文案逐字，且挂 engineDrifted 条件渲染', () => {
  assert.ok(
    html.includes('style="border-color:#6b4f1b;color:#f2cc60;background:#2b2111"'),
    'chip 黄色警示配色应逐字存在',
  );
  assert.ok(
    html.includes('⚠ 实时引擎已变为 ${esc(matchedSess.engine)}（台账旧值 ${esc(cur.engine)}），点「保存」同步修正'),
    'chip 提示文案应逐字存在',
  );
  assert.ok(
    /\(engineDrifted \? `<span class="id-chip" style="border-color:#6b4f1b/.test(html),
    'chip 应挂在 engineDrifted 三元条件上',
  );
});

await check('F3 换 Agent 弹窗新文案存在，且全文件不再含「保留原终端隔离壳」误导文案', () => {
  assert.ok(
    html.includes('保留当前终端壳；跨 Agent 重生将清理旧隔离标签并按目标 Agent 当前生效默认配置拉起'),
    'index.html:419 新文案应逐字存在',
  );
  assert.ok(!html.includes('保留原终端隔离壳'), '旧误导文案「保留原终端隔离壳」必须全文件清除');
});

await check('F4 <script> 可解析：提取最后一个 <script> 写临时文件后 node --check 通过', () => {
  const scripts = [...html.matchAll(/<script>([\s\S]*?)<\/script>/g)].map((m) => m[1]);
  const js = scripts.at(-1) || '';
  assert.ok(js.length > 0, `应存在 <script> 块（实得 ${scripts.length} 个）`);
  const tmp = join(tmpdir(), `s044-s3-index-${process.pid}.js`);
  try {
    writeFileSync(tmp, js);
    const r = spawnSync(process.execPath, ['--check', tmp], { encoding: 'utf8' });
    assert.equal(r.status, 0, `node --check 应通过：${(r.stderr || '').slice(0, 300)}`);
  } finally {
    try { unlinkSync(tmp); } catch { /* 已删 */ }
  }
});

// =====================================================================
console.log('==> [3/3] 隐私红线自检');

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
  console.log(`STAGE_044_TESTS_FAILED：失败 ${failures.length} / 共 ${total}`);
  for (const f of failures) console.log(`  ✗ ${f}`);
  try { rmSync(RUN, { recursive: true, force: true }); } catch { console.log(`（失败现场保留：${RUN}）`); }
  process.exit(1);
}
try {
  rmSync(RUN, { recursive: true, force: true });
} catch {
  console.log(`（提示：运行目录清理失败，保留现场：${RUN}）`);
}
console.log(`✓ STAGE_044_TESTS_ALL_GREEN：共 ${total} 项全部通过（隔离目录 ${RUN} 已清理，零残留进程）`);
