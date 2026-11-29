#!/usr/bin/env node
/**
 * 阶段 071（脱敏截图画廊与三面板分组双语 README 精修 · T250 S3）全隔离回归：G1–G3
 * - [G1 8 张脱敏截图完整性与隐私清零]：repo/docs/screenshots/ 恰含 8 个 01..08-*.jpg（白名单名
 *   单精确匹配、零多余文件、零子目录）；单文件尺寸 >50KB 且 <2MB；每张文件头为 JPEG SOI
 *   FF D8 FF；标记段步行（SOI 之后逐 marker 走长度、至 SOS 熵编码段为止）零 APP1（FF E1）段；
 *   二进制整流零 EXIF 标记字节（'Exif\0\0' 六字节，按字节值构造、不落字面）；零运行时拼接的
 *   本机用户名私密邮箱形（<user>@）与绝对家目录串（/home/<user>、/Users/<user>）——needle 一律
 *   由 os.userInfo() 运行时拼接，本文件自身零此类字面。
 * - [G2 双语 README 三面板分组、8 图引用与链接审计]：README.md 与 README.zh-CN.md 均引用全部
 *   8 张 docs/screenshots/01..08-*.jpg，每处 Markdown 图片 ![alt](path) 的 alt 去空白后长度 ≥10
 *   且非占位词（image/screenshot/图片/占位 等替词集合）；两份 README 全部站内相对链接
 *   [...](...)（排除 http(s):// 等外链 scheme 与 #anchor）均指向 repo/ 下真实存在文件；双语均含
 *   清晰三面板分组标题（① Ovis 面板/② 项目配置面板/③ Agent 面板 与 ①②③ EN 对应英文）及核心
 *   操作说明锚点（🌐 EN / 中文 实时切换、三入口会话新生/Three-mode session rotation、五平台
 *   零拷贝、Pi/OMP 置顶全局运行配置、原壳换号/swap account in the original shell、选鉴权恢复/
 *   resume with a selected auth、恢复会话/resume session）；确认 GitHub 鉴权不再作为独立卖点
 *   （EN 零 'independent GitHub auth'/'non-agent GitHub auth'，ZH 零 '独立非 Agent「GitHub 鉴权」'
 *   等三形，Copilot 行降为 GitHub OAuth snapshot/快照）；Prerequisites/运行前提与
 *   「明确不做什么/deliberately does not do」边界说明在场。
 * - [G3 清洁、安全与足迹门禁]：阶段 071 改动足迹锚定历史终态 41e0817..7c4f720 提交集（072 契约
 *   锚定，沿 065/067/068/069 先例，不随 HEAD/工作树漂移）恰等于契约白名单 11 文件（2 README +
 *   8 jpg + 本测试源码）且零 staged；
 *   repo/ 内不存在 .agents/skills/readme-optimization 与 .agents/skills/i18n-expert 复制；git diff
 *   --check（脏树与 41e0817..HEAD）零输出；隐私扫描（41e0817..HEAD diff 新增行 ∪ 工作树相对
 *   41e0817 diff 新增行 ∪ 本测试源码）零绝对家目录、零非文档域邮箱、零明文密钥形状；I-094 8
 *   禁词（needle 全部运行时拼接，本文件自身零禁词字面）对双语 README 与 repo/agent-panel/src/
 *   全目录零命中；本测试权限 0755；/proc 扫描零残留子进程（cmdline 含隔离目录）；现网
 *   codinghub-agent-panel.sock 前后 stat 只对比零变化（只 stat 绝不连接）。
 *
 * 隔离红线（G-019 / I-082，硬红线；沿 test-stage052/053/055/056/060/062/063/064/065/067/068/069 头注释）：
 *   全程 mkdtempSync 隔离目录；本进程先钉死隔离 env：HOME / TMPDIR / XDG_RUNTIME_DIR 钉 mkdtemp
 *   （绝不指向真实家目录、真实 /tmp 与 /run/user/**）；PATH 钉 '/usr/local/bin:/usr/bin:/bin'（无任何
 *   个人路径）；另钉 CODINGHUB_NO_LISTEN=1 / AGENT_PANEL_MANAGED=0 / CODINGHUB_WATCHDOG_SCHEDULER=0 /
 *   WATCHDOG_NO_SEND=1 / HC_BIN=隔离占位 五项防误拉（沿 G-019 五项隔离清单）。本测试零动态 import
 *   任何 repo 模块（纯静态文件断言 + git 只读子进程），从根上杜绝 server.mjs 误启动删现网 .sock 的
 *   G-019 事故面；全程零网络、零监听、零真实服务与 socket 连接（现网 .sock 只 stat）；git 一律
 *   -C repo 只读子进程调用（diff/--check/--name-only/ls-files，零 add/commit/checkout/stash）；
 *   隐私正则一律 \// 转义字面、本机用户名与 I-094 反例 needle 一律运行时拼接（本文件自身零绝对
 *   家目录字面、零禁词字面）；全程零常驻子进程（git 均 spawnSync 等待退出）；收尾 /proc 扫描确认
 *   零残留 + mkdtemp 清理；无调试输出。绝不运行 npm run build / npm run release / install.sh、
 *   绝不真实部署或重启 :7320 / agent-panel、绝不触碰任何实现文件与既有测试断言。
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
import os, { tmpdir } from 'node:os';
import { basename, dirname, join } from 'node:path';
import { fileURLToPath } from 'node:url';

const SELF = fileURLToPath(import.meta.url);
const HERE = dirname(SELF); // repo/initializer
const REPO_ROOT = dirname(HERE); // repo/
const BASE_COMMIT = '41e0817'; // 阶段 071 base_commit（070 终态提交，contract 头部锚定）
const ANCHOR_COMMIT = '7c4f720'; // 阶段 071 历史终态锚点（072 contract：G3① 锚定 41e0817..7c4f720，不随 HEAD/工作树漂移）
const SCREENS_DIR = join(REPO_ROOT, 'docs', 'screenshots');
const README_EN = join(REPO_ROOT, 'README.md');
const README_ZH = join(REPO_ROOT, 'README.zh-CN.md');
const PANEL_SRC = join(REPO_ROOT, 'agent-panel', 'src');

/** S1 落盘的 8 张脱敏截图（contract 白名单文件名，逐字节原样拷贝自 scratch/screenshots）。 */
const EXPECTED_8 = [
  '01-ovis-workspace.jpg',
  '02-project-dashboard.jpg',
  '03-project-init-wizard.jpg',
  '04-project-open-config.jpg',
  '05-agent-overview-oauth.jpg',
  '06-agent-overview-api.jpg',
  '07-agent-launch-modal.jpg',
  '08-agent-instances-sessions.jpg',
].sort();

