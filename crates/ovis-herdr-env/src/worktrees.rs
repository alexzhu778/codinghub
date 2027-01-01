//! Git worktree discovery, porcelain parsing, label serialization, and clean Git environment.
//!
//! 1:1 port of Ovis `v0.5.16` `server/herdr-core/worktrees.ts`.

use std::collections::BTreeMap;
use std::path::Path;
use std::sync::OnceLock;
use std::time::UNIX_EPOCH;

use regex::Regex;
use serde::{Deserialize, Serialize};

use crate::env_traits::{CommandRequest, CommandRunner, EnvMap};
use crate::error::WorktreeError;
use crate::js_blank::js_trim;

/// Label key storing serialized worktree metadata on a workspace.
pub const WORKTREE_LABEL: &str = "ovis.worktree";

/// `git worktree add` or `remove` on a large checkout can take well over a few seconds.
pub const GIT_TIMEOUT_MS: u64 = 55_000;

/// Ambient Git environment variables stripped before running `git` in an arbitrary user repository.
pub const STRIPPED_GIT_VARS: &[&str] = &[
    "GIT_DIR",
    "GIT_WORK_TREE",
    "GIT_INDEX_FILE",
    "GIT_COMMON_DIR",
    "GIT_EXTERNAL_DIFF",
    "GIT_PAGER",
];

/// Core worktree facts recorded for a workspace (`WorkspaceWorktreeInfo`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkspaceWorktreeInfo {
    pub repo_key: String,
    pub repo_name: String,
    pub repo_root: String,
    pub checkout_path: String,
    pub is_linked_worktree: bool,
}

/// Workspace worktree facts with optional Git directory identity (`HerdrWorkspaceWorktree`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HerdrWorkspaceWorktree {
    pub repo_key: String,
    pub repo_name: String,
    pub repo_root: String,
    pub checkout_path: String,
    pub is_linked_worktree: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub git_id: Option<String>,
}

/// Parsed label payload separating core facts and optional `git_id`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LabeledWorktree {
    pub facts: WorkspaceWorktreeInfo,
    pub git_id: Option<String>,
}

/// One checkout of a repository as reported by `git worktree list --porcelain`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Checkout {
    pub path: String,
    pub branch: Option<String>,
    pub is_bare: bool,
    pub is_detached: bool,
    pub is_prunable: bool,
}

/// Repository metadata and all associated checkouts.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Repository {
    pub repo_key: String,
    pub repo_name: String,
    pub repo_root: String,
    pub checkout: String,
    pub git_dir: String,
    pub checkouts: Vec<Checkout>,
}

/// Options controlling [`git_environment`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct GitEnvironmentOptions {
    /// Set `GIT_OPTIONAL_LOCKS=0` for read-only git queries (default: `true`).
    pub optional_locks: bool,
    /// Set `GIT_NO_LAZY_FETCH=1` to avoid network fetches on partial clones (default: `false`).
    pub no_lazy_fetch: bool,
}

impl Default for GitEnvironmentOptions {
    fn default() -> Self {
        Self {
            optional_locks: true,
            no_lazy_fetch: false,
        }
    }
}

/// Output of a `git` command invocation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GitOutput {
    pub ok: bool,
    pub stdout: String,
    pub stderr: String,
}

/// Converts a branch name into a folder/workspace name (`branch.trim().replaceAll("/", "-")`).
#[must_use]
pub fn worktree_folder(branch: &str) -> String {
    js_trim(branch).replace('/', "-")
}

/// Herdr's default folder for new checkouts: `<home>/.herdr/worktrees/<repoName>/<branch-as-folder>`.
#[must_use]
pub fn default_checkout_path(home: &str, repo_name: &str, branch: &str) -> String {
    let folder = worktree_folder(branch);
    let joined = Path::new(home)
        .join(".herdr")
        .join("worktrees")
        .join(repo_name)
        .join(folder);
    joined.to_string_lossy().into_owned()
}

