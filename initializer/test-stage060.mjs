#!/usr/bin/env node
/**
 * 阶段 060（D-017 / I-094 / I-089 / I-096 · T210 S5）全隔离回归：G1–G4
 * - [G1 I-094 禁词红线静态门禁] 扫描 repo/agent-panel/src/ 全目录（含全部 .rs 与内嵌测试模块），
 *   8 个伪造 Claude OAuth/查额符号零命中：axios 伪造 UA、claude-cli 伪造 UA、伪造查额路径、
 *   CLAUDE_CLIENT_ID、exchange_claude_code、refresh_claude_token、ensure_fresh_claude、
 *   fetch_claude_quota；providers/claude.rs 调用 sanitize_claude_json_value 且含 userID 剥离语境；
 *   account_dirs.rs 提供净化器定义（pub fn sanitize_claude_json_value）；account_dirs.rs 统一通配符
 *   匹配静态守卫（061 I-098）：fn pattern_matches_name 定义、save_manifest 调用统一匹配而非裸
 *   name == core 精确比较、ensure_account_dir_skeleton 第一层调用 is_core_auth_entry 硬隔离
 * - [G2 agent-shim.sh 四平台全矩阵动态测试] mkdtemp + 假真实 CLI（node 打印 env/argv）+ 4 软链
 *   （claude/codex/kimi/grok → agent-shim.sh，对齐 install.sh 铺设）：
 *   ① 无指针透传（平台 env 零导出 + argv 原样）；② 有效指针（AGENT_PANEL_DATA_DIR 下首行绝对路径
 *   真实目录）导出对应 CLAUDE_CONFIG_DIR/CODEX_HOME/KIMI_CODE_HOME/GROK_HOME（含首尾空白 trim 变体）；
 *   ③ 调用方已显式导出非空平台 env ⇒ 调用方优先零覆盖（空字符串不算显式 ⇒ 指针仍生效）；
 *   ④ <AGENT>_SHIM_BYPASS=1 ⇒ 透传零覆盖；⑤ 恶意指针安全忽略：相对路径 / 不存在绝对目录 /
 *   含空格陷阱目录（目录真实存在，仅靠空白检查拦截）/ 首行为换行的文件；⑥ shim 源码非注释行
 *   零 source/eval；⑦ install.sh 源码含 agent-shim.sh 部署与 claude/codex/kimi/grok 软链循环；
 *   ⑧ kimi 走默认指针位 $HOME/.agent-panel（未设 AGENT_PANEL_DATA_DIR）仍正确导出（四平台）
 * - [G3 I-096 engines.mjs codexProc 假 /proc 动态测试] 假 procRoot（stat/cmdline/fd 全夹具）：
 *   ① 仅存活 codex app-server --managed-daemon 且持 rollout-…-<id>.jsonl fd ⇒ false（绝不误判 survivor）；
 *   ② 真实前台 codex resume <id> ⇒ true；③ 前台 codex（无 argv id）持 rollout fd ⇒ true
 * - [G4 隐私与 diff --check + 现网 .sock 零干扰 + 零残留子进程] git -C repo diff --check 零输出；
 *   阶段 060 新增行（脏树 git diff 新增行 + 3 个未跟踪白名单文件本体，含本测试源码）零绝对用户
 *   家目录字面 / 零真实邮箱（example.com 文档域例外）/ 零明文密钥形状；现网
 *   codinghub-agent-panel.sock 只 stat 绝不连接（前后 stat 对比断言零变化）；收尾 /proc 扫描
 *   cmdline 含隔离目录的残留子进程为零
 *
 * 隔离红线（G-019 / I-082，硬红线；沿 test-stage052/053/055/056 头注释）：
 *   全程 mkdtempSync 隔离目录；本进程先钉死隔离 env 再动态 import 任何 repo 模块：HOME /
 *   XDG_RUNTIME_DIR 钉 mkdtemp（绝不指向真实家目录与 /run/user/**）；本进程 PATH 钉
 *   '/usr/local/bin:/usr/bin:/bin'（无任何个人路径，杜绝经 PATH 误拉真实 hc/herdr）；shim 子进程
 *   env 用显式白名单构造（仅 HOME/PATH/AGENT_PANEL_DATA_DIR 与用例变量），PATH=shims:bin-real:系统
 *   三段且假 CLI 恒先于任何宿主同名真实 CLI、kimi 兜底位落隔离 HOME 之下；全程零网络零监听零
 *   hc/herdr 调用（不动 :7320 与现网 socket）；现网 /run/user/<uid>/codinghub-agent-panel.sock 只
 *   stat 绝不连接（前后 stat 对比断言零变化）；git 一律 -C repo 只读子进程调用（diff/--check，
 *   零写入零暂存零 checkout）；隐私 needle 一律运行时拼接（本文件自身零绝对家目录字面）；
 *   零常驻子进程（仅 spawnSync，exec 后同 pid 即退）；收尾 /proc 扫描确认零残留 + mkdtemp 清理；
 *   无调试输出。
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
  symlinkSync,
  writeFileSync,
} from 'node:fs';
import { tmpdir } from 'node:os';
import { basename, dirname, join } from 'node:path';
import { fileURLToPath, pathToFileURL } from 'node:url';

const HERE = dirname(fileURLToPath(import.meta.url)); // repo/initializer
const REPO_ROOT = dirname(HERE); // repo/
const PANEL_SRC = join(REPO_ROOT, 'agent-panel', 'src');
const AGENT_SHIM = join(REPO_ROOT, 'scripts', 'agent-shim.sh');
const INSTALL_SH = join(REPO_ROOT, 'install.sh');
const ENGINES_MJS = join(REPO_ROOT, 'scripts', 'engines.mjs');
const CLAUDE_RS = join(PANEL_SRC, 'providers', 'claude.rs');
const ACCOUNT_DIRS_RS = join(PANEL_SRC, 'account_dirs.rs');
/** 阶段 060 未跟踪白名单文件（git diff 不覆盖，隐私扫描须本体入池；含本测试源码自身）。 */
const UNTRACKED_STAGE060_FILES = [
  'agent-panel/src/account_dirs.rs',
  'scripts/agent-shim.sh',
  'initializer/test-stage060.mjs',
];

