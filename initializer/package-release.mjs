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
  lstatSync,
  mkdirSync,
  mkdtempSync,
  readdirSync,
  readFileSync,
  rmSync,
  statSync,
  symlinkSync,
  writeFileSync,
} from 'node:fs';
import { basename, dirname, join, relative, resolve, sep } from 'node:path';
import { arch as osArch, homedir, platform as osPlatform, tmpdir } from 'node:os';
import { fileURLToPath } from 'node:url';

const HERE = dirname(fileURLToPath(import.meta.url));
const REPO_ROOT = resolve(HERE, '..');
const WORKSPACE_ROOT = existsSync(join(REPO_ROOT, 'ledger')) ? REPO_ROOT : resolve(REPO_ROOT, '..');
const CRATES_MANIFEST = join(REPO_ROOT, 'crates', 'Cargo.toml');
const WEB_DIR = join(REPO_ROOT, 'web');
const SELF_PATH = fileURLToPath(import.meta.url);
export const TESTED_WITH = Object.freeze({ hc: '0.1.21', ovis: 'v0.5.16' });
export const ZIGBUILD_TARGET = 'x86_64-unknown-linux-gnu.2.31';
export const ZIGBUILD_PIP_PACKAGES = Object.freeze(['cargo-zigbuild==0.25.0', 'ziglang==0.17.1']);
export const MAX_ALLOWED_GLIBC = Object.freeze([2, 31]);

/**
 * 检查 ELF 二进制依赖的最高 GLIBC 符号版本（AT2：不得高于 2.31，确保 Debian 12 / Ubuntu 22.04 可运行）。
 * 非 ELF 夹具文件（如单测里的合成假二进制）返回 { isElf: false, ok: true }。
 */
export function checkBinaryMaxGlibc(binPath, maxVersion = MAX_ALLOWED_GLIBC) {
  const full = resolve(String(binPath || ''));
  const head = readFileSync(full).subarray(0, 4);
  if (head.length < 4 || head[0] !== 0x7f || head[1] !== 0x45 || head[2] !== 0x4c || head[3] !== 0x46) {
    return { isElf: false, ok: true, maxGlibc: null, versions: [] };
  }
  let out = '';
  try {
    out = execFileSync('readelf', ['-V', full], {
      encoding: 'utf8',
      maxBuffer: 16 * 1024 * 1024,
      stdio: ['ignore', 'pipe', 'pipe'],
    });
  } catch {
    return { isElf: false, ok: true, maxGlibc: null, versions: [] };
  }
  const seen = new Set();
  for (const m of out.matchAll(/GLIBC_(\d+)\.(\d+)/g)) {
    seen.add(`${Number(m[1])}.${Number(m[2])}`);
  }
  const parsed = [...seen]
    .map((v) => v.split('.').map(Number))
    .sort((a, b) => (a[0] !== b[0] ? a[0] - b[0] : a[1] - b[1]));
  const maxFound = parsed.length > 0 ? parsed[parsed.length - 1] : null;
  const ok = !maxFound || maxFound[0] < maxVersion[0] || (maxFound[0] === maxVersion[0] && maxFound[1] <= maxVersion[1]);
  return {
    isElf: true,
    ok,
    maxGlibc: maxFound ? `${maxFound[0]}.${maxFound[1]}` : null,
    versions: parsed.map(([maj, min]) => `${maj}.${min}`),
  };
}
export const REQUIRED_SCREENSHOTS = Object.freeze([
  'docs/screenshots/01-workspace-chat.jpg',
  'docs/screenshots/02-terminal.jpg',
  'docs/screenshots/03-team-config.jpg',
  'docs/screenshots/04-agent-accounts.jpg',
  'docs/screenshots/05-api-pool.jpg',
  'docs/screenshots/06-usage.jpg',
]);
// 仅当本模块被当作 CLI 入口（node initializer/package-release.mjs）时才执行主打包流程；
// 被 test-stage067.mjs 等 import 时零副作用，仅暴露 auditReleaseTarball 供拆包终审单测
const IS_MAIN = Boolean(process.argv[1]) && resolve(process.argv[1]) === SELF_PATH;

function buildEnv(extra = {}) {
  const env = { ...process.env, ...extra };
  const extraBins = [join(env.HOME || '', '.bun', 'bin'), join(env.HOME || '', '.cargo', 'bin')];
  for (const binDir of extraBins) {
    if (binDir && existsSync(binDir) && !(env.PATH || '').split(':').includes(binDir)) {
      env.PATH = `${binDir}:${env.PATH || '/usr/local/bin:/usr/bin:/bin'}`;
    }
  }
  return env;
}

function findBunBinary() {
  const homeBun = join(homedir(), '.bun', 'bin', 'bun');
  if (existsSync(homeBun)) return homeBun;
  return 'bun';
}

/**
 * 计算目录内容的确定性 SHA-256（按相对 POSIX 路径字典序，每行 `<rel>\0<fileSha256>\n`）。
 * 供 package-release.mjs 生成 BUILD_INFO.json 与 publish-public.mjs 核验共用。
 */
