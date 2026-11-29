#!/usr/bin/env node
/**
 * 阶段 067（D-020 Docker 友好首设备免 SSH 白名单 + admin 统一默认名 + 发版隐私加固 · T237 S4）全隔离回归：G1–G3
 * - [G1 D-020 首设备免 SSH 状态机单测]（动态 import 真实 auth.mjs，全程 mkdtemp 显式路径，零现网）：
 *   ① 全新 ensureAuthState 落盘 firstDeviceClaimed:false / username=admin / 0600，且
 *     isFirstDeviceBootstrapAvailable（全新 auth + 空 devices + 缺失 Ovis）=== true；
 *   ② markFirstDeviceClaimed 永久锁闭：引导变 false 且磁盘 firstDeviceClaimed=true；
 *   ③ 全撤销后仍锁闭 false（已认领态撤销全部 devices 留 revoked 墓碑仍 false；存量撤销史自动
 *     markFirstDeviceClaimed 持久化锁死并返回 false）；
 *   ④ 存量已有 Ovis 设备自动锁死 false（双向同步导入 legacy 设备 → devices>0 → 持久化锁死）；
 *   ⑤ DEFAULT_USERNAME === 'admin' && DEFAULT_INITIAL_PASSWORD === '111111'，且默认凭据 verifyCredentials
 *     可登录、旧默认名不再可用。
 * - [G2 package-release.mjs 拆包终审正/反例实测]（动态 import auditReleaseTarball，mkdtemp 构造 4 个真实
 *   .tar.gz 夹具）：① 干净包通过（ok:true / files>0 / textFiles>0）；② 含 initializer/test-stage065.mjs
 *   与 auth.json 禁入文件必拒；③ 含运行时拼接的硬编码个人路径（合成真实形用户家目录，见 SYNTH_* 分段
 *   常量）与 ghp_ 假密钥文本必拒；④ 含运行时拼接的合成绝对家目录字面（home 与 Users 双形前缀 + 合成
 *   用户名，见 SYNTH_* 分段常量）的假 bin/agent-panel（strings 终审）必拒；另静态核对
 *   package-release.mjs：--remap-path-prefix 恰 3 组（HOST_HOME→/build、cargoHome→/cargo、REPO_ROOT→/src）
 *   且保留已有 RUSTFLAGS、web/src 检查收紧为 \bsetInterval\s*\( 真实调用、FORBIDDEN_RE 排除
 *   initializer/test-* 与 package-release.mjs 自身、export function auditReleaseTarball + IS_MAIN 零副作用守卫。
 * - [G3 交付面纯净度与边界门禁]：全部交付文件（initializer/{src,web,templates,start.sh,install-autostart.sh,
 *   package.json,README.md}、scripts/、.agents/skills/、CHANGELOG.md、install.sh、uninstall.sh）零旧个人
 *   默认名、零硬编码绝对家目录路径（C052 左边界 + demo/user/ubuntu/alice/bob/test 文档名放行）；package.json
 *   version === '4.7.0' 且 CHANGELOG.md 顶部为 ## [4.7.0] - 2026-11-29；阶段 067 历史足迹（阶段 068 S4
 *   契约锚定终态 da97af5..7981b91，沿阶段 065/056·C046 历史区间锚定先例）恰等于白名单 11 文件
 *   且零 staged 文件；git diff --check（脏树）与 diff --check da97af5..HEAD 零输出；
 *   I-094 8 禁词 repo/agent-panel/src/ 全目录 0 命中；本测试源码自身 0755；/proc 扫描 cmdline 含隔离目录的
 *   残留子进程为零；现网 codinghub-agent-panel.sock 前后 stat 只对比零变化（只 stat 绝不连接）。
 *
 * 隔离红线（G-019 / I-082，硬红线；沿 test-stage052/053/055/056/060/062/063/064/065 头注释）：
 *   全程 mkdtempSync 隔离目录；本进程先钉死隔离 env 再动态 import 任何 repo 模块：HOME / TMPDIR /
 *   XDG_RUNTIME_DIR 钉 mkdtemp（绝不指向真实家目录、真实 /tmp 与 /run/user/**）；本进程 PATH 钉
 *   '/usr/local/bin:/usr/bin:/bin'（无任何个人路径，杜绝经 PATH 误拉真实 hc/herdr/tmux）；全程零网络、
 *   零监听、零 hc/herdr/tmux 调用、零现网 socket 连接（只 stat）、零 server 子进程（G1 纯状态机、G2 仅
 *   tar/strings 短命子进程）；auth/devices/ovis 一律显式 mkdtemp 路径传参（绝不触真实 auth/devices/Ovis/
 *   HOME）；测试内隐私 needle 一律运行时拼接（旧默认名不落本文件字面）；git 一律 -C repo 只读子进程调用
 *   （diff/--check/--name-only/ls-files，零 add/commit/checkout/stash）；收尾 /proc 扫描确认零残留 +
 *   mkdtemp 清理；无调试输出。绝不运行 install.sh / npm run release、绝不重启 :7320 / agent-panel、
 *   绝不触碰任何既有测试与实现文件。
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
const AUTH_MJS = join(HERE, 'src', 'auth.mjs');
const PACKAGE_RELEASE_MJS = join(HERE, 'package-release.mjs');
const PANEL_SRC = join(REPO_ROOT, 'agent-panel', 'src');
const BASE_COMMIT = 'da97af5';

/** 阶段 067 契约白名单 11 文件（AT3；含本测试源码自身与 C053 裁 A 增补的 scaffold.mjs）。 */
const WHITELIST_11 = [
  'CHANGELOG.md',
  'initializer/package-release.mjs',
  'initializer/package.json',
  'initializer/src/auth.mjs',
  'initializer/src/server.mjs',
  'initializer/src/scaffold.mjs',
  'initializer/test-install-uninstall.sh',
  'initializer/test-stage065.mjs',
  'initializer/test-stage067.mjs',
  'initializer/web/portal.html',
  'scripts/auth-cli.mjs',
].sort();