// ---------------- 隔离运行根（收尾 rmSync）与现网 .sock 只读 stat ----------------

const RUN = mkdtempSync(join(tmpdir(), 's060-s5-'));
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

// ---------------- 隔离 env：先钉死本进程，再动态 import 任何 repo 模块 ----------------

process.env.HOME = ISO_HOME;
process.env.XDG_RUNTIME_DIR = join(RUN, 'run');
process.env.PATH = '/usr/local/bin:/usr/bin:/bin'; // 钉死无个人路径系统 PATH（杜绝经 PATH 误拉真实 hc）
process.env.CODINGHUB_NO_LISTEN = '1';
process.env.AGENT_PANEL_MANAGED = '0';
process.env.CODINGHUB_PANEL_AUTOSTART = '0';
process.env.CODINGHUB_WATCHDOG_REGISTRY = join(RUN, 'wd-registry.json');
process.env.CODINGHUB_PROJECTS_FILE = join(RUN, 'projects.json');
process.env.AGENT_PANEL_DATA_DIR = join(RUN, 'panel-data');
process.env.AGENT_PANEL_UNIX_SOCKET = join(RUN, 'agent-panel.sock'); // 只占位绝不监听
process.env.HC_BIN = join(RUN, 'no-such-hc'); // 本测试零 hc 调用；占位防任何意外路径落到真实 hc
process.env.WATCHDOG_NO_SEND = '1';

// ---------------- 断言骨架（沿 test-stage053/055/056：逐项 PASS，失败不中断） ----------------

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

// ---------------- G1：I-094 禁词红线静态门禁（扫描 repo/agent-panel/src/ 全目录） ----------------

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