/** 阶段 071 契约白名单 11 文件（S1 8 图 + S2 双语 README + S3 本测试源码）。 */
const WHITELIST_11 = [
  'README.md',
  'README.zh-CN.md',
  'docs/screenshots/01-ovis-workspace.jpg',
  'docs/screenshots/02-project-dashboard.jpg',
  'docs/screenshots/03-project-init-wizard.jpg',
  'docs/screenshots/04-project-open-config.jpg',
  'docs/screenshots/05-agent-overview-oauth.jpg',
  'docs/screenshots/06-agent-overview-api.jpg',
  'docs/screenshots/07-agent-launch-modal.jpg',
  'docs/screenshots/08-agent-instances-sessions.jpg',
  'initializer/test-stage071.mjs',
].sort();

// ---------------- 隔离运行根（收尾 rmSync） ----------------

const RUN = mkdtempSync(join(tmpdir(), 's071-s3-'));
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

// ---------------- 隔离 env：钉死本进程（本测试零动态 import repo 模块，纯防御） ----------------

process.env.HOME = ISO_HOME;
process.env.TMPDIR = ISO_TMP;
process.env.XDG_RUNTIME_DIR = join(RUN, 'run');
process.env.PATH = '/usr/local/bin:/usr/bin:/bin'; // 钉死无个人路径系统 PATH
process.env.CODINGHUB_NO_LISTEN = '1';
process.env.AGENT_PANEL_MANAGED = '0';
process.env.CODINGHUB_WATCHDOG_SCHEDULER = '0';
process.env.WATCHDOG_NO_SEND = '1';
process.env.HC_BIN = join(RUN, 'no-such-hc'); // 本测试零 hc 调用；占位防任何意外路径落到真实 hc

// ---------------- 断言骨架（沿 test-stage053/055/056/060/062/064/065/067/068/069：逐项 PASS，失败不中断） ----------------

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