export function computeDirectorySha256(dir) {
  const root = resolve(String(dir || ''));
  if (!existsSync(root) || !statSync(root).isDirectory()) {
    throw new Error(`目录不存在，无法计算 SHA-256：${root}`);
  }
  const files = walkFiles(root)
    .map((full) => ({ full, rel: relative(root, full).split(sep).join('/') }))
    .sort((a, b) => (a.rel < b.rel ? -1 : a.rel > b.rel ? 1 : 0));
  const h = createHash('sha256');
  for (const { full, rel } of files) {
    const fileHash = createHash('sha256').update(readFileSync(full)).digest('hex');
    h.update(`${rel}\0${fileHash}\n`, 'utf8');
  }
  return h.digest('hex');
}

function run(cmd, args, cwd = REPO_ROOT, opts = {}) {
  return execFileSync(cmd, args, { cwd, encoding: 'utf8', env: buildEnv(), ...opts });
}

function fail(msg) {
  console.error(`✗ 打包中止：${msg}`);
  process.exit(1);
}

// —— 隐私安检共享常量（打包前、拆包后、公开快照三处共用一份规则，阶段 142 A-S4）——
const BINARY_EXT_RE = /\.(?:png|jpg|jpeg|gif|ico|webp|woff|woff2|ttf|otf|eot|gz|br|tar|zip|xz|bz2|zst|wasm|pdf|mp4|webm|ogg|mp3|wav|bin|so|a|o|node)$/i;
// 通用个人路径检测（/home/<user>、/Users/<user>；demo/user/ubuntu/alice/bob/test 视为文档示例名放行）。
// C052 裁定 A：带左边界——绝对路径前不允许是词字符，避免误伤 scaffold.mjs:37 注释「id、home、space」这类词中斜杠序列
const PERSONAL_HOME_RE = /(?:^|[^A-Za-z0-9._-])(\/(?:home|Users)\/(?!(?:demo|user|ubuntu|alice|bob|test)\b)[A-Za-z0-9._-]+)/;
// 当前运行环境真实家目录：交付文本零该字面（与通用正则互为双保险）
const HOST_HOME = homedir();
/**
 * 从外部私有词表文件加载禁入词条（一行一词，忽略空行与 `#` 注释，大小写不敏感）。
 * 公开发布时传 `required: true`，未配置或文件不可读直接抛错；本地打包不传则静默返回空表。
 */
export function loadPrivateTerms({
  required = false,
  termsFile = process.env.CODINGHUB_PRIVATE_TERMS_FILE,
} = {}) {
  const rawPath = String(termsFile || '').trim();
  if (!rawPath) {
    if (required) {
      throw new Error('缺少环境变量 CODINGHUB_PRIVATE_TERMS_FILE（公开发布必须提供外部私有词表文件）');
    }
    return { ok: true, terms: [], matchers: [], source: null };
  }
  const absPath = resolve(rawPath);
  if (!existsSync(absPath)) {
    if (required) {
      throw new Error(`私有词表文件不存在：${absPath}`);
    }
    return { ok: true, terms: [], matchers: [], source: null };
  }
  const terms = readFileSync(absPath, 'utf8')
    .split(/\r?\n/)
    .map((line) => line.trim())
    .filter((line) => line && !line.startsWith('#'));
  const matchers = terms.map((term) => {
    const escaped = term.replace(/[.*+?^${}()|[\]\\]/g, '\\$&');
    const re = /^[A-Za-z0-9._-]+$/.test(term)
      ? new RegExp(`(?:^|[^A-Za-z0-9._-])${escaped}(?![A-Za-z0-9._-])`, 'i')
      : new RegExp(escaped, 'i');
    return { term, re };
  });
  return { ok: true, terms, matchers, source: absPath };
}
const AUDIT_EMAIL_EXEMPT_RE = /(?:^|\/)(?:THIRD_PARTY_NOTICES\.md|LICENSE|NOTICE|bun\.lock|Cargo\.lock|package-lock\.json)$/;
const AUDIT_EMAIL_EXACT_EXCEPTIONS = [
  // pdfjs-dist 压缩产物内字体/PostScript 随机串（非真实邮箱，仅对该文件精确字面豁免）
  { fileRe: /(?:^|\/)web\/dist\/assets\/pdfWorker-[^/]+\.js$/, literal: 'jm@kbswfq.pkbgltMlwbaof' },
];

/**
 * 凡是文本都扫（不按扩展名白名单漏掉 .jsonl / .ansi / 无扩展名文件等）：
 * 仅跳过已知二进制扩展名或前 8 KiB 含 NUL 字节的真实二进制文件。
 */
export function isTextFileBuffer(buf, rel = '') {
  if (BINARY_EXT_RE.test(rel)) return false;
  if (!Buffer.isBuffer(buf) || buf.length === 0) return true;
  const sampleLen = Math.min(buf.length, 8192);
  for (let i = 0; i < sampleLen; i += 1) {
    if (buf[i] === 0x00) return false;
  }
  return true;
}

/**
 * 三处共用的单文件文本净度扫描（打包前、拆包后、公开快照统一调用）。
 */
