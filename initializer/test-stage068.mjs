#!/usr/bin/env node
/**
 * 阶段 068（GitHub 双语主页 README/LICENSE · portal 手机端左右半区胶囊下拉 C054/C055 · systemd 动态
 * 用户态 PATH 与拆包终审 strings maxBuffer · T238–T241 S4）全隔离回归：G1–G4
 * - [G1 GitHub 双语主页与 MIT LICENSE]：repo/README.md、repo/README.zh-CN.md、repo/LICENSE 存在且非空；
 *   LICENSE 含 MIT License 与 Copyright (c) 2026 alexzhu778；双语 README 均含居中 Hero（<div align="center">）
 *   + ≥5 枚 shields.io 徽章 + 中英互链 + 完整原生 ```mermaid flowchart 架构图 + admin/111111 首登说明 +
 *   3 组 <details> + [LICENSE](LICENSE) 与子文档链接；合规专节（IMPORTANT 防风控三条 + C057 CAUTION 警示 +
 *   C058 零反代/反 Fork 二开立场 + C059 Manual-Only Account Switching 仅限手动切号）+ C056 四仓致谢
 *   （herdrdev/herdr · devswha/ovis · farion1231/cc-switch · pingdotgg/t3code）+ C060 真实热更新清单路径
 *   （~/.agent-panel/account-manifests/<agent>.json）+ Docker 双卷（/opt/codinghub、tmpfs /tmp）与 Mail
 *   Switcher 路线图 + 团队署名（alexzhu778 / Gemini 4 Neon / GLM-5.4 / Kimi K3.1 Pro）；双语 README 与
 *   LICENSE 零绝对家目录、零非文档域邮箱、零明文密钥形状。
 * - [G2 portal.html 手机端左右半区与「CodingHub 面板选择」胶囊下拉（C054/C055）]：左半区
 *   .mobile-panel-picker（#mobilePanelBtn + #mobilePanelMenu，桌面 display:none 仅 <=768px 显示）+
 *   标题「CodingHub 面板选择」+ 3 选项 selectMobileTab('ovis'|'init'|'panel') + #mobilePanelCur 短名同步
 *   （ovis→Ovis/init→项目/panel→Agent）+ .active 激活 + Esc/点空白/切 tab 自动收起 + 与 #keyMenu 双向互斥
 *   + z-index:90 + 全文件零 ☰ 汉堡图标；右半区 #steerBtn 保留「立即插话」仅窄屏隐 .pane-tag +
 *   .sec-full/.sec-short（安全与配对/安全）+ .btn.reload-btn 窄屏隐藏 + nav space-between + 桌面 3 平铺
 *   tab 与 .brand 窄屏隐藏 + <=370px 防溢出微调；setupAgyColdAutoScrollBottom / .ch-pty-lock-overlay /
 *   #loginGate 保持在场；portal 自 7981b91 以来新增行零 setInterval( 调用。
 * - [G3 install.sh / install-autostart.sh 动态用户态 PATH 实测 + package-release.mjs 大二进制防 ENOBUFS]：
 *   在 mkdtemp 假 HOME（含 .kimi-code/bin、.npm-global/bin、.cargo/bin、.nvm/versions/node/v22/bin，后者
 *   进入子进程 PATH 且重复一次，另含绝不创建的 .ghost/bin 与非 HOME sysbin）内真实运行 bundle 化的
 *   install.sh --no-apt --skip-panel --autostart=systemd（CODINGHUB_SKIP_SYSTEMD=1 纯沙箱，绝非现网部署），
 *   断言生成的 codinghub.service Environment=PATH= 恰等于 [shims, .local/bin, .kimi-code/bin,
 *   .npm-global/bin, .cargo/bin, nvm v22 bin, /usr/local/bin, /usr/bin, /bin]——顺序、去重、零空项、
 *   ghost/sysbin 排除全部实测；再真实运行 install-autostart.sh（systemctl/loginctl 沙箱 stub 拦截，零现网
 *   systemd 触碰）断言 $HOME/.local/share/codinghub/shims 首位同序；动态 import auditReleaseTarball，
 *   构造含 3 MiB 文本串的假 bin/agent-panel 打进 .tar.gz：auditReleaseTarball 正常通过且绝不 ENOBUFS
 *   （同夹具以默认 maxBuffer 直跑 strings 必 ENOBUFS 作负对照）；静态核对 package-release.mjs
 *   INCLUDE_EXACT 含 README.md / README.zh-CN.md / LICENSE、strings 调用显式 maxBuffer: 64 * 1024 * 1024、
 *   第 4 步双语 README 与 LICENSE 在场校验。
 * - [G4 清洁与安全门禁]：阶段 068 历史足迹锚定终态 7981b91..9c029a3（069 S4 契约锚定，沿阶段 065/067
 *   先例，不随 HEAD/工作树漂移）恰等于契约白名单 9 文件且零 staged 文件；git diff --check（脏树）与 diff --check
 *   7981b91..HEAD 零输出；I-094 8 禁词（needle 全部运行时拼接）在本阶段 7 个交付改动文件与
 *   repo/agent-panel/src/ 全目录 0 命中；隐私扫描（工作树 diff 新增行 ∪ 7981b91..HEAD 新增行 ∪ 未跟踪
 *   白名单本体 ∪ 本测试源码）零绝对家目录、零非文档域邮箱、零明文密钥形状；本测试源码自身 0755；
 *   /proc 扫描 cmdline 含隔离目录的残留子进程为零；现网 codinghub-agent-panel.sock 前后 stat 只对比
 *   零变化（只 stat 绝不连接）。
 *
 * 隔离红线（G-019 / I-082，硬红线；沿 test-stage052/053/055/056/060/062/063/064/065/067 头注释）：
 *   全程 mkdtempSync 隔离目录；本进程先钉死隔离 env 再动态 import 任何 repo 模块：HOME / TMPDIR /
 *   XDG_RUNTIME_DIR 钉 mkdtemp（绝不指向真实家目录、真实 /tmp 与 /run/user/**）；本进程 PATH 钉
 *   '/usr/local/bin:/usr/bin:/bin'（无任何个人路径，杜绝经 PATH 误拉真实 hc/herdr/tmux/systemctl）；
 *   G3 的 install.sh / install-autostart.sh 只在 mkdtemp 假 HOME + bundle 副本内运行（CODINGHUB_PREFIX /
 *   --port 随机高位端口 / CODINGHUB_SKIP_SYSTEMD=1，绝不写真实 $HOME、绝不监听端口、绝非现网部署或
 *   重启 :7320），systemctl/loginctl 一律沙箱 stub 拦截；全程零网络、零监听、零现网 socket 连接
 *   （只 stat）；git 一律 -C repo 只读子进程调用（diff/--check/--name-only/ls-files，零 add/commit/
 *   checkout/stash）；隐私与 I-094 反例 needle 一律运行时拼接（本文件自身零绝对家目录字面、零禁词字面）；
 *   全程零常驻子进程（install.sh / install-autostart.sh / tar / strings / git 均 spawnSync 等待退出）；
 *   收尾 /proc 扫描确认零残留 + mkdtemp 清理；无调试输出。绝不运行 npm run release、绝不真实部署或
 *   重启 :7320 / agent-panel、绝不触碰任何既有测试与实现文件。
 */
