//! Read-only Git repository history, branch listing, and commit detail inspection.
//!
//! Direct port of `ovis/server/repo-log.ts`, reusing [`ovis_git_pr_watch::repo_diff`]
//! and [`ovis_git_pr_watch::command::CommandRunner`].

use std::collections::HashMap;
use std::fs;
use std::path::Path;

use ovis_git_pr_watch::command::CommandRunner;
use ovis_git_pr_watch::repo_diff::{
    EMPTY_TREE_OIDS, GitRun, MAX_REFNAME_BYTES, RepoDiffContext, RepoDiffError, RepoDiffOptions,
    RepoDiffRepository, check_revision, is_valid_oid, repository_of, resolve_revision, run_git,
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::error::RepoLogError;

/// Maximum commits returned in one [`repo_log`] page.
pub const REPO_LOG_MAX_LIMIT: usize = 100;
const DEFAULT_LIMIT: usize = 50;
const MAX_SKIP: usize = 999_999_999;
/// Default byte cap for commit messages in [`repo_commit`].
pub const REPO_COMMIT_MAX_MESSAGE_BYTES: usize = 64 * 1024;

const COMMIT_FIELD_COUNT: usize = 9;
const COMMIT_FORMAT: &str = "--format=%H%x00%P%x00%an%x00%ae%x00%aI%x00%cn%x00%ce%x00%cI%x00%s%x00";
const BRANCH_FORMAT: &str = "--format=%(HEAD)%00%(refname)%00%(objectname)%00%(symref)%00%(upstream)%00%(upstream:track,nobracket)%00%(committerdate:iso-strict)%00%(contents:subject)";

/// Options for repository log, branches, and commit detail operations.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct RepoLogOptions {
    /// Underlying repository diff/git execution options.
    pub diff: RepoDiffOptions,
    /// Optional override for [`REPO_COMMIT_MAX_MESSAGE_BYTES`].
    pub max_message_bytes: Option<usize>,
}

/// Query parameters for [`repo_log`], [`repo_branches`], and [`repo_commit`].
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct RepoLogParams {
    pub r#ref: Option<String>,
    pub oid: Option<String>,
    pub rev: Option<String>,
    pub limit: Option<String>,
    pub skip: Option<String>,
}

/// Commit author or committer identity.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RepoPerson {
    pub name: String,
    pub email: String,
    pub time: String,
}

/// Single commit summary returned in [`RepoLog`] and [`RepoCommitDetail`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RepoCommit {
    pub oid: String,
    pub parents: Vec<String>,
    pub author: RepoPerson,
    pub committer: RepoPerson,
    pub subject: String,
    pub refs: Vec<String>,
}

/// Limits metadata for [`RepoLog`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RepoLogLimits {
    pub max_limit: usize,
    pub max_list_bytes: usize,
}

/// Paginated commit history response (`GET /api/workspace/git/log`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RepoLog {
    pub repository: RepoDiffRepository,
    pub r#ref: String,
    pub oid: Option<String>,
    pub skip: usize,
    pub commits: Vec<RepoCommit>,
    pub next_skip: Option<usize>,
    pub refs_truncated: bool,
    pub limits: RepoLogLimits,
}

/// Local branch entry returned by [`repo_branches`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RepoBranch {
    pub name: String,
    pub oid: String,
    pub current: bool,
    pub upstream: Option<String>,
    pub ahead: Option<u64>,
    pub behind: Option<u64>,
    pub upstream_gone: bool,
    pub committed_at: String,
    pub subject: String,
}

/// Limits metadata for [`RepoBranches`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RepoBranchesLimits {
    pub max_branches: usize,
    pub max_list_bytes: usize,
}

/// Local branches response (`GET /api/workspace/git/branches`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RepoBranches {
    pub repository: RepoDiffRepository,
    pub branches: Vec<RepoBranch>,
    pub truncated: bool,
    pub limits: RepoBranchesLimits,
}