export function scanTextContentForPurity(content, rel, {
  hostHome = HOST_HOME,
  hostUser = '',
  checkSecrets = true,
  checkEmails = true,
  checkPrivateNames = true,
  checkScaffoldTestenv = false,
  publicSnapshotAllowlist = null,
  privateTerms = null,
} = {}) {
  const violations = [];
  const pkgRel = rel.includes('/') ? rel.slice(rel.indexOf('/') + 1) : rel;
  const isChangelog = PURITY_NAME_EXEMPT_FILES.has(rel) || PURITY_NAME_EXEMPT_FILES.has(pkgRel);
  const allowPaths = publicSnapshotAllowlist?.paths instanceof Set ? publicSnapshotAllowlist.paths : null;
  const allowEmails = publicSnapshotAllowlist?.emails instanceof Set ? publicSnapshotAllowlist.emails : null;
  const allowSecrets = Array.isArray(publicSnapshotAllowlist?.secrets) ? publicSnapshotAllowlist.secrets : null;

  if (checkScaffoldTestenv && PURITY_SCAFFOLD_PREFIX_RE.test(rel) && content.includes('tests/testenv')) {
    violations.push(`② 脚手架文本引用测试环境入口 tests/testenv：${rel}`);
  }
  // 本机 homedir() 一律不放行
  if (hostHome && content.includes(hostHome)) {
    violations.push(`文本含本机 homedir() 绝对路径：${rel}`);
  } else if (allowPaths) {
    // C747：公开快照逐个核对全部路径命中，防止已登记假值遮挡同文件后续真实路径
    const pathReGlobal = new RegExp(PERSONAL_HOME_RE.source, 'g');
    for (const m of content.matchAll(pathReGlobal)) {
      const pathLiteral = m[1];
      if (allowPaths.has(pathLiteral)) continue;
      violations.push(`文本含通用个人路径：${rel} → ${m[0]}`);
    }
  } else if (PERSONAL_HOME_RE.test(content)) {
    violations.push(`文本含通用个人路径：${rel} → ${content.match(PERSONAL_HOME_RE)[0]}`);
  }
  if (hostUser && !PURITY_GENERIC_USERS.has(hostUser.toLowerCase())) {
    const userRe = new RegExp(
      `(?:^|[^A-Za-z0-9._-])${hostUser.replace(/[.*+?^${}()|[\]\\]/g, '\\$&')}(?![A-Za-z0-9._-])`
    );
    if (userRe.test(content)) {
      violations.push(`文本含宿主机个人用户名「${hostUser}」：${rel}`);
    }
  }
  if (checkPrivateNames && !isChangelog) {
    const matchers = Array.isArray(privateTerms)
      ? privateTerms
      : (privateTerms?.matchers ?? loadPrivateTerms({ required: false }).matchers);
    if (matchers.some((entry) => entry.re.test(content))) {
      violations.push(`文本命中外部私有词表项：${rel}`);
    }
  }
  if (checkSecrets) {
    for (const re of AUDIT_SECRET_RES) {
      if (allowSecrets) {
        // C747：公开快照逐个核对全部密钥命中，且密钥放行须同时限定精确文件与精确字面
        const flags = re.flags.includes('g') ? re.flags : `${re.flags}g`;
        const reGlobal = new RegExp(re.source, flags);
        for (const m of content.matchAll(reGlobal)) {
          const hit = m[0];
          if (allowSecrets.some((ex) => ex.rel === rel && ex.literal === hit)) continue;
          violations.push(`文本命中敏感密钥形状 ${re}：${rel}`);
        }
      } else if (re.test(content)) {
        violations.push(`文本命中敏感密钥形状 ${re}：${rel}`);
      }
    }
  }
  if (checkEmails && !AUDIT_EMAIL_EXEMPT_RE.test(rel) && !AUDIT_EMAIL_EXEMPT_RE.test(pkgRel)) {
    for (const match of content.matchAll(AUDIT_EMAIL_RE)) {
      const literal = match[0];
      if (AUDIT_EMAIL_EXACT_EXCEPTIONS.some((ex) => (ex.fileRe.test(rel) || ex.fileRe.test(pkgRel)) && ex.literal === literal)) {
        continue;
      }
      if (allowEmails && allowEmails.has(literal)) {
        continue;
      }
      const domain = literal.split('@')[1].toLowerCase();
      if (!AUDIT_EMAIL_ALLOWED_DOMAINS.some((d) => domain === d || domain.endsWith(`.${d}`))) {
        violations.push(`文本含非文档域真实邮箱：${rel} → ${literal}`);
      }
    }
  }
  return violations;
}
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
const PURITY_DISCIPLINE_REPO_PREFIX = '.agents/skills/codinghub-discipline/';
const PURITY_DISCIPLINE_TPL_PREFIX = 'initializer/templates/skills/codinghub-discipline/';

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
  /^(?:ledger\/|work\/|ref\/|download\/|tmp\/|release\/|tests\/|initializer\/web\/|initializer\/fixtures\/|initializer\/test-lib\/|CHANGELOG\.internal\.md$)|(?:^|\/)(?:auth|devices|projects|rotate-settings)\.json$|(?:^|\/)initializer\/(?:test-[^/]+|package-release\.mjs|fullrun\.mjs|publish-public\.mjs)$|(?:^|\/)git-credentials$|\.(?:db|sqlite|bak|log)$/;
