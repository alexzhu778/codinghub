#!/usr/bin/env node
/**
 * 阶段 062（I-093 / I-099 / Claude 原生 statusLine 额度 · T216 S5）全隔离回归：G1–G3
 * - [G1 claude-statusline-hook.sh 动态实测 8 例]（全程隔离 CLAUDE_CONFIG_DIR/TMPDIR/HOME/PATH）：
 *   ① 含 rate_limits.{five_hour,seven_day} 的 stdin JSON → 落盘隔离
 *     CLAUDE_CONFIG_DIR/codinghub-rate-limits.json（权限 0600、键恰为 rate_limits+updated_at、
 *     five_hour/seven_day used_percentage 保真、resets_at 保真、零 cwd/prompt/transcript 泄露）；
 *   ② --chain <mock-downstream.sh> byte-for-byte 无损透传（C047 对抗：payload 带连续 3 个尾随
 *     换行——POSIX 命令替换会把尾随换行剥光的旧缺陷一旦复发即在此爆）且下游 stdout 原样冒出；
 *   ②b --chain 真实形状（紧凑 JSON + 单个尾随换行）同样字节级一致；②c --chain 目标不存在时
 *     优雅退出 0 不报错；
 *   ③ 无 rate_limits 的首次渲染 JSON 不覆盖已有 codinghub-rate-limits.json（字节级哨兵不变）；
 *   ④ CODINGHUB_STATUSLINE_TEE=1 递归守卫立即退出 0 零重写（哨兵不变）；
 *   ⑤ 静态红线：非注释行零 eval / source / sh -c；守卫变量、chmod 600、head -c 262144、
 *     exec "$chain_cmd" 直 exec 逐项在场；
 *   ⑥ 运行中 0600 临时 payload 实测（hold-stdin 抓拍 stat mode）+ 干净退出后零残留（trap 清理）；
 *   ⑦ node 缺失降级（C047 防复发）：PATH 无 node 时钩子仍退出 0、--chain 仍字节级透传、
 *     绝不落盘 rate-limits 文件；无 chain 变体同样退出 0 零写盘；
 *   ⑧ 全部钩子运行收尾后隔离 TMPDIR 内 codinghub-sl-payload.* 残留为零。
 * - [G2 静态与合规门禁] I-094 8 禁词在 repo/agent-panel/src/ 全目录零命中；
 *   agy_quota_daemon.rs 含 tmux_socket / quota_window_target /
 *   screen_needs_onboarding_confirm / ensure_onboarding_dismissed_and_ready / TMUX_PANE_ACCOUNT_OPTION /
 *   三条引导屏关键词（I-093 跳过引导锚点；socket 名锚点已随 064/D-018 四级树演进对齐，
 *   064 起单号单 tmux 由共享 `quota:agy` 四级树取代）；kimi.rs 含 contains_table("thinking") /
 *   contains_table("secondary_model") / remove_secondary_model / pub(crate) apply_kimi_runtime_settings
 *   （I-099 [thinking]/[secondary_model] 落盘与整表移除锚点）；agents.ts claude 块 supportsQuota: true
 *   且 supportsWebOAuth / supportsOAuthImport / supportsTokenRefresh 严格 false + statusLine 说明在场。
 * - [G3 diff/隐私/进程/socket] git -C repo diff --check 零输出；阶段 062 新增行隐私扫描（脏树
 *   git diff 新增行 + 2 个未跟踪白名单文件本体 scripts/claude-statusline-hook.sh 与本测试源码）
 *   零绝对用户家目录字面 / 零真实邮箱（example.com 文档域例外）/ 零明文密钥形状；/proc 扫描
 *   cmdline 含隔离目录的残留子进程为零；现网 codinghub-agent-panel.sock 前后 stat 只对比零变化
 *   （只 stat 绝不连接）。
 *
 * 隔离红线（G-019 / I-082，硬红线；沿 test-stage052/053/055/056/060 头注释）：
 *   全程 mkdtempSync 隔离目录；本进程先钉死隔离 env 再做任何子进程调用：HOME / TMPDIR /
 *   XDG_RUNTIME_DIR 钉 mkdtemp（绝不指向真实家目录、真实 /tmp 与 /run/user/**）；本进程 PATH 钉
 *   '/usr/local/bin:/usr/bin:/bin'（无任何个人路径，杜绝经 PATH 误拉真实 hc/herdr）；钩子子进程
 *   env 用显式白名单构造（HOME/PATH/CLAUDE_CONFIG_DIR/TMPDIR 与用例变量）；node 缺失降级用例的
 *   PATH 仅含夹具 fakebin（mktemp/chmod/head/cat/rm 符号链接，刻意无 node）；全程零网络零监听零
 *   hc/herdr 调用、零真实 tmux（只做静态锚点，不 spawn tmux）、零现网 socket 连接（只 stat）；
 *   git 一律 -C repo 只读子进程调用（diff/--check，零写入零暂存零 checkout）；隐私 needle 一律
 *   运行时拼接（本文件自身零绝对家目录字面）；零常驻子进程（spawnSync 为主，唯一 spawn 用例
 *   收尾 end stdin 等待退出）；收尾 /proc 扫描确认零残留 + mkdtemp 清理；无调试输出。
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
  symlinkSync,
  writeFileSync,
} from 'node:fs';
import { tmpdir } from 'node:os';
import { basename, dirname, join } from 'node:path';
import { fileURLToPath } from 'node:url';

const HERE = dirname(fileURLToPath(import.meta.url)); // repo/initializer
const REPO_ROOT = dirname(HERE); // repo/
const PANEL_SRC = join(REPO_ROOT, 'agent-panel', 'src');
const HOOK_SH = join(REPO_ROOT, 'scripts', 'claude-statusline-hook.sh');
const AGY_RS = join(PANEL_SRC, 'agy_quota_daemon.rs');
const KIMI_RS = join(PANEL_SRC, 'providers', 'kimi.rs');
const AGENTS_TS = join(REPO_ROOT, 'agent-panel', 'web', 'src', 'constants', 'agents.ts');
/** 阶段 062 未跟踪白名单文件（git diff 不覆盖，隐私扫描须本体入池；含本测试源码自身）。 */
const UNTRACKED_STAGE062_FILES = [
  'scripts/claude-statusline-hook.sh',
  'initializer/test-stage062.mjs',
];

