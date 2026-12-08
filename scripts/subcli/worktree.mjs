/**
 * Subcli write-role worktree management (D8).
 *
 * All git invocations use spawnSync('git', [...]) with explicit argument arrays
 * (no shell interpolation). Every exported function returns a structured object
 * `{ ok: boolean, ... }` and never throws uncaught exceptions.
 */

import { spawnSync } from 'node:child_process';
import {
  cpSync,
  existsSync,
  lstatSync,
  mkdirSync,
  readdirSync,
  readFileSync,
  realpathSync,
  rmSync,
  statSync,
  symlinkSync,
} from 'node:fs';
import { dirname, isAbsolute, join, relative, resolve } from 'node:path';

const MS_PER_DAY = 24 * 60 * 60 * 1000;
const GIT_MAX_BUFFER = 64 * 1024 * 1024;
const UNMERGED_PREFIXES = new Set(['UU', 'AA', 'DD', 'AU', 'UA', 'DU', 'UD']);

function fail(exitCode, reason, detail, extra = {}) {
  return {
    ok: false,
    exitCode,
    reason,
    detail: String(detail || reason),
    ...extra,
  };
}

function runGit(args, { cwd, timeoutMs } = {}) {
  try {
    const opts = {
      cwd,
      encoding: 'utf8',
      maxBuffer: GIT_MAX_BUFFER,
    };
    // 085 S3（AT6）：可选单次 git 超时（gcProject 有界时间预算透传；缺省不设超时，行为与旧版逐字一致）。
    const limit = Number(timeoutMs);
    if (Number.isFinite(limit) && limit > 0) opts.timeout = limit;
    const res = spawnSync('git', args, opts);
    if (res.error) {
      return {
        ok: false,
        status: typeof res.status === 'number' ? res.status : -1,
        stdout: res.stdout || '',
        stderr: res.error.message || String(res.error),
      };
    }
    return {
      ok: res.status === 0,
      status: typeof res.status === 'number' ? res.status : -1,
      stdout: res.stdout || '',
      stderr: res.stderr || '',
    };
  } catch (err) {
    return {
      ok: false,
      status: -1,
      stdout: '',
      stderr: err?.message || String(err),
    };
  }
}

function isValidJobId(jobId) {
  if (typeof jobId !== 'string' || !jobId) return false;
  if (jobId === '.' || jobId === '..') return false;
  if (jobId.startsWith('-')) return false;
  return /^[a-zA-Z0-9._-]+$/.test(jobId);
}

function isValidBranchName(branch, gitOpts = {}) {
  if (typeof branch !== 'string' || !branch) return false;
  if (branch.startsWith('-') || branch.includes('\0')) return false;
  const res = runGit(['check-ref-format', '--branch', branch], gitOpts);
  return res.ok;
}

function lastNonEmptyLine(text) {
  if (!text) return '';
  const lines = text
    .split(/\r?\n/)
    .map((l) => l.trim())
    .filter(Boolean);
  return lines.length > 0 ? lines[lines.length - 1] : '';
}

function splitNonEmptyLines(text) {
  if (!text) return [];
  return text
    .split(/\r?\n/)
    .map((l) => l.trim())
    .filter(Boolean);
}

function normalizeRelSeedPath(rawPath) {
  if (typeof rawPath !== 'string') {
    return { ok: false, detail: 'seed path 必须是字符串' };
  }
  const trimmed = rawPath.trim();
  if (!trimmed || trimmed.includes('\0')) {
    return { ok: false, detail: `非法 seed path: ${rawPath}` };
  }
  if (isAbsolute(trimmed) || trimmed.startsWith('/') || trimmed.startsWith('\\')) {
    return { ok: false, detail: `seed path 不允许为绝对路径: ${rawPath}` };
  }
  const segments = trimmed.split(/[/\\]+/).filter((s) => s.length > 0);
  if (segments.length === 0) {
    return { ok: false, detail: `非法空 seed path: ${rawPath}` };
  }
  for (const seg of segments) {
    if (seg === '..' || seg === '.') {
      return { ok: false, detail: `seed path 不允许包含 . 或 ..: ${rawPath}` };
    }
  }
  return { ok: true, relPath: segments.join('/') };
}

function verifyGitRepo(repoDir) {
  if (typeof repoDir !== 'string' || !repoDir || !existsSync(repoDir)) {
    return fail(4, 'not_git_repo', `目录不存在或非法: ${repoDir}`);
  }
  const inside = runGit(['-C', repoDir, 'rev-parse', '--is-inside-work-tree']);
  if (!inside.ok || inside.stdout.trim() !== 'true') {
    return fail(4, 'not_git_repo', `非合法 git 仓库: ${repoDir}`);
  }
  const head = runGit(['-C', repoDir, 'rev-parse', '--verify', 'HEAD']);
  if (!head.ok) {
    return fail(4, 'no_head', `git 仓库尚无提交 (HEAD 不存在): ${repoDir}`);
  }
  return { ok: true, headSha: head.stdout.trim() };
}

function getRepoStatusDirty(repoDir) {
  const st = runGit(['-C', repoDir, 'status', '--porcelain']);
  if (!st.ok) {
    return { ok: false, detail: st.stderr || st.stdout || 'git status 失败' };
  }
  const dirty = st.stdout.replace(/\r?\n/g, '').length > 0;
  return { ok: true, dirty, raw: st.stdout };
}