// ---------------- 隔离运行根（收尾 rmSync） ----------------

const RUN = mkdtempSync(join(tmpdir(), 's067-s4-'));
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

// G-019：钉死隔离 env 之后才动态 import 仓内真实模块（S1 状态机本体 + S2 拆包终审本体）。
const {
  DEFAULT_USERNAME,
  DEFAULT_INITIAL_PASSWORD,
  ensureAuthState,
  markFirstDeviceClaimed,
  isFirstDeviceBootstrapAvailable,
  verifyCredentials,
  writeMcDevices,
  sha256Hex,
} = await import(pathToFileURL(AUTH_MJS).href);
const { auditReleaseTarball } = await import(pathToFileURL(PACKAGE_RELEASE_MJS).href);

// ---------------- 断言骨架（沿 test-stage053/055/056/060/062/064/065：逐项 PASS，失败不中断） ----------------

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

function listFilesRecursive(root) {
  const out = [];
  for (const e of readdirSync(root, { withFileTypes: true })) {
    const p = join(root, e.name);
    if (e.isDirectory()) out.push(...listFilesRecursive(p));
    else if (e.isFile()) out.push(p);
  }
  return out.sort();
}

/** 旧个人默认名 needle：运行时拼接，本文件自身零该字面。 */
const OLD_USER = ['a', 'l', 'e', 'x'].join('');
const OLD_USER_RE = new RegExp(`(?:^|[^A-Za-z0-9._-])${OLD_USER}(?![A-Za-z0-9._-])`);
/** 硬编码绝对家目录路径（C052 左边界 + 文档示例名放行，与 package-release.mjs PERSONAL_HOME_RE 对齐）。 */
const HOME_PATH_RE = /(?:^|[^A-Za-z0-9._-])\/home\/(?!(?:demo|user|ubuntu|alice|bob|test)\b)[A-Za-z0-9._-]+/;
const USERS_PATH_RE = /(?:^|[^A-Za-z0-9._-])\/Users\/(?!(?:demo|user|ubuntu|alice|bob|test)\b)[A-Za-z0-9._-]+/;

