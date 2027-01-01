//! Git worktree lifecycle: create (with `.worktreeinclude` seeding
//! budgets and setup-hook rollback), commit, squash-merge with the
//! secret gate, rollback, discard and GC. Ported from
//! `scripts/subcli/worktree.mjs` with three hardenings required by
//! the Stage 185 contract:
//! - `create_worktree` accepts an explicit repo path (the
//!   `worktree --repo` CLI flag the legacy parser rejected);
//! - the four fail-closed red lines never mutate files on failure:
//!   (1) dirty main tree, (2) merge conflict, (3) missing rollback
//!   checkpoint, (4) dirty worktree on discard/merge-cleanup;
//! - discard refuses a dirty worktree unless `force` is set.
//!
//! All git invocations use argv arrays (no shell interpolation).

use crate::error::{SubcliError, SubcliResult, codes};
use crate::jobs::{self, JobRecord};
use crate::redact::{DiffSecretHit, scan_diff_for_secrets_detailed};
use codinghub_rpc_types::subcli::{SubcliCheckpoint, SubcliJobMeta, SubcliRole};
use serde_json::{Value, json};
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::io::Write as _;
use std::net::TcpListener;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant, UNIX_EPOCH};

/// Default `.worktreeinclude` file-count budget.
pub const DEFAULT_WORKTREEINCLUDE_MAX_FILES: i64 = 5000;
/// Default `.worktreeinclude` byte budget (256 MiB).
pub const DEFAULT_WORKTREEINCLUDE_MAX_BYTES: i64 = 256 * 1024 * 1024;
/// Default hook timeout (120 s).
pub const DEFAULT_HOOK_TIMEOUT_MS: u64 = 120_000;

fn code_for_reason(reason: &str) -> &'static str {
    match reason {
        "dirty_base" | "dirty_main" => codes::DIRTY_BASE,
        "merge_conflict" | "revert_conflict" => codes::MERGE_CONFLICT,
        "secret_in_diff" | "secret_scan_failed" => codes::SECRET_GATE_BLOCKED,
        "checkpoint_missing" => codes::STATE_INVALID,
        _ => codes::STATE_INVALID,
    }
}

fn fail(reason: &str, message: impl Into<String>) -> SubcliError {
    let msg = message.into();
    match reason {
        "dirty_base" | "dirty_main" => SubcliError::dirty_base(msg).with_reason(reason),
        "merge_conflict" | "revert_conflict" => {
            SubcliError::merge_conflict(msg).with_reason(reason)
        }
        "secret_in_diff" | "secret_scan_failed" => {
            SubcliError::secret_gate_blocked(msg).with_reason(reason)
        }
        "checkpoint_missing" => SubcliError::state_invalid(msg).with_reason(reason),
        _ => SubcliError::new(code_for_reason(reason), msg, 4).with_reason(reason),
    }
}

/// Allocates a free loopback TCP port (listen(0) then release).
pub fn allocate_free_port() -> SubcliResult<u16> {
    let listener = TcpListener::bind("127.0.0.1:0")
        .map_err(|err| SubcliError::io(format!("分配 codinghub worktree 端口失败: {err}")))?;
    let port = listener
        .local_addr()
        .map(|addr| addr.port())
        .map_err(|err| SubcliError::io(err.to_string()))?;
    if port == 0 {
        return Err(SubcliError::io(
            "allocateFreePort: 未取得有效端口".to_string(),
        ));
    }
    Ok(port)
}

// ---------------------------------------------------------------------
// Git plumbing
// ---------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq)]
struct GitOut {
    ok: bool,
    status: i32,
    stdout: String,
    stderr: String,
}

fn run_git(args: &[&str], cwd: Option<&Path>) -> GitOut {
    let mut cmd = Command::new("git");
    cmd.args(args);
    if let Some(dir) = cwd {
        cmd.current_dir(dir);
    }
    match cmd.output() {
        Ok(out) => GitOut {
            ok: out.status.success(),
            status: out.status.code().unwrap_or(-1),
            stdout: String::from_utf8_lossy(&out.stdout).into_owned(),
            stderr: String::from_utf8_lossy(&out.stderr).into_owned(),
        },
        Err(err) => GitOut {
            ok: false,
            status: -1,
            stdout: String::new(),
            stderr: err.to_string(),
        },
    }
}

fn git_in(repo: &Path, args: &[&str]) -> GitOut {
    let mut full: Vec<&str> = vec!["-C"];

    // SAFETY of lifetimes: build owned strings and leak-free via owned Vec.
    let owned: Vec<String> = std::iter::once(repo.to_string_lossy().into_owned())
        .chain(args.iter().map(|a| a.to_string()))
        .collect();
    let repo_str = owned;
    let refs: Vec<&str> = repo_str.iter().map(String::as_str).collect();
    full.extend(refs);
    run_git(&full, None)
}

fn lines_non_empty(text: &str) -> Vec<String> {
    text.lines()
        .map(|l| l.trim().to_string())
        .filter(|l| !l.is_empty())
        .collect()
}

fn last_non_empty_line(text: &str) -> String {
    text.lines()
        .map(str::trim)
        .rfind(|l| !l.is_empty())
        .unwrap_or("")
        .to_string()
}

fn verify_git_repo(repo_dir: &Path) -> SubcliResult<String> {
    if !repo_dir.exists() {
        return Err(fail(
            "not_git_repo",
            format!("目录不存在或非法: {}", repo_dir.display()),
        ));
    }
    let inside = git_in(repo_dir, &["rev-parse", "--is-inside-work-tree"]);
    if !inside.ok || inside.stdout.trim() != "true" {
        return Err(fail(
            "not_git_repo",
            format!("非合法 git 仓库: {}", repo_dir.display()),
        ));
    }
    let head = git_in(repo_dir, &["rev-parse", "--verify", "HEAD"]);
    if !head.ok {
        return Err(fail(
            "no_head",
            format!("git 仓库尚无提交 (HEAD 不存在): {}", repo_dir.display()),
        ));
    }
    Ok(head.stdout.trim().to_string())
}

fn repo_status_lines(repo_dir: &Path) -> SubcliResult<Vec<String>> {
    let status = git_in(repo_dir, &["status", "--porcelain"]);
    if !status.ok {
        return Err(fail(
            "git_status_failed",
            status.stderr.clone() + &status.stdout,
        ));
    }
    Ok(lines_non_empty(&status.stdout))
}

fn repo_is_dirty(repo_dir: &Path) -> SubcliResult<bool> {
    Ok(!repo_status_lines(repo_dir)?.is_empty())
}

fn current_branch(repo_dir: &Path) -> (Option<String>, bool) {
    let sym = git_in(repo_dir, &["symbolic-ref", "--quiet", "--short", "HEAD"]);
    if sym.ok && !sym.stdout.trim().is_empty() {
        (Some(sym.stdout.trim().to_string()), false)
    } else {
        (None, true)
    }
}

fn branch_exists(repo_dir: &Path, branch: &str) -> bool {
    git_in(
        repo_dir,
        &[
            "show-ref",
            "--verify",
            "--quiet",
            &format!("refs/heads/{branch}"),
        ],
    )
    .ok
}

fn branch_name_valid_in(repo_dir: &Path, branch: &str) -> bool {
    if branch.is_empty() || branch.starts_with('-') || branch.contains('\0') {
        return false;
    }
    git_in(repo_dir, &["check-ref-format", "--branch", branch]).ok
}

fn remove_worktree_dir(repo_dir: Option<&Path>, worktree_dir: &Path) {
    if let Some(repo) = repo_dir
        && repo.exists()
    {
        let _ = git_in(
            repo,
            &[
                "worktree",
                "remove",
                "--force",
                &worktree_dir.to_string_lossy(),
            ],
        );
    }
    if worktree_dir.exists() {
        let _ = fs::remove_dir_all(worktree_dir);
    }
    if let Some(repo) = repo_dir
        && repo.exists()
    {
        let _ = git_in(repo, &["worktree", "prune"]);
    }
}

/// Branch name for a job: `subcli/<job>`.
pub fn branch_name_for(job_id: &str) -> String {
    format!("subcli/{job_id}")
}

fn is_valid_job_id_loose(job_id: &str) -> bool {
    !job_id.is_empty()
        && job_id != "."
        && job_id != ".."
        && !job_id.starts_with('-')
        && job_id
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '.' || c == '_' || c == '-')
}

// ---------------------------------------------------------------------
// Seed path handling
// ---------------------------------------------------------------------

fn normalize_rel_seed_path(raw_path: &str) -> Result<String, String> {
    if raw_path.contains('\0') {
        return Err(format!("非法 seed path: {raw_path}"));
    }
    let trimmed = raw_path.trim();
    if trimmed.is_empty() {
        return Err(format!("非法空 seed path: {raw_path}"));
    }
    if Path::new(trimmed).is_absolute() || trimmed.starts_with('/') || trimmed.starts_with('\\') {
        return Err(format!("seed path 不允许为绝对路径: {raw_path}"));
    }
    let segments: Vec<&str> = trimmed
        .split(['/', '\\'])
        .filter(|s| !s.is_empty())
        .collect();
    if segments.is_empty() {
        return Err(format!("非法空 seed path: {raw_path}"));
    }
    for seg in &segments {
        if *seg == ".." || *seg == "." {
            return Err(format!("seed path 不允许包含 . 或 ..: {raw_path}"));
        }
    }
    Ok(segments.join("/"))
}

fn is_within_base(base_real: &Path, candidate_real: &Path) -> bool {
    candidate_real == base_real || candidate_real.starts_with(base_real)
}

fn canonical_or_err(path: &Path) -> Option<PathBuf> {
    fs::canonicalize(path).ok()
}

/// One seed entry (`link` symlink or `copy` tree copy).
#[derive(Debug, Clone, PartialEq)]
pub struct Seed {
    /// `link` or `copy`.
    pub mode: String,
    /// Relative path inside the repo.
    pub path: String,
}

impl From<crate::jobs::WorktreeSeed> for Seed {
    fn from(value: crate::jobs::WorktreeSeed) -> Self {
        Seed {
            mode: value.mode,
            path: value.path,
        }
    }
}

/// Seed selection for create_worktree.
#[derive(Debug, Clone, PartialEq)]
pub enum SeedSelection {
    /// Explicit seed list (possibly empty).
    List(Vec<Seed>),
    /// Auto-discover `node_modules` links (depth <= 3).
    Auto,
}

impl Default for SeedSelection {
    fn default() -> Self {
        SeedSelection::List(Vec::new())
    }
}

/// `.worktreeinclude` budgets.
#[derive(Debug, Clone, PartialEq)]
pub struct IncludeBudget {
    /// Max files.
    pub max_files: i64,
    /// Max bytes.
    pub max_bytes: i64,
}

impl Default for IncludeBudget {
    fn default() -> Self {
        Self {
            max_files: DEFAULT_WORKTREEINCLUDE_MAX_FILES,
            max_bytes: DEFAULT_WORKTREEINCLUDE_MAX_BYTES,
        }
    }
}

/// Result of `.worktreeinclude` discovery.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct IncludeDiscovery {
    /// Accepted copy seeds.
    pub seeds: Vec<Seed>,
    /// Skipped entries `{path, reason}` as JSON values.
    pub skipped: Vec<Value>,
    /// Counted files.
    pub total_files: i64,
    /// Counted bytes.
    pub total_bytes: i64,
}

/// Discovers and validates `.worktreeinclude` seeds with hard
/// file/byte budgets and symlink-escape checks (legacy port). Only
/// gitignored existing paths are seeded.
pub fn discover_worktree_include_seeds(
    repo_dir: &Path,
    budget: &IncludeBudget,
) -> SubcliResult<IncludeDiscovery> {
    let mut discovery = IncludeDiscovery::default();
    if !repo_dir.exists() || !repo_dir.is_dir() {
        return Ok(discovery);
    }
    let Some(repo_real) = canonical_or_err(repo_dir) else {
        return Ok(discovery);
    };
    let include_path = repo_real.join(".worktreeinclude");
    if !include_path.exists() {
        return Ok(discovery);
    }
    let Ok(content) = fs::read_to_string(&include_path) else {
        return Ok(discovery);
    };
    let mut seen: BTreeSet<String> = BTreeSet::new();
    let mut visited_real_dirs: BTreeSet<PathBuf> = BTreeSet::new();
    for raw_line in content.lines() {
        let trimmed = raw_line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        let rel_path = normalize_rel_seed_path(trimmed)
            .map_err(|detail| fail("invalid_worktreeinclude_path", detail))?;
        if !seen.insert(rel_path.clone()) {
            continue;
        }
        let src = repo_real.join(&rel_path);
        if !src.exists() && fs::symlink_metadata(&src).is_err() {
            discovery
                .skipped
                .push(json!({ "path": rel_path, "reason": "not_found" }));
            continue;
        }
        // Intermediate parents / target must stay inside the repo.
        let mut walk_cur = repo_real.clone();
        let mut escaped: Option<String> = None;
        for seg in rel_path.split('/') {
            walk_cur = walk_cur.join(seg);
            match canonical_or_err(&walk_cur) {
                Some(real_cur) => {
                    if !is_within_base(&repo_real, &real_cur) {
                        escaped = Some(format!("seed 软链越界逃出主仓: {rel_path}"));
                        break;
                    }
                }
                None => {
                    escaped = Some(format!("seed 软链目标不可达: {rel_path}"));
                    break;
                }
            }
        }
        if let Some(detail) = escaped {
            return Err(fail("invalid_worktreeinclude_path", detail));
        }
        let ignore = git_in(repo_dir, &["check-ignore", "-q", "--", &rel_path]);
        if !ignore.ok {
            discovery
                .skipped
                .push(json!({ "path": rel_path, "reason": "not_gitignored" }));
            continue;
        }
        let (files, bytes, escape_detail) =
            count_seed_path(&src, &repo_real, &mut visited_real_dirs);
        if let Some(detail) = escape_detail {
            return Err(fail("invalid_worktreeinclude_path", detail));
        }
        discovery.total_files += files;
        discovery.total_bytes += bytes;
        if discovery.total_files > budget.max_files || discovery.total_bytes > budget.max_bytes {
            let err = fail(
                "worktreeinclude_budget_exceeded",
                format!(
                    ".worktreeinclude 超出预算: totalFiles={}/{} totalBytes={}/{}",
                    discovery.total_files,
                    budget.max_files,
                    discovery.total_bytes,
                    budget.max_bytes
                ),
            )
            .with_details(json!({
                "totalFiles": discovery.total_files,
                "totalBytes": discovery.total_bytes,
                "maxFiles": budget.max_files,
                "maxBytes": budget.max_bytes,
            }));
            return Err(err);
        }
        discovery.seeds.push(Seed {
            mode: "copy".to_string(),
            path: rel_path.clone(),
        });
    }
    Ok(discovery)
}