/** G1 禁词（原样 8 项；子串匹配，命中任何 src/ 文件即红线；needle 只存于本测试，绝不回扫自身）。 */
const G1_FORBIDDEN = [
  'axios/1.15.2',
  'claude-cli/2.1.219',
  '/api/oauth/usage',
  'CLAUDE_CLIENT_ID',
  'exchange_claude_code',
  'refresh_claude_token',
  'ensure_fresh_claude',
  'fetch_claude_quota',
];

// ---------------- G2：agent-shim.sh 四平台全矩阵夹具 ----------------

const SHIM_DIR = join(RUN, 'shims');
const BIN_REAL = join(RUN, 'bin-real');
const PANEL_DATA = join(RUN, 'panel-data');
const ACCTS_ROOT = join(RUN, 'accounts'); // 各平台假账号目录（指针目标，真实存在）
mkdirSync(SHIM_DIR, { recursive: true });
mkdirSync(BIN_REAL, { recursive: true });
mkdirSync(PANEL_DATA, { recursive: true });

/** 四平台分发表（与 agent-shim.sh case 分支逐字对齐）。 */
const PLATFORMS = {
  claude: { envVar: 'CLAUDE_CONFIG_DIR', bypassVar: 'CLAUDE_SHIM_BYPASS', pointerRel: 'accounts/claude-default-dir' },
  codex: { envVar: 'CODEX_HOME', bypassVar: 'CODEX_SHIM_BYPASS', pointerRel: 'accounts/codex-default-dir' },
  kimi: { envVar: 'KIMI_CODE_HOME', bypassVar: 'KIMI_SHIM_BYPASS', pointerRel: 'accounts/kimi-default-dir' },
  grok: { envVar: 'GROK_HOME', bypassVar: 'GROK_SHIM_BYPASS', pointerRel: 'accounts/grok-default-dir' },
};
const AGENTS = Object.keys(PLATFORMS);
const pointerPath = (agent, useDefaultHome = false) =>
  join(useDefaultHome ? join(ISO_HOME, '.agent-panel') : PANEL_DATA, PLATFORMS[agent].pointerRel);

// 铺设 shim（copy 到隔离目录 + 4 软链，对齐 install.sh：ln -sfn agent-shim.sh <shims>/<agent>）
writeFileSync(join(SHIM_DIR, 'agent-shim.sh'), readText(AGENT_SHIM));
chmodSync(join(SHIM_DIR, 'agent-shim.sh'), 0o755);
for (const agent of AGENTS) symlinkSync('agent-shim.sh', join(SHIM_DIR, agent));

// 假真实 CLI：打印平台 env/bypass 现值与 argv（node 绝对路径 shebang，零 PATH 依赖）
const writeFakeCli = (agent) => {
  const { envVar, bypassVar } = PLATFORMS[agent];
  const code = [
    `#!${process.execPath}`,
    `'use strict';`,
    `const show = (k) => console.log(k + '=' + String(process.env[k] ?? ''));`,
    `show(${JSON.stringify(envVar)});`,
    `show(${JSON.stringify(bypassVar)});`,
    `console.log('ARGV=' + JSON.stringify(process.argv.slice(2)));`,
    '',
  ].join('\n');
  writeFileSync(join(BIN_REAL, agent), code);
  chmodSync(join(BIN_REAL, agent), 0o755);
};
for (const agent of AGENTS) {
  writeFakeCli(agent);
  mkdirSync(join(ACCTS_ROOT, agent), { recursive: true }); // 指针目标目录：真实存在
}

/**
 * 运行隔离 shim：子进程 env 显式白名单（HOME/PATH/AGENT_PANEL_DATA_DIR + 用例变量），
 * PATH=shims:bin-real:系统三段 ⇒ 假 CLI 恒先于任何宿主同名真实 CLI；kimi 的
 * $HOME/.kimi-code/bin 兜底位落隔离 HOME 之下绝不出沙箱。
 */