// ---------------- 隔离运行根（收尾 rmSync）与现网 .sock 只读 stat ----------------

const RUN = mkdtempSync(join(tmpdir(), 's062-s5-'));
const ISO_HOME = join(RUN, 'home-iso');
const ISO_TMP = join(RUN, 'tmp-iso'); // 钩子 0600 payload 临时文件落点（残留在此断言，绝不污染真实 /tmp）
mkdirSync(ISO_HOME, { recursive: true });
mkdirSync(ISO_TMP, { recursive: true });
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

// ---------------- 隔离 env：先钉死本进程，再发起任何子进程调用 ----------------

process.env.HOME = ISO_HOME;
process.env.TMPDIR = ISO_TMP;
process.env.XDG_RUNTIME_DIR = join(RUN, 'run');
process.env.PATH = '/usr/local/bin:/usr/bin:/bin'; // 钉死无个人路径系统 PATH（node 在 /usr/bin，供钩子用例命中）
process.env.CODINGHUB_NO_LISTEN = '1';
process.env.WATCHDOG_NO_SEND = '1';
process.env.HC_BIN = join(RUN, 'no-such-hc'); // 本测试零 hc 调用；占位防任何意外路径落到真实 hc

// ---------------- 断言骨架（沿 test-stage053/055/056/060：逐项 PASS，失败不中断） ----------------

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

// ---------------- G1：claude-statusline-hook.sh 动态实测夹具 ----------------

/** 钩子子进程 env：显式白名单（HOME/PATH/TMPDIR/CLAUDE_CONFIG_DIR + 用例变量），绝不漏真实家目录。 */
const hookEnv = (configDir, extra = {}) => ({
  HOME: ISO_HOME,
  TMPDIR: ISO_TMP,
  PATH: '/usr/local/bin:/usr/bin:/bin',
  CLAUDE_CONFIG_DIR: configDir,
  ...extra,
});

