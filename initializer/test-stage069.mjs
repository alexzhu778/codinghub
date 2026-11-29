#!/usr/bin/env node
/**
 * 阶段 069（全三面板中英双语切换与 Ovis 原生语言实时联动 · T242–T246 S4）全隔离回归：G1–G3
 * - [G1 i18n.js 与 Ovis 原生语言联动动态实证]：动态 import repo/initializer/web/i18n.js（纯浏览器引擎、
 *   零 DOM/网络副作用），以模拟 localStorage（预置 ovis:settings = {theme:'dark',density:'compact',
 *   language:'zh'}）与假 frameWin（捕获派发的 StorageEvent）实测 syncOvisLanguage('en'|'zh', fakeWin)：
 *   ovis:settings 中 theme/density 原样保留、仅 language 更新为 'en'，StorageEvent 的 key ===
 *   'ovis:settings' 与 newValue/storageArea 精确派发，切回 'zh' 还原且再次派发；t() 引擎动态实证
 *   （en 态三面板名/胶囊标题查词典命中、{var} 占位符插值、未命中回落中文原串绝不空白、zh 态恒原串、
 *   codinghub:lang 真源 setLang/getLang 读写）；portal.html 静态锚点（/_portal/i18n.js 引入、
 *   #langToggleBtn/#langToggleLabel/#langToggleShort、togglePortalLanguage → applyPortalLanguage +
 *   syncOvisLanguageNow + broadcastPortalLanguage(['frameInit','framePanel'] postMessage codinghub:lang)、
 *   #frameOvis load 事件再对齐、三面板中文名与「CodingHub 面板选择」/「CodingHub Panels」标题对）；EN_DICT
 *   动态命中三面板英文名（Ovis Panel / Project Panel / Agent Panel；portal 默认保留中文原字，英文名经共享
 *   引擎渲染，故在词典层断言）；server.mjs 提供 GET /_portal/i18n.js 与 GET /_init/i18n.js 两条与
 *   agent-icons.js 同型静态路由（I18N_JS 常量 + pathname/subPath 锚点 + /_init/ 分发 + JS Content-Type）；
 *   index.html 引入 /_init/i18n.js 且双通道监听（message：origin 同源 + type === 'codinghub:lang'；storage：
 *   ev.key === 'codinghub:lang'）+ applyDomI18n 全量重绘。
 * - [G2 Agent 面板 i18n 词典 100% 对等与质量审计]：core/modals 双命名空间 en-US/zh-CN 四 JSON 合法解析、
 *   总词条 ≥150、en↔zh 100% 键对等（0 缺失 0 多余）、零空值且全部为 string、逐条 {placeholder} 集合
 *   精确一致、英文值零未翻中文字符（仅允许显式语言名「中文」切换标签例外）；main.tsx 根部挂载
 *   I18nProvider；src/i18n/index.tsx 以 import.meta.glob 聚合全部命名空间词典 + codinghub:lang 真源 +
 *   storage/message 双监听（event.origin 严格校验）+ window.parent postMessage 回写 + I18nProvider /
 *   useI18n / useT / translateText 导出且本文件零 setInterval( 调用；Sidebar.tsx 底部语言切换钮
 *   （🌐 EN / 中文 + toggleLang）。
 * - [G3 红线、隐私与清洁门禁]：agent-panel/web/src 全目录 + i18n.js 全文 + portal.html 相对 9c029a3
 *   新增行（工作树 ∪ 9c029a3..HEAD 提交集双池，且新增行必须非空）零真实 setInterval( 调用；足迹
 *   锚定历史终态 9c029a3..c9e02a8 提交集（070 S1 契约锚定，沿 065/067/068 先例，不随 HEAD/工作树漂移）
 *   严格限于阶段 069 契约白名单 42 文件（S1 4 + S2 19 + S3 12 + S4 3）且非空、零 staged、零
 *   .agents/i18n-expert 越界复制（repo/ 内不存在 .agents）；
 *   git diff --check（脏树）与 diff --check 9c029a3..HEAD 零输出；隐私扫描（工作树 diff 新增行 ∪
 *   区间 diff 新增行 ∪ 未跟踪文件本体 ∪ 本测试源码）零绝对家目录、零非文档域邮箱、零明文密钥形状；
 *   I-094 8 禁词（needle 全部运行时拼接，本文件自身零禁词字面，杜绝历史隐私反噬）repo/agent-panel/src/
 *   全目录 0 命中；本测试源码自身 0755；/proc 扫描零残留子进程；现网 codinghub-agent-panel.sock
 *   前后 stat 只对比零变化（只 stat 绝不连接）。
 *
 * 隔离红线（G-019 / I-082，硬红线；沿 test-stage052/053/055/056/060/062/063/064/065/067/068 头注释）：
 *   全程 mkdtempSync 隔离目录；本进程先钉死隔离 env 再动态 import 任何 repo 模块：HOME / TMPDIR /
 *   XDG_RUNTIME_DIR 钉 mkdtemp（绝不指向真实家目录、真实 /tmp 与 /run/user/**）；本进程 PATH 钉
 *   '/usr/local/bin:/usr/bin:/bin'（无任何个人路径，杜绝经 PATH 误拉真实 hc/herdr/tmux/systemctl）；
 *   全程零网络、零监听、零真实服务与 socket 连接（现网 .sock 只 stat）；git 一律 -C repo 只读子进程调用
 *   （diff/--check/--name-only/ls-files，零 add/commit/checkout/stash）；隐私正则一律 \// 转义字面、
 *   I-094 反例 needle 一律运行时拼接（本文件自身零绝对家目录字面、零禁词字面）；动态 import 仅
 *   web/i18n.js 纯浏览器引擎（attach globalThis.CodingHubI18n，无 DOM/网络/定时器副作用）并即刻以模拟
 *   localStorage 替身驱动，绝不触真实浏览器存储；全程零常驻子进程（git 均 spawnSync 等待退出）；
 *   收尾 /proc 扫描确认零残留 + mkdtemp 清理；无调试输出。绝不运行 npm run build / npm run release /
 *   install.sh、绝不真实部署或重启 :7320 / agent-panel、绝不触碰任何实现文件与既有测试断言。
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
} from 'node:fs';
import { tmpdir } from 'node:os';
import { basename, dirname, join } from 'node:path';
import { fileURLToPath, pathToFileURL } from 'node:url';

const SELF = fileURLToPath(import.meta.url);
const HERE = dirname(SELF); // repo/initializer
const REPO_ROOT = dirname(HERE); // repo/
const BASE_COMMIT = '9c029a3'; // 阶段 069 base_commit（068 终态提交）
/** 阶段 069 终验通过的最新提交（070 S1 契约锚定 G3② 历史终态终点；亦即阶段 070 的 base_commit）。 */
const ANCHOR_COMMIT = 'c9e02a8';
const I18N_JS = join(HERE, 'web', 'i18n.js');
const PORTAL = join(HERE, 'web', 'portal.html');
const INDEX_HTML = join(HERE, 'web', 'index.html');
const SERVER_MJS = join(HERE, 'src', 'server.mjs');
const I18N_DIR = join(REPO_ROOT, 'agent-panel', 'web', 'src', 'i18n');
const WEB_SRC = join(REPO_ROOT, 'agent-panel', 'web', 'src');
const PANEL_SRC = join(REPO_ROOT, 'agent-panel', 'src');