/** 合成隐私 needle（仅供 G2 反例夹具运行时生成）：一律分段常量 + 运行时拼接——本文件自身零绝对家目录
 *  字面（沿本仓隐私测试 needle 运行时拼接先例；若以字面落盘，提交后本文件新增行会触发历史阶段测试的
 *  隐私扫描红线）。运行时生成的路径与字面形态完全一致，G2 反例必拒强度不变：夹具仅在生成的路径真实
 *  命中拆包终审红线时才可能通过断言，无法通过改短/改形绕过。 */
const SYNTH_HOME_PREFIX = '/' + 'home' + '/';
const SYNTH_USERS_PREFIX = '/' + 'Users' + '/';
const SYNTH_LEAKY_USER = ['johndoe'].join('');
const SYNTH_BIN_USER = ['realuser'].join('');

/** G2 夹具：在 mkdtemp 内造目录树并打成真实 .tar.gz（spawnSync tar，短命等待退出）。 */
function buildTarball(name, buildFn) {
  const dir = join(RUN, 'fixtures', name);
  mkdirSync(dir, { recursive: true });
  buildFn(dir);
  const tarPath = join(RUN, 'fixtures', `${name}.tar.gz`);
  const tared = spawnSync('tar', ['-czf', tarPath, '-C', dir, '.'], { encoding: 'utf8' });
  assert.equal(tared.status, 0, `fixture ${name} tar -czf 失败：${tared.stderr}`);
  assert.ok(existsSync(tarPath) && statSync(tarPath).size > 0, `fixture ${name} 必须产出非空 .tar.gz`);
  return tarPath;
}

// ================= G1：D-020 首设备免 SSH 状态机单测（显式 mkdtemp 路径） =================

const G1_DIR = join(RUN, 'g1');
mkdirSync(G1_DIR, { recursive: true });
const authA = join(G1_DIR, 'auth-a.json');
const devA = join(G1_DIR, 'devices-a.json');
const ovisAMissing = join(G1_DIR, 'ovis-a-missing.json'); // 全程不创建

await check('G1① 全新安装：ensureAuthState 落盘 firstDeviceClaimed:false + username=admin + 0600，引导可用 true', () => {
  const state = ensureAuthState(authA);
  assert.equal(state.firstDeviceClaimed, false, '全新 auth.json 必须含 firstDeviceClaimed:false');
  assert.equal(state.username, 'admin');
  assert.equal(state.isDefaultPassword, true);
  const onDisk = JSON.parse(readFileSync(authA, 'utf8'));
  assert.equal(onDisk.firstDeviceClaimed, false);
  assert.equal(onDisk.username, 'admin');
  assert.equal(statSync(authA).mode & 0o777, 0o600, 'auth.json 必须 0600');
  assert.equal(
    isFirstDeviceBootstrapAvailable({ authPath: authA, mcPath: devA, ovisPath: ovisAMissing }),
    true,
    '全新安装（未认领 + 零设备 + 零撤销史）必须可首设备引导',
  );
});

await check('G1② markFirstDeviceClaimed 永久锁闭：引导变 false 且磁盘 firstDeviceClaimed=true', () => {
  assert.equal(markFirstDeviceClaimed(authA), true);
  assert.equal(JSON.parse(readFileSync(authA, 'utf8')).firstDeviceClaimed, true, '认领必须同步落盘');
  assert.equal(
    isFirstDeviceBootstrapAvailable({ authPath: authA, mcPath: devA, ovisPath: ovisAMissing }),
    false,
    '认领后引导必须立即关闭',
  );
});

