#!/usr/bin/env node
/**
 * package-release.mjs —— CodingHub 全栈产物打包与发布门禁脚本（v4.0.0+ 单仓 Monorepo）
 *
 * 规则依据（AGENTS.md & codinghub-discipline & D-012 & D-020）：
 * - 产物统一落工作台 release/
 * - 打包前业务仓库必须已提交且干净（基于 git ls-files HEAD）
 * - ledger/issues.md 存在 🔴 阻塞项 ⇒ 中止打包
 * - ledger/、根 AGENTS.md / CLAUDE.md、ref/、work/、download/、tmp/、release/、logs/、target/、node_modules/ 永不进产物
 * - 开发期测试与打包脚本（initializer/test-*、initializer/package-release.mjs）不进最终用户包（打包前回归照常执行）
 * - 安检：禁止明文私钥/token 与硬编码个人目录，打包全部 .mjs/.sh 须过语法检查
 * - cargo build --release 注入 RUSTFLAGS --remap-path-prefix（HOME→/build、CARGO_HOME→/cargo、REPO_ROOT→/src），
 *   确保 strip 后的 bin/agent-panel 二进制零本机绝对路径残留
 * - 成包后写 .sha256 之前强制执行 auditReleaseTarball 拆包终审门禁：解包逐文件校验零禁入路径、零个人路径、
 *   零明文密钥/token、零非文档域真实邮箱，并对 bin/agent-panel 跑 strings 断言零本机路径；任一命中立即删包中止。
 *   该函数同时导出，供 test-stage067.mjs 动态 import 做正反例单测——import 本模块绝不触发主打包流程
 * - 072（T251 · I-105）：docs/screenshots/ 纳入离线包，第 4/7 步双向校验 8 张脱敏截图齐备（缺任一张中止）；
 *   拆包终审另对包内双语 README（兼容顶层无包装目录或 <pkgName>/ 单层包装）的 Markdown 相对本地图片
 *   断言目标真实存在，.jpg/.jpeg 须为 JPEG SOI 头且零 Exif\0\0 标记，越界路径（.. 片段/绝对路径）拒绝；
 *   无本地图片引用的最小夹具包零回归放行
 * - 默认连同 repo/agent-panel 一并执行前端编译、Rust 单测、release 编译与 strip，打入 bin/agent-panel
 *   产出离线即装包 codinghub-v<ver>-<os>-<arch>.tar.gz（传 --no-panel 可打纯 Node 轻量包）
 */
import { execFileSync } from 'node:child_process';
import { createHash } from 'node:crypto';
import {
  chmodSync,
  cpSync,
  existsSync,
  mkdirSync,
  mkdtempSync,
  readdirSync,
  readFileSync,
  rmSync,
  statSync,
  utimesSync,
  writeFileSync,
} from 'node:fs';
import { basename, dirname, join, relative, resolve, sep } from 'node:path';
import { arch as osArch, homedir, platform as osPlatform, tmpdir } from 'node:os';
import { fileURLToPath } from 'node:url';

const HERE = dirname(fileURLToPath(import.meta.url));
const REPO_ROOT = resolve(HERE, '..');
const WORKSPACE_ROOT = existsSync(join(REPO_ROOT, 'ledger')) ? REPO_ROOT : resolve(REPO_ROOT, '..');
const PANEL_DIR = join(REPO_ROOT, 'agent-panel');
const SELF_PATH = fileURLToPath(import.meta.url);
// 仅当本模块被当作 CLI 入口（node initializer/package-release.mjs）时才执行主打包流程；
// 被 test-stage067.mjs 等 import 时零副作用，仅暴露 auditReleaseTarball 供拆包终审单测
const IS_MAIN = Boolean(process.argv[1]) && resolve(process.argv[1]) === SELF_PATH;

function buildEnv(extra = {}) {
  const env = { ...process.env, ...extra };
  const cargoBin = join(env.HOME || '', '.cargo', 'bin');
  if (cargoBin && existsSync(cargoBin) && !(env.PATH || '').split(':').includes(cargoBin)) {
    env.PATH = `${cargoBin}:${env.PATH || '/usr/local/bin:/usr/bin:/bin'}`;
  }
  return env;
}

function run(cmd, args, cwd = REPO_ROOT, opts = {}) {
  return execFileSync(cmd, args, { cwd, encoding: 'utf8', env: buildEnv(), ...opts });
}

function fail(msg) {
  console.error(`✗ 打包中止：${msg}`);
  process.exit(1);
}

