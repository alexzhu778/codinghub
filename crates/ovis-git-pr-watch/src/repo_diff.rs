//! Read-only Git repository diff listing, single-file unified patch retrieval, and branch ref listing.
//!
//! 1:1 port of Ovis `server/repo-diff.ts` and `shared/repo-diff.ts`.

use std::collections::HashMap;
use std::fs::{self, File, OpenOptions};
use std::io::{Read, Seek, SeekFrom};
use std::path::Path;

use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest, Sha256};
use thiserror::Error;

use crate::command::{CommandError, CommandRunner, CommandSpec, OutputCapMode};
use crate::js_blank::js_trim;

/// Default maximum number of files returned by [`repo_diff_files`].
pub const REPO_DIFF_MAX_FILES: usize = 2_000;
/// Default maximum stdout bytes read from git listing commands.
pub const REPO_DIFF_MAX_LIST_BYTES: usize = 2 * 1024 * 1024;
/// Default maximum stdout bytes read for a single file's patch.
pub const REPO_DIFF_MAX_PATCH_BYTES: usize = 1024 * 1024;
/// Unchanged context lines around each change (`-U3`).
pub const REPO_DIFF_CONTEXT_LINES: usize = 3;
/// Default deadline per git invocation in milliseconds.
pub const REPO_DIFF_DEADLINE_MS: u64 = 10_000;
/// Default maximum number of refs returned by [`repo_diff_refs`].
pub const REPO_DIFF_MAX_REFS: usize = 200;
/// Maximum UTF-8 byte length of a full refname.
pub const MAX_REFNAME_BYTES: usize = 1_024;

const MAX_PATH_BYTES: usize = 4_096;
const SNIFF_BYTES: usize = 8_192;
const MAX_COMPARISON_BYTES: usize = 8_192;
const REVISION_HASH_MAX_BYTES: u64 = 256 * 1024;
const REVISION_SAMPLE_BYTES: usize = 64 * 1024;

/// Empty tree OIDs for SHA-1 and SHA-256 repositories.
pub const EMPTY_TREE_OIDS: [&str; 2] = [
    "4b825dc642cb6eb9a060e54bf8d69288fbee4904",
    "6ef19b41225c5369f1c104d45d8d85efa9b057b53b14b4b9b939dd74decc5321",
];

const DIFF_FLAGS: [&str; 7] = [
    "--no-color",
    "--no-ext-diff",
    "--no-textconv",
    "--find-renames",
    "--ignore-submodules=dirty",
    "--src-prefix=a/",
    "--dst-prefix=b/",
];

const STRIPPED_GIT_VARS: [&str; 6] = [
    "GIT_DIR",
    "GIT_WORK_TREE",
    "GIT_INDEX_FILE",
    "GIT_COMMON_DIR",
    "GIT_EXTERNAL_DIFF",
    "GIT_PAGER",
];

/// Options configuring `git` execution and output bounds.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct RepoDiffOptions {
    pub git: Option<String>,
    pub deadline_ms: Option<u64>,
    pub max_files: Option<usize>,
    pub max_list_bytes: Option<usize>,
    pub max_patch_bytes: Option<usize>,
    pub max_refs: Option<usize>,
    pub no_lazy_fetch: Option<bool>,
}

/// Resolved configuration context for repository diff operations.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RepoDiffContext {
    pub git: String,
    pub deadline_ms: u64,
    pub max_files: usize,
    pub max_list_bytes: usize,
    pub max_patch_bytes: usize,
    pub max_refs: usize,
    pub no_lazy_fetch: bool,
}

impl RepoDiffContext {
    /// Build a concrete context from optional overrides.
    #[must_use]
    pub fn from_options(options: &RepoDiffOptions) -> Self {
        Self {
            git: options.git.clone().unwrap_or_else(|| "git".to_string()),
            deadline_ms: options.deadline_ms.unwrap_or(REPO_DIFF_DEADLINE_MS),
            max_files: options.max_files.unwrap_or(REPO_DIFF_MAX_FILES),
            max_list_bytes: options.max_list_bytes.unwrap_or(REPO_DIFF_MAX_LIST_BYTES),
            max_patch_bytes: options.max_patch_bytes.unwrap_or(REPO_DIFF_MAX_PATCH_BYTES),
            max_refs: options.max_refs.unwrap_or(REPO_DIFF_MAX_REFS),
            no_lazy_fetch: options.no_lazy_fetch.unwrap_or(false),
        }
    }
}

/// Strongly-typed error returned by repository diff operations.
#[derive(Debug, Error, Clone, PartialEq, Eq)]
pub enum RepoDiffError {
    #[error("git could not be started on this PC")]
    GitUnavailable,
    #[error("git did not answer in time")]
    GitTimeout,
    #[error("that folder is not inside a git working tree")]
    NotARepository,
    #[error("{message}")]
    InvalidRevision { message: String },
    #[error("{message}")]
    RevisionNotFound { message: String },
    #[error("scope must be workspace, staged, commit or branch")]
    InvalidScope,
    #[error("{message}")]
    InvalidComparison { message: String },
    #[error(
        "the repository or its HEAD is no longer the one this comparison was made on; refresh the list"
    )]
    ComparisonChanged,
    #[error("the repository has no commit yet, so there is no branch to compare")]
    UnbornHead,
    #[error("base and HEAD share no history; nothing is compared in its place")]
    NoCommonAncestor,
    #[error("{message}")]
    InvalidPath { message: String },
    #[error("nothing changed at that path in this comparison")]
    NotFound,
    #[error("{message}")]
    GitFailed { message: String },
}

