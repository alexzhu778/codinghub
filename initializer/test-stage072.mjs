#!/usr/bin/env node
/**
 * 阶段 072（R1 专项整改：离线包纳入脱敏截图与拆包图片资产门禁 · T251 S1）全隔离回归：G1–G2
 * - [G1 auditReleaseTarball 动态对抗正反例]（钉死隔离 env 后动态 import 真实 auditReleaseTarball，
 *   mkdtemp 构造真实 .tar.gz 夹具，仅 tar 短命子进程）：
 *   ① 正例：<pkg>/ 单层包装目录双语 README（各引用本地 docs/screenshots/01..08-*.jpg）+ 8 张合法
 *     无 EXIF JPEG → ok:true；另验顶层无包装目录 README 单图引用同样放行（兼容顶层/单层两形态）；
 *   ② 反例（断图）：同夹具删除 1 张 .jpg（README 引用保持 8 条）→ 必抛错且错误信息点明缺失图片路径；
 *   ③ 反例（EXIF 污染）：同夹具向 1 张 .jpg 的 SOI 后注入 'Exif\0\0' 六字节（按字节值运行时构造，
 *     本文件自身零可读字面）→ 必抛错；
 *   ④ 反例（路径穿越）：README 引用 ![x](../outside.jpg) → 必抛错。
 * - [G2 静态门禁与清洁足迹]：package-release.mjs 的 INCLUDE_PREFIXES 含 'docs/screenshots/'、
 *   REQUIRED_SCREENSHOTS 恰 8 项且第 4 步 files 清单校验与第 7 步 tarEntries 回读校验双双在场；
 *   阶段 072 足迹（7c4f720..HEAD 提交集 ∪ 工作树相对 7c4f720 ∪ 未跟踪）三者并集恰等于契约白名单
 *   3 文件且零 staged；git diff --check（脏树与 7c4f720..HEAD）零输出；隐私扫描（7c4f720..HEAD
 *   新增行 ∪ 工作树新增行 ∪ 本测试源码）零绝对家目录、零非文档域邮箱、零明文密钥形状；本测试
 *   源码自身 0755；/proc 扫描零残留子进程；现网 codinghub-agent-panel.sock 前后 stat 只对比零变化
 *   （只 stat 绝不连接）。既有 067/068 静态锚点（INCLUDE_EXACT 6 项、strings maxBuffer、remap×3、
 *   \bsetInterval\s*\(、FORBIDDEN_RE）由 test-stage067/068 自身回归守卫，本测试零重复零弱化。
 *
 * 隔离红线（G-019 / I-082，硬红线；沿 test-stage052..071 头注释先例）：
 *   全程 mkdtempSync 隔离目录；本进程先钉死隔离 env 再动态 import 任何 repo 模块：HOME / TMPDIR /
 *   XDG_RUNTIME_DIR 钉 mkdtemp（绝不指向真实家目录、真实 /tmp 与 /run/user/**）；PATH 钉
 *   '/usr/local/bin:/usr/bin:/bin'（无任何个人路径，杜绝经 PATH 误拉真实 hc/herdr/tmux）；另钉
 *   CODINGHUB_NO_LISTEN=1 / AGENT_PANEL_MANAGED=0 / CODINGHUB_WATCHDOG_SCHEDULER=0 / WATCHDOG_NO_SEND=1 /
 *   HC_BIN=隔离占位 五项防误拉（沿 G-019 五项隔离清单）。全程零网络、零监听、零 hc/herdr/tmux 调用、
 *   零现网 socket 连接（现网 .sock 只 stat）、零 server 子进程（仅 tar 短命子进程，spawnSync 等待退出）；
 *   auditReleaseTarball 一律显式传 hostHome/repoRoot 隔离参数（其临时解包目录落钉死的隔离 TMPDIR）；
 *   git 一律 -C repo 只读子进程调用（diff/--check/--name-only/ls-files，零 add/commit/checkout/stash）；
 *   隐私正则一律 \// 转义字面落盘，EXIF 六字节 needle 按字节值运行时构造（本文件自身零绝对家目录
 *   字面、零 EXIF 可读字面）；全程零常驻子进程；收尾 /proc 扫描确认零残留 + mkdtemp 清理；无调试输出。
 *   绝不运行 npm run release / install.sh、绝不真实部署或重启 :7320 / agent-panel、绝不触碰任何
 *   实现文件与既有测试断言。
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
import { fileURLToPath, pathToFileURL } from 'node:url';

const SELF = fileURLToPath(import.meta.url);
const HERE = dirname(SELF); // repo/initializer
const REPO_ROOT = dirname(HERE); // repo/
const PACKAGE_RELEASE_MJS = join(HERE, 'package-release.mjs');
const BASE_COMMIT = '7c4f720'; // 阶段 072 base_commit（071 终态提交，contract 头部锚定）

/** 阶段 072 契约白名单 3 文件（package-release.mjs 整改 + 071 G3① 历史锚定 + 本测试源码自身）。 */
const WHITELIST_3 = [
  'initializer/package-release.mjs',
  'initializer/test-stage071.mjs',
  'initializer/test-stage072.mjs',
].sort();

