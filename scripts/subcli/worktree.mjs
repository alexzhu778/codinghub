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
import { createServer } from 'node:net';
import { dirname, isAbsolute, join, relative, resolve, sep } from 'node:path';

const MS_PER_DAY = 24 * 60 * 60 * 1000;
const GIT_MAX_BUFFER = 64 * 1024 * 1024;
const UNMERGED_PREFIXES = new Set(['UU', 'AA', 'DD', 'AU', 'UA', 'DU', 'UD']);

export const DEFAULT_WORKTREEINCLUDE_MAX_FILES = 5000;
export const DEFAULT_WORKTREEINCLUDE_MAX_BYTES = 256 * 1024 * 1024;
export const DEFAULT_HOOK_TIMEOUT_MS = 120_000;

/**
 * 分配一个本地空闲 TCP 端口（127.0.0.1 listen(0) 后立即关闭并返回端口号）。
 */
export function allocateFreePort(opts = {}) {
  const o = opts && typeof opts === 'object' ? opts : {};
  const host = typeof o.host === 'string' && o.host.trim() ? o.host : '127.0.0.1';
  return new Promise((resolvePromise, rejectPromise) => {
    const server = createServer();
    server.once('error', rejectPromise);
    server.listen(0, host, () => {
      try {
        const addr = server.address();
        const port = addr && typeof addr === 'object' ? addr.port : null;
        server.close(() => {
          if (Number.isInteger(port) && port > 0) resolvePromise(port);
          else rejectPromise(new Error('allocateFreePort: 未取得有效端口'));
        });
      } catch (err) {
        try { server.close(() => rejectPromise(err)); } catch { rejectPromise(err); }
      }
    });
  });
}

function resolveBudgetValue(raw, fallback) {
  const n = Number(raw);
  if (Number.isFinite(n) && n >= 0) return n;
  return fallback;
}

/**
 * 发现并校验业务仓根 `.worktreeinclude` 清单，递归统计真实文件数/字节数并执行硬预算门禁。
 * 仅拷贝被 `.gitignore` 忽略的存在路径；非法路径或超预算返回结构化错误，绝不抛异常。
 */