impl RepoDiffError {
    /// Machine-readable Ovis error code.
    #[must_use]
    pub const fn code(&self) -> &'static str {
        match self {
            Self::GitUnavailable => "git_unavailable",
            Self::GitTimeout => "git_timeout",
            Self::NotARepository => "not_a_repository",
            Self::InvalidRevision { .. } => "invalid_revision",
            Self::RevisionNotFound { .. } => "revision_not_found",
            Self::InvalidScope => "invalid_scope",
            Self::InvalidComparison { .. } => "invalid_comparison",
            Self::ComparisonChanged => "comparison_changed",
            Self::UnbornHead => "unborn_head",
            Self::NoCommonAncestor => "no_common_ancestor",
            Self::InvalidPath { .. } => "invalid_path",
            Self::NotFound => "not_found",
            Self::GitFailed { .. } => "git_failed",
        }
    }

    /// HTTP status code matching Ovis `RepoDiffError.status`.
    #[must_use]
    pub const fn status(&self) -> u16 {
        match self {
            Self::InvalidRevision { .. }
            | Self::InvalidScope
            | Self::InvalidComparison { .. }
            | Self::InvalidPath { .. } => 400,
            Self::RevisionNotFound { .. } | Self::NotFound => 404,
            Self::NotARepository
            | Self::ComparisonChanged
            | Self::UnbornHead
            | Self::NoCommonAncestor => 409,
            Self::GitFailed { .. } => 500,
            Self::GitUnavailable => 503,
            Self::GitTimeout => 504,
        }
    }
}

/// Comparison scope for repository diffs.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum RepoDiffScope {
    Workspace,
    Staged,
    Commit,
    Branch,
}

/// Pinned branch comparison identity returned by `repo_diff_files` and consumed by `repo_diff_file`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RepoBranchComparison {
    pub repository_root: String,
    pub head_oid: String,
    pub base_oid: String,
    pub merge_base_oid: String,
}

/// One branch ref entry returned by [`repo_diff_refs`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RepoDiffRef {
    pub name: String,
    pub oid: String,
}

/// Limits metadata for [`RepoDiffRefs`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RepoDiffRefsLimits {
    pub max_refs: usize,
    pub max_list_bytes: usize,
}

/// Branch ref listing (`GET /api/workspace/diff/refs`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RepoDiffRefs {
    pub repository: RepoDiffRepository,
    pub refs: Vec<RepoDiffRef>,
    pub truncated: bool,
    pub limits: RepoDiffRefsLimits,
}

/// Change status for a single file in a diff.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RepoDiffStatus {
    Added,
    Deleted,
    Modified,
    Renamed,
    Copied,
    TypeChanged,
    Unmerged,
    Untracked,
}

/// Repository identity and HEAD metadata.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RepoDiffRepository {
    pub root: String,
    pub branch: Option<String>,
    pub head: Option<String>,
    pub detached: bool,
    pub unborn: bool,
}

/// One changed file in a repository diff listing or patch response.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RepoDiffFile {
    pub path: String,
    pub old_path: Option<String>,
    pub status: RepoDiffStatus,
    pub additions: Option<u64>,
    pub deletions: Option<u64>,
    pub binary: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub revision: Option<String>,
}

/// Limits metadata for [`RepoDiffFileList`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RepoDiffFileListLimits {
    pub max_files: usize,
    pub max_list_bytes: usize,
}

/// Changed file listing (`GET /api/workspace/diff/files`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RepoDiffFileList {
    pub repository: RepoDiffRepository,
    pub scope: RepoDiffScope,
    pub base: Option<String>,
    pub head: Option<String>,
    pub comparison: Option<RepoBranchComparison>,
    pub files: Vec<RepoDiffFile>,
    pub total: Option<usize>,
    pub truncated: bool,
    pub limits: RepoDiffFileListLimits,
}

/// Reason why a file's unified patch is unavailable.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RepoDiffUnavailable {
    Binary,
    TooLarge,
    Unmerged,
    Unsupported,
}

/// Limits metadata for [`RepoDiffFilePatch`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RepoDiffFilePatchLimits {
    pub max_patch_bytes: usize,
    pub context_lines: usize,
}

/// Single-file unified diff patch (`GET /api/workspace/diff/file`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RepoDiffFilePatch {
    pub repository: RepoDiffRepository,
    pub scope: RepoDiffScope,
    pub base: Option<String>,
    pub head: Option<String>,
    pub comparison: Option<RepoBranchComparison>,
    pub file: RepoDiffFile,
    pub patch: Option<String>,
    pub unavailable: Option<RepoDiffUnavailable>,
    pub truncated: bool,
    pub limits: RepoDiffFilePatchLimits,
}

/// Query parameters for [`repo_diff_files`] and [`repo_diff_file`].
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct RepoDiffQuery {
    pub scope: Option<String>,
    pub base: Option<String>,
    pub head: Option<String>,
    pub comparison: Option<String>,
    pub path: Option<String>,
    pub old_path: Option<String>,
}

/// Raw result from running a single read-only `git` command.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GitRun {
    pub code: Option<i32>,
    pub stdout: String,
    pub overflow: bool,
}

/// Build the clean environment overrides and removals for spawning `git`.
#[must_use]
pub fn git_environment(
    optional_locks: bool,
    no_lazy_fetch: bool,
) -> (Vec<(String, String)>, Vec<String>) {
    let mut set = vec![
        ("GIT_TERMINAL_PROMPT".to_string(), "0".to_string()),
        ("LC_ALL".to_string(), "C".to_string()),
    ];
    if optional_locks {
        set.push(("GIT_OPTIONAL_LOCKS".to_string(), "0".to_string()));
    }
    if no_lazy_fetch {
        set.push(("GIT_NO_LAZY_FETCH".to_string(), "1".to_string()));
    }
    let remove = STRIPPED_GIT_VARS.iter().map(|s| (*s).to_string()).collect();
    (set, remove)
}