/** 运行隔离钩子（encoding buffer 保字节级断言；configDir 由本夹具预先创建）。 */
const runHook = ({ args = [], input, configDir, extraEnv = {}, timeout = 15_000 }) => {
  mkdirSync(configDir, { recursive: true });
  const r = spawnSync(HOOK_SH, args, {
    env: hookEnv(configDir, extraEnv),
    cwd: RUN,
    input,
    encoding: 'buffer',
    timeout,
  });
  assert.ok(r.error === undefined, `钩子 spawn 失败：${String(r.error)}`);
  return r;
};

const ratesFileOf = (configDir) => join(configDir, 'codinghub-rate-limits.json');
/** 钩子 060 payload 临时文件残留扫描（仅隔离 ISO_TMP，绝不触碰真实 /tmp）。 */
const payloadResidue = () => {
  try {
    return readdirSync(ISO_TMP).filter((n) => n.startsWith('codinghub-sl-payload.'));
  } catch {
    return [];
  }
};
const assertNoResidue = (label) => {
  assert.deepEqual(payloadResidue(), [], `${label}：隔离 TMPDIR 内钩子 payload 临时文件残留必须为零`);
};

/** 合成 rate_limits stdin（Claude Code 真实形状：JSON + 尾随换行）；LEAK_* 为泄露检测诱饵。 */
const RATES_BODY = {
  session_id: 'sess-062-isolated',
  cwd: '/LEAK_CWD_MARKER/deep',
  transcript_path: '/LEAK_TRANSCRIPT_MARKER/file.jsonl',
  prompt: 'LEAK_PROMPT_MARKER secret question',
  model: { display_name: 'Claude' },
  rate_limits: {
    five_hour: { used_percentage: 25, resets_at: '2026-01-01T00:00:00.000Z' },
    seven_day: { used_percentage: 60 },
  },
};
const FIRST_RENDER_BODY = {
  session_id: 'sess-062-isolated',
  cwd: '/LEAK_CWD_MARKER/deep',
  transcript_path: '/LEAK_TRANSCRIPT_MARKER/file.jsonl',
  prompt: 'LEAK_PROMPT_MARKER secret question',
  model: { display_name: 'Claude' },
}; // 首次渲染前：无 rate_limits 键
const LEAK_NEEDLES = ['LEAK_CWD_MARKER', 'LEAK_TRANSCRIPT_MARKER', 'LEAK_PROMPT_MARKER', 'cwd', 'prompt', 'transcript'];

/** byte-for-byte 哨兵（含尾随换行的既有读数），清空后写入。 */
const SENTINEL_BYTES = Buffer.from(
  '{"rate_limits":{"five_hour":{"used_percentage":10}},"updated_at":"SENTINEL_V1"}\n',
  'utf8',
);
const writeSentinel = (configDir) => {
  mkdirSync(configDir, { recursive: true });
  writeFileSync(ratesFileOf(configDir), SENTINEL_BYTES);
};

// mock 下游 statusLine：stdin 原样落 $CHAIN_OUT 文件 + stdout 冒标记（经 exec 直替换，零二次解析）
const CHAIN_SH = join(RUN, 'mock-downstream.sh');
const CHAIN_OUT = join(RUN, 'chain-out.bin');
writeFileSync(CHAIN_SH, '#!/bin/sh\ncat > "$CHAIN_OUT"\nprintf \'DOWNSTREAM_STDOUT_MARKER\\n\'\n');
chmodSync(CHAIN_SH, 0o755);

// node 缺失降级夹具：fakebin 仅含钩子 shell 依赖的 5 个外部工具，刻意无 node
const FAKEBIN = join(RUN, 'fakebin');
mkdirSync(FAKEBIN, { recursive: true });
for (const util of ['mktemp', 'chmod', 'head', 'cat', 'rm']) {
  const found = ['/usr/bin', '/bin'].map((d) => join(d, util)).find((p) => existsSync(p));
  assert.ok(found, `fakebin 夹具无法定位系统工具 ${util}`);
  symlinkSync(found, join(FAKEBIN, util));
}