// —— 隐私安检共享常量（打包前文件扫描与拆包终审共用）——
const TEXT_EXT_RE = /\.(?:mjs|js|cjs|ts|tsx|rs|sh|json|toml|md|html|css|service|txt|yml|yaml)$/i;
// 通用个人路径检测（/home/<user>、/Users/<user>；demo/user/ubuntu/alice/bob/test 视为文档示例名放行）。
// C052 裁定 A：带左边界——绝对路径前不允许是词字符，避免误伤 scaffold.mjs:37 注释「id、home、space」这类词中斜杠序列
const PERSONAL_HOME_RE = /(?:^|[^A-Za-z0-9._-])\/(?:home|Users)\/(?!(?:demo|user|ubuntu|alice|bob|test)\b)[A-Za-z0-9._-]+/;
// 当前运行环境真实家目录：交付文本零该字面（与通用正则互为双保险）
const HOST_HOME = homedir();
// 平台产物净度：私有项目名（历史项目名不得流进交付面；CHANGELOG.md 历史发行注记豁免）
const PURITY_PRIVATE_PROJECT_RES = [/\bmacrdp\b/i, /\blinuxrdp\b/i];
// 已清理的本机私有终端标识：按字符码构造，源码零明文隐私字面（正则扫描时按词边界匹配）
const PURITY_PRIVATE_TERMINAL_IDS = [String.fromCharCode(116, 49, 100, 118), String.fromCharCode(116, 53, 119)];
const PURITY_PRIVATE_TERMINAL_RE = new RegExp(
  `(?:^|[^A-Za-z0-9._-])(?:${PURITY_PRIVATE_TERMINAL_IDS.join('|')})(?![A-Za-z0-9._-])`
);
// 本机私有账号（从真实家目录派生，源码不落账号明文）；文档示例名与常见系统/引擎名不参与本机账号拦截
// （这些名字即便作为账号，仍有 homedir() / `/home/<user>` 两道路径门禁兜底）
const PURITY_GENERIC_USERS = new Set([
  'demo',
  'user',
  'ubuntu',
  'alice',
  'bob',
  'test',
  'root',
  'admin',
  'guest',
  'runner',
  'builder',
  'node',
  'pi',
  'git',
  'dev',
  'staff',
  'docker',
  'vagrant',
  'debian',
  'fedora',
  'centos',
  'home',
  'tmp',
  'temp',
  'work',
  'workspace',
  'sandbox',
  'testenv',
]);
const HOST_USER = basename(HOST_HOME || '');
const HOST_USER_RE =
  HOST_USER && !PURITY_GENERIC_USERS.has(HOST_USER.toLowerCase())
    ? new RegExp(`(?:^|[^A-Za-z0-9._-])${HOST_USER.replace(/[.*+?^${}()|[\]\\]/g, '\\$&')}(?![A-Za-z0-9._-])`)
    : null;
// CHANGELOG.md 是历史发行注记，允许保留已经公开过的旧项目名/旧终端名；家目录与密钥仍全量扫描
const PURITY_NAME_EXEMPT_FILES = new Set(['CHANGELOG.md']);
// 平台脚手架三域零测试环境引用（开发态测试入口不得渗进模板/skill/交付脚本）
const PURITY_SCAFFOLD_PREFIX_RE = /^(?:scripts\/|initializer\/templates\/|\.agents\/skills\/)/;
const PURITY_DISCIPLINE_REPO = '.agents/skills/codinghub-discipline/SKILL.md';
const PURITY_DISCIPLINE_TPL = 'initializer/templates/skills/codinghub-discipline/SKILL.md';

function walkFiles(dir) {
  const out = [];
  for (const entry of readdirSync(dir)) {
    const p = join(dir, entry);
    if (statSync(p).isDirectory()) out.push(...walkFiles(p));
    else out.push(p);
  }
  return out;
}

// —— 拆包终审门禁（D-020 · T235）——
// 禁入路径/文件名：治理与工地目录、开发期测试与打包脚本、本机账号/凭据/数据库/日志残留
const AUDIT_FORBIDDEN_RE =
  /^(?:ledger\/|work\/|ref\/|download\/|tmp\/|release\/)|(?:^|\/)(?:auth|devices|projects|rotate-settings)\.json$|(?:^|\/)initializer\/(?:test-[^/]+|package-release\.mjs)$|(?:^|\/)initializer\/publish-public\.mjs$|(?:^|\/)git-credentials$|\.(?:db|sqlite|bak|log)$/;
// 明文密钥/token 形状（GitHub PAT / OpenAI / Google OAuth / 通用 API Key / 私钥头）
const AUDIT_SECRET_RES = [
  /\bghp_[A-Za-z0-9]{16,}\b/,
  /\bgho_[A-Za-z0-9]{16,}\b/,
  /\bgithub_pat_[A-Za-z0-9_]{20,}\b/,
  /\bsk-[A-Za-z0-9_-]{20,}\b/,
  /\bya29\.[A-Za-z0-9._-]{30,}\b/,
  /\bAIza[A-Za-z0-9_-]{30,}\b/,
  /-----BEGIN [A-Z ]*PRIVATE KEY-----/,
];
// 真实邮箱检测（仅放行文档/示例域及其子域）
const AUDIT_EMAIL_RE = /[A-Za-z0-9._%+-]+@[A-Za-z0-9.-]+\.[A-Za-z]{2,}/g;
const AUDIT_EMAIL_ALLOWED_DOMAINS = ['example.com', 'example.org', 'github.com', 'localhost'];
// 072·T251（I-105）：README 相对图片资产门禁常量——包内顶层（无包装目录）或 <pkgName>/ 单层包装下的
// 双语 README（pkgRel 两形态均为 'README.md' / 'README.zh-CN.md'）中引用的本地相对图片必须真实存在
const AUDIT_README_NAMES = new Set(['README.md', 'README.zh-CN.md']);
// Markdown 图片 ![alt](target) 提取（target 不含空白与右括号；可随 "title"）
const AUDIT_README_IMAGE_RE = /!\[[^\]]*\]\(([^)\s]+)(?:\s+"[^"]*")?\)/g;
// 'Exif\0\0' 六字节标记（按字节值构造、不落可读字面；防带 EXIF 原图混入发行包）
const AUDIT_EXIF_MARKER = Buffer.from([0x45, 0x78, 0x69, 0x66, 0x00, 0x00]);