/** 8 张脱敏核心截图（与 package-release.mjs REQUIRED_SCREENSHOTS 精确一致；G1 夹具 README 引用名单）。 */
const SCREENSHOTS_8 = [
  'docs/screenshots/01-ovis-workspace.jpg',
  'docs/screenshots/02-project-dashboard.jpg',
  'docs/screenshots/03-project-init-wizard.jpg',
  'docs/screenshots/04-project-open-config.jpg',
  'docs/screenshots/05-agent-overview-oauth.jpg',
  'docs/screenshots/06-agent-overview-api.jpg',
  'docs/screenshots/07-agent-launch-modal.jpg',
  'docs/screenshots/08-agent-instances-sessions.jpg',
];

// ---------------- 隔离运行根（收尾 rmSync） ----------------

const RUN = mkdtempSync(join(tmpdir(), 's072-s1-'));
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
process.env.AGENT_PANEL_MANAGED = '0';
process.env.CODINGHUB_WATCHDOG_SCHEDULER = '0';
process.env.WATCHDOG_NO_SEND = '1';
process.env.HC_BIN = join(RUN, 'no-such-hc'); // 本测试零 hc 调用；占位防任何意外路径落到真实 hc

// G-019：钉死隔离 env 之后才动态 import 仓内真实模块（拆包终审本体；IS_MAIN 守卫保证 import 零副作用）。
const { auditReleaseTarball } = await import(pathToFileURL(PACKAGE_RELEASE_MJS).href);

// ---------------- 断言骨架（沿 test-stage053..071：逐项 PASS，失败不中断） ----------------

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

/** 绝对家目录/邮箱/明文密钥形状（正则字面以 \// 转义形态落盘，对扫描池与本文件自身均不自匹配；沿 test-stage071/068/069）。 */
const HOME_PATH_RE = /\/home\/[A-Za-z0-9._-]+/;
const USERS_PATH_RE = /\/Users\/[A-Za-z0-9._-]+/;
const EMAIL_RE = /[A-Za-z0-9._%+-]+@[A-Za-z0-9.-]+\.[A-Za-z]{2,}/g;
const SECRET_RE = /(?:sk|pk)[-][A-Za-z0-9]{20,}/;
const EMAIL_ALLOWED_DOMAINS = ['example.com', 'example.org', 'github.com', 'localhost'];

/** 'Exif\0\0' 六字节（按字节值运行时构造，本文件自身零可读字面；与 package-release.mjs 门禁同一形状）。 */
const EXIF_MARKER_BYTES = Buffer.from([0x45, 0x78, 0x69, 0x66, 0x00, 0x00]);

/** 最小合法 JPEG 夹具字节（SOI FF D8 FF 起头 + APP0 占位段 + EOI；audit 门禁只认 SOI 头与零 Exif 六字节）。 */
const JPEG_FIXTURE_BYTES = Buffer.from([
  0xff, 0xd8, 0xff, // SOI
  0xff, 0xe0, 0x00, 0x04, 0x00, 0x00, // APP0 段（长度占位即可，audit 不步行标记段）
  0xff, 0xd9, // EOI
]);

// ================= G1：auditReleaseTarball 动态对抗正反例（真实 .tar.gz 夹具） =================

const AUDIT_OPTS = { hostHome: ISO_HOME, repoRoot: RUN }; // 全隔离参数（homedir() 已被钉死为 ISO_HOME）