// ---------------- G2/G3：静态扫描与隐私夹具 ----------------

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

/** G2 禁词（原样 8 项；子串匹配，命中任何 src/ 文件即红线；needle 只存于本测试，绝不回扫自身）。 */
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

// ================= G1：claude-statusline-hook.sh 动态实测 =================

await check('G1① 含 rate_limits 的 stdin → 隔离 CLAUDE_CONFIG_DIR 落盘（0600/仅 rate_limits+updated_at/零泄露）', () => {
  const cfg = join(RUN, 'claude-cfg-1');
  const wire = Buffer.from(`${JSON.stringify(RATES_BODY)}\n`, 'utf8');
  const r = runHook({ input: wire, configDir: cfg });
  assert.equal(r.status, 0, `钩子应退出 0（status=${r.status} stderr=${String(r.stderr ?? '').slice(0, 200)}）`);
  const file = ratesFileOf(cfg);
  assert.ok(existsSync(file), 'codinghub-rate-limits.json 必须落盘');
  const mode = statSync(file).mode & 0o777;
  assert.equal(mode, 0o600, `落盘文件权限必须 0600（实际 ${mode.toString(8)}）`);
  const raw = readFileSync(file);
  const parsed = JSON.parse(raw.toString('utf8'));
  assert.deepEqual(Object.keys(parsed).sort(), ['rate_limits', 'updated_at'], '只许含 rate_limits+updated_at 两键');
  assert.equal(parsed.rate_limits.five_hour.used_percentage, 25, 'five_hour.used_percentage 必须保真');
  assert.equal(parsed.rate_limits.seven_day.used_percentage, 60, 'seven_day.used_percentage 必须保真');
  assert.equal(parsed.rate_limits.five_hour.resets_at, '2026-01-01T00:00:00.000Z', 'resets_at 必须保真');
  assert.ok(typeof parsed.updated_at === 'string' && parsed.updated_at.length > 0, 'updated_at 必须为非空字符串');
  const rawText = raw.toString('utf8');
  for (const needle of LEAK_NEEDLES) {
    assert.ok(!rawText.includes(needle), `落盘文件泄露红线词 ${needle}（绝不落 cwd/prompt/transcript）`);
  }
  assertNoResidue('G1①');
});

await check('G1② --chain byte-for-byte 无损透传（连续 3 个尾随换行对抗，C047）+ 下游 stdout 冒出', () => {
  const cfg = join(RUN, 'claude-cfg-2');
  // C047 对抗：POSIX 命令替换会剥掉全部尾随换行；旧实现复发时此处字节级比对必爆
  const wire = Buffer.from(`${JSON.stringify(RATES_BODY)}\n\n\n`, 'utf8');
  rmSync(CHAIN_OUT, { force: true });
  const r = runHook({ args: ['--chain', CHAIN_SH], input: wire, configDir: cfg, extraEnv: { CHAIN_OUT } });
  assert.equal(r.status, 0, `钩子应退出 0（status=${r.status} stderr=${String(r.stderr ?? '').slice(0, 200)}）`);
  assert.ok(existsSync(CHAIN_OUT), '下游必须收到透传数据');
  const got = readFileSync(CHAIN_OUT);
  assert.ok(got.equals(wire), `透传必须字节级一致（期望 ${wire.length}B 实得 ${got.length}B）`);
  assert.deepEqual(
    r.stdout,
    Buffer.from('DOWNSTREAM_STDOUT_MARKER\n', 'utf8'),
    '下游 stdout 必须原样冒给钩子调用方',
  );
  assertNoResidue('G1②');
});