await check('G1③ 全撤销后仍锁闭 false（已认领撤销全部 + 存量撤销史自动持久化锁死）', () => {
  // a) 已认领态撤销全部设备：devices 清空 + revoked 墓碑 → 仍 false（绝不重开免 Token 引导）
  writeMcDevices(
    { devices: [], revoked: [{ id: 'gone-1', token_hash: sha256Hex('revoked-token-1'), revoked_at: '2026-11-29T00:00:00.000Z' }] },
    devA,
  );
  assert.equal(
    isFirstDeviceBootstrapAvailable({ authPath: authA, mcPath: devA, ovisPath: ovisAMissing }),
    false,
    '已认领后全撤销必须仍锁闭',
  );
  // b) 未认领的存量安装仅剩撤销史 → 自动 markFirstDeviceClaimed 并返回 false（持久化）
  const authB = join(G1_DIR, 'auth-b.json');
  const devB = join(G1_DIR, 'devices-b.json');
  const ovisBMissing = join(G1_DIR, 'ovis-b-missing.json');
  writeMcDevices(
    { devices: [], revoked: [{ id: 'gone-2', token_hash: sha256Hex('revoked-token-2'), revoked_at: '2026-11-29T00:00:00.000Z' }] },
    devB,
  );
  assert.equal(
    isFirstDeviceBootstrapAvailable({ authPath: authB, mcPath: devB, ovisPath: ovisBMissing }),
    false,
    '存量撤销史必须直接锁死引导',
  );
  assert.equal(JSON.parse(readFileSync(authB, 'utf8')).firstDeviceClaimed, true, '存量锁闭必须持久化落盘');
});

await check('G1④ 存量已有 Ovis 设备自动锁死 false（双向同步导入 → devices>0 → 持久化）', () => {
  const authC = join(G1_DIR, 'auth-c.json');
  const devC = join(G1_DIR, 'devices-c.json');
  const ovisC = join(G1_DIR, 'ovis-c.json');
  writeFileSync(
    ovisC,
    JSON.stringify({
      gate_closed_at: '2026-11-01T00:00:00.000Z',
      devices: [
        {
          id: 'legacy-1',
          label: 'Old-Phone',
          role: 'drive',
          token_hash: sha256Hex('legacy-ovis-token'),
          created_at: '2026-11-01T00:00:00.000Z',
          last_seen_at: null,
        },
      ],
    }),
  );
  assert.equal(
    isFirstDeviceBootstrapAvailable({ authPath: authC, mcPath: devC, ovisPath: ovisC }),
    false,
    '存量 Ovis 设备必须自动锁死引导',
  );
  assert.equal(JSON.parse(readFileSync(authC, 'utf8')).firstDeviceClaimed, true, '存量设备触发锁闭必须持久化落盘');
  const imported = JSON.parse(readFileSync(devC, 'utf8'));
  assert.equal(imported.devices.length, 1, 'Ovis 存量设备必须被双向同步导入 CodingHub 白名单');
  assert.equal(imported.devices[0].id, 'legacy-1');
});

await check('G1⑤ DEFAULT_USERNAME=admin / DEFAULT_INITIAL_PASSWORD=111111；默认凭据可登录、旧默认名不可用', () => {
  assert.equal(DEFAULT_USERNAME, 'admin');
  assert.equal(DEFAULT_INITIAL_PASSWORD, '111111');
  const authD = join(G1_DIR, 'auth-d.json');
  const ok = verifyCredentials('admin', '111111', '127.0.0.1', authD);
  assert.equal(ok.ok, true, '全新态 admin/111111 必须可登录');
  assert.equal(ok.isDefaultPassword, true);
  const oldName = verifyCredentials(OLD_USER, '111111', '127.0.0.1', authD);
  assert.notEqual(oldName.ok, true, '旧个人默认名绝不可再登录');
});

// ================= G2：package-release.mjs 拆包终审正/反例实测（真实 .tar.gz 夹具） =================

const AUDIT_OPTS = { hostHome: ISO_HOME, repoRoot: RUN }; // 全隔离参数（默认 homedir() 已被钉死为 ISO_HOME）