/** 绝对家目录/邮箱/明文密钥形状（正则字面以 \// 转义形态落盘，对扫描池与本文件自身均不自匹配；沿 test-stage065/068/069）。 */
const HOME_PATH_RE = /\/home\/[A-Za-z0-9._-]+/;
const USERS_PATH_RE = /\/Users\/[A-Za-z0-9._-]+/;
const EMAIL_RE = /[A-Za-z0-9._%+-]+@[A-Za-z0-9.-]+\.[A-Za-z]{2,}/g;
const SECRET_RE = /(?:sk|pk)[-][A-Za-z0-9]{20,}/;
const EMAIL_ALLOWED_DOMAINS = ['example.com', 'example.org', 'github.com', 'localhost'];

/** 本机隐私 needle：全部由 os.userInfo() 运行时拼接（本文件自身零 /home/<user> 与 <user>@ 字面）。 */
const LOCAL_USER = (() => {
  try {
    return String(os.userInfo().username || '');
  } catch {
    return '';
  }
})();
const LOCAL_PRIVACY_NEEDLES = [
  ['/', 'home', '/', LOCAL_USER].join(''), // 绝对家目录串（Linux 形）
  ['/', 'Users', '/', LOCAL_USER].join(''), // 绝对家目录串（macOS 形）
  [LOCAL_USER, '@'].join(''), // 本机用户名私密邮箱形
].filter(() => LOCAL_USER.length >= 2);

/** I-094 8 禁词：needle 全部运行时拼接（本文件自身零禁词字面，杜绝自命中与历史扫描反噬；沿 test-stage068/069）。 */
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

/** EXIF 标记六字节 'Exif\0\0'（按字节值构造，不落可读字面）。 */
const EXIF_MARKER_BYTES = Buffer.from([0x45, 0x78, 0x69, 0x66, 0x00, 0x00]);

/** JPEG 标记段步行：SOI 后逐 marker 读段长、至 SOS（0xDA）熵编码段为止；返回途经的 marker 列表。 */
function jpegSegmentMarkers(buf) {
  const markers = [];
  let pos = 2;
  while (pos + 1 < buf.length) {
    if (buf[pos] !== 0xFF) return { markers, wellFormed: false };
    const marker = buf[pos + 1];
    if (marker === 0xFF) {
      pos += 1; // 填充字节
      continue;
    }
    markers.push(marker);
    if (marker === 0xda) break; // SOS：其后为熵编码数据（字节填充后不再有 APPn 段）
    const standalone = marker === 0xd8 || marker === 0x01 || (marker >= 0xd0 && marker <= 0xd7);
    if (standalone) {
      pos += 2;
      continue;
    }
    if (pos + 4 > buf.length) return { markers, wellFormed: false };
    const len = buf.readUInt16BE(pos + 2);
    if (len < 2) return { markers, wellFormed: false };
    pos += 2 + len;
  }
  return { markers, wellFormed: true };
}

function listFilesRecursive(root) {
  const out = [];
  for (const e of readdirSync(root, { withFileTypes: true })) {
    const p = join(root, e.name);
    if (e.isDirectory()) out.push(...listFilesRecursive(p));
    else if (e.isFile()) out.push(p);
  }
  return out.sort();
}

/** Markdown 图片 ![alt](target) 提取。 */
const MD_IMAGE_RE = /!\[([^\]]*)\]\(([^)]+)\)/g;
const imagesOf = (src) =>
  [...src.matchAll(MD_IMAGE_RE)].map((m) => ({ alt: m[1], target: m[2].trim() }));

/** alt 占位词集合（命中即判违规）。 */
const PLACEHOLDER_ALTS = new Set([
  'image', 'photo', 'screenshot', 'pic', 'img', 'alt', 'placeholder', 'todo', 'tbd',
  '图片', '截图', '图像', '照片', '占位',
]);

// ================= G1：8 张脱敏截图完整性与隐私清零 =================

await check('G1① docs/screenshots/ 恰含 8 个 01..08-*.jpg（名单精确、零多余文件、零子目录）、单个尺寸 >50KB 且 <2MB', () => {
  assert.ok(existsSync(SCREENS_DIR), 'repo/docs/screenshots/ 目录必须存在');
  const entries = readdirSync(SCREENS_DIR, { withFileTypes: true });
  assert.ok(entries.every((e) => e.isFile()), 'screenshots 目录不得含子目录或非普通文件条目');
  const names = entries.map((e) => e.name).sort();
  assert.deepEqual(names, EXPECTED_8, `screenshots 目录必须恰为白名单 8 文件（零多余零缺失）；实际：${names.join(', ')}`);
  for (const name of EXPECTED_8) {
    const st = statSync(join(SCREENS_DIR, name));
    assert.ok(st.size > 50 * 1024, `${name} 尺寸 ${st.size}B 必须 >50KB`);
    assert.ok(st.size < 2 * 1024 * 1024, `${name} 尺寸 ${st.size}B 必须 <2MB`);
  }
});