/** 标准 G1 包树：<pkg>/ 双语 README（各引用 8 图）+ 8 张 JPEG；opts 可剔除/污染单张（供反例）。 */
function buildStandardPkg(dir, { dropShot = '', taintShot = '' } = {}) {
  const pkgName = 'codinghub-v4.7.0-fixture';
  const root = join(dir, pkgName);
  mkdirSync(join(root, 'docs', 'screenshots'), { recursive: true });
  const imageLines = SCREENSHOTS_8.map((rel) => `![面板截图 ${basename(rel)}](${rel})`);
  writeFileSync(join(root, 'README.md'), ['# CodingHub Fixture (EN)', '', ...imageLines, ''].join('\n'));
  writeFileSync(join(root, 'README.zh-CN.md'), ['# CodingHub 夹具（中文）', '', ...imageLines, ''].join('\n'));
  for (const rel of SCREENSHOTS_8) {
    if (rel === dropShot) continue; // 反例 1：少打 1 张，README 引用保持 8 条
    let bytes = JPEG_FIXTURE_BYTES;
    if (rel === taintShot) bytes = Buffer.concat([bytes.subarray(0, 3), EXIF_MARKER_BYTES, bytes.subarray(3)]); // 反例 2：SOI 后注入
    writeFileSync(join(root, rel), bytes);
  }
  return pkgName;
}

/** G1 夹具：mkdtemp 内造目录树并打成真实 .tar.gz（spawnSync tar 短命子进程，沿 test-stage067 先例）。 */
function buildTarball(name, buildFn) {
  const dir = join(RUN, 'fixtures', name);
  mkdirSync(dir, { recursive: true });
  const pkgName = buildFn(dir);
  const tarPath = join(RUN, 'fixtures', `${name}.tar.gz`);
  const tared = spawnSync('tar', ['-czf', tarPath, '-C', dir, pkgName], { encoding: 'utf8' });
  assert.equal(tared.status, 0, `fixture ${name} tar -czf 失败：${tared.stderr}`);
  assert.ok(existsSync(tarPath) && statSync(tarPath).size > 0, `fixture ${name} 必须产出非空 .tar.gz`);
  return tarPath;
}

await check('G1① 正例：<pkg>/ 双语 README 各引用 8 张本地截图 + 8 张合法无 EXIF JPEG → ok:true；顶层无包装目录 README 本地图引用同样放行', () => {
  const tarPath = buildTarball('pos-pkg', (dir) => buildStandardPkg(dir));
  const r = auditReleaseTarball(tarPath, AUDIT_OPTS);
  assert.equal(r.ok, true, `8 图齐备的合法包必须通过拆包终审（${JSON.stringify(r)}）`);
  assert.ok(r.files >= 10, `正例必须扫描到双语 README + 8 jpg（实际 ${r.files} 个文件）`);
  assert.ok(r.textFiles >= 2, `正例必须扫描到双语 README 文本（实际 ${r.textFiles}）`);
  // 兼容顶层无包装目录形态：README.md 直落解包根，图片相对 README 自身目录解析
  const flatDir = join(RUN, 'fixtures', 'pos-flat');
  mkdirSync(join(flatDir, 'assets'), { recursive: true });
  writeFileSync(join(flatDir, 'README.md'), '# Flat fixture\n\n![flat pic](assets/pic.jpg)\n');
  writeFileSync(join(flatDir, 'assets', 'pic.jpg'), JPEG_FIXTURE_BYTES);
  const flatTar = join(RUN, 'fixtures', 'pos-flat.tar.gz');
  const flatTared = spawnSync('tar', ['-czf', flatTar, '-C', flatDir, '.'], { encoding: 'utf8' });
  assert.equal(flatTared.status, 0, `flat fixture tar -czf 失败：${flatTared.stderr}`);
  const fr = auditReleaseTarball(flatTar, AUDIT_OPTS);
  assert.equal(fr.ok, true, `顶层无包装目录 README 本地图引用必须放行（${JSON.stringify(fr)}）`);
});