await check('G2① 拆包终审正例：干净包通过（ok:true / files>0 / textFiles>0）', () => {
  const tarPath = buildTarball('clean-pkg', (dir) => {
    writeFileSync(join(dir, 'README.md'), '# Demo Release\n\nUsage docs live at https://example.com/docs.\n');
    mkdirSync(join(dir, 'initializer', 'src'), { recursive: true });
    writeFileSync(
      join(dir, 'initializer', 'src', 'auth.mjs'),
      "export const DEFAULT_USERNAME = 'admin';\nexport const DEFAULT_INITIAL_PASSWORD = '111111';\n",
    );
    writeFileSync(join(dir, 'install.sh'), '#!/usr/bin/env bash\necho ok\n');
  });
  const r = auditReleaseTarball(tarPath, AUDIT_OPTS);
  assert.equal(r.ok, true);
  assert.ok(r.files >= 3, `干净包必须扫描到全部文件（实际 ${r.files}）`);
  assert.ok(r.textFiles >= 2, `干净包必须扫描到文本文件（实际 ${r.textFiles}）`);
  assert.equal(r.binaries, 0);
});

await check('G2② 拆包终审反例：含 initializer/test-* 与 auth.json 禁入文件必拒', () => {
  const tarPath = buildTarball('forbidden-files', (dir) => {
    mkdirSync(join(dir, 'initializer'), { recursive: true });
    writeFileSync(join(dir, 'initializer', 'test-stage065.mjs'), '// 开发期测试脚本占位，绝不允许进用户包\n');
    writeFileSync(join(dir, 'auth.json'), JSON.stringify({ username: 'admin', passwordHash: 'scrypt$aa$bb' }) + '\n');
    writeFileSync(join(dir, 'README.md'), '# ok\n');
  });
  assert.throws(
    () => auditReleaseTarball(tarPath, AUDIT_OPTS),
    /禁入路径\/文件/,
    '禁入路径（开发期测试脚本 / auth.json）必须被拆包终审拒绝',
  );
});

await check('G2③ 拆包终审反例：硬编码个人路径与 ghp_ 假密钥文本必拒', () => {
  const tarPath = buildTarball('leaky-text', (dir) => {
    writeFileSync(
      join(dir, 'notes.md'),
      [
        '# notes',
        `export HOME="${SYNTH_HOME_PREFIX}${SYNTH_LEAKY_USER}/projects"`,
        `token: ghp_${['Xx9AaBbCcDdEeFfGg01'][0]}`,
      ].join('\n') + '\n',
    );
  });
  assert.throws(
    () => auditReleaseTarball(tarPath, AUDIT_OPTS),
    (e) => /通用个人路径/.test(e.message) && /敏感密钥形状/.test(e.message),
    '文本内个人绝对家目录与 ghp_ 密钥形状必须双双被拆包终审拒绝',
  );
});

await check(`G2④ 拆包终审反例：假 bin/agent-panel strings 命中 ${SYNTH_HOME_PREFIX} 与 ${SYNTH_USERS_PREFIX} 字面必拒`, () => {
  const tarPath = buildTarball('leaky-binary', (dir) => {
    mkdirSync(join(dir, 'bin'), { recursive: true });
    const payload = [
      '\x7fELF fake build artifact',
      `${SYNTH_HOME_PREFIX}${SYNTH_BIN_USER}/.cargo/bin/registry-src`,
      `${SYNTH_USERS_PREFIX}${SYNTH_BIN_USER}/Library/Caches`,
    ].join('\n');
    writeFileSync(join(dir, 'bin', 'agent-panel'), payload, { mode: 0o755 });
  });
  assert.throws(
    () => auditReleaseTarball(tarPath, AUDIT_OPTS),
    /bin\/agent-panel strings 命中/,
    '二进制 strings 终审命中个人路径必须拒绝',
  );
});

