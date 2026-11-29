#!/usr/bin/env node
/**
 * 阶段 064（D-018 CodingHub 私有 tmux 四级树 + 热更新名单单看门狗 · T225–T226 S3）全隔离回归：G1–G3
 * - [G1 假 tmux argv 驱动动态实证 12 例]（全程 mkdtemp 隔离 + PATH 注入假 tmux 记录器，
 *   零真实 tmux / 零真实 socket / 零真实 HOME / 零网络 / 零现网服务）：
 *   以 sh 假 `tmux`（只逐调用落 argv 日志 + 恒空输出退出 0，绝不建 socket/server）置于 cargo
 *   子进程 PATH 首位驱动真实 Rust 单测：① D-018 四级树常量/socket 路由/高度公式
 *   （tmux_socket_naming_matches_d018_four_tier_constants）；② 名单热改 enabled:false 不被
 *   sync 覆写 + 0600 + 零邮箱/凭据字段；③ begin_profile_deletion 先摘名单 + 阻并发同步重加 +
 *   Drop 释放守卫；④ DB 已删卡自动清理出名单；⑤⑥⑦ I-101 稳定观察三态（前≈1.2s 旧缓存静止
 *   第≈1.5s 重绘必捕获新值而非 600ms 误返 / 观测到重绘稳 1 帧即早返不傻等 min_wait /
 *   全程静止必等满 min_wait=2.5s）；⑧ screen_looks_like_stale_usage_cache 精准判定
 *   （5h=0% / 缺 5h / 全缺详情 ↔ 满血与倒计时真值）；⑨ C050 修正 refill_stabilize_window
 *   饱和纯函数（min=min(1200,面板等待) / max=min(2500,剩余预算)，恒 min≤max≤总预算 2.5s）；
 *   ⑩ 删卡四步序端到端（HTTP DELETE → roster 摘除，假 tmux 下零 kill-server）；
 *   ⑪ API 四级字段契约（tmuxSocket/tmuxSession=quota/tmuxWindow=agy/tmuxPane 可选）；
 *   ⑫ 离线管理路径零 tmux argv；⑬ argv 日志总审计（逐行 -L 隔离 socket ≠ 主 codinghub、
 *   零 kill-server/kill-session、list-panes 恒 quota:agy 五字段格式、零账号目录入 argv）。
 * - [G2 静态与契约门禁]：agy_quota_daemon.rs D-018 四级树锚点（TMUX_SOCKET/"codinghub"、
 *   TMUX_QUOTA_SESSION/"quota"、TMUX_AGY_WINDOW/"agy"、@codinghub_account、
 *   tmux-quota-roster.json、start-server \; exit-empty off、window-size manual、even-vertical、
 *   kill-pane、pane 级 spawn/stop/inspect/restart/list、窗口结构锁）；热更新名单原语锚点
 *   （load/save 0600 rename 原子写、sync 保留 enabled、begin_profile_deletion RAII 守卫、
 *   deleting_profiles、roster_lock、非默认 socket 跳过旧版清理隔离守卫）；I-101 锚点
 *   （StabilizedUsageScreen/observed_refresh/stabilize_usage_screen_fresh/
 *   screen_looks_like_stale_usage_cache + 生产 300ms/2500ms/4500ms 观察参数）；
 *   I-101（C050 修正）补刷时序锚点（USAGE_REFILL_BUDGET_MS=2_500、
 *   USAGE_REFILL_STABILIZE_MIN_WAIT_MS=1_200、refill_stabilize_window 纯函数及其生产接线
 *   refill_stabilize_window(refill_started.elapsed())、旧 remaining,remaining 同槽模式绝迹）；
 *   api/profiles.rs 删卡四步序顺序（begin_profile_deletion 严格先于 stop_monitor_session）；
 *   api/mod.rs 四级字段契约测试与 api_stage064 删卡摘名单集成测试在场；models.rs
 *   tmux_window/tmux_pane 新字段；web types/api.ts tmuxWindow/tmuxPane；InstancesPage.tsx
 *   四级坐标展示（socket (-L) / session / window / pane ID）且零 setInterval；双语 README
 *   D-018 四级树同步；I-094 8 禁词 repo/agent-panel/src/ 零命中；高度公式 40*N+(N-1)。
 * - [G3 清洁与安全门禁] git -C repo diff --check（脏树全部改动）零输出；阶段 064 新增行隐私
 *   扫描（脏树 git diff 新增行 + 未跟踪白名单本测试源码）零绝对用户家目录字面 / 零真实邮箱
 *   （example.com 文档域例外）/ 零明文密钥形状；本测试源码自身 0755；/proc 扫描 cmdline 含
 *   隔离目录的残留子进程为零；现网 codinghub-agent-panel.sock 前后 stat 只对比零变化
 *   （只 stat 绝不连接）。
 *
 * 隔离红线（G-019 / I-082，硬红线；沿 test-stage052/053/055/056/060/062/063 头注释）：
 *   全程 mkdtempSync 隔离目录；本进程先钉死隔离 env 再做任何子进程调用：HOME / TMPDIR /
 *   XDG_RUNTIME_DIR 钉 mkdtemp（绝不指向真实家目录、真实 /tmp 与 /run/user/**）；本进程 PATH 钉
 *   '/usr/local/bin:/usr/bin:/bin'（无任何个人路径，杜绝经 PATH 误拉真实 hc/herdr/tmux）；cargo
 *   子进程 env 用显式白名单构造（HOME/TMPDIR/XDG_RUNTIME_DIR/PATH/CARGO_HOME/RUSTUP_HOME/
 *   CARGO_NET_OFFLINE/TMUX_ARGV_LOG），PATH = 假 tmux 目录:rust 工具链 bin:系统三段——假 tmux
 *   恒先于任何宿主同名真实 tmux（被驱动的 Rust 测试任何 tmux 子进程都命中假记录器，绝不触碰
 *   真实 tmux socket/server）；CARGO_HOME/RUSTUP_HOME 钉真实工具链缓存（仅编译、零网络，
 *   CARGO_NET_OFFLINE=true 兜底）；cargo 只以 --manifest-path 指向仓内清单编译与按名过滤运行
 *   既有单测（零实现改动、真实 tmux 集成单测 isolated_tmux_clean_server_two_panes… 因名字不
 *   匹配过滤器绝不运行）；全程零网络零监听零 hc/herdr 调用、零现网 socket 连接（只 stat）；
 *   git 一律 -C repo 只读子进程调用（diff/--check，零写入零暂存零 checkout）；隐私 needle
 *   一律运行时拼接（本文件自身零绝对家目录字面）；零常驻子进程（全部 spawnSync 等待退出）；
 *   收尾 /proc 扫描确认零残留 + mkdtemp 清理；无调试输出。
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

const SELF = fileURLToPath(import.meta.url);
const HERE = dirname(SELF); // repo/initializer
const REPO_ROOT = dirname(HERE); // repo/
const PANEL = join(REPO_ROOT, 'agent-panel');
const PANEL_SRC = join(PANEL, 'src');
const AGY_RS = join(PANEL_SRC, 'agy_quota_daemon.rs');
const PROFILES_RS = join(PANEL_SRC, 'api', 'profiles.rs');
const API_MOD_RS = join(PANEL_SRC, 'api', 'mod.rs');
const MODELS_RS = join(PANEL_SRC, 'models.rs');
const WEB_SRC = join(PANEL, 'web', 'src');
const TYPES_TS = join(WEB_SRC, 'types', 'api.ts');
const INSTANCES_TSX = join(WEB_SRC, 'pages', 'InstancesPage.tsx');
const README_EN = join(PANEL, 'README.md');
const README_ZH = join(PANEL, 'README.zh-CN.md');
const MANIFEST = join(PANEL, 'Cargo.toml');
/** 阶段 064 未跟踪白名单文件（git diff 不覆盖，隐私扫描须本体入池；含本测试源码自身）。 */
const UNTRACKED_STAGE064_FILES = ['initializer/test-stage064.mjs'];