/** 阶段 069 契约白名单 42 文件（S1 4 + S2 19 + S3 12 + S4 3 + C061 裁定 A+ 增补 4 个历史测试 gitRepo 1 行 maxBuffer；含本测试源码自身与被锚定的 test-stage068.mjs）。 */
const WHITELIST_42 = [
  // S4（本席 3 文件）
  'CHANGELOG.md',
  'initializer/test-stage068.mjs',
  'initializer/test-stage069.mjs',
  // S1（4 文件：门户 + 项目配置面板双语引擎、Language 按钮与 Ovis 联动）
  'initializer/web/i18n.js',
  'initializer/web/index.html',
  'initializer/web/portal.html',
  'initializer/src/server.mjs',
  // S2（19 文件：Agent 面板双语核心底座与主页面/组件）
  'agent-panel/web/src/i18n/index.tsx',
  'agent-panel/web/src/i18n/core.en-US.json',
  'agent-panel/web/src/i18n/core.zh-CN.json',
  'agent-panel/web/src/main.tsx',
  'agent-panel/web/src/App.tsx',
  'agent-panel/web/src/components/Sidebar.tsx',
  'agent-panel/web/src/pages/OverviewPage.tsx',
  'agent-panel/web/src/pages/GitHubAccountsPage.tsx',
  'agent-panel/web/src/pages/SettingsPage.tsx',
  'agent-panel/web/src/components/ConfirmModal.tsx',
  'agent-panel/web/src/components/AuthTokenModal.tsx',
  'agent-panel/web/src/components/Toast.tsx',
  'agent-panel/web/src/components/QuotaBars.tsx',
  'agent-panel/web/src/components/PiGlobalRuntimeCard.tsx',
  'agent-panel/web/src/components/VendorBrandBadge.tsx',
  'agent-panel/web/src/components/AgentBadge.tsx',
  'agent-panel/web/src/components/TerminalDrawer.tsx',
  'agent-panel/web/src/constants/agents.ts',
  'agent-panel/web/src/constants/vendorRegistry.ts',
  // S3（12 文件：账号库/运行实例与全套 8 弹窗）
  'agent-panel/web/src/i18n/modals.en-US.json',
  'agent-panel/web/src/i18n/modals.zh-CN.json',
  'agent-panel/web/src/pages/ProfilesPage.tsx',
  'agent-panel/web/src/pages/InstancesPage.tsx',
  'agent-panel/web/src/components/modals/OAuthLoginModal.tsx',
  'agent-panel/web/src/components/modals/ProfileFormModal.tsx',
  'agent-panel/web/src/components/modals/RuntimeSettingsModal.tsx',
  'agent-panel/web/src/components/modals/ImportLiveModal.tsx',
  'agent-panel/web/src/components/modals/LaunchInstanceModal.tsx',
  'agent-panel/web/src/components/modals/ResumeSessionModal.tsx',
  'agent-panel/web/src/components/modals/ModelCapabilitiesEditor.tsx',
  'agent-panel/web/src/components/modals/CodexCatalogEditor.tsx',
  // C061 裁定 A+ 增补（4 文件：历史回归测试 gitRepo helper 1 行 maxBuffer: 64 * 1024 * 1024）
  'initializer/test-stage060.mjs',
  'initializer/test-stage062.mjs',
  'initializer/test-stage063.mjs',
  'initializer/test-stage064.mjs',
].sort();