/**
 * 成包后自动拆包终审：解压 .tar.gz 到临时目录，逐文件校验交付纯净度，任一违规即抛错（由调用方删包中止）。
 * @param {string} tarPath 待审计的 .tar.gz 路径
 * @param {{hostHome?: string, repoRoot?: string, hostUser?: string}} opts
 *   hostHome 宿主机真实家目录（默认 homedir()）；repoRoot 打包源仓根（默认本仓）；
 *   hostUser 宿主机个人用户名（默认空=不查；传入时按词边界断言包内文本零残留）
 * @returns {{ok: true, files: number, binaries: number}} 审计摘要（供单测断言扫描规模）
 */
export function auditReleaseTarball(tarPath, { hostHome = homedir(), repoRoot = REPO_ROOT, hostUser = '' } = {}) {
  const absTar = resolve(String(tarPath || ''));
  if (!existsSync(absTar)) {
    throw new Error(`待审计包不存在：${absTar}`);
  }
  const auditBase = mkdtempSync(join(tmpdir(), 'codinghub-tarball-audit-'));
  try {
    execFileSync('tar', ['-xzf', absTar, '-C', auditBase]);
    const violations = [];
    const panelBins = [];
    let textFiles = 0;
    const allPaths = walkFiles(auditBase);
    for (const full of allPaths) {
      const rel = relative(auditBase, full).split(sep).join('/');
      // 包内统一以顶层 <pkgName>/ 为根再算一次包相对路径，禁入判定两种形态都查
      const pkgRel = rel.includes('/') ? rel.slice(rel.indexOf('/') + 1) : rel;
      const nameCandidates = pkgRel && pkgRel !== rel ? [rel, pkgRel] : [rel];
      if (nameCandidates.some((cand) => AUDIT_FORBIDDEN_RE.test(cand))) {
        violations.push(`禁入路径/文件：${rel}`);
        continue;
      }
      if (/(?:^|\/)bin\/agent-panel$/.test(rel)) {
        panelBins.push({ full, rel });
        continue;
      }
      if (!TEXT_EXT_RE.test(rel)) continue;
      textFiles += 1;
      const content = readFileSync(full, 'utf8');
      if (hostHome && content.includes(hostHome)) {
        violations.push(`文本含本机 homedir() 绝对路径：${rel} → ${hostHome}`);
      } else if (PERSONAL_HOME_RE.test(content)) {
        violations.push(`文本含通用个人路径：${rel} → ${content.match(PERSONAL_HOME_RE)[0]}`);
      }
      if (hostUser) {
        const userRe = new RegExp(
          `(?:^|[^A-Za-z0-9._-])${hostUser.replace(/[.*+?^${}()|[\]\\]/g, '\\$&')}(?![A-Za-z0-9._-])`
        );
        if (userRe.test(content)) {
          violations.push(`文本含宿主机个人用户名「${hostUser}」：${rel}`);
        }
      }
      for (const re of AUDIT_SECRET_RES) {
        if (re.test(content)) {
          violations.push(`文本命中敏感密钥形状 ${re}：${rel}`);
        }
      }
      for (const match of content.matchAll(AUDIT_EMAIL_RE)) {
        const domain = match[0].split('@')[1].toLowerCase();
        if (!AUDIT_EMAIL_ALLOWED_DOMAINS.some((d) => domain === d || domain.endsWith(`.${d}`))) {
          violations.push(`文本含非文档域真实邮箱：${rel} → ${match[0]}`);
        }
      }
      // 072·T251（I-105）：双语 README 相对图片资产终审——外部地址（http/https/data）跳过，剥 #/? 尾段；
      // .. 片段或绝对路径判越界；其余目标必须落在解包目录内且真实存在；.jpg/.jpeg 顺带校验 JPEG SOI
      // （FF D8 FF）头与零 'Exif\0\0' 标记；无本地图片引用的 README 零影响（最小夹具包零回归）
      if (AUDIT_README_NAMES.has(pkgRel)) {
        for (const img of content.matchAll(AUDIT_README_IMAGE_RE)) {
          const rawTarget = img[1];
          if (/^(?:https?:|data:)/i.test(rawTarget)) continue;
          const cleanTarget = rawTarget.split('#')[0].split('?')[0];
          if (!cleanTarget) continue;
          if (cleanTarget.startsWith('/') || cleanTarget.split('/').includes('..')) {
            violations.push(`README 相对图片越界路径：${rel} → ${rawTarget}`);
            continue;
          }
          const imgPath = resolve(dirname(full), cleanTarget);
          if (!imgPath.startsWith(auditBase + sep) || !existsSync(imgPath)) {
            violations.push(`README 相对图片缺失：${rel} → ${rawTarget}（解包内不存在）`);
            continue;
          }
          if (/\.(?:jpg|jpeg)$/i.test(cleanTarget)) {
            const buf = readFileSync(imgPath);
            if (!(buf.length >= 3 && buf[0] === 0xff && buf[1] === 0xd8 && buf[2] === 0xff)) {
              violations.push(`README 图片非 JPEG SOI 头（FF D8 FF）：${rel} → ${cleanTarget}`);
            } else if (buf.indexOf(AUDIT_EXIF_MARKER) !== -1) {
              violations.push(`README 图片含 EXIF 标记：${rel} → ${cleanTarget}`);
            }
          }
        }
      }
    }
    for (const { full, rel } of panelBins) {
      // T240：显式 64 MiB maxBuffer——真机 5MB+ Release 二进制 strings 输出会击穿 Node 默认 1MB 触发 ENOBUFS
      const stringsOut = execFileSync('strings', [full], { encoding: 'utf8', maxBuffer: 64 * 1024 * 1024 });
      for (const needle of [hostHome, repoRoot, '/home/', '/Users/']) {
        if (needle && stringsOut.includes(needle)) {
          violations.push(`bin/agent-panel strings 命中「${needle}」：${rel}`);
        }
      }
    }
    if (violations.length > 0) {
      throw new Error(`拆包终审命中 ${violations.length} 处违规：\n- ${violations.join('\n- ')}`);
    }
    return { ok: true, files: allPaths.length, binaries: panelBins.length, textFiles };
  } finally {
    rmSync(auditBase, { recursive: true, force: true });
  }
}