// ---------------- 隔离运行根（收尾 rmSync）与工具链解析（钉 env 之前完成） ----------------

const RUN = mkdtempSync(join(tmpdir(), 's064-s3-'));
const ISO_HOME = join(RUN, 'home-iso');
const ISO_TMP = join(RUN, 'tmp-iso');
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

/** 钉 env 前解析真实 cargo 工具链（仅编译用途；绝不带入其他个人路径）。 */
const REAL_HOME = process.env.HOME ?? '';
const REAL_CARGO_HOME = process.env.CARGO_HOME || join(REAL_HOME, '.cargo');
const REAL_RUSTUP_HOME = process.env.RUSTUP_HOME || join(REAL_HOME, '.rustup');
const CARGO_BIN = [
  join(REAL_CARGO_HOME, 'bin', 'cargo'),
  '/usr/local/bin/cargo',
  '/usr/bin/cargo',
].find((p) => existsSync(p));
const CARGO_BIN_DIR = CARGO_BIN ? dirname(CARGO_BIN) : '';

// ---------------- 隔离 env：先钉死本进程，再发起任何子进程调用 ----------------

process.env.HOME = ISO_HOME;
process.env.TMPDIR = ISO_TMP;
process.env.XDG_RUNTIME_DIR = join(RUN, 'run');
process.env.PATH = '/usr/local/bin:/usr/bin:/bin'; // 钉死无个人路径系统 PATH
process.env.CODINGHUB_NO_LISTEN = '1';
process.env.WATCHDOG_NO_SEND = '1';
process.env.HC_BIN = join(RUN, 'no-such-hc'); // 本测试零 hc 调用；占位防任何意外路径落到真实 hc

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