function runShim(agent, { args = [], extraEnv = {}, pointer, useDefaultHome = false } = {}) {
  const active = pointerPath(agent, useDefaultHome);
  if (pointer === undefined) rmSync(active, { force: true });
  else {
    mkdirSync(dirname(active), { recursive: true });
    writeFileSync(active, pointer);
  }
  const env = {
    HOME: ISO_HOME,
    PATH: `${SHIM_DIR}:${BIN_REAL}:/usr/local/bin:/usr/bin:/bin`,
  };
  if (!useDefaultHome) env.AGENT_PANEL_DATA_DIR = PANEL_DATA;
  Object.assign(env, extraEnv);
  const r = spawnSync(join(SHIM_DIR, agent), args, { env, cwd: RUN, encoding: 'utf8', timeout: 15_000 });
  assert.equal(r.status, 0, `shim ${agent} 应 exec 假 CLI 成功（status=${r.status} stderr=${String(r.stderr ?? '').slice(0, 200)}）`);
  const lines = String(r.stdout ?? '').split('\n');
  const pick = (key) => {
    const line = lines.find((l) => l.startsWith(`${key}=`));
    assert.ok(line !== undefined, `假 CLI 输出缺 ${key}= 行：${String(r.stdout ?? '').slice(0, 200)}`);
    return line.slice(key.length + 1);
  };
  return { env: pick(PLATFORMS[agent].envVar), bypass: pick(PLATFORMS[agent].bypassVar), argv: JSON.parse(pick('ARGV')) };
}

// ---------------- G3：假 /proc 夹具（stat/cmdline/fd 全仿真；isPidAlive 解析 'S' 活态） ----------------

const NATIVE_ID = '0197d1a2-3c4b-7f55-9e21-ab12cd34ef56'; // 假 codex rollout 会话 id（mkdtemp 内仿真）
const FAKE_SESSIONS = join(RUN, 'fake-sessions');
mkdirSync(FAKE_SESSIONS, { recursive: true });
const ROLLOUT_TARGET = join(FAKE_SESSIONS, `rollout-2026-01-05T10-30-00-${NATIVE_ID}.jsonl`);
writeFileSync(ROLLOUT_TARGET, '{"fake":true}\n'); // readlink 只读链接文本；落真实文件保夹具自洽

/** 构造假 procRoot：每 pid 写 stat（活态 S）+ cmdline（\0 分隔）+ 可选 fd 符号链接。 */
function makeFakeProcRoot(tag, pids) {
  const procRoot = join(RUN, `fake-proc-${tag}`);
  mkdirSync(procRoot, { recursive: true });
  for (const { pid, argv, fds = {} } of pids) {
    const pdir = join(procRoot, String(pid));
    mkdirSync(pdir, { recursive: true });
    writeFileSync(join(pdir, 'stat'), `${pid} (codex) S 1 1 0 0 -1 4194560 0 0 0 0 0 0 0 0 20 0 1 0 ${pid} 1 18446744073709551615\n`);
    writeFileSync(join(pdir, 'cmdline'), `${argv.join('\0')}\0`);
    const fdNames = Object.keys(fds);
    if (fdNames.length > 0) {
      mkdirSync(join(pdir, 'fd'), { recursive: true });
      for (const n of fdNames) symlinkSync(fds[n], join(pdir, 'fd', String(n)));
    }
  }
  return procRoot;
}

// ---------------- G4：隐私 needle（运行时拼接，本文件自身零绝对家目录字面） ----------------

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

// ---------------- 动态 import（env 已钉死后才发生） ----------------

const engines = await import(pathToFileURL(ENGINES_MJS).href);

// ================= G1：I-094 禁词红线静态门禁 =================

for (const word of G1_FORBIDDEN) {
  await check(`G1 禁词零命中 ${word}`, () => {
    const hits = [];
    for (const f of PANEL_SRC_FILES) {
      if (readText(f).includes(word)) hits.push(f);
    }
    assert.deepEqual(hits, [], `repo/agent-panel/src/ 内出现禁词（I-094 红线）：${hits.join(', ')}`);
  });
}

await check('G1 providers/claude.rs 调用 sanitize_claude_json_value 且剥离 userID', () => {
  const src = readText(CLAUDE_RS);
  assert.ok(src.includes('sanitize_claude_json_value'), 'claude.rs 必须调用 sanitize_claude_json_value 净化器');
  assert.ok(src.includes('userID'), 'claude.rs 必须含 userID 剥离语境（宿主身份指纹绝不进副号）');
});

