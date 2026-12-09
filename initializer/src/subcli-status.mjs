// 阶段 117（D-056 · #4）：Subcli 任务与 Worktree 状态、端口及磁盘占用纯异步巡检器。
// 红线：仅使用异步 fs/promises 与异步 execFile（零同步子进程 API），绝不静态导入 scripts/subcli/*。

import { lstat, readdir, readFile } from 'node:fs/promises';
import { join } from 'node:path';
import { execFile } from 'node:child_process';
import { promisify } from 'node:util';

const execFileAsync = promisify(execFile);

const DEFAULT_MAX_ENTRIES = 50_000;
const DEFAULT_MAX_DURATION_MS = 1_500;
const DEFAULT_YIELD_EVERY = 256;
const LIVE_DIFF_TIMEOUT_MS = 3_000;
const LIVE_DIFF_MAX_BUFFER = 512 * 1024;
const FINISHED_WRITE_STATUSES = new Set(['merged', 'discarded', 'rolled_back']);

const yieldEventLoop = () => new Promise((resolve) => setImmediate(resolve));

/**
 * 纯异步递归统计目录真实文件字节数：
 * - 严格跳过符号链接（防 node_modules 等软链死循环或重复计费）；
 * - 每批让出事件循环并施加节点数与耗时预算，避免触发事件循环卡顿告警；
 * - 目标缺失或不可读时静默返回 0。
 */
export async function dirSizeBytesAsync(dirPath, opts = {}) {
  if (!dirPath || typeof dirPath !== 'string') return 0;
  const maxEntries = Number.isInteger(opts.maxEntries) && opts.maxEntries > 0 ? opts.maxEntries : DEFAULT_MAX_ENTRIES;
  const maxDurationMs = Number.isFinite(opts.maxDurationMs) && opts.maxDurationMs > 0 ? opts.maxDurationMs : DEFAULT_MAX_DURATION_MS;
  const yieldEvery = Number.isInteger(opts.yieldEvery) && opts.yieldEvery > 0 ? opts.yieldEvery : DEFAULT_YIELD_EVERY;

  let rootStat;
  try {
    rootStat = await lstat(dirPath);
  } catch {
    return 0;
  }
  if (rootStat.isSymbolicLink()) return 0;
  if (rootStat.isFile()) return Number(rootStat.size) || 0;
  if (!rootStat.isDirectory()) return 0;

  let totalBytes = 0;
  let processed = 0;
  const startedAt = Date.now();
  const stack = [dirPath];

  while (stack.length > 0) {
    if (processed >= maxEntries || (Date.now() - startedAt) >= maxDurationMs) break;
    const current = stack.pop();
    let entries;
    try {
      entries = await readdir(current, { withFileTypes: true });
    } catch {
      continue;
    }
    for (const entry of entries) {
      processed += 1;
      if (processed % yieldEvery === 0) {
        await yieldEventLoop();
        if (processed >= maxEntries || (Date.now() - startedAt) >= maxDurationMs) break;
      }
      if (entry.isSymbolicLink()) continue;
      const full = join(current, entry.name);
      if (entry.isDirectory()) {
        stack.push(full);
      } else if (entry.isFile()) {
        try {
          const st = await lstat(full);
          if (!st.isSymbolicLink() && st.isFile()) {
            totalBytes += Number(st.size) || 0;
          }
        } catch {
          // 文件在扫描期被移除或无权限：跳过
        }
      }
    }
  }
  return totalBytes;
}

async function readJsonSafe(filePath) {
  try {
    const raw = await readFile(filePath, 'utf8');
    const parsed = JSON.parse(raw);
    return parsed && typeof parsed === 'object' && !Array.isArray(parsed) ? parsed : null;
  } catch {
    return null;
  }
}

async function collectLiveDiffStat(wtDir, baseSha) {
  const ref = typeof baseSha === 'string' && baseSha.trim() ? baseSha.trim() : 'HEAD';
  try {
    const { stdout } = await execFileAsync('git', ['-C', wtDir, 'diff', '--stat', ref], {
      timeout: LIVE_DIFF_TIMEOUT_MS,
      maxBuffer: LIVE_DIFF_MAX_BUFFER,
    });
    return String(stdout || '').trim();
  } catch {
    return '';
  }
}

function compareCreatedDesc(a, b) {
  const ta = Date.parse(a.createdAt || '') || 0;
  const tb = Date.parse(b.createdAt || '') || 0;
  if (tb !== ta) return tb - ta;
  return String(b.job || '').localeCompare(String(a.job || ''));
}

/**
 * 扫描项目 `<projectRoot>/work/subcli/{jobs,worktrees,cargo-target}`，返回结构化状态与空间快照。
 */