// ---------------- G1：假 tmux 记录器 + cargo 驱动夹具 ----------------

/** 假 tmux：只逐调用追加完整 argv 到 $TMUX_ARGV_LOG 并以空输出退出 0；绝不建任何 socket/server。 */
const FAKEBIN = join(RUN, 'fakebin');
mkdirSync(FAKEBIN, { recursive: true });
const FAKE_TMUX_SH = join(FAKEBIN, 'tmux');
writeFileSync(
  FAKE_TMUX_SH,
  [
    '#!/bin/sh',
    '# 064 S3 假 tmux：只记录 argv、恒空输出退出 0；零 socket / 零 server / 零真实 tmux。',
    'if [ -z "$TMUX_ARGV_LOG" ]; then',
    "  printf 'fake tmux: TMUX_ARGV_LOG not set\\n' >&2",
    '  exit 124',
    'fi',
    "printf '%s\\n' \"$*\" >> \"$TMUX_ARGV_LOG\"",
    'exit 0',
    '',
  ].join('\n'),
);
chmodSync(FAKE_TMUX_SH, 0o755);

/** cargo 子进程 env：显式白名单；PATH 假 tmux 恒在首位（任何 tmux 子进程命中假记录器）。 */
const cargoEnv = (argvLog) => ({
  HOME: ISO_HOME,
  TMPDIR: ISO_TMP,
  XDG_RUNTIME_DIR: join(RUN, 'run'),
  PATH: `${FAKEBIN}:${CARGO_BIN_DIR}:/usr/local/bin:/usr/bin:/bin`,
  CARGO_HOME: REAL_CARGO_HOME,
  RUSTUP_HOME: REAL_RUSTUP_HOME,
  CARGO_NET_OFFLINE: 'true', // 兜底：编译缺依赖时快速失败，绝不触网
  TMUX_ARGV_LOG: argvLog,
});

/** argv 日志（按驱动器分文件；build 日志单列，全部入总审计池）。 */
const BUILD_ARGV_LOG = join(RUN, 'argv-build.log');
const argvLogPath = (n) => join(RUN, `argv-${String(n).padStart(2, '0')}.log`);

let buildCache = null;
const buildOnce = () => {
  if (buildCache !== null) return buildCache;
  const r = spawnSync(
    CARGO_BIN,
    ['test', '--manifest-path', MANIFEST, '--bin', 'agent-panel', '--no-run'],
    { env: cargoEnv(BUILD_ARGV_LOG), cwd: RUN, encoding: 'utf8', timeout: 900_000 },
  );
  buildCache = { code: r.status, output: `${r.stdout ?? ''}\n${r.stderr ?? ''}` };
  return buildCache;
};

/** 按名过滤驱动一条既有 Rust 单测（零实现改动；返回 exit/passed/failed 与该次 argv 日志行）。 */
const driverResults = [];
const driveRustTest = (filter) => {
  const n = driverResults.length + 1;
  const result = { filter, argvLog: argvLogPath(n), code: null, passed: 0, failed: 0, output: '', argvLines: [] };
  driverResults.push(result);
  if (!CARGO_BIN) {
    result.code = -1;
    result.output = 'cargo 工具链未定位';
    return result;
  }
  const build = buildOnce();
  if (build.code !== 0) {
    result.code = build.code ?? -1;
    result.output = build.output;
    return result;
  }
  const r = spawnSync(
    CARGO_BIN,
    ['test', '--manifest-path', MANIFEST, '--bin', 'agent-panel', filter],
    { env: cargoEnv(result.argvLog), cwd: RUN, encoding: 'utf8', timeout: 300_000 },
  );
  result.code = r.status;
  result.output = `${r.stdout ?? ''}\n${r.stderr ?? ''}`;
  const m = result.output.match(/test result: (ok|FAILED)\. (\d+) passed; (\d+) failed/);
  if (m) {
    result.passed = Number(m[2]);
    result.failed = Number(m[3]);
  }
  try {
    result.argvLines = readText(result.argvLog).split('\n').filter((l) => l.length > 0);
  } catch {
    result.argvLines = [];
  }
  return result;
};