await check('G1②b --chain 真实形状（紧凑 JSON + 单尾随换行）字节级一致', () => {
  const cfg = join(RUN, 'claude-cfg-2b');
  const wire = Buffer.from(`${JSON.stringify(RATES_BODY)}\n`, 'utf8');
  rmSync(CHAIN_OUT, { force: true });
  const r = runHook({ args: ['--chain', CHAIN_SH], input: wire, configDir: cfg, extraEnv: { CHAIN_OUT } });
  assert.equal(r.status, 0, `钩子应退出 0（status=${r.status}）`);
  assert.ok(readFileSync(CHAIN_OUT).equals(wire), '单尾随换行 payload 必须字节级一致透传');
  assertNoResidue('G1②b');
});

await check('G1②c --chain 目标不存在 → 优雅退出 0 不报错', () => {
  const cfg = join(RUN, 'claude-cfg-2c');
  const wire = Buffer.from(`${JSON.stringify(FIRST_RENDER_BODY)}\n`, 'utf8');
  const r = runHook({ args: ['--chain', join(RUN, 'no-such-downstream.sh')], input: wire, configDir: cfg });
  assert.equal(r.status, 0, `链式目标缺失时必须优雅退出 0（status=${r.status}）`);
  assertNoResidue('G1②c');
});

await check('G1③ 无 rate_limits 的首次渲染 JSON 不覆盖已有读数（哨兵字节级不变）', () => {
  const cfg = join(RUN, 'claude-cfg-3');
  writeSentinel(cfg);
  const wire = Buffer.from(`${JSON.stringify(FIRST_RENDER_BODY)}\n`, 'utf8');
  const r = runHook({ input: wire, configDir: cfg });
  assert.equal(r.status, 0, `钩子应退出 0（status=${r.status}）`);
  assert.ok(readFileSync(ratesFileOf(cfg)).equals(SENTINEL_BYTES), '首次渲染（无 rate_limits）绝不覆盖已有读数');
  assertNoResidue('G1③');
});

await check('G1④ CODINGHUB_STATUSLINE_TEE=1 递归守卫立即退出 0 零重写', () => {
  const cfg = join(RUN, 'claude-cfg-4');
  writeSentinel(cfg);
  const wire = Buffer.from(`${JSON.stringify(RATES_BODY)}\n`, 'utf8');
  const r = runHook({ input: wire, configDir: cfg, extraEnv: { CODINGHUB_STATUSLINE_TEE: '1' } });
  assert.equal(r.status, 0, `守卫命中必须立即退出 0（status=${r.status}）`);
  assert.ok(readFileSync(ratesFileOf(cfg)).equals(SENTINEL_BYTES), '递归守卫命中时零重写（哨兵不变）');
  assertNoResidue('G1④');
});