/// Execute one read-only `git` command in `cwd` using `runner`.
pub fn run_git(
    context: &RepoDiffContext,
    cwd: &Path,
    args: &[&str],
    max_bytes: usize,
    runner: &dyn CommandRunner,
) -> Result<GitRun, RepoDiffError> {
    let mut argv = vec![
        "--no-pager".to_string(),
        "--no-optional-locks".to_string(),
        "--literal-pathspecs".to_string(),
        "-c".to_string(),
        "core.quotePath=false".to_string(),
        "-c".to_string(),
        "core.fsmonitor=".to_string(),
        "-c".to_string(),
        "color.ui=never".to_string(),
        "-C".to_string(),
        cwd.to_string_lossy().into_owned(),
    ];
    argv.extend(args.iter().map(|s| (*s).to_string()));

    let (env_set, env_remove) = git_environment(true, context.no_lazy_fetch);
    let spec = CommandSpec {
        program: context.git.clone(),
        args: argv,
        cwd: None,
        env_set,
        env_remove,
        max_stdout_bytes: max_bytes,
        stdout_cap_mode: OutputCapMode::HeadCap,
        max_stderr_bytes: 0,
        deadline_ms: context.deadline_ms,
    };

    let output = runner.run(&spec).map_err(|err| match err {
        CommandError::SpawnFailed { .. } => RepoDiffError::GitUnavailable,
        CommandError::TimedOut { .. } => RepoDiffError::GitTimeout,
        CommandError::Io(io_err) => RepoDiffError::GitFailed {
            message: io_err.to_string(),
        },
    })?;

    Ok(GitRun {
        code: if output.stdout_overflow {
            None
        } else {
            output.exit_code
        },
        stdout: String::from_utf8_lossy(&output.stdout).into_owned(),
        overflow: output.stdout_overflow,
    })
}

fn strip_trailing_eol(s: &str) -> &str {
    #[cfg(windows)]
    {
        if let Some(stripped) = s.strip_suffix("\r\n") {
            return stripped;
        }
        s.strip_suffix('\n').unwrap_or(s)
    }
    #[cfg(not(windows))]
    {
        s.strip_suffix('\n').unwrap_or(s)
    }
}

fn resolve_root(
    context: &RepoDiffContext,
    cwd: &Path,
    runner: &dyn CommandRunner,
) -> Result<String, RepoDiffError> {
    let top = run_git(
        context,
        cwd,
        &["rev-parse", "--show-toplevel"],
        16 * 1024,
        runner,
    )?;
    let root = strip_trailing_eol(&top.stdout);
    if top.code != Some(0) || root.is_empty() {
        return Err(RepoDiffError::NotARepository);
    }
    Ok(root.to_string())
}

/// Inspect repository root, active branch, HEAD OID, detached, and unborn state.
pub fn repository_of(
    context: &RepoDiffContext,
    cwd: &Path,
    runner: &dyn CommandRunner,
) -> Result<RepoDiffRepository, RepoDiffError> {
    let root = resolve_root(context, cwd, runner)?;
    let root_path = Path::new(&root);
    let branch_run = run_git(
        context,
        root_path,
        &["symbolic-ref", "--quiet", "--short", "HEAD"],
        16 * 1024,
        runner,
    )?;
    let head_run = run_git(
        context,
        root_path,
        &["rev-parse", "--quiet", "--verify", "HEAD^{commit}"],
        1024,
        runner,
    )?;
    let oid = if head_run.code == Some(0) {
        js_trim(&head_run.stdout)
    } else {
        ""
    };
    let name = if branch_run.code == Some(0) {
        strip_trailing_eol(&branch_run.stdout)
    } else {
        ""
    };
    Ok(RepoDiffRepository {
        root,
        branch: if name.is_empty() {
            None
        } else {
            Some(name.to_string())
        },
        head: if oid.is_empty() {
            None
        } else {
            Some(oid.to_string())
        },
        detached: name.is_empty() && !oid.is_empty(),
        unborn: oid.is_empty(),
    })
}