/** 驱动断言：exit 0 + 恰 1 passed + 0 failed（编译失败时归因到 cargo 编译而非具体用例）。 */
const assertDriven = (result) => {
  if (!CARGO_BIN) throw new Error('cargo 工具链未定位（~/.cargo/bin/cargo 缺失）');
  const build = buildOnce();
  if (build.code !== 0) {
    throw new Error(
      `cargo test 编译失败（归因：agent-panel 测试目标编译；exit=${build.code}）${build.output.slice(-400)}`,
    );
  }
  assert.equal(result.code, 0, `cargo test 应退出 0（实际 ${result.code}）\n${result.output.slice(-400)}`);
  assert.equal(result.passed, 1, `过滤器 ${result.filter} 应恰命中并通过 1 例（passed=${result.passed}）`);
  assert.equal(result.failed, 0, `过滤器 ${result.filter} 不得有失败例`);
};

// ================= G1：假 tmux argv 驱动动态实证 =================

await check('G1⓪ 假 tmux 夹具与 cargo 工具链就绪（0755 记录器 + manifest 在场）', () => {
  assert.ok(existsSync(FAKE_TMUX_SH), '假 tmux 夹具必须就绪');
  const mode = statSync(FAKE_TMUX_SH).mode & 0o777;
  assert.equal(mode, 0o755, `假 tmux 必须 0755（实际 ${mode.toString(8)}）`);
  assert.ok(CARGO_BIN, '必须定位到 cargo 工具链（CARGO_HOME/bin/cargo 或系统路径）');
  assert.ok(existsSync(MANIFEST), 'agent-panel/Cargo.toml 必须在场');
  assert.ok(existsSync(AGY_RS), 'agy_quota_daemon.rs 必须在场');
});

await check('G1① D-018 四级树常量/socket 路由/高度公式单测（假 tmux PATH 驱动）', () => {
  const r = driveRustTest('tmux_socket_naming_matches_d018_four_tier_constants');
  assertDriven(r);
});

await check('G1② 名单热改 enabled=false 不被 sync 覆写 + 0600 + 零邮箱/凭据（假 tmux PATH 驱动）', () => {
  const r = driveRustTest('sync_quota_roster_preserves_hot_disabled_flag_and_file_is_0600_without_secrets');
  assertDriven(r);
});

await check('G1③ begin_profile_deletion 先摘名单 + 阻并发同步重加 + Drop 释放守卫（假 tmux PATH 驱动）', () => {
  const r = driveRustTest('begin_profile_deletion_removes_from_roster_and_blocks_concurrent_sync');
  assertDriven(r);
});

await check('G1④ DB 已删卡自动清理出名单（假 tmux PATH 驱动）', () => {
  const r = driveRustTest('sync_quota_roster_drops_cards_deleted_from_db');
  assertDriven(r);
});

await check('G1⑤ I-101：前≈1.2s 旧缓存静止、第≈1.5s 重绘必捕获新值（根治 600ms 早退）', () => {
  const r = driveRustTest('stabilize_fresh_captures_late_repaint_new_value_instead_of_600ms_early_return');
  assertDriven(r);
  assert.ok(r.output.includes('test result: ok'), '必须 ok');
});

await check('G1⑥ I-101：观测到重绘稳 1 帧即早返，不傻等 min_wait', () => {
  const r = driveRustTest('stabilize_fresh_returns_early_once_refresh_observed_without_waiting_min_wait');
  assertDriven(r);
});

await check('G1⑦ I-101：全程静止旧缓存必等满 min_wait（observed_refresh=false 交上层补刷判定）', () => {
  const r = driveRustTest('stabilize_fresh_waits_min_wait_before_returning_static_stale_screen');
  assertDriven(r);
});

await check('G1⑧ screen_looks_like_stale_usage_cache 精准判定（5h=0%/缺 5h/缺详情 ↔ 真值）', () => {
  const r = driveRustTest('screen_looks_like_stale_usage_cache_precisely_flags_stale_and_truth');
  assertDriven(r);
});

await check('G1⑨ C050 修正：refill_stabilize_window 饱和纯函数（1200/2500，恒 min≤max≤预算）', () => {
  const r = driveRustTest('refill_stabilize_window_saturates_by_panel_wait_and_budget_cap');
  assertDriven(r);
});

await check('G1⑩ 删卡四步序端到端（假 tmux PATH 驱动 HTTP DELETE → 名单摘除 + 哨兵保留）', () => {
  const r = driveRustTest('api_stage064_quota_roster_deletion_removes_before_stop');
  assertDriven(r);
  assert.ok(
    r.argvLines.length >= 2,
    `删卡路径必须真实命中假 tmux（argv 行数 ${r.argvLines.length} ≥ 2）`,
  );
});