function getCurrentBranch(repoDir) {
  const sym = runGit(['-C', repoDir, 'symbolic-ref', '--quiet', '--short', 'HEAD']);
  if (sym.ok && sym.stdout.trim()) {
    return { branch: sym.stdout.trim(), detached: false };
  }
  return { branch: null, detached: true };
}

function branchExists(repoDir, branch, gitOpts = {}) {
  const res = runGit(['-C', repoDir, 'show-ref', '--verify', '--quiet', `refs/heads/${branch}`], gitOpts);
  return res.ok;
}

function removeWorktreeDir(repoDir, worktreeDir, gitOpts = {}) {
  if (repoDir && existsSync(repoDir) && worktreeDir) {
    runGit(['-C', repoDir, 'worktree', 'remove', '--force', worktreeDir], gitOpts);
  }
  if (worktreeDir && existsSync(worktreeDir)) {
    rmSync(worktreeDir, { recursive: true, force: true });
  }
  if (repoDir && existsSync(repoDir)) {
    runGit(['-C', repoDir, 'worktree', 'prune'], gitOpts);
  }
}

export function worktreeDirFor(projectRoot, jobId) {
  return join(resolve(projectRoot), 'work', 'subcli', 'worktrees', jobId);
}

export function branchNameFor(jobId) {
  return `subcli/${jobId}`;
}

export function cargoTargetDirFor(projectRoot) {
  return join(resolve(projectRoot), 'work', 'subcli', 'cargo-target');
}

/**
 * Scan repoDir up to maxDepth (default 3) for top-level/nested node_modules
 * directories without descending inside node_modules itself.
 */
export function discoverDefaultSeeds(repoDir, maxDepth = 3) {
  try {
    if (typeof repoDir !== 'string' || !repoDir || !existsSync(repoDir)) {
      return [];
    }
    const seeds = [];
    function walk(dir, relPrefix, depth) {
      if (depth > maxDepth) return;
      let entries;
      try {
        entries = readdirSync(dir, { withFileTypes: true });
      } catch {
        return;
      }
      entries.sort((a, b) => a.name.localeCompare(b.name));
      for (const ent of entries) {
        if (ent.name === '.git') continue;
        if (!ent.isDirectory() && !ent.isSymbolicLink()) continue;
        const rel = relPrefix ? `${relPrefix}/${ent.name}` : ent.name;
        const full = join(dir, ent.name);
        let isDir = ent.isDirectory();
        if (!isDir && ent.isSymbolicLink()) {
          try {
            isDir = statSync(full).isDirectory();
          } catch {
            isDir = false;
          }
        }
        if (!isDir) continue;
        if (ent.name === 'node_modules') {
          seeds.push({ mode: 'link', path: rel });
          // Do not recurse into node_modules (no nested node_modules)
          continue;
        }
        if (depth < maxDepth) {
          walk(full, rel, depth + 1);
        }
      }
    }
    walk(repoDir, '', 1);
    return seeds;
  } catch {
    return [];
  }
}

/**
 * Seed a worktree with symlinked or copied paths from repoDir.
 */
export function seedWorktree(opts = {}) {
  try {
    const { repoDir, worktreeDir, seeds = [] } = opts && typeof opts === 'object' ? opts : {};
    if (!repoDir || !existsSync(repoDir)) {
      return fail(4, 'invalid_repo_dir', `repoDir 不存在: ${repoDir}`);
    }
    if (!worktreeDir || !existsSync(worktreeDir)) {
      return fail(4, 'invalid_worktree_dir', `worktreeDir 不存在: ${worktreeDir}`);
    }
    if (!Array.isArray(seeds)) {
      return fail(4, 'invalid_seeds', 'seeds 必须为数组');
    }

    const repoReal = realpathSync(repoDir);
    const worktreeReal = realpathSync(worktreeDir);
    const seededPaths = [];
    const skippedSeeds = [];

    for (const item of seeds) {
      if (!item || (item.mode !== 'link' && item.mode !== 'copy')) {
        return fail(4, 'invalid_seed_mode', `不支持的 seed mode: ${item?.mode}`);
      }
      const norm = normalizeRelSeedPath(item.path);
      if (!norm.ok) {
        return fail(4, 'invalid_seed_path', norm.detail);
      }
      const relPath = norm.relPath;
      const src = resolve(repoReal, relPath);
      const srcRelCheck = relative(repoReal, src);
      if (!srcRelCheck || srcRelCheck.startsWith('..') || isAbsolute(srcRelCheck)) {
        return fail(4, 'invalid_seed_path', `seed 源路径越界: ${relPath}`);
      }

      const dst = resolve(worktreeReal, relPath);
      const dstRelCheck = relative(worktreeReal, dst);
      if (!dstRelCheck || dstRelCheck.startsWith('..') || isAbsolute(dstRelCheck)) {
        return fail(4, 'invalid_seed_path', `seed 目标路径越界: ${relPath}`);
      }

      if (!existsSync(src)) {
        skippedSeeds.push(relPath);
        continue;
      }

      mkdirSync(dirname(dst), { recursive: true });
      try {
        lstatSync(dst);
        rmSync(dst, { recursive: true, force: true });
      } catch {
        // dst does not exist yet
      }

      if (item.mode === 'link') {
        let target;
        try {
          target = realpathSync(src);
        } catch {
          target = src;
        }
        const isDir = statSync(src).isDirectory();
        symlinkSync(target, dst, isDir ? 'dir' : 'file');
      } else {
        cpSync(src, dst, { recursive: true, force: true });
      }
      seededPaths.push(relPath);
    }

    return { ok: true, seededPaths, skippedSeeds };
  } catch (err) {
    return fail(4, 'seed_failed', err?.message || String(err));
  }
}