await check('G1② 反例（断图）：同夹具删除 1 张 .jpg（README 引用保持 8 条）→ 必抛错且错误信息点明缺失图片路径', () => {
  const dropped = SCREENSHOTS_8[2]; // docs/screenshots/03-project-init-wizard.jpg
  const tarPath = buildTarball('missing-img', (dir) => buildStandardPkg(dir, { dropShot: dropped }));
  assert.throws(
    () => auditReleaseTarball(tarPath, AUDIT_OPTS),
    (e) => /README 相对图片缺失/.test(e.message) && e.message.includes(dropped),
    `缺失截图 ${dropped} 必须被拆包终审拒绝，且错误信息点明缺失路径`,
  );
});

await check('G1③ 反例（EXIF 污染）：同夹具向 1 张 .jpg 的 SOI 后注入 Exif 六字节 → 必抛错', () => {
  const tainted = SCREENSHOTS_8[4]; // docs/screenshots/05-agent-overview-oauth.jpg
  const tarPath = buildTarball('exif-img', (dir) => buildStandardPkg(dir, { taintShot: tainted }));
  assert.throws(
    () => auditReleaseTarball(tarPath, AUDIT_OPTS),
    (e) => /README 图片含 EXIF 标记/.test(e.message) && e.message.includes(tainted),
    `含 Exif 六字节标记的截图 ${tainted} 必须被拆包终审拒绝`,
  );
});

await check('G1④ 反例（路径穿越）：README 引用 ![x](../outside.jpg) → 必抛错', () => {
  const tarPath = buildTarball('traversal-img', (dir) => {
    const pkgName = 'codinghub-v4.7.0-fixture';
    const root = join(dir, pkgName);
    mkdirSync(root, { recursive: true });
    writeFileSync(join(root, 'README.md'), '# Traversal fixture\n\n![x](../outside.jpg)\n');
    return pkgName;
  });
  assert.throws(
    () => auditReleaseTarball(tarPath, AUDIT_OPTS),
    (e) => /README 相对图片越界路径/.test(e.message) && e.message.includes('../outside.jpg'),
    'README 相对图片 .. 越界路径必须被拆包终审拒绝',
  );
});

// ================= G2：静态门禁与清洁足迹 =================

await check('G2① package-release.mjs 静态门禁：INCLUDE_PREFIXES 含 docs/screenshots/ 且 REQUIRED_SCREENSHOTS 恰 8 项、第 4 步 files 与第 7 步 tarEntries 双向校验在场', () => {
  const src = readText(PACKAGE_RELEASE_MJS);
  const prefixesMatch = src.match(/const INCLUDE_PREFIXES = \[([^\]]*)\]/);
  assert.ok(prefixesMatch, 'INCLUDE_PREFIXES 声明必须在场');
  const prefixes = [...prefixesMatch[1].matchAll(/'([^']+)'/g)].map((m) => m[1]);
  assert.ok(prefixes.includes('docs/screenshots/'), `INCLUDE_PREFIXES 必须含 docs/screenshots/（实际 ${prefixes.join(', ')}）`);
  const requiredMatch = src.match(/const REQUIRED_SCREENSHOTS = \[([^\]]*)\]/);
  assert.ok(requiredMatch, 'REQUIRED_SCREENSHOTS 声明必须在场');
  const required = [...requiredMatch[1].matchAll(/'([^']+)'/g)].map((m) => m[1]).sort();
  assert.deepEqual(required, [...SCREENSHOTS_8].sort(), 'REQUIRED_SCREENSHOTS 必须恰为 8 张脱敏截图精确名单');
  const gateLoops = src.match(/for \(const shot of REQUIRED_SCREENSHOTS\)/g) ?? [];
  assert.ok(gateLoops.length >= 2, `第 4 步与第 7 步必须各自校验 REQUIRED_SCREENSHOTS（实际 ${gateLoops.length} 处）`);
  assert.ok(src.includes('files.includes(shot)'), '第 4 步必须断言截图均在受控 files 清单');
  assert.ok(src.includes('tarEntries.includes(`${pkgName}/${shot}`)'), '第 7 步必须断言截图均在 tar 回读清单');
});