/// Limits metadata for [`RepoCommitDetail`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RepoCommitDetailLimits {
    pub max_message_bytes: usize,
}

/// Single commit detail response (`GET /api/workspace/git/show`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RepoCommitDetail {
    pub repository: RepoDiffRepository,
    pub commit: RepoCommit,
    pub refs_truncated: bool,
    pub message: String,
    pub message_truncated: bool,
    pub base: Option<String>,
    pub limits: RepoCommitDetailLimits,
}

/// Route selector for [`repo_log_response`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum RepoLogKind {
    Log,
    Branches,
    Show,
}

/// HTTP-shaped JSON envelope returned by [`repo_log_response`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RepoLogHttpResponse {
    pub status: u16,
    pub headers: Vec<(String, String)>,
    pub body: Value,
}

struct CommitRow {
    oid: String,
    parents: Vec<String>,
    author: RepoPerson,
    committer: RepoPerson,
    subject: String,
}

fn history_context(options: &RepoLogOptions) -> RepoDiffContext {
    let mut diff_opts = options.diff.clone();
    diff_opts.no_lazy_fetch = Some(true);
    RepoDiffContext::from_options(&diff_opts)
}

fn commits_of(output: &str) -> Vec<CommitRow> {
    let Some(end) = output.rfind('\0') else {
        return Vec::new();
    };
    let tokens: Vec<&str> = output[..end].split('\0').collect();
    let width = COMMIT_FIELD_COUNT + 1;
    let mut commits = Vec::new();
    let mut index = 0usize;
    while index + width <= tokens.len() {
        let oid = tokens[index];
        let parents = tokens[index + 1];
        let author_name = tokens[index + 2];
        let author_email = tokens[index + 3];
        let author_time = tokens[index + 4];
        let committer_name = tokens[index + 5];
        let committer_email = tokens[index + 6];
        let committer_time = tokens[index + 7];
        let subject = tokens[index + 8];
        let separator = tokens[index + 9];
        if !is_valid_oid(oid) || !separator.is_empty() {
            break;
        }
        commits.push(CommitRow {
            oid: oid.to_owned(),
            parents: if parents.is_empty() {
                Vec::new()
            } else {
                parents.split(' ').map(str::to_owned).collect()
            },
            author: RepoPerson {
                name: author_name.to_owned(),
                email: author_email.to_owned(),
                time: author_time.to_owned(),
            },
            committer: RepoPerson {
                name: committer_name.to_owned(),
                email: committer_email.to_owned(),
                time: committer_time.to_owned(),
            },
            subject: subject.to_owned(),
        });
        index += width;
    }
    commits
}

fn refs_at(
    context: &RepoDiffContext,
    root: &Path,
    oids: &[String],
    runner: &dyn CommandRunner,
) -> Result<(HashMap<String, Vec<String>>, bool), RepoLogError> {
    let mut refs: HashMap<String, Vec<String>> = HashMap::new();
    if oids.is_empty() {
        return Ok((refs, true));
    }
    let points: Vec<String> = oids
        .iter()
        .map(|oid| format!("--points-at={oid}"))
        .collect();
    let mut args: Vec<&str> = vec![
        "for-each-ref",
        "--format=%(objectname)%00%(*objectname)%00%(symref)%00%(refname)",
        "--sort=refname",
    ];
    for p in &points {
        args.push(p.as_str());
    }
    args.extend_from_slice(&["--", "refs/heads/", "refs/remotes/", "refs/tags/"]);
    let run = run_git(context, root, &args, context.max_list_bytes, runner)?;
    if !run.overflow && run.code != Some(0) {
        return Err(RepoDiffError::GitFailed {
            message: "git could not list this repository's refs".to_owned(),
        }
        .into());
    }
    let mut lines: Vec<&str> = run.stdout.split('\n').collect();
    if !lines.is_empty() {
        lines.pop();
    }
    for line in lines {
        let mut parts = line.split('\0');
        let Some(oid) = parts.next() else { continue };
        let Some(peeled) = parts.next() else { continue };
        let Some(symref) = parts.next() else { continue };
        let Some(name) = parts.next() else { continue };
        let at = if peeled.is_empty() { oid } else { peeled };
        if !symref.is_empty() || name.len() > MAX_REFNAME_BYTES {
            continue;
        }
        refs.entry(at.to_owned()).or_default().push(name.to_owned());
    }
    Ok((refs, !run.overflow))
}