/// Counts (files, bytes) under a seed path, following symlinks only
/// when they stay inside the repo; reports escapes.
fn count_seed_path(
    target: &Path,
    repo_real: &Path,
    visited_real_dirs: &mut BTreeSet<PathBuf>,
) -> (i64, i64, Option<String>) {
    let Ok(lst) = fs::symlink_metadata(target) else {
        return (0, 0, None);
    };
    let ft = lst.file_type();
    if ft.is_symlink() {
        let Some(real_target) = canonical_or_err(target) else {
            return (
                0,
                0,
                Some(format!("seed 内部软链越界逃出主仓: {}", target.display())),
            );
        };
        if !is_within_base(repo_real, &real_target) {
            return (
                0,
                0,
                Some(format!("seed 内部软链越界逃出主仓: {}", target.display())),
            );
        }
        if real_target.is_file() {
            let bytes = fs::metadata(&real_target)
                .map(|m| m.len() as i64)
                .unwrap_or(0);
            return (1, bytes, None);
        }
        if real_target.is_dir() {
            return count_dir_tree(&real_target, repo_real, visited_real_dirs);
        }
        return (0, 0, None);
    }
    if ft.is_file() {
        return (1, lst.len() as i64, None);
    }
    if ft.is_dir() {
        let real_dir = canonical_or_err(target).unwrap_or_else(|| target.to_path_buf());
        count_dir_tree_at(target, &real_dir, repo_real, visited_real_dirs)
    } else {
        (0, 0, None)
    }
}

fn count_dir_tree(
    real_dir: &Path,
    repo_real: &Path,
    visited: &mut BTreeSet<PathBuf>,
) -> (i64, i64, Option<String>) {
    count_dir_tree_at(real_dir, real_dir, repo_real, visited)
}

fn count_dir_tree_at(
    dir: &Path,
    real_dir: &Path,
    repo_real: &Path,
    visited: &mut BTreeSet<PathBuf>,
) -> (i64, i64, Option<String>) {
    if !visited.insert(real_dir.to_path_buf()) {
        return (0, 0, None);
    }
    let mut files = 0i64;
    let mut bytes = 0i64;
    let Ok(entries) = fs::read_dir(dir) else {
        return (0, 0, None);
    };
    let mut entries: Vec<_> = entries.flatten().collect();
    entries.sort_by_key(|e| e.file_name());
    for entry in entries {
        let path = entry.path();
        let (f, b, escape) = count_seed_path(&path, repo_real, visited);
        if let Some(detail) = escape {
            return (files, bytes, Some(detail));
        }
        files += f;
        bytes += b;
    }
    (files, bytes, None)
}

/// Discovers `node_modules` link seeds up to depth 3 (legacy
/// `discoverDefaultSeeds`).
pub fn discover_default_seeds(repo_dir: &Path, max_depth: usize) -> Vec<Seed> {
    let mut seeds = Vec::new();
    if !repo_dir.exists() {
        return seeds;
    }
    fn walk(dir: &Path, rel_prefix: &str, depth: usize, max_depth: usize, seeds: &mut Vec<Seed>) {
        if depth > max_depth {
            return;
        }
        let Ok(entries) = fs::read_dir(dir) else {
            return;
        };
        let mut entries: Vec<_> = entries.flatten().collect();
        entries.sort_by_key(|e| e.file_name());
        for entry in entries {
            let name = entry.file_name().to_string_lossy().into_owned();
            if name == ".git" {
                continue;
            }
            let path = entry.path();
            let Ok(ft) = entry.file_type() else { continue };
            let is_dir = ft.is_dir() || (ft.is_symlink() && path.is_dir());
            if !is_dir {
                continue;
            }
            let rel = if rel_prefix.is_empty() {
                name.clone()
            } else {
                format!("{rel_prefix}/{name}")
            };
            if name == "node_modules" {
                seeds.push(Seed {
                    mode: "link".to_string(),
                    path: rel,
                });
                continue;
            }
            if depth < max_depth {
                walk(&path, &rel, depth + 1, max_depth, seeds);
            }
        }
    }
    walk(repo_dir, "", 1, max_depth, &mut seeds);
    seeds
}

fn validate_copy_tree_symlinks(
    target: &Path,
    repo_real: &Path,
    visited: &mut BTreeSet<PathBuf>,
) -> Result<(), String> {
    let Ok(lst) = fs::symlink_metadata(target) else {
        return Ok(());
    };
    if lst.file_type().is_symlink() {
        let Some(real) = canonical_or_err(target) else {
            return Err(format!(
                "seed 内部存在失效或不可达软链: {}",
                repo_real
                    .to_path_buf()
                    .join(target.file_name().unwrap_or_default())
                    .display()
            ));
        };
        if !is_within_base(repo_real, &real) {
            return Err(format!("seed 内部软链越界逃出主仓: {}", target.display()));
        }
        return Ok(());
    }
    if lst.is_dir() {
        let real_dir = canonical_or_err(target).unwrap_or_else(|| target.to_path_buf());
        if !visited.insert(real_dir) {
            return Ok(());
        }
        if let Ok(entries) = fs::read_dir(target) {
            for entry in entries.flatten() {
                validate_copy_tree_symlinks(&entry.path(), repo_real, visited)?;
            }
        }
    }
    Ok(())
}

fn copy_tree(src: &Path, dst: &Path) -> SubcliResult<()> {
    let lst = fs::symlink_metadata(src)?;
    if lst.file_type().is_symlink() {
        let target = fs::read_link(src)?;
        if dst.exists() || fs::symlink_metadata(dst).is_ok() {
            let _ = fs::remove_file(dst);
        }
        #[cfg(unix)]
        std::os::unix::fs::symlink(&target, dst)?;
        Ok(())
    } else if lst.is_dir() {
        fs::create_dir_all(dst)?;
        for entry in fs::read_dir(src)?.flatten() {
            copy_tree(&entry.path(), &dst.join(entry.file_name()))?;
        }
        Ok(())
    } else {
        if let Some(parent) = dst.parent() {
            fs::create_dir_all(parent)?;
        }
        fs::copy(src, dst)?;
        Ok(())
    }
}

/// Seeds a worktree from repo paths (`link` = symlink, `copy` =
/// recursive copy preserving inner symlinks). Returns
/// `(seeded_paths, skipped_paths)`.
pub fn seed_worktree(
    repo_dir: &Path,
    worktree_dir: &Path,
    seeds: &[Seed],
) -> SubcliResult<(Vec<String>, Vec<String>)> {
    if !repo_dir.exists() {
        return Err(fail(
            "invalid_repo_dir",
            format!("repoDir 不存在: {}", repo_dir.display()),
        ));
    }
    if !worktree_dir.exists() {
        return Err(fail(
            "invalid_worktree_dir",
            format!("worktreeDir 不存在: {}", worktree_dir.display()),
        ));
    }
    let repo_real = canonical_or_err(repo_dir).unwrap_or_else(|| repo_dir.to_path_buf());
    let worktree_real =
        canonical_or_err(worktree_dir).unwrap_or_else(|| worktree_dir.to_path_buf());
    let mut seeded: Vec<String> = Vec::new();
    let mut skipped: Vec<String> = Vec::new();
    for seed in seeds {
        if seed.mode != "link" && seed.mode != "copy" {
            return Err(fail(
                "invalid_seed_mode",
                format!("不支持的 seed mode: {}", seed.mode),
            ));
        }
        let rel_path = normalize_rel_seed_path(&seed.path)
            .map_err(|detail| fail("invalid_seed_path", detail))?;
        let src = repo_real.join(&rel_path);
        if !src.exists() && fs::symlink_metadata(&src).is_err() {
            skipped.push(rel_path);
            continue;
        }
        // Every path segment must resolve inside the repo (symlink-escape guard).
        let mut walk_cur = repo_real.clone();
        for seg in rel_path.split('/') {
            walk_cur = walk_cur.join(seg);
            let Some(real_cur) = canonical_or_err(&walk_cur) else {
                return Err(fail(
                    "invalid_seed_path",
                    format!("seed 源路径不可达或软链失效: {rel_path}"),
                ));
            };
            if !is_within_base(&repo_real, &real_cur) {
                return Err(fail(
                    "invalid_seed_path",
                    format!("seed 源路径经软链越界逃出主仓: {rel_path}"),
                ));
            }
        }
        if seed.mode == "copy" {
            let mut visited: BTreeSet<PathBuf> = BTreeSet::new();
            validate_copy_tree_symlinks(&src, &repo_real, &mut visited)
                .map_err(|detail| fail("invalid_seed_path", detail))?;
        }
        let dst = worktree_real.join(&rel_path);
        if let Some(parent) = dst.parent() {
            fs::create_dir_all(parent)?;
        }
        if fs::symlink_metadata(&dst).is_ok() {
            if dst.is_dir() && !dst.is_symlink() {
                fs::remove_dir_all(&dst)?;
            } else {
                let _ = fs::remove_file(&dst);
            }
        }
        if seed.mode == "link" {
            let src_real = canonical_or_err(&src).unwrap_or_else(|| src.clone());
            #[cfg(unix)]
            std::os::unix::fs::symlink(&src_real, &dst)
                .map_err(|err| SubcliError::io(err.to_string()))?;
            #[cfg(not(unix))]
            {
                let _ = src_real;
                return Err(fail(
                    "invalid_seed_mode",
                    "link seeds require unix".to_string(),
                ));
            }
        } else {
            copy_tree(&src, &dst)?;
        }
        seeded.push(rel_path);
    }
    Ok((seeded, skipped))
}

// ---------------------------------------------------------------------
// Hooks
// ---------------------------------------------------------------------

/// Hook kind.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HookKind {
    /// Setup hook (create).
    Setup,
    /// Teardown hook (merge/discard/gc).
    Teardown,
}

/// Hook execution result.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct HookResult {
    /// Whether the hook succeeded (or was skipped).
    pub ok: bool,
    /// Whether it was skipped (empty command / missing worktree).
    pub skipped: bool,
    /// Captured stdout.
    pub stdout: String,
    /// Captured stderr.
    pub stderr: String,
    /// Failure detail.
    pub detail: String,
    /// Exit status when known.
    pub status: Option<i32>,
}

/// Runs a `sh -c` worktree hook with a timeout, in the worktree dir,
/// with `CODINGHUB_WORKTREE_PATH` / `CODINGHUB_REPO_ROOT` /
/// `CODINGHUB_SUBCLI_JOB` / `CODINGHUB_WORKTREE_PORT` env injected.
#[allow(clippy::too_many_arguments)]
pub fn run_worktree_hook(
    kind: HookKind,
    command: &str,
    worktree_dir: &Path,
    repo_dir: &Path,
    job_id: &str,
    port: Option<u16>,
    timeout_ms: u64,
    base_env: &BTreeMap<String, String>,
) -> HookResult {
    if command.trim().is_empty() {
        return HookResult {
            ok: true,
            skipped: true,
            ..Default::default()
        };
    }
    if !worktree_dir.is_dir() {
        return HookResult {
            ok: true,
            skipped: true,
            detail: "worktree_missing".to_string(),
            ..Default::default()
        };
    }
    let mut cmd = Command::new("sh");
    cmd.args(["-c", command])
        .current_dir(worktree_dir)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    for (k, v) in base_env {
        cmd.env(k, v);
    }
    cmd.env("CODINGHUB_WORKTREE_PATH", worktree_dir);
    cmd.env("CODINGHUB_REPO_ROOT", repo_dir);
    cmd.env("CODINGHUB_SUBCLI_JOB", job_id);
    if let Some(p) = port.filter(|p| *p > 0) {
        cmd.env("CODINGHUB_WORKTREE_PORT", p.to_string());
    }
    let timeout = Duration::from_millis(if timeout_ms == 0 {
        DEFAULT_HOOK_TIMEOUT_MS
    } else {
        timeout_ms
    });
    let mut child = match cmd.spawn() {
        Ok(c) => c,
        Err(err) => {
            return HookResult {
                ok: false,
                detail: format!("worktree {} hook failed: {err}", kind_str(kind)),
                stderr: err.to_string(),
                ..Default::default()
            };
        }
    };
    // Drain stdout/stderr on helper threads to avoid pipe deadlock.
    let mut stdout_handle = child.stdout.take();
    let stdout_thread = std::thread::spawn(move || {
        use std::io::Read as _;
        let mut buf = String::new();
        if let Some(mut pipe) = stdout_handle.take() {
            let _ = pipe.read_to_string(&mut buf);
        }
        buf
    });
    let mut stderr_handle = child.stderr.take();
    let stderr_thread = std::thread::spawn(move || {
        use std::io::Read as _;
        let mut buf = String::new();
        if let Some(mut pipe) = stderr_handle.take() {
            let _ = pipe.read_to_string(&mut buf);
        }
        buf
    });
    let started = Instant::now();
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break Some(status),
            Ok(None) => {
                if started.elapsed() >= timeout {
                    let _ = child.kill();
                    let _ = child.wait();
                    break None;
                }
                std::thread::sleep(Duration::from_millis(10));
            }
            Err(_) => {
                let _ = child.kill();
                break None;
            }
        }
    };
    let stdout = stdout_thread.join().unwrap_or_default();
    let stderr = stderr_thread.join().unwrap_or_default();
    match status {
        Some(s) if s.success() => HookResult {
            ok: true,
            skipped: false,
            stdout,
            stderr,
            ..Default::default()
        },
        Some(s) => {
            let last_err = last_non_empty_line(&stderr);
            let mut detail = format!(
                "worktree {} hook exited with status {}",
                kind_str(kind),
                s.code()
                    .map(|c| c.to_string())
                    .unwrap_or_else(|| "null".to_string())
            );
            if !last_err.is_empty() {
                detail = format!("{detail}: {last_err}");
            }
            HookResult {
                ok: false,
                stdout,
                stderr,
                detail,
                status: s.code(),
                ..Default::default()
            }
        }
        None => HookResult {
            ok: false,
            stdout,
            stderr,
            detail: format!(
                "worktree {} hook timed out after {}ms",
                kind_str(kind),
                timeout.as_millis()
            ),
            ..Default::default()
        },
    }
}