await check('G2② 阶段 072 足迹（7c4f720..HEAD ∪ 工作树相对 7c4f720 ∪ 未跟踪）三者并集恰等于契约白名单 3 文件，且零 staged', () => {
  const rg = gitRepo(['diff', '--name-only', `${BASE_COMMIT}..HEAD`]);
  const wt = gitRepo(['diff', '--name-only', BASE_COMMIT]);
  const un = gitRepo(['ls-files', '--others', '--exclude-standard']);
  assert.equal(rg.status, 0, `git diff --name-only ${BASE_COMMIT}..HEAD 应成功（status=${rg.status}）`);
  assert.equal(wt.status, 0, `git diff --name-only ${BASE_COMMIT}（工作树）应成功（status=${wt.status}）`);
  assert.equal(un.status, 0, `git ls-files --others 应成功（status=${un.status}）`);
  const union = [...new Set([...collectLines(rg), ...collectLines(wt), ...collectLines(un)])].sort();
  const extra = union.filter((n) => !WHITELIST_3.includes(n));
  const missing = WHITELIST_3.filter((n) => !union.includes(n));
  assert.deepEqual(
    [extra, missing],
    [[], []],
    `足迹必须恰等于白名单 3 文件；多出：[${extra.join(', ')}] 缺失：[${missing.join(', ')}]（committed=${collectLines(rg).length} dirty=${collectLines(wt).length} untracked=${collectLines(un).length}）`,
  );
  const staged = gitRepo(['diff', '--cached', '--name-only']);
  assert.equal(staged.status, 0, `git diff --cached 应成功（status=${staged.status}）`);
  assert.equal(String(staged.stdout ?? '').trim(), '', `不得有 staged 文件（实际：${String(staged.stdout ?? '').trim().slice(0, 200)}）`);
});

await check('G2③ git diff --check（脏树）与 diff --check 7c4f720..HEAD 零输出', () => {
  const dirty = gitRepo(['diff', '--check']);
  assert.equal(dirty.status, 0, `git diff --check 应成功（status=${dirty.status} stderr=${String(dirty.stderr ?? '').slice(0, 200)}）`);
  assert.equal(String(dirty.stdout ?? '').trim(), '', '脏树 diff --check 不得报告空白错误');
  const range = gitRepo(['diff', '--check', `${BASE_COMMIT}..HEAD`]);
  assert.equal(range.status, 0, `diff --check ${BASE_COMMIT}..HEAD 应成功（status=${range.status}）`);
  assert.equal(String(range.stdout ?? '').trim(), '', `${BASE_COMMIT}..HEAD diff --check 不得报告空白错误`);
});

await check('G2④ 隐私扫描（7c4f720..HEAD 新增行 ∪ 工作树新增行 ∪ 本测试源码）：零绝对家目录/零非文档域邮箱/零明文密钥形状', () => {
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
  assert.ok(addedTotal > 0, '阶段 072 diff 新增行不得为空（S1 改动必须在场）');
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

await check('G2⑤ 本测试源码自身 0755 + 零残留子进程（/proc 扫描 cmdline 含隔离目录）', async () => {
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
  console.log('STAGE_072_SOCK_CHANGED：现网 .sock inode/mtime 发生变化（红线）');
  exitCode = 1;
}
if (failures.length > 0) {
  console.log(`STAGE_072_TESTS_FAILED：失败 ${failures.length} / 共 ${total}`);
  for (const f of failures) console.log(`  ✗ ${f}`);
  exitCode = 1;
} else if (exitCode === 0) {
  console.log(`✓ STAGE_072_TESTS_ALL_GREEN：共 ${total} 项全部通过（G1 auditReleaseTarball 动态对抗 4 例：<pkg>/ 双语 README + 8 图齐备正例 ok:true 且顶层无包装目录 README 本地图引用放行/断图 1 张必抛错点明缺失路径/SOI 后注入 Exif 六字节必抛错/.. 越界路径必抛错 + G2 静态门禁与清洁足迹 5 例：INCLUDE_PREFIXES 含 docs/screenshots/ 与 REQUIRED_SCREENSHOTS 恰 8 项且第 4/7 步双向校验在场/足迹 7c4f720..HEAD ∪ 工作树 ∪ 未跟踪恰等于白名单 3 文件且零 staged/diff --check 双零/隐私扫描零命中/0755 与零残留子进程及现网 sock 零变化；隔离 env 全套钉死 mkdtemp、先钉环境再动态 import、零网络零监听零真实服务；隔离目录${cleaned ? '已清理' : '清理失败保留现场'}）`);
}
process.exit(exitCode);