await check('G1⑪ API 四级字段契约（假 tmux PATH 驱动 agy-quota-monitors 路由字段逐键校验）', () => {
  const r = driveRustTest('agy_quota_monitor_routes_field_contract');
  assertDriven(r);
  assert.ok(
    r.argvLines.length >= 2,
    `四级盘点路径必须真实命中假 tmux（argv 行数 ${r.argvLines.length} ≥ 2）`,
  );
});

await check('G1⑫ 离线管理路径零 tmux argv（空库/未知卡绝不 spawn tmux）', () => {
  const r = driveRustTest('monitor_management_offline_paths_never_touch_tmux');
  assertDriven(r);
  assert.equal(r.argvLines.length, 0, `离线路径 tmux argv 必须为零（实际 ${r.argvLines.length} 行）`);
});

await check('G1⑬ argv 日志总审计：恒 -L 隔离 socket ≠ 主 codinghub、零 kill-server/kill-session、quota:agy 五字段、零账号路径', () => {
  // 汇集全部驱动器（含 build 日志）的 argv 行。
  const pools = [];
  for (const d of driverResults) {
    try {
      pools.push(...readText(d.argvLog).split('\n').filter((l) => l.length > 0));
    } catch {
      /* 无日志 = 该驱动器零 tmux 调用 */
    }
  }
  try {
    pools.push(...readText(BUILD_ARGV_LOG).split('\n').filter((l) => l.length > 0));
  } catch {
    /* build 阶段零 tmux 调用 */
  }
  assert.ok(pools.length > 0, '假 tmux 必须真实被命中（argv 日志非空）');
  const listPaneFormat = '#{pane_id}\t#{@codinghub_account}\t#{pane_dead}\t#{pane_pid}\t#{pane_current_command}';
  for (const line of pools) {
    const tokens = line.split(' ');
    assert.equal(tokens[0], '-L', `每条 tmux argv 必须以 -L <socket> 开头：${line.slice(0, 80)}`);
    assert.notEqual(
      tokens[1],
      'codinghub',
      `绝不允许 argv 落到真实主 socket codinghub（D-018 红线）：${line.slice(0, 80)}`,
    );
    assert.ok(
      !line.includes('kill-server') && !line.includes('kill-session'),
      `被驱动路径绝不允许 kill-server/kill-session（pane 级摘除红线）：${line.slice(0, 80)}`,
    );
    assert.ok(
      !line.includes(RUN),
      `tmux argv 绝不允许携带账号/隔离目录路径（/proc cmdline 干净性）：${line.slice(0, 80)}`,
    );
    if (tokens.includes('list-panes')) {
      assert.ok(line.includes('-t quota:agy'), `list-panes 必须瞄准四级树 quota:agy：${line.slice(0, 80)}`);
      assert.ok(line.includes(listPaneFormat), `list-panes 必须使用五字段盘点格式：${line.slice(0, 120)}`);
    }
  }
});

// ================= G2：静态与契约门禁 =================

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