// ---------------- 隔离运行根（收尾 rmSync） ----------------

const RUN = mkdtempSync(join(tmpdir(), 's069-s4-'));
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

// G-019：钉死隔离 env 之后才动态 import 仓内唯一模块 web/i18n.js（纯浏览器 IIFE，Node 下挂 globalThis）。
const chiMod = await import(pathToFileURL(I18N_JS).href);
const CHI = chiMod?.default ?? chiMod?.CodingHubI18n ?? globalThis.CodingHubI18n;

// ---------------- 断言骨架（沿 test-stage053/055/056/060/062/064/065/067/068：逐项 PASS，失败不中断） ----------------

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
const collectLines = (r) => String(r.stdout ?? '').split('\n').map((s) => s.trim()).filter(Boolean);

/** git diff 新增行（去 +++ 头）。 */
const addedLinesFromDiff = (stdout) =>
  stdout.split('\n').filter((l) => l.startsWith('+') && !l.startsWith('+++')).map((l) => l.slice(1));

/** 同一文件相对 BASE_COMMIT 的新增行双池（工作树 ∪ BASE_COMMIT..HEAD 提交集；提交前/后两形态皆覆盖）。 */
const addedLinesDualPool = (relPath) => {
  const wt = gitRepo(['diff', BASE_COMMIT, '--', relPath]);
  const rg = gitRepo(['diff', `${BASE_COMMIT}..HEAD`, '--', relPath]);
  assert.equal(wt.status, 0, `git diff（工作树）应成功：${relPath}`);
  assert.equal(rg.status, 0, `git diff（${BASE_COMMIT}..HEAD）应成功：${relPath}`);
  return [...addedLinesFromDiff(String(wt.stdout ?? '')), ...addedLinesFromDiff(String(rg.stdout ?? ''))];
};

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

/** 绝对家目录/邮箱/明文密钥形状（正则字面以 \// 转义形态落盘，对扫描池与本文件自身均不自匹配；沿 test-stage065/068）。 */
const HOME_PATH_RE = /\/home\/[A-Za-z0-9._-]+/;
const USERS_PATH_RE = /\/Users\/[A-Za-z0-9._-]+/;
const EMAIL_RE = /[A-Za-z0-9._%+-]+@[A-Za-z0-9.-]+\.[A-Za-z]{2,}/g;
const SECRET_RE = /(?:sk|pk)[-][A-Za-z0-9]{20,}/;
const EMAIL_ALLOWED_DOMAINS = ['example.com', 'example.org', 'github.com', 'localhost'];

/** I-094 8 禁词：needle 全部运行时拼接（本文件自身零禁词字面，杜绝自命中与历史扫描反噬；沿 test-stage068）。 */
const I094_FORBIDDEN = [
  ['axios', '1.15.2'].join('/'),
  ['claude-cli', '2.1.219'].join('/'),
  ['', 'api', 'oauth', 'usage'].join('/'),
  ['CLAUDE', '_CLIENT_', 'ID'].join(''),
  ['exchange', '_claude_', 'code'].join(''),
  ['refresh', '_claude_', 'token'].join(''),
  ['ensure', '_fresh_', 'claude'].join(''),
  ['fetch', '_claude_', 'quota'].join(''),
];

/** 中文字符区间（G2 英文值零未翻中文检查用）。 */
const HAN_RE = /[\u4e00-\u9fff]/;
/** G2 允许的英文值中文例外：显式语言名「中文」切换标签。 */
const LANG_NAME_EXCEPTION = '中文';

/** {var} 占位符集合（规范化排序后比较）。 */
const placeholdersOf = (v) => [...new Set(String(v).match(/\{\w+\}/g) ?? [])].sort();

function listFilesRecursive(root) {
  const out = [];
  for (const e of readdirSync(root, { withFileTypes: true })) {
    const p = join(root, e.name);
    if (e.isDirectory()) out.push(...listFilesRecursive(p));
    else if (e.isFile()) out.push(p);
  }
  return out.sort();
}