/**
 * Create an isolated git worktree and branch `subcli/<jobId>` from repoDir HEAD.
 */
export function createWorktree(opts = {}) {
  try {
    const {
      projectRoot,
      repoDir,
      jobId,
      allowDirtyBase = false,
      seeds = [],
    } = opts && typeof opts === 'object' ? opts : {};
    if (typeof projectRoot !== 'string' || !projectRoot) {
      return fail(4, 'invalid_args', '缺少 projectRoot');
    }
    if (!isValidJobId(jobId)) {
      return fail(4, 'invalid_job_id', `非法 jobId: ${jobId}`);
    }

    const repoCheck = verifyGitRepo(repoDir);
    if (!repoCheck.ok) return repoCheck;

    const statusCheck = getRepoStatusDirty(repoDir);
    if (!statusCheck.ok) {
      return fail(4, 'git_status_failed', statusCheck.detail);
    }
    if (statusCheck.dirty && !allowDirtyBase) {
      return fail(
        4,
        'dirty_base',
        '主树有未提交改动，请先提交或加 --allow-dirty-base',
      );
    }

    const { branch: baseBranch, detached: detachedHead } = getCurrentBranch(repoDir);
    const worktreeDir = worktreeDirFor(projectRoot, jobId);
    const branch = branchNameFor(jobId);

    if (existsSync(worktreeDir)) {
      return fail(4, 'worktree_exists', `worktree 目录已存在: ${worktreeDir}`);
    }
    if (branchExists(repoDir, branch)) {
      return fail(4, 'branch_exists', `分支已存在: ${branch}`);
    }

    mkdirSync(dirname(worktreeDir), { recursive: true });
    const addRes = runGit(['-C', repoDir, 'worktree', 'add', '-b', branch, worktreeDir, 'HEAD']);
    if (!addRes.ok) {
      return fail(
        4,
        'worktree_add_failed',
        addRes.stderr || addRes.stdout || 'git worktree add 失败',
      );
    }

    const resolvedSeeds = seeds === 'auto' ? discoverDefaultSeeds(repoDir) : seeds;
    let seededPaths = [];
    let skippedSeeds = [];
    if (Array.isArray(resolvedSeeds) && resolvedSeeds.length > 0) {
      const seedRes = seedWorktree({ repoDir, worktreeDir, seeds: resolvedSeeds });
      if (!seedRes.ok) {
        // Roll back created worktree & branch on invalid seed configuration
        removeWorktreeDir(repoDir, worktreeDir);
        if (branchExists(repoDir, branch)) {
          runGit(['-C', repoDir, 'branch', '-D', branch]);
        }
        return seedRes;
      }
      seededPaths = seedRes.seededPaths;
      skippedSeeds = seedRes.skippedSeeds;
    }

    return {
      ok: true,
      worktreeDir,
      branch,
      baseSha: repoCheck.headSha,
      baseBranch,
      detachedHead,
      dirtyBase: statusCheck.dirty,
      seededPaths,
      skippedSeeds,
    };
  } catch (err) {
    return fail(4, 'create_worktree_failed', err?.message || String(err));
  }
}

/**
 * Stage changes in worktreeDir, strip all seededPaths from the index so they
 * are never committed, and commit if any staged diff remains.
 */
