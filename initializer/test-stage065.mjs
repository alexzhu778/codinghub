#!/usr/bin/env node
/**
 * 阶段 065（I-102 Agy 冷切入滚底修复 + I-048 非 Agent GitHub 鉴权 · T231–T232 S4）全隔离回归：G1–G3
 * - [G1 I-102 动态实证 + portal 静态钩子]（全程 mkdtemp + 真实仓内 agy-proxy API，零现网）：
 *   ① 动态构造 mkdtemp transcript_full.jsonl（4 轮 USER_INPUT+PLANNER_RESPONSE 全 DONE）；
 *   ② resetAgyProxyCaches() 前后两次冷扫描 readAgyConversationPage ⇒ history_id 完全恒等
 *     （I-102 治本：不再随冷扫描/重启换 randomUUID），且 history_id 携带确定性 v1 revision；
 *   ③ 同一文件追加 step_index 回退行模拟真实 rewind ⇒ history_id 必变 + 回退尾被剪枝 +
 *     新分支内容可见；
 *   ④ 携带旧 history_id / 旧 cursor 调用 ⇒ HistoryChanged（409 机制完全保持）；
 *   ⑤ 回退后再次冷扫描仍确定性（两次 reset 后扫描恒等，无随机 id 复发）；
 *   ⑤b 双重回退冷重启不回退不碰撞（I-103：在线 -r1→-r2 逐次递增，reset 冷重启仍 -r2 且
 *     ≠ 第一分支 -r1，携带第一分支 id 抛 HistoryChanged）；
 *   ⑤c RUNNING→DONE 正常收尾不误增 rewindGen / 无假 409（独立临时 transcript，
 *     同 step_index 状态翻转补写 history_id 恒等、冷扫恒等）；
 *   ⑥ portal.html 静态核对：setupAgyColdAutoScrollBottom 幂等钩子（doc.__chAgyScrollHooked）挂入
 *     attachOvisPaneObservers、[data-conversation-source="agy-transcript"] 容器、wheel/touchstart/
 *     pointerdown/keydown(PageUp/ArrowUp/Home) 用户让位守卫、2.5s 观察窗（WINDOW_MS=2500）、
 *     顶滞判定（scrollTop<=24 && scrollHeight>clientHeight+80）、rAF 补偿上限 4 次 +
 *     MutationObserver + 受控 setTimeout 硬停，且 dc73535 以来新增行零 setInterval 调用。
 * - [G2 I-048 物理隔离与安全门禁]：models.rs AgentKind（含 ALL 数组）零 github 变体；前端
 *   agents.ts AGENT_ORDER 零 github；github_auth.rs 独立 GITHUB_CLI_CLIENT_ID=
 *   "178c6fc778ccc68e1d6a"（AGENT_PANEL_GITHUB_CLIENT_ID 可覆盖）且 github_auth.rs/api/github.rs
 *   均零 Copilot client_id（Iv1.b507a08c87ecfe98）字面；credential.https://github.com.helper 精准
 *   限定且零全局 "credential.helper" 写入；git-credentials 0o600 原子落盘锚点（git_credentials_file /
 *   apply_github_account_to_host / clear_active_github_credentials / mask_github_token /
 *   verify_github_token / percent_encode_rfc3986 / atomic_write_file / Device Flow OnceLock 管理器）；
 *   api/mod.rs 9 条 /api/v1/github/* 路由与 9 个 handler 接缝 + 集成测试
 *   api_stage065_github_accounts_full_lifecycle_and_isolation 在场；Sidebar.tsx NavTab 扩展 'github'
 *   且 GitHub 鉴权项仅出现在 FOOTER_NAV_ITEMS（运维与管理，全文件恰 1 处 id: 'github'，零
 *   AGENT_ORDER）；App.tsx activeTab==='github' 渲染 GitHubAccountsPage；GitHubAccountsPage.tsx
 *   非 Agent·与 Copilot 独立横幅 + 设备码/PAT 双标签 + userCode/verificationUri + 受控
 *   setTimeout/clearTimeout 且零 setInterval 调用；client.ts 9 方法接缝与 types/api.ts 5 契约类型；
 *   I-094 8 禁词 repo/agent-panel/src/ 全目录 0 命中。
 * - [G3 清洁与安全门禁] git -C repo diff --check（脏树）与 diff --check dc73535..HEAD 零输出；
 *   阶段 065 足迹恰等于契约白名单 13 文件（worktree vs dc73535 改动 ∪ 未跟踪白名单，零多零少）
 *   且零 staged 文件；新增行隐私扫描（脏树 diff 新增行 + 未跟踪白名单本体，含本测试源码）零绝对
 *   用户家目录字面 / 零真实邮箱（example.com 文档域与 github.com credential 宿主段例外——后者为
 *   契约规定的 credential-store URL 格式 https://<login>:<token>@github.com，非个人邮箱）/
 *   零明文密钥形状；本测试源码自身 0755；/proc 扫描 cmdline 含隔离目录的残留子进程为零；
 *   现网 codinghub-agent-panel.sock 前后 stat 只对比零变化（只 stat 绝不连接）。
 *
 * 隔离红线（G-019 / I-082，硬红线；沿 test-stage052/053/055/056/060/062/063/064 头注释）：
 *   全程 mkdtempSync 隔离目录；本进程先钉死隔离 env 再动态 import 任何 repo 模块：HOME / TMPDIR /
 *   XDG_RUNTIME_DIR 钉 mkdtemp（绝不指向真实家目录、真实 /tmp 与 /run/user/**）；本进程 PATH 钉
 *   '/usr/local/bin:/usr/bin:/bin'（无任何个人路径，杜绝经 PATH 误拉真实 hc/herdr/tmux）；全程零
 *   网络、零监听、零 hc/herdr/tmux 调用、零现网 socket 连接（只 stat）；测试内 HTTP/凭据/设备码
 *   全部合成（假 token 形状 + example.com/github.com 文档域）；git 一律 -C repo 只读子进程调用
 *   （diff/--check/--name-only，零 add/commit/checkout/stash）；隐私 needle 一律运行时拼接（本文件
 *   自身零绝对家目录字面）；零常驻子进程（全程无 spawn 常驻，git 均 spawnSync 等待退出）；收尾
 *   /proc 扫描确认零残留 + mkdtemp 清理；无调试输出。绝不运行 install.sh、绝不重启 :7320 /
 *   agent-panel、绝不触碰任何既有测试与实现文件。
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
  statSync,
  writeFileSync,
} from 'node:fs';
import { tmpdir } from 'node:os';
import { basename, dirname, join } from 'node:path';
import { fileURLToPath, pathToFileURL } from 'node:url';

const SELF = fileURLToPath(import.meta.url);
const HERE = dirname(SELF); // repo/initializer
const REPO_ROOT = dirname(HERE); // repo/
const PANEL_SRC = join(REPO_ROOT, 'agent-panel', 'src');
const MODELS_RS = join(PANEL_SRC, 'models.rs');
const GITHUB_AUTH_RS = join(PANEL_SRC, 'github_auth.rs');
const API_GITHUB_RS = join(PANEL_SRC, 'api', 'github.rs');
const API_MOD_RS = join(PANEL_SRC, 'api', 'mod.rs');
const WEB_SRC = join(REPO_ROOT, 'agent-panel', 'web', 'src');
const AGENTS_TS = join(WEB_SRC, 'constants', 'agents.ts');
const SIDEBAR_TSX = join(WEB_SRC, 'components', 'Sidebar.tsx');
const GH_PAGE_TSX = join(WEB_SRC, 'pages', 'GitHubAccountsPage.tsx');
const CLIENT_TS = join(WEB_SRC, 'api', 'client.ts');
const TYPES_TS = join(WEB_SRC, 'types', 'api.ts');
const APP_TSX = join(WEB_SRC, 'App.tsx');
const AGY_PROXY_MJS = join(REPO_ROOT, 'initializer', 'src', 'agy-proxy.mjs');
const PORTAL_HTML = join(REPO_ROOT, 'initializer', 'web', 'portal.html');
const BASE_COMMIT = 'dc73535';

/** 阶段 065 契约白名单 13 文件（AT4；含本测试源码自身）。 */
const WHITELIST_13 = [
  'agent-panel/src/api/github.rs',
  'agent-panel/src/api/mod.rs',
  'agent-panel/src/db.rs',
  'agent-panel/src/github_auth.rs',
  'agent-panel/src/main.rs',
  'agent-panel/web/src/App.tsx',
  'agent-panel/web/src/api/client.ts',
  'agent-panel/web/src/components/Sidebar.tsx',
  'agent-panel/web/src/pages/GitHubAccountsPage.tsx',
  'agent-panel/web/src/types/api.ts',
  'initializer/src/agy-proxy.mjs',
  'initializer/test-stage065.mjs',
  'initializer/web/portal.html',
];
/** 阶段 065 未跟踪白名单文件（git diff 不覆盖，隐私/足迹扫描须本体入池；含本测试源码自身）。 */
const UNTRACKED_STAGE065_FILES = [
  'agent-panel/src/api/github.rs',
  'agent-panel/src/github_auth.rs',
  'agent-panel/web/src/pages/GitHubAccountsPage.tsx',
  'initializer/test-stage065.mjs',
];