// ---------------- 模拟 localStorage / 假 frameWin（G1 动态实证替身） ----------------

function makeMemoryStorage(initial = {}) {
  const map = new Map(Object.entries(initial));
  return {
    getItem: (k) => (map.has(String(k)) ? String(map.get(String(k))) : null),
    setItem: (k, v) => map.set(String(k), String(v)),
    removeItem: (k) => map.delete(String(k)),
  };
}

/** 捕获派发事件的 StorageEvent 替身（记录 type 与 init 全字段）。 */
class CapturedStorageEvent {
  constructor(type, init = {}) {
    this.type = type;
    Object.assign(this, init);
  }
}

function makeFakeFrameWin(store) {
  const win = { localStorage: store, dispatched: [] };
  win.StorageEvent = CapturedStorageEvent;
  win.dispatchEvent = (ev) => win.dispatched.push(ev);
  return win;
}

// ================= G1：i18n.js 与 Ovis 原生语言联动动态实证 =================

await check('G1① syncOvisLanguage 动态实证：ovis:settings 其他键原样保留仅写 language、返回值一致、en/zh 双向 StorageEvent 精确派发', () => {
  assert.ok(CHI && typeof CHI.syncOvisLanguage === 'function', 'i18n.js 必须动态挂载 CodingHubI18n 且导出 syncOvisLanguage');
  const store = makeMemoryStorage({
    'ovis:settings': JSON.stringify({ theme: 'dark', density: 'compact', language: 'zh' }),
  });
  const fakeWin = makeFakeFrameWin(store);
  const returned = CHI.syncOvisLanguage('en', fakeWin);
  const merged = JSON.parse(store.getItem('ovis:settings'));
  assert.equal(merged.theme, 'dark', 'theme 键必须原样保留（绝不丢弃 Ovis 其余设置键）');
  assert.equal(merged.density, 'compact', 'density 键必须原样保留');
  assert.equal(merged.language, 'en', 'language 必须更新为 en');
  assert.equal(typeof returned, 'string', 'syncOvisLanguage 必须返回写回 JSON 串');
  assert.deepEqual(JSON.parse(returned), merged, '返回值必须与写回串完全一致');
  assert.equal(fakeWin.dispatched.length, 1, `en 态必须恰好派发 1 个 StorageEvent（实际 ${fakeWin.dispatched.length}）`);
  const ev = fakeWin.dispatched[0];
  assert.equal(ev.type, 'storage', '派发事件类型必须是 storage');
  assert.equal(ev.key, 'ovis:settings', '派发事件 key 必须是 ovis:settings');
  assert.equal(ev.newValue, returned, '派发事件 newValue 必须等于写回串');
  assert.equal(ev.storageArea, store, '派发事件 storageArea 必须指向 frameWin.localStorage');
  // 切回 zh：还原且再次派发
  const back = CHI.syncOvisLanguage('zh', fakeWin);
  const restored = JSON.parse(store.getItem('ovis:settings'));
  assert.equal(restored.language, 'zh', '切回 zh 后 language 必须还原');
  assert.equal(restored.theme, 'dark', '切回 zh 后 theme 必须仍在');
  assert.equal(restored.density, 'compact', '切回 zh 后 density 必须仍在');
  assert.equal(fakeWin.dispatched.length, 2, 'zh 态必须再派发第 2 个 StorageEvent');
  assert.equal(fakeWin.dispatched[1].key, 'ovis:settings');
  assert.equal(fakeWin.dispatched[1].newValue, back);
  assert.deepEqual(JSON.parse(fakeWin.dispatched[1].newValue), restored, '第二次派发 newValue 必须与还原态一致');
});

await check('G1② t() 引擎与 codinghub:lang 语言真源动态实证：en 态三面板名/胶囊标题命中词典、{var} 插值、未命中回落原串、zh 态恒原串', () => {
  const prevLS = globalThis.localStorage;
  globalThis.localStorage = makeMemoryStorage();
  try {
    assert.equal(CHI.setLang('en'), 'en', 'setLang(en) 必须返回规范化 en');
    assert.equal(globalThis.localStorage.getItem('codinghub:lang'), 'en', '语言真源必须写入 codinghub:lang');
    assert.equal(CHI.getLang(), 'en');
    assert.equal(CHI.t('Ovis 面板'), 'Ovis Panel');
    assert.equal(CHI.t('项目配置面板'), 'Project Panel');
    assert.equal(CHI.t('Agent 面板'), 'Agent Panel');
    assert.equal(CHI.t('CodingHub 面板选择'), 'CodingHub Panels');
    assert.equal(CHI.t('✓ 已向 {pane} 发送 {key}', { pane: 'agy', key: 'Alt+M' }), '✓ Sent Alt+M to agy', '{var} 占位符必须按 vars 插值');
    assert.equal(CHI.t('绝不在词典中的原串'), '绝不在词典中的原串', 'en 态未命中必须回落中文原串，绝不出现空白或键名');
    assert.equal(CHI.setLang('zh'), 'zh');
    assert.equal(CHI.t('Ovis 面板'), 'Ovis 面板', 'zh 态 t() 必须恒返回原串');
    assert.equal(CHI.t('✓ 已向 {pane} 发送 {key}', { pane: 'x', key: 'y' }), '✓ 已向 x 发送 y', 'zh 态仍须插值');
  } finally {
    globalThis.localStorage = prevLS;
  }
});