export function commitWorktree(opts = {}) {
  try {
    const {
      worktreeDir,
      jobId,
      subcliName = 'subcli',
      title = jobId,
      seededPaths = [],
    } = opts && typeof opts === 'object' ? opts : {};
    if (!isValidJobId(jobId)) {
      return fail(4, 'invalid_job_id', `非法 jobId: ${jobId}`);
    }
    const wtCheck = verifyGitRepo(worktreeDir);
    if (!wtCheck.ok) return wtCheck;

    const addRes = runGit(['-C', worktreeDir, 'add', '-A']);
    if (!addRes.ok) {
      return fail(4, 'git_add_failed', addRes.stderr || addRes.stdout || 'git add -A 失败');
    }

    const normalizedSeeds = [];
    if (Array.isArray(seededPaths)) {
      for (const raw of seededPaths) {
        const p = typeof raw === 'string' ? raw : raw?.path;
        if (!p) continue;
        const norm = normalizeRelSeedPath(p);
        if (!norm.ok) {
          return fail(4, 'invalid_seed_path', norm.detail);
        }
        normalizedSeeds.push(norm.relPath);
        const resetRes = runGit(['-C', worktreeDir, 'reset', '-q', '--', norm.relPath]);
        if (!resetRes.ok) {
          return fail(
            4,
            'git_reset_seed_failed',
            resetRes.stderr || resetRes.stdout || `取消暂存播种路径失败: ${norm.relPath}`,
          );
        }
      }
    }

    // Double-check staged files against seededPaths to guarantee zero leakage
    if (normalizedSeeds.length > 0) {
      const cachedRes = runGit(['-C', worktreeDir, 'diff', '--cached', '--name-only']);
      if (cachedRes.ok) {
        const staged = splitNonEmptyLines(cachedRes.stdout);
        for (const f of staged) {
          const matched = normalizedSeeds.some((s) => f === s || f.startsWith(`${s}/`));
          if (matched) {
            runGit(['-C', worktreeDir, 'reset', '-q', '--', f]);
          }
        }
      }
    }

    const stagedAfter = runGit(['-C', worktreeDir, 'diff', '--cached', '--name-only']);
    if (!stagedAfter.ok) {
      return fail(4, 'git_diff_failed', stagedAfter.stderr || stagedAfter.stdout);
    }
    const stagedFiles = splitNonEmptyLines(stagedAfter.stdout);
    if (stagedFiles.length === 0) {
      return {
        ok: true,
        committed: false,
        commitSha: null,
        diffStat: '',
        changedFiles: [],
      };
    }

    const cleanSubcli = String(subcliName || 'subcli').replace(/[\r\n<>]+/g, ' ').trim() || 'subcli';
    const cleanTitle = String(title || jobId).replace(/[\r\n]+/g, ' ').trim() || jobId;

    const commitRes = runGit([
      '-C',
      worktreeDir,
      '-c',
      `user.name=subcli ${cleanSubcli}`,
      '-c',
      'user.email=subcli@codinghub.localhost',
      'commit',
      '-m',
      `subcli ${jobId}: ${cleanTitle}`,
      '-m',
      `Subcli-Job: ${jobId}`,
    ]);
    if (!commitRes.ok) {
      return fail(
        4,
        'commit_failed',
        commitRes.stderr || commitRes.stdout || 'git commit 失败',
      );
    }

    const shaRes = runGit(['-C', worktreeDir, 'rev-parse', 'HEAD']);
    const commitSha = shaRes.ok ? shaRes.stdout.trim() : null;
    const statRes = commitSha
      ? runGit(['-C', worktreeDir, 'show', '--stat', '--format=', commitSha])
      : { ok: false, stdout: '' };
    const namesRes = commitSha
      ? runGit(['-C', worktreeDir, 'show', '--name-only', '--format=', commitSha])
      : { ok: false, stdout: '' };

    return {
      ok: true,
      committed: true,
      commitSha,
      diffStat: statRes.ok ? lastNonEmptyLine(statRes.stdout) : '',
      changedFiles: namesRes.ok ? splitNonEmptyLines(namesRes.stdout) : stagedFiles,
    };
  } catch (err) {
    return fail(4, 'commit_worktree_failed', err?.message || String(err));
  }
}

/**
 * 阶段 088 S12（D5）：副本任务 merge 前探测 worktree 内是否有未提交改动（含未跟踪文件）。
 * 返回 { ok: true, dirty } 或 { ok: false, exitCode, detail }。
 */
export function worktreeHasPendingChanges(worktreeDir) {
  const wtCheck = verifyGitRepo(worktreeDir);
  if (!wtCheck.ok) return wtCheck;
  const res = runGit(['-C', worktreeDir, 'status', '--porcelain']);
  if (!res.ok) {
    return fail(4, 'git_status_failed', res.stderr || res.stdout || 'git status 失败');
  }
  return { ok: true, dirty: splitNonEmptyLines(res.stdout).length > 0 };
}

/**
 * Compute diff --stat summary line against baseSha (or HEAD~1 if baseSha omitted).
 */
export function diffStat(opts = {}) {
  try {
    const { worktreeDir, baseSha } = opts && typeof opts === 'object' ? opts : {};
    const wtCheck = verifyGitRepo(worktreeDir);
    if (!wtCheck.ok) return wtCheck;

    const targetBase = baseSha || 'HEAD~1';
    const verifyBase = runGit(['-C', worktreeDir, 'rev-parse', '--verify', targetBase]);
    if (!verifyBase.ok) {
      if (!baseSha) {
        return { ok: true, stat: '', diffStat: '', fullStat: '' };
      }
      return fail(4, 'invalid_base_sha', `无效 baseSha: ${baseSha}`);
    }

    const res = runGit(['-C', worktreeDir, 'diff', '--stat', verifyBase.stdout.trim(), 'HEAD']);
    if (!res.ok) {
      return fail(4, 'diff_stat_failed', res.stderr || res.stdout || 'git diff --stat 失败');
    }
    const statLine = lastNonEmptyLine(res.stdout);
    return {
      ok: true,
      stat: statLine,
      diffStat: statLine,
      fullStat: res.stdout,
    };
  } catch (err) {
    return fail(4, 'diff_stat_failed', err?.message || String(err));
  }
}

/**
 * List changed file paths relative to baseSha (or HEAD~1 if baseSha omitted).
 */