fn kind_str(kind: HookKind) -> &'static str {
    match kind {
        HookKind::Setup => "setup",
        HookKind::Teardown => "teardown",
    }
}

// ---------------------------------------------------------------------
// Create / commit
// ---------------------------------------------------------------------

/// Options for [`create_worktree`].
#[derive(Debug, Clone)]
pub struct CreateWorktreeOpts {
    /// Project root (worktree parent `work/subcli/worktrees`).
    pub project_root: PathBuf,
    /// Repository directory (explicit `--repo` support).
    pub repo_dir: PathBuf,
    /// Job id.
    pub job_id: String,
    /// Allow spawning from a dirty base.
    pub allow_dirty_base: bool,
    /// Seeds (explicit list or auto).
    pub seeds: SeedSelection,
    /// Allocated dev port.
    pub port: Option<u16>,
    /// Setup hook command.
    pub setup_hook: String,
    /// Setup timeout ms.
    pub setup_timeout_ms: u64,
    /// `.worktreeinclude` budgets.
    pub include_budget: IncludeBudget,
    /// Base env for hooks.
    pub base_env: BTreeMap<String, String>,
}

/// Successful create result.
#[derive(Debug, Clone, PartialEq)]
pub struct CreateWorktreeResult {
    /// Worktree directory.
    pub worktree_dir: PathBuf,
    /// Branch name.
    pub branch: String,
    /// Base commit sha.
    pub base_sha: String,
    /// Base branch (None when detached).
    pub base_branch: Option<String>,
    /// Whether HEAD was detached.
    pub detached_head: bool,
    /// Whether the base was dirty (allowed).
    pub dirty_base: bool,
    /// Seeded relative paths.
    pub seeded_paths: Vec<String>,
    /// Skipped seed paths.
    pub skipped_seeds: Vec<String>,
    /// Effective port.
    pub worktree_port: Option<u16>,
    /// Paths seeded from `.worktreeinclude` only.
    pub worktree_include_paths: Vec<String>,
    /// Whether the setup hook ran.
    pub setup_hook_ran: bool,
}

fn rollback_created_worktree(repo_dir: &Path, worktree_dir: &Path, branch: &str) {
    remove_worktree_dir(Some(repo_dir), worktree_dir);
    if branch_exists(repo_dir, branch) {
        let _ = git_in(repo_dir, &["branch", "-D", branch]);
    }
}

/// Creates an isolated worktree + branch `subcli/<job>` from repo HEAD.
/// Red line 1: a dirty base without `allow_dirty_base` fails closed
/// (exit 4, code `DIRTY_BASE`, reason `dirty_base`) before any git
/// mutation. Seed/setup failures roll back the worktree and branch.
pub fn create_worktree(opts: &CreateWorktreeOpts) -> SubcliResult<CreateWorktreeResult> {
    if opts.project_root.as_os_str().is_empty() {
        return Err(fail("invalid_args", "缺少 projectRoot"));
    }
    if !is_valid_job_id_loose(&opts.job_id) {
        return Err(fail(
            "invalid_job_id",
            format!("非法 jobId: {}", opts.job_id),
        ));
    }
    let head_sha = verify_git_repo(&opts.repo_dir)?;
    let dirty = repo_is_dirty(&opts.repo_dir)?;
    if dirty && !opts.allow_dirty_base {
        return Err(fail(
            "dirty_base",
            "主树有未提交改动，请先提交或加 --allow-dirty-base",
        ));
    }
    let (base_branch, detached_head) = current_branch(&opts.repo_dir);
    let worktree_dir = jobs::worktree_dir_for(&opts.project_root, &opts.job_id);
    let branch = branch_name_for(&opts.job_id);
    if worktree_dir.exists() {
        return Err(fail(
            "worktree_exists",
            format!("worktree 目录已存在: {}", worktree_dir.display()),
        ));
    }
    if branch_exists(&opts.repo_dir, &branch) {
        return Err(fail("branch_exists", format!("分支已存在: {branch}")));
    }
    if let Some(parent) = worktree_dir.parent() {
        fs::create_dir_all(parent)?;
    }
    let add = git_in(
        &opts.repo_dir,
        &[
            "worktree",
            "add",
            "-b",
            &branch,
            &worktree_dir.to_string_lossy(),
            "HEAD",
        ],
    );
    if !add.ok {
        return Err(fail(
            "worktree_add_failed",
            if add.stderr.is_empty() {
                add.stdout.clone()
            } else {
                add.stderr.clone()
            },
        ));
    }
    let discovery = match discover_worktree_include_seeds(&opts.repo_dir, &opts.include_budget) {
        Ok(d) => d,
        Err(err) => {
            rollback_created_worktree(&opts.repo_dir, &worktree_dir, &branch);
            return Err(err);
        }
    };
    let include_path_set: BTreeSet<String> =
        discovery.seeds.iter().map(|s| s.path.clone()).collect();
    let resolved_seeds: Vec<Seed> = match &opts.seeds {
        SeedSelection::Auto => discover_default_seeds(&opts.repo_dir, 3),
        SeedSelection::List(list) => list.clone(),
    };
    let explicit_path_set: BTreeSet<String> = resolved_seeds
        .iter()
        .filter_map(|s| normalize_rel_seed_path(&s.path).ok())
        .collect();
    let mut merged: Vec<Seed> = resolved_seeds.clone();
    for seed in &discovery.seeds {
        if !explicit_path_set.contains(&seed.path) {
            merged.push(seed.clone());
        }
    }
    let (mut seeded_paths, mut skipped_seeds) = (Vec::new(), Vec::new());
    if !merged.is_empty() {
        match seed_worktree(&opts.repo_dir, &worktree_dir, &merged) {
            Ok((seeded, skipped)) => {
                seeded_paths = seeded;
                skipped_seeds = skipped;
            }
            Err(err) => {
                rollback_created_worktree(&opts.repo_dir, &worktree_dir, &branch);
                return Err(err);
            }
        }
    }
    let worktree_include_paths: Vec<String> = seeded_paths
        .iter()
        .filter(|p| include_path_set.contains(*p) && !explicit_path_set.contains(*p))
        .cloned()
        .collect();
    let mut setup_hook_ran = false;
    if !opts.setup_hook.trim().is_empty() {
        setup_hook_ran = true;
        let hook = run_worktree_hook(
            HookKind::Setup,
            &opts.setup_hook,
            &worktree_dir,
            &opts.repo_dir,
            &opts.job_id,
            opts.port,
            opts.setup_timeout_ms,
            &opts.base_env,
        );
        if !hook.ok {
            rollback_created_worktree(&opts.repo_dir, &worktree_dir, &branch);
            return Err(fail(
                "worktree_setup_failed",
                if hook.detail.is_empty() {
                    "worktree setup hook 失败".to_string()
                } else {
                    hook.detail.clone()
                },
            ));
        }
    }
    Ok(CreateWorktreeResult {
        worktree_dir,
        branch,
        base_sha: head_sha,
        base_branch,
        detached_head,
        dirty_base: dirty,
        seeded_paths,
        skipped_seeds,
        worktree_port: opts.port.filter(|p| *p > 0),
        worktree_include_paths,
        setup_hook_ran,
    })
}

/// Options for [`commit_worktree`].
#[derive(Debug, Clone)]
pub struct CommitWorktreeOpts {
    /// Worktree directory.
    pub worktree_dir: PathBuf,
    /// Job id.
    pub job_id: String,
    /// Subcli display name for the commit identity.
    pub subcli_name: String,
    /// Commit title.
    pub title: String,
    /// Seeded paths to keep out of the commit.
    pub seeded_paths: Vec<String>,
}

/// Commit result.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct CommitWorktreeResult {
    /// Whether a commit was created.
    pub committed: bool,
    /// Commit sha when committed.
    pub commit_sha: Option<String>,
    /// Diff stat summary line.
    pub diff_stat: String,
    /// Changed files.
    pub changed_files: Vec<String>,
}

/// Commits worktree changes, always excluding seeded paths from the
/// index (legacy `commitWorktree`).
pub fn commit_worktree(opts: &CommitWorktreeOpts) -> SubcliResult<CommitWorktreeResult> {
    if !is_valid_job_id_loose(&opts.job_id) {
        return Err(fail(
            "invalid_job_id",
            format!("非法 jobId: {}", opts.job_id),
        ));
    }
    verify_git_repo(&opts.worktree_dir)?;
    let add = git_in(&opts.worktree_dir, &["add", "-A"]);
    if !add.ok {
        return Err(fail(
            "git_add_failed",
            first_non_empty(&add.stderr, &add.stdout, "git add -A 失败"),
        ));
    }
    let mut normalized_seeds: Vec<String> = Vec::new();
    for raw in &opts.seeded_paths {
        let rel =
            normalize_rel_seed_path(raw).map_err(|detail| fail("invalid_seed_path", detail))?;
        normalized_seeds.push(rel.clone());
        let reset = git_in(&opts.worktree_dir, &["reset", "-q", "--", &rel]);
        if !reset.ok {
            return Err(fail(
                "git_reset_seed_failed",
                first_non_empty(
                    &reset.stderr,
                    &reset.stdout,
                    &format!("取消暂存播种路径失败: {rel}"),
                ),
            ));
        }
    }
    if !normalized_seeds.is_empty() {
        let cached = git_in(&opts.worktree_dir, &["diff", "--cached", "--name-only"]);
        if cached.ok {
            for f in lines_non_empty(&cached.stdout) {
                if normalized_seeds
                    .iter()
                    .any(|s| f == *s || f.starts_with(&format!("{s}/")))
                {
                    let _ = git_in(&opts.worktree_dir, &["reset", "-q", "--", &f]);
                }
            }
        }
    }
    let staged_after = git_in(&opts.worktree_dir, &["diff", "--cached", "--name-only"]);
    if !staged_after.ok {
        return Err(fail(
            "git_diff_failed",
            first_non_empty(&staged_after.stderr, &staged_after.stdout, "git diff 失败"),
        ));
    }
    let staged_files = lines_non_empty(&staged_after.stdout);
    if staged_files.is_empty() {
        return Ok(CommitWorktreeResult::default());
    }
    let clean_subcli = sanitize_commit_field(&opts.subcli_name, "subcli");
    let clean_title = sanitize_title_field(
        if opts.title.trim().is_empty() {
            &opts.job_id
        } else {
            &opts.title
        },
        &opts.job_id,
    );
    let commit = git_in(
        &opts.worktree_dir,
        &[
            "-c",
            &format!("user.name=subcli {clean_subcli}"),
            "-c",
            "user.email=subcli@codinghub.localhost",
            "commit",
            "-m",
            &format!("subcli {}: {clean_title}", opts.job_id),
            "-m",
            &format!("Subcli-Job: {}", opts.job_id),
        ],
    );
    if !commit.ok {
        return Err(fail(
            "commit_failed",
            first_non_empty(&commit.stderr, &commit.stdout, "git commit 失败"),
        ));
    }
    let sha_out = git_in(&opts.worktree_dir, &["rev-parse", "HEAD"]);
    let commit_sha = sha_out.ok.then(|| sha_out.stdout.trim().to_string());
    let (diff_stat, changed_files) = match &commit_sha {
        Some(sha) => {
            let stat = git_in(&opts.worktree_dir, &["show", "--stat", "--format=", sha]);
            let names = git_in(
                &opts.worktree_dir,
                &["show", "--name-only", "--format=", sha],
            );
            (
                if stat.ok {
                    last_non_empty_line(&stat.stdout)
                } else {
                    String::new()
                },
                if names.ok {
                    lines_non_empty(&names.stdout)
                } else {
                    staged_files.clone()
                },
            )
        }
        None => (String::new(), staged_files.clone()),
    };
    Ok(CommitWorktreeResult {
        committed: true,
        commit_sha,
        diff_stat,
        changed_files,
    })
}

fn sanitize_commit_field(value: &str, fallback: &str) -> String {
    let cleaned: String = value
        .chars()
        .map(|c| {
            if matches!(c, '\r' | '\n' | '<' | '>') {
                ' '
            } else {
                c
            }
        })
        .collect::<String>()
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ");
    if cleaned.is_empty() {
        fallback.to_string()
    } else {
        cleaned
    }
}

