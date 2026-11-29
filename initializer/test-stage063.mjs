#!/usr/bin/env node
/**
 * 阶段 063（五平台统一零拷贝登录向导 + 双语 README + I-100 revive --recycle 身份误判修复 · T220–T221 S4）
 * 全隔离回归：G1–G3。
 * - [G1 I-100 动态实证 3 例]（隔离项目根 + 假 HC_BIN + HC_TERMINAL_ID，全程零真实 hc/零网络）：
 *   隔离夹具 ledger/roster.md：首行 `human`（hcTerm 空 → parseRoster 产出 hcTerm:null）+
 *   `leader | agy | t5w` + `supervisor | pi | t59`；假 hc 对 `get t5w` 返回
 *   {"address":"t5w","name":null,...}（未命名终端，复现 I-100 的 null===null 面）、对 `get t59`
 *   返回 {"address":"t59","name":null,"labels":{"codinghub.lifecycle":"rotating"},...}（不触发
 *   真实重启，用 rotating 拒止精准检验权限闸）、对其余终端同样返回 name:null：
 *   ① HC_TERMINAL_ID=t5w 调 `revive.mjs supervisor --recycle` → 必须通过权限检查（不得出现
 *     「权限越界」，不得误判为 "human"），进入后续正常逻辑：rotating 新生拒止 exit 4；
 *   ② HC_TERMINAL_ID=t59 调 `revive.mjs leader --recycle` → 必须被权限检查以 exit 2 拦截
 *     （输出含「权限越界」且识别为 "supervisor"）；
 *   ③ HC_TERMINAL_ID=t99（不在 roster）调 `revive.mjs supervisor --recycle` → 必须被权限检查
 *     以 exit 2 拦截（识别为 "t99" 而非 "human"）。
 *   每例附假 hc 调用日志精确断言（get 序列逐字节核对），实证零真实 hc、只发生预期身份查询。
 * - [G2 五平台统一纯零拷贝与双语 README 静态门禁]：
 *   agents.ts antigravity/claude/codex/kimi/grok 五块全部 supportsZeroCopyAccountDir:true、
 *   supportsWebOAuth:false、supportsOAuthImport:false（claude 另含 supportsQuota:true、
 *   supportsTokenRefresh:false 严格保留）；OAuthLoginModal 零残留 `activeTab === 'zero_copy'`
 *   与「OAuth 网页登录（推荐）」，OAUTH_AGENT_ORDER 过滤含 supportsZeroCopyAccountDir、
 *   ModalTab 仅 'web' | 'paste'、弹窗含「绑定宿主主号」「新建独立副号」双模式卡片；
 *   ImportLiveModal 平台列表排除 !supportsZeroCopyAccountDir + 隔离回退 + D-017 引导提示 +
 *   零 antigravity 特判；ProfilesPage isZeroCopySelected/oauthModalAgent 锁定当前零拷贝平台、
 *   旧快照导入按钮包 {!isZeroCopySelected ? ( 守卫、主按钮「新建 / 绑定账号」、零 setInterval；
 *   README.zh-CN.md 含 D-017 五平台零拷贝专节（绑定宿主主号/新建独立副号/单号多号/原地升级）
 *   且零 zcode；README.md 含 D-017 Zero-Copy 专节（host_default/isolated/single & multi-account）
 *   且链接 README.zh-CN.md 且零 zcode；I-094 8 禁词在 repo/agent-panel/src/ 全目录 0 命中。
 * - [G3 清洁与安全门禁] git diff --check（脏树工作区改动 + 4081f22..HEAD 区间）零输出；
 *   新增行隐私扫描（脏 diff 新增行 + 4081f22..HEAD 新增行 + 本测试源码）零绝对用户家目录字面 /
 *   零真实邮箱（example.com 文档域例外）/ 零明文密钥形状；本测试自身权限 0755；/proc 扫描
 *   cmdline 含隔离目录的残留子进程为零；现网 codinghub-agent-panel.sock 前后 stat 只对比零变化
 *   （只 stat 绝不连接）。
 *
 * 隔离红线（G-019 / I-082，硬红线；沿 test-stage052/053/055/056/060/062 头注释）：
 *   全程 mkdtempSync 隔离目录；本进程先钉死隔离 env 再做任何子进程调用：HOME / TMPDIR /
 *   XDG_RUNTIME_DIR 钉 mkdtemp（绝不指向真实家目录、真实 /tmp 与 /run/user/**）；本进程 PATH 钉
 *   '/usr/local/bin:/usr/bin:/bin'（无任何个人路径，杜绝经 PATH 误拉真实 hc/herdr）；HC_BIN 钉
 *   隔离假脚本；revive 子进程 env 用显式白名单构造（HOME/PATH/XDG_RUNTIME_DIR/HC_BIN/
 *   HC_TERMINAL_ID + TMPDIR），并显式传 --project-root 指向隔离项目根（绝不经 findProjectRoot
 *   向上窜到真实工作台 ledger/roster.md）；假 hc 为纯 sh 脚本（只应答 get、逐调用落隔离 HOME
 *   日志，零网络零 socket 零外部命令）；全程零网络零监听零真实 hc/herdr 调用、零现网 socket
 *   连接（只 stat）；git 一律 -C repo 只读子进程调用（diff/--check，零写入零暂存零 checkout）；
 *   隐私 needle 一律运行时拼接（本文件自身零绝对家目录字面）；零常驻子进程（全部 spawnSync 等
 *   待退出）；收尾 /proc 扫描确认零残留 + mkdtemp 清理；无调试输出。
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
  statSync,
  writeFileSync,
} from 'node:fs';
import { tmpdir } from 'node:os';
import { basename, dirname, join } from 'node:path';
import { fileURLToPath } from 'node:url';
import { parseRoster } from '../scripts/roster.mjs';

const HERE = dirname(fileURLToPath(import.meta.url)); // repo/initializer
const REPO_ROOT = dirname(HERE); // repo/
const SELF_PATH = fileURLToPath(import.meta.url); // 本测试源码（0755 + 隐私自扫对象）
const PANEL_SRC = join(REPO_ROOT, 'agent-panel', 'src');
const AGENTS_TS = join(REPO_ROOT, 'agent-panel', 'web', 'src', 'constants', 'agents.ts');
const OAUTH_TSX = join(REPO_ROOT, 'agent-panel', 'web', 'src', 'components', 'modals', 'OAuthLoginModal.tsx');
const IMPORT_TSX = join(REPO_ROOT, 'agent-panel', 'web', 'src', 'components', 'modals', 'ImportLiveModal.tsx');
const PROFILES_TSX = join(REPO_ROOT, 'agent-panel', 'web', 'src', 'pages', 'ProfilesPage.tsx');
const README_EN = join(REPO_ROOT, 'agent-panel', 'README.md');
const README_ZH = join(REPO_ROOT, 'agent-panel', 'README.zh-CN.md');
const REVIVE_MJS = join(REPO_ROOT, 'scripts', 'revive.mjs');
/** 阶段 063 基线提交（contract base_commit；区间 diff 只读用于隐私池与 --check）。 */
const BASE_COMMIT = '4081f22';
/** 阶段 063 未跟踪白名单文件（git diff 不覆盖，隐私扫描须本体入池；即本测试源码自身）。 */
const UNTRACKED_STAGE063_FILES = ['initializer/test-stage063.mjs'];