export function changedFiles(opts = {}) {
  try {
    const { worktreeDir, baseSha } = opts && typeof opts === 'object' ? opts : {};
    const wtCheck = verifyGitRepo(worktreeDir);
    if (!wtCheck.ok) return wtCheck;

    const targetBase = baseSha || 'HEAD~1';
    const verifyBase = runGit(['-C', worktreeDir, 'rev-parse', '--verify', targetBase]);
    if (!verifyBase.ok) {
      if (!baseSha) {
        return { ok: true, files: [], changedFiles: [] };
      }
      return fail(4, 'invalid_base_sha', `无效 baseSha: ${baseSha}`);
    }

    const res = runGit(['-C', worktreeDir, 'diff', '--name-only', verifyBase.stdout.trim(), 'HEAD']);
    if (!res.ok) {
      return fail(4, 'changed_files_failed', res.stderr || res.stdout || 'git diff --name-only 失败');
    }
    const files = splitNonEmptyLines(res.stdout);
    return {
      ok: true,
      files,
      changedFiles: files,
    };
  } catch (err) {
    return fail(4, 'changed_files_failed', err?.message || String(err));
  }
}

function extractConflictFiles(repoDir, mergeStdout, mergeStderr) {
  const files = new Set();
  const uRes = runGit(['-C', repoDir, 'diff', '--name-only', '--diff-filter=U']);
  if (uRes.ok) {
    for (const f of splitNonEmptyLines(uRes.stdout)) files.add(f);
  }
  const stRes = runGit(['-C', repoDir, 'status', '--porcelain']);
  if (stRes.ok) {
    for (const line of stRes.stdout.split(/\r?\n/)) {
      if (line.length >= 4 && UNMERGED_PREFIXES.has(line.slice(0, 2))) {
        const pathPart = line.slice(3).trim();
        if (pathPart) files.add(pathPart);
      }
    }
  }
  if (files.size === 0) {
    const combined = `${mergeStdout || ''}\n${mergeStderr || ''}`;
    for (const line of combined.split(/\r?\n/)) {
      const m = line.match(/CONFLICT\s*\([^)]+\):.*?\bin\s+(.+)$/);
      if (m && m[1]) files.add(m[1].trim());
    }
  }
  return [...files];
}

/**
 * Squash-merge a job branch into main repoDir using main repo's own git identity.
 * On conflict, runs `git reset --merge`, preserves worktree & branch, and returns conflictFiles.
 */
export function mergeJob(opts = {}) {
  try {
    const {
      repoDir,
      worktreeDir,
      jobId,
      branch,
      baseBranch,
      title,
      message,
      force = false,
      status,
    } = opts && typeof opts === 'object' ? opts : {};
    if (!isValidJobId(jobId)) {
      return fail(4, 'invalid_job_id', `非法 jobId: ${jobId}`);
    }
    const targetBranch = branch || branchNameFor(jobId);
    if (!isValidBranchName(targetBranch)) {
      return fail(4, 'invalid_branch', `非法分支名: ${targetBranch}`);
    }

    if (status === 'running') {
      return fail(4, 'job_running', `任务 ${jobId} 仍在运行中，禁止合并`);
    }
    if (status !== undefined && status !== 'done' && status !== 'worktree' && !force) {
      return fail(
        4,
        'job_not_done',
        `任务 ${jobId} 状态为 ${status}（非 done / worktree），需加 --force 才能合并`,
      );
    }

    const repoCheck = verifyGitRepo(repoDir);
    if (!repoCheck.ok) return repoCheck;

    const dirtyCheck = getRepoStatusDirty(repoDir);
    if (!dirtyCheck.ok) {
      return fail(4, 'git_status_failed', dirtyCheck.detail);
    }
    if (dirtyCheck.dirty) {
      return fail(4, 'dirty_main', '主树有未提交改动，请先清理后再合并');
    }

    if (typeof baseBranch === 'string' && baseBranch.length > 0 && baseBranch !== 'HEAD') {
      const { branch: currentBranch } = getCurrentBranch(repoDir);
      if (currentBranch !== baseBranch) {
        return fail(
          4,
          'branch_mismatch',
          `主树当前分支为 ${currentBranch || '(detached HEAD)'}，期望为 ${baseBranch}`,
          { currentBranch, baseBranch },
        );
      }
    }

    if (!branchExists(repoDir, targetBranch)) {
      return fail(4, 'branch_not_found', `任务分支不存在: ${targetBranch}`);
    }

    const mergeRes = runGit(['-C', repoDir, 'merge', '--squash', targetBranch]);
    if (!mergeRes.ok) {
      const conflictFiles = extractConflictFiles(repoDir, mergeRes.stdout, mergeRes.stderr);
      runGit(['-C', repoDir, 'reset', '--merge']);
      const squashMsgPath = join(repoDir, '.git', 'SQUASH_MSG');
      if (existsSync(squashMsgPath)) {
        try {
          rmSync(squashMsgPath, { force: true });
        } catch {
          // ignore
        }
      }
      return fail(
        4,
        'merge_conflict',
        conflictFiles.length > 0
          ? `合并冲突文件: ${conflictFiles.join(', ')}`
          : mergeRes.stderr || mergeRes.stdout || 'git merge --squash 失败',
        { conflictFiles },
      );
    }

    // Check if squash actually staged any diff
    const cachedCheck = runGit(['-C', repoDir, 'diff', '--cached', '--quiet']);
    let mergedSha = null;
    let stat = '';
    let noChanges = false;

    if (cachedCheck.status === 0) {
      // No diff staged (empty branch / already upstream)
      noChanges = true;
      runGit(['-C', repoDir, 'reset', '--quiet']);
      const squashMsgPath = join(repoDir, '.git', 'SQUASH_MSG');
      if (existsSync(squashMsgPath)) {
        try {
          rmSync(squashMsgPath, { force: true });
        } catch {
          // ignore
        }
      }
    } else {
      const commitSubject =
        (typeof message === 'string' && message.trim()) ||
        (typeof title === 'string' && title.trim()) ||
        `subcli ${jobId}`;
      const commitRes = runGit([
        '-C',
        repoDir,
        'commit',
        '-m',
        commitSubject,
        '-m',
        `Subcli-Job: ${jobId}`,
      ]);
      if (!commitRes.ok) {
        runGit(['-C', repoDir, 'reset', '--merge']);
        return fail(
          4,
          'commit_failed',
          commitRes.stderr || commitRes.stdout || '主树提交合并结果失败',
        );
      }
      const shaRes = runGit(['-C', repoDir, 'rev-parse', 'HEAD']);
      mergedSha = shaRes.ok ? shaRes.stdout.trim() : null;
      if (mergedSha) {
        const showRes = runGit(['-C', repoDir, 'show', '--stat', '--format=', mergedSha]);
        if (showRes.ok) stat = lastNonEmptyLine(showRes.stdout);
      }
    }

    removeWorktreeDir(repoDir, worktreeDir);
    if (branchExists(repoDir, targetBranch)) {
      runGit(['-C', repoDir, 'branch', '-D', targetBranch]);
    }

    return {
      ok: true,
      mergedSha,
      diffStat: stat,
      noChanges,
    };
  } catch (err) {
    return fail(4, 'merge_failed', err?.message || String(err));
  }
}