/// Parses a workspace's `ovis.worktree` label into [`LabeledWorktree`].
#[must_use]
pub fn labeled_worktree(labels: Option<&BTreeMap<String, String>>) -> Option<LabeledWorktree> {
    let text = labels?.get(WORKTREE_LABEL)?;
    if text.is_empty() {
        return None;
    }
    let value: serde_json::Value = serde_json::from_str(text).ok()?;
    let obj = value.as_object()?;
    let repo_key = obj.get("repo_key")?.as_str()?.to_owned();
    let repo_name = obj.get("repo_name")?.as_str()?.to_owned();
    let repo_root = obj.get("repo_root")?.as_str()?.to_owned();
    let checkout_path = obj.get("checkout_path")?.as_str()?.to_owned();
    let is_linked_worktree = obj.get("is_linked_worktree")?.as_bool()?;
    let git_id = obj
        .get("git_id")
        .and_then(serde_json::Value::as_str)
        .map(ToOwned::to_owned);
    Some(LabeledWorktree {
        facts: WorkspaceWorktreeInfo {
            repo_key,
            repo_name,
            repo_root,
            checkout_path,
            is_linked_worktree,
        },
        git_id,
    })
}

/// Returns a labelled workspace's checkout with its recorded `git_id` (omitted when absent or empty).
#[must_use]
pub fn worktree_of_labels(
    labels: Option<&BTreeMap<String, String>>,
) -> Option<HerdrWorkspaceWorktree> {
    let labeled = labeled_worktree(labels)?;
    let git_id = labeled.git_id.filter(|id| !id.is_empty());
    Some(HerdrWorkspaceWorktree {
        repo_key: labeled.facts.repo_key,
        repo_name: labeled.facts.repo_name,
        repo_root: labeled.facts.repo_root,
        checkout_path: labeled.facts.checkout_path,
        is_linked_worktree: labeled.facts.is_linked_worktree,
        git_id,
    })
}

/// Computes `<dev>:<ino>:<birthtimeMs>` for a `.git` directory, or `None` if unavailable.
#[must_use]
pub fn git_dir_identity(git_dir: &Path) -> Option<String> {
    let meta = std::fs::metadata(git_dir).ok()?;
    #[cfg(unix)]
    let (dev, ino) = {
        use std::os::unix::fs::MetadataExt;
        (meta.dev(), meta.ino())
    };
    #[cfg(not(unix))]
    let (dev, ino) = (0_u64, 0_u64);

    let birth_ms = meta
        .created()
        .ok()
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map(|d| d.as_secs_f64() * 1000.0)
        .unwrap_or(0.0);
    // Match JS integer formatting when fractional part is zero.
    let birth_str = if birth_ms.fract() == 0.0 {
        format!("{birth_ms:.0}")
    } else {
        format!("{birth_ms}")
    };
    Some(format!("{dev}:{ino}:{birth_str}"))
}

/// Serializes worktree facts and a pre-computed `git_id` into the `ovis.worktree` label JSON.
#[must_use]
pub fn worktree_label_with_id(facts: &WorkspaceWorktreeInfo, git_id: Option<&str>) -> String {
    let payload = serde_json::json!({
        "repo_key": facts.repo_key,
        "repo_name": facts.repo_name,
        "repo_root": facts.repo_root,
        "checkout_path": facts.checkout_path,
        "is_linked_worktree": facts.is_linked_worktree,
        "git_id": git_id,
    });
    payload.to_string()
}

/// Serializes worktree facts along with the live [`git_dir_identity`] of `git_dir`.
#[must_use]
pub fn worktree_label(facts: &WorkspaceWorktreeInfo, git_dir: &Path) -> String {
    let id = git_dir_identity(git_dir);
    worktree_label_with_id(facts, id.as_deref())
}

/// Resolves symlinks via `canonicalize`, falling back to `path` unchanged on error.
#[must_use]
pub fn real_path(path: &str) -> String {
    std::fs::canonicalize(path)
        .map(|p| p.to_string_lossy().into_owned())
        .unwrap_or_else(|_| path.to_owned())
}

/// Builds a clean environment for spawning `git` in an arbitrary user repository.
#[must_use]
pub fn git_environment(base_env: &EnvMap, options: GitEnvironmentOptions) -> EnvMap {
    let mut env = EnvMap::new();
    for (name, value) in base_env {
        if STRIPPED_GIT_VARS.contains(&name.as_str()) {
            continue;
        }
        env.insert(name.clone(), value.clone());
    }
    env.insert("GIT_TERMINAL_PROMPT".to_owned(), "0".to_owned());
    if options.optional_locks {
        env.insert("GIT_OPTIONAL_LOCKS".to_owned(), "0".to_owned());
    }
    if options.no_lazy_fetch {
        env.insert("GIT_NO_LAZY_FETCH".to_owned(), "1".to_owned());
    }
    env.insert("LC_ALL".to_owned(), "C".to_owned());
    env
}