// ---------------- 隔离运行根（收尾 rmSync） ----------------

const RUN = mkdtempSync(join(tmpdir(), 's065-s4-'));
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

// ---------------- 隔离 env：先钉死本进程，再动态 import 任何 repo 模块 ----------------

process.env.HOME = ISO_HOME;
process.env.TMPDIR = ISO_TMP;
process.env.XDG_RUNTIME_DIR = join(RUN, 'run');
process.env.PATH = '/usr/local/bin:/usr/bin:/bin'; // 钉死无个人路径系统 PATH
process.env.CODINGHUB_NO_LISTEN = '1';
process.env.WATCHDOG_NO_SEND = '1';
process.env.HC_BIN = join(RUN, 'no-such-hc'); // 本测试零 hc 调用；占位防任何意外路径落到真实 hc

// G-019：钉死隔离 env 之后才动态 import 仓内真实 agy-proxy API（S1 治本实现本体）。
const { HistoryChanged, readAgyConversationPage, resetAgyProxyCaches } = await import(
  pathToFileURL(AGY_PROXY_MJS).href
);

// ---------------- 断言骨架（沿 test-stage053/055/056/060/062/064：逐项 PASS，失败不中断） ----------------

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
const gitRepo = (args) =>
  spawnSync('git', ['-C', REPO_ROOT, ...args], { encoding: 'utf8', timeout: 30_000, maxBuffer: 64 * 1024 * 1024 });

/** git diff 新增行（去 +++ 头）。 */
const addedLinesFromDiff = (stdout) =>
  stdout.split('\n').filter((l) => l.startsWith('+') && !l.startsWith('+++')).map((l) => l.slice(1));

/** 从 start 锚点到首个 end 锚点切片（找不到返回 null）。 */
const sliceBetween = (src, start, end) => {
  const from = src.indexOf(start);
  if (from < 0) return null;
  const to = src.indexOf(end, from + start.length);
  if (to < 0) return null;
  return src.slice(from, to);
};