fn count_of(
    raw: Option<&str>,
    name: &str,
    min: usize,
    max: usize,
    fallback: usize,
) -> Result<usize, RepoLogError> {
    let Some(value) = raw else {
        return Ok(fallback);
    };
    if value.is_empty() {
        return Ok(fallback);
    }
    let valid_digits =
        !value.is_empty() && value.len() <= 9 && value.bytes().all(|b| b.is_ascii_digit());
    let parsed = if valid_digits {
        value.parse::<usize>().ok()
    } else {
        None
    };
    match parsed {
        Some(n) if (min..=max).contains(&n) => Ok(n),
        _ => {
            let message = format!("{name} must be a whole number from {min} to {max}");
            if name == "limit" {
                Err(RepoLogError::InvalidLimit { message })
            } else {
                Err(RepoLogError::InvalidSkip { message })
            }
        }
    }
}

fn check_log(run: &GitRun) -> Result<(), RepoLogError> {
    if !run.overflow && run.code != Some(0) {
        return Err(RepoDiffError::GitFailed {
            message: "git could not read this repository's history".to_owned(),
        }
        .into());
    }
    Ok(())
}

/// Read a paginated commit history starting at `ref` or pinned `oid`.
pub fn repo_log(
    cwd: &Path,
    params: &RepoLogParams,
    options: &RepoLogOptions,
    runner: &dyn CommandRunner,
) -> Result<RepoLog, RepoLogError> {
    let context = history_context(options);
    let limit = count_of(
        params.limit.as_deref(),
        "limit",
        1,
        REPO_LOG_MAX_LIMIT,
        DEFAULT_LIMIT,
    )?;
    let skip = count_of(params.skip.as_deref(), "skip", 0, MAX_SKIP, 0)?;
    let pinned = params.oid.as_deref().unwrap_or("");
    if !pinned.is_empty() && !is_valid_oid(pinned) {
        return Err(RepoDiffError::InvalidRevision {
            message: "oid must be the full commit hash a first page answered with".to_owned(),
        }
        .into());
    }

    let repository = repository_of(&context, cwd, runner)?;
    let root = Path::new(&repository.root);
    let ref_name = params
        .r#ref
        .as_deref()
        .filter(|s| !s.is_empty())
        .unwrap_or("HEAD")
        .to_owned();
    check_revision(&context, root, "ref", &ref_name, runner)?;

    let oid: Option<String> = if !pinned.is_empty() {
        let resolved = resolve_revision(&context, root, "oid", pinned, runner)?;
        if resolved != pinned {
            return Err(RepoDiffError::RevisionNotFound {
                message: "oid names no commit in this repository".to_owned(),
            }
            .into());
        }
        Some(pinned.to_owned())
    } else if ref_name == "HEAD" && repository.head.is_none() {
        None
    } else {
        Some(resolve_revision(&context, root, "ref", &ref_name, runner)?)
    };

    let limits = RepoLogLimits {
        max_limit: REPO_LOG_MAX_LIMIT,
        max_list_bytes: context.max_list_bytes,
    };
    let Some(oid_str) = oid else {
        return Ok(RepoLog {
            repository,
            r#ref: ref_name,
            oid: None,
            skip,
            commits: Vec::new(),
            next_skip: None,
            refs_truncated: false,
            limits,
        });
    };

    let skip_arg = format!("--skip={skip}");
    let max_count_arg = format!("--max-count={}", limit + 1);
    let run = run_git(
        &context,
        root,
        &[
            "log",
            "--no-color",
            "--no-decorate",
            "--no-show-signature",
            "--encoding=UTF-8",
            "-z",
            COMMIT_FORMAT,
            &skip_arg,
            &max_count_arg,
            "--end-of-options",
            &oid_str,
            "--",
        ],
        context.max_list_bytes,
        runner,
    )?;
    check_log(&run)?;
    let read = commits_of(&run.stdout);
    if read.is_empty() && run.overflow {
        return Err(RepoLogError::TooLarge {
            message: "a commit on this page is too large to list".to_owned(),
        });
    }
    let has_more = read.len() > limit || run.overflow;
    let page: Vec<CommitRow> = read.into_iter().take(limit).collect();
    let page_oids: Vec<String> = page.iter().map(|entry| entry.oid.clone()).collect();
    let (mut refs, complete) = refs_at(&context, root, &page_oids, runner)?;
    let page_len = page.len();
    let commits = page
        .into_iter()
        .map(|entry| {
            let entry_refs = refs.remove(&entry.oid).unwrap_or_default();
            RepoCommit {
                oid: entry.oid,
                parents: entry.parents,
                author: entry.author,
                committer: entry.committer,
                subject: entry.subject,
                refs: entry_refs,
            }
        })
        .collect();
    Ok(RepoLog {
        repository,
        r#ref: ref_name,
        oid: Some(oid_str),
        skip,
        commits,
        next_skip: if has_more {
            Some(skip + page_len)
        } else {
            None
        },
        refs_truncated: !complete,
        limits,
    })
}