/// Check whether `s` is a valid full Git OID (40-char SHA-1 or 64-char SHA-256 lowercase hex).
#[must_use]
pub fn is_valid_oid(s: &str) -> bool {
    (s.len() == 40 || s.len() == 64) && s.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

fn is_short_revision(value: &str) -> bool {
    let bytes = value.as_bytes();
    if bytes.is_empty() || bytes.len() > 200 {
        return false;
    }
    if !bytes[0].is_ascii_alphanumeric() {
        return false;
    }
    if !bytes[1..].iter().all(|&b| {
        b.is_ascii_alphanumeric()
            || matches!(
                b,
                b'.' | b'_' | b'/' | b'~' | b'^' | b'@' | b'{' | b'}' | b'-'
            )
    }) {
        return false;
    }
    !value.contains("..")
}

fn is_full_refname_shape(value: &str) -> bool {
    let rest = if let Some(r) = value.strip_prefix("refs/heads/") {
        r
    } else if let Some(r) = value.strip_prefix("refs/remotes/") {
        r
    } else {
        return false;
    };
    if rest.is_empty() {
        return false;
    }
    !rest.bytes().any(|b| b <= 0x1f || b == 0x7f)
}

/// Validate a revision name or full branch refname before passing it to `git rev-parse`.
pub fn check_revision(
    context: &RepoDiffContext,
    root: &Path,
    name: &str,
    value: &str,
    runner: &dyn CommandRunner,
) -> Result<(), RepoDiffError> {
    if is_short_revision(value) {
        return Ok(());
    }
    if is_full_refname_shape(value)
        && value.len() <= MAX_REFNAME_BYTES
        && run_git(context, root, &["check-ref-format", value], 1024, runner)?.code == Some(0)
    {
        return Ok(());
    }
    Err(RepoDiffError::InvalidRevision {
        message: format!(
            "{name} must name one commit: a hash, a branch, a tag or an expression such as HEAD~1"
        ),
    })
}

/// Validate and resolve a revision expression to a full commit OID.
pub fn resolve_revision(
    context: &RepoDiffContext,
    root: &Path,
    name: &str,
    value: &str,
    runner: &dyn CommandRunner,
) -> Result<String, RepoDiffError> {
    check_revision(context, root, name, value, runner)?;
    let spec = format!("{value}^{{commit}}");
    let parsed = run_git(
        context,
        root,
        &[
            "rev-parse",
            "--quiet",
            "--verify",
            "--end-of-options",
            &spec,
        ],
        1024,
        runner,
    )?;
    let oid = js_trim(&parsed.stdout);
    if parsed.code != Some(0) || !is_valid_oid(oid) {
        return Err(RepoDiffError::RevisionNotFound {
            message: format!("{name} names no commit in this repository"),
        });
    }
    Ok(oid.to_string())
}

fn resolve_base(
    context: &RepoDiffContext,
    root: &Path,
    value: &str,
    runner: &dyn CommandRunner,
) -> Result<String, RepoDiffError> {
    if !EMPTY_TREE_OIDS.contains(&value) {
        return resolve_revision(context, root, "base", value, runner);
    }
    let spec = format!("{value}^{{tree}}");
    let tree = run_git(
        context,
        root,
        &[
            "rev-parse",
            "--quiet",
            "--verify",
            "--end-of-options",
            &spec,
        ],
        1024,
        runner,
    )?;
    if tree.code != Some(0) || js_trim(&tree.stdout) != value {
        return Err(RepoDiffError::RevisionNotFound {
            message: "base names no commit in this repository".to_string(),
        });
    }
    Ok(value.to_string())
}

fn merge_base_of(
    context: &RepoDiffContext,
    root: &Path,
    base: &str,
    head: &str,
    runner: &dyn CommandRunner,
) -> Result<Option<String>, RepoDiffError> {
    let run = run_git(
        context,
        root,
        &["merge-base", "--end-of-options", base, head],
        1024,
        runner,
    )?;
    let oid = js_trim(&run.stdout);
    if run.code == Some(0) && is_valid_oid(oid) {
        return Ok(Some(oid.to_string()));
    }
    if run.code == Some(1) && oid.is_empty() {
        return Ok(None);
    }
    Err(RepoDiffError::GitFailed {
        message: "git could not find the merge base".to_string(),
    })
}

fn scope_of(value: Option<&str>) -> Result<RepoDiffScope, RepoDiffError> {
    match value {
        None | Some("") | Some("workspace") => Ok(RepoDiffScope::Workspace),
        Some("staged") => Ok(RepoDiffScope::Staged),
        Some("commit") => Ok(RepoDiffScope::Commit),
        Some("branch") => Ok(RepoDiffScope::Branch),
        Some(_) => Err(RepoDiffError::InvalidScope),
    }
}

fn parse_comparison(value: &str) -> Result<RepoBranchComparison, RepoDiffError> {
    let invalid = || {
        RepoDiffError::InvalidComparison {
        message: "comparison must be the identity a branch list answered with: its repository root and three commit hashes".to_string(),
    }
    };
    if value.len() > MAX_COMPARISON_BYTES {
        return Err(invalid());
    }
    let parsed: Value = serde_json::from_str(value).map_err(|_| invalid())?;
    let Some(obj) = parsed.as_object() else {
        return Err(invalid());
    };
    const KEYS: [&str; 4] = ["repository_root", "head_oid", "base_oid", "merge_base_oid"];
    if obj.keys().any(|k| !KEYS.contains(&k.as_str())) {
        return Err(invalid());
    }
    let mut vals: [&str; 4] = [""; 4];
    for (idx, key) in KEYS.iter().enumerate() {
        let Some(field) = obj.get(*key).and_then(Value::as_str) else {
            return Err(invalid());
        };
        if field.is_empty() || field.contains('\0') {
            return Err(invalid());
        }
        if *key != "repository_root" && !is_valid_oid(field) {
            return Err(invalid());
        }
        vals[idx] = field;
    }
    Ok(RepoBranchComparison {
        repository_root: vals[0].to_string(),
        head_oid: vals[1].to_string(),
        base_oid: vals[2].to_string(),
        merge_base_oid: vals[3].to_string(),
    })
}

fn repository_path<'a>(name: &str, value: &'a str) -> Result<&'a str, RepoDiffError> {
    if value.is_empty()
        || value.contains('\0')
        || value.starts_with('/')
        || value.len() > MAX_PATH_BYTES
        || value
            .split('/')
            .any(|seg| seg == ".." || seg == "." || seg.is_empty())
    {
        return Err(RepoDiffError::InvalidPath {
            message: format!("{name} must be a file path relative to the repository root"),
        });
    }
    Ok(value)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ComparisonKind {
    Files,
    File,
}

struct Comparison {
    scope: RepoDiffScope,
    base: Option<String>,
    head: Option<String>,
    comparison: Option<RepoBranchComparison>,
    args: Vec<String>,
}