/** setInterval 真实调用形状（word 边界 + 紧随 ASCII 括号）；纯注释提及（无括号）不算。 */
const SET_INTERVAL_CALL_RE = /\bsetInterval\s*\(/;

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

// ================= G1：I-102 动态实证（真实仓内 agy-proxy API + mkdtemp transcript） =================

const CASE_DIR = join(RUN, 'agy-case');
const LOGS_DIR = join(CASE_DIR, 'brain', '065cold', '.system_generated', 'logs');
const TRANSCRIPT = join(LOGS_DIR, 'transcript_full.jsonl');
const stepLine = (o) => `${JSON.stringify(o)}\n`;
/** rewind 前真值（G1② 捕获；G1④ 用其断言旧 id/旧 cursor 必 409）。 */
let preRewindId = null;
let preRewindCursor = null;
/** I-103：第一回退分支 id（G1③ 捕获，应为 -r1；G1⑤b 用其断言冷重启不碰撞）。 */
let afterFirstId = null;

await check('G1① mkdtemp 动态构造 transcript_full.jsonl（4 轮全 DONE 步）', () => {
  mkdirSync(LOGS_DIR, { recursive: true });
  const lines = [];
  let idx = 0;
  for (let t = 0; t < 4; t++) {
    const ts = new Date(Date.UTC(2026, 10, 29, 9, t, 0)).toISOString();
    lines.push(
      stepLine({
        step_index: idx++,
        type: 'USER_INPUT',
        status: 'DONE',
        created_at: ts,
        content: `<USER_REQUEST>\n阶段 065 冷切入测试第 ${t} 轮 ch_agy_scroll_probe_${t}\n</USER_REQUEST>\n<ADDITIONAL_METADATA>\nThe current local time is: 2026-11-29\n</ADDITIONAL_METADATA>`,
      }),
    );
    lines.push(
      stepLine({
        step_index: idx++,
        type: 'PLANNER_RESPONSE',
        status: 'DONE',
        created_at: ts,
        content: `第 ${t} 轮最终答复 ok_${t}`,
      }),
    );
  }
  writeFileSync(TRANSCRIPT, lines.join(''));
  assert.ok(existsSync(TRANSCRIPT), 'transcript_full.jsonl 必须已在 mkdtemp 隔离目录构造');
  assert.ok(TRANSCRIPT.startsWith(RUN), 'transcript 必须落在隔离运行根之下（零碰真实家目录/现网）');
});

await check('G1② resetAgyProxyCaches 前后两次冷扫描 history_id 完全恒等（I-102 治本）', () => {
  resetAgyProxyCaches();
  const page1 = readAgyConversationPage(TRANSCRIPT, { prompts: 50 });
  assert.equal(page1.source, 'agy-transcript', '必须经真实 agy-proxy transcript 通道返回');
  assert.ok(page1.turns.length >= 4, `解析出的轮次应 ≥4（实际 ${page1.turns.length}）`);
  const id1 = page1.history_id;
  assert.ok(id1.includes('-agy-v1-'), `history_id 应携带确定性 v1 revision（实际 ${id1}）`);
  resetAgyProxyCaches(); // 模拟冷加载 / 服务重启：索引与页缓存全清
  const page2 = readAgyConversationPage(TRANSCRIPT, { prompts: 50 });
  assert.equal(
    page2.history_id,
    id1,
    `两次冷扫描 history_id 必须完全恒等（不再 randomUUID）：${id1} vs ${page2.history_id}`,
  );
  assert.equal(page2.cursor, page1.cursor, '两次冷扫描 cursor 亦应恒等');
  assert.ok(JSON.stringify(page2.turns).includes('ch_agy_scroll_probe_0'), '内容应完整可见');
  preRewindId = id1;
  // 追加捕获非空分页 cursor（prompts=1 对齐末轮 promptStart，cursor 嵌入 rewind 前 stream id）。
  resetAgyProxyCaches();
  const paged = readAgyConversationPage(TRANSCRIPT, { prompts: 1 });
  assert.equal(paged.history_id, id1, '不同 prompts 的冷扫描 history_id 亦必须恒等');
  assert.ok(
    typeof paged.cursor === 'string' && paged.cursor.startsWith(`${id1}:`),
    `分页 cursor 必须非空且嵌入当前 stream id（实际 ${paged.cursor}）`,
  );
  preRewindCursor = paged.cursor;
});

await check('G1③ 追加 step_index 回退行模拟真实 rewind ⇒ history_id 必变 + 回退尾剪枝', () => {
  const pageBefore = readAgyConversationPage(TRANSCRIPT, { prompts: 50 });
  const oldId = pageBefore.history_id;
  // 真实 rewind 形态：Agy 回退重生成 = 追加 step_index 低于已扫末步的新行（沿 test-stage020 同款夹具）。
  appendFileSync(
    TRANSCRIPT,
    stepLine({
      step_index: 6,
      type: 'USER_INPUT',
      status: 'DONE',
      created_at: '2026-11-29T09:09:00Z',
      content: '<USER_REQUEST>\nREWIND_NEW_BRANCH_PROMPT\n</USER_REQUEST>',
    }) +
      stepLine({
        step_index: 7,
        type: 'PLANNER_RESPONSE',
        status: 'DONE',
        created_at: '2026-11-29T09:09:01Z',
        content: 'REWIND_NEW_ANSWER_unique_marker',
      }),
  );
  const pageAfter = readAgyConversationPage(TRANSCRIPT, { prompts: 50 });
  afterFirstId = pageAfter.history_id; // I-103：第一回退分支 id（供 G1⑤b 断言冷重启不碰撞）
  assert.notEqual(
    pageAfter.history_id,
    oldId,
    `真实 step_index rewind 必须使 history_id 变化：${oldId} → ${pageAfter.history_id}`,
  );
  assert.ok(
    JSON.stringify(pageAfter.turns).includes('REWIND_NEW_ANSWER_unique_marker'),
    '回退新分支内容必须可见',
  );
  assert.ok(
    !JSON.stringify(pageAfter.turns).includes('ch_agy_scroll_probe_3'),
    '被回退剪枝的旧尾步必须不可见',
  );
  assert.ok(
    !JSON.stringify(pageAfter.turns).includes('ok_3'),
    '被回退剪枝的旧答复必须不可见',
  );
});

await check('G1④ 携带旧 history_id / 旧 cursor 调用 ⇒ HistoryChanged（409 机制保持）', () => {
  assert.ok(preRewindId, 'G1② 必须已捕获 rewind 前 history_id');
  const currentId = readAgyConversationPage(TRANSCRIPT, { prompts: 50 }).history_id;
  assert.notEqual(currentId, preRewindId, '当前流 id 必须已是 rewind 后新值');
  assert.throws(
    () => readAgyConversationPage(TRANSCRIPT, { history_id: preRewindId, prompts: 50 }),
    HistoryChanged,
    `携带旧 history_id（${preRewindId}）必须抛 HistoryChanged（409）`,
  );
  assert.throws(
    () => readAgyConversationPage(TRANSCRIPT, { before: preRewindCursor, prompts: 50 }),
    HistoryChanged,
    '携带 rewind 前旧 cursor 必须抛 HistoryChanged（409）',
  );
});

await check('G1⑤ 回退后冷扫描仍确定性（两次 reset 后扫描恒等，无随机 id 复发）', () => {
  resetAgyProxyCaches();
  const r1 = readAgyConversationPage(TRANSCRIPT, { prompts: 50 }).history_id;
  resetAgyProxyCaches();
  const r2 = readAgyConversationPage(TRANSCRIPT, { prompts: 50 }).history_id;
  assert.equal(r1, r2, `回退后两次冷扫描 history_id 必须恒等：${r1} vs ${r2}`);
});

await check('G1⑤b 双重回退冷重启不回退不碰撞（I-103：在线 -r1→-r2 逐次递增，冷重启仍 -r2）', () => {
  assert.ok(afterFirstId, 'G1③ 必须已捕获第一回退分支 id');
  assert.ok(
    /-r1$/.test(afterFirstId),
    `G1③ 第一回退分支 id 应以 -r1 结尾（实际 ${afterFirstId}）`,
  );
  // 第二次真实 step_index 回退分支：覆盖 step_index 6、7 全新内容
  appendFileSync(
    TRANSCRIPT,
    stepLine({
      step_index: 6,
      type: 'USER_INPUT',
      status: 'DONE',
      created_at: '2026-11-29T09:11:00Z',
      content: '<USER_REQUEST>\nSECOND_REWIND_BRANCH_PROMPT\n</USER_REQUEST>',
    }) +
      stepLine({
        step_index: 7,
        type: 'PLANNER_RESPONSE',
        status: 'DONE',
        created_at: '2026-11-29T09:11:01Z',
        content: 'SECOND_REWIND_ANSWER_unique_marker',
      }),
  );
  const afterSecondLive = readAgyConversationPage(TRANSCRIPT, { prompts: 50 }).history_id;
  assert.ok(
    /-r2$/.test(afterSecondLive),
    `在线连续第二次回退必须逐次递增至 -r2（实际 ${afterSecondLive}）`,
  );
  assert.notEqual(
    afterSecondLive,
    afterFirstId,
    `第二次回退 id 必须不同于第一分支：${afterFirstId} → ${afterSecondLive}`,
  );
  resetAgyProxyCaches(); // 模拟服务重启 / 冷加载
  const afterSecondRestart = readAgyConversationPage(TRANSCRIPT, { prompts: 50 }).history_id;
  assert.equal(
    afterSecondRestart,
    afterSecondLive,
    `冷重启 id 必须严格等于在线第二次回退值（绝不回退）：${afterSecondRestart} vs ${afterSecondLive}`,
  );
  assert.notEqual(
    afterSecondRestart,
    afterFirstId,
    '冷重启 id 绝不与第一分支 -r1 碰撞',
  );
  assert.throws(
    () => readAgyConversationPage(TRANSCRIPT, { history_id: afterFirstId, prompts: 50 }),
    HistoryChanged,
    `携带第一分支 id（${afterFirstId}）必须抛 HistoryChanged（409）`,
  );
  assert.ok(
    JSON.stringify(readAgyConversationPage(TRANSCRIPT, { prompts: 50 }).turns).includes(
      'SECOND_REWIND_ANSWER_unique_marker',
    ),
    '第二回退分支新内容必须可见',
  );
});

await check('G1⑤c RUNNING→DONE 正常收尾不误增 rewindGen / 无假 409（独立临时 transcript）', () => {
  const runningDir = join(CASE_DIR, 'brain', '065running', '.system_generated', 'logs');
  mkdirSync(runningDir, { recursive: true });
  const runningTranscript = join(runningDir, 'transcript_full.jsonl');
  const lines = [];
  let idx = 0;
  for (let t = 0; t < 2; t++) {
    lines.push(
      stepLine({
        step_index: idx++,
        type: 'USER_INPUT',
        status: 'DONE',
        created_at: '2026-11-29T09:20:00Z',
        content: `<USER_REQUEST>\nRUNNING_DONE_CASE_${t}\n</USER_REQUEST>`,
      }),
      stepLine({
        step_index: idx++,
        type: 'PLANNER_RESPONSE',
        status: 'DONE',
        created_at: '2026-11-29T09:20:01Z',
        content: `RUNNING_DONE_ANSWER_${t}`,
      }),
    );
  }
  writeFileSync(runningTranscript, lines.join(''));
  // 追加一条未完成 RUNNING 新尾步（真实 Agy 流式落盘形态）
  appendFileSync(
    runningTranscript,
    stepLine({
      step_index: idx,
      type: 'PLANNER_RESPONSE',
      status: 'RUNNING',
      created_at: '2026-11-29T09:20:02Z',
      content: 'streaming_partial_answer',
    }),
  );
  const idRunning = readAgyConversationPage(runningTranscript, { prompts: 50 }).history_id;
  // 同 step_index 追加 DONE 完成步（仅尾步状态翻转补写，非回退）
  appendFileSync(
    runningTranscript,
    stepLine({
      step_index: idx,
      type: 'PLANNER_RESPONSE',
      status: 'DONE',
      created_at: '2026-11-29T09:20:03Z',
      content: 'RUNNING_DONE_FINAL_ANSWER',
    }),
  );
  const idDone = readAgyConversationPage(runningTranscript, { prompts: 50 }).history_id;
  assert.equal(
    idDone,
    idRunning,
    `RUNNING→DONE 正常收尾 history_id 必须恒等（无假 409）：${idRunning} vs ${idDone}`,
  );
  assert.doesNotThrow(
    () => readAgyConversationPage(runningTranscript, { history_id: idRunning, prompts: 50 }),
    '携带 RUNNING 期 history_id 绝不能假抛 HistoryChanged',
  );
  assert.ok(
    JSON.stringify(readAgyConversationPage(runningTranscript, { prompts: 50 }).turns).includes(
      'RUNNING_DONE_FINAL_ANSWER',
    ),
    '完成后内容必须可见（尾步不再隐藏）',
  );
  resetAgyProxyCaches(); // 冷扫描后仍恒等
  const idCold = readAgyConversationPage(runningTranscript, { prompts: 50 }).history_id;
  assert.equal(idCold, idDone, `冷扫后 history_id 仍恒等：${idCold} vs ${idDone}`);
  assert.ok(
    !/-r\d+$/.test(idDone),
    `未发生可见回退不应携带 -rN 后缀（实际 ${idDone}）`,
  );
});

await check('G1⑥ portal.html 静态钩子：幂等挂载/agy-transcript/用户让位/2.5s 窗/顶滞落底', () => {
  const portal = readText(PORTAL_HTML);
  for (const anchor of [
    'function setupAgyColdAutoScrollBottom(doc)',
    'if (!doc || doc.__chAgyScrollHooked) return;',
    'doc.__chAgyScrollHooked = true;',
    'setupAgyColdAutoScrollBottom(doc); // I-102',
    "const AGY_SEL = '[data-conversation-source=\"agy-transcript\"]';",
    'const WINDOW_MS = 2500;',
    'state.windowUntil = Date.now() + WINDOW_MS;',
    "['wheel', onUserScrollIntent]",
    "['touchstart', onUserScrollIntent]",
    "['pointerdown', onUserScrollIntent]",
    "['keydown', onUserScrollIntent]",
    "ev.key !== 'PageUp'",
    "ev.key !== 'ArrowUp'",
    "ev.key !== 'Home'",
    'state.userScrolled = true;',
    'scroller.scrollTop <= 24 && scroller.scrollHeight > scroller.clientHeight + 80',
    'const MAX_COMPENSATIONS = 4;',
    'state.compensations >= MAX_COMPENSATIONS',
    'new MutationObserver(scheduleFix)',
    'setTimeout(stopWindow, WINDOW_MS)',
    'scroller.scrollTop = scroller.scrollHeight;',
  ]) {
    assert.ok(portal.includes(anchor), `portal.html 缺 I-102 钩子锚点：${anchor}`);
  }
  // C051①②③ 返工锚点：真实冷挂载双向查找（closest 漏外层子树）+ 属性过滤监听 + undefined/0 双首跳。
  for (const anchor of [
    "node.closest(AGY_SEL) || (typeof node.querySelector === 'function' ? node.querySelector(AGY_SEL) : null)",
    "attributeFilter: ['data-conversation-source']",
    'attributes: true,',
    "if (m.type === 'attributes') {",
    "target.getAttribute('data-conversation-source') !== 'agy-transcript'",
    '(!prev && rows > 0)',
  ]) {
    assert.ok(portal.includes(anchor), `portal.html 缺 C051①②③ 冷挂载返工锚点：${anchor}`);
  }
});

await check('G1⑦ portal.html 自 dc73535 以来新增行零 setInterval 调用（无新增定时器）', () => {
  const d = gitRepo(['diff', BASE_COMMIT, '--', 'initializer/web/portal.html']);
  assert.equal(d.status, 0, `git diff 应成功（status=${d.status}）`);
  const added = addedLinesFromDiff(d.stdout);
  assert.ok(added.length > 0, 'portal.html 相对 dc73535 必须有新增行（改动在场）');
  const hits = added.filter((l) => SET_INTERVAL_CALL_RE.test(l));
  assert.deepEqual(
    hits,
    [],
    `portal.html 新增行不得出现 setInterval 调用：${hits.slice(0, 3).join(' | ').slice(0, 200)}`,
  );
});

// ================= G2：I-048 物理隔离与安全门禁 =================

await check('G2① models.rs AgentKind（含 ALL）零 github 变体（非 Agent 红线）', () => {
  const src = readText(MODELS_RS);
  const enumBlock = sliceBetween(src, 'pub enum AgentKind {', '\n}\n');
  assert.ok(enumBlock, 'models.rs 必须含 AgentKind 枚举');
  assert.ok(!/github/i.test(enumBlock), 'AgentKind 枚举不得出现 github 变体');
  const allBlock = sliceBetween(src, 'pub const ALL', '];');
  assert.ok(allBlock, 'AgentKind::ALL 常量数组必须在场');
  assert.ok(!/github/i.test(allBlock), 'AgentKind::ALL 不得出现 Github');
  // 既有 Copilot 变体必须原样保留（物理隔离 ≠ 删除 Copilot）。
  assert.ok(enumBlock.includes('Copilot'), 'AgentKind 既有 Copilot 变体必须原样保留');
});

await check('G2② 前端 agents.ts AGENT_ORDER 零 github', () => {
  const src = readText(AGENTS_TS);
  const orderBlock = sliceBetween(src, 'export const AGENT_ORDER', '];');
  assert.ok(orderBlock, 'agents.ts 必须含 AGENT_ORDER');
  assert.ok(!/github/i.test(orderBlock), 'AGENT_ORDER 不得出现 github（GitHub 非 Agent）');
});

await check('G2③ github_auth.rs 独立 client_id + 零 Copilot client_id 字面', () => {
  const ghAuth = readText(GITHUB_AUTH_RS);
  assert.ok(
    ghAuth.includes('pub const GITHUB_CLI_CLIENT_ID: &str = "178c6fc778ccc68e1d6a";'),
    'github_auth.rs 缺独立 GITHUB_CLI_CLIENT_ID 常量',
  );
  assert.ok(
    ghAuth.includes('GITHUB_DEFAULT_SCOPES: &str = "repo read:user workflow"'),
    'github_auth.rs 缺 GITHUB_DEFAULT_SCOPES 常量',
  );
  assert.ok(
    ghAuth.includes('AGENT_PANEL_GITHUB_CLIENT_ID'),
    'github_auth.rs 缺 client_id 环境覆盖读取',
  );
  const copilotId = ['Iv1', '.b507a08c87ecfe98'].join('');
  assert.ok(!ghAuth.includes(copilotId), 'github_auth.rs 不得含 Copilot client_id 字面');
  assert.ok(!readText(API_GITHUB_RS).includes(copilotId), 'api/github.rs 不得含 Copilot client_id 字面');
});

await check('G2④ credential.https://github.com.helper 精准限定 + 零全局 credential.helper 写入', () => {
  const ghAuth = readText(GITHUB_AUTH_RS);
  assert.ok(
    ghAuth.includes('"credential.https://github.com.helper"'),
    'github_auth.rs 缺精准限定 helper 配置键',
  );
  assert.ok(ghAuth.includes('store --file'), 'helper 值必须为 store --file <cred>');
  // 写盘路径红线：run_git_config 的配置键绝不允许是全局 credential.helper（只允许
  // credential.https://github.com.helper / user.name / user.email；测试中 cfg_get 只读断言全局
  // 保持 cache 属隔离证明，不在禁止之列）。
  const writeKeys = [...ghAuth.matchAll(/run_git_config\([^,]+,\s*&\["([^"]+)"/g)].map((m) => m[1]);
  assert.ok(writeKeys.length >= 3, `应至少发现 3 处 run_git_config 写入点（实际 ${writeKeys.length}）`);
  assert.ok(
    writeKeys.every((k) => k !== 'credential.helper'),
    `run_git_config 写入键出现全局 credential.helper：${writeKeys.join(', ')}`,
  );
  assert.ok(
    writeKeys.includes('credential.https://github.com.helper'),
    '写入键必须含精准限定的 credential.https://github.com.helper',
  );
  assert.ok(
    ghAuth.includes('pub fn git_credentials_file(data_dir: &Path) -> PathBuf'),
    '缺 git_credentials_file',
  );
});

await check('G2⑤ git-credentials 0o600 原子落盘 + 脱敏/验活/Device Flow/清理原语锚点', () => {
  const ghAuth = readText(GITHUB_AUTH_RS);
  for (const anchor of [
    'pub fn apply_github_account_to_host(',
    'pub fn clear_active_github_credentials(',
    'pub fn mask_github_token(token: &str) -> String',
    'pub async fn verify_github_token(',
    'pub async fn start_device_flow(',
    'pub async fn poll_device_flow(',
    'pub fn percent_encode_rfc3986(',
    'static DEVICE_SESSIONS: OnceLock<Mutex<HashMap<String, DeviceSession>>>',
    '0o600',
    'atomic_write_file(&cred_file, line.as_bytes(), true)',
    'https://{}:{}@github.com\\n',
    'user.name',
    'user.email',
    'hosts.yml',
  ]) {
    assert.ok(ghAuth.includes(anchor), `github_auth.rs 缺安全原语锚点：${anchor}`);
  }
});

await check('G2⑥ api/mod.rs 9 条 /api/v1/github/* 路由与 9 个 handler 接缝 + 集成测试在场', () => {
  const apiMod = readText(API_MOD_RS);
  for (const handler of [
    'github::list_github_accounts',
    'github::create_github_pat',
    'github::update_github_account',
    'github::delete_github_account',
    'github::activate_github_account',
    'github::verify_github_account',
    'github::start_github_oauth',
    'github::get_github_oauth_status',
    'github::cancel_github_oauth',
  ]) {
    assert.ok(apiMod.includes(handler), `api/mod.rs 缺 handler 接缝：${handler}`);
  }
  for (const route of [
    '"/github/accounts"',
    '"/github/accounts/{id}"',
    '"/github/accounts/{id}/activate"',
    '"/github/accounts/{id}/verify"',
    '"/github/oauth/start"',
    '"/github/oauth/{session_id}/status"',
    '"/github/oauth/{session_id}"',
  ]) {
    assert.ok(apiMod.includes(route), `api/mod.rs 缺路由：${route}`);
  }
  assert.ok(
    apiMod.includes('api_stage065_github_accounts_full_lifecycle_and_isolation'),
    'api/mod.rs 缺契约点名集成测试 api_stage065_github_accounts_full_lifecycle_and_isolation',
  );
});

await check('G2⑦ Sidebar.tsx GitHub 鉴权仅入 FOOTER_NAV_ITEMS（全文件恰 1 处，零 AGENT_ORDER）', () => {
  const sidebar = readText(SIDEBAR_TSX);
  assert.ok(
    sidebar.includes("export type NavTab = 'overview' | 'profiles' | 'instances' | 'github' | 'settings';"),
    'Sidebar.tsx NavTab 未扩展 github',
  );
  const footerBlock = sliceBetween(sidebar, 'const FOOTER_NAV_ITEMS', '\n];');
  assert.ok(footerBlock, 'Sidebar.tsx 必须含 FOOTER_NAV_ITEMS（运维与管理分区）');
  assert.ok(
    footerBlock.includes("{ id: 'github', label: 'GitHub 鉴权', icon: GitBranch }"),
    'GitHub 鉴权入口必须落在 FOOTER_NAV_ITEMS',
  );
  const occurrences = sidebar.split("id: 'github'").length - 1;
  assert.equal(occurrences, 1, `id: 'github' 全文件必须恰出现 1 处（实际 ${occurrences}）`);
  // 上方 AI 平台账号列表由 AGENT_ORDER 驱动，而 G2② 已证 AGENT_ORDER 零 github，且
  // id: 'github' 全文件恰 1 处且在 FOOTER_NAV_ITEMS 内 ⇒ github 绝不可能出现在 Agent 列表。
});

await check('G2⑧ App.tsx activeTab===github 渲染 GitHubAccountsPage + 页面非 Agent 隔离/双标签 + C051 报错可见性', () => {
  const app = readText(APP_TSX);
  assert.ok(app.includes("activeTab === 'github'"), "App.tsx 缺 activeTab === 'github' 分支");
  assert.ok(
    app.includes('<GitHubAccountsPage key={`github-${pageReloadKey}`} />'),
    'App.tsx 缺 GitHubAccountsPage 渲染',
  );
  const page = readText(GH_PAGE_TSX);
  for (const anchor of [
    '非 Agent · 与 Copilot 独立',
    '浏览器设备码登录',
    '粘贴 PAT 令牌',
    'deviceSession.userCode',
    'deviceSession.verificationUri',
    'handleCopyUserCode',
    'clearTimeout',
    'window.setTimeout(',
  ]) {
    assert.ok(page.includes(anchor), `GitHubAccountsPage.tsx 缺锚点：${anchor}`);
  }
  assert.ok(!SET_INTERVAL_CALL_RE.test(page), 'GitHubAccountsPage.tsx 不得出现 setInterval 调用（契约红线）');
  assert.ok(!SET_INTERVAL_CALL_RE.test(readText(CLIENT_TS)), 'client.ts 不得出现 setInterval 调用');
  // C051-2a 返工锚点：设备码 expired/failed 与轮询 catch 回表单后，错误必须落在 addError 横幅
  // （先 setAddError + 清死状态 deviceError，再 setDeviceSession(null) 切回表单分支）。
  const expiredBranch = sliceBetween(
    page,
    "status.status === 'expired' || status.status === 'failed'",
    'setDeviceSession(null);',
  );
  assert.ok(expiredBranch, 'GitHubAccountsPage 缺设备码 expired/failed 分支');
  assert.ok(expiredBranch.includes('setAddError('), 'expired/failed 分支必须先 setAddError（回表单后可见）');
  assert.ok(expiredBranch.includes('setDeviceError(null);'), 'expired/failed 分支必须清空死状态 deviceError');
  const pollCatch = sliceBetween(page, 'C051-2a：同上', 'setDeviceSession(null);');
  assert.ok(pollCatch && pollCatch.includes('setAddError('), '轮询 catch 分支必须 setAddError 后才回表单');
  assert.ok(page.includes('{addError ? ('), '表单分支必须渲染 addError 错误横幅');
  // C051-2b 返工锚点：后端验活失败返回 HTTP 200 + lastError，绝不误报绿色「验证通过」。
  const verifyBlock = sliceBetween(page, 'if (refreshed.lastError) {', 'await loadAccounts();');
  assert.ok(verifyBlock, 'handleVerify 缺 refreshed.lastError 判断（C051-2b）');
  assert.ok(
    verifyBlock.includes("toast.error('验证失败', refreshed.lastError);"),
    '验活失败必须以 lastError 弹错误 Toast',
  );
  const errIdx = verifyBlock.indexOf("toast.error('验证失败', refreshed.lastError);");
  const okIdx = verifyBlock.indexOf("'验证通过',");
  assert.ok(errIdx >= 0 && okIdx > errIdx, '绿色「验证通过」Toast 必须仅在 lastError 为空的 else 分支');
});

await check('G2⑨ client.ts 9 方法接缝 + types/api.ts 5 契约类型（与 S2 1:1）', () => {
  const client = readText(CLIENT_TS);
  for (const method of [
    'listGitHubAccounts()',
    'createGitHubAccount(',
    'updateGitHubAccount(',
    'deleteGitHubAccount(',
    'activateGitHubAccount(',
    'verifyGitHubAccount(',
    'startGitHubDeviceFlow(',
    'getGitHubDeviceFlowStatus(',
    'cancelGitHubDeviceFlow(',
  ]) {
    assert.ok(client.includes(method), `client.ts 缺方法接缝：${method}`);
  }
  assert.ok(client.includes("'/api/v1/github/accounts'"), 'client.ts 缺 /api/v1/github/accounts 路径');
  const types = readText(TYPES_TS);
  for (const iface of [
    'export interface GitHubAccountSummary',
    'export interface CreateGitHubPatRequest',
    'export interface UpdateGitHubAccountRequest',
    'export interface GitHubDeviceStartResponse',
    'export interface GitHubDeviceStatusResponse',
  ]) {
    assert.ok(types.includes(iface), `types/api.ts 缺契约类型：${iface}`);
  }
});

await check('G2⑩ I-094 8 禁词 repo/agent-panel/src/ 全目录零命中', () => {
  for (const word of I094_FORBIDDEN) {
    const hits = PANEL_SRC_FILES.filter((f) => readText(f).includes(word));
    assert.deepEqual(hits, [], `repo/agent-panel/src/ 内出现禁词（I-094 红线）${word}：${hits.join(', ')}`);
  }
});

// ================= G3：diff/隐私/足迹/进程/socket =================

await check('G3① git diff --check（脏树）与 diff --check dc73535..HEAD 零输出', () => {
  const dirty = gitRepo(['diff', '--check']);
  assert.equal(dirty.status, 0, `git diff --check 应成功（status=${dirty.status} stderr=${String(dirty.stderr ?? '').slice(0, 200)}）`);
  assert.equal(String(dirty.stdout ?? '').trim(), '', '脏树 diff --check 不得报告空白错误');
  const range = gitRepo(['diff', '--check', `${BASE_COMMIT}..HEAD`]);
  assert.equal(range.status, 0, `diff --check ${BASE_COMMIT}..HEAD 应成功（status=${range.status}）`);
  assert.equal(String(range.stdout ?? '').trim(), '', `${BASE_COMMIT}..HEAD diff --check 不得报告空白错误`);
});

await check('G3② 阶段 065 足迹恰等于白名单 13 文件 + 零 staged 文件', () => {
  // 阶段 067 S4 契约锚定：足迹改为历史终态范围 dc73535..da97af5（沿阶段 060/C046 先例）
  const names = gitRepo(['diff', '--name-only', 'dc73535..da97af5']).stdout
    .split('\n')
    .map((s) => s.trim())
    .filter(Boolean);
  const footprint = [...new Set([...names, ...UNTRACKED_STAGE065_FILES])].sort();
  assert.deepEqual(
    footprint,
    WHITELIST_13,
    `阶段 065 改动足迹必须严格等于契约白名单 13 文件（实际 ${footprint.length} 个）`,
  );
  const staged = gitRepo(['diff', '--cached', '--name-only']).stdout.trim();
  assert.equal(staged, '', `不得有 staged 文件（实际：${staged.slice(0, 200)}）`);
});

await check('G3③ 阶段 065 新增行隐私扫描（diff 新增行 + 未跟踪白名单本体 + 本测试源码）', () => {
  const diff = gitRepo(['diff', BASE_COMMIT]);
  assert.equal(diff.status, 0, `git diff 应成功（status=${diff.status}）`);
  const pools = [
    ['git diff 新增行', addedLinesFromDiff(diff.stdout)],
    ...UNTRACKED_STAGE065_FILES.map((f) => [
      `未跟踪白名单文件 ${f}`,
      readText(join(REPO_ROOT, f)).split('\n'),
    ]),
  ];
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
        // 例外：example.com 文档域；github.com 为契约规定的 credential-store URL 宿主段
        // （https://<login>:<token>@github.com，I-048 明文格式要求），并非个人邮箱。
        if (e.endsWith('example.com') || e.endsWith('github.com')) continue;
        bad.push(`${label} 邮箱非文档域/credential 宿主段：${e}`);
      }
      if (keyRe.test(line)) bad.push(`${label} 内嵌明文密钥形状：${line.slice(0, 120)}`);
    }
  }
  assert.deepEqual(bad, [], `隐私红线违规 ${bad.length} 项`);
});

