#!/usr/bin/env node
/**
 * 阶段 047（I-063 常驻日志容量守卫）集成单测（契约 S3 第 1 步 · T171 · 验收标准 AT2/AT3 测试侧）：
 * - [L1 原地截断] 3 MiB 超限文件经 enforceLogCap（非默认 keepTailBytes=4096）：inode 号不变、size=0、
 *   `.prev` 权限 0600 且精确保留原文件末尾 keepTailBytes 字节（Buffer.equals 逐字节比对）；截断前提前
 *   打开的 O_APPEND fd 在截断后 writeSync 成功从偏移 0 落盘（size===写入长度且内容恰为写入字节）；
 *   无 `.prev.tmp-*` 残留；二次截断（换档 keepTailBytes=1024）覆盖旧 `.prev` 并精确保留新一轮尾部
 * - [L2 零触碰/缺失] 未超限文件返回 action:'ok' 且 mtime/内容零变更、不生成 `.prev`；缺失路径
 *   { action:'skip', reason:'missing' }
 * - [L3 安全边界] 符号链接拒截（skip symlink，目标文件字节与 inode 完整无损、零 `.prev` 生成）；
 *   目录路径 skip not-regular-file
 * - [L4 runLogGuard 总巡检] 伪造 homeDir 同轮覆盖 4 类日志：超限 `.xsession-errors` / `server.log` /
 *   未超限 herdr core.log / 超限 `ovis/a.log` + 预置超限 `ovis/a.log.prev`（不得入列、不得产生
 *   `.prev.prev`）+ 子目录 `ovis/sub/x.log`（不展开）+ `ovis/link.log` 软链（不展开、目标无损）；
 *   env 覆写（正值生效截 2 MiB 文件、非法值回落默认 20 MiB 不截）；serverLogPath null 省略 server-log
 *   规则；parsePositiveMb 纯函数各例 + DEFAULT_TAIL_BYTES；零截断时 onLog 零调用 + ovis 缺失
 *   dir-missing；onLog 单行格式与 truncated/reclaimedBytes 计数逐字节断言
 * - [L5 server.mjs 接线静态检查] import 行 / SERVER_LOG_PATH 字面量 / runLogGuardSafe 定义于
 *   setupWatchdogScheduler 体内且调用 ≥2（启动先于 setInterval、定时回调内再调）/ NO_LISTEN 测试态
 *   守卫 / 容错 try 包裹 / 接线先于 server.listen；node --check 两文件语法；隐私红线自检（log-guard.mjs、
 *   server.mjs 全文与本测试源码零绝对家目录硬编码）
 *
 * 隔离红线（沿 test-stage021 / test-stage045 头注释）：全程 mkdtempSync 隔离目录；任何 repo 模块 import
 * 之前先把 process.env.HOME 指到临时目录（纵深防御：被测 runLogGuard 默认 homeDir=homedir() 会触碰真实
 * ~/.xsession-errors / herdr core.log / ovis/*.log——本测试每一次调用都显式传临时 homeDir / serverLogPath /
 * onLog / env，绝无默认参数调用）；绝不 import server.mjs（有监听副作用），仅源码文本静态检查 +
 * `node --check`；不重启任何服务；零绝对家目录硬编码；收尾 fs.rmSync 清理临时目录。
 */
import assert from 'node:assert/strict';
import { spawnSync } from 'node:child_process';
import {
  closeSync,
  existsSync,
  mkdirSync,
  mkdtempSync,
  openSync,
  readdirSync,
  readFileSync,
  rmSync,
  statSync,
  symlinkSync,
  writeFileSync,
  writeSync,
} from 'node:fs';
import { tmpdir } from 'node:os';
import { basename, dirname, join } from 'node:path';
import { fileURLToPath, pathToFileURL } from 'node:url';

const HERE = dirname(fileURLToPath(import.meta.url)); // repo/initializer
const LOG_GUARD_MJS = join(HERE, 'src', 'log-guard.mjs');
const SERVER_MJS = join(HERE, 'src', 'server.mjs');

const RUN = mkdtempSync(join(tmpdir(), 's047-s3-'));
const HOME_SHARED = join(RUN, 'home-shared');
mkdirSync(HOME_SHARED, { recursive: true });
// 必须先于任何 repo 模块 import：log-guard.mjs 的默认 homeDir 在调用时刻取 homedir()，HOME 先行改道保零真实路径触碰。
process.env.HOME = HOME_SHARED;