await check('G1② 每张 JPEG SOI FF D8 FF 起头；整流零 EXIF（Exif\\0\\0 字节与 APP1 FF E1 段）；零运行时拼接的本机用户名私密邮箱/绝对家目录串', () => {
  assert.ok(EXPECTED_8.every((n) => n.endsWith('.jpg')), '8 张截图必须全为 .jpg 后缀');
  for (const name of EXPECTED_8) {
    const buf = readFileSync(join(SCREENS_DIR, name));
    assert.ok(buf.length >= 4 && buf[0] === 0xff && buf[1] === 0xd8 && buf[2] === 0xff, `${name} 文件头必须是 JPEG SOI FF D8 FF`);
    assert.equal(buf.includes(EXIF_MARKER_BYTES), false, `${name} 字节流出现 EXIF 标记（Exif 六字节）`);
    const { markers, wellFormed } = jpegSegmentMarkers(buf);
    assert.ok(wellFormed, `${name} JPEG 标记段步行未走到 SOS（结构异常）`);
    assert.ok(markers.includes(0xda), `${name} 未解析到 SOS 熵编码段（标记步行异常）`);
    assert.ok(!markers.includes(0xe1), `${name} 出现 EXIF APP1（FF E1）段`);
    for (const needle of LOCAL_PRIVACY_NEEDLES) {
      assert.equal(buf.includes(Buffer.from(needle, 'latin1')), false, `${name} 字节流出现运行时拼接隐私 needle（本机用户名邮箱/家目录形）`);
    }
  }
});

// ================= G2：双语 README 三面板分组、8 图引用与链接审计 =================

await check('G2① 双语 README 均引用全部 8 张 docs/screenshots 图，且每处 ![alt](path) 的 alt 去空白 ≥10 字符、非占位词', () => {
  for (const [label, path] of [['README.md', README_EN], ['README.zh-CN.md', README_ZH]]) {
    assert.ok(existsSync(path), `${label} 必须存在`);
    const shotImgs = imagesOf(readText(path)).filter((im) => im.target.startsWith('docs/screenshots/'));
    assert.ok(shotImgs.length >= 8, `${label} 引用 docs/screenshots 图片必须 ≥8 处（实际 ${shotImgs.length}）`);
    for (const name of EXPECTED_8) {
      const rel = `docs/screenshots/${name}`;
      const hits = shotImgs.filter((im) => im.target === rel);
      assert.ok(hits.length >= 1, `${label} 缺 ${rel} 引用`);
      for (const im of hits) {
        const alt = im.alt.trim();
        assert.ok(alt.length >= 10, `${label} 图片 ${rel} 的 alt 去空白后不足 10 字符：「${alt.slice(0, 40)}」`);
        assert.ok(!PLACEHOLDER_ALTS.has(alt.toLowerCase()), `${label} 图片 ${rel} 的 alt 是占位词：「${alt}」`);
      }
    }
  }
});

await check('G2② 双语 README 全部站内相对链接（排除 http(s):// 等外链与 #anchor）均指向 repo/ 下真实存在文件', () => {
  for (const [label, path] of [['README.md', README_EN], ['README.zh-CN.md', README_ZH]]) {
    const src = readText(path);
    const links = [...src.matchAll(/!?\[([^\]]*)\]\(([^)]+)\)/g)].map((m) => m[2].trim());
    let checked = 0;
    for (const raw of links) {
      const target = raw.split(/\s+/)[0]; // 剥可选 "title"
      if (!target || /^[a-z][a-z0-9+.-]*:/i.test(target) || target.startsWith('#')) continue; // 外链 scheme / 纯页内锚点
      const fsPath = target.split('#')[0]; // 剥 file.md#section 形锚点尾
      if (!fsPath) continue;
      assert.ok(existsSync(join(REPO_ROOT, fsPath)), `${label} 站内相对链接指向不存在文件：${target}`);
      checked += 1;
    }
    assert.ok(checked >= 10, `${label} 站内相对链接必须 ≥10 条（实际 ${checked}）`);
  }
});