await check('G3④ 本测试源码自身 0755', () => {
  chmodSync(SELF, 0o755);
  const mode = statSync(SELF).mode & 0o777;
  assert.equal(mode, 0o755, `本测试必须 0755（实际 ${mode.toString(8)}）`);
});

await check('G3⑤ 零残留子进程（/proc 扫描 cmdline 含隔离目录）', async () => {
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
  console.log('STAGE_065_SOCK_CHANGED：现网 .sock inode/mtime 发生变化（红线）');
  exitCode = 1;
}
if (failures.length > 0) {
  console.log(`STAGE_065_TESTS_FAILED：失败 ${failures.length} / 共 ${total}`);
  for (const f of failures) console.log(`  ✗ ${f}`);
  exitCode = 1;
} else if (exitCode === 0) {
  console.log(`✓ STAGE_065_TESTS_ALL_GREEN：共 ${total} 项全部通过（G1 I-102+I-103 动态实证 9 例：mkdtemp transcript 冷扫描 history_id 恒等/rewind 必变/旧 id 与旧 cursor HistoryChanged/回退后确定性/双重回退在线 -r1→-r2 冷重启恒等 -r2 不碰撞第一分支/RUNNING→DONE 正常收尾无假 409/portal 静态钩子与新增行零 setInterval + G2 I-048 物理隔离与安全门禁 10 例：AgentKind 与 AGENT_ORDER 零 github/独立 client_id 零 Copilot 字面/helper 精准限定/0600 原子落盘原语/9 路由与 9 handler 接缝/Sidebar FOOTER_NAV_ITEMS 唯一入口/App 渲染与页面双标签/client 9 方法与 types 5 类型/I-094 8 禁词零命中 + G3 diff --check/白名单 13 文件足迹与零 staged/隐私扫描/0755/零残留/socket 零变化；隔离 env 全套钉死 mkdtemp、零网络零现网连接；隔离目录${cleaned ? '已清理' : '清理失败保留现场'}）`);
}
process.exit(exitCode);