const { DEFAULT_TAIL_BYTES, parsePositiveMb, buildDefaultLogRules, enforceLogCap, runLogGuard } = await import(
  pathToFileURL(LOG_GUARD_MJS).href
);

// ---------------- 断言骨架（沿 test-stage045：逐项 PASS，失败不中断） ----------------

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

const MIB = 1024 * 1024;
const TAIL = DEFAULT_TAIL_BYTES; // 262144（默认保留尾 256 KiB）

/** 确定性内容生成：index 线性模式 + seed 偏移，可复现且不同文件内容互异（尾部比对有意义）。 */
function makeContent(size, seed) {
  const buf = Buffer.alloc(size);
  for (let i = 0; i < size; i++) buf[i] = (i * 7 + seed) & 0xff;
  return buf;
}

/** 递归枚举目录下全部文件绝对路径（供 `.prev.tmp-*` 残留自查）。 */
function walkFiles(root) {
  const out = [];
  const visit = (dir) => {
    for (const entry of readdirSync(dir, { withFileTypes: true })) {
      const p = join(dir, entry.name);
      if (entry.isDirectory()) visit(p);
      else out.push(p);
    }
  };
  visit(root);
  return out;
}

// ---------------- L1 原地截断 ----------------

console.log('==> [L1] 超限文件原地截断：inode 不变 / .prev 0600 精确保留尾部 / O_APPEND 续写从偏移 0 落盘');

const l1Dir = join(RUN, 'l1');
mkdirSync(l1Dir, { recursive: true });
const l1Path = join(l1Dir, 'app.log');

await check('L1a 原地截断：inode 不变 / size=0 / .prev 0600 精确保留尾部 4096 字节 / O_APPEND 续写从偏移 0 落盘 / 无 .prev.tmp-* 残留', () => {
  const content = makeContent(3 * MIB, 1);
  writeFileSync(l1Path, content);
  const stBefore = statSync(l1Path);
  const tail4096 = content.subarray(content.length - 4096);
  const fd = openSync(l1Path, 'a'); // 截断【前】提前打开 O_APPEND 句柄（模拟常驻日志进程）
  try {
    const r = enforceLogCap(l1Path, { maxBytes: 2 * MIB, keepTailBytes: 4096 });
    assert.deepStrictEqual(r, { action: 'truncated', bytes: 3 * MIB, tailBytes: 4096 }, '返回值形状（truncated + bytes + tailBytes）');
    const stAfter = statSync(l1Path);
    assert.strictEqual(stAfter.ino, stBefore.ino, '截断后 inode 号不变（原文件原地 truncate，非换文件）');
    assert.strictEqual(stAfter.size, 0, '截断后 size === 0（磁盘块立刻释放）');
    const prevPath = `${l1Path}.prev`;
    const pst = statSync(prevPath);
    assert.strictEqual(pst.mode & 0o777, 0o600, '.prev 权限 0600');
    assert.strictEqual(pst.size, 4096, '.prev 精确保留尾部 keepTailBytes=4096 字节');
    assert.ok(readFileSync(prevPath).equals(tail4096), '.prev 内容逐字节等于原文件末尾 4096 字节');
    const chunk = Buffer.from('append-after-truncate\n');
    const n = writeSync(fd, chunk);
    assert.strictEqual(n, chunk.length, 'O_APPEND fd 续写写入字节数');
    const stApp = statSync(l1Path);
    assert.strictEqual(stApp.size, chunk.length, '截断后 O_APPEND 续写从偏移 0 落盘（size===写入长度）');
    assert.ok(readFileSync(l1Path).equals(chunk), '续写后文件内容恰为写入字节（零旧内容残留）');
  } finally {
    closeSync(fd);
  }
  assert.ok(!walkFiles(l1Dir).some((p) => basename(p).includes('.prev.tmp-')), '无 .prev.tmp-* 残留');
});