await check('G2③ 双语三面板分组标题与核心操作说明锚点齐备（双语实时切换/会话新生三模式/五平台零拷贝/Pi-OMP 全局运行配置/原壳换号/历史会话恢复）', () => {
  const en = readText(README_EN);
  for (const anchor of [
    'Panels & Walkthrough',
    '① Ovis Panel',
    '② Project Panel',
    '③ Agent Panel',
    '🌐 EN / 中文',
    'Three-mode session rotation',
    'Five-platform zero-copy',
    'Pi/OMP',
    'swap account in the original shell',
    'resume with a selected auth',
    'resume session',
  ]) {
    assert.ok(en.includes(anchor), `README.md 缺三面板分组/操作锚点：${anchor}`);
  }
  const zh = readText(README_ZH);
  for (const anchor of [
    '三面板功能详解',
    '① Ovis 面板',
    '② 项目配置面板',
    '③ Agent 面板',
    '🌐 EN / 中文',
    '三入口会话新生',
    '五平台零拷贝',
    'Pi/OMP',
    '原壳换号',
    '选鉴权恢复',
    '恢复会话',
  ]) {
    assert.ok(zh.includes(anchor), `README.zh-CN.md 缺三面板分组/操作锚点：${anchor}`);
  }
});

await check('G2④ GitHub 鉴权零独立卖点（EN/ZH 营销语双形零命中、Copilot 行降为 OAuth snapshot/快照）+ Prerequisites/运行前提与明确不做什么边界在场', () => {
  const enSrc = readText(README_EN);
  const enLow = enSrc.toLowerCase();
  for (const needle of ['independent github auth', 'non-agent github auth']) {
    assert.ok(!enLow.includes(needle), `README.md 仍含 GitHub 鉴权独立卖点语：${needle}`);
  }
  const zh = readText(README_ZH);
  for (const needle of ['独立非 Agent「GitHub 鉴权」', '独立非 Agent GitHub 鉴权', '独立 GitHub 鉴权']) {
    assert.ok(!zh.includes(needle), `README.zh-CN.md 仍含 GitHub 鉴权独立卖点语：${needle}`);
  }
  assert.ok(enSrc.includes('GitHub OAuth snapshot'), 'README.md Copilot 行必须简写为 GitHub OAuth snapshot');
  assert.ok(zh.includes('GitHub OAuth 快照'), 'README.zh-CN.md Copilot 行必须简写为 GitHub OAuth 快照');
  assert.ok(enSrc.includes('Prerequisites'), 'README.md 缺 Prerequisites 前置说明');
  assert.ok(enLow.includes('deliberately does not do'), 'README.md 缺「deliberately does not do」明确边界');
  assert.ok(zh.includes('运行前提'), 'README.zh-CN.md 缺「运行前提」前置说明');
  assert.ok(zh.includes('明确不做什么'), 'README.zh-CN.md 缺「明确不做什么」边界');
});

// ================= G3：清洁、安全与足迹门禁 =================

await check('G3① 阶段 071 历史足迹锚定终态 41e0817..7c4f720（072 契约锚定，沿 065/067/068/069 先例）提交集恰等于契约白名单 11 文件，且零 staged', () => {
  // 072 S1 契约锚定：足迹改为历史终态范围 41e0817..ANCHOR_COMMIT（沿 065/067/068/069 先例，防 HEAD/工作树随后续阶段漂移误挂）；
  // 阶段 071 全部 11 文件（含本测试自身）均已收口于 7c4f720 提交终态。
  const rg = gitRepo(['diff', '--name-only', `${BASE_COMMIT}..${ANCHOR_COMMIT}`]);
  assert.equal(rg.status, 0, `git diff --name-only ${BASE_COMMIT}..${ANCHOR_COMMIT} 应成功（status=${rg.status}）`);
  const committed = collectLines(rg);
  assert.ok(committed.length > 0, `阶段 071 历史足迹（${BASE_COMMIT}..${ANCHOR_COMMIT}）不得为空`);
  const extra = committed.filter((n) => !WHITELIST_11.includes(n));
  const missing = WHITELIST_11.filter((n) => !committed.includes(n));
  assert.deepEqual(
    [extra, missing],
    [[], []],
    `历史足迹（${BASE_COMMIT}..${ANCHOR_COMMIT}）必须严格等于白名单 11 文件；多出：[${extra.join(', ')}] 缺失：[${missing.join(', ')}]（committed=${committed.length}）`,
  );
  const staged = gitRepo(['diff', '--cached', '--name-only']);
  assert.equal(staged.status, 0, `git diff --cached 应成功（status=${staged.status}）`);
  assert.equal(String(staged.stdout ?? '').trim(), '', `不得有 staged 文件（实际：${String(staged.stdout ?? '').trim().slice(0, 200)}）`);
});