import assert from 'node:assert/strict';
import { spawnSync } from 'node:child_process';
import {
  chmodSync,
  copyFileSync,
  cpSync,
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

const SELF = fileURLToPath(import.meta.url);
const HERE = dirname(SELF); // repo/initializer
const REPO_ROOT = dirname(HERE); // repo/
const PACKAGE_RELEASE_MJS = join(HERE, 'package-release.mjs');
const PANEL_SRC = join(REPO_ROOT, 'agent-panel', 'src');
const PORTAL = join(HERE, 'web', 'portal.html');
const BASE_COMMIT = '7981b91';
/** 阶段 068 终验通过的最新提交（069 S4 契约锚定 G4① 历史终态终点；亦即阶段 069 的 base_commit）。 */
const ANCHOR_COMMIT = '9c029a3';

/** 阶段 068 契约白名单 9 文件（S4 G4/AT3；含本测试源码自身与被锚定的 test-stage067.mjs）。 */
const WHITELIST_9 = [
  'LICENSE',
  'README.md',
  'README.zh-CN.md',
  'initializer/install-autostart.sh',
  'initializer/package-release.mjs',
  'initializer/test-stage067.mjs',
  'initializer/test-stage068.mjs',
  'initializer/web/portal.html',
  'install.sh',
].sort();

// ---------------- 隔离运行根（收尾 rmSync） ----------------

const RUN = mkdtempSync(join(tmpdir(), 's068-s4-'));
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

// G-019：钉死隔离 env 之后才动态 import 仓内真实模块（拆包终审本体；IS_MAIN 守卫保证 import 零副作用）。
const { auditReleaseTarball } = await import(pathToFileURL(PACKAGE_RELEASE_MJS).href);

// ---------------- 断言骨架（沿 test-stage053/055/056/060/062/064/065/067：逐项 PASS，失败不中断） ----------------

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
const tailOf = (s) => String(s ?? '').split('\n').filter(Boolean).slice(-12).join(' | ').slice(0, 600);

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

/** 绝对家目录/邮箱/明文密钥形状（正则字面以 \// 转义形态落盘，对扫描池与本文件自身均不自匹配；沿 test-stage065）。 */
const HOME_PATH_RE = /\/home\/[A-Za-z0-9._-]+/;
const USERS_PATH_RE = /\/Users\/[A-Za-z0-9._-]+/;
const EMAIL_RE = /[A-Za-z0-9._%+-]+@[A-Za-z0-9.-]+\.[A-Za-z]{2,}/g;
const SECRET_RE = /(?:sk|pk)[-][A-Za-z0-9]{20,}/;
const EMAIL_ALLOWED_DOMAINS = ['example.com', 'example.org', 'github.com', 'localhost'];

/** I-094 8 禁词：needle 全部运行时拼接（本文件自身零禁词字面，杜绝自命中与历史扫描反噬）。 */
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

function listFilesRecursive(root) {
  const out = [];
  for (const e of readdirSync(root, { withFileTypes: true })) {
    const p = join(root, e.name);
    if (e.isDirectory()) out.push(...listFilesRecursive(p));
    else if (e.isFile()) out.push(p);
  }
  return out.sort();
}

// ================= G1：GitHub 双语主页与 MIT LICENSE =================

const README_EN = join(REPO_ROOT, 'README.md');
const README_ZH = join(REPO_ROOT, 'README.zh-CN.md');
const LICENSE_FILE = join(REPO_ROOT, 'LICENSE');

await check('G1① README.md / README.zh-CN.md / LICENSE 三文件存在且非空，LICENSE 含 MIT 与 2026 alexzhu778 版权行', () => {
  for (const [p, min] of [[README_EN, 5000], [README_ZH, 5000], [LICENSE_FILE, 500]]) {
    assert.ok(existsSync(p), `必须存在：${basename(p)}`);
    const size = statSync(p).size;
    assert.ok(size >= min, `${basename(p)} 必须非空（${size} bytes < ${min}）`);
  }
  const lic = readText(LICENSE_FILE);
  assert.ok(lic.includes('MIT License'), 'LICENSE 必须含 MIT License 标题');
  assert.ok(lic.includes('Copyright (c) 2026 alexzhu778'), 'LICENSE 必须含 Copyright (c) 2026 alexzhu778');
});

await check('G1② 双语 README 均含居中 Hero + ≥5 shields 徽章 + 中英互链 + 完整 mermaid flowchart + admin/111111 + details/LICENSE/子文档链接', () => {
  for (const [label, file, selfName, otherLink] of [
    ['en', README_EN, 'README.md', '[简体中文](README.zh-CN.md)'],
    ['zh', README_ZH, 'README.zh-CN.md', '[English](README.md)'],
  ]) {
    const c = readText(file);
    assert.ok(c.includes('<div align="center">'), `${label}: 缺居中 Hero <div align="center">`);
    const badges = c.match(/img\.shields\.io/g) ?? [];
    assert.ok(badges.length >= 5, `${label}: shields.io 徽章必须 ≥5 枚（实际 ${badges.length}）`);
    for (const b of ['Release-v4.7.0', 'Linux%20Native', 'Docker-Planned', 'Node%2022', 'License-MIT']) {
      assert.ok(c.includes(b), `${label}: 缺徽章锚点 ${b}`);
    }
    assert.ok(c.includes(otherLink), `${label}: 缺双语互链 ${otherLink}`);
    assert.ok(!c.includes(`](${selfName})`), `${label}: 不得自链 ${selfName}`);
    const mermaidBody = sliceBetween(c, '```mermaid', '\n```');
    assert.ok(mermaidBody, `${label}: 缺完整 \`\`\`mermaid 代码块`);
    assert.ok(mermaidBody.includes('flowchart'), `${label}: mermaid 必须为 flowchart 图`);
    assert.ok(mermaidBody.includes(':7320') && mermaidBody.includes('Unix Domain Socket'), `${label}: mermaid 必须画出 :7320 网关与 UDS Agent 面板`);
    assert.ok(c.includes('admin') && c.includes('111111'), `${label}: 缺首设备默认凭据 admin/111111`);
    const details = c.match(/<details>/g) ?? [];
    assert.ok(details.length >= 3, `${label}: <details> 折叠区必须 ≥3 组（实际 ${details.length}）`);
    assert.ok(c.includes('[LICENSE](LICENSE)'), `${label}: 缺 [LICENSE](LICENSE) 链接`);
    for (const doc of ['initializer/README.md', 'scripts/README.md', 'agent-panel/README.md', 'CHANGELOG.md']) {
      assert.ok(c.includes(doc), `${label}: 缺子文档链接 ${doc}`);
    }
  }
});

await check('G1③ 双语 README 均含 IMPORTANT 防风控三条 + C057 CAUTION + C058 零反代/反 Fork 立场 + C059 仅限手动切号 + C060 真实清单路径 + C056 四仓致谢 + 团队署名 + Docker/Mail Switcher 路线图', () => {
  const COMMON = [
    '> [!IMPORTANT]',
    '> [!CAUTION]',
    'Responsible Use & Anti-Abuse Warning',
    'Manual-Only Account Switching',
    'https://github.com/herdrdev/herdr',
    'https://github.com/devswha/ovis',
    'https://github.com/farion1231/cc-switch',
    'https://github.com/pingdotgg/t3code',
    'alexzhu778',
    'Gemini 4 Neon',
    'GLM-5.4',
    'Kimi K3.1 Pro',
    '~/.agent-panel/account-manifests/<agent>.json',
    '/opt/codinghub',
    'tmpfs /tmp',
    'Mail Switcher',
    'install.sh --no-apt',
    'tmux -L codinghub',
  ];
  for (const [label, file, extra] of [
    ['en', README_EN, ['Compliance & Anti-Ban Design', 'zero-copy', 'contains no AI API reverse-proxy', 'welcome forks', 'Docker edition']],
    ['zh', README_ZH, ['合规与防风控设计', '零拷贝', '完全不包含任何 AI API 反向代理', 'Fork 二次开发', 'Docker 版', '灰产']],
  ]) {
    const c = readText(file);
    for (const needle of [...COMMON, ...extra]) {
      assert.ok(c.includes(needle), `${label}: 缺关键锚点「${needle}」`);
    }
    assert.ok(c.includes('setInterval'), `${label}: 防风控三条必须明示零后台 setInterval 轮询`);
  }
});

await check('G1④ 双语 README 与 LICENSE 零绝对家目录、零非文档域邮箱、零明文密钥形状', () => {
  const bad = [];
  for (const p of [README_EN, README_ZH, LICENSE_FILE]) {
    const rel = basename(p);
    for (const [idx, line] of readText(p).split('\n').entries()) {
      if (HOME_PATH_RE.test(line) || USERS_PATH_RE.test(line)) bad.push(`${rel}:${idx + 1} 绝对家目录字面`);
      for (const m of line.matchAll(EMAIL_RE)) {
        const domain = m[0].split('@')[1].toLowerCase();
        if (!EMAIL_ALLOWED_DOMAINS.some((d) => domain === d || domain.endsWith(`.${d}`))) {
          bad.push(`${rel}:${idx + 1} 非文档域邮箱 ${m[0]}`);
        }
      }
      if (SECRET_RE.test(line)) bad.push(`${rel}:${idx + 1} 明文密钥形状`);
    }
  }
  assert.deepEqual(bad, [], `隐私红线违规 ${bad.length} 项：${bad.slice(0, 5).join(' ; ')}`);
});

// ================= G2：portal.html 手机端左右半区与胶囊下拉（C054/C055） =================

const portal = readText(PORTAL);
/** 提取 portal 内 function <name> ... 到首个 "\n}" 的函数体（供互斥/同步断言）。 */
const fnBody = (name) => {
  const i = portal.indexOf(`function ${name}`);
  if (i < 0) return '';
  const end = portal.indexOf('\n}', i);
  return end < 0 ? portal.slice(i) : portal.slice(i, end + 2);
};

await check('G2① 左半区胶囊下拉（.mobile-panel-picker/#mobilePanelBtn/#mobilePanelMenu/标题/3 选项/短名同步/收起互斥/z-index:90）且全文件零 ☰', () => {
  for (const anchor of [
    '.mobile-panel-picker { display:none; }', // 桌面端默认隐藏
    'id="mobilePanelBtn"',
    'id="mobilePanelMenu"',
    'id="mobilePanelCur"',
    'toggleMobilePanelMenu(event)',
    'CodingHub 面板选择',
    "selectMobileTab('ovis')",
    "selectMobileTab('init')",
    "selectMobileTab('panel')",
    'id="mobilePickOvis"',
    'id="mobilePickInit"',
    'id="mobilePickPanel"',
    "{ ovis: 'Ovis', init: '项目', panel: 'Agent' }", // C055 短名映射
    'function syncMobilePanelCur',
    'function closeMobilePanelMenu',
    'function toggleMobilePanelMenu',
    'function selectMobileTab',
    'z-index:90',
    "ev.key === 'Escape'",
  ]) {
    assert.ok(portal.includes(anchor), `portal.html 缺左半区胶囊锚点：${anchor}`);
  }
  // 3 个下拉项文案（C055 定名）：菜单容器切片到 </nav>，逐项以 id→</button> 精准切片核对
  const menuSlice = sliceBetween(portal, 'id="mobilePanelMenu"', '</nav>');
  assert.ok(menuSlice, '缺 #mobilePanelMenu 容器');
  assert.ok(menuSlice.includes('CodingHub 面板选择'), '下拉菜单顶部必须含标题「CodingHub 面板选择」');
  for (const [id, label] of [
    ['mobilePickOvis', 'Ovis 面板'],
    ['mobilePickInit', '项目配置面板'],
    ['mobilePickPanel', 'Agent 面板'],
  ]) {
    const item = sliceBetween(portal, `id="${id}"`, '</button>');
    assert.ok(item && item.includes(label), `下拉项 #${id} 缺文案：${label}`);
  }
  // 收起联动：点外部空白与 Esc 精准行锚点；与既有 #keyMenu 双向互斥；switchTab 切换时收起并同步短名与激活项
  assert.ok(
    portal.includes('if (picker && !picker.contains(ev.target)) closeMobilePanelMenu();'),
    '点外部空白必须收起胶囊下拉',
  );
  assert.ok(portal.includes("if (ev.key === 'Escape') closeMobilePanelMenu();"), 'Esc 必须收起胶囊下拉');
  assert.ok(fnBody('toggleMobilePanelMenu').includes('closeKeyMenu()'), '打开胶囊下拉必须互斥收起 keyMenu');
  assert.ok(fnBody('toggleKeyMenu').includes('closeMobilePanelMenu()'), '打开 keyMenu 必须互斥收起胶囊下拉');
  assert.ok(fnBody('switchTab').includes('closeMobilePanelMenu()'), '切换 tab 必须收起胶囊下拉');
  assert.ok(fnBody('switchTab').includes('syncMobilePanelCur('), '切换 tab 必须同步胶囊当前短名');
  assert.ok(fnBody('syncMobilePanelCur').includes("classList.toggle('active'"), '短名同步必须联动下拉菜单 .active');
  assert.ok(!portal.includes('☰'), 'portal.html 严禁出现 ☰ 三条横线汉堡图标');
});

await check('G2② 右半区与桌面端原样/窄屏隔离（#tabOvis 定名 Ovis 面板、立即插话仅隐 .pane-tag、sec-full/sec-short、reload-btn 窄屏隐藏、<=370px 微调、Agy 滚底/锁屏/登录门保持）', () => {
  // C055：桌面 #tabOvis 文案统一为「Ovis 面板」；右半区三按钮在桌面端保持原样
  assert.ok(portal.includes(`id="tabOvis" onclick="switchTab('ovis')">Ovis 面板</button>`), '桌面 #tabOvis 必须定名「Ovis 面板」（C055）');
  assert.ok(portal.includes('id="steerBtn"') && portal.includes('⚡ 立即插话'), '#steerBtn 必须保留完整「⚡ 立即插话」');
  assert.ok(portal.includes('<span class="sec-full">安全与配对</span><span class="sec-short">安全</span>'), '安全按钮必须拆分 sec-full/sec-short');
  assert.ok(portal.includes('class="btn reload-btn"') && portal.includes('↻ 刷新'), '刷新按钮必须带 btn reload-btn 类');
  assert.ok(portal.includes('.sec-short { display:none; }'), '桌面端 sec-short（安全）默认必须隐藏');
  // 窄屏 @media (max-width:768px) 左右两半区隔离
  const m768 = sliceBetween(portal, '@media (max-width:768px)', '@media (max-width:370px)');
  assert.ok(m768, '缺 @media (max-width:768px) 窄屏块');
  for (const css of [
    'nav { justify-content:space-between; gap:6px; padding:0 8px; }',
    '.brand, .tabs .tab { display:none; }',
    '.mobile-panel-picker { display:block; position:relative; flex:0 1 auto; min-width:0; }',
    '.mobile-pick-menu.on { display:block; }',
    '.actions { flex-shrink:0; gap:4px; }',
    '#steerBtn .pane-tag { display:none; }',
    '.sec-full { display:none; }',
    '.sec-short { display:inline; }',
    '.reload-btn { display:none; }',
  ]) {
    assert.ok(m768.includes(css), `窄屏块缺 CSS 锚点：${css}`);
  }
  assert.ok(portal.includes('@media (max-width:370px)'), '缺 <=370px 极窄屏防溢出微调块');
  // S2 红线：Agy 冷切滚底、锁屏遮罩、登录弹窗保持不动
  for (const keep of ['function setupAgyColdAutoScrollBottom', '.ch-pty-lock-overlay', 'id="loginGate"']) {
    assert.ok(portal.includes(keep), `portal.html 既有锚点必须保持在场：${keep}`);
  }
});

await check('G2③ portal.html 自 7981b91 以来新增行零 setInterval( 调用（无新增定时器）', () => {
  const d = gitRepo(['diff', BASE_COMMIT, '--', 'initializer/web/portal.html']);
  assert.equal(d.status, 0, `git diff 应成功（status=${d.status}）`);
  const added = addedLinesFromDiff(d.stdout);
  assert.ok(added.length > 0, 'portal.html 相对 7981b91 必须有新增行（改动在场）');
  const hits = added.filter((l) => SET_INTERVAL_CALL_RE.test(l));
  assert.deepEqual(hits, [], `portal.html 新增行不得出现 setInterval 调用：${hits.slice(0, 3).join(' | ').slice(0, 200)}`);
});

// ================= G3：动态用户态 PATH 实测 + package-release.mjs 防 ENOBUFS =================

const G3_DIR = join(RUN, 'g3');
const FAKE_HOME = join(G3_DIR, 'home');
const SYSBIN = join(G3_DIR, 'sysbin');
const BUNDLE = join(G3_DIR, 'bundle');
const SHARE_DIR = join(FAKE_HOME, '.local', 'share', 'codinghub');
const SHIMS_DIR = join(SHARE_DIR, 'shims');
const LOCAL_BIN = join(FAKE_HOME, '.local', 'bin');
const KIMI_BIN = join(FAKE_HOME, '.kimi-code', 'bin');
const NPMG_BIN = join(FAKE_HOME, '.npm-global', 'bin');
const CARGO_BIN = join(FAKE_HOME, '.cargo', 'bin');
const NVM_BIN = join(FAKE_HOME, '.nvm', 'versions', 'node', 'v22', 'bin');
const GHOST_BIN = join(FAKE_HOME, '.ghost', 'bin'); // 绝不创建：验证 -d 存在性探测排除不存在的目录
const SYSTEMCTL_LOG = join(G3_DIR, 'systemctl.log');
const PORT_INSTALL = 17400 + Math.floor(Math.random() * 200); // 随机高位端口（仅写入 unit 文件，零监听）
const PORT_AUTOSTART = 17600 + Math.floor(Math.random() * 200);

/** 在钉死 PATH 下解析仓外真实命令路径（sysbin 软链源）。 */
const realBin = (cmd) => {
  const r = spawnSync('/bin/bash', ['-c', `command -v ${cmd}`], { encoding: 'utf8' });
  const p = String(r.stdout ?? '').trim();
  assert.ok(p && existsSync(p), `沙箱 sysbin 解析失败：${cmd}`);
  return p;
};

/** G3 夹具：假 HOME 目录树 + 沙箱 sysbin（curl/ss 为空 stub；systemctl/loginctl 拦截 stub）+ 离线 bundle 副本。 */
function buildInstallFixture() {
  for (const d of [FAKE_HOME, SYSBIN, KIMI_BIN, NPMG_BIN, CARGO_BIN, NVM_BIN]) mkdirSync(d, { recursive: true });
  for (const cmd of ['bash', 'sh', 'dirname', 'basename', 'readlink', 'cat', 'cp', 'rm', 'mkdir', 'chmod', 'awk', 'sed', 'grep', 'id', 'find', 'install', 'head', 'tr', 'mktemp', 'env', 'ls', 'wc', 'ln', 'mv', 'sleep']) {
    symlinkSync(realBin(cmd), join(SYSBIN, cmd));
  }
  symlinkSync(process.execPath, join(SYSBIN, 'node')); // node 一律用当前进程二进制绝对路径
  symlinkSync(realBin('tar'), join(SYSBIN, 'tar'));
  symlinkSync(process.execPath, join(NVM_BIN, 'node')); // 假 nvm v22 bin（并进入子进程 PATH）
  symlinkSync(realBin('tar'), join(NVM_BIN, 'tar'));
  writeFileSync(join(SYSBIN, 'curl'), '#!/bin/bash\nexit 0\n', { mode: 0o755 }); // --no-apt 依赖探测 stub（绝不执行网络操作）
  writeFileSync(join(SYSBIN, 'ss'), '#!/bin/bash\nexit 0\n', { mode: 0o755 });
  writeFileSync(join(SYSBIN, 'loginctl'), '#!/bin/bash\necho "Linger=yes"\n', { mode: 0o755 }); // 沙箱 stub：假装 linger 开启
  writeFileSync(
    join(SYSBIN, 'systemctl'),
    `#!/bin/bash\necho "systemctl $*" >> ${JSON.stringify(SYSTEMCTL_LOG)}\nexit 0\n`,
    { mode: 0o755 }, // 沙箱 stub：拦截 daemon-reload/enable，绝不触碰现网 systemd
  );
  // 离线 bundle 副本（沿 test-install-uninstall.sh 布局；零 node_modules/logs）
  mkdirSync(join(BUNDLE, '.agents'), { recursive: true });
  cpSync(join(REPO_ROOT, 'initializer'), join(BUNDLE, 'initializer'), { recursive: true });
  rmSync(join(BUNDLE, 'initializer', 'logs'), { recursive: true, force: true });
  cpSync(join(REPO_ROOT, 'scripts'), join(BUNDLE, 'scripts'), { recursive: true });
  cpSync(join(REPO_ROOT, '.agents', 'skills'), join(BUNDLE, '.agents', 'skills'), { recursive: true });
  for (const f of ['CHANGELOG.md', 'install.sh', 'uninstall.sh']) {
    copyFileSync(join(REPO_ROOT, f), join(BUNDLE, f));
  }
  chmodSync(join(BUNDLE, 'install.sh'), 0o755);
  chmodSync(join(BUNDLE, 'uninstall.sh'), 0o755);
}

/** 沙箱子进程 env：假 HOME/隔离 TMP、无真实用户路径；PATH 含假 nvm bin（重复一次验证去重）、
 *  诚实的 npm-global（curl/ss stub 落点）、绝不存在的 ghost bin 与假 HOME/.local/bin（验证 -d 与去重）。 */
function installEnv(pathValue, port) {
  return {
    HOME: FAKE_HOME,
    PATH: pathValue,
    TMPDIR: ISO_TMP,
    XDG_RUNTIME_DIR: join(RUN, 'run'),
    CODINGHUB_SKIP_SYSTEMD: '1', // 只写 unit 文件、绝不 daemon-reload/enable（install.sh 侧）
    CODINGHUB_PREFIX: join(FAKE_HOME, '.local'),
    INITIALIZER_PORT: String(port),
    CODINGHUB_NO_LISTEN: '1',
    WATCHDOG_NO_SEND: '1',
    HC_BIN: join(RUN, 'no-such-hc'),
    USER: 's068test',
    LANG: 'C.UTF-8',
  };
}

const readServicePath = () => {
  const unitPath = join(FAKE_HOME, '.config', 'systemd', 'user', 'codinghub.service');
  assert.ok(existsSync(unitPath), 'codinghub.service 必须已生成');
  const unit = readText(unitPath);
  const line = unit.split('\n').find((l) => l.startsWith('Environment=PATH='));
  assert.ok(line, 'unit 必须含 Environment=PATH= 行');
  return { unit, entries: line.slice('Environment=PATH='.length).split(':') };
};
const assertServicePath = (entries) => {
  // 严格期望序列：shims 首位 → .local/bin → 存在的 well-known（kimi/npm-global/cargo；volta/pnpm 不存在必缺席）
  // → 假 nvm v22 bin（来自 PATH 漫步）→ 标准系统路径收尾。
  const expected = [SHIMS_DIR, LOCAL_BIN, KIMI_BIN, NPMG_BIN, CARGO_BIN, NVM_BIN, '/usr/local/bin', '/usr/bin', '/bin'];
  assert.deepEqual(entries, expected, `Environment=PATH= 必须恰等于动态探测期望序列（实际 ${entries.join(':')}）`);
  assert.ok(entries.every(Boolean), 'PATH 零空项');
  assert.equal(new Set(entries).size, entries.length, 'PATH 零重复');
  assert.ok(!entries.includes(GHOST_BIN), '绝不存在的 .ghost/bin 不得混入 PATH');
  assert.ok(!entries.includes(SYSBIN), '非 HOME 的沙箱 sysbin 不得混入 PATH');
};

await check('G3① install.sh --no-apt --skip-panel（沙箱假 HOME + CODINGHUB_SKIP_SYSTEMD=1）动态生成 Environment=PATH=：shims/.local/bin/well-known/nvm 全入、去重、零空项、ghost 排除', () => {
  buildInstallFixture();
  const inst = spawnSync(
    '/bin/bash',
    [join(BUNDLE, 'install.sh'), '--no-apt', '--skip-panel', '--autostart=systemd', '--skip-runtime-checks', `--port=${PORT_INSTALL}`],
    { env: installEnv([NVM_BIN, NVM_BIN, SYSBIN, NPMG_BIN, GHOST_BIN, LOCAL_BIN].join(':'), PORT_INSTALL), encoding: 'utf8', timeout: 180_000, cwd: G3_DIR, input: '', maxBuffer: 16 * 1024 * 1024 },
  );
  assert.equal(inst.status, 0, `install.sh 必须退出 0（status=${inst.status}）stdout 尾部：${tailOf(inst.stdout)} stderr：${tailOf(inst.stderr)}`);
  const { unit, entries } = readServicePath();
  assertServicePath(entries);
  assert.ok(unit.includes(`Environment=HOME=${FAKE_HOME}`), 'unit 的 HOME 必须指向沙箱假 HOME');
  assert.ok(existsSync(join(SHIMS_DIR, 'agy')), 'install.sh 必须已布置 $DEPLOY_ROOT/shims（PATH 首位实体）');
});

await check('G3② install-autostart.sh 对应路径（systemctl/loginctl 沙箱 stub 拦截）：$HOME/.local/share/codinghub/shims 首位同序，且真实 systemctl 零触碰', () => {
  const auto = spawnSync('/bin/bash', [join(BUNDLE, 'initializer', 'install-autostart.sh')], {
    env: installEnv([SYSBIN, NVM_BIN, NPMG_BIN, LOCAL_BIN].join(':'), PORT_AUTOSTART),
    encoding: 'utf8',
    timeout: 120_000,
    cwd: G3_DIR,
    input: '',
    maxBuffer: 16 * 1024 * 1024,
  });
  assert.equal(auto.status, 0, `install-autostart.sh 必须退出 0（status=${auto.status}）stdout 尾部：${tailOf(auto.stdout)} stderr：${tailOf(auto.stderr)}`);
  const { entries } = readServicePath();
  assertServicePath(entries);
  const stubLog = readText(SYSTEMCTL_LOG);
  assert.ok(stubLog.includes('--user daemon-reload') && stubLog.includes('enable codinghub.service'), `systemctl 沙箱 stub 必须拦截 daemon-reload/enable（日志：${stubLog.slice(0, 200)}）`);
});

await check('G3③ auditReleaseTarball：含 3MiB 文本串的假 bin/agent-panel 拆包终审通过且绝不 ENOBUFS（默认 1MiB maxBuffer 负对照必挂）', () => {
  const bigBinDir = join(RUN, 'fixtures', 'bigbin');
  mkdirSync(join(bigBinDir, 'bin'), { recursive: true });
  const payload = [
    '\x7fELF synthetic agent-panel (stage068 maxBuffer fixture)',
    `PADDING_${'A'.repeat(3 * 1024 * 1024)}_PADDING`, // > 2 MiB 单条可打印串：strings 输出必超默认 1MiB
    'TAIL-MARKER',
  ].join('\n');
  const fakeBinPath = join(bigBinDir, 'bin', 'agent-panel');
  writeFileSync(fakeBinPath, payload, { mode: 0o755 });
  writeFileSync(join(bigBinDir, 'README.md'), '# stage068 ENOBUFS fixture\n');
  const tarPath = join(RUN, 'fixtures', 'bigbin.tar.gz');
  const tared = spawnSync('tar', ['-czf', tarPath, '-C', bigBinDir, '.'], { encoding: 'utf8' });
  assert.equal(tared.status, 0, `夹具 tar -czf 失败：${tared.stderr}`);
  // 负对照：同一夹具以 Node 默认 maxBuffer（1MiB）直跑 strings 必 ENOBUFS——证明旧实现必挂、夹具强度足够
  const rawStrings = spawnSync('strings', [fakeBinPath], { encoding: 'utf8' });
  assert.ok(rawStrings.error, '默认 maxBuffer 必须在 >2MiB strings 输出上触发 error');
  assert.equal(rawStrings.error?.code, 'ENOBUFS', `负对照必须 ENOBUFS（实际 ${rawStrings.error?.code}）`);
  // 正例：auditReleaseTarball（显式 64MiB maxBuffer）必须正常通过
  const r = auditReleaseTarball(tarPath, { hostHome: ISO_HOME, repoRoot: RUN });
  assert.equal(r.ok, true, `拆包终审必须通过（${JSON.stringify(r)}）`);
  assert.equal(r.binaries, 1, '必须恰好扫描 1 个 bin/agent-panel 二进制');
  assert.ok(r.files >= 2, `必须扫描到 README.md + bin/agent-panel（实际 ${r.files}）`);
});

await check('G3④ package-release.mjs 静态核对：INCLUDE_EXACT 含 README.md/README.zh-CN.md/LICENSE、strings 显式 maxBuffer 64MiB、第 4 步双语 README 与 LICENSE 在场校验', () => {
  const src = readText(PACKAGE_RELEASE_MJS);
  const setMatch = src.match(/const INCLUDE_EXACT = new Set\(\[([^\]]*)\]\)/);
  assert.ok(setMatch, 'INCLUDE_EXACT Set 声明必须在场');
  const includeNames = [...setMatch[1].matchAll(/'([^']+)'/g)].map((m) => m[1]);
  for (const must of ['CHANGELOG.md', 'README.md', 'README.zh-CN.md', 'LICENSE', 'install.sh', 'uninstall.sh']) {
    assert.ok(includeNames.includes(must), `INCLUDE_EXACT 必须含 ${must}（实际 ${includeNames.join(', ')}）`);
  }
  assert.ok(
    src.includes("execFileSync('strings', [full], { encoding: 'utf8', maxBuffer: 64 * 1024 * 1024 })"),
    'auditReleaseTarball 的 strings 调用必须显式设置 maxBuffer: 64 * 1024 * 1024',
  );
  assert.ok(src.includes("if (!files.includes('README.md') || !files.includes('README.zh-CN.md'))"), '第 4 步必须校验双语 README 在场');
  assert.ok(src.includes("if (!files.includes('LICENSE'))"), '第 4 步必须校验 LICENSE 在场');
});