await check('L1b 二次截断换档 keepTailBytes=1024：旧 .prev（4096）被覆盖为新一轮精确保留尾部', () => {
  const content2 = makeContent(1572864, 2);
  writeFileSync(l1Path, content2); // 重新写爆（默认 'w' 覆盖）
  const tail1024 = content2.subarray(content2.length - 1024);
  const r2 = enforceLogCap(l1Path, { maxBytes: MIB, keepTailBytes: 1024 });
  assert.deepStrictEqual(r2, { action: 'truncated', bytes: 1572864, tailBytes: 1024 }, '二次截断返回值形状');
  const prevPath = `${l1Path}.prev`;
  const pst = statSync(prevPath);
  assert.strictEqual(pst.size, 1024, '二次截断 .prev 覆盖旧 4096 尾巴为新一轮 1024 字节');
  assert.ok(readFileSync(prevPath).equals(tail1024), '二次 .prev 内容=新内容末尾 1024 字节（旧内容零残留）');
  assert.strictEqual(pst.mode & 0o777, 0o600, '二次 .prev 仍为 0600');
  assert.strictEqual(statSync(l1Path).size, 0, '二次截断后 size === 0');
});

// ---------------- L2 未超限零触碰 / 缺失 skip ----------------

console.log('==> [L2] 未超限零触碰 / 缺失文件 skip');

const l2Dir = join(RUN, 'l2');
mkdirSync(l2Dir, { recursive: true });

await check('L2a 未超限文件：action ok 且 mtime/内容零变更、不生成 .prev', () => {
  const p = join(l2Dir, 'small.log');
  const c = makeContent(4096, 3);
  writeFileSync(p, c);
  const st1 = statSync(p);
  const r = enforceLogCap(p, { maxBytes: MIB, keepTailBytes: 512 });
  assert.deepStrictEqual(r, { action: 'ok', bytes: 4096 }, '返回值形状（ok + bytes）');
  const st2 = statSync(p);
  assert.strictEqual(st2.size, st1.size, 'size 零变更');
  assert.strictEqual(st2.mtimeMs, st1.mtimeMs, 'mtimeMs 零变更（绝不触碰未超限文件）');
  assert.ok(readFileSync(p).equals(c), '内容逐字节零变更');
  assert.ok(!existsSync(`${p}.prev`), '未超限不得生成 .prev');
});

await check('L2b 缺失文件：{ action: skip, reason: missing }', () => {
  const r = enforceLogCap(join(l2Dir, 'missing.log'), { maxBytes: 1000 });
  assert.deepStrictEqual(r, { action: 'skip', reason: 'missing' }, '缺失路径 skip missing');
});

// ---------------- L3 符号链接拒绝截断 / 非普通文件 ----------------

console.log('==> [L3] 安全边界：软链拒截（目标无损）/ 目录 not-regular-file');

const l3Dir = join(RUN, 'l3');
mkdirSync(l3Dir, { recursive: true });

await check('L3a 符号链接拒截：skip symlink 且目标文件字节与 inode 完整无损、零 .prev 生成', () => {
  const target = join(l3Dir, 'symlink-target.bin');
  const tc = makeContent(3 * MIB, 4);
  writeFileSync(target, tc);
  const link = join(l3Dir, 'log-link.log');
  symlinkSync('symlink-target.bin', link);
  const tSt1 = statSync(target);
  const r = enforceLogCap(link, { maxBytes: MIB });
  assert.deepStrictEqual(r, { action: 'skip', reason: 'symlink' }, '软链 skip symlink（绝不跟随、防越界截断）');
  const tSt2 = statSync(target);
  assert.strictEqual(tSt2.size, 3 * MIB, '软链目标未被截断');
  assert.strictEqual(tSt2.ino, tSt1.ino, '软链目标 inode 不变');
  assert.ok(readFileSync(target).equals(tc), '软链目标内容逐字节完整无损');
  assert.ok(!existsSync(`${link}.prev`) && !existsSync(`${target}.prev`), '软链与目标均无 .prev 生成');
});

await check('L3b 目录路径：{ action: skip, reason: not-regular-file }', () => {
  const r = enforceLogCap(l3Dir, { maxBytes: 1 });
  assert.deepStrictEqual(r, { action: 'skip', reason: 'not-regular-file' }, '目录 skip not-regular-file');
  assert.ok(!existsSync(`${l3Dir}.prev`), '目录路径不得生成 .prev');
});

// ---------------- L4 runLogGuard 伪造 homeDir 总巡检 ----------------

console.log('==> [L4] runLogGuard 伪造 homeDir：4 类日志 / .prev·子目录·软链不展开 / env 覆写 / onLog 单行');