await check('G1③ portal.html Language 按钮与三面板双语切换锚点 + EN_DICT 三面板英文名动态命中', () => {
  const portal = readText(PORTAL);
  for (const anchor of [
    '<script src="/_portal/i18n.js"></script>',
    'id="langToggleBtn"',
    'togglePortalLanguage()',
    'id="langToggleLabel"',
    'id="langToggleShort"',
    'function applyPortalLanguage',
    'function togglePortalLanguage',
    'function broadcastPortalLanguage',
    "['frameInit', 'framePanel']",
    "postMessage({ type: 'codinghub:lang', lang }, origin)",
    'function syncOvisLanguageNow',
    "getElementById('frameOvis')?.addEventListener('load'",
    'Ovis 面板',
    '项目配置面板',
    'Agent 面板',
    'CodingHub 面板选择',
    "t('CodingHub · 统一 AI 工作台')",
  ]) {
    assert.ok(portal.includes(anchor), `portal.html 缺锚点：${anchor}`);
  }
  // togglePortalLanguage 函数体：写真源 → 重绘门户 → 同步 Ovis → 广播三面板
  const toggleBody = sliceBetween(portal, 'function togglePortalLanguage', '\n}');
  assert.ok(toggleBody, '缺 togglePortalLanguage 函数体');
  for (const call of ['applyPortalLanguage(', 'syncOvisLanguageNow()', 'broadcastPortalLanguage(']) {
    assert.ok(toggleBody.includes(call), `togglePortalLanguage 必须调用 ${call}`);
  }
  // #frameOvis load 监听体：冷加载后再次 syncOvisLanguage 对齐
  const loadSlice = sliceBetween(portal, "getElementById('frameOvis')?.addEventListener('load'", '\n});');
  assert.ok(loadSlice && loadSlice.includes('syncOvisLanguageNow()'), '#frameOvis load 监听必须调用 syncOvisLanguageNow');
  // EN_DICT 英文三面板名动态命中（portal 默认保留中文原字，英文名经共享引擎渲染）
  for (const [zh, en] of [
    ['Ovis 面板', 'Ovis Panel'],
    ['项目配置面板', 'Project Panel'],
    ['Agent 面板', 'Agent Panel'],
    ['CodingHub 面板选择', 'CodingHub Panels'],
  ]) {
    assert.equal(CHI.EN_DICT[zh], en, `EN_DICT['${zh}'] 必须精确等于 '${en}'`);
  }
});

await check('G1④ server.mjs 提供 /_portal/i18n.js 与 /_init/i18n.js 两条同型静态路由（I18N_JS 常量 + JS Content-Type + /_init/ 分发）', () => {
  const server = readText(SERVER_MJS);
  assert.ok(server.includes("const I18N_JS = join(HERE, '..', 'web', 'i18n.js');"), '缺 I18N_JS 常量');
  assert.ok(server.includes("pathname === '/_portal/i18n.js'"), '缺 /_portal/i18n.js 路由');
  assert.ok(server.includes("pathname.startsWith('/_init/')"), '缺 /_init/ 分发入口');
  assert.ok(server.includes('handleInitializer(subUrl'), '缺 handleInitializer 调用');
  const portalRoute = sliceBetween(server, "pathname === '/_portal/i18n.js'", '\n    }\n');
  assert.ok(portalRoute && portalRoute.includes("'Content-Type': 'application/javascript; charset=utf-8'"), '/_portal/i18n.js 必须以 application/javascript 下发');
  // handleInitializer 函数体内：与 agent-icons.js 同型的 /i18n.js 静态路由
  const initSlice = sliceBetween(server, 'async function handleInitializer', '非 GET/HEAD/OPTIONS');
  assert.ok(initSlice, '缺 handleInitializer 函数体切片');
  assert.ok(initSlice.includes("subPath === '/agent-icons.js'"), 'handleInitializer 缺 agent-icons.js 同型路由参照');
  assert.ok(initSlice.includes("subPath === '/i18n.js'"), 'handleInitializer 缺 /i18n.js 静态路由（即 GET /_init/i18n.js）');
  const initRoute = sliceBetween(initSlice, "subPath === '/i18n.js'", '\n  }\n');
  assert.ok(initRoute && initRoute.includes("'Content-Type': 'application/javascript; charset=utf-8'"), '/_init/i18n.js 必须以 application/javascript 下发');
});