fn parse_track_count(track: &str, keyword: &str) -> u64 {
    for part in track.split(',') {
        let trimmed = part.trim_start();
        if let Some(rest) = trimmed.strip_prefix(keyword)
            && let Some(num_str) = rest.strip_prefix(' ')
        {
            let digits: String = num_str.chars().take_while(char::is_ascii_digit).collect();
            if let Ok(n) = digits.parse::<u64>() {
                return n;
            }
        }
    }
    0
}

fn branches_of(output: &str) -> Vec<RepoBranch> {
    let mut lines: Vec<&str> = output.split('\n').collect();
    if !lines.is_empty() {
        lines.pop();
    }
    let mut branches = Vec::new();
    for line in lines {
        let mut parts = line.split('\0');
        let Some(head) = parts.next() else { continue };
        let Some(name) = parts.next() else { continue };
        let Some(oid) = parts.next() else { continue };
        let Some(symref) = parts.next() else { continue };
        let Some(upstream) = parts.next() else {
            continue;
        };
        let Some(track) = parts.next() else { continue };
        let committed = parts.next().unwrap_or("");
        let subject = parts.next().unwrap_or("");
        if !is_valid_oid(oid) || !symref.is_empty() || name.len() > MAX_REFNAME_BYTES {
            continue;
        }
        let gone = !upstream.is_empty() && track == "gone";
        let counted = !upstream.is_empty() && !gone;
        let ahead = if counted {
            Some(parse_track_count(track, "ahead"))
        } else {
            None
        };
        let behind = if counted {
            Some(parse_track_count(track, "behind"))
        } else {
            None
        };
        branches.push(RepoBranch {
            name: name.to_owned(),
            oid: oid.to_owned(),
            current: head == "*",
            upstream: if upstream.is_empty() {
                None
            } else {
                Some(upstream.to_owned())
            },
            ahead,
            behind,
            upstream_gone: gone,
            committed_at: committed.to_owned(),
            subject: subject.to_owned(),
        });
    }
    branches
}