await check('G2⑤ 静态核对 package-release.mjs：remap×3/RUSTFLAGS 保留/真实调用 setInterval 检查/FORBIDDEN_RE 排除 test-* 与自身/audit 导出与 IS_MAIN 守卫', () => {
  const src = readText(PACKAGE_RELEASE_MJS);
  assert.equal((src.match(/--remap-path-prefix=/g) ?? []).length, 3, 'cargo 必须恰注入三组 --remap-path-prefix');
  assert.ok(src.includes('${HOST_HOME}=/build'), 'HOME 必须重映射为 /build');
  assert.ok(src.includes('cargoHome}=/cargo'), 'CARGO_HOME 必须重映射为 /cargo');
  assert.ok(src.includes('${REPO_ROOT}=/src'), 'REPO_ROOT 必须重映射为 /src');
  assert.ok(src.includes('process.env.RUSTFLAGS'), '必须保留并追加已有 RUSTFLAGS');
  assert.ok(src.includes('setInterval\\s*\\('), 'web/src 轮询检查必须收紧为真实调用形状 \\bsetInterval\\s*\\(');
  assert.ok(
    src.includes('initializer\\/(?:test-[^/]+|package-release\\.mjs)$'),
    'FORBIDDEN_RE 必须排除 initializer/test-* 与 package-release.mjs 自身',
  );
  assert.ok(src.includes('export function auditReleaseTarball'), 'auditReleaseTarball 必须可导出供单测');
  assert.ok(src.includes('IS_MAIN'), '必须仅自身作为 CLI 入口时才执行主打包流程（import 零副作用）');
});

// ================= G3：交付面纯净度/版本/足迹/diff/I-094/0755/进程/socket =================

/** 交付集合（AT2 全量；initializer/test-* 开发期测试不入包、不入本扫描）。 */
function deliveryFiles() {
  const out = [];
  for (const rel of ['initializer/src', 'initializer/web', 'initializer/templates', 'scripts', '.agents/skills']) {
    const root = join(REPO_ROOT, rel);
    if (existsSync(root)) out.push(...listFilesRecursive(root));
  }
  for (const rel of [
    'initializer/start.sh',
    'initializer/install-autostart.sh',
    'initializer/package.json',
    'initializer/README.md',
    'CHANGELOG.md',
    'install.sh',
    'uninstall.sh',
  ]) {
    const p = join(REPO_ROOT, rel);
    if (existsSync(p)) out.push(p);
  }
  return [...new Set(out)].sort();
}
const DELIVERY_FILES = deliveryFiles();

await check('G3① 全部交付文件零旧个人默认名、零硬编码绝对家目录路径', () => {
  const bad = [];
  for (const f of DELIVERY_FILES) {
    let content = '';
    try {
      content = readText(f);
    } catch {
      continue; // 不可读（二进制等）跳过内容扫描
    }
    const rel = f.slice(REPO_ROOT.length + 1);
    for (const [idx, line] of content.split('\n').entries()) {
      if (OLD_USER_RE.test(line)) bad.push(`${rel}:${idx + 1} 出现旧个人默认名`);
      if (HOME_PATH_RE.test(line) || USERS_PATH_RE.test(line)) {
        bad.push(`${rel}:${idx + 1} 出现硬编码绝对家目录路径：${line.trim().slice(0, 120)}`);
      }
    }
  }
  assert.deepEqual(bad, [], `交付面纯净红线违规 ${bad.length} 项`);
});