fn comparison_of(
    context: &RepoDiffContext,
    repository: &RepoDiffRepository,
    params: &RepoDiffQuery,
    kind: ComparisonKind,
    runner: &dyn CommandRunner,
) -> Result<Comparison, RepoDiffError> {
    let scope = scope_of(params.scope.as_deref())?;
    let base = params.base.as_deref();
    let head = params.head.as_deref();
    let pinned = params.comparison.as_deref();

    if scope != RepoDiffScope::Branch && pinned.is_some() {
        return Err(RepoDiffError::InvalidComparison {
            message: "comparison applies to scope=branch only".to_string(),
        });
    }
    if scope == RepoDiffScope::Workspace || scope == RepoDiffScope::Staged {
        if base.is_some() || head.is_some() {
            return Err(RepoDiffError::InvalidRevision {
                message: "base and head apply to scope=commit and scope=branch only".to_string(),
            });
        }
        return Ok(Comparison {
            scope,
            base: None,
            head: None,
            comparison: None,
            args: if scope == RepoDiffScope::Staged {
                vec!["--cached".to_string()]
            } else {
                Vec::new()
            },
        });
    }

    let root = Path::new(&repository.root);
    if scope == RepoDiffScope::Commit {
        let Some(base_val) = base else {
            return Err(RepoDiffError::InvalidRevision {
                message: "scope=commit needs a base revision".to_string(),
            });
        };
        let from = resolve_base(context, root, base_val, runner)?;
        let to = resolve_revision(context, root, "head", head.unwrap_or("HEAD"), runner)?;
        return Ok(Comparison {
            scope,
            base: Some(from.clone()),
            head: Some(to.clone()),
            comparison: None,
            args: vec![from, to],
        });
    }

    if head.is_some() {
        return Err(RepoDiffError::InvalidRevision {
            message: "scope=branch compares the working tree; head applies to scope=commit only"
                .to_string(),
        });
    }

    if kind == ComparisonKind::File {
        let Some(pinned_val) = pinned else {
            return Err(RepoDiffError::InvalidComparison {
                message: "a branch patch needs the comparison its list answered with".to_string(),
            });
        };
        let identity = parse_comparison(pinned_val)?;
        if identity.repository_root != repository.root
            || repository.head.as_deref() != Some(identity.head_oid.as_str())
        {
            return Err(RepoDiffError::ComparisonChanged);
        }
        let resolved_base = resolve_revision(context, root, "base", &identity.base_oid, runner)?;
        let resolved_mb = merge_base_of(
            context,
            root,
            &identity.base_oid,
            &identity.head_oid,
            runner,
        )?;
        if resolved_base != identity.base_oid
            || resolved_mb.as_deref() != Some(identity.merge_base_oid.as_str())
        {
            return Err(RepoDiffError::InvalidComparison {
                message: "comparison does not name a merge base of this repository's commits"
                    .to_string(),
            });
        }
        return Ok(Comparison {
            scope,
            base: Some(identity.base_oid.clone()),
            head: Some(identity.head_oid.clone()),
            args: vec![identity.merge_base_oid.clone()],
            comparison: Some(identity),
        });
    }

    if pinned.is_some() {
        return Err(RepoDiffError::InvalidComparison {
            message: "comparison applies to a patch read; a list names its base".to_string(),
        });
    }
    let Some(base_val) = base else {
        return Err(RepoDiffError::InvalidRevision {
            message: "scope=branch needs a base branch or commit".to_string(),
        });
    };
    check_revision(context, root, "base", base_val, runner)?;
    let Some(repo_head) = repository.head.as_deref() else {
        return Err(RepoDiffError::UnbornHead);
    };
    let from = resolve_revision(context, root, "base", base_val, runner)?;
    let Some(merge_base) = merge_base_of(context, root, &from, repo_head, runner)? else {
        return Err(RepoDiffError::NoCommonAncestor);
    };
    let identity = RepoBranchComparison {
        repository_root: repository.root.clone(),
        head_oid: repo_head.to_string(),
        base_oid: from.clone(),
        merge_base_oid: merge_base.clone(),
    };
    Ok(Comparison {
        scope,
        base: Some(from),
        head: Some(repo_head.to_string()),
        comparison: Some(identity),
        args: vec![merge_base],
    })
}

fn sha256_short_hex(bytes: &[u8]) -> String {
    let digest = Sha256::digest(bytes);
    let mut hex = String::with_capacity(16);
    for b in &digest[..8] {
        use std::fmt::Write as _;
        let _ = write!(&mut hex, "{b:02x}");
    }
    hex
}

fn hash_file_range(file: &mut File, start: u64, length: usize) -> std::io::Result<String> {
    file.seek(SeekFrom::Start(start))?;
    let mut buf = vec![0u8; length];
    let mut offset = 0usize;
    while offset < length {
        let n = file.read(&mut buf[offset..])?;
        if n == 0 {
            break;
        }
        offset += n;
    }
    Ok(sha256_short_hex(&buf[..offset]))
}

fn open_readonly_nofollow(path: &Path) -> std::io::Result<File> {
    let mut opts = OpenOptions::new();
    opts.read(true);
    opts.open(path)
}

fn worktree_revision(full_path: &Path) -> String {
    let Ok(stat) = fs::symlink_metadata(full_path) else {
        return "missing".to_string();
    };
    if stat.file_type().is_symlink() {
        return match fs::read_link(full_path) {
            Ok(target) => format!(
                "link:{}",
                sha256_short_hex(target.to_string_lossy().as_bytes())
            ),
            Err(_) => "missing".to_string(),
        };
    }

    #[cfg(unix)]
    let (mode, _size, stamp, dev, ino) = {
        use std::os::unix::fs::MetadataExt as _;
        let mode = stat.mode();
        let size = stat.size();
        let mtime_ns = i128::from(stat.mtime()) * 1_000_000_000 + i128::from(stat.mtime_nsec());
        let ctime_ns = i128::from(stat.ctime()) * 1_000_000_000 + i128::from(stat.ctime_nsec());
        (
            mode,
            size,
            format!("{mode}:{size}:{mtime_ns}:{ctime_ns}"),
            stat.dev(),
            stat.ino(),
        )
    };
    #[cfg(not(unix))]
    let (mode, _size, stamp, dev, ino) = {
        let size = stat.len();
        (0u32, size, format!("0:{size}:0:0"), 0u64, 0u64)
    };

    if !stat.is_file() {
        return stamp;
    }
    let Ok(mut file) = open_readonly_nofollow(full_path) else {
        return "missing".to_string();
    };
    let Ok(opened) = file.metadata() else {
        return "missing".to_string();
    };

    #[cfg(unix)]
    let same_file = {
        use std::os::unix::fs::MetadataExt as _;
        opened.is_file() && opened.dev() == dev && opened.ino() == ino
    };
    #[cfg(not(unix))]
    let same_file = {
        let _ = (dev, ino);
        opened.is_file()
    };

    if !same_file {
        return "changed".to_string();
    }

    let opened_size = opened.len();
    if opened_size <= REVISION_HASH_MAX_BYTES {
        let Ok(hash) = hash_file_range(&mut file, 0, opened_size as usize) else {
            return "missing".to_string();
        };
        return format!("{mode}:{opened_size}:{hash}");
    }

    let Ok(head) = hash_file_range(&mut file, 0, REVISION_SAMPLE_BYTES) else {
        return "missing".to_string();
    };
    let tail_start = opened_size.saturating_sub(REVISION_SAMPLE_BYTES as u64);
    let Ok(tail) = hash_file_range(&mut file, tail_start, REVISION_SAMPLE_BYTES) else {
        return "missing".to_string();
    };
    format!("{stamp}:{head}:{tail}")
}