/// List local branches with current branch first, then newest committer date, then refname.
pub fn repo_branches(
    cwd: &Path,
    options: &RepoLogOptions,
    runner: &dyn CommandRunner,
) -> Result<RepoBranches, RepoLogError> {
    let context = history_context(options);
    let repository = repository_of(&context, cwd, runner)?;
    let root = Path::new(&repository.root);
    let run = run_git(
        &context,
        root,
        &[
            "for-each-ref",
            BRANCH_FORMAT,
            "--sort=refname",
            "--sort=-committerdate",
            "--",
            "refs/heads/",
        ],
        context.max_list_bytes,
        runner,
    )?;
    if !run.overflow && run.code != Some(0) {
        return Err(RepoDiffError::GitFailed {
            message: "git could not list this repository's branches".to_owned(),
        }
        .into());
    }
    let listed = branches_of(&run.stdout);
    let mut current = listed.iter().find(|b| b.current).cloned();
    if current.is_none()
        && run.overflow
        && let Some(branch_name) = repository.branch.as_deref()
    {
        let full_ref = format!("refs/heads/{branch_name}");
        let own = run_git(
            &context,
            root,
            &["for-each-ref", BRANCH_FORMAT, "--", &full_ref],
            context.max_list_bytes,
            runner,
        )?;
        if own.code == Some(0) {
            current = branches_of(&own.stdout).into_iter().find(|b| b.current);
        }
    }
    let ordered: Vec<RepoBranch> = match current {
        None => listed,
        Some(curr) => {
            let curr_name = curr.name.clone();
            let mut out = Vec::with_capacity(listed.len() + 1);
            out.push(curr);
            for branch in listed {
                if !branch.current && branch.name != curr_name {
                    out.push(branch);
                }
            }
            out
        }
    };
    let truncated = run.overflow || ordered.len() > context.max_refs;
    let branches = ordered.into_iter().take(context.max_refs).collect();
    Ok(RepoBranches {
        repository,
        branches,
        truncated,
        limits: RepoBranchesLimits {
            max_branches: context.max_refs,
            max_list_bytes: context.max_list_bytes,
        },
    })
}

fn shallow_boundary(
    context: &RepoDiffContext,
    root: &Path,
    oid: &str,
    runner: &dyn CommandRunner,
) -> Result<bool, RepoLogError> {
    let path_run = run_git(
        context,
        root,
        &["rev-parse", "--git-path", "shallow"],
        16 * 1024,
        runner,
    )?;
    if path_run.code != Some(0) {
        return Err(RepoDiffError::GitFailed {
            message: "git could not read this repository's history".to_owned(),
        }
        .into());
    }
    let raw_rel = path_run
        .stdout
        .strip_suffix("\r\n")
        .or_else(|| path_run.stdout.strip_suffix('\n'))
        .unwrap_or(&path_run.stdout);
    let shallow_path = root.join(raw_rel);
    match fs::read_to_string(shallow_path) {
        Ok(contents) => Ok(contents.split('\n').any(|line| line == oid)),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(err) => Err(RepoLogError::Io(err)),
    }
}