await check('L4a 伪造 homeDir 总巡检：4 类日志同轮处理（truncated=3 checked=4 reclaimed 精确）+ .prev/子目录/软链不展开 + onLog 单行逐字节', () => {
  const h1 = join(RUN, 'l4a-home');
  const xsPath = join(h1, '.xsession-errors');
  const svPath = join(h1, 'server.log');
  const corePath = join(h1, '.local', 'state', 'herdr-core', 'default', 'core.log');
  const ovisDir = join(h1, '.local', 'state', 'ovis');
  const aLogPath = join(ovisDir, 'a.log');
  mkdirSync(dirname(corePath), { recursive: true });
  mkdirSync(join(ovisDir, 'sub'), { recursive: true });
  const xs = makeContent(2 * MIB, 11); // 超限（env 覆写 1 MiB 后截断）
  const sv = makeContent(2 * MIB, 22); // 超限（env 覆写 1 MiB 后截断）
  const core = makeContent(4096, 33); // 未超限（herdr 默认 20 MiB → ok，零触碰）
  const alog = makeContent(2 * MIB, 44); // 超限（env 覆写 1 MiB 后截断）
  const prevSeed = makeContent(2 * MIB, 55); // 预置超限 .prev：绝不得入列
  const sublog = makeContent(12345, 66); // 子目录内：不展开
  const linkTarget = makeContent(54321, 77); // 软链目标：不展开且无损
  writeFileSync(xsPath, xs);
  writeFileSync(svPath, sv);
  writeFileSync(corePath, core);
  writeFileSync(aLogPath, alog);
  writeFileSync(join(ovisDir, 'a.log.prev'), prevSeed);
  writeFileSync(join(ovisDir, 'sub', 'x.log'), sublog);
  writeFileSync(join(ovisDir, 'link-target.bin'), linkTarget);
  symlinkSync('link-target.bin', join(ovisDir, 'link.log'));
  const aTail = alog.subarray(alog.length - TAIL);
  const xsTail = xs.subarray(xs.length - TAIL);
  const svTail = sv.subarray(sv.length - TAIL);

  const logs = [];
  const rr = runLogGuard({
    homeDir: h1,
    serverLogPath: svPath,
    env: { CODINGHUB_XSESSION_LOG_MAX_MB: '1', CODINGHUB_SERVER_LOG_MAX_MB: '1', CODINGHUB_OVIS_LOG_MAX_MB: '1' },
    onLog: (m) => logs.push(String(m)),
  });

  const reclaimedPerFile = 2 * MIB - TAIL;
  assert.strictEqual(rr.checked, 4, 'checked 恰为 4 个候选（.prev/子目录/软链/非 .log 不入列）');
  assert.strictEqual(rr.truncated, 3, 'truncated === 3（xsession/server/ovis a.log）');
  assert.strictEqual(rr.reclaimedBytes, 3 * reclaimedPerFile, `reclaimedBytes 精确 = 3×(${2 * MIB}-${TAIL})`);
  assert.deepStrictEqual(
    rr.details.map((d) => String(d.path)).sort(),
    [xsPath, svPath, corePath, aLogPath].map(String).sort(),
    'details 路径集合恰为 4 候选（a.log.prev / sub/x.log / link.log 绝不入列）',
  );
  const byPath = new Map(rr.details.map((d) => [String(d.path), d]));
  assert.deepStrictEqual(byPath.get(xsPath), { path: xsPath, action: 'truncated', bytes: 2 * MIB, tailBytes: TAIL }, 'xsession-errors 明细');
  assert.deepStrictEqual(byPath.get(svPath), { path: svPath, action: 'truncated', bytes: 2 * MIB, tailBytes: TAIL }, 'server.log 明细');
  assert.deepStrictEqual(byPath.get(aLogPath), { path: aLogPath, action: 'truncated', bytes: 2 * MIB, tailBytes: TAIL }, 'ovis/a.log 明细');
  assert.deepStrictEqual(byPath.get(corePath), { path: corePath, action: 'ok', bytes: 4096 }, '未超限 core.log 零触碰（ok）');
  for (const d of rr.details) assert.ok(d.action !== 'error', `巡检零 error 条目：${d.path}`);
  assert.deepStrictEqual(logs, [`[log-guard] truncated=3 reclaimed=${3 * reclaimedPerFile}B`], 'onLog 恰一次且单行格式逐字节精确');

  // 磁盘后置态
  assert.strictEqual(statSync(xsPath).size, 0, '.xsession-errors 原地清零');
  const xsPrev = statSync(`${xsPath}.prev`);
  assert.strictEqual(xsPrev.mode & 0o777, 0o600, '.xsession-errors.prev 0600');
  assert.strictEqual(xsPrev.size, TAIL, '.xsession-errors.prev 精确保留尾 256 KiB');
  assert.ok(readFileSync(`${xsPath}.prev`).equals(xsTail), '.xsession-errors.prev 内容=原尾部');
  assert.strictEqual(statSync(svPath).size, 0, 'server.log 原地清零');
  assert.ok(readFileSync(`${svPath}.prev`).equals(svTail), 'server.log.prev 内容=原尾部');
  assert.ok(readFileSync(corePath).equals(core), '未超限 core.log 内容零变更');
  assert.ok(!existsSync(`${corePath}.prev`), '未超限 core.log 不生成 .prev');
  assert.strictEqual(statSync(aLogPath).size, 0, 'ovis/a.log 原地清零');
  const aPrevSt = statSync(`${aLogPath}.prev`);
  assert.strictEqual(aPrevSt.size, TAIL, 'a.log.prev 被截断轮换覆盖为 a.log 尾部 256 KiB（预置超限旧 prev 被原子替换）');
  assert.strictEqual(aPrevSt.mode & 0o777, 0o600, '轮换后 a.log.prev 0600');
  assert.ok(readFileSync(`${aLogPath}.prev`).equals(aTail), 'a.log.prev 内容=原 a.log 尾部（非预置旧内容）');
  assert.ok(!existsSync(`${aLogPath}.prev.prev`), '预置超限 a.log.prev 绝不被作为候选处理（零 .prev.prev）');
  assert.ok(readFileSync(join(ovisDir, 'sub', 'x.log')).equals(sublog), '子目录 x.log 不展开、内容零变更');
  assert.ok(readFileSync(join(ovisDir, 'link-target.bin')).equals(linkTarget), '软链目标 link-target.bin 完整无损');
  assert.ok(!existsSync(join(ovisDir, 'link.log.prev')), '软链 link.log 不展开、零 .prev 生成');
  assert.ok(!walkFiles(h1).some((p) => basename(p).includes('.prev.tmp-')), '伪造 home 下无 .prev.tmp-* 残留');
});