// ---------------- 隔离运行根（收尾 rmSync）与现网 .sock 只读 stat ----------------

const RUN = mkdtempSync(join(tmpdir(), 's063-s4-'));
const ISO_HOME = join(RUN, 'home-iso');
const ISO_TMP = join(RUN, 'tmp-iso');
const ISO_XDG_RUN = join(RUN, 'run'); // XDG_RUNTIME_DIR 落点（绝不指向 /run/user/**）
const ISO_ROOT = join(RUN, 'proj'); // 隔离项目根（唯一 ledger/roster.md 夹具）
const HC_CALL_LOG = join(ISO_HOME, '.stage063-hc-calls.log'); // 假 hc 逐调用日志（隔离 HOME 内）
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

// ---------------- 隔离 env：先钉死本进程，再发起任何子进程调用 ----------------

process.env.HOME = ISO_HOME;
process.env.TMPDIR = ISO_TMP;
process.env.XDG_RUNTIME_DIR = ISO_XDG_RUN;
process.env.PATH = '/usr/local/bin:/usr/bin:/bin'; // 钉死无个人路径系统 PATH（node/git 在 /usr/bin）
process.env.HC_BIN = join(RUN, 'no-such-hc'); // 本进程自身零 hc 调用；占位防任何意外路径落到真实 hc