fn sanitize_title_field(value: &str, fallback: &str) -> String {
    let cleaned: String = value
        .chars()
        .map(|c| if c == '\r' || c == '\n' { ' ' } else { c })
        .collect::<String>()
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ");
    if cleaned.is_empty() {
        fallback.to_string()
    } else {
        cleaned
    }
}

fn first_non_empty(a: &str, b: &str, fallback: &str) -> String {
    if !a.trim().is_empty() {
        a.trim().to_string()
    } else if !b.trim().is_empty() {
        b.trim().to_string()
    } else {
        fallback.to_string()
    }
}

/// Whether the worktree has pending (incl. untracked) changes.
pub fn worktree_has_pending_changes(worktree_dir: &Path) -> SubcliResult<bool> {
    verify_git_repo(worktree_dir)?;
    repo_is_dirty(worktree_dir)
}

/// Normalizes a seeded path for dirty-check exclusion (relative,
/// `/`-joined, no trailing slash); un-normalizable raw values fall
/// back to a trimmed relative form.
fn normalize_seed_for_dirty(raw: &str) -> Option<String> {
    if let Ok(rel) = normalize_rel_seed_path(raw) {
        return Some(rel);
    }
    let trimmed = raw.trim().replace('\\', "/");
    let trimmed = trimmed
        .strip_prefix("./")
        .unwrap_or(trimmed.as_str())
        .trim_end_matches('/')
        .to_string();
    (!trimmed.is_empty() && !trimmed.starts_with('/')).then_some(trimmed)
}

/// Whether `path` (repo-relative, `/`-joined) is a seeded path or
/// lives underneath one (seeded files and symlinks such as a
/// linked `node_modules` count as seeded, never as dirty work).
fn path_is_seeded(path: &str, seeded: &[String]) -> bool {
    let cmp = path.trim_end_matches('/');
    seeded
        .iter()
        .any(|s| cmp == s.as_str() || cmp.starts_with(&format!("{s}/")))
}

/// Lists uncommitted (staged/unstaged/untracked) files in a
/// worktree, excluding every seeded path and anything underneath
/// it (C1408 #5). Returns repo-relative paths with `--untracked-files=all`
/// expansion so seeded directories/symlinks are filtered per file.
pub fn list_uncommitted_non_seeded_files(
    worktree_dir: &Path,
    seeded_paths: &[String],
) -> SubcliResult<Vec<String>> {
    verify_git_repo(worktree_dir)?;
    let seeded: Vec<String> = seeded_paths
        .iter()
        .filter_map(|raw| normalize_seed_for_dirty(raw))
        .collect();
    let status = git_in(
        worktree_dir,
        &["status", "--porcelain", "--untracked-files=all"],
    );
    if !status.ok {
        return Err(fail(
            "git_status_failed",
            first_non_empty(&status.stderr, &status.stdout, "git status 失败"),
        ));
    }
    let mut out: Vec<String> = Vec::new();
    for line in status.stdout.lines() {
        if line.len() < 4 {
            continue;
        }
        let mut path_part = line[3..].trim();
        // Rename entries read `old -> new`; the new path is the live one.
        if let Some(idx) = path_part.rfind(" -> ") {
            path_part = path_part[idx + 4..].trim();
        }
        let unquoted = if path_part.len() >= 2
            && path_part.starts_with('"')
            && path_part.ends_with('"')
        {
            &path_part[1..path_part.len() - 1]
        } else {
            path_part
        };
        let rel = unquoted.strip_prefix("./").unwrap_or(unquoted).to_string();
        if rel.is_empty() || path_is_seeded(&rel, &seeded) {
            continue;
        }
        out.push(rel);
    }
    Ok(out)
}

/// Diff stat summary line against a base (legacy `diffStat`).
pub fn diff_stat(worktree_dir: &Path, base_sha: Option<&str>) -> SubcliResult<String> {
    verify_git_repo(worktree_dir)?;
    let target = base_sha.unwrap_or("HEAD~1");
    let verify = git_in(worktree_dir, &["rev-parse", "--verify", target]);
    if !verify.ok {
        if base_sha.is_none() {
            return Ok(String::new());
        }
        return Err(fail("invalid_base_sha", format!("无效 baseSha: {target}")));
    }
    let res = git_in(
        worktree_dir,
        &["diff", "--stat", verify.stdout.trim(), "HEAD"],
    );
    if !res.ok {
        return Err(fail(
            "diff_stat_failed",
            first_non_empty(&res.stderr, &res.stdout, "git diff --stat 失败"),
        ));
    }
    Ok(last_non_empty_line(&res.stdout))
}

/// Changed file names against a base (legacy `changedFiles`).
pub fn changed_files(worktree_dir: &Path, base_sha: Option<&str>) -> SubcliResult<Vec<String>> {
    verify_git_repo(worktree_dir)?;
    let target = base_sha.unwrap_or("HEAD~1");
    let verify = git_in(worktree_dir, &["rev-parse", "--verify", target]);
    if !verify.ok {
        if base_sha.is_none() {
            return Ok(Vec::new());
        }
        return Err(fail("invalid_base_sha", format!("无效 baseSha: {target}")));
    }
    let res = git_in(
        worktree_dir,
        &["diff", "--name-only", verify.stdout.trim(), "HEAD"],
    );
    if !res.ok {
        return Err(fail(
            "changed_files_failed",
            first_non_empty(&res.stderr, &res.stdout, "git diff --name-only 失败"),
        ));
    }
    Ok(lines_non_empty(&res.stdout))
}

// ---------------------------------------------------------------------
// Merge
// ---------------------------------------------------------------------

/// Options for [`merge_job`].
#[derive(Debug, Clone, Default)]
pub struct MergeJobOpts {
    /// Main repo directory.
    pub repo_dir: PathBuf,
    /// Worktree directory (removed on success).
    pub worktree_dir: Option<PathBuf>,
    /// Job id.
    pub job_id: String,
    /// Target branch (default `subcli/<job>`).
    pub branch: Option<String>,
    /// Expected main-tree branch.
    pub base_branch: Option<String>,
    /// Explicit gate base sha.
    pub base_sha: Option<String>,
    /// Commit subject fallback.
    pub title: Option<String>,
    /// Commit message (wins over title).
    pub message: Option<String>,
    /// Force-merge non-done statuses.
    pub force: bool,
    /// Job status snapshot.
    pub status: Option<String>,
    /// Worktree port for hooks.
    pub worktree_port: Option<u16>,
    /// Teardown hook command.
    pub teardown_hook: String,
    /// Teardown timeout ms.
    pub teardown_timeout_ms: u64,
    /// Base env for hooks.
    pub base_env: BTreeMap<String, String>,
    /// Seeded paths excluded from the uncommitted-content check
    /// (C1408 #4/#5; from `meta.seeded_paths`).
    pub seeded_paths: Vec<String>,
}

/// Merge result (with checkpoint for rollback).
#[derive(Debug, Clone, PartialEq)]
pub struct MergeResult {
    /// Merged commit sha (None on no-changes).
    pub merged_sha: Option<String>,
    /// Diff stat summary.
    pub diff_stat: String,
    /// Whether the branch had no changes.
    pub no_changes: bool,
    /// Base head before merge.
    pub base_head: Option<String>,
    /// Main-tree branch merged into.
    pub branch: Option<String>,
    /// Merge subject.
    pub subject: Option<String>,
    /// Rollback checkpoint (None on no-changes).
    pub checkpoint: Option<SubcliCheckpoint>,
    /// Secret-gate allowed hits.
    pub allowed_hits: Vec<DiffSecretHit>,
    /// Teardown warning when the hook failed (merge still succeeded).
    pub teardown_warning: Option<String>,
}

fn extract_conflict_files(repo_dir: &Path, stdout: &str, stderr: &str) -> Vec<String> {
    let mut files: BTreeSet<String> = BTreeSet::new();
    let u = git_in(repo_dir, &["diff", "--name-only", "--diff-filter=U"]);
    if u.ok {
        for f in lines_non_empty(&u.stdout) {
            files.insert(f);
        }
    }
    const UNMERGED_PREFIXES: &[&str] = &["UU", "AA", "DD", "AU", "UA", "DU", "UD"];
    let st = git_in(repo_dir, &["status", "--porcelain"]);
    if st.ok {
        for line in st.stdout.lines() {
            if line.len() >= 4 && UNMERGED_PREFIXES.contains(&&line[..2]) {
                let path_part = line[3..].trim();
                if !path_part.is_empty() {
                    files.insert(path_part.to_string());
                }
            }
        }
    }
    if files.is_empty() {
        let combined = format!("{stdout}\n{stderr}");
        let re = regex::Regex::new(r"CONFLICT\s*\([^)]+\):.*?\bin\s+(.+)$").expect("re");
        for line in combined.lines() {
            if let Some(caps) = re.captures(line) {
                files.insert(caps[1].trim().to_string());
            }
        }
    }
    files.into_iter().collect()
}

fn remove_squash_msg(repo_dir: &Path) {
    // `.git` may be a file in linked worktrees; resolve via rev-parse.
    let git_dir = git_in(repo_dir, &["rev-parse", "--git-dir"]);
    let base = if git_dir.ok && !git_dir.stdout.trim().is_empty() {
        let p = PathBuf::from(git_dir.stdout.trim());
        if p.is_absolute() { p } else { repo_dir.join(p) }
    } else {
        repo_dir.join(".git")
    };
    let _ = fs::remove_file(base.join("SQUASH_MSG"));
}