/**
 * Idempotently remove a job's worktree directory and branch.
 */
export function discardJob(opts = {}) {
  try {
    const { repoDir, worktreeDir, branch } = opts && typeof opts === 'object' ? opts : {};
    let removedWorktree = false;
    let removedBranch = false;

    if (worktreeDir && existsSync(worktreeDir)) {
      removedWorktree = true;
    }
    removeWorktreeDir(repoDir, worktreeDir);

    if (repoDir && existsSync(repoDir) && branch && isValidBranchName(branch)) {
      if (branchExists(repoDir, branch)) {
        const del = runGit(['-C', repoDir, 'branch', '-D', branch]);
        removedBranch = del.ok;
      }
    }

    return { ok: true, removedWorktree, removedBranch };
  } catch (err) {
    return fail(4, 'discard_failed', err?.message || String(err));
  }
}

function parseTimestampMs(job, fallbackDir) {
  for (const field of ['endedAt', 'updatedAt', 'createdAt']) {
    const val = job?.[field];
    if (typeof val === 'number' && Number.isFinite(val)) return val;
    if (typeof val === 'string' && val.trim()) {
      const parsed = Date.parse(val);
      if (Number.isFinite(parsed)) return parsed;
    }
  }
  if (fallbackDir && existsSync(fallbackDir)) {
    try {
      return statSync(fallbackDir).mtimeMs;
    } catch {
      return null;
    }
  }
  return null;
}

function loadJobsFromDisk(projectRoot) {
  const jobsDir = join(resolve(projectRoot), 'work', 'subcli', 'jobs');
  if (!existsSync(jobsDir)) return [];
  const loaded = [];
  for (const ent of readdirSync(jobsDir, { withFileTypes: true })) {
    if (!ent.isDirectory()) continue;
    const jobDir = join(jobsDir, ent.name);
    const metaPath = join(jobDir, 'meta.json');
    if (!existsSync(metaPath)) continue;
    try {
      const meta = JSON.parse(readFileSync(metaPath, 'utf8'));
      if (meta && typeof meta === 'object') {
        loaded.push({ ...meta, job: meta.job || ent.name, jobDir: meta.jobDir || jobDir });
      }
    } catch {
      // skip corrupt meta
    }
  }
  return loaded;
}

function isDeletableTerminalReadStatus(status) {
  if (!status) return false;
  if (status === 'done' || status === 'failed' || status === 'cancelled') return true;
  if (status === 'quota_exhausted') return true;
  if (String(status).startsWith('failed/')) return true;
  return false;
}

/**
 * Clean up expired terminal jobs and dangling worktrees.
 * Red line: unmerged write jobs are NEVER deleted (reported in `protectedJobs`)
 * unless `force: true` is explicitly passed (and non-running).
 */