// 明文密钥/token 形状（GitHub PAT / OpenAI / Google OAuth / 通用 API Key / 私钥头 / 含凭证 URL）
const AUDIT_SECRET_RES = [
  /\bghp_[A-Za-z0-9]{16,}\b/,
  /\bgho_[A-Za-z0-9]{16,}\b/,
  /\bgithub_pat_[A-Za-z0-9_]{20,}\b/,
  /\bsk-(?:ant-[A-Za-z0-9_-]{16,}|(?:[A-Za-z0-9]{1,12}-){0,3}[A-Za-z0-9_]{20,})/,
  /\bxai-[A-Za-z0-9_-]{20,}\b/,
  /\bgsk_[A-Za-z0-9_-]{20,}\b/,
  /\bhf_[A-Za-z0-9]{20,}\b/,
  /\bAKIA[0-9A-Z]{16}\b/,
  /\bsk_live_[A-Za-z0-9]{16,}\b/,
  /\bya29\.[A-Za-z0-9._-]{30,}\b/,
  /\bAIza[A-Za-z0-9_-]{30,}\b/,
  /-----BEGIN [A-Z ]*PRIVATE KEY-----/,
  /\bANTHROPIC_AUTH_TOKEN\s*[:=]\s*['"][^'"$]{8,}['"]/,
  /\bOPENAI_API_KEY\s*[:=]\s*['"][^'"$]{8,}['"]/,
  /\bOVIS_TOKEN\s*[:=]\s*['"][^'"$]{8,}['"]/,
  /https?:\/\/[^/\s:@]+:[^/\s@${}<>]{8,}@github\.com\b/i,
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
export function auditReleaseTarball(tarPath, { hostHome = homedir(), repoRoot = REPO_ROOT, hostUser = '', privateTerms = null } = {}) {
  const absTar = resolve(String(tarPath || ''));
  if (!existsSync(absTar)) {
    throw new Error(`待审计包不存在：${absTar}`);
  }
  const resolvedTerms = privateTerms ?? loadPrivateTerms({ required: false });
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
      // I-348 ②：公开发布产物不得包含引用未公开 test-mode.mjs 的测试文件。
      if (nameCandidates.some((cand) => cand === 'initializer/test-launch-defaults.mjs')) {
        violations.push(`公开产物不得包含 initializer/test-launch-defaults.mjs：${rel}`);
        continue;
      }
      if (nameCandidates.some((cand) => AUDIT_FORBIDDEN_RE.test(cand))) {
        violations.push(`禁入路径/文件：${rel}`);
        continue;
      }
      if (/(?:^|\/)bin\/(?:agent-panel|codinghub-ovisd|codinghub-core|codinghub-webd|codinghub)$/.test(rel)) {
        if (!lstatSync(full).isSymbolicLink()) {
          panelBins.push({ full, rel });
        }
        continue;
      }
      const rawBuf = readFileSync(full);
      if (!isTextFileBuffer(rawBuf, rel)) continue;
      textFiles += 1;
      const content = rawBuf.toString('utf8');
      violations.push(
        ...scanTextContentForPurity(content, rel, {
          hostHome,
          hostUser,
          checkSecrets: true,
          checkEmails: true,
          checkPrivateNames: true,
          checkScaffoldTestenv: false,
          privateTerms: resolvedTerms,
        }),
      );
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
      for (const needle of [hostHome, repoRoot, 'test-no-auth', 'test_no_auth']) {
        if (needle && stringsOut.includes(needle)) {
          violations.push(`二进制 strings 命中「${needle}」：${rel}`);
        }
      }
      const homePathHit = /\/(?:home|Users)\/[A-Za-z0-9._-]+/.exec(stringsOut); if (homePathHit) violations.push(`二进制 strings 命中个人路径「${homePathHit[0]}」：${rel}`);
      // 阶段 142 A-S2（AT2）：ELF 二进制最高 GLIBC 符号版本不得高于 2.31
      const glibc = checkBinaryMaxGlibc(full);
      if (glibc.isElf && !glibc.ok) {
        violations.push(`二进制所需 GLIBC 版本过高（GLIBC_${glibc.maxGlibc} > GLIBC_${MAX_ALLOWED_GLIBC.join('.')}）：${rel}`);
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
const RELEASE_INCLUDE_PREFIXES = ['initializer/', 'scripts/', 'config/', '.agents/skills/', 'docs/screenshots/'];
// T240 + 阶段 142 A-S1：双语 GitHub 主页、MIT LICENSE、第三方版权登记 NOTICE 一并纳入离线发行包
const RELEASE_INCLUDE_EXACT = new Set(['CHANGELOG.md', 'README.md', 'README.zh-CN.md', 'LICENSE', 'NOTICE', 'install.sh', 'uninstall.sh']);
// D-020 + D-060 + 阶段 142 A-S1：开发录制夹具（initializer/fixtures/）、
// 内部更新记录（CHANGELOG.internal.md）、开发期测试与打包脚本不进最终用户包
const RELEASE_FORBIDDEN_RE =
  /^(ledger\/|AGENTS\.md$|CLAUDE\.md$|CHANGELOG\.internal\.md$|ref\/|work\/|download\/|tmp\/|release\/|tests\/|initializer\/logs\/|initializer\/web\/|initializer\/fixtures\/|initializer\/test-lib\/|\.ovis\/|agent-panel\/target\/|agent-panel\/web\/node_modules\/|crates\/target\/|web\/node_modules\/)|(?:^|\/)(?:auth|devices|projects|rotate-settings)\.json$|(?:^|\/)initializer\/(?:test-[^/]+|package-release\.mjs|fullrun\.mjs|publish-public\.mjs)$|scripts\/(?:iso-portal\.sh|check-no-visible-ovis\.py)$/;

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
    // C1519 step 2: initializer/test-lib/ is a dev-only test library tree; never deliverable
    // (explicit guard in addition to RELEASE_FORBIDDEN_RE so nested files are all excluded).
    if (f.startsWith('initializer/test-lib/')) return false;
    if (RELEASE_FORBIDDEN_RE.test(f)) return false;
    if (f.includes('.bak')) return false;
    return RELEASE_INCLUDE_EXACT.has(f) || RELEASE_INCLUDE_PREFIXES.some((p) => f.startsWith(p));
  });
}