/// Squash-merges the job branch into the main repo (legacy
/// `mergeJob`). Fail-closed red lines, zero mutation on failure:
/// dirty main tree, secret gate hits, merge conflicts (auto
/// `reset --merge` back to a clean tree), and the no-changes
/// worktree-dirty guard before any deletion.
pub fn merge_job(opts: &MergeJobOpts) -> SubcliResult<MergeResult> {
    if !is_valid_job_id_loose(&opts.job_id) {
        return Err(fail(
            "invalid_job_id",
            format!("非法 jobId: {}", opts.job_id),
        ));
    }
    let target_branch = opts
        .branch
        .clone()
        .filter(|b| !b.is_empty())
        .unwrap_or_else(|| branch_name_for(&opts.job_id));
    if !branch_name_valid_in(&opts.repo_dir, &target_branch) {
        return Err(fail(
            "invalid_branch",
            format!("非法分支名: {target_branch}"),
        ));
    }
    if opts.status.as_deref() == Some("running") {
        return Err(fail(
            "job_running",
            format!("任务 {} 仍在运行中，禁止合并", opts.job_id),
        ));
    }
    if let Some(status) = &opts.status
        && status != "done"
        && status != "worktree"
        && !opts.force
    {
        return Err(fail(
            "job_not_done",
            format!(
                "任务 {} 状态为 {status}（非 done / worktree），需加 --force 才能合并",
                opts.job_id
            ),
        ));
    }
    verify_git_repo(&opts.repo_dir)?;
    if repo_is_dirty(&opts.repo_dir)? {
        // Red line 1: dirty main tree — nothing is touched.
        return Err(fail("dirty_main", "主树有未提交改动，请先清理后再合并"));
    }
    if let Some(base_branch) = opts
        .base_branch
        .as_deref()
        .filter(|b| !b.is_empty() && *b != "HEAD")
    {
        let (current, _) = current_branch(&opts.repo_dir);
        if current.as_deref() != Some(base_branch) {
            let current_label = current
                .clone()
                .unwrap_or_else(|| "(detached HEAD)".to_string());
            return Err(fail(
                "branch_mismatch",
                format!("主树当前分支为 {current_label}，期望为 {base_branch}"),
            )
            .with_details(json!({ "currentBranch": current, "baseBranch": base_branch })));
        }
    }
    if !branch_exists(&opts.repo_dir, &target_branch) {
        return Err(fail(
            "branch_not_found",
            format!("任务分支不存在: {target_branch}"),
        ));
    }
    // C1408 #4: uncommitted worktree content (excluding seeded
    // paths, #5) blocks the merge before anything is touched,
    // unless `force` was given. The error names the exact files.
    if !opts.force
        && let Some(wt_dir) = &opts.worktree_dir
        && wt_dir.exists()
    {
        match list_uncommitted_non_seeded_files(wt_dir, &opts.seeded_paths) {
            Ok(files) if !files.is_empty() => {
                return Err(fail(
                    "WORKTREE_DIRTY_UNCOMMITTED",
                    format!(
                        "worktree 存在 {} 项未提交内容，已拒绝合并以保护现场（需显式 --force）: {}",
                        files.len(),
                        files.join(", ")
                    ),
                )
                .with_details(json!({
                    "error": "WORKTREE_DIRTY_UNCOMMITTED",
                    "dirtyFiles": files,
                    "uncommittedFiles": files,
                })));
            }
            Ok(_) => {}
            Err(err) => {
                return Err(fail(
                    "WORKTREE_DIRTY_UNCOMMITTED",
                    format!(
                        "无法核查 worktree 未提交内容，已拒绝合并以防丢代码: {}",
                        err.message
                    ),
                )
                .with_details(json!({ "error": "WORKTREE_DIRTY_UNCOMMITTED" })));
            }
        }
    }
    let base_head = git_in(&opts.repo_dir, &["rev-parse", "HEAD"]);
    let base_head = base_head
        .ok
        .then(|| base_head.stdout.trim().to_string())
        .filter(|s| !s.is_empty());
    let (current_branch_name, _) = current_branch(&opts.repo_dir);
    // Secret gate over the incoming diff.
    let mut gate_base: Option<String> = None;
    if let Some(explicit) = opts
        .base_sha
        .as_deref()
        .filter(|b| !b.is_empty() && !b.starts_with('-'))
    {
        let verify = git_in(
            &opts.repo_dir,
            &["rev-parse", "--verify", &format!("{explicit}^{{commit}}")],
        );
        if verify.ok {
            gate_base = Some(verify.stdout.trim().to_string());
        }
    }
    if gate_base.is_none() {
        let mb = git_in(&opts.repo_dir, &["merge-base", "HEAD", &target_branch]);
        if mb.ok && !mb.stdout.trim().is_empty() {
            gate_base = Some(mb.stdout.trim().to_string());
        }
    }
    let Some(gate_base) = gate_base.or_else(|| base_head.clone()) else {
        return Err(fail(
            "secret_scan_failed",
            "无法确定待合入 diff 的基线，已阻断合入",
        ));
    };
    let gate_diff = git_in(
        &opts.repo_dir,
        &[
            "diff",
            "--unified=0",
            "--no-color",
            &format!("{gate_base}..{target_branch}"),
        ],
    );
    if !gate_diff.ok {
        return Err(fail(
            "secret_scan_failed",
            "待合入 diff 扫描失败，已阻断合入",
        ));
    }
    let gate = scan_diff_for_secrets_detailed(&gate_diff.stdout);
    if !gate.hits.is_empty() {
        let detail = format!(
            "待合入 diff 命中密钥规则已阻断合入: {}",
            gate.hits
                .iter()
                .map(|h| format!("{}:{} [{}]", h.file, h.line, h.rule))
                .collect::<Vec<_>>()
                .join("; ")
        );
        return Err(fail("secret_in_diff", detail).with_details(json!({
            "hits": gate.hits,
            "allowed": gate.allowed,
            "secretHits": gate.hits,
            "secretAllowed": gate.allowed,
            "allowedHits": gate.allowed,
            "secretScan": { "hits": gate.hits, "allowed": gate.allowed },
        })));
    }
    let allowed_hits = gate.allowed.clone();
    let merge = git_in(&opts.repo_dir, &["merge", "--squash", &target_branch]);
    if !merge.ok {
        // Red line 2: conflict — restore a clean main tree, keep
        // worktree and branch untouched.
        let conflict_files = extract_conflict_files(&opts.repo_dir, &merge.stdout, &merge.stderr);
        let _ = git_in(&opts.repo_dir, &["reset", "--merge"]);
        remove_squash_msg(&opts.repo_dir);
        let message = if !conflict_files.is_empty() {
            format!("合并冲突文件: {}", conflict_files.join(", "))
        } else {
            first_non_empty(&merge.stderr, &merge.stdout, "git merge --squash 失败")
        };
        return Err(fail("merge_conflict", message).with_details(json!({
            "conflictFiles": conflict_files,
            "allowed": allowed_hits,
            "secretAllowed": allowed_hits,
            "allowedHits": allowed_hits,
        })));
    }
    let cached = git_in(&opts.repo_dir, &["diff", "--cached", "--quiet"]);
    let mut merged_sha: Option<String> = None;
    let mut merged_subject: Option<String> = None;
    let mut stat = String::new();
    let mut no_changes = false;
    if cached.status == 0 {
        no_changes = true;
        let _ = git_in(&opts.repo_dir, &["reset", "--quiet"]);
        remove_squash_msg(&opts.repo_dir);
        // Red line 4 (cleanup side): never delete a dirty worktree
        // (seeded paths excluded, C1408 #5; explicit `force` in the
        // merge opts is the operator's consent to drop them, #4).
        if !opts.force
            && let Some(wt_dir) = &opts.worktree_dir
            && wt_dir.exists()
        {
            match list_uncommitted_non_seeded_files(wt_dir, &opts.seeded_paths) {
                Ok(files) if !files.is_empty() => {
                    return Err(fail(
                            "WORKTREE_DIRTY_UNCOMMITTED",
                            format!(
                                "worktree 存在 {} 项未提交或未追踪改动，已拒绝删除 worktree 与分支以保护现场: {}",
                                files.len(),
                                files.join(", ")
                            ),
                        )
                        .with_details(json!({
                            "error": "WORKTREE_DIRTY_UNCOMMITTED",
                            "dirtyFiles": files,
                            "uncommittedFiles": files,
                        })));
                }
                Ok(_) => {}
                Err(_) => {
                    return Err(fail(
                        "WORKTREE_DIRTY_UNCOMMITTED",
                        "无法核查 worktree 洁净状态，已保留 worktree 与分支以防丢代码",
                    )
                    .with_details(json!({ "error": "WORKTREE_DIRTY_UNCOMMITTED" })));
                }
            }
        }
    } else {
        merged_subject = Some(
            opts.message
                .clone()
                .filter(|m| !m.trim().is_empty())
                .or_else(|| opts.title.clone().filter(|t| !t.trim().is_empty()))
                .unwrap_or_else(|| format!("subcli {}", opts.job_id)),
        );
        let commit = git_in(
            &opts.repo_dir,
            &[
                "commit",
                "-m",
                merged_subject.as_deref().unwrap_or(""),
                "-m",
                &format!("Subcli-Job: {}", opts.job_id),
            ],
        );
        if !commit.ok {
            let _ = git_in(&opts.repo_dir, &["reset", "--merge"]);
            return Err(fail(
                "commit_failed",
                first_non_empty(&commit.stderr, &commit.stdout, "主树提交合并结果失败"),
            ));
        }
        let sha_out = git_in(&opts.repo_dir, &["rev-parse", "HEAD"]);
        merged_sha = sha_out.ok.then(|| sha_out.stdout.trim().to_string());
        if let Some(sha) = &merged_sha {
            let show = git_in(&opts.repo_dir, &["show", "--stat", "--format=", sha]);
            if show.ok {
                stat = last_non_empty_line(&show.stdout);
            }
        }
    }
    // Teardown hook (warning only, legacy behaviour).
    let mut teardown_warning: Option<String> = None;
    if !opts.teardown_hook.trim().is_empty()
        && let Some(wt_dir) = &opts.worktree_dir
        && wt_dir.exists()
    {
        let td = run_worktree_hook(
            HookKind::Teardown,
            &opts.teardown_hook,
            wt_dir,
            &opts.repo_dir,
            &opts.job_id,
            opts.worktree_port,
            opts.teardown_timeout_ms,
            &opts.base_env,
        );
        if !td.ok {
            teardown_warning = Some(if td.detail.is_empty() {
                "worktree teardown hook 失败".to_string()
            } else {
                td.detail.clone()
            });
        }
    }
    if let Some(wt_dir) = &opts.worktree_dir {
        remove_worktree_dir(Some(&opts.repo_dir), wt_dir);
    }
    if branch_exists(&opts.repo_dir, &target_branch) {
        let _ = git_in(&opts.repo_dir, &["branch", "-D", &target_branch]);
    }
    let checkpoint = if !no_changes {
        merged_sha.as_ref().map(|sha| SubcliCheckpoint {
            base_head: base_head.clone().unwrap_or_default(),
            branch: current_branch_name.clone().unwrap_or_default(),
            created_at: jobs::now_iso(),
            merged_sha: sha.clone(),
            subject: merged_subject.clone().unwrap_or_default(),
            extra: Default::default(),
        })
    } else {
        None
    };
    Ok(MergeResult {
        merged_sha,
        diff_stat: stat,
        no_changes,
        base_head,
        branch: current_branch_name,
        subject: merged_subject,
        checkpoint,
        allowed_hits,
        teardown_warning,
    })
}

// ---------------------------------------------------------------------
// Rollback
// ---------------------------------------------------------------------

/// Options for [`rollback_job`].
#[derive(Debug, Clone)]
pub struct RollbackJobOpts {
    /// Main repo directory.
    pub repo_dir: PathBuf,
    /// Job id.
    pub job_id: String,
    /// Commit sha to revert (from the merge checkpoint).
    pub merged_sha: Option<String>,
    /// Expected main-tree branch.
    pub base_branch: Option<String>,
    /// Dry-run preview.
    pub dry_run: bool,
    /// Revert commit message.
    pub message: Option<String>,
}

/// Git-level rollback result.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct RollbackGitResult {
    /// Whether dry-run.
    pub dry_run: bool,
    /// Reverted commit.
    pub merged_sha: String,
    /// New revert commit (absent on dry-run).
    pub rollback_sha: Option<String>,
    /// Subject line.
    pub subject: String,
    /// Files touched by the target commit.
    pub files: Vec<String>,
    /// Diff stat line.
    pub diff_stat: String,
    /// Whether the revert applies cleanly (dry-run verdict).
    pub clean_revert: bool,
    /// Conflict files on revert failure / dry-run conflicts.
    pub conflict_files: Vec<String>,
}

fn rollback_fail(reason: &str, message: impl Into<String>) -> SubcliError {
    let msg = message.into();
    match reason {
        "revert_conflict" => SubcliError::merge_conflict(msg).with_reason(reason),
        "dirty_main" => SubcliError::dirty_base(msg).with_reason(reason),
        _ => SubcliError::new(codes::STATE_INVALID, msg, 4).with_reason(reason),
    }
}

/// Reverts a merged subcli commit (legacy `rollbackJob`): dirty main
/// tree and missing/invalid targets fail closed; revert conflicts
/// auto-abort back to a clean tree with zero mutation left behind.
pub fn rollback_job(opts: &RollbackJobOpts) -> SubcliResult<RollbackGitResult> {
    if !is_valid_job_id_loose(&opts.job_id) {
        return Err(rollback_fail(
            "invalid_job_id",
            format!("非法 jobId: {}", opts.job_id),
        ));
    }
    verify_git_repo(&opts.repo_dir).map_err(|err| {
        rollback_fail(
            err.reason.as_deref().unwrap_or("not_git_repo"),
            err.message.clone(),
        )
    })?;
    if repo_is_dirty(&opts.repo_dir)
        .map_err(|err| rollback_fail("git_status_failed", err.message))?
    {
        return Err(rollback_fail(
            "dirty_main",
            "主树有未提交改动，请先清理后再回滚",
        ));
    }
    if let Some(base_branch) = opts
        .base_branch
        .as_deref()
        .filter(|b| !b.is_empty() && *b != "HEAD")
    {
        let (current, _) = current_branch(&opts.repo_dir);
        if current.as_deref() != Some(base_branch) {
            let label = current
                .clone()
                .unwrap_or_else(|| "(detached HEAD)".to_string());
            return Err(rollback_fail(
                "branch_mismatch",
                format!("主树当前分支为 {label}，期望为 {base_branch}"),
            )
            .with_details(json!({ "currentBranch": current, "baseBranch": base_branch })));
        }
    }
    let Some(merged_sha) = opts
        .merged_sha
        .as_deref()
        .filter(|s| !s.is_empty() && !s.starts_with('-'))
    else {
        return Err(rollback_fail(
            "commit_not_found",
            format!(
                "非法回滚目标提交: {}",
                opts.merged_sha.clone().unwrap_or_default()
            ),
        ));
    };
    let verify = git_in(
        &opts.repo_dir,
        &["rev-parse", "--verify", &format!("{merged_sha}^{{commit}}")],
    );
    let target_sha = if verify.ok {
        verify.stdout.trim().to_string()
    } else {
        String::new()
    };
    if target_sha.len() != 40 || !target_sha.chars().all(|c| c.is_ascii_hexdigit()) {
        return Err(rollback_fail(
            "commit_not_found",
            format!("找不到回滚目标提交: {merged_sha}"),
        ));
    }
    let ancestor = git_in(
        &opts.repo_dir,
        &["merge-base", "--is-ancestor", &target_sha, "HEAD"],
    );
    if ancestor.status != 0 {
        return Err(rollback_fail(
            "commit_not_in_head",
            format!("提交 {target_sha} 不在当前 HEAD 的祖先链上"),
        ));
    }
    let parents = git_in(
        &opts.repo_dir,
        &["rev-list", "--parents", "-n", "1", &target_sha],
    );
    if !parents.ok {
        return Err(rollback_fail(
            "not_single_parent",
            first_non_empty(&parents.stderr, &parents.stdout, "读取提交父链失败"),
        ));
    }
    let parent_parts: Vec<String> = parents
        .stdout
        .split_whitespace()
        .map(str::to_string)
        .collect();
    if parent_parts.len() != 2 {
        return Err(rollback_fail(
            "not_single_parent",
            format!(
                "提交 {target_sha} 不是单父提交（父提交数 {}），无法安全回滚",
                parent_parts.len().saturating_sub(1)
            ),
        ));
    }
    let parent_sha = parent_parts[1].clone();
    let subject_out = git_in(&opts.repo_dir, &["show", "-s", "--format=%s", &target_sha]);
    let subject = if subject_out.ok {
        subject_out.stdout.trim().to_string()
    } else {
        String::new()
    };
    let files_out = git_in(
        &opts.repo_dir,
        &[
            "diff-tree",
            "--no-commit-id",
            "--name-only",
            "-r",
            &target_sha,
        ],
    );
    let files = lines_non_empty(&files_out.stdout);
    let stat_out = git_in(
        &opts.repo_dir,
        &["show", "--stat", "--format=", &target_sha],
    );
    let diff_stat = if stat_out.ok {
        last_non_empty_line(&stat_out.stdout)
    } else {
        String::new()
    };

    if opts.dry_run {
        let mut clean_revert = false;
        let mut conflict_files: Vec<String> = Vec::new();
        let tree = git_in(
            &opts.repo_dir,
            &[
                "merge-tree",
                "--write-tree",
                "--name-only",
                &format!("--merge-base={target_sha}"),
                "HEAD",
                &parent_sha,
            ],
        );
        if tree.status == 0 {
            clean_revert = true;
        } else if tree.status == 1 {
            let lines: Vec<&str> = tree.stdout.lines().collect();
            let mut collected: Vec<String> = Vec::new();
            for line in lines.iter().skip(1) {
                let line = line.trim();
                if line.is_empty() || line.starts_with("CONFLICT (") {
                    break;
                }
                collected.push(line.to_string());
            }
            if !collected.is_empty() {
                conflict_files = collected;
            } else {
                let combined = format!("{}\n{}", tree.stdout, tree.stderr);
                let re = regex::Regex::new(r"CONFLICT\s*\([^)]+\):.*?\bin\s+(.+)$").expect("re");
                for line in combined.lines() {
                    if let Some(caps) = re.captures(line) {
                        conflict_files.push(caps[1].trim().to_string());
                    }
                }
            }
        }
        return Ok(RollbackGitResult {
            dry_run: true,
            merged_sha: target_sha,
            rollback_sha: None,
            subject,
            files,
            diff_stat,
            clean_revert,
            conflict_files,
        });
    }

    let revert = git_in(&opts.repo_dir, &["revert", "--no-commit", &target_sha]);
    let cleanup = |repo_dir: &Path| {
        let _ = git_in(repo_dir, &["revert", "--abort"]);
        let _ = git_in(repo_dir, &["reset", "--merge"]);
        let git_dir_out = git_in(repo_dir, &["rev-parse", "--git-dir"]);
        let base = if git_dir_out.ok && !git_dir_out.stdout.trim().is_empty() {
            let p = PathBuf::from(git_dir_out.stdout.trim());
            if p.is_absolute() { p } else { repo_dir.join(p) }
        } else {
            repo_dir.join(".git")
        };
        for name in ["REVERT_HEAD", "MERGE_MSG"] {
            let _ = fs::remove_file(base.join(name));
        }
    };
    if !revert.ok {
        let conflict_files = extract_conflict_files(&opts.repo_dir, &revert.stdout, &revert.stderr);
        cleanup(&opts.repo_dir);
        let message = if !conflict_files.is_empty() {
            format!("回滚冲突文件: {}", conflict_files.join(", "))
        } else {
            first_non_empty(&revert.stderr, &revert.stdout, "git revert 冲突")
        };
        return Err(rollback_fail("revert_conflict", message)
            .with_details(json!({ "conflictFiles": conflict_files })));
    }
    let cached = git_in(&opts.repo_dir, &["diff", "--cached", "--quiet"]);
    if cached.status == 0 {
        let _ = git_in(&opts.repo_dir, &["reset", "--quiet"]);
        let _ = git_in(&opts.repo_dir, &["revert", "--abort"]);
        return Err(rollback_fail(
            "already_reverted",
            format!("提交 {target_sha} 的改动已被撤销，无剩余可回滚内容"),
        ));
    }
    let revert_subject = opts
        .message
        .clone()
        .filter(|m| !m.trim().is_empty())
        .unwrap_or_else(|| {
            format!(
                "Revert \"{}\"",
                if subject.is_empty() {
                    &opts.job_id
                } else {
                    &subject
                }
            )
        });
    let trailer = format!(
        "Rollback-Subcli-Job: {}\nReverts: {}",
        opts.job_id, target_sha
    );
    let commit = git_in(
        &opts.repo_dir,
        &["commit", "-m", &revert_subject, "-m", &trailer],
    );
    if !commit.ok {
        let _ = git_in(&opts.repo_dir, &["revert", "--abort"]);
        let _ = git_in(&opts.repo_dir, &["reset", "--merge"]);
        return Err(rollback_fail(
            "commit_failed",
            first_non_empty(&commit.stderr, &commit.stdout, "提交回滚结果失败"),
        ));
    }
    let sha_out = git_in(&opts.repo_dir, &["rev-parse", "HEAD"]);
    let rollback_sha = sha_out
        .ok
        .then(|| sha_out.stdout.trim().to_string())
        .filter(|s| !s.is_empty());
    let revert_diff_stat = rollback_sha
        .as_ref()
        .map(|sha| {
            let show = git_in(&opts.repo_dir, &["show", "--stat", "--format=", sha]);
            if show.ok {
                last_non_empty_line(&show.stdout)
            } else {
                String::new()
            }
        })
        .unwrap_or_default();
    Ok(RollbackGitResult {
        dry_run: false,
        merged_sha: target_sha,
        rollback_sha,
        subject: revert_subject,
        files,
        diff_stat: revert_diff_stat,
        clean_revert: true,
        conflict_files: Vec::new(),
    })
}

