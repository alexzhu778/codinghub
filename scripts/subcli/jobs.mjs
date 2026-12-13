// Stage 083 S5 (D6): 任务登记目录、.lock/ 互斥、meta.json 原子读写、wait.lock 与私有 tmux 原语
// Stage 085 S2 (D4/D5): 统一 tmux 命名（session `subcli` + `<项目名>/<父级名字>` window）、pane 级定位、
//                        pane 尺寸防 `no space` 与 subcli 环境隔离白名单
// Stage 134 S1a (T559): tmux 原语已迁入 subcli/backends/tmux.mjs（双终端后端），本文件保留全部旧导出名
//                        转发至 tmux 后端，老调用点与老任务 meta 行为零变化。

import { randomBytes } from 'node:crypto';
import {
  existsSync,
  mkdirSync,
  readdirSync,
  readFileSync,
  renameSync,
  rmSync,
  statSync,
  unlinkSync,
  writeFileSync,
} from 'node:fs';
import { dirname, join, resolve } from 'node:path';
import { isPidAlive } from '../engines.mjs';

export const JOB_ID_RE = /^[a-z][a-z0-9_-]{0,31}-\d{8}-\d{6}-[0-9a-f]{4}$/;

const SLEEP_CELL = new Int32Array(new SharedArrayBuffer(4));
function sleepSyncMs(ms) {
  if (ms > 0) Atomics.wait(SLEEP_CELL, 0, 0, ms);
}

export function isValidJobId(jobId) {
  return typeof jobId === 'string' && JOB_ID_RE.test(jobId);
}

export function jobsRootDir(projectRoot) {
  return join(resolve(projectRoot), 'work', 'subcli', 'jobs');
}

export function jobDirFor(projectRoot, jobId) {
  return join(jobsRootDir(projectRoot), jobId);
}

export function jobPaths(projectRoot, jobId) {
  const dir = jobDirFor(projectRoot, jobId);
  return {
    dir,
    task: join(dir, 'task.md'),
    meta: join(dir, 'meta.json'),
    paneLog: join(dir, 'pane.log'),
    verifyLog: join(dir, 'verify.log'),
    result: join(dir, 'result.md'),
    card: join(dir, 'card.md'),
    sessionDir: join(dir, 'session'),
    lockDir: join(dir, '.lock'),
    waitLock: join(dir, 'wait.lock'),
    eventsFile: (attempt) => join(dir, `events-${attempt}.jsonl`),
    stderrFile: (attempt) => join(dir, `stderr-${attempt}.log`),
  };
}

function formatTimestampCompact(date = new Date()) {
  const pad2 = (n) => String(n).padStart(2, '0');
  const yyyy = date.getFullYear();
  const mm = pad2(date.getMonth() + 1);
  const dd = pad2(date.getDate());
  const hh = pad2(date.getHours());
  const mi = pad2(date.getMinutes());
  const ss = pad2(date.getSeconds());
  return `${yyyy}${mm}${dd}-${hh}${mi}${ss}`;
}

export function generateJobId(projectRoot, subcliName, now = new Date()) {
  const stamp = formatTimestampCompact(now);
  for (let i = 0; i < 32; i += 1) {
    const hex = randomBytes(2).toString('hex');
    const candidate = `${subcliName}-${stamp}-${hex}`;
    if (!JOB_ID_RE.test(candidate)) {
      throw new Error(`生成的任务号不符合规范: ${candidate}`);
    }
    if (!existsSync(jobDirFor(projectRoot, candidate))) {
      return candidate;
    }
  }
  throw new Error(`无法生成唯一任务号（目录碰撞次数过多）: ${subcliName}`);
}

export function writeFileAtomic(targetPath, content, encoding = 'utf8') {
  const dir = dirname(targetPath);
  mkdirSync(dir, { recursive: true });
  const tmp = join(
    dir,
    `.tmp-${process.pid}-${Date.now()}-${Math.random().toString(16).slice(2)}`,
  );
  writeFileSync(tmp, content, encoding);
  try {
    renameSync(tmp, targetPath);
  } catch (err) {
    try { unlinkSync(tmp); } catch { /* ignore */ }
    throw err;
  }
}

function tryRecoverStaleLock(lockDir, staleAfterMs = 5000) {
  try {
    const st = statSync(lockDir);
    if (Date.now() - st.mtimeMs < staleAfterMs) return false;
    const ownerPath = join(lockDir, 'owner.json');
    if (existsSync(ownerPath)) {
      try {
        const owner = JSON.parse(readFileSync(ownerPath, 'utf8'));
        if (owner?.pid && isPidAlive(owner.pid)) return false;
      } catch {
        // owner.json 损坏且超时，视作孤儿锁清理
      }
    }
    rmSync(lockDir, { recursive: true, force: true });
    return true;
  } catch {
    return false;
  }
}

/**
 * 基于 mkdir 的原子互斥锁（同步可重入保护：不同进程/同进程串行化读改写 meta.json 与 wait.lock）。
 */