/**
 * 打包前交付净度门禁（纯函数，只读）：复核「平台产物 vs 项目私有」双向边界。
 * - ① 开发期入口 `initializer/fullrun.mjs`、`initializer/test-lib/` 与 `tests/` 测试树不得进交付清单；
 * - ② `scripts/**`、`initializer/templates/**`、`.agents/skills/**` 文本零 `tests/testenv` 引用；
 * - ③ 文本零个人绝对家目录（含本机 homedir 双保险）、零私有项目名/本机私有账号/终端标识
 *      （项目名与终端标识对 `CHANGELOG.md` 历史发行注记豁免；家目录仍全量扫描）；
 * - ④ `codinghub-discipline/` 全目录的 `.agents` 真身与模板副本必须逐字节一致。
 * @param {string} repoRoot 交付源仓根
 * @param {string[]} selected `selectDeliverableFiles()` 选出的进包相对路径
 * @returns {{ok: boolean, violations: string[], scannedCount: number}}
 */
export function auditDeliverablePurity(repoRoot, selected, { privateTerms = null } = {}) {
  const root = resolve(String(repoRoot || ''));
  const list = Array.isArray(selected) ? selected.filter((f) => typeof f === 'string' && f) : [];
  const resolvedTerms = privateTerms ?? loadPrivateTerms({ required: false });
  const violations = [];
  let scannedCount = 0;

  for (const rel of list) {
    // ① 开发期入口与测试文件：不看内容，只看清单即可拦截（含 I-348 ② 的 test-launch-defaults.mjs）
    if (rel === 'initializer/fullrun.mjs' || rel === 'initializer/test-launch-defaults.mjs' || rel.startsWith('initializer/test-lib/') || rel.startsWith('initializer/test-') || rel.startsWith('tests/')) {
      violations.push(`① 开发期入口/测试树进入交付清单：${rel}`);
    }
    const full = join(root, rel);
    if (!existsSync(full)) {
      violations.push(`交付清单文件缺失：${rel}`);
      continue;
    }
    const rawBuf = readFileSync(full);
    if (!isTextFileBuffer(rawBuf, rel)) continue;
    scannedCount += 1;
    const content = rawBuf.toString('utf8');
    violations.push(
      ...scanTextContentForPurity(content, rel, {
        hostHome: HOST_HOME,
        hostUser: HOST_USER_RE ? HOST_USER : '',
        checkSecrets: true,
        checkEmails: true,
        checkPrivateNames: true,
        checkScaffoldTestenv: true,
        privateTerms: resolvedTerms,
      }),
    );
  }

  // ④ discipline skill 双副本全目录逐字节一致（真身 = .agents，模板 = initializer/templates）
  const repoSubs = new Set(
    list
      .filter((rel) => rel.startsWith(PURITY_DISCIPLINE_REPO_PREFIX) && rel.length > PURITY_DISCIPLINE_REPO_PREFIX.length)
      .map((rel) => rel.slice(PURITY_DISCIPLINE_REPO_PREFIX.length)),
  );
  const tplSubs = new Set(
    list
      .filter((rel) => rel.startsWith(PURITY_DISCIPLINE_TPL_PREFIX) && rel.length > PURITY_DISCIPLINE_TPL_PREFIX.length)
      .map((rel) => rel.slice(PURITY_DISCIPLINE_TPL_PREFIX.length)),
  );
  if (repoSubs.size > 0 || tplSubs.size > 0) {
    const allSubs = [...new Set([...repoSubs, ...tplSubs])].sort();
    for (const sub of allSubs) {
      if (!repoSubs.has(sub) || !tplSubs.has(sub)) {
        const missingRel = repoSubs.has(sub) ? `${PURITY_DISCIPLINE_TPL_PREFIX}${sub}` : `${PURITY_DISCIPLINE_REPO_PREFIX}${sub}`;
        violations.push(`④ discipline skill 副本清单不对称：缺少 ${missingRel}`);
        continue;
      }
      const livePath = join(root, `${PURITY_DISCIPLINE_REPO_PREFIX}${sub}`);
      const tplPath = join(root, `${PURITY_DISCIPLINE_TPL_PREFIX}${sub}`);
      if (!existsSync(livePath) || !existsSync(tplPath)) {
        violations.push(`④ discipline skill 双副本缺失，无法核对逐字节一致：${sub}`);
      } else if (!readFileSync(livePath).equals(readFileSync(tplPath))) {
        violations.push(`④ discipline skill 真身与模板副本内容不一致（必须逐字节相同）：${sub}`);
      }
    }
  }

  return { ok: violations.length === 0, violations, scannedCount };
}