// ---------------------------------------------------------------------
// Discard
// ---------------------------------------------------------------------

/// Options for [`discard_job`].
#[derive(Debug, Clone, Default)]
pub struct DiscardJobOpts {
    /// Main repo directory (may be empty for missing repos).
    pub repo_dir: PathBuf,
    /// Worktree directory to remove.
    pub worktree_dir: Option<PathBuf>,
    /// Branch to delete.
    pub branch: Option<String>,
    /// Job id.
    pub job_id: String,
    /// Explicitly allow discarding uncommitted worktree contents.
    pub force: bool,
    /// Worktree port for hooks.
    pub worktree_port: Option<u16>,
    /// Teardown hook command.
    pub teardown_hook: String,
    /// Teardown timeout ms.
    pub teardown_timeout_ms: u64,
    /// Base env for hooks.
    pub base_env: BTreeMap<String, String>,
    /// Seeded paths excluded from the dirty check (C1408 #5; from
    /// `meta.seeded_paths`).
    pub seeded_paths: Vec<String>,
}

/// Discard result.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct DiscardResult {
    /// Whether a worktree directory was removed.
    pub removed_worktree: bool,
    /// Whether the branch was deleted.
    pub removed_branch: bool,
    /// Teardown warning (hook failed but removal proceeded).
    pub teardown_warning: Option<String>,
}

/// Discards a job's worktree + branch (idempotent). Red line 4:
/// a worktree with uncommitted/untracked changes is preserved
/// unless `force` is set — failure touches nothing.
pub fn discard_job(opts: &DiscardJobOpts) -> SubcliResult<DiscardResult> {
    let mut result = DiscardResult::default();
    if let Some(wt_dir) = &opts.worktree_dir
        && wt_dir.exists()
    {
        if !opts.force {
            // Seeded paths (incl. symlinked `node_modules`) are
            // excluded: a seeded worktree with no human edits is
            // clean and discardable (C1408 #5).
            match list_uncommitted_non_seeded_files(wt_dir, &opts.seeded_paths) {
                Ok(files) if !files.is_empty() => {
                    return Err(fail(
                            "WORKTREE_DIRTY_UNCOMMITTED",
                            format!(
                                "worktree 存在 {} 项未提交或未追踪改动，拒绝丢弃以保护现场（需显式 --force）: {}",
                                files.len(),
                                files.join(", ")
                            ),
                        )
                        .with_details(json!({
                            "error": "WORKTREE_DIRTY_UNCOMMITTED",
                            "dirtyFiles": files,
                            "uncommittedFiles": files,
                        })));
                }
                Ok(_) => {}
                Err(err) => {
                    return Err(fail(
                        "WORKTREE_DIRTY_UNCOMMITTED",
                        format!(
                            "无法核查 worktree 洁净状态，已保留 worktree 以防丢代码: {}",
                            err.message
                        ),
                    ));
                }
            }
        }
        result.removed_worktree = true;
    }
    if !opts.teardown_hook.trim().is_empty()
        && let Some(wt_dir) = &opts.worktree_dir
        && wt_dir.exists()
    {
        let td = run_worktree_hook(
            HookKind::Teardown,
            &opts.teardown_hook,
            wt_dir,
            &opts.repo_dir,
            &opts.job_id,
            opts.worktree_port,
            opts.teardown_timeout_ms,
            &opts.base_env,
        );
        if !td.ok {
            result.teardown_warning = Some(if td.detail.is_empty() {
                "worktree teardown hook 失败".to_string()
            } else {
                td.detail.clone()
            });
        }
    }
    if let Some(wt_dir) = &opts.worktree_dir
        && result.removed_worktree
    {
        let repo_opt = if opts.repo_dir.exists() {
            Some(opts.repo_dir.as_path())
        } else {
            None
        };
        remove_worktree_dir(repo_opt, wt_dir);
        result.removed_worktree = !wt_dir.exists();
    }
    if let Some(branch) = opts.branch.as_deref().filter(|b| !b.is_empty())
        && opts.repo_dir.exists()
        && branch_name_valid_in(&opts.repo_dir, branch)
        && branch_exists(&opts.repo_dir, branch)
    {
        let del = git_in(&opts.repo_dir, &["branch", "-D", branch]);
        result.removed_branch = del.ok;
    }
    Ok(result)
}

// ---------------------------------------------------------------------
// GC
// ---------------------------------------------------------------------

/// Options for [`gc_worktrees`].
#[derive(Debug, Clone, Default)]
pub struct GcWorktreesOpts {
    /// Project root.
    pub project_root: PathBuf,
    /// Repo directory for git operations.
    pub repo_dir: PathBuf,
    /// Jobs to consider for deletion. The caller passes the
    /// explicit candidate list; an empty list means *no* candidates
    /// (C1408 #1 — never implicitly load the whole project here).
    pub jobs: Vec<JobRecord>,
    /// Age cutoff in days.
    pub days: i64,
    /// Force-delete protected unmerged write jobs (never running).
    pub force: bool,
    /// Now in epoch ms (injectable for tests; 0 = wall clock).
    pub now_ms: i64,
    /// Extra known worktree names/paths (other repo groups).
    pub extra_known_worktrees: Vec<String>,
    /// Base env for hooks.
    pub base_env: BTreeMap<String, String>,
    /// Whether orphan worktrees (unknown to every job record and
    /// every `jobs/<id>` directory) may be pruned. Only host-human
    /// and watchdog callers may set this (C1408 #1); the
    /// caller-aware [`gc_jobs_meta`] enforces that.
    pub prune_orphans: bool,
}

/// GC summary (legacy `gcWorktrees` shape, entries as JSON values).
#[derive(Debug, Clone, PartialEq, Default)]
pub struct GcResult {
    /// Deleted job entries.
    pub deleted_jobs: Vec<Value>,
    /// Protected job entries.
    pub protected_jobs: Vec<Value>,
    /// Fresh (not yet expired) job entries.
    pub skipped_fresh_jobs: Vec<Value>,
    /// Pruned orphan worktree paths.
    pub pruned_worktrees: Vec<Value>,
    /// Per-item errors.
    pub errors: Vec<Value>,
    /// Teardown warnings per job.
    pub teardown_warnings: Vec<Value>,
}

fn parse_job_timestamp_ms(meta: &SubcliJobMeta, fallback_dir: &Path) -> Option<i64> {
    for candidate in [
        jobs::opt_str(&meta.ended_at),
        meta.extra.get("updatedAt").and_then(Value::as_str),
        Some(meta.created_at.as_str()),
    ] {
        if let Some(value) = candidate
            && let Some(ms) = jobs::parse_timestamp_ms(value)
        {
            return Some(ms);
        }
    }
    fs::metadata(fallback_dir)
        .and_then(|m| m.modified())
        .ok()
        .map(|t| {
            t.duration_since(UNIX_EPOCH)
                .map(|d| d.as_millis() as i64)
                .unwrap_or(0)
        })
}

fn is_deletable_terminal_read_status(status: &str) -> bool {
    status == "done"
        || status == "failed"
        || status == "cancelled"
        || status == "quota_exhausted"
        || status.starts_with("failed/")
}

/// The globally-known worktree identity set (C1408 #1/#2): every
/// subdirectory name under `work/subcli/jobs/` (corrupt-meta dirs
/// included) plus, for every readable job record in the whole
/// project and every explicit candidate, the job id and the
/// worktree basename/path. Independent of the GC caller, so one
/// seat's GC can never mistake another seat's worktree for an
/// orphan.
fn global_known_worktrees(
    project_root: &Path,
    candidates: &[JobRecord],
    extra: &[String],
) -> BTreeSet<String> {
    let mut known: BTreeSet<String> = BTreeSet::new();
    let insert_path = |known: &mut BTreeSet<String>, raw: &str| {
        if raw.is_empty() {
            return;
        }
        known.insert(raw.to_string());
        if let Some(name) = Path::new(raw).file_name() {
            known.insert(name.to_string_lossy().into_owned());
        }
    };
    // Every jobs/<id> directory name, corrupt metas included.
    if let Ok(entries) = fs::read_dir(jobs::jobs_root_dir(project_root)) {
        for entry in entries.flatten() {
            if entry.path().is_dir() {
                known.insert(entry.file_name().to_string_lossy().into_owned());
            }
        }
    }
    let mut records: Vec<JobRecord> = jobs::list_all_job_metas(project_root);
    records.extend(candidates.iter().cloned());
    for record in &records {
        let meta = &record.meta;
        if !meta.job.is_empty() {
            known.insert(meta.job.clone());
        }
        if let Some(name) = record.job_dir.file_name() {
            known.insert(name.to_string_lossy().into_owned());
        }
        if let Some(wt) = jobs::opt_str(&meta.worktree) {
            insert_path(&mut known, wt);
        }
        if !meta.job.is_empty() {
            let fallback = jobs::worktree_dir_for(project_root, &meta.job);
            insert_path(&mut known, &fallback.to_string_lossy());
        }
    }
    for wt in extra {
        insert_path(&mut known, wt);
    }
    known
}

/// Error entries for corrupt-meta job directories (C1408 #2):
/// each names the job id and why its meta is unreadable. Such
/// jobs are never deleted by GC.
fn corrupt_gc_errors(project_root: &Path) -> Vec<Value> {
    jobs::list_corrupt_job_entries(project_root)
        .iter()
        .map(|entry| {
            json!({
                "job": entry.job,
                "error": "corrupt_meta",
                "reason": "corrupt_meta",
                "detail": format!("meta.json 不可读（corrupt），已保护其工作树与分支: {}", entry.detail),
            })
        })
        .collect()
}