export function gcWorktrees(opts = {}) {
  try {
    const {
      projectRoot,
      repoDir,
      jobs = [],
      days = 7,
      force = false,
      nowMs = Date.now(),
      // 085 S3（AT6）：以下三项仅供 gcProject 做有界预算透传；缺省时行为与旧版完全一致。
      gitTimeoutMs = null,
      deadlineMs = null,
      extraKnownWorktrees = [],
    } = opts && typeof opts === 'object' ? opts : {};
    if (typeof projectRoot !== 'string' || !projectRoot) {
      return fail(4, 'invalid_args', '缺少 projectRoot');
    }

    const rootAbs = resolve(projectRoot);
    const gitLimit = Number(gitTimeoutMs);
    const gitOpts = Number.isFinite(gitLimit) && gitLimit > 0 ? { timeoutMs: gitLimit } : {};
    const dl = Number(deadlineMs);
    const deadline = Number.isFinite(dl) && dl > 0 ? dl : null;
    let timedOut = false;
    const pastDeadline = () => deadline !== null && Date.now() >= deadline;
    const effectiveRepoDir = repoDir || join(rootAbs, 'repo');
    const hasGitRepo =
      effectiveRepoDir &&
      existsSync(effectiveRepoDir) &&
      runGit(['-C', effectiveRepoDir, 'rev-parse', '--is-inside-work-tree'], gitOpts).ok;

    if (hasGitRepo) {
      runGit(['-C', effectiveRepoDir, 'worktree', 'prune'], gitOpts);
    }

    const jobList =
      Array.isArray(jobs) && jobs.length > 0 ? jobs : loadJobsFromDisk(rootAbs);

    const maxAgeMs = Math.max(0, Number(days) || 0) * MS_PER_DAY;
    const deletedJobs = [];
    const protectedJobs = [];
    const skippedFreshJobs = [];
    const prunedWorktrees = [];
    const errors = [];
    const knownWorktreeNames = new Set();
    // 多 repo 分组时，别组任务的 worktree 也视为已知，防止被本组当孤儿误删。
    if (Array.isArray(extraKnownWorktrees)) {
      for (const wt of extraKnownWorktrees) {
        if (typeof wt !== 'string' || !wt) continue;
        knownWorktreeNames.add(wt);
        knownWorktreeNames.add(resolve(wt));
      }
    }

    for (const job of jobList) {
      if (pastDeadline()) {
        timedOut = true;
        break;
      }
      if (!job || !job.job) continue;
      const jobId = String(job.job);
      const role = job.role || 'read';
      const status = String(job.status || '');
      const jobDir = job.jobDir || join(rootAbs, 'work', 'subcli', 'jobs', jobId);
      const wtDir = job.worktree || worktreeDirFor(rootAbs, jobId);
      const branch = job.branch || branchNameFor(jobId);

      knownWorktreeNames.add(jobId);
      if (wtDir) {
        knownWorktreeNames.add(resolve(wtDir));
      }

      const isMergedOrDiscarded = status === 'merged' || status === 'discarded';
      const isReadTerminal = role === 'read' && isDeletableTerminalReadStatus(status);
      const isWriteUnmerged = role === 'write' && !isMergedOrDiscarded;

      if (isWriteUnmerged) {
        if (status === 'running' || !force) {
          protectedJobs.push({
            job: jobId,
            role,
            status,
            worktree: wtDir,
            reason: status === 'running' ? 'running' : 'unmerged_write',
          });
          continue;
        }
      } else if (!isMergedOrDiscarded && !isReadTerminal) {
        protectedJobs.push({
          job: jobId,
          role,
          status,
          worktree: wtDir,
          reason: 'non_terminal',
        });
        continue;
      }

      const tsMs = parseTimestampMs(job, existsSync(jobDir) ? jobDir : wtDir);
      const isExpired = tsMs !== null && nowMs - tsMs >= maxAgeMs;
      if (!isExpired) {
        skippedFreshJobs.push({ job: jobId, role, status });
        continue;
      }

      let removedWorktree = false;
      let removedBranch = false;
      let removedJobDir = false;

      if (wtDir && existsSync(wtDir)) {
        removeWorktreeDir(hasGitRepo ? effectiveRepoDir : null, wtDir, gitOpts);
        removedWorktree = !existsSync(wtDir);
      }
      if (hasGitRepo && branch && isValidBranchName(branch, gitOpts) && branchExists(effectiveRepoDir, branch, gitOpts)) {
        const bRes = runGit(['-C', effectiveRepoDir, 'branch', '-D', branch], gitOpts);
        removedBranch = bRes.ok;
      }
      if (jobDir && existsSync(jobDir)) {
        try {
          rmSync(jobDir, { recursive: true, force: true });
          removedJobDir = !existsSync(jobDir);
        } catch (err) {
          errors.push({ job: jobId, detail: err?.message || String(err) });
        }
      }

      deletedJobs.push({
        job: jobId,
        role,
        status,
        removedWorktree,
        removedBranch,
        removedJobDir,
      });
    }

    // Scan dangling worktree directories under work/subcli/worktrees/
    // (Never touches work/subcli/cargo-target/)
    const worktreesRoot = join(rootAbs, 'work', 'subcli', 'worktrees');
    if (existsSync(worktreesRoot)) {
      for (const ent of readdirSync(worktreesRoot, { withFileTypes: true })) {
        if (pastDeadline()) {
          timedOut = true;
          break;
        }
        if (!ent.isDirectory()) continue;
        const wtPath = join(worktreesRoot, ent.name);
        if (knownWorktreeNames.has(ent.name) || knownWorktreeNames.has(resolve(wtPath))) {
          continue;
        }
        let mtimeMs = nowMs;
        try {
          mtimeMs = statSync(wtPath).mtimeMs;
        } catch {
          continue;
        }
        if (nowMs - mtimeMs >= maxAgeMs) {
          removeWorktreeDir(hasGitRepo ? effectiveRepoDir : null, wtPath, gitOpts);
          if (!existsSync(wtPath)) {
            prunedWorktrees.push(wtPath);
          }
        }
      }
    }

    if (hasGitRepo && !timedOut) {
      runGit(['-C', effectiveRepoDir, 'worktree', 'prune'], gitOpts);
    }

    return {
      ok: true,
      deletedJobs,
      protectedJobs,
      skippedFreshJobs,
      prunedWorktrees,
      errors,
      timedOut,
    };
  } catch (err) {
    return fail(4, 'gc_failed', err?.message || String(err));
  }
}