await check('L4b env 覆写双向：正值生效截 2 MiB xsession（默认 50 MiB 本不截）+ 非法值 abc 回落 20 MiB 不截 2 MiB server.log', () => {
  const h2 = join(RUN, 'l4b-home');
  const corePath = join(h2, '.local', 'state', 'herdr-core', 'default', 'core.log');
  mkdirSync(dirname(corePath), { recursive: true });
  const xsPath = join(h2, '.xsession-errors');
  const svPath = join(h2, 'server.log');
  writeFileSync(xsPath, makeContent(2 * MIB, 88));
  writeFileSync(svPath, makeContent(2 * MIB, 99));
  const core2 = makeContent(2048, 8);
  writeFileSync(corePath, core2); // 未超限（herdr 默认 20 MiB → ok）
  const logs2 = [];
  const rr2 = runLogGuard({
    homeDir: h2,
    serverLogPath: svPath,
    env: { CODINGHUB_XSESSION_LOG_MAX_MB: '1', CODINGHUB_SERVER_LOG_MAX_MB: 'abc' },
    onLog: (m) => logs2.push(String(m)),
  });
  assert.strictEqual(rr2.checked, 3, 'checked === 3（xsession/server/core 三候选）');
  assert.strictEqual(rr2.truncated, 1, '正值覆写生效：2 MiB xsession 被 1 MiB 上限截断');
  assert.strictEqual(rr2.reclaimedBytes, 2 * MIB - TAIL, 'reclaimedBytes 精确');
  const byPath2 = new Map(rr2.details.map((d) => [String(d.path), d]));
  assert.strictEqual(byPath2.get(xsPath)?.action, 'truncated', 'xsession 明细 truncated（覆写 1 MiB 生效）');
  assert.strictEqual(byPath2.get(svPath)?.action, 'ok', '非法覆写 abc 回落默认 20 MiB → 2 MiB server.log ok 不截');
  assert.deepStrictEqual(byPath2.get(corePath), { path: corePath, action: 'ok', bytes: 2048 }, '未超限 core.log ok（默认上限路径）');
  assert.deepStrictEqual(logs2, [`[log-guard] truncated=1 reclaimed=${2 * MIB - TAIL}B`], 'onLog 单行精确');
  assert.ok(existsSync(`${xsPath}.prev`), '被截文件生成 .prev');
  assert.ok(!existsSync(`${svPath}.prev`), '未截文件零 .prev');
  assert.ok(readFileSync(corePath).equals(core2), '未超限 core.log 内容零变更');
});