/// Read one commit's metadata, refs, full message (capped), and diff base OID.
pub fn repo_commit(
    cwd: &Path,
    params: &RepoLogParams,
    options: &RepoLogOptions,
    runner: &dyn CommandRunner,
) -> Result<RepoCommitDetail, RepoLogError> {
    let context = history_context(options);
    let max_message_bytes = options
        .max_message_bytes
        .unwrap_or(REPO_COMMIT_MAX_MESSAGE_BYTES);
    let rev = params.rev.as_deref().unwrap_or("");
    if rev.is_empty() {
        return Err(RepoDiffError::InvalidRevision {
            message:
                "rev must name one commit: a hash, a branch, a tag or an expression such as HEAD~1"
                    .to_owned(),
        }
        .into());
    }
    let repository = repository_of(&context, cwd, runner)?;
    let root = Path::new(&repository.root);
    let oid = resolve_revision(&context, root, "rev", rev, runner)?;

    let fields = run_git(
        &context,
        root,
        &[
            "log",
            "--no-color",
            "--no-decorate",
            "--no-show-signature",
            "--encoding=UTF-8",
            "-z",
            COMMIT_FORMAT,
            "--max-count=1",
            "--end-of-options",
            &oid,
            "--",
        ],
        context.max_list_bytes,
        runner,
    )?;
    let body = run_git(
        &context,
        root,
        &[
            "log",
            "--no-color",
            "--no-decorate",
            "--no-show-signature",
            "--encoding=UTF-8",
            "--pretty=format:%B",
            "--max-count=1",
            "--end-of-options",
            &oid,
            "--",
        ],
        max_message_bytes.saturating_add(1),
        runner,
    )?;
    let (mut refs_map, refs_complete) =
        refs_at(&context, root, std::slice::from_ref(&oid), runner)?;

    check_log(&fields)?;
    check_log(&body)?;
    let Some(read) = commits_of(&fields.stdout).into_iter().next() else {
        return Err(RepoLogError::TooLarge {
            message: "this commit is too large to read".to_owned(),
        });
    };

    let mut message = body.stdout.trim_end_matches('\n').to_owned();
    let mut cut = body.overflow;
    if cut {
        message = body.stdout.trim_end_matches('\u{FFFD}').to_owned();
        while message.len() > max_message_bytes {
            message.pop();
        }
    } else if message.len() > max_message_bytes {
        cut = true;
        while message.len() > max_message_bytes {
            message.pop();
        }
    }

    let boundary = read.parents.is_empty() && shallow_boundary(&context, root, &oid, runner)?;
    let base = if let Some(first_parent) = read.parents.first() {
        Some(first_parent.clone())
    } else if boundary {
        None
    } else if oid.len() == 64 {
        Some(EMPTY_TREE_OIDS[1].to_owned())
    } else {
        Some(EMPTY_TREE_OIDS[0].to_owned())
    };

    let entry_refs = refs_map.remove(&oid).unwrap_or_default();
    Ok(RepoCommitDetail {
        repository,
        commit: RepoCommit {
            oid: read.oid,
            parents: read.parents,
            author: read.author,
            committer: read.committer,
            subject: read.subject,
            refs: entry_refs,
        },
        refs_truncated: !refs_complete,
        message,
        message_truncated: cut,
        base,
        limits: RepoCommitDetailLimits { max_message_bytes },
    })
}

/// Build the HTTP JSON response envelope for any of the three routes (`log`, `branches`, `show`).
pub fn repo_log_response(
    kind: RepoLogKind,
    cwd: &Path,
    params: &RepoLogParams,
    options: &RepoLogOptions,
    runner: &dyn CommandRunner,
) -> RepoLogHttpResponse {
    let result: Result<Value, RepoLogError> = match kind {
        RepoLogKind::Log => repo_log(cwd, params, options, runner).and_then(|val| {
            serde_json::to_value(val).map_err(|e| RepoLogError::TooLarge {
                message: e.to_string(),
            })
        }),
        RepoLogKind::Branches => repo_branches(cwd, options, runner).and_then(|val| {
            serde_json::to_value(val).map_err(|e| RepoLogError::TooLarge {
                message: e.to_string(),
            })
        }),
        RepoLogKind::Show => repo_commit(cwd, params, options, runner).and_then(|val| {
            serde_json::to_value(val).map_err(|e| RepoLogError::TooLarge {
                message: e.to_string(),
            })
        }),
    };

    match result {
        Ok(body) => RepoLogHttpResponse {
            status: 200,
            headers: vec![("cache-control".to_owned(), "private, no-store".to_owned())],
            body,
        },
        Err(err) => RepoLogHttpResponse {
            status: err.status(),
            headers: Vec::new(),
            body: json!({
                "error": {
                    "code": err.code(),
                    "message": err.to_string(),
                }
            }),
        },
    }
}