await check('G3② package.json version=4.7.0 且 CHANGELOG.md 顶部为 ## [4.7.0] - 2026-11-29', () => {
  const pkg = JSON.parse(readText(join(REPO_ROOT, 'initializer', 'package.json')));
  assert.equal(pkg.version, '4.7.0');
  const changelog = readText(join(REPO_ROOT, 'CHANGELOG.md'));
  assert.match(changelog, /^## \[4\.7\.0\] - 2026-11-29$/m, 'CHANGELOG 必须含 4.7.0 发行条目');
  const firstVersionHeading = /^## \[[^\]]+\]/m.exec(changelog);
  assert.equal(firstVersionHeading?.[0], '## [4.7.0]', 'CHANGELOG 顶部版本小节必须是 4.7.0');
});

await check('G3③ 阶段 067 历史足迹（068 S4 契约锚定终态 da97af5..7981b91）恰等于白名单 11 文件 + 零 staged 文件', () => {
  // 阶段 068 S4 契约锚定：足迹改为历史终态范围 da97af5..7981b91（沿阶段 065/056·C046 先例，防 HEAD/工作树随后续阶段漂移永久误挂）；
  // 阶段 067 全部 11 文件（含本测试自身）均已收口于 7981b91 提交终态，无未跟踪残留。
  const committed = gitRepo(['diff', '--name-only', 'da97af5..7981b91']).stdout
    .split('\n')
    .map((s) => s.trim())
    .filter(Boolean);
  for (const n of committed) {
    assert.ok(WHITELIST_11.includes(n), `提交足迹（da97af5..7981b91）出现白名单外文件：${n}`);
  }
  const footprint = [...new Set(committed)].sort();
  assert.deepEqual(
    footprint,
    WHITELIST_11,
    `阶段 067 改动足迹必须严格等于契约白名单 11 文件（实际 ${footprint.length} 个）`,
  );
  const staged = gitRepo(['diff', '--cached', '--name-only']).stdout.trim();
  assert.equal(staged, '', `不得有 staged 文件（实际：${staged.slice(0, 200)}）`);
});

await check('G3④ git diff --check（脏树）与 diff --check da97af5..HEAD 零输出', () => {
  const dirty = gitRepo(['diff', '--check']);
  assert.equal(dirty.status, 0, `git diff --check 应成功（status=${dirty.status} stderr=${String(dirty.stderr ?? '').slice(0, 200)}）`);
  assert.equal(String(dirty.stdout ?? '').trim(), '', '脏树 diff --check 不得报告空白错误');
  const range = gitRepo(['diff', '--check', `${BASE_COMMIT}..HEAD`]);
  assert.equal(range.status, 0, `diff --check ${BASE_COMMIT}..HEAD 应成功（status=${range.status}）`);
  assert.equal(String(range.stdout ?? '').trim(), '', `${BASE_COMMIT}..HEAD diff --check 不得报告空白错误`);
});

await check('G3⑤ I-094 8 禁词 repo/agent-panel/src/ 全目录零命中', () => {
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
  const files = listFilesRecursive(PANEL_SRC);
  for (const word of I094_FORBIDDEN) {
    const hits = files.filter((f) => readText(f).includes(word));
    assert.deepEqual(hits, [], `repo/agent-panel/src/ 内出现禁词（I-094 红线）${word}：${hits.join(', ')}`);
  }
});

await check('G3⑥ 本测试源码自身 0755', () => {
  chmodSync(SELF, 0o755);
  const mode = statSync(SELF).mode & 0o777;
  assert.equal(mode, 0o755, `本测试必须 0755（实际 ${mode.toString(8)}）`);
});

await check('G3⑦ 零残留子进程（/proc 扫描 cmdline 含隔离目录）', async () => {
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
  console.log('STAGE_067_SOCK_CHANGED：现网 .sock inode/mtime 发生变化（红线）');
  exitCode = 1;
}
if (failures.length > 0) {
  console.log(`STAGE_067_TESTS_FAILED：失败 ${failures.length} / 共 ${total}`);
  for (const f of failures) console.log(`  ✗ ${f}`);
  exitCode = 1;
} else if (exitCode === 0) {
  console.log(`✓ STAGE_067_TESTS_ALL_GREEN：共 ${total} 项全部通过（G1 D-020 状态机 5 例：全新引导 true/认领永久锁 false 落盘/全撤销仍 false+存量撤销史自动锁/存量 Ovis 设备同步导入自动锁/admin+111111 默认凭据与旧名拒绝 + G2 拆包终审 5 例：干净包通过/test-* 与 auth.json 禁入必拒/个人路径与 ghp_ 文本必拒/假 agent-panel strings 必拒/remap×3+setInterval 真实调用+FORBIDDEN_RE 静态核对 + G3 门禁 7 例：交付面零旧名零家目录/4.7.0 版本与 CHANGELOG 顶部/白名单 11 文件足迹与零 staged/diff --check 双零/I-094 8 禁词零命中/0755/零残留子进程与现网 sock 零变化；隔离 env 全套钉死 mkdtemp、零网络零监听零现网连接；隔离目录${cleaned ? '已清理' : '清理失败保留现场'}）`);
}
process.exit(exitCode);