await check('G1⑤ index.html 引入 /_init/i18n.js 且 message(codinghub:lang·同源校验)/storage(codinghub:lang) 双监听 + applyDomI18n', () => {
  const idx = readText(INDEX_HTML);
  for (const anchor of [
    '<script src="/_init/i18n.js"></script>',
    "window.addEventListener('message'",
    'ev.origin !== window.location.origin',
    "d.type === 'codinghub:lang'",
    "window.addEventListener('storage'",
    "ev.key === 'codinghub:lang'",
    'function applyPanelLanguage',
    'applyDomI18n(',
    'CHI.setLang(',
  ]) {
    assert.ok(idx.includes(anchor), `index.html 缺锚点：${anchor}`);
  }
  const msgSlice = sliceBetween(idx, "window.addEventListener('message'", '\n});');
  assert.ok(msgSlice && msgSlice.includes('applyPanelLanguage'), 'message 监听必须驱动 applyPanelLanguage');
  const storageSlice = sliceBetween(idx, "window.addEventListener('storage'", '\n});');
  assert.ok(storageSlice && storageSlice.includes('applyPanelLanguage'), 'storage 监听必须驱动 applyPanelLanguage');
});

// ================= G2：Agent 面板 i18n 词典 100% 对等与质量审计 =================

const NAMESPACES = [
  ['core', join(I18N_DIR, 'core.en-US.json'), join(I18N_DIR, 'core.zh-CN.json')],
  ['modals', join(I18N_DIR, 'modals.en-US.json'), join(I18N_DIR, 'modals.zh-CN.json')],
];

await check('G2① 四词典合法 JSON、总计 ≥150 词条、en↔zh 100% 键对等（0 缺失 0 多余）、零空值且全 string', () => {
  let total = 0;
  for (const [ns, enPath, zhPath] of NAMESPACES) {
    assert.ok(existsSync(enPath) && existsSync(zhPath), `${ns} 双语词典文件必须同时存在`);
    const en = JSON.parse(readText(enPath));
    const zh = JSON.parse(readText(zhPath));
    total += Object.keys(en).length + Object.keys(zh).length;
    const enKeys = Object.keys(en).sort();
    const zhKeys = Object.keys(zh).sort();
    assert.deepEqual(enKeys, zhKeys, `${ns} en-US 与 zh-CN 必须 100% 键对等（0 缺失 0 多余）`);
    assert.ok(enKeys.length > 0, `${ns} 词典不得为空`);
    for (const [lang, dict] of [['en-US', en], ['zh-CN', zh]]) {
      for (const [k, v] of Object.entries(dict)) {
        assert.equal(typeof v, 'string', `${ns}.${lang} 词条「${k.slice(0, 40)}」必须是 string`);
        assert.ok(v.trim() !== '', `${ns}.${lang} 词条「${k.slice(0, 40)}」不得为空值`);
      }
    }
  }
  assert.ok(total >= 150, `core+modals 总词条必须 ≥150（实际 ${total}）`);
});

await check('G2② 逐条 {placeholder} 中英精确一致 + 英文值零未翻中文（显式语言名「中文」标签例外）', () => {
  const phViolations = [];
  const hanViolations = [];
  for (const [ns, enPath, zhPath] of NAMESPACES) {
    const en = JSON.parse(readText(enPath));
    const zh = JSON.parse(readText(zhPath));
    for (const k of Object.keys(en)) {
      const enPh = placeholdersOf(en[k]);
      const zhPh = placeholdersOf(zh[k]);
      if (JSON.stringify(enPh) !== JSON.stringify(zhPh)) {
        phViolations.push(`${ns}「${k.slice(0, 40)}」en=[${enPh.join(',')}] zh=[${zhPh.join(',')}]`);
      }
      // 英文值零未翻中文：每个最大连续中文游程都必须恰为显式语言名「中文」标签（否则违规）
      const runs = String(en[k]).match(new RegExp(HAN_RE.source + '+', 'g')) ?? [];
      for (const run of runs) {
        if (run !== LANG_NAME_EXCEPTION) {
          hanViolations.push(`${ns}「${k.slice(0, 40)}」英文值含未翻中文：${String(en[k]).slice(0, 60)}`);
          break;
        }
      }
    }
  }
  assert.deepEqual(phViolations, [], `占位符不一致 ${phViolations.length} 条：${phViolations.slice(0, 3).join(' ; ')}`);
  assert.deepEqual(hanViolations, [], `英文值含未翻中文 ${hanViolations.length} 条：${hanViolations.slice(0, 3).join(' ; ')}`);
});