export function withJobLock(jobDir, fn, { timeoutMs = 15_000, pollMs = 10 } = {}) {
  const lockDir = join(jobDir, '.lock');
  const deadline = Date.now() + Math.max(100, Number(timeoutMs) || 15_000);
  let acquired = false;

  while (!acquired) {
    try {
      mkdirSync(lockDir);
      acquired = true;
      try {
        writeFileSync(
          join(lockDir, 'owner.json'),
          JSON.stringify({ pid: process.pid, at: Date.now() }),
          'utf8',
        );
      } catch {
        // ignore owner write failure
      }
    } catch (err) {
      if (err?.code === 'ENOENT') {
        mkdirSync(jobDir, { recursive: true });
        continue;
      }
      if (err?.code !== 'EEXIST') throw err;
      if (Date.now() >= deadline) {
        if (!tryRecoverStaleLock(lockDir, 2000)) {
          throw new Error(`获取任务锁超时: ${lockDir}`);
        }
        continue;
      }
      tryRecoverStaleLock(lockDir, 5000);
      sleepSyncMs(pollMs);
    }
  }

  try {
    return fn();
  } finally {
    try {
      rmSync(lockDir, { recursive: true, force: true });
    } catch {
      // ignore unlock cleanup
    }
  }
}

export function readJobMeta(jobDir) {
  const metaPath = join(jobDir, 'meta.json');
  if (!existsSync(metaPath)) return null;
  return JSON.parse(readFileSync(metaPath, 'utf8'));
}

export function writeJobMeta(jobDir, meta) {
  const metaPath = join(jobDir, 'meta.json');
  writeFileAtomic(metaPath, `${JSON.stringify(meta, null, 2)}\n`, 'utf8');
  return meta;
}

export function updateJobMetaLocked(jobDir, updater) {
  return withJobLock(jobDir, () => {
    const cur = readJobMeta(jobDir);
    if (!cur) throw new Error(`任务元信息不存在: ${join(jobDir, 'meta.json')}`);
    const next = typeof updater === 'function'
      ? updater(cur)
      : { ...cur, ...updater };
    writeJobMeta(jobDir, next);
    return next;
  });
}

export function initJobDirectory(projectRoot, meta, rawTaskMarkdown) {
  const p = jobPaths(projectRoot, meta.job);
  mkdirSync(p.dir, { recursive: true });
  mkdirSync(p.sessionDir, { recursive: true });
  writeFileAtomic(p.task, String(rawTaskMarkdown ?? ''), 'utf8');
  writeJobMeta(p.dir, meta);
  return p;
}

export function listAllJobMetas(projectRoot) {
  const root = jobsRootDir(projectRoot);
  if (!existsSync(root)) return [];
  const out = [];
  for (const ent of readdirSync(root, { withFileTypes: true })) {
    if (!ent.isDirectory()) continue;
    const jobDir = join(root, ent.name);
    const metaPath = join(jobDir, 'meta.json');
    if (!existsSync(metaPath)) continue;
    try {
      const meta = JSON.parse(readFileSync(metaPath, 'utf8'));
      if (meta && typeof meta === 'object') {
        out.push({ ...meta, job: meta.job || ent.name, jobDir });
      }
    } catch {
      // 跳过损坏 meta
    }
  }
  out.sort((a, b) => String(b.createdAt || '').localeCompare(String(a.createdAt || '')));
  return out;
}

export function writeWaitLock(jobDir, pid = process.pid) {
  const path = join(jobDir, 'wait.lock');
  writeFileAtomic(path, `${JSON.stringify({ pid, createdAt: Date.now() })}\n`, 'utf8');
}

export function readWaitLock(jobDir) {
  const path = join(jobDir, 'wait.lock');
  if (!existsSync(path)) return null;
  try {
    const parsed = JSON.parse(readFileSync(path, 'utf8'));
    if (parsed && Number.isInteger(parsed.pid) && parsed.pid > 0) return parsed;
  } catch {
    // ignore corrupt wait.lock
  }
  return null;
}

export function removeWaitLock(jobDir) {
  const path = join(jobDir, 'wait.lock');
  try {
    unlinkSync(path);
  } catch (err) {
    if (err?.code !== 'ENOENT') throw err;
  }
}

// ---------- Stage 134 S1a：tmux 原语转发（实现已迁入 backends/tmux.mjs，导出名不变） ----------

export {
  SUBCLI_TMUX_SESSION,
  PANE_WIDTH,
  PANE_HEIGHT,
  windowHeight,
  tmuxSessionName,
  tmuxWindowName,
  resolveSubcliJobsHostHome,
  collectTmuxForwardEnv,
  tmuxHasSession,
  tmuxListPanes,
  tmuxListWindowsDetailed,
  tmuxListWindows,
  tmuxWindowInfo,
  tmuxWindowAlive,
  tmuxKillWindow,
  resolveJobTmuxMeta,
  isNativeCopyJob,
  tmuxPaneInfoForMeta,
  tmuxJobAlive,
  tmuxKillJobPane,
  tmuxStartJobWindow,
} from './backends/tmux.mjs';