// —— 交付文件清单选择（导出纯函数，供 test-stage079-package.mjs 断言真实清单；import 零副作用）——
// 072·T251（I-105）：docs/screenshots/ 纳入离线包（双语 README 的 8 处图片引用离线可用）
// 088 S17（D1.1）：config/（agent 定义 TOML）随包交付，面板与脚本都以它为真身
// 103·T467（D-054 1A）：core/（分层内核库）与 cli/（全局薄 CLI chub）随包交付并纳入净度门禁扫描
const RELEASE_INCLUDE_PREFIXES = ['initializer/', 'scripts/', 'config/', '.agents/skills/', 'docs/screenshots/', 'core/', 'cli/'];
// T240：双语 GitHub 主页与 MIT LICENSE 一并纳入离线发行包
const RELEASE_INCLUDE_EXACT = new Set(['CHANGELOG.md', 'README.md', 'README.zh-CN.md', 'LICENSE', 'install.sh', 'uninstall.sh']);
// D-020：开发期测试与打包脚本自身（initializer/test-*、initializer/package-release.mjs）不进最终用户包，
// 打包前 test-install-uninstall.sh 等回归照常在仓库执行（见 5b），只是不打入 .tar.gz
const RELEASE_FORBIDDEN_RE =
  /^(ledger\/|AGENTS\.md$|CLAUDE\.md$|ref\/|work\/|download\/|tmp\/|release\/|tests\/|initializer\/logs\/|\.ovis\/|agent-panel\/target\/|agent-panel\/web\/node_modules\/)|(?:^|\/)(?:auth|devices|projects|rotate-settings)\.json$|(?:^|\/)initializer\/(?:test-[^/]+|package-release\.mjs|fullrun\.mjs|publish-public\.mjs)$/;

// 088 S17（D1.1 / AT14）：agent 定义必须齐全（`_sample.toml` 变量字典 + 9 家运行设置表）
const REQUIRED_CONFIG_AGENT_FILES = [
  'config/agents/_sample.toml',
  'config/agents/claude.toml',
  'config/agents/codex.toml',
  'config/agents/agy.toml',
  'config/agents/zcode.toml',
  'config/agents/pi.toml',
  'config/agents/kimi.toml',
  'config/agents/opencode.toml',
  'config/agents/omp.toml',
  'config/agents/grok.toml',
];

/**
 * 从 `git ls-files` 的受控清单里选出交付文件（纯函数，无 I/O）。
 * @param {string[]} tracked 受控文件相对路径
 * @returns {string[]} 进包文件相对路径
 */
export function selectDeliverableFiles(tracked) {
  const list = Array.isArray(tracked) ? tracked : [];
  return list.filter((f) => {
    if (typeof f !== 'string' || !f) return false;
    if (RELEASE_FORBIDDEN_RE.test(f)) return false;
    if (f.includes('.bak')) return false;
    return RELEASE_INCLUDE_EXACT.has(f) || RELEASE_INCLUDE_PREFIXES.some((p) => f.startsWith(p));
  });
}