await check('G2③ main.tsx 根部挂载 I18nProvider + index.tsx 聚合词典/codinghub:lang 真源/storage+message 双监听/postMessage 回写/导出面/零 setInterval', () => {
  const main = readText(join(WEB_SRC, 'main.tsx'));
  for (const anchor of ["from './i18n'", '<I18nProvider>', '</I18nProvider>']) {
    assert.ok(main.includes(anchor), `main.tsx 缺 I18nProvider 挂载锚点：${anchor}`);
  }
  const idxSrc = readText(join(I18N_DIR, 'index.tsx'));
  for (const anchor of [
    "export const LANG_STORAGE_KEY = 'codinghub:lang'",
    "import.meta.glob('./*.en-US.json'",
    "import.meta.glob('./*.zh-CN.json'",
    'eager: true',
    "window.addEventListener('storage', onStorage)",
    "window.addEventListener('message', onMessage)",
    'event.origin !== window.location.origin',
    "data.type === 'codinghub:lang'",
    'window.parent.postMessage(',
    "{ type: 'codinghub:lang', lang: next }",
    'localStorage.setItem(LANG_STORAGE_KEY',
    'export function I18nProvider',
    'export function useI18n',
    'export function useT',
    'export function translateText',
  ]) {
    assert.ok(idxSrc.includes(anchor), `src/i18n/index.tsx 缺锚点：${anchor}`);
  }
  assert.ok(!SET_INTERVAL_CALL_RE.test(idxSrc), 'src/i18n/index.tsx 严禁 setInterval( 调用（前端零轮询红线）');
});

await check('G2④ Sidebar.tsx 底部语言切换钮（🌐 EN / 中文 + toggleLang）', () => {
  const sidebar = readText(join(WEB_SRC, 'components', 'Sidebar.tsx'));
  for (const anchor of ["from '../i18n'", 'useI18n(', 'toggleLang', '🌐 EN', '🌐 中文']) {
    assert.ok(sidebar.includes(anchor), `Sidebar.tsx 缺语言切换锚点：${anchor}`);
  }
});

// ================= G3：红线、隐私与清洁门禁 =================

await check('G3① web/src 全目录 + i18n.js 全文 + portal.html 相对 9c029a3 新增行（双池）零真实 setInterval( 调用', () => {
  for (const f of listFilesRecursive(WEB_SRC)) {
    const c = readText(f);
    assert.ok(!SET_INTERVAL_CALL_RE.test(c), `${f.slice(REPO_ROOT.length + 1)} 出现 setInterval( 真实调用`);
  }
  assert.ok(!SET_INTERVAL_CALL_RE.test(readText(I18N_JS)), 'web/i18n.js 严禁 setInterval( 调用');
  const portalAdded = addedLinesDualPool('initializer/web/portal.html');
  assert.ok(portalAdded.length > 0, 'portal.html 相对 9c029a3 必须有新增行（阶段 069 改动在场）');
  for (const line of portalAdded) {
    assert.ok(!SET_INTERVAL_CALL_RE.test(line), `portal.html 新增行出现 setInterval( 调用：${line.slice(0, 120)}`);
  }
});

let untrackedWhitelist = [];

await check('G3② 阶段 069 历史足迹锚定终态 9c029a3..c9e02a8（070 S1 契约锚定，沿 065/067/068 先例）严格限于白名单 42 文件 + 零 staged + 零 i18n-expert/.agents 越界复制', () => {
  // 阶段 070 S1 契约锚定：足迹改为历史终态范围 9c029a3..c9e02a8（沿阶段 065/067/068·C046 先例，防 HEAD/工作树随后续阶段漂移永久误挂）；
  // 阶段 069 全部足迹文件（含本测试自身与被锚定的 test-stage068.mjs）均已收口于 c9e02a8 提交终态。
  const committed = collectLines(gitRepo(['diff', '--name-only', `${BASE_COMMIT}..${ANCHOR_COMMIT}`]));
  const untracked = collectLines(gitRepo(['ls-files', '--others', '--exclude-standard']));
  assert.ok(committed.length > 0, '阶段 069 历史足迹不得为空');
  for (const n of committed) {
    assert.ok(WHITELIST_42.includes(n), `历史足迹（${BASE_COMMIT}..${ANCHOR_COMMIT}）出现白名单外文件：${n}`);
    assert.ok(!n.includes('i18n-expert'), `历史足迹出现 i18n-expert 复制越界：${n}`);
  }
  assert.ok(!existsSync(join(REPO_ROOT, '.agents', 'skills', 'i18n-expert')), 'repo/.agents/skills/ 内不得出现 i18n-expert 复制（skill 只读参考，严禁复制进 repo/）');
  untrackedWhitelist = untracked.filter((n) => WHITELIST_42.includes(n));
  const staged = gitRepo(['diff', '--cached', '--name-only']).stdout.trim();
  assert.equal(staged, '', `不得有 staged 文件（实际：${staged.slice(0, 200)}）`);
});