/// Appends unseen entries (dedupe across per-repo GC groups).
fn push_unique(dst: &mut Vec<Value>, incoming: Vec<Value>) {
    for item in incoming {
        if !dst.contains(&item) {
            dst.push(item);
        }
    }
}

/// GC expired terminal jobs and (only when `prune_orphans` is set
/// by a privileged caller) orphan worktrees (legacy
/// `gcWorktrees`). Red lines: unmerged write jobs and running jobs
/// are never deleted without explicit `force` (running never);
/// corrupt-meta jobs are never deleted and always reported
/// (C1408 #2); `opts.jobs` is the explicit candidate list — an
/// empty list never loads the whole project (C1408 #1).
pub fn gc_worktrees(opts: &GcWorktreesOpts) -> SubcliResult<GcResult> {
    if opts.project_root.as_os_str().is_empty() {
        return Err(fail("invalid_args", "缺少 projectRoot"));
    }
    let root_abs = opts.project_root.clone();
    let has_git_repo = opts.repo_dir.exists()
        && git_in(&opts.repo_dir, &["rev-parse", "--is-inside-work-tree"]).ok;
    // Explicit candidate list only (C1408 #1): empty means none.
    let job_records: Vec<JobRecord> = opts.jobs.clone();
    let now_ms = if opts.now_ms > 0 {
        opts.now_ms
    } else {
        jobs::now_ms()
    };
    let max_age_ms = opts.days.max(0) * 24 * 60 * 60 * 1000;
    let mut result = GcResult {
        errors: corrupt_gc_errors(&root_abs),
        ..Default::default()
    };
    let mut known_worktrees =
        global_known_worktrees(&root_abs, &job_records, &opts.extra_known_worktrees);
    for record in &job_records {
        let meta = &record.meta;
        if meta.job.is_empty() {
            continue;
        }
        let job_id = meta.job.clone();
        let role = meta.role.as_str().to_string();
        let status = meta.status.clone();
        let job_dir = record.job_dir.clone();
        let wt_dir = jobs::opt_str(&meta.worktree)
            .map(PathBuf::from)
            .unwrap_or_else(|| jobs::worktree_dir_for(&root_abs, &job_id));
        let branch = jobs::opt_str(&meta.branch)
            .map(str::to_string)
            .unwrap_or_else(|| branch_name_for(&job_id));
        known_worktrees.insert(job_id.clone());
        known_worktrees.insert(wt_dir.to_string_lossy().into_owned());
        let is_merged_or_discarded =
            matches!(status.as_str(), "merged" | "discarded" | "rolled_back");
        let is_read_terminal = role == "read" && is_deletable_terminal_read_status(&status);
        let is_write_unmerged = role == "write" && !is_merged_or_discarded;
        if is_write_unmerged {
            if status == "running" || !opts.force {
                result.protected_jobs.push(json!({
                    "job": job_id,
                    "role": role,
                    "status": status,
                    "worktree": wt_dir.to_string_lossy(),
                    "reason": if status == "running" { "running" } else { "unmerged_write" },
                }));
                continue;
            }
        } else if !is_merged_or_discarded && !is_read_terminal {
            result.protected_jobs.push(json!({
                "job": job_id,
                "role": role,
                "status": status,
                "worktree": wt_dir.to_string_lossy(),
                "reason": "non_terminal",
            }));
            continue;
        }
        let ts_ms = parse_job_timestamp_ms(meta, &job_dir);
        let is_expired = ts_ms.is_some_and(|ts| now_ms - ts >= max_age_ms);
        if !is_expired {
            result.skipped_fresh_jobs.push(json!({
                "job": job_id,
                "role": role,
                "status": status,
            }));
            continue;
        }
        let mut removed_worktree = false;
        let mut removed_branch = false;
        let mut removed_job_dir = false;
        let mut teardown_warning: Option<String> = None;
        let teardown_hook = jobs::opt_hook_str(&meta.worktree_teardown).to_string();
        if !teardown_hook.trim().is_empty() && wt_dir.exists() {
            let td = run_worktree_hook(
                HookKind::Teardown,
                &teardown_hook,
                &wt_dir,
                &opts.repo_dir,
                &job_id,
                jobs::opt_value(&meta.worktree_port)
                    .copied()
                    .and_then(|p| u16::try_from(p).ok().filter(|v| *v > 0)),
                15_000,
                &opts.base_env,
            );
            if !td.ok {
                teardown_warning = Some(if td.detail.is_empty() {
                    "worktree teardown hook 失败".to_string()
                } else {
                    td.detail.clone()
                });
                result.teardown_warnings.push(json!({
                    "job": job_id,
                    "teardownWarning": teardown_warning.clone().unwrap_or_default(),
                }));
            }
        }
        if wt_dir.exists() {
            remove_worktree_dir(
                if has_git_repo {
                    Some(opts.repo_dir.as_path())
                } else {
                    None
                },
                &wt_dir,
            );
            removed_worktree = !wt_dir.exists();
        }
        if has_git_repo
            && branch_name_valid_in(&opts.repo_dir, &branch)
            && branch_exists(&opts.repo_dir, &branch)
        {
            removed_branch = git_in(&opts.repo_dir, &["branch", "-D", &branch]).ok;
        }
        if job_dir.exists() {
            match fs::remove_dir_all(&job_dir) {
                Ok(()) => removed_job_dir = !job_dir.exists(),
                Err(err) => result
                    .errors
                    .push(json!({ "job": job_id, "detail": err.to_string() })),
            }
        }
        let mut entry = json!({
            "job": job_id,
            "role": role,
            "status": status,
            "removedWorktree": removed_worktree,
            "removedBranch": removed_branch,
            "removedJobDir": removed_job_dir,
        });
        if let Some(warning) = &teardown_warning {
            entry["teardownWarning"] = json!(warning);
        }
        result.deleted_jobs.push(entry);
    }
    // Orphan worktree dirs — only a privileged (human/watchdog)
    // caller may enable this via `prune_orphans` (C1408 #1); the
    // known set is global, so other seats' worktrees survive.
    let worktrees_root = root_abs.join("work").join("subcli").join("worktrees");
    if opts.prune_orphans
        && let Ok(entries) = fs::read_dir(&worktrees_root)
    {
        let mut entries: Vec<_> = entries.flatten().collect();
        entries.sort_by_key(|e| e.file_name());
        for entry in entries {
            let path = entry.path();
            if !path.is_dir() {
                continue;
            }
            let name = entry.file_name().to_string_lossy().into_owned();
            if known_worktrees.contains(&name)
                || known_worktrees.contains(path.to_string_lossy().as_ref())
            {
                continue;
            }
            let mtime_ms = fs::metadata(&path)
                .and_then(|m| m.modified())
                .map(|t| {
                    t.duration_since(UNIX_EPOCH)
                        .map(|d| d.as_millis() as i64)
                        .unwrap_or(now_ms)
                })
                .unwrap_or(now_ms);
            if now_ms - mtime_ms >= max_age_ms {
                remove_worktree_dir(
                    if has_git_repo {
                        Some(opts.repo_dir.as_path())
                    } else {
                        None
                    },
                    &path,
                );
                if !path.exists() {
                    result.pruned_worktrees.push(json!(path.to_string_lossy()));
                }
            }
        }
    }
    if has_git_repo && (!result.deleted_jobs.is_empty() || !result.pruned_worktrees.is_empty()) {
        let _ = git_in(&opts.repo_dir, &["worktree", "prune"]);
    }
    Ok(result)
}

/// Project-level GC grouping jobs by `meta.repo` (legacy `gcProject`
/// core, without the watchdog time budget). This entry point has
/// no caller identity: it loads the candidate list explicitly and
/// prunes orphans, so callers must only invoke it as host-human /
/// watchdog (the caller-aware [`gc_jobs_meta`] is the gated path).
pub fn gc_project(
    project_root: &Path,
    days: i64,
    force: bool,
    now_ms: i64,
    base_env: &BTreeMap<String, String>,
) -> SubcliResult<GcResult> {
    let jobs_dir = jobs::jobs_root_dir(project_root);
    if !jobs_dir.is_dir() {
        return Ok(GcResult::default());
    }
    let all = jobs::list_all_job_metas(project_root);
    if all.is_empty() {
        // No readable jobs: still report corrupt metas and prune
        // aged orphans via one explicit empty-candidate call.
        return gc_worktrees(&GcWorktreesOpts {
            project_root: project_root.to_path_buf(),
            repo_dir: project_root.join("repo"),
            jobs: Vec::new(),
            days,
            force,
            now_ms,
            extra_known_worktrees: Vec::new(),
            base_env: base_env.clone(),
            prune_orphans: true,
        });
    }
    let mut by_repo: BTreeMap<String, Vec<JobRecord>> = BTreeMap::new();
    for record in &all {
        let key = if record.meta.repo.trim().is_empty() {
            "repo".to_string()
        } else {
            record.meta.repo.clone()
        };
        by_repo.entry(key).or_default().push(record.clone());
    }
    let mut known: Vec<String> = Vec::new();
    for record in &all {
        if let Some(wt) = jobs::opt_str(&record.meta.worktree) {
            known.push(wt.to_string());
        }
        known.push(
            jobs::worktree_dir_for(project_root, &record.meta.job)
                .to_string_lossy()
                .into_owned(),
        );
    }
    let mut merged = GcResult::default();
    for (repo_key, group_jobs) in &by_repo {
        let repo_dir = if Path::new(repo_key).is_absolute() {
            PathBuf::from(repo_key)
        } else {
            project_root.join(repo_key)
        };
        let res = gc_worktrees(&GcWorktreesOpts {
            project_root: project_root.to_path_buf(),
            repo_dir,
            jobs: group_jobs.clone(),
            days,
            force,
            now_ms,
            extra_known_worktrees: known.clone(),
            base_env: base_env.clone(),
            prune_orphans: true,
        })?;
        merged.deleted_jobs.extend(res.deleted_jobs);
        merged.protected_jobs.extend(res.protected_jobs);
        merged.skipped_fresh_jobs.extend(res.skipped_fresh_jobs);
        merged.pruned_worktrees.extend(res.pruned_worktrees);
        push_unique(&mut merged.errors, res.errors);
        merged.teardown_warnings.extend(res.teardown_warnings);
    }
    Ok(merged)
}

// ---------------------------------------------------------------------
// Meta-level wrappers (handleMerge/handleRollback/handleDiscard/GC)
// ---------------------------------------------------------------------