await check('L4c buildDefaultLogRules 形状：4 规则顺序与上限 / serverLogPath null 省略 server-log / parsePositiveMb 各例 / DEFAULT_TAIL_BYTES', () => {
  const hc = join(RUN, 'l4c-home');
  mkdirSync(hc, { recursive: true });
  const sp = join(hc, 'server.log');
  const rules = buildDefaultLogRules({ homeDir: hc, serverLogPath: sp, env: {} });
  assert.deepStrictEqual(rules.map((r) => r.label), ['xsession-errors', 'server-log', 'herdr-core', 'ovis'], '4 规则顺序');
  assert.deepStrictEqual(rules.map((r) => r.maxBytes), [50 * MIB, 20 * MIB, 20 * MIB, 20 * MIB], '默认上限 50/20/20/20 MiB');
  assert.strictEqual(rules[0].path, join(hc, '.xsession-errors'), 'xsession 规则路径');
  assert.strictEqual(rules[1].path, sp, 'server-log 规则路径=注入的 serverLogPath');
  assert.strictEqual(rules[2].path, join(hc, '.local', 'state', 'herdr-core', 'default', 'core.log'), 'herdr-core 规则路径');
  assert.strictEqual(rules[3].dir, join(hc, '.local', 'state', 'ovis'), 'ovis 为目录规则');
  const rulesNull = buildDefaultLogRules({ homeDir: hc, serverLogPath: null, env: {} });
  assert.deepStrictEqual(rulesNull.map((r) => r.label), ['xsession-errors', 'herdr-core', 'ovis'], 'serverLogPath null 时省略 server-log 规则');
  assert.strictEqual(DEFAULT_TAIL_BYTES, 262144, 'DEFAULT_TAIL_BYTES === 256 KiB');
  assert.strictEqual(parsePositiveMb('2.5', 50), 2621440, '正小数按 MB 向下取整换算字节');
  for (const v of ['0', '-1', 'x', undefined]) {
    assert.strictEqual(parsePositiveMb(v, 20), 20 * MIB, `非法值 ${String(v)} 回落默认 20 MiB`);
  }
});

await check('L4d 零截断：onLog 零调用 + checked 全 ok + ovis 目录缺失记 dir-missing', () => {
  const h3 = join(RUN, 'l4d-home');
  const corePath = join(h3, '.local', 'state', 'herdr-core', 'default', 'core.log');
  mkdirSync(dirname(corePath), { recursive: true });
  writeFileSync(join(h3, '.xsession-errors'), makeContent(1024, 5));
  writeFileSync(corePath, makeContent(2048, 6));
  const svPath = join(h3, 'server.log');
  writeFileSync(svPath, makeContent(2048, 7));
  const logs3 = [];
  const rr3 = runLogGuard({ homeDir: h3, serverLogPath: svPath, env: {}, onLog: (m) => logs3.push(String(m)) });
  assert.strictEqual(rr3.checked, 3, 'checked === 3');
  assert.strictEqual(rr3.truncated, 0, '零截断');
  assert.strictEqual(rr3.reclaimedBytes, 0, '零回收');
  assert.deepStrictEqual(logs3, [], '零截断时 onLog 绝不被调用');
  const miss = rr3.details.find((d) => String(d.path) === join(h3, '.local', 'state', 'ovis'));
  assert.ok(miss, 'details 应含 ovis 目录条目');
  assert.strictEqual(miss.action, 'skip', 'ovis 缺失目录 skip');
  assert.strictEqual(miss.reason, 'dir-missing', '缺失原因为 dir-missing');
  assert.ok(!existsSync(`${join(h3, '.xsession-errors')}.prev`), '零截断零 .prev 生成');
});

// ---------------- L5 server.mjs 接线静态检查 + node --check + 隐私红线 ----------------

console.log('==> [L5] server.mjs 接线静态检查 / node --check / 隐私红线自检');

const serverSrc = readFileSync(SERVER_MJS, 'utf8');
const guardSrc = readFileSync(LOG_GUARD_MJS, 'utf8');

