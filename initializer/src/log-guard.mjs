// 常驻日志容量守卫（阶段 047 · I-063）：对已知易写爆磁盘的日志执行「保留尾 N 字节到 .prev + 原地 truncate(0)」。
// 硬约束：
//   - 零外部依赖（仅 node:fs / node:os / node:path），供 server.mjs 常驻进程与测试直接引用；
//   - 绝不跟随符号链接、绝不触碰非普通文件（lstat 判定，防越界截断）；
//   - 截断只用 openSync('r') + readSync 读末尾 keepTailBytes 字节（严禁 readFileSync 整读防 OOM）；
//   - truncateSync(path, 0) 保持原 inode 不变：正在 O_APPEND 续写的进程无感，磁盘块立刻释放。

import {
  lstatSync,
  openSync,
  readSync,
  closeSync,
  writeFileSync,
  chmodSync,
  renameSync,
  truncateSync,
  readdirSync,
} from 'node:fs';
import { homedir } from 'node:os';
import { join } from 'node:path';

export const DEFAULT_TAIL_BYTES = 256 * 1024;

/** 环境变量覆写上限：Number 为有限正数时按 MB 换算为字节（向下取整），否则回落默认 MB。 */
export function parsePositiveMb(envVal, fallbackMb) {
  const n = Number(envVal);
  if (Number.isFinite(n) && n > 0) return Math.floor(n * 1024 * 1024);
  return Math.floor(fallbackMb * 1024 * 1024);
}

/** 4 类默认规则（环境变量覆写上限，正数 MB 生效，非法值回落默认）：
 *  ~/.xsession-errors（50 MiB）· server.log（20 MiB，serverLogPath 为 null 时省略该规则）
 *  · ~/.local/state/herdr-core/default/core.log（20 MiB）· ~/.local/state/ovis/*.log（目录规则，单文件 20 MiB）。 */
export function buildDefaultLogRules({ homeDir = homedir(), serverLogPath = null, env = process.env } = {}) {
  const rules = [
    { label: 'xsession-errors', path: join(homeDir, '.xsession-errors'), maxBytes: parsePositiveMb(env.CODINGHUB_XSESSION_LOG_MAX_MB, 50) },
  ];
  if (serverLogPath) {
    rules.push({ label: 'server-log', path: serverLogPath, maxBytes: parsePositiveMb(env.CODINGHUB_SERVER_LOG_MAX_MB, 20) });
  }
  rules.push(
    { label: 'herdr-core', path: join(homeDir, '.local', 'state', 'herdr-core', 'default', 'core.log'), maxBytes: parsePositiveMb(env.CODINGHUB_HERDR_LOG_MAX_MB, 20) },
    { label: 'ovis', dir: join(homeDir, '.local', 'state', 'ovis'), glob: '*.log', maxBytes: parsePositiveMb(env.CODINGHUB_OVIS_LOG_MAX_MB, 20) },
  );
  return rules;
}

/** 单文件容量执行：
 *  - 不存在 / 符号链接 / 非普通文件 → { action: 'skip', reason }（绝不跟随软链）；
 *  - size <= maxBytes → { action: 'ok', bytes }（不修改文件）；
 *  - 超限：读末尾 min(size, keepTailBytes) 字节 → tmp(0600) + rename 原子写 `${filePath}.prev`（覆盖旧 .prev）
 *    → truncateSync(filePath, 0) 同 inode 清零 → { action: 'truncated', bytes, tailBytes }。
 *  任何异常向上抛，由 runLogGuard 逐文件捕获。 */
export function enforceLogCap(filePath, { maxBytes, keepTailBytes = DEFAULT_TAIL_BYTES } = {}) {
  let stats;
  try {
    stats = lstatSync(filePath);
  } catch (e) {
    if (e?.code === 'ENOENT') return { action: 'skip', reason: 'missing' };
    throw e;
  }
  if (stats.isSymbolicLink()) return { action: 'skip', reason: 'symlink' };
  if (!stats.isFile()) return { action: 'skip', reason: 'not-regular-file' };
  if (stats.size <= maxBytes) return { action: 'ok', bytes: stats.size };

  const tail = Math.min(keepTailBytes, stats.size);
  const buf = Buffer.alloc(tail);
  const fd = openSync(filePath, 'r');
  let tailRead;
  try {
    tailRead = readSync(fd, buf, 0, tail, stats.size - tail);
  } finally {
    closeSync(fd);
  }
  const tmpPath = `${filePath}.prev.tmp-${process.pid}`;
  writeFileSync(tmpPath, buf.subarray(0, tailRead), { mode: 0o600 });
  chmodSync(tmpPath, 0o600); // 保险：umask 等意外场景下仍确保 0600
  renameSync(tmpPath, `${filePath}.prev`);
  truncateSync(filePath, 0);
  return { action: 'truncated', bytes: stats.size, tailBytes: tail };
}

/** 汇总巡检：目录规则用 readdirSync 展开（仅普通 .log 文件，跳过 .prev / 子目录 / 软链），
 *  逐文件容错执行 enforceLogCap（单文件异常记 details，绝不抛出），
 *  返回 { checked, truncated, reclaimedBytes, details }；有截断时经 onLog（默认 console.log）输出单行摘要。 */
export function runLogGuard({ homeDir, serverLogPath, rules, env, onLog } = {}) {
  const effectiveRules = rules ?? buildDefaultLogRules({ homeDir, serverLogPath, env });
  let checked = 0;
  let truncated = 0;
  let reclaimedBytes = 0;
  const details = [];
  const capOne = (path, maxBytes) => {
    checked += 1;
    try {
      const r = enforceLogCap(path, { maxBytes });
      details.push({ path, ...r });
      if (r.action === 'truncated') {
        truncated += 1;
        reclaimedBytes += r.bytes - r.tailBytes;
      }
    } catch (e) {
      details.push({ path, action: 'error', error: String(e?.message ?? e) });
    }
  };
  for (const rule of effectiveRules) {
    if (rule.dir) {
      let entries;
      try {
        entries = readdirSync(rule.dir, { withFileTypes: true });
      } catch (e) {
        details.push({
          path: rule.dir,
          action: 'skip',
          reason: e?.code === 'ENOENT' ? 'dir-missing' : 'dir-unreadable',
          error: String(e?.message ?? e),
        });
        continue;
      }
      for (const entry of entries) {
        if (!entry.isFile()) continue; // 跳过子目录与软链（dirent 类型即 lstat 语义）
        if (!entry.name.endsWith('.log') || entry.name.endsWith('.prev')) continue;
        capOne(join(rule.dir, entry.name), rule.maxBytes);
      }
    } else if (rule.path) {
      capOne(rule.path, rule.maxBytes);
    }
  }
  if (truncated > 0) {
    try {
      (onLog ?? console.log)(`[log-guard] truncated=${truncated} reclaimed=${reclaimedBytes}B`);
    } catch { /* ignore */ }
  }
  return { checked, truncated, reclaimedBytes, details };
}