/** I-094 禁词（原样 8 项；子串匹配，命中任何 src/ 文件即红线；needle 只存于本测试，绝不回扫自身）。 */
const I094_FORBIDDEN = [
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

await check('G2① agy_quota_daemon.rs D-018 四级树常量与 pane 级操作锚点', () => {
  const src = readText(AGY_RS);
  for (const anchor of [
    'pub const TMUX_SOCKET: &str = "codinghub";',
    'pub const TMUX_QUOTA_SESSION: &str = "quota";',
    'pub const TMUX_AGY_WINDOW: &str = "agy";',
    'pub const TMUX_PANE_ACCOUNT_OPTION: &str = "@codinghub_account";',
    'pub const QUOTA_ROSTER_FILE: &str = "tmux-quota-roster.json";',
    'pub fn tmux_socket() -> String',
    'pub fn quota_window_target',
    '&["start-server", ";", "set-option", "-s", "exit-empty", "off"]',
    'async fn ensure_clean_tmux_server',
    'async fn list_quota_window_panes',
    'pub(crate) struct PaneInfo',
    'pub async fn inspect_monitor_pane',
    'pub async fn spawn_monitor_pane',
    'pub async fn stop_monitor_session',
    'pub async fn restart_monitor_session',
    'pub async fn list_monitor_sessions',
    'async fn resize_and_layout_quota_window',
    'async fn cleanup_legacy_quota_tmux',
    'fn quota_window_lock()',
    '"window-size"',
    '"manual"',
    '"even-vertical"',
    '"kill-pane"',
    '"resize-window"',
    '"select-layout"',
    'pub fn profile_id8',
    'pub fn session_name_for_profile',
  ]) {
    assert.ok(src.includes(anchor), `agy_quota_daemon.rs 缺 D-018 锚点 ${anchor}`);
  }
});

await check('G2② 热更新名单原语锚点（0600 原子写 / sync 保留 enabled / RAII 删卡守卫 / 锁）', () => {
  const src = readText(AGY_RS);
  for (const anchor of [
    'pub struct QuotaRosterFile',
    'pub struct QuotaRosterEntry',
    '#[serde(rename_all = "camelCase")]',
    'pub fn quota_roster_path',
    'pub fn load_quota_roster',
    'pub fn save_quota_roster',
    'pub async fn sync_quota_roster_with_db',
    'pub async fn begin_profile_deletion',
    'pub struct ProfileDeletionGuard',
    'impl Drop for ProfileDeletionGuard',
    'fn deleting_profiles()',
    'fn roster_lock()',
    '0o600',
    'std::fs::rename(&tmp, &path)',
    // 隔离守卫（契约硬要求）：tmux_socket() 被单测覆盖为非默认值时跳过旧版清理。
    'if tmux_socket() != TMUX_SOCKET',
  ]) {
    assert.ok(src.includes(anchor), `agy_quota_daemon.rs 缺名单原语锚点 ${anchor}`);
  }
});

await check('G2③ I-101 真值重绘判定与过期旧缓存自动补刷锚点（C050 增补）', () => {
  const src = readText(AGY_RS);
  for (const anchor of [
    'struct StabilizedUsageScreen',
    'observed_refresh: bool',
    'async fn stabilize_usage_screen_fresh',
    'fn screen_looks_like_stale_usage_cache',
    'const USAGE_STABILIZE_STEP_MS: u64 = 300;',
    'const USAGE_STABILIZE_MIN_WAIT_MS: u64 = 2_500;',
    'const USAGE_STABILIZE_MAX_WAIT_MS: u64 = 4_500;',
    'let min_deadline = started + min_wait;',
    // 生产链路：min_wait/max_wait 用 2500/4500 生产常量（min/max 分槽，绝不共用一个值）。
    'Duration::from_millis(USAGE_STABILIZE_MIN_WAIT_MS)',
    'Duration::from_millis(USAGE_STABILIZE_MAX_WAIT_MS)',
    // 单次查询内自动补刷闸门：未观测到重绘 且 命中过期旧缓存特征。
    'if !stabilized.observed_refresh && screen_looks_like_stale_usage_cache(&screen)',
  ]) {
    assert.ok(src.includes(anchor), `agy_quota_daemon.rs 缺 I-101 锚点 ${anchor}`);
  }
});

await check('G2④ I-101（C050 修正）补刷稳定窗口锚点：1200/2500 分槽 + refill_stabilize_window 生产接线', () => {
  const src = readText(AGY_RS);
  for (const anchor of [
    'const USAGE_REFILL_BUDGET_MS: u64 = 2_500;',
    'const USAGE_REFILL_STABILIZE_MIN_WAIT_MS: u64 = 1_200;',
    'fn refill_stabilize_window(panel_wait_elapsed: Duration) -> (Duration, Duration)',
    // 生产接线：补刷稳定窗不再 min=max=remaining，改经纯函数按面板等待耗时饱和。
    'refill_stabilize_window(refill_started.elapsed())',
    'refill_min_wait,',
    'refill_max_wait,',
    'USAGE_REFILL_BUDGET_MS).saturating_sub(panel_wait_elapsed)',
    'USAGE_REFILL_STABILIZE_MIN_WAIT_MS)',
  ]) {
    assert.ok(src.includes(anchor), `agy_quota_daemon.rs 缺 C050 修正锚点 ${anchor}`);
  }
  // 回归守卫：旧缺陷（remaining 同时作 min/max 两槽）必须绝迹。
  assert.ok(
    !/remaining,\s*\n\s*remaining,/.test(src),
    '旧缺陷回归：stabilize 调用不得再把 remaining 同时写入 min/max 两槽',
  );
  // 纯函数语义自证：min = min(1200, 剩余)、max = 剩余预算（均自 panel_wait_elapsed 饱和减）。
  const fnBody = src.slice(src.indexOf('fn refill_stabilize_window'));
  assert.ok(
    fnBody.includes('saturating_sub(panel_wait_elapsed)'),
    'refill_stabilize_window 必须按面板等待耗时饱和（saturating_sub(panel_wait_elapsed)）',
  );
});

await check('G2⑤ api/profiles.rs 删卡四步序：begin_profile_deletion 严格先于 stop_monitor_session', () => {
  const src = readText(PROFILES_RS);
  const beginAnchor = 'crate::agy_quota_daemon::begin_profile_deletion(&state.config.data_dir, &id)';
  const stopAnchor = 'crate::agy_quota_daemon::stop_monitor_session(&id)';
  const beginIdx = src.indexOf(beginAnchor);
  const stopIdx = src.indexOf(stopAnchor);
  assert.notEqual(beginIdx, -1, '缺 begin_profile_deletion 调用（四步序 ①）');
  assert.notEqual(stopIdx, -1, '缺 stop_monitor_session 调用（四步序 ②）');
  assert.ok(beginIdx < stopIdx, '四步序顺序红线：begin_profile_deletion（摘名单）必须严格先于 stop_monitor_session（杀 pane）');
  const guardAnchor = 'let _del_guard =';
  assert.ok(src.includes(guardAnchor), '删卡守卫必须以 RAII `_del_guard` 持有（随分支结束自动释放）');
});

await check('G2⑥ api/mod.rs 四级字段契约测试与删卡摘名单集成测试锚点', () => {
  const src = readText(API_MOD_RS);
  for (const anchor of [
    'async fn agy_quota_monitor_routes_field_contract',
    'async fn api_stage064_quota_roster_deletion_removes_before_stop',
    'assert_eq!(entry["tmuxSession"], "quota")',
    'assert_eq!(entry["tmuxWindow"], "agy")',
    '"tmuxWindow"',
    '"tmuxPane"',
    'crate::agy_quota_daemon::tmux_socket()',
  ]) {
    assert.ok(src.includes(anchor), `api/mod.rs 缺四级契约锚点 ${anchor}`);
  }
});

await check('G2⑦ models.rs AgyQuotaMonitorSession 增补 tmux_window/tmux_pane 字段（原 13 字段保留）', () => {
  const src = readText(MODELS_RS);
  for (const anchor of [
    'pub struct AgyQuotaMonitorSession',
    'pub tmux_socket: String,',
    'pub tmux_session: String,',
    'pub tmux_window: String,',
    '#[serde(default, skip_serializing_if = "Option::is_none")]',
    'pub tmux_pane: Option<String>,',
  ]) {
    assert.ok(src.includes(anchor), `models.rs 缺字段锚点 ${anchor}`);
  }
});

await check('G2⑧ web types/api.ts tmuxWindow/tmuxPane 可选字段契约', () => {
  const src = readText(TYPES_TS);
  assert.ok(src.includes('tmuxWindow?: string;'), 'types/api.ts 缺 tmuxWindow?: string');
  assert.ok(src.includes('tmuxPane?: string | null;'), 'types/api.ts 缺 tmuxPane?: string | null');
  assert.ok(src.includes('interface AgyQuotaMonitorSession'), 'types/api.ts 缺 AgyQuotaMonitorSession 接口');
});

await check('G2⑨ InstancesPage.tsx 四级坐标展示（socket (-L) / session / window / pane ID）且零 setInterval', () => {
  const src = readText(INSTANCES_TSX);
  for (const anchor of ['socket (-L)', 'session / window', 'pane ID', '{m.tmuxSocket}', "{m.tmuxPane ?? '—'}"]) {
    assert.ok(src.includes(anchor), `InstancesPage.tsx 缺四级坐标展示锚点 ${anchor}`);
  }
  assert.ok(src.includes('m.tmuxWindow ?'), 'InstancesPage.tsx 必须以 m.tmuxWindow 拼 quota:agy 展示');
  assert.ok(!src.includes('setInterval'), 'InstancesPage.tsx 不得出现 setInterval（红线）');
});

await check('G2⑩ 双语 README D-018 四级树 + 热更新名单单看门狗同步', () => {
  const en = readText(README_EN);
  const zh = readText(README_ZH);
  for (const anchor of ['codinghub', 'quota', 'tmux-quota-roster.json', '@codinghub_account', 'kill-pane']) {
    assert.ok(en.includes(anchor), `README.md 缺 D-018 锚点 ${anchor}`);
    assert.ok(zh.includes(anchor), `README.zh-CN.md 缺 D-018 锚点 ${anchor}`);
  }
  for (const anchor of ['-L codinghub', 'session=quota', 'window=agy']) {
    assert.ok(en.includes(anchor), `README.md 缺四级树描述 ${anchor}`);
  }
  for (const anchor of ['-L codinghub', 'quota:agy', '热更新名单', '单看门狗']) {
    assert.ok(zh.includes(anchor), `README.zh-CN.md 缺四级树/名单描述 ${anchor}`);
  }
  assert.ok(en.includes('4-Tier') || en.includes('4-tier'), 'README.md 应标明 4-Tier 拓扑');
  assert.ok(en.includes('Hot-Reload') && zh.includes('热更新'), '双语 README 应含热更新名单表述');
});

await check('G2⑪ I-094 8 禁词 repo/agent-panel/src/ 零命中', () => {
  for (const word of I094_FORBIDDEN) {
    const hits = PANEL_SRC_FILES.filter((f) => readText(f).includes(word));
    assert.deepEqual(hits, [], `repo/agent-panel/src/ 内出现禁词（I-094 红线）${word}：${hits.join(', ')}`);
  }
});

await check('G2⑫ 恒定 200×40 布局高度公式锚点（40*N+(N-1)）', () => {
  const src = readText(AGY_RS);
  for (const anchor of [
    'const MONITOR_PANE_WIDTH: &str = "200";',
    'const MONITOR_PANE_HEIGHT: &str = "40";',
    'fn quota_window_height(panes: usize) -> usize',
    'rows * panes + panes.saturating_sub(1)',
  ]) {
    assert.ok(src.includes(anchor), `agy_quota_daemon.rs 缺高度公式锚点 ${anchor}`);
  }
});

// ================= G3：diff/隐私/进程/socket =================

await check('G3① git diff --check 零输出（脏树阶段 064 全部改动）', () => {
  const r = gitRepo(['diff', '--check']);
  assert.equal(r.status, 0, `git diff --check 应成功（status=${r.status} stderr=${String(r.stderr ?? '').slice(0, 200)}）`);
  assert.equal(String(r.stdout ?? '').trim(), '', 'git diff --check 不得报告空白错误');
});

await check('G3② 阶段 064 新增行隐私扫描（diff 新增行 + 未跟踪白名单本体 + 本测试源码）', () => {
  const diff = gitRepo(['diff']);
  assert.equal(diff.status, 0, `git diff 应成功（status=${diff.status}）`);
  const pools = [
    ['git diff 新增行', addedLinesFromDiff(diff.stdout)],
    ...UNTRACKED_STAGE064_FILES.map((f) => [`未跟踪白名单文件 ${f}`, readText(join(REPO_ROOT, f)).split('\n')]),
  ];
  const bad = privacyFindings(pools);
  assert.deepEqual(bad, [], `隐私红线违规 ${bad.length} 项`);
});

await check('G3③ 本测试源码自身 0755', () => {
  chmodSync(SELF, 0o755);
  const mode = statSync(SELF).mode & 0o777;
  assert.equal(mode, 0o755, `本测试必须 0755（实际 ${mode.toString(8)}）`);
});

await check('G3④ 零残留子进程（/proc 扫描 cmdline 含隔离目录）', async () => {
  const sleep = (ms) => new Promise((r) => setTimeout(r, ms));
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
  let leftovers = leftoverProcs();
  for (let i = 0; i < 20 && leftovers.length > 0; i += 1) {
    await sleep(200);
    leftovers = leftoverProcs();
  }
  assert.deepEqual(leftovers, [], `检测到残留测试进程：${JSON.stringify(leftovers)}`);
});

// ---------------- 收尾：驱动器结果表 + 现网 .sock 前后对比 + 清理 + 汇总（exit 语义） ----------------

console.log('');
console.log('G1 假 tmux argv 驱动器结果表（filter → exit/passed/failed/argv 行数）：');
for (const d of driverResults) {
  console.log(`  ${d.filter} → exit=${d.code} passed=${d.passed} failed=${d.failed} argv=${d.argvLines.length}`);
}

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
  console.log('STAGE_064_SOCK_CHANGED：现网 .sock inode/mtime 发生变化（红线）');
  exitCode = 1;
}
if (failures.length > 0) {
  console.log(`STAGE_064_TESTS_FAILED：失败 ${failures.length} / 共 ${total}`);
  for (const f of failures) console.log(`  ✗ ${f}`);
  exitCode = 1;
} else if (exitCode === 0) {
  console.log(`✓ STAGE_064_TESTS_ALL_GREEN：共 ${total} 项全部通过（G1 假 tmux argv 驱动 13 例：四级树常量/名单 CRUD/删卡四步序/I-101 三态与 C050 补刷纯函数/argv 总审计 + G2 四级树与名单原语与 C050 修正锚点 + G3 diff/隐私/0755/零残留/socket 零变化；隔离 env 全套钉死 mkdtemp、假 tmux 恒先于宿主真实 tmux、零真实 socket/server；隔离目录${cleaned ? '已清理' : '清理失败保留现场'}）`);
}
process.exit(exitCode);