await check('G3② repo/ 内零 readme-optimization 与 i18n-expert 技能复制（skill 只读参考，严禁拷入 repo/）', () => {
  assert.ok(!existsSync(join(REPO_ROOT, '.agents', 'skills', 'readme-optimization')), 'repo/.agents/skills/readme-optimization 复制不得存在');
  assert.ok(!existsSync(join(REPO_ROOT, '.agents', 'skills', 'i18n-expert')), 'repo/.agents/skills/i18n-expert 复制不得存在');
});

await check('G3③ git diff --check（脏树）与 diff --check 41e0817..HEAD 零输出', () => {
  const dirty = gitRepo(['diff', '--check']);
  assert.equal(dirty.status, 0, `git diff --check 应成功（status=${dirty.status} stderr=${String(dirty.stderr ?? '').slice(0, 200)}）`);
  assert.equal(String(dirty.stdout ?? '').trim(), '', '脏树 diff --check 不得报告空白错误');
  const range = gitRepo(['diff', '--check', `${BASE_COMMIT}..HEAD`]);
  assert.equal(range.status, 0, `diff --check ${BASE_COMMIT}..HEAD 应成功（status=${range.status}）`);
  assert.equal(String(range.stdout ?? '').trim(), '', `${BASE_COMMIT}..HEAD diff --check 不得报告空白错误`);
});

await check('G3④ 隐私扫描（41e0817..HEAD 新增行 ∪ 工作树相对 41e0817 新增行 ∪ 本测试源码）：零绝对家目录/零非文档域邮箱/零明文密钥形状', () => {
  const diffBase = gitRepo(['diff', BASE_COMMIT]);
  const diffRange = gitRepo(['diff', `${BASE_COMMIT}..HEAD`]);
  assert.equal(diffBase.status, 0, `git diff ${BASE_COMMIT}（工作树）应成功（status=${diffBase.status}）`);
  assert.equal(diffRange.status, 0, `git diff ${BASE_COMMIT}..HEAD 应成功（status=${diffRange.status}）`);
  const pools = [
    [`git diff ${BASE_COMMIT}..HEAD 新增行`, addedLinesFromDiff(diffRange.stdout)],
    [`git diff ${BASE_COMMIT}（工作树）新增行`, addedLinesFromDiff(diffBase.stdout)],
    ['本测试源码', readText(SELF).split('\n')],
  ];
  const addedTotal = pools[0][1].length + pools[1][1].length;
  assert.ok(addedTotal > 0, '阶段 071 diff 新增行不得为空（S1/S2 改动必须在场）');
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

await check('G3⑤ I-094 8 禁词（needle 运行时拼接）：双语 README 与 repo/agent-panel/src/ 全目录 0 命中', () => {
  const targets = [README_EN, README_ZH, ...listFilesRecursive(PANEL_SRC)];
  assert.ok(targets.length > 3, '扫描目标必须含双语 README 与 agent-panel/src/ 全目录');
  for (const word of I094_FORBIDDEN) {
    const hits = targets.filter((f) => {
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
  console.log('STAGE_071_SOCK_CHANGED：现网 .sock inode/mtime 发生变化（红线）');
  exitCode = 1;
}
if (failures.length > 0) {
  console.log(`STAGE_071_TESTS_FAILED：失败 ${failures.length} / 共 ${total}`);
  for (const f of failures) console.log(`  ✗ ${f}`);
  exitCode = 1;
} else if (exitCode === 0) {
  console.log(`✓ STAGE_071_TESTS_ALL_GREEN：共 ${total} 项全部通过（G1 8 张脱敏截图完整性与隐私清零 2 例：恰 8 文件名单与尺寸门禁/JPEG SOI 与零 EXIF 及运行时拼接隐私 needle 双证 + G2 双语 README 三面板分组与链接审计 4 例：8 图引用与 alt≥10 非占位/站内相对链接全存在/三面板分组与操作锚点双语齐备/GitHub 鉴权零独立卖点与 Prerequisites 及明确不做什么边界 + G3 清洁安全足迹门禁 6 例：白名单 11 文件足迹与零 staged/零技能复制/diff --check 双零/隐私扫描零命中/I-094 8 禁词零命中/0755 与零残留子进程及现网 sock 零变化；隔离 env 全套钉死 mkdtemp、零动态 import repo 模块、零网络零监听零真实服务；隔离目录${cleaned ? '已清理' : '清理失败保留现场'}）`);
}
process.exit(exitCode);