/**
 * 打包前交付净度门禁（纯函数，只读）：复核「平台产物 vs 项目私有」双向边界。
 * - ① 开发期入口 `initializer/fullrun.mjs` 与 `tests/` 测试树不得进交付清单；
 * - ② `scripts/**`、`initializer/templates/**`、`.agents/skills/**` 文本零 `tests/testenv` 引用；
 * - ③ 文本零个人绝对家目录（含本机 homedir 双保险）、零私有项目名/本机私有账号/终端标识
 *      （项目名与终端标识对 `CHANGELOG.md` 历史发行注记豁免；家目录仍全量扫描）；
 * - ④ `codinghub-discipline/SKILL.md` 的 `.agents` 真身与模板副本必须逐字节一致。
 * @param {string} repoRoot 交付源仓根
 * @param {string[]} selected `selectDeliverableFiles()` 选出的进包相对路径
 * @returns {{ok: boolean, violations: string[], scannedCount: number}}
 */
export function auditDeliverablePurity(repoRoot, selected) {
  const root = resolve(String(repoRoot || ''));
  const list = Array.isArray(selected) ? selected.filter((f) => typeof f === 'string' && f) : [];
  const violations = [];
  let scannedCount = 0;

  for (const rel of list) {
    // ① 开发期入口与测试树：不看内容，只看清单即可拦截
    if (rel === 'initializer/fullrun.mjs' || rel.startsWith('tests/')) {
      violations.push(`① 开发期入口/测试树进入交付清单：${rel}`);
    }
    if (!TEXT_EXT_RE.test(rel)) continue;
    const full = join(root, rel);
    if (!existsSync(full)) {
      violations.push(`交付清单文件缺失：${rel}`);
      continue;
    }
    scannedCount += 1;
    const content = readFileSync(full, 'utf8');

    // ② 平台脚手架三域不得引用开发态测试入口
    if (PURITY_SCAFFOLD_PREFIX_RE.test(rel) && content.includes('tests/testenv')) {
      violations.push(`② 脚手架文本引用测试环境入口 tests/testenv：${rel}`);
    }

    // ③ 个人绝对家目录（本机真实 home 全字面 + 通用 /home/<user>、/Users/<user> 双保险）
    if (HOST_HOME && content.includes(HOST_HOME)) {
      violations.push(`③ 文本含本机 homedir() 绝对路径：${rel}`);
    } else if (PERSONAL_HOME_RE.test(content)) {
      violations.push(`③ 文本含个人绝对家目录：${rel} → ${content.match(PERSONAL_HOME_RE)[0]}`);
    }
    // ③ 私有项目名 / 终端标识（CHANGELOG 历史发行注记豁免）；本机私有账号对全部文本一视同仁
    if (!PURITY_NAME_EXEMPT_FILES.has(rel)) {
      if (PURITY_PRIVATE_PROJECT_RES.some((re) => re.test(content))) {
        violations.push(`③ 文本含私有项目名：${rel}`);
      }
      if (PURITY_PRIVATE_TERMINAL_RE.test(content)) {
        violations.push(`③ 文本含本机私有终端标识：${rel}`);
      }
    }
    if (HOST_USER_RE && HOST_USER_RE.test(content)) {
      violations.push(`③ 文本含本机私有账号：${rel}`);
    }
  }

  // ④ discipline skill 双副本逐字节一致（真身 = .agents，模板 = initializer/templates）
  if (list.includes(PURITY_DISCIPLINE_REPO) && list.includes(PURITY_DISCIPLINE_TPL)) {
    const livePath = join(root, PURITY_DISCIPLINE_REPO);
    const tplPath = join(root, PURITY_DISCIPLINE_TPL);
    if (!existsSync(livePath) || !existsSync(tplPath)) {
      violations.push('④ discipline skill 双副本缺失，无法核对逐字节一致');
    } else if (!readFileSync(livePath).equals(readFileSync(tplPath))) {
      violations.push('④ discipline skill 真身与模板副本内容不一致（必须逐字节相同）');
    }
  }

  return { ok: violations.length === 0, violations, scannedCount };
}