// ---------------- G1 夹具：假 HC_BIN（纯 sh，零网络零 socket）+ 隔离项目 roster ----------------

/** 假 hc：只应答 `get <term>`；每次调用先落 $HOME 日志（$HOME 由 revive 子进程 env 钉在隔离 HOME）。
 *  - t5w（leader 席位）：未命名终端（name:null）——I-100 的 null===null 误判面；
 *  - t59（supervisor 席位）：未命名终端 + codinghub.lifecycle=rotating 标签——
 *    让 revive 通过权限闸后立即被 rotating 拒止（exit 4），绝不触发真实 kill/rm/send。 */
const FAKE_HC = join(RUN, 'fake-hc.sh');
writeFileSync(
  FAKE_HC,
  [
    '#!/bin/sh',
    '# stage063 隔离假 hc（G-019）：只应答 get <term>；逐调用落 $HOME/.stage063-hc-calls.log',
    "printf '%s\\n' \"hc $*\" >> \"$HOME/.stage063-hc-calls.log\"",
    'if [ "$1" = "get" ]; then',
    '  if [ "$2" = "t5w" ]; then',
    "    printf '%s\\n' '{\"address\":\"t5w\",\"name\":null,\"state\":\"live\",\"pid\":42061,\"argv\":[\"agy\"],\"labels\":{}}'",
    '  elif [ "$2" = "t59" ]; then',
    "    printf '%s\\n' '{\"address\":\"t59\",\"name\":null,\"state\":\"live\",\"pid\":42062,\"argv\":[\"pi\"],\"labels\":{\"codinghub.lifecycle\":\"rotating\"}}'",
    '  else',
    "    printf '%s\\n' '{\"address\":\"unknown\",\"name\":null,\"state\":\"live\",\"pid\":42063,\"argv\":[\"sh\"],\"labels\":{}}'",
    '  fi',
    'fi',
    'exit 0',
    '',
  ].join('\n'),
);
chmodSync(FAKE_HC, 0o755);

/** 含 human 空终端首行的 roster 夹具（I-100 现场：首行 hcTerm 解析为 null）。 */
const ROSTER_MD = [
  'mode: M',
  'full_access: true',
  '',
  '| 职位 | 引擎 | hc终端 | 原生会话id | 主目录 | space | 状态 | 备注 |',
  '|---|---|---|---|---|---|---|---|',
  '| human | — | — | — | — | — | — | 宿主机真人（stage063 测试夹具） |',
  '| leader | agy | t5w | nat-leader-063f | — | — | ● | 夹具：leader 席位（未命名 hc 终端 name=null） |',
  '| supervisor | pi | t59 | nat-super-063f | — | — | ● | 夹具：supervisor 席位（rotating 新生标签） |',
  '',
].join('\n');
mkdirSync(ISO_HOME, { recursive: true }); // 假 hc 调用日志落点（$HOME 必须真实存在）
mkdirSync(ISO_TMP, { recursive: true });
mkdirSync(ISO_XDG_RUN, { recursive: true });
mkdirSync(join(ISO_ROOT, 'ledger'), { recursive: true });
writeFileSync(join(ISO_ROOT, 'ledger', 'roster.md'), ROSTER_MD);

/** revive 子进程 env：显式白名单（绝不漏真实家目录/真实 /run/user/**；--project-root 显式指隔离根）。 */
const reviveEnv = (tid) => ({
  HOME: ISO_HOME,
  TMPDIR: ISO_TMP,
  PATH: '/usr/local/bin:/usr/bin:/bin',
  XDG_RUNTIME_DIR: ISO_XDG_RUN,
  HC_BIN: FAKE_HC,
  HC_TERMINAL_ID: tid,
});
const runRevive = (tid, target) =>
  spawnSync('node', [REVIVE_MJS, target, '--recycle', '--project-root', ISO_ROOT], {
    env: reviveEnv(tid),
    cwd: RUN,
    encoding: 'utf8',
    timeout: 30_000,
  });