await check('G1⑤ 钩子源码静态红线：非注释行零 eval/source/sh -c；守卫/chmod 600/head 限量/直 exec 在场', () => {
  const src = readText(HOOK_SH);
  const noComments = src.split('\n').filter((l) => !/^\s*#/.test(l)).join('\n');
  assert.ok(!/\beval\b/.test(noComments), '钩子非注释行不得出现 eval');
  assert.ok(!/\bsource\b/.test(noComments), '钩子非注释行不得出现 source');
  assert.ok(!/sh\s+-c/.test(noComments), '钩子非注释行不得经 sh -c 二次解析（--chain 必须直 exec）');
  assert.ok(src.includes('CODINGHUB_STATUSLINE_TEE'), '递归守卫变量必须在场');
  assert.ok(src.includes('chmod 600'), 'payload 临时文件必须 chmod 600');
  assert.ok(src.includes('head -c 262144'), 'stdin 限量 256KiB 必须在场');
  assert.ok(src.includes('exec "$chain_cmd"'), '--chain 必须直接 exec 单一可执行路径');
});

await check('G1⑥ 运行中 0600 临时 payload 实测（hold-stdin 抓拍）+ 干净退出零残留（trap）', async () => {
  const cfg = join(RUN, 'claude-cfg-6');
  mkdirSync(cfg, { recursive: true });
  const child = spawn(HOOK_SH, [], {
    env: hookEnv(cfg),
    cwd: RUN,
    stdio: ['pipe', 'ignore', 'pipe'],
  });
  let spawnErr = '';
  child.on('error', (e) => {
    spawnErr = String(e);
  });
  let stderrText = '';
  child.stderr.on('data', (d) => {
    stderrText += String(d);
  });
  child.stdin.write(Buffer.from(`${JSON.stringify(FIRST_RENDER_BODY)}\n`, 'utf8')); // 无 rate_limits ⇒ 收尾绝不写盘
  // hold-stdin：head 阻塞在限量读取上，payload 临时文件稳定存活，抓拍其权限位
  let observedMode = null;
  for (let i = 0; i < 40 && observedMode === null; i += 1) {
    await sleep(50);
    const hits = payloadResidue();
    if (hits.length > 0) observedMode = statSync(join(ISO_TMP, hits[0])).mode & 0o777;
  }
  assert.ok(observedMode !== null, `运行中未观测到 payload 临时文件（stderr=${stderrText.slice(0, 200)} ${spawnErr}）`);
  assert.equal(observedMode, 0o600, `运行中 payload 临时文件权限必须 0600（实际 ${observedMode?.toString(8)}）`);
  child.stdin.end(); // 干净收尾：head EOF → node 静默 → trap 清理 → 退出 0
  const exit = await new Promise((resolve, reject) => {
    const t = setTimeout(() => reject(new Error('钩子 hold-stdin 用例 15s 未退出')), 15_000);
    child.on('exit', (code) => {
      clearTimeout(t);
      resolve(code);
    });
  });
  assert.equal(exit, 0, `钩子应干净退出 0（实际 ${exit}）`);
  assertNoResidue('G1⑥');
});

await check('G1⑦ node 缺失降级（C047 防复发）：chain 仍字节级透传 + 零落盘 + 退出 0', () => {
  const cfgChain = join(RUN, 'claude-cfg-7a');
  const wire = Buffer.from(`${JSON.stringify(RATES_BODY)}\n\n\n`, 'utf8');
  rmSync(CHAIN_OUT, { force: true });
  const r1 = runHook({
    args: ['--chain', CHAIN_SH],
    input: wire,
    configDir: cfgChain,
    extraEnv: { CHAIN_OUT, PATH: FAKEBIN },
  });
  assert.equal(r1.status, 0, `node 缺失时钩子必须退出 0（status=${r1.status} stderr=${String(r1.stderr ?? '').slice(0, 200)}）`);
  assert.ok(readFileSync(CHAIN_OUT).equals(wire), 'node 缺失时 --chain 仍必须字节级无损透传');
  assert.ok(!existsSync(ratesFileOf(cfgChain)), 'node 缺失时绝不落盘 rate-limits 文件');
  const cfgPlain = join(RUN, 'claude-cfg-7b');
  const r2 = runHook({ input: wire, configDir: cfgPlain, extraEnv: { PATH: FAKEBIN } });
  assert.equal(r2.status, 0, `node 缺失（无 chain）必须退出 0（status=${r2.status}）`);
  assert.ok(!existsSync(ratesFileOf(cfgPlain)), 'node 缺失（无 chain）绝不落盘');
  assertNoResidue('G1⑦');
});

await check('G1⑧ 全部钩子运行收尾后隔离 TMPDIR 内 payload 残留为零', () => {
  assertNoResidue('G1⑧');
});

// ================= G2：静态与合规门禁 =================

for (const word of G2_FORBIDDEN) {
  await check(`G2 禁词零命中 ${word}`, () => {
    const hits = [];
    for (const f of PANEL_SRC_FILES) {
      if (readText(f).includes(word)) hits.push(f);
    }
    assert.deepEqual(hits, [], `repo/agent-panel/src/ 内出现禁词（I-094 红线）：${hits.join(', ')}`);
  });
}

await check('G2 agy_quota_daemon.rs D-018 四级树 tmux + 跳过引导静态锚点（I-093；064 对齐）', () => {
  const src = readText(AGY_RS);
  for (const anchor of [
    'pub fn profile_id8',
    'pub fn tmux_socket',
    'pub fn quota_window_target',
    'pub(crate) fn screen_needs_onboarding_confirm',
    'ensure_onboarding_dismissed_and_ready',
    'TMUX_PANE_ACCOUNT_OPTION',
    'choose your color scheme',
    'welcome to antigravity',
    'select a color scheme',
  ]) {
    assert.ok(src.includes(anchor), `agy_quota_daemon.rs 缺锚点 ${anchor}`);
  }
});

await check('G2 kimi.rs [thinking]/[secondary_model] 落盘与整表移除静态锚点（I-099）', () => {
  const src = readText(KIMI_RS);
  for (const anchor of [
    'contains_table("thinking")',
    'contains_table("secondary_model")',
    'remove_secondary_model',
    'pub(crate) fn apply_kimi_runtime_settings',
  ]) {
    assert.ok(src.includes(anchor), `kimi.rs 缺锚点 ${anchor}`);
  }
});

await check('G2 agents.ts claude 块 supportsQuota 解锁且 OAuth 三态严格 false（062）', () => {
  const src = readText(AGENTS_TS);
  const start = src.indexOf('  claude: {');
  assert.notEqual(start, -1, 'agents.ts 未找到 claude 入口块');
  const nextEntry = /\n  [a-z]+: \{/g;
  let end = src.length;
  for (const m of src.matchAll(nextEntry)) {
    if (m.index > start) {
      end = m.index;
      break;
    }
  }
  const block = src.slice(start, end);
  assert.ok(block.includes('supportsQuota: true'), 'claude 块必须 supportsQuota: true（062 原生 statusLine 额度）');
  assert.ok(block.includes('supportsWebOAuth: false'), 'claude 块 supportsWebOAuth 必须严格 false（I-094）');
  assert.ok(block.includes('supportsOAuthImport: false'), 'claude 块 supportsOAuthImport 必须严格 false（I-094）');
  assert.ok(block.includes('supportsTokenRefresh: false'), 'claude 块 supportsTokenRefresh 必须严格 false（I-094）');
  assert.ok(block.includes('statusLine'), 'claude 块说明必须提及 statusLine 通道');
});

// ================= G3：diff/隐私/进程/socket =================

await check('G3① git diff --check 零输出（脏树阶段 062 全部改动）', () => {
  const r = gitRepo(['diff', '--check']);
  assert.equal(r.status, 0, `git diff --check 应成功（status=${r.status} stderr=${String(r.stderr ?? '').slice(0, 200)}）`);
  assert.equal(String(r.stdout ?? '').trim(), '', 'git diff --check 不得报告空白错误');
});

await check('G3② 阶段 062 新增行隐私扫描（diff 新增行 + 未跟踪白名单本体 + 本测试源码）', () => {
  const diff = gitRepo(['diff']);
  assert.equal(diff.status, 0, `git diff 应成功（status=${diff.status}）`);
  const pools = [
    ['git diff 新增行', addedLinesFromDiff(diff.stdout)],
    ...UNTRACKED_STAGE062_FILES.map((f) => [`未跟踪白名单文件 ${f}`, readText(join(REPO_ROOT, f)).split('\n')]),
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
  console.log('STAGE_062_SOCK_CHANGED：现网 .sock inode/mtime 发生变化（红线）');
  exitCode = 1;
}
if (failures.length > 0) {
  console.log(`STAGE_062_TESTS_FAILED：失败 ${failures.length} / 共 ${total}`);
  for (const f of failures) console.log(`  ✗ ${f}`);
  exitCode = 1;
} else if (exitCode === 0) {
  console.log(`✓ STAGE_062_TESTS_ALL_GREEN：共 ${total} 项全部通过（G1 hook 动态 8 例含 C047 对抗/0600 抓拍/node 缺失降级 + G2 8 禁词与三模块锚点 + G3 diff/隐私/零残留/socket 零变化；隔离 env 全套钉死 mkdtemp；隔离目录${cleaned ? '已清理' : '清理失败保留现场'}）`);
}
process.exit(exitCode);