function main() {
  const rawArgs = process.argv.slice(2);
  const cliArgs = new Set(rawArgs);
  const SKIP_PANEL = cliArgs.has('--no-panel') || process.env.CODINGHUB_SKIP_PANEL_BUILD === '1';
  const SKIP_WEB = cliArgs.has('--no-web') || process.env.CODINGHUB_SKIP_WEB_BUILD === '1';
  const outDirArg = rawArgs.find((a) => a.startsWith('--out-dir='));
  const customOutDir = outDirArg ? resolve(outDirArg.slice('--out-dir='.length)) : null;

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

  const fullCommit = run('git', ['rev-parse', 'HEAD']).trim();
  const commit = run('git', ['rev-parse', '--short', 'HEAD']).trim();

  // 4. 从 HEAD 获取受控交付文件清单（选择规则见 selectDeliverableFiles）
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
  if (!files.includes('NOTICE')) fail('缺少 NOTICE（第三方版权声明）');
  if (!files.includes('install.sh') || !files.includes('uninstall.sh')) fail('缺少 install.sh / uninstall.sh');
  if (!files.includes('scripts/engines.json')) {
    fail('缺少 scripts/engines.json');
  }
  const REQUIRED_RUNTIME_ASSETS = [
    'scripts/mail/channels/assets/claude-stop-hook.sh',
    'scripts/mail/channels/assets/editor-wrapper.sh',
    'scripts/mail/channels/assets/ext-inbox.mjs',
    'scripts/mail/channels/assets/opencode-plugin-index.ts',
    'scripts/mail/channels/assets/watch-once.sh',
    'scripts/claude-statusline-hook.sh',
    'scripts/codex-pane-launch.sh',
    'scripts/codinghub-start.sh',
    'scripts/subcli/roles/read.md',
    'scripts/subcli/roles/write.md',
  ];
  for (const rel of REQUIRED_RUNTIME_ASSETS) {
    if (!files.includes(rel)) fail(`缺少运行期保留资产 ${rel}`);
  }
  // 阶段 142 A-S1：6 张新三合一脱敏截图必须在受控清单中，缺任一张直接中止打包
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
  // B 报告建议修第 1 条（阶段 142 A-S4）：只取仓内版本化平台模板 initializer/templates/AGENTS.md.toolbox，
  // 绝不从外层工作台优先取 AGENTS.md，防止本地工作台约定混入发布包。
  const bundledSource = join(HERE, 'templates', 'AGENTS.md.toolbox');
  if (!existsSync(bundledSource)) fail('缺少版本化平台模板 initializer/templates/AGENTS.md.toolbox');
  const agentsSource = bundledSource;

  // 5. 语法校验、硬编码家目录守卫与凭据安检（覆盖交付脚本）
  const SECRET_PATTERNS = [
    /\bsk-(?:ant-[A-Za-z0-9_-]{16,}|(?:[A-Za-z0-9]{1,12}-){0,3}[A-Za-z0-9_]{20,})/,
    /\bxai-[A-Za-z0-9_-]{20,}\b/,
    /\bgsk_[A-Za-z0-9_-]{20,}\b/,
    /\bhf_[A-Za-z0-9]{20,}\b/,
    /\bAKIA[0-9A-Z]{16}\b/,
    /\bsk_live_[A-Za-z0-9]{16,}\b/,
    /\bya29\.[A-Za-z0-9._-]{30,}\b/,
    /\bANTHROPIC_AUTH_TOKEN\s*[:=]\s*['"][^'"$]{8,}['"]/,
    /\bOPENAI_API_KEY\s*[:=]\s*['"][^'"$]{8,}['"]/,
    /\bOVIS_TOKEN\s*[:=]\s*['"][^'"$]{8,}['"]/,
  ];

  for (const rel of files) {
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
    const rawBuf = readFileSync(full);
    if (!isTextFileBuffer(rawBuf, rel)) continue;
    const content = rawBuf.toString('utf8');
    const scanViolations = scanTextContentForPurity(content, rel, {
      hostHome: HOST_HOME,
      hostUser: '',
      checkSecrets: true,
      checkEmails: false,
      checkPrivateNames: false,
      checkScaffoldTestenv: false,
    });
    if (scanViolations.length > 0) {
      fail(`安检失败：${scanViolations[0]}`);
    }
  }

  // 5a-0. 构建三合一统一前端 repo/web/dist（阶段 142 A-S1）
  const BUNDLE_WEB = !SKIP_WEB && existsSync(join(WEB_DIR, 'package.json'));
  const webDistDir = join(WEB_DIR, 'dist');
  const webLicenseSrc = join(WEB_DIR, 'LICENSE');
  const webNoticesSrc = join(WEB_DIR, 'THIRD_PARTY_NOTICES.md');
  if (BUNDLE_WEB) {
    if (!existsSync(webLicenseSrc) || !existsSync(webNoticesSrc)) {
      fail('缺少 web/LICENSE 或 web/THIRD_PARTY_NOTICES.md（Ovis 许可文件必须随包分发）');
    }
    const bunBin = findBunBinary();
    console.log(`==> [web] 构建三合一统一前端（${bunBin} x --bun vite build）...`);
    if (!existsSync(join(WEB_DIR, 'node_modules'))) {
      run(bunBin, ['install', '--frozen-lockfile'], WEB_DIR, { stdio: 'inherit' });
    }
    run(bunBin, ['x', '--bun', 'vite', 'build'], WEB_DIR, { stdio: 'inherit' });
    if (!existsSync(join(webDistDir, 'index.html'))) {
      fail(`未找到三合一前端构建产物 ${join(webDistDir, 'index.html')}`);
    }
  }

  // 5a. 编译 Rust 核心与统一浏览器后端二进制（Stage 191：agent-panel 与 codinghub-ovisd 已合入 codinghub-webd）
  const BUNDLE_RUST_BINS = !SKIP_PANEL && existsSync(CRATES_MANIFEST);
  let builtCoreBin = null;
  let builtCliBin = null;
  let builtWebdBin = null;

  if (BUNDLE_RUST_BINS) {
    const prebuiltBinDir = String(process.env.CODINGHUB_PREBUILT_BIN_DIR || '').trim(); let targetReleaseDir;
    if (prebuiltBinDir) {
      console.log(`==> [rust] 使用预编译二进制目录 ${prebuiltBinDir}（跳过 cargo-zigbuild 重复编译）...`); targetReleaseDir = prebuiltBinDir;
    } else {
    console.log(`==> [rust] 通过临时 venv cargo-zigbuild 编译 codinghub-core / codinghub / codinghub-webd release（目标 ${ZIGBUILD_TARGET}，含 --remap-path-prefix）...`);
    // D-020 + 阶段 142 A-S2：临时 venv 安装锁定版 cargo-zigbuild==0.25.0 + ziglang==0.17.1（不装进系统），
    // 以 x86_64-unknown-linux-gnu.2.31 编译保证 Debian 12 / Ubuntu 22.04 可运行，同时保留路径重映射。
    const cargoHome = process.env.CARGO_HOME || join(HOST_HOME, '.cargo');
    const customVenv = String(process.env.CODINGHUB_ZIGBUILD_VENV || '').trim();
    const zigVenvDir = customVenv || mkdtempSync(join(tmpdir(), 'codinghub-zigbuild-venv-'));
    try {
      const venvBin = join(zigVenvDir, 'bin');
      if (!existsSync(join(venvBin, 'cargo-zigbuild')) || !existsSync(join(venvBin, 'python-zig'))) {
        run('python3', ['-m', 'venv', zigVenvDir], REPO_ROOT, { stdio: 'inherit' });
        run(
          join(venvBin, 'pip'),
          ['install', '--quiet', '--disable-pip-version-check', ...ZIGBUILD_PIP_PACKAGES],
          REPO_ROOT,
          { stdio: 'inherit' },
        );
      }
      const rustflags = [
        process.env.RUSTFLAGS || '',
        `--remap-path-prefix=${HOST_HOME}=/build`,
        `--remap-path-prefix=${cargoHome}=/cargo`,
        `--remap-path-prefix=${REPO_ROOT}=/src`,
      ]
        .filter(Boolean)
        .join(' ');
      const zigEnv = buildEnv({ RUSTFLAGS: rustflags });
      zigEnv.PATH = `${venvBin}:${zigEnv.PATH || '/usr/local/bin:/usr/bin:/bin'}`;
      for (const pkg of ['codinghub-core', 'codinghub', 'codinghub-webd']) {
        console.log(`==> [${pkg}] 通过同一 cargo-zigbuild 编译 ${pkg} release（目标 ${ZIGBUILD_TARGET}）...`);
        run(
          'cargo',
          ['zigbuild', '--release', '--locked', '--manifest-path', CRATES_MANIFEST, '-p', pkg, '--target', ZIGBUILD_TARGET],
          REPO_ROOT,
          { stdio: 'inherit', env: zigEnv },
        );
      }
    } finally {
      if (!customVenv) {
        rmSync(zigVenvDir, { recursive: true, force: true });
      }
    }
    const targetTriple = ZIGBUILD_TARGET.split('.')[0];
    targetReleaseDir = join(REPO_ROOT, 'crates', 'target', targetTriple, 'release');
    }
    builtCoreBin = join(targetReleaseDir, 'codinghub-core');
    builtCliBin = join(targetReleaseDir, 'codinghub');
    builtWebdBin = join(targetReleaseDir, 'codinghub-webd');
    for (const [label, binPath] of [
      ['codinghub-core', builtCoreBin],
      ['codinghub', builtCliBin],
      ['codinghub-webd', builtWebdBin],
    ]) {
      if (!existsSync(binPath)) {
        fail(`未找到编译产物 ${binPath}`);
      }
      const glibcRes = checkBinaryMaxGlibc(binPath);
      if (glibcRes.isElf && !glibcRes.ok) {
        fail(`${label} 编译产物 GLIBC 版本超标：GLIBC_${glibcRes.maxGlibc} > GLIBC_${MAX_ALLOWED_GLIBC.join('.')}`);
      }
      console.log(`  ✓ ${label} GLIBC 校验：最高 GLIBC_${glibcRes.maxGlibc || 'none'} <= ${MAX_ALLOWED_GLIBC.join('.')}`);
      const stringsOut = execFileSync('strings', [binPath], { encoding: 'utf8', maxBuffer: 64 * 1024 * 1024 });
      for (const forbidden of ['test-no-auth', 'test_no_auth']) {
        if (stringsOut.includes(forbidden)) {
          fail(`${label} 二进制含禁用标记「${forbidden}」`);
        }
      }
      if (label === 'codinghub-webd') {
        let accepted = false;
        try {
          execFileSync(binPath, ['--test-no-auth'], { stdio: 'ignore', timeout: 5000 });
          accepted = true;
        } catch {
          accepted = false;
        }
        if (accepted) {
          fail(`${label} 正式二进制未拒绝 --test-no-auth（预期非 0 退出）`);
        }
        console.log(`  ✓ ${label} 正式二进制已拒绝 --test-no-auth 且零 test-no-auth/test_no_auth 残留`);
      }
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
  const pkgName = BUNDLE_RUST_BINS ? `codinghub-v${version}-${platTag}-${archTag}` : `codinghub-v${version}`;
  const releaseDir = customOutDir || join(WORKSPACE_ROOT, 'release');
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

    // 打入三合一统一前端 web/dist 与 Ovis 许可文件（阶段 142 A-S1）
    let webDistSha256 = null;
    if (BUNDLE_WEB) {
      const dstWebDist = join(stageRoot, 'web', 'dist');
      mkdirSync(dirname(dstWebDist), { recursive: true });
      cpSync(webDistDir, dstWebDist, { recursive: true, preserveTimestamps: true });
      cpSync(webLicenseSrc, join(stageRoot, 'web', 'LICENSE'), { preserveTimestamps: true });
      cpSync(webNoticesSrc, join(stageRoot, 'web', 'THIRD_PARTY_NOTICES.md'), { preserveTimestamps: true });
      webDistSha256 = computeDirectorySha256(dstWebDist);
    }

    // 打入编译好的 codinghub-core / codinghub / codinghub-webd 二进制（Stage 191：strip 瘦身；bin/codinghub-ovisd 改为指向 codinghub-webd 的相对软链）
    let coreSha256 = null;
    let cliSha256 = null;
    let webdSha256 = null;
    if (BUNDLE_RUST_BINS) {
      const stageBin = (srcBin, name) => {
        if (!srcBin) return null;
        const dstBin = join(stageRoot, 'bin', name);
        mkdirSync(dirname(dstBin), { recursive: true });
        cpSync(srcBin, dstBin);
        chmodSync(dstBin, 0o755);
        try {
          execFileSync('strip', [dstBin], { stdio: 'pipe' });
        } catch {
          /* strip optional */
        }
        return createHash('sha256').update(readFileSync(dstBin)).digest('hex');
      };
      coreSha256 = stageBin(builtCoreBin, 'codinghub-core');
      cliSha256 = stageBin(builtCliBin, 'codinghub');
      webdSha256 = stageBin(builtWebdBin, 'codinghub-webd');
      symlinkSync('codinghub-webd', join(stageRoot, 'bin', 'codinghub-ovisd'));
    }

    // 阶段 142 A-S1：写入 BUILD_INFO.json（供安装器部署与 publish-public.mjs 核验）
    const buildInfo = {
      version,
      sourceCommit: fullCommit,
      builtAt: new Date().toISOString(),
      webDistSha256,
      ...(coreSha256 ? { coreSha256 } : {}),
      ...(cliSha256 ? { cliSha256 } : {}),
      ...(webdSha256 ? { webdSha256 } : {}),
      testedWith: TESTED_WITH,
    };
    writeFileSync(join(stageRoot, 'BUILD_INFO.json'), `${JSON.stringify(buildInfo, null, 2)}\n`, 'utf8');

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
  if (BUNDLE_WEB && !tarEntries.includes(`${pkgName}/web/dist/index.html`)) {
    rmSync(outTar, { force: true });
    fail('产物回读校验失败：缺少 web/dist/index.html');
  }
  for (const requiredFile of ['LICENSE', 'NOTICE', 'BUILD_INFO.json', ...(BUNDLE_WEB ? ['web/LICENSE', 'web/THIRD_PARTY_NOTICES.md'] : [])]) {
    if (!tarEntries.includes(`${pkgName}/${requiredFile}`)) {
      rmSync(outTar, { force: true });
      fail(`产物回读校验失败：缺少 ${requiredFile}`);
    }
  }
  if (tarEntries.includes(`${pkgName}/bin/agent-panel`)) {
    rmSync(outTar, { force: true });
    fail('产物回读校验失败：不应再包含独立 bin/agent-panel 二进制');
  }
  if (BUNDLE_RUST_BINS) {
    for (const binName of ['codinghub-core', 'codinghub', 'codinghub-webd', 'codinghub-ovisd']) {
      if (!tarEntries.includes(`${pkgName}/bin/${binName}`)) {
        rmSync(outTar, { force: true });
        fail(`产物回读校验失败：缺少 bin/${binName}`);
      }
    }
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
  console.log(`  模式：${BUNDLE_RUST_BINS ? '全栈自包含离线包（含 bin/codinghub-webd、bin/codinghub-core、bin/codinghub）' : '纯 Node 轻量包（--no-panel）'}`);
  console.log(`  文件数：${files.length + (BUNDLE_RUST_BINS ? 4 : 1)}`);
  console.log(`  归档包：release/${pkgName}.tar.gz`);
  console.log(`  SHA256：${sha256}`);
}

if (IS_MAIN) main();