/// Runs `git -C <cwd> <args...>` through the injected [`CommandRunner`].
///
/// # Errors
/// Returns [`WorktreeError::WorktreeListFailed`] if `git` cannot be spawned.
pub fn git(
    cwd: &str,
    args: &[&str],
    base_env: &EnvMap,
    runner: &dyn CommandRunner,
) -> Result<GitOutput, WorktreeError> {
    let mut argv = Vec::with_capacity(args.len() + 2);
    argv.push("-C".to_owned());
    argv.push(cwd.to_owned());
    for arg in args {
        argv.push((*arg).to_owned());
    }
    let mut req = CommandRequest::new("git", argv);
    req.env = Some(git_environment(
        base_env,
        GitEnvironmentOptions {
            optional_locks: false,
            no_lazy_fetch: false,
        },
    ));
    req.timeout_ms = Some(GIT_TIMEOUT_MS);

    let out = runner
        .run(&req)
        .map_err(|_| WorktreeError::WorktreeListFailed {
            message: "git could not be started on this PC".to_owned(),
        })?;
    let stdout = String::from_utf8_lossy(&out.stdout).into_owned();
    let stderr_raw = String::from_utf8_lossy(&out.stderr);
    let stderr = js_trim(&stderr_raw).to_owned();
    Ok(GitOutput {
        ok: !out.timed_out && out.code == Some(0),
        stdout,
        stderr,
    })
}

fn nul_block_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        #[allow(clippy::expect_used)]
        Regex::new("\0\0+").expect("valid static regex")
    })
}

fn nl_block_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        #[allow(clippy::expect_used)]
        Regex::new("\n\n+").expect("valid static regex")
    })
}

fn unknown_switch_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        #[allow(clippy::expect_used)]
        Regex::new(r"\bunknown switch\b").expect("valid static regex")
    })
}

/// Parses `git worktree list --porcelain` (with `end = '\0'` for `-z` or `end = '\n'` without).
#[must_use]
pub fn parse_checkouts(porcelain: &str, end: char) -> Vec<Checkout> {
    let splitter = if end == '\0' {
        nul_block_re()
    } else {
        nl_block_re()
    };
    let mut checkouts = Vec::new();
    for block in splitter.split(porcelain) {
        let lines: Vec<&str> = block.split(end).filter(|line| !line.is_empty()).collect();
        let Some(path) = lines
            .iter()
            .find_map(|line| line.strip_prefix("worktree "))
            .filter(|p| !p.is_empty())
        else {
            continue;
        };
        let branch = lines
            .iter()
            .find_map(|line| line.strip_prefix("branch "))
            .map(|b| b.strip_prefix("refs/heads/").unwrap_or(b).to_owned());
        checkouts.push(Checkout {
            path: path.to_owned(),
            branch,
            is_bare: lines.contains(&"bare"),
            is_detached: lines.contains(&"detached"),
            is_prunable: lines
                .iter()
                .any(|line| *line == "prunable" || line.starts_with("prunable ")),
        });
    }
    checkouts
}

fn is_path_absolute(path: &str) -> bool {
    if path.starts_with('/') {
        return true;
    }
    let bytes = path.as_bytes();
    if bytes.len() >= 3
        && bytes[0].is_ascii_alphabetic()
        && bytes[1] == b':'
        && (bytes[2] == b'\\' || bytes[2] == b'/')
    {
        return true;
    }
    path.starts_with("\\\\")
}

fn path_basename(path: &str) -> String {
    let trimmed = path.trim_end_matches('/');
    if trimmed.is_empty() {
        return String::new();
    }
    match trimmed.rsplit_once('/') {
        Some((_, base)) => base.to_owned(),
        None => trimmed.to_owned(),
    }
}