function main() {
  const cliArgs = new Set(process.argv.slice(2));
  const SKIP_PANEL = cliArgs.has('--no-panel') || process.env.CODINGHUB_SKIP_PANEL_BUILD === '1';

  // 1. 读取版本号
  const pkg = JSON.parse(readFileSync(join(HERE, 'package.json'), 'utf8'));
  const version = pkg.version;
  if (!version) fail('initializer/package.json 缺少 version');

  // 2. issues.md 发布门禁（🔴 未清零不得打包；只匹配 | I-### | 数据行，放行说明头图例）
  const issuesFile = join(WORKSPACE_ROOT, 'ledger', 'issues.md');
  if (!existsSync(issuesFile)) fail('缺少 ledger/issues.md');
  const issuesTxt = readFileSync(issuesFile, 'utf8');
  if (/^\|\s*I-\d+\s*\|\s*🔴/m.test(issuesTxt)) {
    fail('ledger/issues.md 中存在 🔴 阻塞问题，未清零前不得打包');
  }

  // 3. Git 干净检查
  const dirty = run('git', ['status', '--porcelain']).trim();
  if (dirty) {
    fail(`Git 工作区不干净，请先提交所有改动后再打包：\n${dirty}`);
  }

  const commit = run('git', ['rev-parse', '--short', 'HEAD']).trim();

  // 4. 从 HEAD 获取受控交付文件清单（选择规则见 selectDeliverableFiles）
  // 8 张脱敏核心截图精确名单：第 4 步 files 清单与第 7 步 tar 回读双向校验齐备，缺任一张中止
  const REQUIRED_SCREENSHOTS = [
    'docs/screenshots/01-ovis-workspace.jpg',
    'docs/screenshots/02-project-dashboard.jpg',
    'docs/screenshots/03-project-init-wizard.jpg',
    'docs/screenshots/04-project-open-config.jpg',
    'docs/screenshots/05-agent-overview-oauth.jpg',
    'docs/screenshots/06-agent-overview-api.jpg',
    'docs/screenshots/07-agent-launch-modal.jpg',
    'docs/screenshots/08-agent-instances-sessions.jpg',
  ];
  // T240：双语 GitHub 主页与 MIT LICENSE 一并纳入离线发行包
  // D-020：开发期测试与打包脚本自身（initializer/test-*、initializer/package-release.mjs）不进最终用户包，
  // 打包前 test-install-uninstall.sh 等回归照常在仓库执行（见 5b），只是不打入 .tar.gz
  const tracked = run('git', ['ls-files', '-z']).split('\0').filter(Boolean);
  const files = selectDeliverableFiles(tracked);

  // 4a. 打包前交付净度门禁（平台产物 vs 项目私有）：开发入口/测试树、测试环境引用、
  //     个人路径/私有账号/项目名/终端标识、discipline skill 双副本分叉，任一命中即中止
  const purity = auditDeliverablePurity(REPO_ROOT, files);
  if (!purity.ok) {
    fail(`交付净度门禁未通过（${purity.violations.length} 处）：\n- ${purity.violations.join('\n- ')}`);
  }

  if (!files.includes('CHANGELOG.md')) fail('缺少 CHANGELOG.md');
  if (!files.includes('README.md') || !files.includes('README.zh-CN.md')) fail('缺少 README.md / README.zh-CN.md 双语主页');
  if (!files.includes('LICENSE')) fail('缺少 LICENSE');
  if (!files.includes('install.sh') || !files.includes('uninstall.sh')) fail('缺少 install.sh / uninstall.sh');
  if (!files.includes('initializer/src/server.mjs')) fail('缺少 initializer/src/server.mjs');
  if (!files.includes('scripts/send.mjs') || !files.includes('scripts/protocol.mjs') || !files.includes('scripts/revive.mjs')) {
    fail('缺少 scripts 核心脚本');
  }
  // 072·T251（I-105）：8 张脱敏截图必须在受控清单中，缺任一张直接中止打包
  for (const shot of REQUIRED_SCREENSHOTS) {
    if (!files.includes(shot)) fail(`缺少脱敏截图 ${shot}（docs/screenshots/ 必须整体入包）`);
  }
  // 088 S17（D1.1 / AT14）：agent 定义必须整体进包——`_sample.toml` 变量字典 + 9 家运行设置表
  for (const rel of REQUIRED_CONFIG_AGENT_FILES) {
    if (!files.includes(rel)) fail(`缺少 agent 定义 ${rel}（config/agents/ 必须整体入包）`);
  }
  const configTomlCount = files.filter((f) => /^config\/agents\/[^/]+\.toml$/.test(f)).length;
  if (configTomlCount !== REQUIRED_CONFIG_AGENT_FILES.length) {
    fail(`config/agents/ 应有 ${REQUIRED_CONFIG_AGENT_FILES.length} 份 TOML（_sample + 9 家），实际 ${configTomlCount}`);
  }
  const bundledSource = join(HERE, 'templates', 'AGENTS.md.toolbox');
  const workspaceAgentsMd = join(WORKSPACE_ROOT, 'AGENTS.md');
  const repoAgentsMd = join(REPO_ROOT, 'AGENTS.md');
  const agentsSource = existsSync(workspaceAgentsMd)
    ? workspaceAgentsMd
    : existsSync(repoAgentsMd)
      ? repoAgentsMd
      : existsSync(bundledSource)
        ? bundledSource
        : null;
  if (!agentsSource) fail('缺少 AGENTS.md 或 templates/AGENTS.md.toolbox（用于生成 bundle 内置模板）');

  // 5. 语法校验、硬编码家目录守卫与凭据安检（覆盖交付脚本 + agent-panel 源码）
  const SECRET_PATTERNS = [
    /\bsk-[A-Za-z0-9_-]{20,}\b/,
    /\bya29\.[A-Za-z0-9._-]{30,}\b/,
    /\bANTHROPIC_AUTH_TOKEN\s*[:=]\s*['"][^'"$]{8,}['"]/,
    /\bOPENAI_API_KEY\s*[:=]\s*['"][^'"$]{8,}['"]/,
    /\bOVIS_TOKEN\s*[:=]\s*['"][^'"$]{8,}['"]/,
  ];

  const panelTracked = tracked.filter((f) => f.startsWith('agent-panel/') && !RELEASE_FORBIDDEN_RE.test(f));
  const scanFiles = [...files, ...panelTracked];

  for (const rel of scanFiles) {
    const full = join(REPO_ROOT, rel);
    if (rel.endsWith('.mjs')) {
      try {
        execFileSync(process.execPath, ['--check', full], { stdio: 'pipe' });
      } catch (e) {
        fail(`语法检查失败 ${rel}: ${e.stderr?.toString() || e.message}`);
      }
    } else if (rel.endsWith('.sh')) {
      try {
        execFileSync('bash', ['-n', full], { stdio: 'pipe' });
      } catch (e) {
        fail(`Shell 语法检查失败 ${rel}: ${e.stderr?.toString() || e.message}`);
      }
    }
    if (!TEXT_EXT_RE.test(rel)) continue;
    const content = readFileSync(full, 'utf8');
    if (HOST_HOME && content.includes(HOST_HOME)) {
      fail(`路径安检失败：${rel} 含本机 homedir() 硬编码路径 → ${HOST_HOME}`);
    }
    if (PERSONAL_HOME_RE.test(content)) {
      fail(`路径安检失败：${rel} 含通用个人路径 → ${content.match(PERSONAL_HOME_RE)[0]}`);
    }
    for (const re of SECRET_PATTERNS) {
      if (re.test(content)) {
        fail(`凭据安检失败：${rel} 命中敏感模式 ${re}`);
      }
    }
  }

  // 5a. agent-panel 零轮询红线 + 全栈编译与 Rust 单测
  const BUNDLE_PANEL = !SKIP_PANEL && existsSync(join(PANEL_DIR, 'Cargo.toml'));
  let builtPanelBin = null;

  if (BUNDLE_PANEL) {
    console.log('==> [panel 1/3] 检查 web/src 零 setInterval 真实调用红线并构建前端...');
    const webSrcDir = join(PANEL_DIR, 'web', 'src');
    if (existsSync(webSrcDir)) {
      for (const f of walkFiles(webSrcDir)) {
        const txt = readFileSync(f, 'utf8');
        // 只拦真实调用：`\bsetInterval\s*\(` 不误拦「零 setInterval」等中文注释
        if (/\bsetInterval\s*\(/.test(txt)) {
          fail(`agent-panel/web/src 命中禁止的 setInterval 轮询调用：${f}`);
        }
      }
    }

    const webDir = join(PANEL_DIR, 'web');
    if (!existsSync(join(webDir, 'node_modules'))) {
      run('npm', ['ci'], webDir, { stdio: 'inherit' });
    }
    run('npx', ['tsc', '--noEmit'], webDir, { stdio: 'inherit' });
    run('npm', ['run', 'build'], webDir, { stdio: 'inherit' });

    console.log('==> [panel 2/3] 运行 agent-panel Rust 单测...');
    const apiModRs = join(PANEL_DIR, 'src', 'api', 'mod.rs');
    if (existsSync(apiModRs)) {
      const now = new Date();
      utimesSync(apiModRs, now, now);
    }
    const testEnv = buildEnv();
    delete testEnv.CODINGHUB_PROJECTS_FILE;
    delete testEnv.MULTI_CLI_PROJECTS_FILE;
    execFileSync('cargo', ['test', '--all-targets'], {
      cwd: PANEL_DIR,
      env: testEnv,
      stdio: 'inherit',
    });

    console.log('==> [panel 3/3] 编译 agent-panel release 二进制（RUSTFLAGS 注入 --remap-path-prefix 清零本机路径）...');
    // D-020：保留已有 RUSTFLAGS 并追加三组路径重映射（HOME→/build、CARGO_HOME→/cargo、REPO_ROOT→/src），
    // 确保 strip 后的 bin/agent-panel .rodata 零 /home/、/Users/、homedir()、REPO_ROOT 残留（终审由 auditReleaseTarball 把关）
    const cargoHome = process.env.CARGO_HOME || join(HOST_HOME, '.cargo');
    const rustflags = [
      process.env.RUSTFLAGS || '',
      `--remap-path-prefix=${HOST_HOME}=/build`,
      `--remap-path-prefix=${cargoHome}=/cargo`,
      `--remap-path-prefix=${REPO_ROOT}=/src`,
    ]
      .filter(Boolean)
      .join(' ');
    run('cargo', ['build', '--release'], PANEL_DIR, { stdio: 'inherit', env: buildEnv({ RUSTFLAGS: rustflags }) });
    builtPanelBin = join(PANEL_DIR, 'target', 'release', 'agent-panel');
    if (!existsSync(builtPanelBin)) {
      fail(`未找到编译产物 ${builtPanelBin}`);
    }
  }

  // 5b. 运行安装/卸载与自包含离线包回归测试
  const installTestScript = join(HERE, 'test-install-uninstall.sh');
  if (existsSync(installTestScript)) {
    try {
      execFileSync('bash', [installTestScript], { cwd: REPO_ROOT, stdio: 'inherit' });
    } catch (e) {
      fail(`安装卸载回归测试失败: ${e.message}`);
    }
  }

  // 6. 组装归档包
  const archTag = osArch() === 'x64' ? 'x86_64' : osArch();
  const platTag = osPlatform();
  const pkgName = BUNDLE_PANEL ? `codinghub-v${version}-${platTag}-${archTag}` : `codinghub-v${version}`;
  const releaseDir = join(WORKSPACE_ROOT, 'release');
  mkdirSync(releaseDir, { recursive: true });
  const outTar = join(releaseDir, `${pkgName}.tar.gz`);
  const outSha = join(releaseDir, `${pkgName}.tar.gz.sha256`);

  const stageBase = mkdtempSync(join(tmpdir(), 'codinghub-release-'));
  try {
    const stageRoot = join(stageBase, pkgName);
    for (const rel of files) {
      const dst = join(stageRoot, rel);
      mkdirSync(dirname(dst), { recursive: true });
      cpSync(join(REPO_ROOT, rel), dst, { preserveTimestamps: true });
    }
    // 将根 AGENTS.md 规范拷贝入发行包 templates/AGENTS.md.toolbox，确保脱离仓库后 deriveAgentsMd() 可用且不违背禁入根目录 AGENTS.md 门禁
    const bundledAgents = join(stageRoot, 'initializer', 'templates', 'AGENTS.md.toolbox');
    mkdirSync(dirname(bundledAgents), { recursive: true });
    cpSync(agentsSource, bundledAgents, { preserveTimestamps: true });

    // 打入编译好的 agent-panel 二进制（strip 瘦身）
    if (BUNDLE_PANEL && builtPanelBin) {
      const dstBin = join(stageRoot, 'bin', 'agent-panel');
      mkdirSync(dirname(dstBin), { recursive: true });
      cpSync(builtPanelBin, dstBin);
      chmodSync(dstBin, 0o755);
      try {
        execFileSync('strip', [dstBin], { stdio: 'pipe' });
      } catch {
        /* strip optional */
      }
    }

    run('tar', ['--sort=name', '--owner=0', '--group=0', '--numeric-owner', '-czf', outTar, pkgName], stageBase);
  } finally {
    rmSync(stageBase, { recursive: true, force: true });
  }

  // 7. 回读校验 tar 内容，确保零越界文件 & 关键产物齐备
  const tarEntries = run('tar', ['-tzf', outTar]).split('\n').filter(Boolean);
  for (const entry of tarEntries) {
    const rel = entry.replace(new RegExp(`^${pkgName}/`), '');
    if (rel && RELEASE_FORBIDDEN_RE.test(rel)) {
      rmSync(outTar, { force: true });
      fail(`产物回读校验失败，出现禁止入包路径：${entry}`);
    }
  }
  if (BUNDLE_PANEL && !tarEntries.includes(`${pkgName}/bin/agent-panel`)) {
    rmSync(outTar, { force: true });
    fail('产物回读校验失败：缺少 bin/agent-panel');
  }
  // 072·T251（I-105）：回读断言 8 张脱敏截图全部打入，缺任一张删包中止
  for (const shot of REQUIRED_SCREENSHOTS) {
    if (!tarEntries.includes(`${pkgName}/${shot}`)) {
      rmSync(outTar, { force: true });
      fail(`产物回读校验失败：缺少脱敏截图 ${shot}`);
    }
  }
  // 088 S17（D1.1 / AT14）：回读断言 agent 定义 10 份 TOML（_sample + 9 家）全部打入
  for (const rel of REQUIRED_CONFIG_AGENT_FILES) {
    if (!tarEntries.includes(`${pkgName}/${rel}`)) {
      rmSync(outTar, { force: true });
      fail(`产物回读校验失败：缺少 agent 定义 ${rel}`);
    }
  }

  // 7a. 成包后自动拆包终审门禁（D-020 · T235）：在写 .sha256 之前强制执行；
  // 任一禁入文件/个人路径/密钥/邮箱/二进制本机路径命中 ⇒ 立即删除产物并中止，绝不落 sha
  try {
    const auditSummary = auditReleaseTarball(outTar);
    console.log(
      `✓ 拆包终审通过：扫描 ${auditSummary.files} 个文件（文本 ${auditSummary.textFiles} / 二进制 ${auditSummary.binaries}），零违规`
    );
  } catch (e) {
    rmSync(outTar, { force: true });
    fail(`拆包终审未通过，已删除产物：${e.message}`);
  }

  const sha256 = createHash('sha256').update(readFileSync(outTar)).digest('hex');
  writeFileSync(outSha, `${sha256}  ${pkgName}.tar.gz\n`, 'utf8');

  console.log(`✓ 发布打包完成（v${version} @ ${commit}）`);
  console.log(`  模式：${BUNDLE_PANEL ? '全栈自包含离线包（含 bin/agent-panel）' : '纯 Node 轻量包（--no-panel）'}`);
  console.log(`  文件数：${files.length + (BUNDLE_PANEL ? 2 : 1)}`);
  console.log(`  归档包：release/${pkgName}.tar.gz`);
  console.log(`  SHA256：${sha256}`);
}

if (IS_MAIN) main();