const resetCallLog = () => rmSync(HC_CALL_LOG, { force: true });
const readCallLog = () => {
  try {
    return readFileSync(HC_CALL_LOG, 'utf8').split('\n').filter((l) => l.trim() !== '');
  } catch {
    return [];
  }
};

// ---------------- 断言骨架（沿 test-stage053/055/056/060/062：逐项 PASS，失败不中断） ----------------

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
const sleep = (ms) => new Promise((r) => setTimeout(r, ms));

function listFilesRecursive(root) {
  const out = [];
  for (const e of readdirSync(root, { withFileTypes: true })) {
    const p = join(root, e.name);
    if (e.isDirectory()) out.push(...listFilesRecursive(p));
    else if (e.isFile()) out.push(p);
  }
  return out.sort();
}
const PANEL_SRC_FILES = listFilesRecursive(PANEL_SRC);

// ================= G1：I-100 revive --recycle 身份判定动态实证 =================

await check('G1夹具 roster 解析形状：human 行 hcTerm=null + leader=t5w + supervisor=t59', () => {
  const roster = parseRoster(ISO_ROOT);
  assert.equal(roster.mode, 'M', '夹具 roster 必须为 M 模式');
  assert.equal(roster.members.length, 3, '夹具 roster 必须恰 3 行成员');
  const [human, leader, supervisor] = roster.members;
  assert.equal(human.role, 'human');
  assert.equal(human.hcTerm, null, 'human 行 hcTerm 必须解析为 null（I-100 误判面）');
  assert.equal(leader.role, 'leader');
  assert.equal(leader.hcTerm, 't5w');
  assert.equal(supervisor.role, 'supervisor');
  assert.equal(supervisor.hcTerm, 't59');
});

await check('G1夹具 假 hc 应答形状：t5w/t59/未知终端均 name=null、t59 带 rotating 标签', () => {
  const r5 = spawnSync(FAKE_HC, ['get', 't5w'], { env: reviveEnv('sanity'), encoding: 'utf8', timeout: 5_000 });
  const j5 = JSON.parse(r5.stdout);
  assert.equal(j5.name, null, 't5w 必须是未命名终端（name:null，I-100 现场）');
  assert.equal(j5.address, 't5w');
  const r59 = spawnSync(FAKE_HC, ['get', 't59'], { env: reviveEnv('sanity'), encoding: 'utf8', timeout: 5_000 });
  const j59 = JSON.parse(r59.stdout);
  assert.equal(j59.name, null);
  assert.equal(j59.labels['codinghub.lifecycle'], 'rotating', 't59 必须带 rotating 新生标签（权限闸后即拒止，零真实重启）');
});

await check('G1① 未命名终端 t5w（leader 席位）执行 supervisor --recycle：不再误判 human，通过权限闸进 rotating 拒止 exit 4', () => {
  resetCallLog();
  const r = runRevive('t5w', 'supervisor');
  const out = `${r.stdout ?? ''}\n${r.stderr ?? ''}`;
  assert.equal(r.status, 4, `应进入 rotating 拒止 exit 4（实际 status=${r.status} stderr=${String(r.stderr ?? '').slice(0, 200)}）；若 exit 2+权限越界即 I-100 复发`);
  assert.ok(!out.includes('权限越界'), '未命名 t5w 不得被误判（不得出现「权限越界」）');
  assert.ok(!out.includes('"human"'), '未命名 t5w 不得被误判为 "human"（I-100 null===null 红线）');
  assert.ok(r.stderr.includes('rotating') && r.stderr.includes('新生'), '必须输出 rotating 新生拒止文案');
  assert.deepEqual(readCallLog(), ['hc get t5w', 'hc get t59'], '假 hc 调用序列必须恰为 get t5w（自证）+ get t59（目标观测）');
});