/// Meta-level merge: native-copy auto-commit, then squash merge,
/// then atomic meta update (`status=merged`, checkpoint, diffStat).
pub fn merge_job_meta(
    project_root: &Path,
    job_id: &str,
    caller: Option<&crate::jobs::VerifiedCaller>,
    roster: &crate::jobs::Roster,
    env: &BTreeMap<String, String>,
    message: Option<String>,
    force: bool,
) -> SubcliResult<MergeResult> {
    let caller = crate::jobs::require_verified_caller(caller)?;
    crate::jobs::assert_entry_allowed("merge", caller)?;
    crate::jobs::assert_caller_resolved(caller)?;
    if !jobs::is_valid_job_id(job_id) {
        return Err(SubcliError::invalid_params(
            "用法：subcli merge <job> [--message <m>] [--force]".to_string(),
        ));
    }
    let paths = jobs::job_paths(project_root, job_id);
    let Some(meta) = jobs::read_job_meta(&paths.dir)? else {
        return Err(SubcliError::not_found_cli(format!("未找到任务 {job_id}")));
    };
    jobs::assert_can_manage_job(caller, roster, &meta)?;
    if meta.role != SubcliRole::Write {
        return Err(fail(
            "invalid_role",
            format!("任务 {job_id} 为 read 角色，无 worktree 分支可合并"),
        ));
    }
    let runner_alive = jobs::opt_value(&meta.runner_pid).is_some_and(|pid| jobs::pid_alive(*pid));
    // C1408 #3: backend pane liveness too (same probe as
    // resume/discard), not just the runner pid.
    let pane_alive = crate::backends::is_backend_job_alive(project_root, &meta, env, None, None);
    if meta.status == "running" || runner_alive || pane_alive {
        return Err(fail(
            "job_running",
            format!("任务 {job_id} 仍在运行中，禁止合并"),
        ));
    }
    let mut copy_commit: Option<CommitWorktreeResult> = None;
    if jobs::is_native_copy_job(&meta) {
        let Some(wt) = jobs::opt_str(&meta.worktree).map(PathBuf::from) else {
            return Err(fail(
                "worktree_missing",
                format!(
                    "副本 {job_id} 的 worktree 不存在（{}），无法合并",
                    jobs::opt_str(&meta.worktree).unwrap_or("无")
                ),
            ));
        };
        if !wt.exists() {
            return Err(fail(
                "worktree_missing",
                format!(
                    "副本 {job_id} 的 worktree 不存在（{}），无法合并",
                    wt.display()
                ),
            ));
        }
        if worktree_has_pending_changes(&wt)? {
            let committed = commit_worktree(&CommitWorktreeOpts {
                worktree_dir: wt.clone(),
                job_id: meta.job.clone(),
                subcli_name: if meta.parent_name.is_empty() {
                    meta.subcli.clone()
                } else {
                    meta.parent_name.clone()
                },
                title: meta.title.clone(),
                seeded_paths: meta.seeded_paths.clone(),
            })?;
            copy_commit = Some(committed);
        }
    }
    let repo_dir = project_root.join(if meta.repo.trim().is_empty() {
        "repo"
    } else {
        &meta.repo
    });
    let result = merge_job(&MergeJobOpts {
        repo_dir,
        worktree_dir: jobs::opt_str(&meta.worktree).map(PathBuf::from),
        job_id: meta.job.clone(),
        branch: jobs::opt_str(&meta.branch).map(str::to_string),
        base_branch: jobs::opt_str(&meta.base_branch).map(str::to_string),
        base_sha: jobs::opt_str(&meta.base_sha).map(str::to_string),
        title: Some(meta.title.clone()),
        message,
        force,
        status: Some(meta.status.clone()),
        worktree_port: jobs::opt_value(&meta.worktree_port)
            .copied()
            .and_then(|p| u16::try_from(p).ok())
            .filter(|p| *p > 0),
        teardown_hook: jobs::opt_hook_str(&meta.worktree_teardown).to_string(),
        teardown_timeout_ms: DEFAULT_HOOK_TIMEOUT_MS,
        base_env: env.clone(),
        seeded_paths: meta.seeded_paths.clone(),
    })?;
    let mismatched_rust: Vec<String> = match &copy_commit {
        Some(commit) => commit
            .changed_files
            .iter()
            .filter(|f| jobs::is_rust_file_path(f))
            .cloned()
            .collect(),
        None => meta
            .changed_files
            .iter()
            .filter(|f| jobs::is_rust_file_path(f))
            .cloned()
            .collect(),
    };
    let rust_warning = if !meta.rust && !mismatched_rust.is_empty() {
        Some(format!(
            "任务 {job_id} 未标记为 Rust 却改动了 Rust 文件（{}），请注意并发 Rust 编译缓存隔离",
            mismatched_rust.join(", ")
        ))
    } else {
        None
    };
    if let Some(warning) = &rust_warning {
        eprintln!("[subcli] 警告：{warning}");
        if paths.result.exists()
            && let Ok(existing) = fs::read_to_string(&paths.result)
            && !existing.contains(warning.as_str())
        {
            let sep = if existing.ends_with('\n') { "" } else { "\n" };
            let _ = writeln_warn(
                &paths.result,
                &format!("{sep}\n\n## ⚠️ Rust 误判警告\n\n- {warning}\n"),
            );
        }
    }
    let checkpoint_value = result.checkpoint.clone();
    let merged_sha_value = result.merged_sha.clone();
    let diff_stat_value = result.diff_stat.clone();
    let copy_changed = copy_commit
        .as_ref()
        .filter(|c| c.committed)
        .map(|c| (c.changed_files.clone(), c.commit_sha.clone()));
    jobs::update_job_meta_locked(&paths.dir, |cur| {
        cur.status = "merged".to_string();
        cur.merged_sha = Some(merged_sha_value.clone());
        cur.merged_at = Some(Some(jobs::now_iso()));
        if !diff_stat_value.is_empty() {
            cur.diff_stat = diff_stat_value.clone();
        }
        cur.checkpoint = Some(checkpoint_value.clone());
        if let Some((changed, sha)) = &copy_changed {
            cur.changed_files = changed.clone();
            cur.extra.insert(
                "commitSha".to_string(),
                sha.clone().map(Value::String).unwrap_or(Value::Null),
            );
        }
        if let Some(warning) = &rust_warning {
            cur.extra.insert(
                "rustMismatchWarning".to_string(),
                Value::String(warning.clone()),
            );
        }
    })?;
    Ok(result)
}

fn writeln_warn(path: &Path, text: &str) -> std::io::Result<()> {
    let mut file = fs::OpenOptions::new().append(true).open(path)?;
    file.write_all(text.as_bytes())
}

/// Meta-level rollback: requires `merged` status and a checkpoint
/// (red line 3 — missing checkpoint fails closed, zero mutation),
/// then updates meta unless dry-run.
pub fn rollback_job_meta(
    project_root: &Path,
    job_id: &str,
    caller: Option<&crate::jobs::VerifiedCaller>,
    roster: &crate::jobs::Roster,
    _env: &BTreeMap<String, String>,
    dry_run: bool,
    message: Option<String>,
) -> SubcliResult<RollbackGitResult> {
    let caller = crate::jobs::require_verified_caller(caller)?;
    crate::jobs::assert_entry_allowed("rollback", caller)?;
    crate::jobs::assert_caller_resolved(caller)?;
    if !jobs::is_valid_job_id(job_id) {
        return Err(SubcliError::invalid_params(
            "用法：subcli rollback <job> [--dry-run] [--message <m>] [--json]".to_string(),
        ));
    }
    let paths = jobs::job_paths(project_root, job_id);
    let Some(meta) = jobs::read_job_meta(&paths.dir)? else {
        return Err(SubcliError::not_found_cli(format!("未找到任务 {job_id}")));
    };
    jobs::assert_can_manage_job(caller, roster, &meta)?;
    if meta.role != SubcliRole::Write {
        return Err(fail(
            "invalid_role",
            format!("任务 {job_id} 为 read 角色，无可回滚提交"),
        ));
    }
    if meta.status == "rolled_back" {
        return Err(fail(
            "already_rolled_back",
            format!(
                "任务 {job_id} 已回滚（rollbackSha={}），请勿重复回滚",
                jobs::opt_str(&meta.rollback_sha).unwrap_or("未知")
            ),
        ));
    }
    if meta.status != "merged" {
        return Err(fail(
            "job_not_merged",
            format!(
                "任务 {job_id} 状态为 {}（非 merged），无法回滚",
                meta.status
            ),
        ));
    }
    // Red line 3: checkpoint must exist (mergedSha source of truth).
    let checkpoint = jobs::opt_value(&meta.checkpoint);
    let merged_sha = jobs::opt_str(&meta.merged_sha)
        .map(str::to_string)
        .or_else(|| {
            checkpoint
                .map(|c| c.merged_sha.clone())
                .filter(|s| !s.is_empty())
        });
    let Some(merged_sha) = merged_sha.filter(|s| !s.is_empty()) else {
        return Err(fail(
            "checkpoint_missing",
            format!("任务 {job_id} 无 mergedSha/checkpoint（空合并或记录缺失），无法回滚"),
        ));
    };
    let base_branch = checkpoint
        .map(|c| c.branch.clone())
        .filter(|b| !b.is_empty())
        .or_else(|| jobs::opt_str(&meta.base_branch).map(str::to_string));
    let repo_dir = project_root.join(if meta.repo.trim().is_empty() {
        "repo"
    } else {
        &meta.repo
    });
    let result = rollback_job(&RollbackJobOpts {
        repo_dir,
        job_id: meta.job.clone(),
        merged_sha: Some(merged_sha),
        base_branch,
        dry_run,
        message,
    })?;
    if !dry_run {
        let rolled_back_at = jobs::now_iso();
        let rolled_back_by = caller.owner_label().to_string();
        let rollback_sha = result.rollback_sha.clone();
        let diff_stat = result.diff_stat.clone();
        jobs::update_job_meta_locked(&paths.dir, |cur| {
            cur.status = "rolled_back".to_string();
            cur.rollback_sha = Some(rollback_sha.clone());
            cur.rolled_back_at = Some(Some(rolled_back_at.clone()));
            cur.rolled_back_by = Some(Some(rolled_back_by.clone()));
            cur.rollback_diff_stat = Some(Some(diff_stat.clone()));
        })?;
    }
    Ok(result)
}

/// Meta-level discard: refuses running jobs, dirty worktrees without
/// `force` (red line 4), then updates meta to `discarded`.
pub fn discard_job_meta(
    project_root: &Path,
    job_id: &str,
    caller: Option<&crate::jobs::VerifiedCaller>,
    roster: &crate::jobs::Roster,
    env: &BTreeMap<String, String>,
    force: bool,
) -> SubcliResult<DiscardResult> {
    let caller = crate::jobs::require_verified_caller(caller)?;
    crate::jobs::assert_entry_allowed("discard", caller)?;
    crate::jobs::assert_caller_resolved(caller)?;
    if !jobs::is_valid_job_id(job_id) {
        return Err(SubcliError::invalid_params(
            "用法：subcli discard <job>".to_string(),
        ));
    }
    let paths = jobs::job_paths(project_root, job_id);
    let Some(meta) = jobs::read_job_meta(&paths.dir)? else {
        return Err(SubcliError::not_found_cli(format!("未找到任务 {job_id}")));
    };
    jobs::assert_can_manage_job(caller, roster, &meta)?;
    let runner_alive = jobs::opt_value(&meta.runner_pid).is_some_and(|pid| jobs::pid_alive(*pid));
    if meta.status == "running" || runner_alive {
        return Err(fail(
            "job_running",
            format!("任务 {job_id} 仍在运行中，请先 cancel 再 discard"),
        ));
    }
    let mut result = DiscardResult::default();
    if meta.role == SubcliRole::Write {
        let repo_dir = project_root.join(if meta.repo.trim().is_empty() {
            "repo"
        } else {
            &meta.repo
        });
        result = discard_job(&DiscardJobOpts {
            repo_dir,
            worktree_dir: jobs::opt_str(&meta.worktree).map(PathBuf::from),
            branch: jobs::opt_str(&meta.branch).map(str::to_string),
            job_id: meta.job.clone(),
            force,
            worktree_port: jobs::opt_value(&meta.worktree_port)
                .copied()
                .and_then(|p| u16::try_from(p).ok())
                .filter(|p| *p > 0),
            teardown_hook: jobs::opt_hook_str(&meta.worktree_teardown).to_string(),
            teardown_timeout_ms: DEFAULT_HOOK_TIMEOUT_MS,
            base_env: env.clone(),
            seeded_paths: meta.seeded_paths.clone(),
        })?;
    }
    jobs::update_job_meta_locked(&paths.dir, |cur| {
        cur.status = "discarded".to_string();
        cur.discarded_at = Some(Some(jobs::now_iso()));
    })?;
    Ok(result)
}

/// Whether a caller identity is the watchdog sweeper (name, role
/// or position `watchdog`).
fn caller_is_watchdog(caller: &crate::jobs::VerifiedCaller) -> bool {
    caller.owner_label().eq_ignore_ascii_case("watchdog")
        || caller
            .position
            .as_deref()
            .is_some_and(|p| p.eq_ignore_ascii_case("watchdog"))
}

/// Meta-level GC scoped to the caller (C1408 #1): host-human and
/// watchdog callers see all jobs and may prune orphan worktrees;
/// any other seat only ever touches its own jobs and never prunes
/// orphans. A non-privileged seat with no jobs of its own does
/// nothing at all (zero deletions, zero orphan cleanup) — its
/// result still reports corrupt-meta jobs it must not delete.
pub fn gc_jobs_meta(
    project_root: &Path,
    caller: Option<&crate::jobs::VerifiedCaller>,
    _roster: &crate::jobs::Roster,
    env: &BTreeMap<String, String>,
    days: i64,
    force: bool,
) -> SubcliResult<GcResult> {
    let caller = crate::jobs::require_verified_caller(caller)?;
    crate::jobs::assert_entry_allowed("gc", caller)?;
    crate::jobs::assert_caller_resolved(caller)?;
    let caller_name = caller.owner_label().to_string();
    let is_human = caller.is_verified_host_human() || caller_name == "human";
    let is_watchdog = caller_is_watchdog(caller);
    let privileged = is_human || is_watchdog;
    let all = jobs::list_all_job_metas(project_root);
    let scoped: Vec<JobRecord> = if privileged {
        all
    } else {
        all.into_iter()
            .filter(|r| r.meta.parent_name == caller_name)
            .collect()
    };
    if scoped.is_empty() {
        if !privileged {
            // Zero deletions, zero orphan cleanup (C1408 #1);
            // corrupt directories are still reported, never deleted.
            return Ok(GcResult {
                errors: corrupt_gc_errors(project_root),
                ..GcResult::default()
            });
        }
        // Privileged with no readable jobs: prune aged orphans and
        // report corrupt metas via one explicit empty-candidate call.
        return gc_worktrees(&GcWorktreesOpts {
            project_root: project_root.to_path_buf(),
            repo_dir: project_root.join("repo"),
            jobs: Vec::new(),
            days,
            force,
            now_ms: 0,
            extra_known_worktrees: Vec::new(),
            base_env: env.clone(),
            prune_orphans: true,
        });
    }
    let mut merged = GcResult::default();
    let mut by_repo: BTreeMap<String, Vec<JobRecord>> = BTreeMap::new();
    for record in scoped {
        let key = if record.meta.repo.trim().is_empty() {
            "repo".to_string()
        } else {
            record.meta.repo.clone()
        };
        by_repo.entry(key).or_default().push(record);
    }
    for (repo_key, group) in by_repo {
        let repo_dir = if Path::new(&repo_key).is_absolute() {
            PathBuf::from(repo_key)
        } else {
            project_root.join(repo_key)
        };
        let res = gc_worktrees(&GcWorktreesOpts {
            project_root: project_root.to_path_buf(),
            repo_dir,
            jobs: group,
            days,
            force,
            now_ms: 0,
            extra_known_worktrees: Vec::new(),
            base_env: env.clone(),
            prune_orphans: privileged,
        })?;
        merged.deleted_jobs.extend(res.deleted_jobs);
        merged.protected_jobs.extend(res.protected_jobs);
        merged.skipped_fresh_jobs.extend(res.skipped_fresh_jobs);
        merged.pruned_worktrees.extend(res.pruned_worktrees);
        push_unique(&mut merged.errors, res.errors);
        merged.teardown_warnings.extend(res.teardown_warnings);
    }
    Ok(merged)
}

/// Re-exported diff scan (worktree.mjs re-exported the redact gate).
pub fn scan_diff_for_secrets(diff_text: &str) -> Vec<DiffSecretHit> {
    crate::redact::scan_diff_for_secrets(diff_text)
}