export function discoverWorktreeIncludeSeeds(repoDir, opts = {}) {
  try {
    const o = opts && typeof opts === 'object' ? opts : {};
    const maxFiles = resolveBudgetValue(
      o.maxFiles ?? o.max_files ?? o.maxFileCount ?? o.includeMaxFiles ?? o.worktreeIncludeMaxFiles,
      DEFAULT_WORKTREEINCLUDE_MAX_FILES,
    );
    const maxBytes = resolveBudgetValue(
      o.maxBytes ?? o.max_bytes ?? o.maxByteCount ?? o.includeMaxBytes ?? o.worktreeIncludeMaxBytes,
      DEFAULT_WORKTREEINCLUDE_MAX_BYTES,
    );
    if (typeof repoDir !== 'string' || !repoDir || !existsSync(repoDir)) {
      return { ok: true, seeds: [], skipped: [], totalFiles: 0, totalBytes: 0 };
    }
    let repoReal;
    try {
      const st = statSync(repoDir);
      if (!st.isDirectory()) {
        return { ok: true, seeds: [], skipped: [], totalFiles: 0, totalBytes: 0 };
      }
      repoReal = realpathSync(repoDir);
    } catch {
      return { ok: true, seeds: [], skipped: [], totalFiles: 0, totalBytes: 0 };
    }

    const includePath = resolve(repoReal, '.worktreeinclude');
    if (!existsSync(includePath)) {
      return { ok: true, seeds: [], skipped: [], totalFiles: 0, totalBytes: 0 };
    }
    let content;
    try {
      content = readFileSync(includePath, 'utf8');
    } catch {
      return { ok: true, seeds: [], skipped: [], totalFiles: 0, totalBytes: 0 };
    }

    const seeds = [];
    const skipped = [];
    const seen = new Set();
    let totalFiles = 0;
    let totalBytes = 0;
    const isWithinRepo = (targetReal) => {
      const rel = relative(repoReal, targetReal);
      return rel === '' || (rel !== '..' && !rel.startsWith(`..${sep}`) && !isAbsolute(rel));
    };
    const assertIntermediateParentsInsideRepo = (relPath) => {
      const parts = relPath.split('/').filter(Boolean);
      let cur = repoReal;
      for (let i = 0; i < parts.length; i += 1) {
        cur = join(cur, parts[i]);
        let st;
        try {
          st = lstatSync(cur);
        } catch {
          return { ok: true };
        }
        if (st.isSymbolicLink() || i === parts.length - 1) {
          let realCur;
          try {
            realCur = realpathSync(cur);
          } catch {
            return { ok: false, detail: `seed 软链目标不可达: ${relPath}` };
          }
          if (!isWithinRepo(realCur)) {
            return { ok: false, detail: `seed 软链越界逃出主仓: ${relPath}` };
          }
        }
      }
      return { ok: true };
    };

    const visitedRealDirs = new Set();
    let escapedDetail = null;

    const countPath = (target) => {
      let lst;
      try {
        lst = lstatSync(target);
      } catch {
        return false;
      }
      if (lst.isSymbolicLink()) {
        let realTarget;
        try {
          realTarget = realpathSync(target);
        } catch {
          return false;
        }
        if (!isWithinRepo(realTarget)) {
          escapedDetail = `seed 内部软链越界逃出主仓: ${relative(repoReal, target) || target}`;
          return true;
        }
        let st;
        try {
          st = statSync(realTarget);
        } catch {
          return false;
        }
        if (st.isFile()) {
          totalFiles += 1;
          totalBytes += st.size;
          return totalFiles > maxFiles || totalBytes > maxBytes;
        }
        if (st.isDirectory()) {
          if (visitedRealDirs.has(realTarget)) return false;
          visitedRealDirs.add(realTarget);
          let entries;
          try {
            entries = readdirSync(realTarget, { withFileTypes: true });
          } catch {
            return false;
          }
          entries.sort((a, b) => a.name.localeCompare(b.name));
          for (const ent of entries) {
            if (countPath(join(realTarget, ent.name))) return true;
          }
        }
        return false;
      }
      if (lst.isFile()) {
        totalFiles += 1;
        totalBytes += lst.size;
        return totalFiles > maxFiles || totalBytes > maxBytes;
      }
      if (lst.isDirectory()) {
        let realDir = target;
        try {
          realDir = realpathSync(target);
        } catch {
          realDir = target;
        }
        if (visitedRealDirs.has(realDir)) return false;
        visitedRealDirs.add(realDir);
        let entries;
        try {
          entries = readdirSync(target, { withFileTypes: true });
        } catch {
          return false;
        }
        entries.sort((a, b) => a.name.localeCompare(b.name));
        for (const ent of entries) {
          if (countPath(join(target, ent.name))) return true;
        }
        return false;
      }
      return false;
    };

    for (const rawLine of String(content).split(/\r?\n/)) {
      const trimmed = rawLine.trim();
      if (!trimmed) continue;
      if (trimmed.startsWith('#')) continue;
      const norm = normalizeRelSeedPath(trimmed);
      if (!norm.ok) {
        return {
          ok: false,
          exitCode: 4,
          reason: 'invalid_worktreeinclude_path',
          detail: norm.detail,
        };
      }
      const relPath = norm.relPath;
      if (seen.has(relPath)) continue;
      seen.add(relPath);

      const src = resolve(repoReal, relPath);
      const relCheck = relative(repoReal, src);
      if (!relCheck || relCheck === '..' || relCheck.startsWith(`..${sep}`) || isAbsolute(relCheck)) {
        return {
          ok: false,
          exitCode: 4,
          reason: 'invalid_worktreeinclude_path',
          detail: `seed 源路径越界: ${relPath}`,
        };
      }
      let srcExists = existsSync(src);
      if (!srcExists) {
        try {
          lstatSync(src);
          srcExists = true;
        } catch {
          srcExists = false;
        }
      }
      if (!srcExists) {
        skipped.push({ path: relPath, reason: 'not_found' });
        continue;
      }
      const parentCheck = assertIntermediateParentsInsideRepo(relPath);
      if (!parentCheck.ok) {
        return {
          ok: false,
          exitCode: 4,
          reason: 'invalid_worktreeinclude_path',
          detail: parentCheck.detail,
        };
      }
      const ignoreRes = runGit(['-C', repoDir, 'check-ignore', '-q', '--', relPath]);
      if (!ignoreRes.ok) {
        skipped.push({ path: relPath, reason: 'not_gitignored' });
        continue;
      }
      escapedDetail = null;
      const exceeded = countPath(src);
      if (escapedDetail) {
        return {
          ok: false,
          exitCode: 4,
          reason: 'invalid_worktreeinclude_path',
          detail: escapedDetail,
        };
      }
      if (exceeded || totalFiles > maxFiles || totalBytes > maxBytes) {
        return {
          ok: false,
          exitCode: 4,
          reason: 'worktreeinclude_budget_exceeded',
          detail: `.worktreeinclude 超出预算: totalFiles=${totalFiles}/${maxFiles}, totalBytes=${totalBytes}/${maxBytes}`,
          totalFiles,
          totalBytes,
          maxFiles,
          maxBytes,
        };
      }
      seeds.push({ mode: 'copy', path: relPath });
    }

    return { ok: true, seeds, skipped, totalFiles, totalBytes };
  } catch (err) {
    return fail(4, 'worktreeinclude_failed', err?.message || String(err));
  }
}