await check('G1② supervisor（t59）执行 leader --recycle：权限越界 exit 2 拦截且识别为 "supervisor"', () => {
  resetCallLog();
  const r = runRevive('t59', 'leader');
  assert.equal(r.status, 2, `必须被权限检查以 exit 2 拦截（实际 status=${r.status} stderr=${String(r.stderr ?? '').slice(0, 200)}）`);
  assert.ok(r.stderr.includes('权限越界'), '必须输出「权限越界」');
  assert.ok(r.stderr.includes('"supervisor"'), '必须把调用者识别为 "supervisor"');
  assert.deepEqual(readCallLog(), ['hc get t59'], '拦截必须发生在目标观测之前（仅 1 次自证 get）');
});

await check('G1③ 未知终端 t99（不在 roster）执行 supervisor --recycle：exit 2 拦截且识别为 "t99" 而非 "human"', () => {
  resetCallLog();
  const r = runRevive('t99', 'supervisor');
  assert.equal(r.status, 2, `必须被权限检查以 exit 2 拦截（实际 status=${r.status} stderr=${String(r.stderr ?? '').slice(0, 200)}）`);
  assert.ok(r.stderr.includes('权限越界'), '必须输出「权限越界」');
  assert.ok(r.stderr.includes('"t99"'), '必须把调用者识别为终端 id "t99"');
  assert.ok(!r.stderr.includes('"human"'), '未知终端不得借 null===null 误判为 "human"');
  assert.deepEqual(readCallLog(), ['hc get t99'], '假 hc 调用序列必须恰为 get t99');
});

// ================= G2：五平台统一纯零拷贝与双语 README 静态门禁 =================

/** agents.ts 中按 2 空格缩进入口键提取单个平台块（花括号配对；agents.ts 平台块字符串值不含花括号）。 */
function agentBlockOf(src, kind) {
  const marker = `\n  ${kind}: {`;
  const start = src.indexOf(marker);
  assert.notEqual(start, -1, `agents.ts 未找到 ${kind} 入口块`);
  let depth = 0;
  for (let i = start + marker.length - 1; i < src.length; i += 1) {
    if (src[i] === '{') depth += 1;
    else if (src[i] === '}') {
      depth -= 1;
      if (depth === 0) return src.slice(start, i + 1);
    }
  }
  assert.fail(`agents.ts ${kind} 块未找到闭合花括号`);
}

const ZERO_COPY_FIVE = ['antigravity', 'claude', 'codex', 'kimi', 'grok'];
for (const kind of ZERO_COPY_FIVE) {
  await check(`G2 agents.ts ${kind} 块：零拷贝三态统一 true/false/false${kind === 'claude' ? ' + quota/refresh 锚点' : ''}`, () => {
    const block = agentBlockOf(readText(AGENTS_TS), kind);
    assert.ok(block.includes('supportsZeroCopyAccountDir: true'), `${kind} 块必须 supportsZeroCopyAccountDir: true（063 五平台统一）`);
    assert.ok(block.includes('supportsWebOAuth: false'), `${kind} 块 supportsWebOAuth 必须严格 false（旧 Web OAuth 下线）`);
    assert.ok(block.includes('supportsOAuthImport: false'), `${kind} 块 supportsOAuthImport 必须严格 false（粘贴导入下线）`);
    if (kind === 'claude') {
      assert.ok(block.includes('supportsQuota: true'), 'claude 块必须保留 supportsQuota: true（062 原生 statusLine 额度）');
      assert.ok(block.includes('supportsTokenRefresh: false'), 'claude 块必须保留 supportsTokenRefresh: false（I-094 红线）');
    }
  });
}

/** 提取 `const NAME` 声明到首个 `);` 的区域（箭头/单行声明兜底到分号）。 */
function constDeclRegion(src, decl) {
  const start = src.indexOf(decl);
  assert.notEqual(start, -1, `未找到声明 ${decl}`);
  const semi = src.indexOf(';', start);
  return src.slice(start, semi === -1 ? src.length : semi + 1);
}

await check("G2 OAuthLoginModal：零残留 activeTab === 'zero_copy' 与「OAuth 网页登录（推荐）」", () => {
  const src = readText(OAUTH_TSX);
  assert.ok(!src.includes("activeTab === 'zero_copy'"), "不得残留 activeTab === 'zero_copy' 分支（ModalTab 已收口 'web' | 'paste'）");
  assert.ok(!src.includes('OAuth 网页登录（推荐）'), '不得残留「OAuth 网页登录（推荐）」过时文案');
});