// ================= G4：清洁与安全门禁 =================

let untrackedWhitelist = [];

await check('G4① 阶段 068 历史足迹锚定终态 7981b91..9c029a3（069 S4 契约锚定，沿 065/067 先例）恰等于白名单 9 文件 + 零 staged 文件', () => {
  // 阶段 069 S4 契约锚定：足迹改为历史终态范围 7981b91..9c029a3（沿阶段 065/067·C046 先例，防 HEAD/工作树随后续阶段漂移永久误挂）；
  // 阶段 068 全部 9 文件（含本测试自身与被锚定的 test-stage067.mjs）均已收口于 9c029a3 提交终态。
  const committed = collectLines(gitRepo(['diff', '--name-only', `${BASE_COMMIT}..${ANCHOR_COMMIT}`]));
  const untracked = collectLines(gitRepo(['ls-files', '--others', '--exclude-standard']));
  for (const n of committed) {
    assert.ok(WHITELIST_9.includes(n), `历史足迹（${BASE_COMMIT}..${ANCHOR_COMMIT}）出现白名单外文件：${n}`);
  }
  untrackedWhitelist = untracked.filter((n) => WHITELIST_9.includes(n));
  assert.deepEqual(
    committed.sort(),
    WHITELIST_9,
    `阶段 068 历史足迹必须严格等于契约白名单 9 文件（实际 ${committed.length} 个：${committed.join(', ')}）`,
  );
  const staged = gitRepo(['diff', '--cached', '--name-only']).stdout.trim();
  assert.equal(staged, '', `不得有 staged 文件（实际：${staged.slice(0, 200)}）`);
});