function emptyGcResult() {
  return {
    ok: true,
    deletedJobs: [],
    protectedJobs: [],
    skippedFreshJobs: [],
    prunedWorktrees: [],
    errors: [],
    timedOut: false,
  };
}

/**
 * 085 S3（D3 / AT6）：项目级 subcli 清理，供 watchdog 每日自动清理直接调用。
 *
 * - 直接读盘扫描 `<projectRoot>/work/subcli/jobs/<job>/meta.json`（不依赖 subcli.mjs / identity.mjs /
 *   roster.mjs，保持本文件仅依赖 Node 内置模块）；
 * - 按 meta.repo 分组（缺省归属项目默认 repo），逐组调用 gcWorktrees——保护规则（未合并写任务、
 *   在跑任务、cargo-target）全部复用，不做任何放宽；
 * - 有界时间上限：单次 git 超时 `Math.min(5000, timeoutMs)`，且分组循环与组内任务循环都检查
 *   `Date.now() - started >= timeoutMs`，超限提前返回并标 `timedOut: true`，绝不拖住 watchdog tick。
 *
 * 绝不抛异常：所有失败以结构化对象返回（组级失败时 ok=false + detail，数组保留已处理结果）。
 */
export function gcProject(projectRoot, {
  days = 3,
  force = false,
  nowMs = Date.now(),
  timeoutMs = 15_000,
} = {}) {
  try {
    if (typeof projectRoot !== 'string' || !projectRoot) {
      return fail(4, 'invalid_args', '缺少 projectRoot');
    }
    const rootAbs = resolve(projectRoot);
    const jobsDir = join(rootAbs, 'work', 'subcli', 'jobs');
    try {
      if (!statSync(jobsDir).isDirectory()) return emptyGcResult();
    } catch {
      return emptyGcResult();
    }

    let jobs = [];
    try {
      jobs = loadJobsFromDisk(rootAbs);
    } catch {
      return emptyGcResult();
    }
    if (jobs.length === 0) return emptyGcResult();

    const budgetRaw = Number(timeoutMs);
    const budgetMs = Number.isFinite(budgetRaw) && budgetRaw > 0 ? budgetRaw : 15_000;
    const gitTimeoutMs = Math.max(1, Math.min(5000, budgetMs));
    const started = Date.now();
    const deadlineMs = started + budgetMs;

    // 分组：meta.repo 缺省归属项目默认 repo（与 subcli.mjs gc 语义一致）。
    const byRepo = new Map();
    for (const job of jobs) {
      const rawRepo = typeof job.repo === 'string' ? job.repo.trim() : '';
      const repoKey = rawRepo || 'repo';
      if (!byRepo.has(repoKey)) byRepo.set(repoKey, []);
      byRepo.get(repoKey).push(job);
    }

    // 所有组任务的 worktree 全量登记，防止某组把别组的 worktree 当孤儿清理。
    const allWorktrees = [];
    for (const job of jobs) {
      if (job.worktree) allWorktrees.push(String(job.worktree));
      if (job.job) allWorktrees.push(worktreeDirFor(rootAbs, String(job.job)));
    }

    const merged = emptyGcResult();
    const groupErrors = [];
    for (const [repoKey, groupJobs] of byRepo.entries()) {
      if (Date.now() - started >= budgetMs) {
        merged.timedOut = true;
        break;
      }
      const repoDir = isAbsolute(repoKey) ? repoKey : resolve(rootAbs, repoKey);
      let res;
      try {
        res = gcWorktrees({
          projectRoot: rootAbs,
          repoDir,
          jobs: groupJobs,
          days,
          force,
          nowMs,
          gitTimeoutMs,
          deadlineMs,
          extraKnownWorktrees: allWorktrees,
        });
      } catch (err) {
        groupErrors.push({ repo: repoKey, detail: err?.message || String(err) });
        continue;
      }
      if (!res || res.ok === false) {
        groupErrors.push({ repo: repoKey, detail: res?.detail || res?.reason || 'gcWorktrees 失败' });
        continue;
      }
      merged.deletedJobs.push(...(Array.isArray(res.deletedJobs) ? res.deletedJobs : []));
      merged.protectedJobs.push(...(Array.isArray(res.protectedJobs) ? res.protectedJobs : []));
      merged.skippedFreshJobs.push(...(Array.isArray(res.skippedFreshJobs) ? res.skippedFreshJobs : []));
      merged.prunedWorktrees.push(...(Array.isArray(res.prunedWorktrees) ? res.prunedWorktrees : []));
      merged.errors.push(...(Array.isArray(res.errors) ? res.errors : []));
      if (res.timedOut) merged.timedOut = true;
      if (merged.timedOut) break;
    }

    if (groupErrors.length > 0) {
      merged.ok = false;
      merged.reason = 'gc_failed';
      merged.detail = groupErrors.map((e) => `${e.repo}: ${e.detail}`).join('; ').slice(0, 300);
      merged.errors.push(...groupErrors);
    }
    return merged;
  } catch (err) {
    return { ...emptyGcResult(), ...fail(4, 'gc_project_failed', err?.message || String(err)) };
  }
}