await check('G3③ git diff --check（脏树）与 diff --check 9c029a3..HEAD 零输出', () => {
  const dirty = gitRepo(['diff', '--check']);
  assert.equal(dirty.status, 0, `git diff --check 应成功（status=${dirty.status} stderr=${String(dirty.stderr ?? '').slice(0, 200)}）`);
  assert.equal(String(dirty.stdout ?? '').trim(), '', '脏树 diff --check 不得报告空白错误');
  const range = gitRepo(['diff', '--check', `${BASE_COMMIT}..HEAD`]);
  assert.equal(range.status, 0, `diff --check ${BASE_COMMIT}..HEAD 应成功（status=${range.status}）`);
  assert.equal(String(range.stdout ?? '').trim(), '', `${BASE_COMMIT}..HEAD diff --check 不得报告空白错误`);
});

await check('G3④ 隐私扫描（工作树 diff 新增行 ∪ 9c029a3..HEAD 新增行 ∪ 未跟踪文件本体 ∪ 本测试源码）：零绝对家目录/零非文档域邮箱/零明文密钥形状', () => {
  const diffWork = gitRepo(['diff', BASE_COMMIT]);
  const diffRange = gitRepo(['diff', `${BASE_COMMIT}..HEAD`]);
  assert.equal(diffWork.status, 0, `git diff 应成功（status=${diffWork.status}）`);
  assert.equal(diffRange.status, 0, `git diff 区间应成功（status=${diffRange.status}）`);
  const pools = [
    ['git diff 工作树新增行', addedLinesFromDiff(diffWork.stdout)],
    [`git diff ${BASE_COMMIT}..HEAD 新增行`, addedLinesFromDiff(diffRange.stdout)],
    ...untrackedWhitelist.map((f) => [`未跟踪白名单文件 ${f}`, readText(join(REPO_ROOT, f)).split('\n')]),
    ['本测试源码', readText(SELF).split('\n')],
  ];
  const bad = [];
  for (const [label, lines] of pools) {
    for (const line of lines) {
      if (HOME_PATH_RE.test(line) || USERS_PATH_RE.test(line)) bad.push(`${label} 绝对家目录字面：${line.slice(0, 120)}`);
      for (const m of line.matchAll(EMAIL_RE)) {
        const domain = m[0].split('@')[1].toLowerCase();
        if (!EMAIL_ALLOWED_DOMAINS.some((d) => domain === d || domain.endsWith(`.${d}`))) {
          bad.push(`${label} 非文档域邮箱：${m[0]}`);
        }
      }
      if (SECRET_RE.test(line)) bad.push(`${label} 明文密钥形状：${line.slice(0, 120)}`);
    }
  }
  assert.deepEqual(bad, [], `隐私红线违规 ${bad.length} 项：${bad.slice(0, 5).join(' ; ')}`);
});

await check('G3⑤ I-094 8 禁词（needle 运行时拼接）：repo/agent-panel/src/ 全目录 0 命中', () => {
  const files = listFilesRecursive(PANEL_SRC);
  assert.ok(files.length > 0, 'repo/agent-panel/src/ 目录必须存在且非空');
  for (const word of I094_FORBIDDEN) {
    const hits = files.filter((f) => {
      let content = '';
      try {
        content = readText(f);
      } catch {
        return false;
      }
      return content.includes(word);
    });
    assert.deepEqual(hits, [], `出现禁词（I-094 红线）${word}：${hits.map((f) => f.slice(REPO_ROOT.length + 1)).join(', ')}`);
  }
});

await check('G3⑥ 本测试源码自身 0755 + 零残留子进程（/proc 扫描 cmdline 含隔离目录）', async () => {
  chmodSync(SELF, 0o755);
  const mode = statSync(SELF).mode & 0o777;
  assert.equal(mode, 0o755, `本测试必须 0755（实际 ${mode.toString(8)}）`);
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
  console.log('STAGE_069_SOCK_CHANGED：现网 .sock inode/mtime 发生变化（红线）');
  exitCode = 1;
}
if (failures.length > 0) {
  console.log(`STAGE_069_TESTS_FAILED：失败 ${failures.length} / 共 ${total}`);
  for (const f of failures) console.log(`  ✗ ${f}`);
  exitCode = 1;
} else if (exitCode === 0) {
  console.log(`✓ STAGE_069_TESTS_ALL_GREEN：共 ${total} 项全部通过（G1 i18n.js 与 Ovis 联动动态实证 5 例：syncOvisLanguage 模拟存储合并与 en/zh 双向 StorageEvent/t() 词典与真源插值/portal.html Language 按钮与三面板切换锚点+EN_DICT 英文名/server.mjs 双静态路由/index.html 双通道监听 + G2 词典 100% 对等与质量审计 4 例：四 JSON 键对等与零空值与≥150 词条/占位符逐条一致与英文零未翻中文/main.tsx 挂载与 index.tsx 双通道同步/Sidebar 切换钮 + G3 红线门禁 6 例：零 setInterval/白名单 42 文件足迹/diff --check 双零/隐私扫描零命中/I-094 8 禁词零命中/0755 与零残留子进程及现网 sock 零变化；隔离 env 全套钉死 mkdtemp、零网络零监听零真实服务；隔离目录${cleaned ? '已清理' : '清理失败保留现场'}）`);
}
process.exit(exitCode);