fn nul_fields(output: &str) -> Vec<&str> {
    match output.rfind('\0') {
        Some(end) => output[..end].split('\0').collect(),
        None => Vec::new(),
    }
}

fn status_from_letter(letter: u8) -> Option<RepoDiffStatus> {
    match letter {
        b'A' => Some(RepoDiffStatus::Added),
        b'D' => Some(RepoDiffStatus::Deleted),
        b'M' => Some(RepoDiffStatus::Modified),
        b'R' => Some(RepoDiffStatus::Renamed),
        b'C' => Some(RepoDiffStatus::Copied),
        b'T' => Some(RepoDiffStatus::TypeChanged),
        b'U' => Some(RepoDiffStatus::Unmerged),
        _ => None,
    }
}

fn cmp_utf16(a: &str, b: &str) -> std::cmp::Ordering {
    a.encode_utf16().cmp(b.encode_utf16())
}

struct PendingFile {
    file: RepoDiffFile,
    git_revision: String,
    worktree: bool,
}

struct Listing {
    files: Vec<RepoDiffFile>,
    total: usize,
    complete: bool,
}

fn changed_files(
    context: &RepoDiffContext,
    root: &Path,
    comparison: &Comparison,
    pathspec: &[&str],
    limit: Option<usize>,
    runner: &dyn CommandRunner,
) -> Result<Listing, RepoDiffError> {
    let mut raw_args: Vec<&str> =
        Vec::with_capacity(DIFF_FLAGS.len() + 6 + comparison.args.len() + pathspec.len());
    raw_args.push("diff");
    raw_args.extend_from_slice(&DIFF_FLAGS);
    raw_args.extend_from_slice(&["--raw", "--abbrev=16", "-z"]);
    for a in &comparison.args {
        raw_args.push(a.as_str());
    }
    raw_args.push("--");
    raw_args.extend_from_slice(pathspec);

    let mut numstat_args: Vec<&str> =
        Vec::with_capacity(DIFF_FLAGS.len() + 5 + comparison.args.len() + pathspec.len());
    numstat_args.push("diff");
    numstat_args.extend_from_slice(&DIFF_FLAGS);
    numstat_args.extend_from_slice(&["--numstat", "-z"]);
    for a in &comparison.args {
        numstat_args.push(a.as_str());
    }
    numstat_args.push("--");
    numstat_args.extend_from_slice(pathspec);

    let names = run_git(context, root, &raw_args, context.max_list_bytes, runner)?;
    let counts = run_git(context, root, &numstat_args, context.max_list_bytes, runner)?;
    let others = if comparison.scope == RepoDiffScope::Workspace
        || comparison.scope == RepoDiffScope::Branch
    {
        let mut ls_args: Vec<&str> = vec!["ls-files", "-z", "--others", "--exclude-standard", "--"];
        ls_args.extend_from_slice(pathspec);
        run_git(context, root, &ls_args, context.max_list_bytes, runner)?
    } else {
        GitRun {
            code: Some(0),
            stdout: String::new(),
            overflow: false,
        }
    };

    for run in [&names, &counts, &others] {
        if !run.overflow && run.code != Some(0) {
            return Err(RepoDiffError::GitFailed {
                message: "git could not compare this repository".to_string(),
            });
        }
    }

    let mut stats: HashMap<String, (Option<u64>, Option<u64>, bool)> = HashMap::new();
    let numbers = nul_fields(&counts.stdout);
    let mut index = 0usize;
    while index < numbers.len() {
        let mut parts = numbers[index].splitn(3, '\t');
        let Some(added) = parts.next() else { break };
        let Some(deleted) = parts.next() else { break };
        let mut path = parts.next().unwrap_or("");
        if path.is_empty() {
            path = numbers.get(index + 2).copied().unwrap_or("");
            index += 2;
        }
        if path.is_empty() {
            break;
        }
        let binary = added == "-" || deleted == "-";
        let additions = if binary {
            None
        } else {
            added.parse::<u64>().ok()
        };
        let deletions = if binary {
            None
        } else {
            deleted.parse::<u64>().ok()
        };
        stats.insert(path.to_string(), (additions, deletions, binary));
        index += 1;
    }

    let mut found: HashMap<String, PendingFile> = HashMap::new();
    let named = nul_fields(&names.stdout);
    let mut idx = 0usize;
    while idx < named.len() {
        let entry = named[idx];
        if !entry.starts_with(':') {
            break;
        }
        let mut cols = entry.split(' ');
        let _src_mode = cols.next();
        let _dst_mode = cols.next();
        let _src_oid = cols.next();
        let Some(dst_oid) = cols.next() else { break };
        let Some(raw_status) = cols.next() else { break };
        let Some(&letter) = raw_status.as_bytes().first() else {
            break;
        };
        let Some(status) = status_from_letter(letter) else {
            break;
        };
        let paired = letter == b'R' || letter == b'C';
        let path_idx = idx + if paired { 2 } else { 1 };
        let Some(&path) = named.get(path_idx) else {
            break;
        };
        let old_path = if paired {
            named.get(idx + 1).map(|s| (*s).to_string())
        } else {
            None
        };
        let stat = if status == RepoDiffStatus::Unmerged {
            None
        } else {
            stats.get(path).copied()
        };
        let file = RepoDiffFile {
            path: path.to_string(),
            old_path,
            status,
            additions: stat.and_then(|s| s.0),
            deletions: stat.and_then(|s| s.1),
            binary: stat.map(|s| s.2),
            revision: None,
        };
        let already_unmerged = found
            .get(path)
            .is_some_and(|existing| existing.file.status == RepoDiffStatus::Unmerged);
        if !already_unmerged {
            let zero_dst = !dst_oid.is_empty() && dst_oid.bytes().all(|b| b == b'0');
            found.insert(
                path.to_string(),
                PendingFile {
                    file,
                    git_revision: entry.to_string(),
                    worktree: status != RepoDiffStatus::Deleted && zero_dst,
                },
            );
        }
        idx += if paired { 3 } else { 2 };
    }

    for path in nul_fields(&others.stdout) {
        found
            .entry(path.to_string())
            .or_insert_with(|| PendingFile {
                file: RepoDiffFile {
                    path: path.to_string(),
                    old_path: None,
                    status: RepoDiffStatus::Untracked,
                    additions: None,
                    deletions: None,
                    binary: None,
                    revision: None,
                },
                git_revision: String::new(),
                worktree: true,
            });
    }

    let mut sorted: Vec<PendingFile> = found.into_values().collect();
    sorted.sort_by(|a, b| cmp_utf16(&a.file.path, &b.file.path));
    let total = sorted.len();
    if let Some(max) = limit {
        sorted.truncate(max);
    }

    let files = sorted
        .into_iter()
        .map(|mut pending| {
            let rev = if pending.worktree {
                format!(
                    "{}:wt:{}",
                    pending.git_revision,
                    worktree_revision(&root.join(&pending.file.path))
                )
            } else {
                pending.git_revision
            };
            pending.file.revision = Some(rev);
            pending.file
        })
        .collect();

    Ok(Listing {
        files,
        total,
        complete: !names.overflow && !others.overflow,
    })
}