await check('L5a server.mjs 接线：import 行 / SERVER_LOG_PATH 字面量 / runLogGuardSafe 定义于 setupWatchdogScheduler 体内且启动+定时调用 ≥2 / NO_LISTEN 守卫 / 容错 try / 接线先于 listen', () => {
  assert.ok(serverSrc.includes("import { runLogGuard } from './log-guard.mjs';"), 'log-guard import 行存在');
  assert.ok(serverSrc.includes("const SERVER_LOG_PATH = join(HERE, '..', 'logs', 'server.log');"), 'SERVER_LOG_PATH 字面量存在');
  const schedIdx = serverSrc.indexOf('function setupWatchdogScheduler()');
  assert.ok(schedIdx > 0, 'setupWatchdogScheduler 函数存在');
  const defIdx = serverSrc.indexOf('const runLogGuardSafe = () => {');
  assert.ok(defIdx > schedIdx, 'runLogGuardSafe 定义在 setupWatchdogScheduler 函数体内');
  const calls = [...serverSrc.matchAll(/runLogGuardSafe\(\);/g)].map((m) => m.index);
  assert.ok(calls.length >= 2, `runLogGuardSafe() 调用 ≥2（实得 ${calls.length}：启动 + 每 5 分钟定时）`);
  for (const i of calls) assert.ok(i > defIdx, 'runLogGuardSafe 调用位于定义之后');
  const ivIdx = serverSrc.indexOf('setInterval(');
  assert.ok(calls[0] < ivIdx, '启动巡检调用先于 setInterval 定时巡检');
  assert.ok(calls[calls.length - 1] > ivIdx, 'setInterval 回调内再调 runLogGuardSafe');
  assert.ok(serverSrc.includes('process.env.CODINGHUB_NO_LISTEN ?? process.env.MULTI_CLI_NO_LISTEN'), 'NO_LISTEN 测试态守卫存在（零触碰真实日志）');
  assert.ok(serverSrc.includes('try { runLogGuard({ serverLogPath: SERVER_LOG_PATH }); } catch'), 'runLogGuard 经容错 try 包裹（绝不影响服务/看门狗）');
  const invokeIdx = serverSrc.indexOf('setupWatchdogScheduler();');
  const listenIdx = serverSrc.indexOf('server.listen(');
  assert.ok(invokeIdx > 0 && listenIdx > invokeIdx, '接线（启动巡检）先于 server.listen（启动监听前巡检）');
});

await check('L5b node --check 语法检查：log-guard.mjs 与 server.mjs 退出码均为 0', () => {
  for (const p of [LOG_GUARD_MJS, SERVER_MJS]) {
    const res = spawnSync(process.execPath, ['--check', p], { encoding: 'utf8' });
    assert.strictEqual(res.status, 0, `node --check ${basename(p)} 退出码 0（stderr: ${res.stderr?.trim()}）`);
  }
});

await check('L5c 隐私红线自检：log-guard.mjs / server.mjs 全文 / 本测试源码 零绝对家目录硬编码', () => {
  const needle = `/home/${'alex'}`; // 运行时拼 needle，避免本文件自身字面出现该绝对路径
  assert.ok(!guardSrc.includes(needle), 'log-guard.mjs 零绝对家目录硬编码');
  assert.ok(!serverSrc.includes(needle), 'server.mjs 全文零绝对家目录硬编码');
  const self = readFileSync(fileURLToPath(import.meta.url), 'utf8');
  assert.ok(!self.includes(needle), '本测试源码零绝对家目录硬编码（一律 mkdtemp + HOME 注入）');
});

// ---------------- 收尾：汇总横幅 + fs.rmSync 清理临时目录 ----------------

const total = passed + failures.length;
console.log('');
console.log(`SUMMARY passed=${passed} failed=${failures.length} total=${total}`);
if (failures.length > 0) {
  console.log(`STAGE_047_TESTS_FAILED：失败 ${failures.length} / 共 ${total}`);
  for (const f of failures) console.log(`  ✗ ${f}`);
  try { rmSync(RUN, { recursive: true, force: true }); } catch { console.log(`（失败现场保留：${RUN}）`); }
  process.exit(1);
}
try {
  rmSync(RUN, { recursive: true, force: true });
} catch {
  console.log(`（提示：运行目录清理失败，保留现场：${RUN}）`);
}
console.log(`✓ STAGE_047_TESTS_ALL_GREEN：共 ${total} 项全部通过（隔离目录 ${RUN} 已清理）`);