/**
 * 执行可选 worktree 生命周期钩子（`sh -c`）。空命令或 worktree 不存在时跳过；
 * 超时/非 0 退出返回结构化失败，绝不抛异常。
 */
export function runWorktreeHook(opts = {}) {
  try {
    const o = opts && typeof opts === 'object' ? opts : {};
    const kind = (o.kind ?? o.hookKind) === 'teardown' ? 'teardown' : 'setup';
    const command = typeof o.command === 'string' ? o.command : (typeof o.cmd === 'string' ? o.cmd : '');
    const worktreeDir = typeof o.worktreeDir === 'string' ? o.worktreeDir : '';
    const repoDir = typeof o.repoDir === 'string' ? o.repoDir : '';
    const jobId = o.jobId ?? o.job ?? '';
    const port = o.port ?? o.worktreePort ?? null;
    const timeoutRaw = Number(o.timeoutMs);
    const timeoutMs = Number.isFinite(timeoutRaw) && timeoutRaw > 0
      ? timeoutRaw
      : DEFAULT_HOOK_TIMEOUT_MS;
    const env = o.env && typeof o.env === 'object' ? o.env : process.env;

    if (!command.trim()) {
      return { ok: true, skipped: true };
    }
    let worktreeExists = false;
    try {
      worktreeExists = Boolean(worktreeDir && existsSync(worktreeDir) && statSync(worktreeDir).isDirectory());
    } catch {
      worktreeExists = false;
    }
    if (!worktreeExists) {
      return { ok: true, skipped: true, reason: 'worktree_missing' };
    }

    const hookEnv = {
      ...env,
      CODINGHUB_WORKTREE_PATH: worktreeDir,
      CODINGHUB_REPO_ROOT: repoDir,
      CODINGHUB_SUBCLI_JOB: String(jobId || ''),
    };
    if (Number.isInteger(port) && port > 0) {
      hookEnv.CODINGHUB_WORKTREE_PORT = String(port);
    }

    const res = spawnSync('sh', ['-c', command], {
      cwd: worktreeDir,
      env: hookEnv,
      timeout: timeoutMs,
      encoding: 'utf8',
      maxBuffer: 4 * 1024 * 1024,
    });
    const stdout = typeof res.stdout === 'string' ? res.stdout : (res.stdout ? String(res.stdout) : '');
    const stderr = typeof res.stderr === 'string' ? res.stderr : (res.stderr ? String(res.stderr) : '');
    const timedOut = res.error?.code === 'ETIMEDOUT' || Boolean(res.signal);
    if (!res.error && res.status === 0 && !timedOut) {
      return { ok: true, skipped: false, stdout, stderr };
    }
    const lastErr = lastNonEmptyLine(stderr);
    let detail;
    if (res.error?.code === 'ETIMEDOUT') {
      detail = `worktree ${kind} hook timed out after ${timeoutMs}ms`;
    } else if (res.signal) {
      detail = `worktree ${kind} hook terminated by signal ${res.signal} (status=${res.status ?? 'null'})`;
    } else if (res.error) {
      detail = `worktree ${kind} hook failed: ${res.error.message || String(res.error)}`;
    } else {
      detail = `worktree ${kind} hook exited with status ${res.status}`;
    }
    if (lastErr) detail = `${detail}: ${lastErr}`;
    return {
      ok: false,
      exitCode: 4,
      reason: kind === 'teardown' ? 'worktree_teardown_failed' : 'worktree_setup_failed',
      detail,
      stdout,
      stderr,
      status: typeof res.status === 'number' ? res.status : null,
      signal: res.signal || null,
    };
  } catch (err) {
    const kind = opts && typeof opts === 'object' && opts.kind === 'teardown' ? 'teardown' : 'setup';
    return {
      ok: false,
      exitCode: 4,
      reason: kind === 'teardown' ? 'worktree_teardown_failed' : 'worktree_setup_failed',
      detail: err?.message || String(err),
      stdout: '',
      stderr: err?.message || String(err),
      status: null,
      signal: null,
    };
  }
}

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
    const isInsideBase = (baseReal, candidateReal) => {
      const rel = relative(baseReal, candidateReal);
      return rel === '' || (rel !== '..' && !rel.startsWith(`..${sep}`) && !isAbsolute(rel));
    };
    const validateCopyTreeSymlinks = (targetPath, visited = new Set()) => {
      let lst;
      try {
        lst = lstatSync(targetPath);
      } catch {
        return { ok: true };
      }
      if (lst.isSymbolicLink()) {
        let realTarget;
        try {
          realTarget = realpathSync(targetPath);
        } catch {
          return { ok: false, detail: `seed 内部存在失效或不可达软链: ${relative(repoReal, targetPath) || targetPath}` };
        }
        if (!isInsideBase(repoReal, realTarget)) {
          return { ok: false, detail: `seed 内部软链越界逃出主仓: ${relative(repoReal, targetPath) || targetPath}` };
        }
        return { ok: true };
      }
      if (lst.isDirectory()) {
        let realDir = targetPath;
        try {
          realDir = realpathSync(targetPath);
        } catch {
          realDir = targetPath;
        }
        if (visited.has(realDir)) return { ok: true };
        visited.add(realDir);
        let entries;
        try {
          entries = readdirSync(targetPath, { withFileTypes: true });
        } catch {
          return { ok: true };
        }
        for (const ent of entries) {
          const check = validateCopyTreeSymlinks(join(targetPath, ent.name), visited);
          if (!check.ok) return check;
        }
      }
      return { ok: true };
    };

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
      if (!srcRelCheck || srcRelCheck === '..' || srcRelCheck.startsWith(`..${sep}`) || isAbsolute(srcRelCheck)) {
        return fail(4, 'invalid_seed_path', `seed 源路径越界: ${relPath}`);
      }

      const dst = resolve(worktreeReal, relPath);
      const dstRelCheck = relative(worktreeReal, dst);
      if (!dstRelCheck || dstRelCheck === '..' || dstRelCheck.startsWith(`..${sep}`) || isAbsolute(dstRelCheck)) {
        return fail(4, 'invalid_seed_path', `seed 目标路径越界: ${relPath}`);
      }

      let srcPresent = existsSync(src);
      if (!srcPresent) {
        try {
          lstatSync(src);
          srcPresent = true;
        } catch {
          srcPresent = false;
        }
      }
      if (!srcPresent) {
        skippedSeeds.push(relPath);
        continue;
      }

      // 逐级检查中间父目录与目标自身的 realpath 是否严格位于 repoReal 内（防软链逃逸）
      const segs = relPath.split('/').filter(Boolean);
      let walkCur = repoReal;
      for (let i = 0; i < segs.length; i += 1) {
        walkCur = join(walkCur, segs[i]);
        let segReal;
        try {
          segReal = realpathSync(walkCur);
        } catch {
          return fail(4, 'invalid_seed_path', `seed 源路径不可达或软链失效: ${relPath}`);
        }
        if (!isInsideBase(repoReal, segReal)) {
          return fail(4, 'invalid_seed_path', `seed 源路径经软链越界逃出主仓: ${relPath}`);
        }
      }

      const srcReal = realpathSync(src);
      if (!isInsideBase(repoReal, srcReal)) {
        return fail(4, 'invalid_seed_path', `seed 源路径经软链越界逃出主仓: ${relPath}`);
      }

      if (item.mode === 'copy') {
        const treeCheck = validateCopyTreeSymlinks(src);
        if (!treeCheck.ok) {
          return fail(4, 'invalid_seed_path', treeCheck.detail);
        }
      }

      mkdirSync(dirname(dst), { recursive: true });
      try {
        lstatSync(dst);
        rmSync(dst, { recursive: true, force: true });
      } catch {
        // dst does not exist yet
      }

      if (item.mode === 'link') {
        const isDir = statSync(srcReal).isDirectory();
        symlinkSync(srcReal, dst, isDir ? 'dir' : 'file');
      } else {
        cpSync(src, dst, { recursive: true, force: true, dereference: false });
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
      port = null,
      setupHook = '',
      setupTimeoutMs = DEFAULT_HOOK_TIMEOUT_MS,
      includeBudget = null,
    } = opts && typeof opts === 'object' ? opts : {};
    const effectivePortInput = port ?? (opts && typeof opts === 'object' ? (opts.worktreePort ?? null) : null);
    const effectiveSetupHookInput = (typeof setupHook === 'string' && setupHook)
      ? setupHook
      : (opts && typeof opts === 'object' ? (opts.worktreeSetup ?? opts.setupCommand ?? '') : '');
    const effectiveSetupTimeoutMs = (opts && typeof opts === 'object' && opts.setupTimeoutMs === undefined && opts.hookTimeoutMs !== undefined)
      ? opts.hookTimeoutMs
      : setupTimeoutMs;
    const effectiveIncludeBudget = includeBudget
      || (opts && typeof opts === 'object' ? (opts.worktreeIncludeBudget ?? null) : null);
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

    const incRes = discoverWorktreeIncludeSeeds(repoDir, effectiveIncludeBudget || {});
    if (!incRes.ok) {
      removeWorktreeDir(repoDir, worktreeDir);
      if (branchExists(repoDir, branch)) {
        runGit(['-C', repoDir, 'branch', '-D', branch]);
      }
      return incRes;
    }
    const includeSeeds = Array.isArray(incRes.seeds) ? incRes.seeds : [];
    const includePathSet = new Set(includeSeeds.map((s) => s.path));

    const resolvedSeeds = seeds === 'auto' ? discoverDefaultSeeds(repoDir) : seeds;
    const explicitPathSet = new Set();
    if (Array.isArray(resolvedSeeds)) {
      for (const item of resolvedSeeds) {
        if (item && typeof item.path === 'string') {
          const norm = normalizeRelSeedPath(item.path);
          if (norm.ok) explicitPathSet.add(norm.relPath);
        }
      }
    }
    const mergedSeeds = [
      ...(Array.isArray(resolvedSeeds) ? resolvedSeeds : []),
      ...includeSeeds.filter((s) => !explicitPathSet.has(s.path)),
    ];
    // 非数组 resolvedSeeds 的旧行为：不播种、保持兼容（仅当无 .worktreeinclude 种子时）。
    const seedsToApply = Array.isArray(resolvedSeeds) ? mergedSeeds : includeSeeds;

    let seededPaths = [];
    let skippedSeeds = [];
    if (Array.isArray(seedsToApply) && seedsToApply.length > 0) {
      const seedRes = seedWorktree({ repoDir, worktreeDir, seeds: seedsToApply });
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

    const worktreeIncludePaths = seededPaths.filter((p) => includePathSet.has(p) && !explicitPathSet.has(p));
    const effectiveSetupHook = typeof effectiveSetupHookInput === 'string' ? effectiveSetupHookInput : '';
    let setupHookRan = false;
    if (effectiveSetupHook.trim()) {
      const hookRes = runWorktreeHook({
        kind: 'setup',
        command: effectiveSetupHook,
        worktreeDir,
        repoDir,
        jobId,
        port: effectivePortInput,
        timeoutMs: effectiveSetupTimeoutMs,
      });
      setupHookRan = Boolean(effectiveSetupHook && effectiveSetupHook.trim());
      if (!hookRes.ok) {
        removeWorktreeDir(repoDir, worktreeDir);
        if (branchExists(repoDir, branch)) {
          runGit(['-C', repoDir, 'branch', '-D', branch]);
        }
        return fail(4, 'worktree_setup_failed', hookRes.detail || 'worktree setup hook 失败');
      }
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
      worktreePort: (Number.isInteger(effectivePortInput) && effectivePortInput > 0) ? effectivePortInput : null,
      worktreeIncludePaths,
      setupHookRan,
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
      worktreePort = null,
      port = null,
      teardownHook = '',
      worktreeTeardown = '',
      teardownTimeoutMs,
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

    const baseHeadRes = runGit(['-C', repoDir, 'rev-parse', 'HEAD']);
    const baseHead = baseHeadRes.ok ? baseHeadRes.stdout.trim() || null : null;
    const currentBranch = getCurrentBranch(repoDir).branch || null;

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
    let mergedSubject = null;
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
      // B3-01 防丢代码兜底：noChanges 准备删除 worktree 与分支前，核查 worktree 是否仍有未提交/未追踪改动
      if (worktreeDir && existsSync(worktreeDir)) {
        const wtStatus = runGit(['-C', worktreeDir, 'status', '--porcelain']);
        const dirtyLines = wtStatus.ok ? wtStatus.stdout.trim().split(/\r?\n/).filter(Boolean) : [];
        if (!wtStatus.ok || dirtyLines.length > 0) {
          return fail(
            4,
            'WORKTREE_DIRTY_UNCOMMITTED',
            !wtStatus.ok
              ? '无法核查 worktree 洁净状态，已保留 worktree 与分支以防丢代码'
              : `worktree 存在 ${dirtyLines.length} 项未提交或未追踪改动，已拒绝删除 worktree 与分支以保护现场`,
            { error: 'WORKTREE_DIRTY_UNCOMMITTED', dirtyFiles: dirtyLines },
          );
        }
      }
    } else {
      mergedSubject =
        (typeof message === 'string' && message.trim()) ||
        (typeof title === 'string' && title.trim()) ||
        `subcli ${jobId}`;
      const commitRes = runGit([
        '-C',
        repoDir,
        'commit',
        '-m',
        mergedSubject,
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

    let teardownWarning;
    const effectiveTeardownHook = typeof teardownHook === 'string' && teardownHook.trim()
      ? teardownHook
      : (typeof worktreeTeardown === 'string' && worktreeTeardown.trim()
        ? worktreeTeardown
        : (opts && typeof opts === 'object' && typeof opts.teardownCommand === 'string' ? opts.teardownCommand : ''));
    const effectivePort = Number.isInteger(worktreePort) && worktreePort > 0 ? worktreePort : port;
    if (effectiveTeardownHook && typeof effectiveTeardownHook === 'string' && effectiveTeardownHook.trim()
      && worktreeDir && existsSync(worktreeDir)) {
      const tdRes = runWorktreeHook({
        kind: 'teardown',
        command: effectiveTeardownHook,
        worktreeDir,
        repoDir,
        jobId,
        port: effectivePort,
        timeoutMs: teardownTimeoutMs,
      });
      if (!tdRes.ok) {
        teardownWarning = tdRes.detail || tdRes.reason || 'worktree teardown hook 失败';
      }
    }

    removeWorktreeDir(repoDir, worktreeDir);
    if (branchExists(repoDir, targetBranch)) {
      runGit(['-C', repoDir, 'branch', '-D', targetBranch]);
    }

    const checkpoint = !noChanges && mergedSha
      ? {
        baseHead,
        mergedSha,
        branch: currentBranch,
        subject: mergedSubject,
        createdAt: new Date().toISOString(),
      }
      : null;

    return {
      ok: true,
      mergedSha,
      diffStat: stat,
      noChanges,
      baseHead,
      branch: currentBranch,
      subject: mergedSubject,
      checkpoint,
      ...(teardownWarning ? { teardownWarning } : {}),
    };
  } catch (err) {
    return fail(4, 'merge_failed', err?.message || String(err));
  }
}

/**
 * Revert a previously merged subcli job commit on the main repo.
 * Supports a side-effect-free dry run and leaves the main tree clean on conflicts.
 */
export function rollbackJob(opts = {}) {
  const rollbackFail = (exitCode, code, detail, extra = {}) => fail(exitCode, code, detail, { code, ...extra });
  try {
    const {
      repoDir,
      jobId,
      mergedSha,
      baseBranch = null,
      dryRun = false,
      message = null,
    } = opts && typeof opts === 'object' ? opts : {};

    if (!isValidJobId(jobId)) {
      return rollbackFail(4, 'invalid_job_id', `非法 jobId: ${jobId}`);
    }

    const repoCheck = verifyGitRepo(repoDir);
    if (!repoCheck.ok) {
      return rollbackFail(4, repoCheck.reason || 'not_git_repo', repoCheck.detail);
    }

    const dirtyCheck = getRepoStatusDirty(repoDir);
    if (!dirtyCheck.ok) {
      return rollbackFail(4, 'git_status_failed', dirtyCheck.detail);
    }
    if (dirtyCheck.dirty) {
      return rollbackFail(4, 'dirty_main', '主树有未提交改动，请先清理后再回滚');
    }

    if (typeof baseBranch === 'string' && baseBranch.length > 0 && baseBranch !== 'HEAD') {
      const { branch: currentBranch } = getCurrentBranch(repoDir);
      if (currentBranch !== baseBranch) {
        return rollbackFail(
          4,
          'branch_mismatch',
          `主树当前分支为 ${currentBranch || '(detached HEAD)'}，期望为 ${baseBranch}`,
          { currentBranch, baseBranch },
        );
      }
    }

    if (typeof mergedSha !== 'string' || !mergedSha || mergedSha.startsWith('-')) {
      return rollbackFail(4, 'commit_not_found', `非法回滚目标提交: ${mergedSha}`);
    }
    const verifyRes = runGit(['-C', repoDir, 'rev-parse', '--verify', `${mergedSha}^{commit}`]);
    const targetSha = verifyRes.ok ? verifyRes.stdout.trim() : '';
    if (!/^[0-9a-f]{40}$/i.test(targetSha)) {
      return rollbackFail(4, 'commit_not_found', `找不到回滚目标提交: ${mergedSha}`);
    }

    const ancestorRes = runGit(['-C', repoDir, 'merge-base', '--is-ancestor', targetSha, 'HEAD']);
    if (ancestorRes.status !== 0) {
      return rollbackFail(4, 'commit_not_in_head', `提交 ${targetSha} 不在当前 HEAD 的祖先链上`);
    }

    const parentsRes = runGit(['-C', repoDir, 'rev-list', '--parents', '-n', '1', targetSha]);
    if (!parentsRes.ok) {
      return rollbackFail(4, 'not_single_parent', parentsRes.stderr || parentsRes.stdout || '读取提交父链失败');
    }
    const parentParts = parentsRes.stdout.trim().split(/\s+/).filter(Boolean);
    if (parentParts.length !== 2) {
      return rollbackFail(
        4,
        'not_single_parent',
        `提交 ${targetSha} 不是单父提交（父提交数 ${Math.max(0, parentParts.length - 1)}），无法安全回滚`,
      );
    }
    const parentSha = parentParts[1];

    const subjectRes = runGit(['-C', repoDir, 'show', '-s', '--format=%s', targetSha]);
    const subject = subjectRes.ok ? subjectRes.stdout.trim() : '';
    const filesRes = runGit([
      '-C',
      repoDir,
      'diff-tree',
      '--no-commit-id',
      '--name-only',
      '-r',
      targetSha,
    ]);
    const files = splitNonEmptyLines(filesRes.stdout);
    const diffStatRes = runGit(['-C', repoDir, 'show', '--stat', '--format=', targetSha]);
    const diffStat = diffStatRes.ok ? lastNonEmptyLine(diffStatRes.stdout) : '';

    if (dryRun === true) {
      let cleanRevert = false;
      let conflictFiles = [];
      const treeRes = runGit([
        '-C',
        repoDir,
        'merge-tree',
        '--write-tree',
        '--name-only',
        `--merge-base=${targetSha}`,
        'HEAD',
        parentSha,
      ]);
      if (treeRes.status === 0) {
        cleanRevert = true;
      } else if (treeRes.status === 1) {
        const lines = String(treeRes.stdout || '').split(/\r?\n/);
        const collected = [];
        for (let i = 1; i < lines.length; i += 1) {
          const line = lines[i].trim();
          if (!line || line.startsWith('CONFLICT (')) break;
          collected.push(line);
        }
        if (collected.length > 0) {
          conflictFiles = collected;
        } else {
          const combined = `${treeRes.stdout || ''}\n${treeRes.stderr || ''}`;
          for (const line of combined.split(/\r?\n/)) {
            const m = line.match(/CONFLICT\s*\([^)]+\):.*?\bin\s+(.+)$/);
            if (m && m[1]) conflictFiles.push(m[1].trim());
          }
        }
      }
      return {
        ok: true,
        dryRun: true,
        mergedSha: targetSha,
        subject,
        files,
        diffStat,
        cleanRevert,
        conflictFiles,
      };
    }

    const revertRes = runGit(['-C', repoDir, 'revert', '--no-commit', targetSha]);
    const cleanupRevertState = () => {
      runGit(['-C', repoDir, 'revert', '--abort']);
      runGit(['-C', repoDir, 'reset', '--merge']);
      for (const name of ['REVERT_HEAD', 'MERGE_MSG']) {
        const statePath = join(repoDir, '.git', name);
        if (existsSync(statePath)) {
          try {
            rmSync(statePath, { force: true });
          } catch {
            // ignore
          }
        }
      }
    };
    if (!revertRes.ok) {
      const conflictFiles = extractConflictFiles(repoDir, revertRes.stdout, revertRes.stderr);
      cleanupRevertState();
      return rollbackFail(
        4,
        'revert_conflict',
        conflictFiles.length > 0
          ? `回滚冲突文件: ${conflictFiles.join(', ')}`
          : revertRes.stderr || revertRes.stdout || 'git revert 冲突',
        { conflictFiles },
      );
    }

    const cachedCheck = runGit(['-C', repoDir, 'diff', '--cached', '--quiet']);
    if (cachedCheck.status === 0) {
      runGit(['-C', repoDir, 'reset', '--quiet']);
      runGit(['-C', repoDir, 'revert', '--abort']);
      return rollbackFail(
        4,
        'already_reverted',
        `提交 ${targetSha} 的改动已被撤销，无剩余可回滚内容`,
      );
    }

    const revertSubject = (typeof message === 'string' && message.trim()) || `Revert "${subject || jobId}"`;
    const trailer = `Rollback-Subcli-Job: ${jobId}\nReverts: ${targetSha}`;
    const commitRes = runGit([
      '-C',
      repoDir,
      'commit',
      '-m',
      revertSubject,
      '-m',
      trailer,
    ]);
    if (!commitRes.ok) {
      runGit(['-C', repoDir, 'revert', '--abort']);
      runGit(['-C', repoDir, 'reset', '--merge']);
      return rollbackFail(
        4,
        'commit_failed',
        commitRes.stderr || commitRes.stdout || '提交回滚结果失败',
      );
    }

    const rollbackShaRes = runGit(['-C', repoDir, 'rev-parse', 'HEAD']);
    const rollbackSha = rollbackShaRes.ok ? rollbackShaRes.stdout.trim() || null : null;
    const revertDiffStat = rollbackSha
      ? lastNonEmptyLine(runGit(['-C', repoDir, 'show', '--stat', '--format=', rollbackSha]).stdout)
      : '';

    return {
      ok: true,
      dryRun: false,
      mergedSha: targetSha,
      rollbackSha,
      subject: revertSubject,
      files,
      diffStat: revertDiffStat,
    };
  } catch (err) {
    return rollbackFail(4, 'rollback_failed', err?.message || String(err));
  }
}

/**
 * Idempotently remove a job's worktree directory and branch.
 */
export function discardJob(opts = {}) {
  try {
    const {
      repoDir,
      worktreeDir,
      branch,
      jobId = '',
      worktreePort = null,
      port = null,
      teardownHook = '',
      worktreeTeardown = '',
      teardownTimeoutMs,
    } = opts && typeof opts === 'object' ? opts : {};
    let removedWorktree = false;
    let removedBranch = false;
    let teardownWarning;

    if (worktreeDir && existsSync(worktreeDir)) {
      removedWorktree = true;
    }
    const effectiveTeardownHook = typeof teardownHook === 'string' && teardownHook.trim()
      ? teardownHook
      : (typeof worktreeTeardown === 'string' && worktreeTeardown.trim()
        ? worktreeTeardown
        : (opts && typeof opts === 'object' && typeof opts.teardownCommand === 'string' ? opts.teardownCommand : ''));
    const effectivePort = Number.isInteger(worktreePort) && worktreePort > 0 ? worktreePort : port;
    if (effectiveTeardownHook && typeof effectiveTeardownHook === 'string' && effectiveTeardownHook.trim()
      && worktreeDir && existsSync(worktreeDir)) {
      const tdRes = runWorktreeHook({
        kind: 'teardown',
        command: effectiveTeardownHook,
        worktreeDir,
        repoDir: repoDir || '',
        jobId: jobId || (opts && typeof opts === 'object' ? (opts.job ?? '') : ''),
        port: effectivePort,
        timeoutMs: teardownTimeoutMs,
      });
      if (!tdRes.ok) {
        teardownWarning = tdRes.detail || tdRes.reason || 'worktree teardown hook 失败';
      }
    }
    removeWorktreeDir(repoDir, worktreeDir);

    if (repoDir && existsSync(repoDir) && branch && isValidBranchName(branch)) {
      if (branchExists(repoDir, branch)) {
        const del = runGit(['-C', repoDir, 'branch', '-D', branch]);
        removedBranch = del.ok;
      }
    }

    return {
      ok: true,
      removedWorktree,
      removedBranch,
      ...(teardownWarning ? { teardownWarning } : {}),
    };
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
    const teardownWarnings = [];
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

      const isMergedOrDiscarded = status === 'merged' || status === 'discarded' || status === 'rolled_back';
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
      let teardownWarning;

      const gcTeardownHook = typeof job.worktreeTeardown === 'string' && job.worktreeTeardown.trim()
        ? job.worktreeTeardown
        : (typeof job.teardownHook === 'string' ? job.teardownHook : (typeof job.teardownCommand === 'string' ? job.teardownCommand : ''));
      if (gcTeardownHook.trim() && wtDir && existsSync(wtDir)) {
        const remainingMs = deadline !== null ? Math.max(1000, deadline - Date.now()) : 15_000;
        const tdTimeout = Math.min(15_000, remainingMs);
        const tdRes = runWorktreeHook({
          kind: 'teardown',
          command: gcTeardownHook,
          worktreeDir: wtDir,
          repoDir: effectiveRepoDir || '',
          jobId,
          port: Number.isInteger(job.worktreePort) && job.worktreePort > 0 ? job.worktreePort : (job.port ?? null),
          timeoutMs: tdTimeout,
        });
        if (!tdRes.ok) {
          teardownWarning = tdRes.detail || tdRes.reason || 'worktree teardown hook 失败';
          teardownWarnings.push({ job: jobId, teardownWarning });
        }
      }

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
        ...(teardownWarning ? { teardownWarning } : {}),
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
      ...(teardownWarnings.length > 0 ? { teardownWarnings } : {}),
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
      if (Array.isArray(res.teardownWarnings) && res.teardownWarnings.length > 0) {
        merged.teardownWarnings = [...(merged.teardownWarnings || []), ...res.teardownWarnings];
      }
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