/// List changed files in a repository for the requested scope (`workspace`, `staged`, `commit`, or `branch`).
pub fn repo_diff_files(
    cwd: &Path,
    params: &RepoDiffQuery,
    options: &RepoDiffOptions,
    runner: &dyn CommandRunner,
) -> Result<RepoDiffFileList, RepoDiffError> {
    let context = RepoDiffContext::from_options(options);
    let repository = repository_of(&context, cwd, runner)?;
    let comparison = comparison_of(&context, &repository, params, ComparisonKind::Files, runner)?;
    let root = Path::new(&repository.root);
    let listing = changed_files(
        &context,
        root,
        &comparison,
        &[],
        Some(context.max_files),
        runner,
    )?;
    Ok(RepoDiffFileList {
        repository,
        scope: comparison.scope,
        base: comparison.base,
        head: comparison.head,
        comparison: comparison.comparison,
        files: listing.files,
        total: if listing.complete {
            Some(listing.total)
        } else {
            None
        },
        truncated: !listing.complete || listing.total > context.max_files,
        limits: RepoDiffFileListLimits {
            max_files: context.max_files,
            max_list_bytes: context.max_list_bytes,
        },
    })
}

enum UntrackedKind {
    Text,
    Binary,
    TooLarge,
    Unsupported,
}

fn untracked_kind(path: &Path, max_bytes: usize) -> UntrackedKind {
    let Ok(stat) = fs::symlink_metadata(path) else {
        return UntrackedKind::Unsupported;
    };
    if !stat.is_file() {
        return UntrackedKind::Unsupported;
    }
    if stat.len() > max_bytes as u64 {
        return UntrackedKind::TooLarge;
    }
    let Ok(mut file) = File::open(path) else {
        return UntrackedKind::Unsupported;
    };
    let mut buf = [0u8; SNIFF_BYTES];
    match file.read(&mut buf) {
        Ok(n) => {
            if buf[..n].contains(&0) {
                UntrackedKind::Binary
            } else {
                UntrackedKind::Text
            }
        }
        Err(_) => UntrackedKind::Unsupported,
    }
}