await check('G2 OAuthLoginModal：OAUTH_AGENT_ORDER 含 supportsZeroCopyAccountDir 过滤 + ModalTab 仅 web|paste + 双模式卡片', () => {
  const src = readText(OAUTH_TSX);
  const order = constDeclRegion(src, 'const OAUTH_AGENT_ORDER');
  assert.ok(order.includes('supportsZeroCopyAccountDir'), 'OAUTH_AGENT_ORDER 过滤必须包含 supportsZeroCopyAccountDir（五家零拷贝平台全部保留在弹窗切换栏）');
  assert.ok(src.includes("type ModalTab = 'web' | 'paste'"), "ModalTab 必须收口为 'web' | 'paste'（移除 'zero_copy' 分支）");
  assert.ok(src.includes('绑定宿主主号'), '零拷贝向导必须含「绑定宿主主号」模式卡片');
  assert.ok(src.includes('新建独立副号'), '零拷贝向导必须含「新建独立副号」模式卡片');
});

await check('G2 ImportLiveModal：平台列表排除零拷贝五家 + 隔离回退 + D-017 引导 + 零 antigravity 特判', () => {
  const src = readText(IMPORT_TSX);
  assert.ok(src.includes('const IMPORT_LIVE_AGENTS'), '必须存在 IMPORT_LIVE_AGENTS 过滤列表');
  assert.ok(src.includes('!AGENTS[kind].supportsZeroCopyAccountDir'), '平台列表必须排除全部 supportsZeroCopyAccountDir 平台');
  assert.ok(src.includes("IMPORT_LIVE_AGENTS[0] ?? 'gemini'"), 'initialAgent 落入零拷贝平台必须回退 IMPORT_LIVE_AGENTS[0] ?? gemini');
  assert.ok(src.includes('已统一采用 D-017 零拷贝账号目录'), '必须保留五平台 D-017 零拷贝引导提示');
  assert.ok(!src.includes("agent === 'antigravity'"), '不得残留过时的 agent === antigravity 特判');
});

await check('G2 ProfilesPage：零拷贝页签锁定当前平台 + 旧快照导入按钮守卫 + 新建/绑定账号 + 零 setInterval', () => {
  const src = readText(PROFILES_TSX);
  assert.ok(src.includes('selectedMeta?.supportsZeroCopyAccountDir === true'), '必须存在 isZeroCopySelected（selectedMeta.supportsZeroCopyAccountDir === true）');
  const agent = constDeclRegion(src, 'const oauthModalAgent');
  assert.ok(agent.includes('supportsZeroCopyAccountDir'), 'oauthModalAgent 必须识别 supportsZeroCopyAccountDir 平台（精准锁定当前页签，不回落 antigravity）');
  assert.ok(agent.includes('supportsOAuthImport'), 'oauthModalAgent 必须兼顾 supportsOAuthImport 平台');
  const guard = src.indexOf('{!isZeroCopySelected ? (');
  assert.notEqual(guard, -1, '旧快照导入按钮必须包 {!isZeroCopySelected ? ( 守卫（零拷贝平台页签隐藏）');
  const guardedRegion = src.slice(guard, guard + 1200);
  assert.ok(guardedRegion.includes('导入本机当前鉴权'), '「导入本机当前鉴权」按钮必须位于零拷贝守卫分支内');
  assert.ok(src.includes("'新建 / 绑定账号'"), '零拷贝平台页签主按钮必须为「新建 / 绑定账号」');
  assert.ok(!src.includes('setInterval'), 'ProfilesPage 全文不得引入 setInterval');
});

await check('G2 README.zh-CN.md：D-017 五平台零拷贝专节（宿主主号/独立副号/单号多号/原地升级）且零 zcode', () => {
  const src = readText(README_ZH);
  for (const anchor of [
    'D-017 五平台零拷贝账号目录',
    '绑定宿主主号',
    '新建独立副号',
    '单号',
    '多号',
    '1 宿主主号 + N 独立副号',
    '随时可原地追加独立副号',
  ]) {
    assert.ok(src.includes(anchor), `README.zh-CN.md 缺 D-017 专节锚点：${anchor}`);
  }
  assert.ok(!/zcode/i.test(src), 'README.zh-CN.md 不得残留已下线 zcode 平台表述');
});