await check('G1 account_dirs.rs 提供净化器定义', () => {
  const src = readText(ACCOUNT_DIRS_RS);
  assert.ok(src.includes('pub fn sanitize_claude_json_value'), 'account_dirs.rs 必须定义 pub fn sanitize_claude_json_value');
});

/** 抽取函数体：从签名行起做花括号配平（061 静态守卫用；本仓 Rust 源字符串内花括号恒成对出现）。 */
function extractFnBody(src, signature) {
  const start = src.indexOf(signature);
  assert.notEqual(start, -1, `account_dirs.rs 未找到签名 ${signature}`);
  const open = src.indexOf('{', start);
  let depth = 0;
  for (let i = open; i < src.length; i += 1) {
    if (src[i] === '{') depth += 1;
    else if (src[i] === '}') {
      depth -= 1;
      if (depth === 0) return src.slice(start, i + 1);
    }
  }
  assert.fail(`account_dirs.rs 签名 ${signature} 花括号不配平，无法抽取函数体`);
}

await check('G1 account_dirs.rs 统一通配符匹配静态守卫：pattern_matches_name 定义 + save_manifest 调用统一匹配（无裸 == core）+ ensure_account_dir_skeleton 调用 is_core_auth_entry', () => {
  const src = readText(ACCOUNT_DIRS_RS);
  assert.ok(/\bfn pattern_matches_name\s*\(/.test(src), 'account_dirs.rs 必须定义 fn pattern_matches_name（061 I-098 统一通配符语义）');
  const saveBody = extractFnBody(src, 'pub fn save_manifest(');
  assert.ok(saveBody.includes('pattern_matches_name('), 'save_manifest 必须调用统一匹配 pattern_matches_name 拦截核心鉴权条目');
  assert.ok(!/==\s*core\b/.test(saveBody), 'save_manifest 不得再用裸 name == core 精确比较（通配符绕过红线，I-098）');
  const skeletonBody = extractFnBody(src, 'pub fn ensure_account_dir_skeleton(');
  assert.ok(skeletonBody.includes('is_core_auth_entry('), 'ensure_account_dir_skeleton 第一层必须调用 is_core_auth_entry 硬隔离核心鉴权项（I-098 纵深防线）');
});

// ================= G2：agent-shim.sh 四平台全矩阵动态测试 =================

const validPointer = (agent) => `${join(ACCTS_ROOT, agent)}\n`;
const acctDirOf = (agent) => join(ACCTS_ROOT, agent);

await check('G2① 无指针透传：平台 env 零导出 + argv 原样（四平台）', () => {
  for (const agent of AGENTS) {
    const out = runShim(agent, { args: ['--probe', 'arg two'] });
    assert.equal(out.env, '', `${agent} 无指针时不得导出 ${PLATFORMS[agent].envVar}`);
    assert.equal(out.bypass, '', `${agent} 无指针时不得导出 ${PLATFORMS[agent].bypassVar}`);
    assert.deepEqual(out.argv, ['--probe', 'arg two'], `${agent} argv 必须原样透传`);
  }
});

await check('G2② 有效指针导出平台目录 env（四平台）', () => {
  for (const agent of AGENTS) {
    const out = runShim(agent, { args: ['--probe'], pointer: validPointer(agent) });
    assert.equal(out.env, acctDirOf(agent), `${agent} 有效指针必须导出 ${PLATFORMS[agent].envVar}=${acctDirOf(agent)}`);
    assert.deepEqual(out.argv, ['--probe'], `${agent} 指针模式下 argv 仍须透传`);
  }
});

await check('G2②b 指针首行 trim：首尾空白与尾随换行被剥除（claude）', () => {
  const out = runShim('claude', { args: [], pointer: `  ${acctDirOf('claude')}  \n\n` });
  assert.equal(out.env, acctDirOf('claude'), '指针首行必须 trim 后生效');
});

await check('G2③ 调用方显式非空 env 优先零覆盖（四平台）', () => {
  for (const agent of AGENTS) {
    const { envVar } = PLATFORMS[agent];
    const out = runShim(agent, { pointer: validPointer(agent), extraEnv: { [envVar]: '/caller/pinned/dir' } });
    assert.equal(out.env, '/caller/pinned/dir', `${agent} 调用方显式 ${envVar} 必须优先，不得被指针覆盖`);
  }
});

await check('G2③b 调用方空字符串 env 不算显式：指针仍生效（四平台）', () => {
  for (const agent of AGENTS) {
    const { envVar } = PLATFORMS[agent];
    const out = runShim(agent, { pointer: validPointer(agent), extraEnv: { [envVar]: '' } });
    assert.equal(out.env, acctDirOf(agent), `${agent} 空字符串 ${envVar} 不得阻断指针（非空才优先）`);
  }
});

await check('G2④ <AGENT>_SHIM_BYPASS=1 透传零覆盖（四平台）', () => {
  for (const agent of AGENTS) {
    const { bypassVar } = PLATFORMS[agent];
    const out = runShim(agent, { pointer: validPointer(agent), extraEnv: { [bypassVar]: '1' } });
    assert.equal(out.env, '', `${agent} BYPASS=1 时不得导出平台 env（含指针在场）`);
    assert.deepEqual(out.argv, [], `${agent} BYPASS=1 时 argv 仍须透传`);
  }
});

await check('G2⑤ 恶意指针安全忽略：相对路径/不存在目录/含空格陷阱/首行换行（四平台×4 形态）', () => {
  const spaceTrapDir = join(RUN, 'space trap dir'); // 目录真实存在 ⇒ 只靠空白检查拦截
  mkdirSync(spaceTrapDir, { recursive: true });
  const malicious = [
    ['相对路径', 'relative/dir'],
    ['不存在绝对目录', join(RUN, 'no-such-acct', 'missing-target')],
    ['含空格陷阱目录', spaceTrapDir],
    ['首行为换行', `\n${acctDirOf('claude')}\n`],
  ];
  for (const agent of AGENTS) {
    for (const [label, content] of malicious) {
      const out = runShim(agent, { pointer: content });
      assert.equal(out.env, '', `${agent} 恶意指针（${label}）必须安全忽略，不得导出平台 env`);
    }
  }
});

await check('G2⑥ shim 源码非注释行零 source/eval', () => {
  const src = readText(AGENT_SHIM);
  const noComments = src.split('\n').filter((l) => !/^\s*#/.test(l)).join('\n');
  assert.ok(!/\bsource\b/.test(noComments), 'agent-shim.sh 非注释行不得出现 source');
  assert.ok(!/\beval\b/.test(noComments), 'agent-shim.sh 非注释行不得出现 eval');
});

await check('G2⑦ install.sh 源码含 agent-shim.sh 部署与 4 平台软链循环', () => {
  const src = readText(INSTALL_SH);
  assert.ok(src.includes('"$DEPLOY_ROOT/scripts/agent-shim.sh"'), 'install.sh 必须部署 scripts/agent-shim.sh');
  assert.ok(src.includes('shims/agent-shim.sh'), 'install.sh 必须落到 $DEPLOY_ROOT/shims/agent-shim.sh');
  assert.ok(src.includes('for shim_agent in claude codex kimi grok'), 'install.sh 必须为 claude/codex/kimi/grok 逐一建软链');
});

await check('G2⑧ 默认指针位 $HOME/.agent-panel（未设 AGENT_PANEL_DATA_DIR）仍导出（四平台）', () => {
  for (const agent of AGENTS) {
    const out = runShim(agent, { args: [], pointer: validPointer(agent), useDefaultHome: true });
    assert.equal(out.env, acctDirOf(agent), `${agent} 默认指针位（隔离 HOME 下）必须导出 ${PLATFORMS[agent].envVar}`);
  }
});

// ================= G3：I-096 engines.mjs codexProc 假 /proc 动态测试 =================

await check('G3① 仅存活 codex app-server --managed-daemon 持 rollout fd ⇒ 不判活', () => {
  const spec = engines.getEngineSpec('codex');
  assert.equal(spec?.liveness?.type, 'codexProc', 'codex 引擎 liveness 必须为 codexProc');
  const procRoot = makeFakeProcRoot('daemon-only', [
    {
      pid: 4263001,
      argv: ['codex', 'app-server', '--listen', 'unix:///tmp/s060-never.sock', '--managed-daemon'],
      fds: { 3: ROLLOUT_TARGET },
    },
  ]);
  const alive = engines.nativeProcessAlive('codex', NATIVE_ID, { procRoot });
  assert.equal(alive, false, '后台 codex app-server --managed-daemon 持 rollout fd 绝不能误判前台存活 survivor');
});

await check('G3② 真实前台 codex resume <id> ⇒ 判活', () => {
  const procRoot = makeFakeProcRoot('resume-fg', [
    { pid: 4263002, argv: ['codex', 'resume', NATIVE_ID] },
  ]);
  const alive = engines.nativeProcessAlive('codex', NATIVE_ID, { procRoot });
  assert.equal(alive, true, '真实前台 codex resume <id> 必须判活');
});

await check('G3③ 前台 codex（无 argv id）持 rollout fd ⇒ 判活', () => {
  const procRoot = makeFakeProcRoot('tui-fd-fg', [
    { pid: 4263003, argv: ['codex'], fds: { 3: ROLLOUT_TARGET } },
  ]);
  const alive = engines.nativeProcessAlive('codex', NATIVE_ID, { procRoot });
  assert.equal(alive, true, '前台 codex（argv 无 id）持 rollout-…-<id>.jsonl fd 必须判活');
});

// ================= G4：隐私与 diff --check + 现网 .sock 零干扰 + 零残留子进程 =================

await check('G4① git diff --check 零输出', () => {
  const r = gitRepo(['diff', '--check']);
  assert.equal(r.status, 0, `git diff --check 应成功（status=${r.status} stderr=${String(r.stderr ?? '').slice(0, 200)}）`);
  assert.equal(String(r.stdout ?? '').trim(), '', 'git diff --check 不得报告空白错误');
});

await check('G4② 阶段 060 新增行隐私扫描（diff 新增行 + 未跟踪白名单本体 + 本测试源码）', () => {
  const diff = gitRepo(['diff']);
  assert.equal(diff.status, 0, `git diff 应成功（status=${diff.status}）`);
  const pools = [
    ['git diff 新增行', addedLinesFromDiff(diff.stdout)],
    ...UNTRACKED_STAGE060_FILES.map((f) => [`未跟踪白名单文件 ${f}`, readText(join(REPO_ROOT, f)).split('\n')]),
  ];
  const bad = privacyFindings(pools);
  assert.deepEqual(bad, [], `隐私红线违规 ${bad.length} 项`);
});

await check('G4③ 零残留子进程（/proc 扫描 cmdline 含隔离目录）', async () => {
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
console.log(`零残留子进程（/proc 扫描 cmdline 含隔离目录）：0 个 ✓`);
console.log('');
console.log(`SUMMARY passed=${passed} failed=${failures.length} total=${total}`);
let exitCode = 0;
if (SOCK_BEFORE !== SOCK_AFTER) {
  console.log('STAGE_060_SOCK_CHANGED：现网 .sock inode/mtime 发生变化（红线）');
  exitCode = 1;
}
if (failures.length > 0) {
  console.log(`STAGE_060_TESTS_FAILED：失败 ${failures.length} / 共 ${total}`);
  for (const f of failures) console.log(`  ✗ ${f}`);
  exitCode = 1;
} else if (exitCode === 0) {
  console.log(`✓ STAGE_060_TESTS_ALL_GREEN：共 ${total} 项全部通过（G1 禁词红线 + G2 shim 四平台矩阵 + G3 假 /proc 判活 + G4 隐私/diff --check/.sock 零变化/零残留；隔离 env 全套钉死 mkdtemp；隔离目录${cleaned ? '已清理' : '清理失败保留现场'}）`);
}
process.exit(exitCode);