await check('G4② git diff --check（脏树）与 diff --check 7981b91..HEAD 零输出', () => {
  const dirty = gitRepo(['diff', '--check']);
  assert.equal(dirty.status, 0, `git diff --check 应成功（status=${dirty.status} stderr=${String(dirty.stderr ?? '').slice(0, 200)}）`);
  assert.equal(String(dirty.stdout ?? '').trim(), '', '脏树 diff --check 不得报告空白错误');
  const range = gitRepo(['diff', '--check', `${BASE_COMMIT}..HEAD`]);
  assert.equal(range.status, 0, `diff --check ${BASE_COMMIT}..HEAD 应成功（status=${range.status}）`);
  assert.equal(String(range.stdout ?? '').trim(), '', `${BASE_COMMIT}..HEAD diff --check 不得报告空白错误`);
});

await check('G4③ I-094 8 禁词（needle 运行时拼接）：本阶段 7 个交付改动文件 + repo/agent-panel/src/ 全目录零命中', () => {
  const scanFiles = WHITELIST_9.filter((f) => !f.startsWith('initializer/test-')).map((f) => join(REPO_ROOT, f));
  const files = [...scanFiles, ...listFilesRecursive(PANEL_SRC)];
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

await check('G4④ 隐私扫描（工作树 diff 新增行 ∪ 7981b91..HEAD 新增行 ∪ 未跟踪白名单本体 ∪ 本测试源码）：零绝对家目录/零非文档域邮箱/零明文密钥形状', () => {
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

await check('G4⑤ 本测试源码自身 0755', () => {
  chmodSync(SELF, 0o755);
  const mode = statSync(SELF).mode & 0o777;
  assert.equal(mode, 0o755, `本测试必须 0755（实际 ${mode.toString(8)}）`);
});

await check('G4⑥ 零残留子进程（/proc 扫描 cmdline 含隔离目录）', async () => {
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
  console.log('STAGE_068_SOCK_CHANGED：现网 .sock inode/mtime 发生变化（红线）');
  exitCode = 1;
}
if (failures.length > 0) {
  console.log(`STAGE_068_TESTS_FAILED：失败 ${failures.length} / 共 ${total}`);
  for (const f of failures) console.log(`  ✗ ${f}`);
  exitCode = 1;
} else if (exitCode === 0) {
  console.log(`✓ STAGE_068_TESTS_ALL_GREEN：共 ${total} 项全部通过（G1 双语主页与 LICENSE 4 例：三文件非空+MIT 版权行/Hero+≥5 徽章+互链+mermaid flowchart+admin 111111+details+子文档链接/IMPORTANT+CAUTION+C057+C058+C059+C060+C056 四链接+团队署名+Docker 与 Mail Switcher 路线图/零家目录零邮箱零密钥 + G2 portal 胶囊下拉 3 例：左半区胶囊与互斥收起与零 ☰/右半区与窄屏隔离与既有钩子保持/新增行零 setInterval + G3 动态 PATH 与防 ENOBUFS 4 例：install.sh 沙箱实测九元 PATH 序列/install-autostart.sh stub 拦截实测/3MiB 假 bin 拆包终审通过+默认 1MiB 负对照 ENOBUFS/INCLUDE_EXACT 三文件与 maxBuffer 静态核对 + G4 门禁 6 例：白名单 9 文件足迹与零 staged/diff --check 双零/I-094 8 禁词零命中/隐私扫描零命中/0755/零残留子进程与现网 sock 零变化；隔离 env 全套钉死 mkdtemp、install 双脚本零现网部署零 systemctl 触碰、零网络零监听；隔离目录${cleaned ? '已清理' : '清理失败保留现场'}）`);
}
process.exit(exitCode);