await check('G2 README.md：D-017 Zero-Copy 专节（host_default/isolated/single & multi-account）+ zh 链接且零 zcode', () => {
  const src = readText(README_EN);
  for (const anchor of [
    'D-017 Zero-Copy Account Directories',
    'host_default',
    'isolated',
    'Single & Multi-Account Modes',
    'multi-account',
    '[README.zh-CN.md](README.zh-CN.md)',
  ]) {
    assert.ok(src.includes(anchor), `README.md 缺 D-017 专节锚点：${anchor}`);
  }
  assert.ok(!/zcode/i.test(src), 'README.md 不得残留已下线 zcode 平台表述');
});

/** G2 禁词（I-094 原样 8 项；子串匹配，命中任何 src/ 文件即红线；needle 只存于本测试，绝不回扫自身）。 */
const G2_FORBIDDEN = [
  'axios/1.15.2',
  'claude-cli/2.1.219',
  '/api/oauth/usage',
  'CLAUDE_CLIENT_ID',
  'exchange_claude_code',
  'refresh_claude_token',
  'ensure_fresh_claude',
  'fetch_claude_quota',
];
for (const word of G2_FORBIDDEN) {
  await check(`G2 禁词零命中 ${word}`, () => {
    const hits = [];
    for (const f of PANEL_SRC_FILES) {
      if (readText(f).includes(word)) hits.push(f);
    }
    assert.deepEqual(hits, [], `repo/agent-panel/src/ 内出现禁词（I-094 红线）：${hits.join(', ')}`);
  });
}

// ================= G3：diff/隐私/进程/socket =================

const gitRepo = (args) => spawnSync('git', ['-C', REPO_ROOT, ...args], { encoding: 'utf8', timeout: 30_000, maxBuffer: 64 * 1024 * 1024 }); // C061：大 diff 输出防 1MiB maxBuffer 溢出（零功能/隐私断言改动）
const addedLinesFromDiff = (stdout) =>
  stdout.split('\n').filter((l) => l.startsWith('+') && !l.startsWith('+++')).map((l) => l.slice(1));

/** 隐私扫描（零绝对用户家目录字面 / 零真实邮箱（example.com 文档域例外）/ 零明文密钥形状）。 */
const privacyFindings = (pools) => {
  const homeRe = /\/home\/[A-Za-z0-9._-]+/; // 运行时正则；任何绝对用户家目录形状均红线
  const usersRe = /\/Users\/[A-Za-z0-9._-]+/;
  const emailRe = /[A-Za-z0-9._%+-]+@[A-Za-z0-9.-]+\.[A-Za-z]{2,}/g;
  const keyRe = /(?:sk|pk)[-][A-Za-z0-9]{20,}/;
  const bad = [];
  for (const [label, lines] of pools) {
    for (const line of lines) {
      if (homeRe.test(line) || usersRe.test(line)) bad.push(`${label} 出现绝对用户家目录字面：${line.slice(0, 120)}`);
      const emails = line.match(emailRe) ?? [];
      for (const e of emails) {
        if (!e.endsWith('example.com')) bad.push(`${label} 邮箱非 example.com 文档域：${e}`);
      }
      if (keyRe.test(line)) bad.push(`${label} 内嵌明文密钥形状：${line.slice(0, 120)}`);
    }
  }
  return bad;
};

/** /proc 扫描：cmdline 含隔离目录路径的进程必须为零（本测试与子进程全部收尾后）。 */
const leftoverProcs = () => {
  const hits = [];
  let entries = [];
  try {
    entries = readdirSync('/proc');
  } catch {
    return hits;
  }
  for (const d of entries) {
    if (!/^\d+$/.test(d)) continue;
    let cmd = '';
    try {
      cmd = readFileSync(`/proc/${d}/cmdline`, 'utf8').replace(/\0/g, ' ');
    } catch {
      continue;
    }
    if (cmd.includes(RUN)) hits.push({ pid: d, cmd: cmd.slice(0, 120) });
  }
  return hits;
};