export async function inspectSubcliWorktrees(projectRoot, { includeLiveDiff = true, maxDiffJobs = 12 } = {}) {
  const root = String(projectRoot || '');
  const subcliRoot = join(root, 'work', 'subcli');
  const jobsRoot = join(subcliRoot, 'jobs');
  const worktreesRoot = join(subcliRoot, 'worktrees');
  const cargoTargetDir = join(subcliRoot, 'cargo-target');

  // 1. 扫描一级 worktrees/* 目录并计算体积与 mtime
  const worktreeMap = new Map();
  try {
    const wtEntries = await readdir(worktreesRoot, { withFileTypes: true });
    for (const entry of wtEntries) {
      if (entry.isSymbolicLink() || !entry.isDirectory()) continue;
      const wtPath = join(worktreesRoot, entry.name);
      let mtime = '';
      try {
        const st = await lstat(wtPath);
        if (st.isSymbolicLink() || !st.isDirectory()) continue;
        mtime = st.mtime instanceof Date ? st.mtime.toISOString() : '';
      } catch {
        continue;
      }
      const bytes = await dirSizeBytesAsync(wtPath);
      worktreeMap.set(entry.name, { name: entry.name, path: wtPath, bytes, mtime });
    }
  } catch {
    // work/subcli/worktrees 不存在或不可读：保持空映射
  }

  // 2. 扫描 jobs/*/meta.json
  const jobRecords = [];
  const knownJobKeys = new Set();
  try {
    const jobEntries = await readdir(jobsRoot, { withFileTypes: true });
    for (const entry of jobEntries) {
      if (entry.isSymbolicLink() || !entry.isDirectory()) continue;
      const meta = await readJsonSafe(join(jobsRoot, entry.name, 'meta.json'));
      if (!meta) continue;
      const jobId = typeof meta.job === 'string' && meta.job.trim()
        ? meta.job.trim()
        : (typeof meta.id === 'string' && meta.id.trim() ? meta.id.trim() : entry.name);
      knownJobKeys.add(entry.name);
      knownJobKeys.add(jobId);

      const wtInfo = worktreeMap.get(jobId) || worktreeMap.get(entry.name) || null;
      const worktreeExists = Boolean(wtInfo);
      const worktreeBytes = wtInfo ? wtInfo.bytes : 0;
      const role = typeof meta.role === 'string' ? meta.role : '';
      const status = typeof meta.status === 'string' ? meta.status : '';
      const isProtected = status === 'running'
        || (role === 'write' && worktreeExists && !FINISHED_WRITE_STATUSES.has(status));

      jobRecords.push({
        baseSha: typeof meta.baseSha === 'string' ? meta.baseSha : '',
        wtPath: wtInfo ? wtInfo.path : '',
        item: {
          job: jobId,
          title: typeof meta.title === 'string' ? meta.title : '',
          role,
          subcli: typeof meta.subcli === 'string' ? meta.subcli : '',
          parentName: typeof meta.parentName === 'string' ? meta.parentName : '',
          status,
          reason: typeof meta.reason === 'string' ? meta.reason : '',
          branch: typeof meta.branch === 'string' ? meta.branch : '',
          worktreePort: Number.isInteger(meta.worktreePort) && meta.worktreePort > 0 ? meta.worktreePort : null,
          worktreeExists,
          worktreeBytes,
          changedFiles: Array.isArray(meta.changedFiles) ? meta.changedFiles.map((f) => String(f)) : [],
          diffStat: typeof meta.diffStat === 'string' ? meta.diffStat : '',
          createdAt: typeof meta.createdAt === 'string' ? meta.createdAt : '',
          endedAt: typeof meta.endedAt === 'string' ? meta.endedAt : '',
          protected: isProtected,
        },
      });
    }
  } catch {
    // work/subcli/jobs 不存在或不可读：保持空数组
  }

  jobRecords.sort((a, b) => compareCreatedDesc(a.item, b.item));

  // 3. 对尚无 diffStat 的活跃 worktree 补采实时 git diff --stat（受 maxDiffJobs 上限保护）
  if (includeLiveDiff) {
    const limit = Number.isInteger(maxDiffJobs) && maxDiffJobs >= 0 ? maxDiffJobs : 12;
    let diffRan = 0;
    for (const rec of jobRecords) {
      if (diffRan >= limit) break;
      if (rec.item.worktreeExists && rec.wtPath && !rec.item.diffStat) {
        diffRan += 1;
        rec.item.diffStat = await collectLiveDiffStat(rec.wtPath, rec.baseSha);
      }
    }
  }

  const jobs = jobRecords.map((r) => r.item);

  // 4. 识别无对应 meta.json 的孤儿 worktree
  const orphanWorktrees = [];
  for (const [name, info] of worktreeMap.entries()) {
    if (!knownJobKeys.has(name)) {
      orphanWorktrees.push({
        name: info.name,
        path: info.path,
        bytes: info.bytes,
        mtime: info.mtime,
      });
    }
  }
  orphanWorktrees.sort((a, b) => (Date.parse(b.mtime || '') || 0) - (Date.parse(a.mtime || '') || 0));

  // 5. 计算空间与摘要
  let worktreesBytes = 0;
  for (const info of worktreeMap.values()) worktreesBytes += info.bytes;
  const cargoTargetBytes = await dirSizeBytesAsync(cargoTargetDir);
  const totalBytes = worktreesBytes + cargoTargetBytes;

  let runningCount = 0;
  let activeWorktreeCount = 0;
  let protectedCount = 0;
  for (const j of jobs) {
    if (j.status === 'running') runningCount += 1;
    if (j.worktreeExists) activeWorktreeCount += 1;
    if (j.protected) protectedCount += 1;
  }

  return {
    ok: true,
    projectRoot: root,
    jobs,
    orphanWorktrees,
    summary: {
      totalJobs: jobs.length,
      runningCount,
      activeWorktreeCount,
      orphanWorktreeCount: orphanWorktrees.length,
      protectedCount,
    },
    storage: {
      worktreesBytes,
      cargoTargetBytes,
      totalBytes,
    },
  };
}