/// Read the unified diff patch for a single file in a repository comparison.
pub fn repo_diff_file(
    cwd: &Path,
    params: &RepoDiffQuery,
    options: &RepoDiffOptions,
    runner: &dyn CommandRunner,
) -> Result<RepoDiffFilePatch, RepoDiffError> {
    let context = RepoDiffContext::from_options(options);
    let path = repository_path("path", params.path.as_deref().unwrap_or(""))?.to_string();
    let old_path = match params.old_path.as_deref() {
        None | Some("") => None,
        Some(raw) => Some(repository_path("old_path", raw)?.to_string()),
    };

    let repository = repository_of(&context, cwd, runner)?;
    let comparison = comparison_of(&context, &repository, params, ComparisonKind::File, runner)?;
    let pathspec: Vec<&str> = match old_path.as_deref() {
        Some(old) if old != path => vec![old, path.as_str()],
        _ => vec![path.as_str()],
    };

    let make_answer = |patch: Option<String>,
                       unavailable: Option<RepoDiffUnavailable>,
                       described: RepoDiffFile| {
        RepoDiffFilePatch {
            repository: repository.clone(),
            scope: comparison.scope,
            base: comparison.base.clone(),
            head: comparison.head.clone(),
            comparison: comparison.comparison.clone(),
            file: described,
            patch,
            unavailable,
            truncated: unavailable == Some(RepoDiffUnavailable::TooLarge),
            limits: RepoDiffFilePatchLimits {
                max_patch_bytes: context.max_patch_bytes,
                context_lines: REPO_DIFF_CONTEXT_LINES,
            },
        }
    };

    let read_result = (|| -> Result<RepoDiffFilePatch, RepoDiffError> {
        let root = Path::new(&repository.root);
        let listing = changed_files(&context, root, &comparison, &pathspec, None, runner)?;
        let Some(file) = listing.files.into_iter().find(|c| c.path == path) else {
            return Err(RepoDiffError::NotFound);
        };
        if let Some(old) = old_path.as_deref()
            && file.old_path.as_deref() != Some(old)
        {
            return Err(RepoDiffError::InvalidPath {
                message: "old_path no longer belongs to this file's change; refresh the list"
                    .to_string(),
            });
        }
        if file.status == RepoDiffStatus::Unmerged {
            return Ok(make_answer(None, Some(RepoDiffUnavailable::Unmerged), file));
        }
        if file.binary == Some(true) {
            return Ok(make_answer(None, Some(RepoDiffUnavailable::Binary), file));
        }

        let context_flag = format!("-U{REPO_DIFF_CONTEXT_LINES}");
        let run = if file.status == RepoDiffStatus::Untracked {
            match untracked_kind(&root.join(&path), context.max_patch_bytes) {
                UntrackedKind::Binary => {
                    let mut f = file;
                    f.binary = Some(true);
                    return Ok(make_answer(None, Some(RepoDiffUnavailable::Binary), f));
                }
                UntrackedKind::TooLarge => {
                    return Ok(make_answer(None, Some(RepoDiffUnavailable::TooLarge), file));
                }
                UntrackedKind::Unsupported => {
                    return Ok(make_answer(
                        None,
                        Some(RepoDiffUnavailable::Unsupported),
                        file,
                    ));
                }
                UntrackedKind::Text => {
                    let mut args = vec!["diff", "--no-index"];
                    args.extend_from_slice(&DIFF_FLAGS);
                    args.push(context_flag.as_str());
                    args.push("--");
                    args.push("/dev/null");
                    args.push(path.as_str());
                    let r = run_git(&context, root, &args, context.max_patch_bytes, runner)?;
                    if !r.overflow && r.code != Some(1) && r.code != Some(0) {
                        return Err(RepoDiffError::GitFailed {
                            message: "git could not read that file".to_string(),
                        });
                    }
                    r
                }
            }
        } else {
            let mut args = vec!["diff"];
            args.extend_from_slice(&DIFF_FLAGS);
            args.push(context_flag.as_str());
            for a in &comparison.args {
                args.push(a.as_str());
            }
            args.push("--");
            args.extend_from_slice(&pathspec);
            let r = run_git(&context, root, &args, context.max_patch_bytes, runner)?;
            if !r.overflow && r.code != Some(0) {
                return Err(RepoDiffError::GitFailed {
                    message: "git could not compare that file".to_string(),
                });
            }
            r
        };

        if run.overflow {
            return Ok(make_answer(None, Some(RepoDiffUnavailable::TooLarge), file));
        }
        if run.stdout.is_empty() {
            return Err(RepoDiffError::NotFound);
        }
        if !run.stdout.starts_with("diff --git ") {
            return Ok(make_answer(
                None,
                Some(RepoDiffUnavailable::Unsupported),
                file,
            ));
        }
        let mut final_file = file;
        if final_file.status == RepoDiffStatus::Untracked {
            final_file.binary = Some(false);
        }
        Ok(make_answer(Some(run.stdout), None, final_file))
    })();

    let confirm_pinned = || -> Result<(), RepoDiffError> {
        let Some(pinned) = &comparison.comparison else {
            return Ok(());
        };
        let after_root = resolve_root(&context, cwd, runner)?;
        if after_root != pinned.repository_root {
            return Err(RepoDiffError::ComparisonChanged);
        }
        let head = run_git(
            &context,
            Path::new(&after_root),
            &["rev-parse", "--quiet", "--verify", "HEAD^{commit}"],
            1024,
            runner,
        )?;
        let after_oid = if head.code == Some(0) {
            js_trim(&head.stdout)
        } else {
            ""
        };
        let after_head = if after_oid.is_empty() {
            None
        } else {
            Some(after_oid)
        };
        if after_head != Some(pinned.head_oid.as_str()) {
            return Err(RepoDiffError::ComparisonChanged);
        }
        Ok(())
    };

    match read_result {
        Ok(res) => {
            confirm_pinned()?;
            Ok(res)
        }
        Err(err) => {
            confirm_pinned()?;
            Err(err)
        }
    }
}

/// List local and remote branch refs in the repository, omitting remote symbolic HEADs.
pub fn repo_diff_refs(
    cwd: &Path,
    options: &RepoDiffOptions,
    runner: &dyn CommandRunner,
) -> Result<RepoDiffRefs, RepoDiffError> {
    let context = RepoDiffContext::from_options(options);
    let repository = repository_of(&context, cwd, runner)?;
    let root = Path::new(&repository.root);
    let run = run_git(
        &context,
        root,
        &[
            "for-each-ref",
            "--format=%(refname)%00%(objectname)%00%(symref)",
            "--sort=refname",
            "--",
            "refs/heads/",
            "refs/remotes/",
        ],
        context.max_list_bytes,
        runner,
    )?;
    if !run.overflow && run.code != Some(0) {
        return Err(RepoDiffError::GitFailed {
            message: "git could not list this repository's branches".to_string(),
        });
    }

    let mut refs = Vec::new();
    let lines: Vec<&str> = run.stdout.split('\n').collect();
    let complete_lines = if lines.len() > 1 {
        &lines[..lines.len() - 1]
    } else {
        &[]
    };
    for line in complete_lines {
        let mut parts = line.split('\0');
        let Some(name) = parts.next() else { continue };
        let Some(oid) = parts.next() else { continue };
        let Some(symref) = parts.next() else { continue };
        if !symref.is_empty() || !is_valid_oid(oid) || name.len() > MAX_REFNAME_BYTES {
            continue;
        }
        refs.push(RepoDiffRef {
            name: name.to_string(),
            oid: oid.to_string(),
        });
    }

    let truncated = run.overflow || refs.len() > context.max_refs;
    refs.truncate(context.max_refs);

    Ok(RepoDiffRefs {
        repository,
        refs,
        truncated,
        limits: RepoDiffRefsLimits {
            max_refs: context.max_refs,
            max_list_bytes: context.max_list_bytes,
        },
    })
}