/// Resolves the Git repository and all of its worktree checkouts for `folder`.
///
/// # Errors
/// - [`WorktreeError::NotGitWorktree`] when `folder` is outside a Git worktree.
/// - [`WorktreeError::WorktreeListFailed`] when `git` is missing, older than 2.31, or `git worktree list` fails.
pub fn repository_of(
    folder: &str,
    runner: &dyn CommandRunner,
    base_env: &EnvMap,
    real_path_fn: &dyn Fn(&str) -> String,
) -> Result<Repository, WorktreeError> {
    let where_out = git(
        folder,
        &[
            "rev-parse",
            "--path-format=absolute",
            "--show-toplevel",
            "--git-common-dir",
            "--git-dir",
        ],
        base_env,
        runner,
    )?;
    let mut lines = where_out.stdout.split('\n');
    let top = lines.next().unwrap_or("");
    let common = lines.next().unwrap_or("");
    let own = lines.next().unwrap_or("");
    if !where_out.ok || top.is_empty() || common.is_empty() || own.is_empty() {
        return Err(WorktreeError::NotGitWorktree {
            folder: folder.to_owned(),
        });
    }
    if !is_path_absolute(top) || !is_path_absolute(common) || !is_path_absolute(own) {
        return Err(WorktreeError::WorktreeListFailed {
            message: "git on this PC is older than 2.31, which worktrees here need".to_owned(),
        });
    }

    let mut listed = git(
        folder,
        &["worktree", "list", "--porcelain", "-z"],
        base_env,
        runner,
    )?;
    let by_line = !listed.ok && unknown_switch_re().is_match(&listed.stderr);
    if by_line {
        listed = git(
            folder,
            &["worktree", "list", "--porcelain"],
            base_env,
            runner,
        )?;
    }
    if !listed.ok {
        let message = if listed.stderr.is_empty() {
            "git worktree list failed".to_owned()
        } else {
            listed.stderr
        };
        return Err(WorktreeError::WorktreeListFailed { message });
    }

    let checkouts: Vec<Checkout> =
        parse_checkouts(&listed.stdout, if by_line { '\n' } else { '\0' })
            .into_iter()
            .map(|mut checkout| {
                checkout.path = real_path_fn(&checkout.path);
                checkout
            })
            .collect();
    let root = checkouts
        .first()
        .map(|c| c.path.clone())
        .unwrap_or_else(|| real_path_fn(top));
    Ok(Repository {
        repo_key: real_path_fn(common),
        repo_name: path_basename(&root),
        repo_root: root,
        checkout: real_path_fn(top),
        git_dir: real_path_fn(own),
        checkouts,
    })
}

/// Derives [`WorkspaceWorktreeInfo`] for a given checkout path within `repository`.
#[must_use]
pub fn facts_of(repository: &Repository, checkout: &str) -> WorkspaceWorktreeInfo {
    WorkspaceWorktreeInfo {
        repo_key: repository.repo_key.clone(),
        repo_name: repository.repo_name.clone(),
        repo_root: repository.repo_root.clone(),
        checkout_path: checkout.to_owned(),
        is_linked_worktree: checkout != repository.repo_root,
    }
}

/// Computes a POSIX relative path matching Node's `path.posix.relative(from, to)`.
pub(crate) fn posix_relative(from: &str, to: &str) -> String {
    fn norm(p: &str) -> Vec<&str> {
        let mut out = Vec::new();
        for seg in p.split('/') {
            match seg {
                "" | "." => {}
                ".." => {
                    out.pop();
                }
                other => out.push(other),
            }
        }
        out
    }
    let from_parts = norm(from);
    let to_parts = norm(to);
    let mut common = 0;
    while common < from_parts.len()
        && common < to_parts.len()
        && from_parts[common] == to_parts[common]
    {
        common += 1;
    }
    let mut rel = vec![".."; from_parts.len().saturating_sub(common)];
    for seg in &to_parts[common..] {
        rel.push(*seg);
    }
    rel.join("/")
}

/// Finds the deepest checkout path that contains `folder` (or equals `folder`).
#[must_use]
pub fn checkout_holding(checkouts: &[Checkout], folder: &str) -> Option<String> {
    let mut best: Option<&str> = None;
    for checkout in checkouts {
        let path = checkout.path.as_str();
        let below = posix_relative(path, folder);
        let is_inside = below != ".." && !below.starts_with("../") && !is_path_absolute(&below);
        if is_inside && best.is_none_or(|b| path.len() > b.len()) {
            best = Some(path);
        }
    }
    best.map(ToOwned::to_owned)
}