await check('G3① git diff --check 零输出（脏树工作区改动 + 4081f22..HEAD 区间）', () => {
  const dirty = gitRepo(['diff', '--check']);
  assert.equal(dirty.status, 0, `git diff --check（脏树）应成功（status=${dirty.status} stderr=${String(dirty.stderr ?? '').slice(0, 200)}）`);
  assert.equal(String(dirty.stdout ?? '').trim(), '', '脏树 git diff --check 不得报告空白错误');
  const range = gitRepo(['diff', '--check', `${BASE_COMMIT}..HEAD`]);
  assert.equal(range.status, 0, `git diff --check ${BASE_COMMIT}..HEAD 应成功（status=${range.status}）`);
  assert.equal(String(range.stdout ?? '').trim(), '', `git diff --check ${BASE_COMMIT}..HEAD 不得报告空白错误`);
});

await check('G3② 新增行隐私扫描（脏 diff + 4081f22..HEAD 新增行 + 本测试源码）且本测试 0755', () => {
  const selfMode = statSync(SELF_PATH).mode & 0o777;
  assert.equal(selfMode, 0o755, `本测试源码必须 0755（实际 ${selfMode.toString(8)}）`);
  const dirty = gitRepo(['diff']);
  assert.equal(dirty.status, 0, `git diff 应成功（status=${dirty.status}）`);
  const range = gitRepo(['diff', `${BASE_COMMIT}..HEAD`]);
  assert.equal(range.status, 0, `git diff ${BASE_COMMIT}..HEAD 应成功（status=${range.status}）`);
  const pools = [
    ['git diff 新增行', addedLinesFromDiff(dirty.stdout)],
    [`git diff ${BASE_COMMIT}..HEAD 新增行`, addedLinesFromDiff(range.stdout)],
    ...UNTRACKED_STAGE063_FILES.map((f) => [`未跟踪白名单文件 ${f}`, readText(join(REPO_ROOT, f)).split('\n')]),
  ];
  const bad = privacyFindings(pools);
  assert.deepEqual(bad, [], `隐私红线违规 ${bad.length} 项`);
});

await check('G3③ 零残留子进程（/proc 扫描 cmdline 含隔离目录）', async () => {
  let leftovers = leftoverProcs();
  for (let i = 0; i < 20 && leftovers.length > 0; i += 1) {
    await sleep(200);
    leftovers = leftoverProcs();
  }
  assert.deepEqual(leftovers, [], `检测到残留测试进程：${JSON.stringify(leftovers)}`);
});

// ---------------- 收尾：现网 .sock 前后对比 + 清理 + 汇总（exit 语义） ----------------

const SOCK_AFTER = sockStat();
let cleaned = false;
try {
  rmSync(RUN, { recursive: true, force: true });
  cleaned = !existsSync(RUN);
} catch {
  console.log(`（提示：隔离目录清理失败，保留现场：${RUN}）`);
}

const total = passed + failures.length;
console.log('');
console.log(`现网 ${basename(REAL_SOCK)} stat 前后对比（只 stat 绝不连接）：before=(${SOCK_BEFORE}) after=(${SOCK_AFTER}) ${SOCK_BEFORE === SOCK_AFTER ? '（零变化 ✓）' : '（变化 ✗）'}`);
console.log('');
console.log(`SUMMARY passed=${passed} failed=${failures.length} total=${total}`);
let exitCode = 0;
if (SOCK_BEFORE !== SOCK_AFTER) {
  console.log('STAGE_063_SOCK_CHANGED：现网 .sock inode/mtime 发生变化（红线）');
  exitCode = 1;
}
if (failures.length > 0) {
  console.log(`STAGE_063_TESTS_FAILED：失败 ${failures.length} / 共 ${total}`);
  for (const f of failures) console.log(`  ✗ ${f}`);
  exitCode = 1;
} else if (exitCode === 0) {
  console.log(`✓ STAGE_063_TESTS_ALL_GREEN：共 ${total} 项全部通过（G1 I-100 动态实证 3 例含假 hc 调用日志核对 + G2 五平台三态/纯向导/快照入口/双语 README/8 禁词 + G3 diff/隐私/0755/零残留/socket 零变化；隔离 env 全套钉死 mkdtemp；隔离目录${cleaned ? '已清理' : '清理失败保留现场'}）`);
}
process.exit(exitCode);
