//! GitHub pull request inspection, Actions job log reading, and guarded merging via `gh`.
//!
//! 1:1 port of Ovis `server/pull-request.ts` and `shared/pull-request.ts`.

use std::path::Path;

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use thiserror::Error;

use crate::command::{CommandError, CommandRunner, CommandSpec, OutputCapMode};
use crate::js_blank::{is_js_blank, is_js_whitespace, js_trim};

/// Maximum number of unresolved review threads returned by [`pull_request_view`].
pub const PULL_REQUEST_MAX_THREADS: usize = 100;
/// Maximum UTF-16 code units kept from the first comment of each review thread.
pub const PULL_REQUEST_MAX_COMMENT_CHARS: usize = 2_000;
/// Maximum number of trailing lines returned by [`pull_request_log`].
pub const PULL_REQUEST_LOG_LINES: usize = 80;
/// Maximum UTF-16 code units returned by [`pull_request_log`].
pub const PULL_REQUEST_LOG_CHARS: usize = 8_000;

/// Default deadline for `gh` invocations in milliseconds.
pub const PULL_REQUEST_DEADLINE_MS: u64 = 20_000;
const MAX_JSON_BYTES: usize = 4 * 1024 * 1024;
const LOG_KEEP_BYTES: usize = 256 * 1024;
const MAX_STDERR_BYTES: usize = 16 * 1024;
const THREAD_PAGES: usize = 10;

const MERGE_QUEUE_QUERY: &str = "query($owner:String!,$name:String!,$base:String!){repository(owner:$owner,name:$name){mergeQueue(branch:$base){id}}}";
const PR_FIELDS: &str = "number,title,url,state,isDraft,headRefName,baseRefName,headRefOid,mergeStateStatus,statusCheckRollup";
const THREADS_QUERY: &str = "query($owner:String!,$name:String!,$number:Int!,$base:String!,$after:String){repository(owner:$owner,name:$name){viewerDefaultMergeMethod mergeQueue(branch:$base){id} pullRequest(number:$number){reviewThreads(first:100,after:$after){pageInfo{hasNextPage endCursor} nodes{isResolved isOutdated path line comments(first:1){totalCount nodes{author{login} body url}}}}}}}";

/// Options configuring `gh` execution for pull request operations.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PullRequestOptions {
    /// Custom `gh` executable argv prefix (defaults to `["gh"]`).
    pub gh: Option<Vec<String>>,
    /// Deadline per `gh` invocation in milliseconds (defaults to [`PULL_REQUEST_DEADLINE_MS`]).
    pub deadline_ms: Option<u64>,
}

/// Strongly-typed error returned by pull request operations.
#[derive(Debug, Error, Clone, PartialEq, Eq)]
pub enum PullRequestError {
    /// `gh` executable is missing or could not be spawned.
    #[error("GitHub CLI (gh) is not installed on this PC")]
    GhMissing,
    /// `gh` (or a child process holding its pipes) exceeded the deadline.
    #[error("gh did not answer in time")]
    GhTimeout,
    /// `gh` reported that it is not authenticated.
    #[error("gh on this PC is not signed in to GitHub")]
    GhSignedOut,
    /// No pull request exists for the current branch.
    #[error("This branch has no pull request")]
    NoPullRequest,
    /// Target directory is not inside a git repository.
    #[error("This folder is not inside a git repository")]
    NotARepository,
    /// No remote points to a GitHub host known to `gh`.
    #[error("No remote of this repository is on a GitHub host gh knows")]
    NoGithubRemote,
    /// Invalid Actions job ID.
    #[error("job_id must be an Actions job's number")]
    InvalidJob,
    /// Invalid GitHub hostname.
    #[error("host must be the pull request's GitHub host")]
    InvalidHost,
    /// Pull request head or base changed since the view was loaded.
    #[error("The pull request changed since it was shown; refresh it before merging")]
    PullRequestChanged,
    /// Base branch uses a merge queue.
    #[error("This base branch merges through a merge queue; merge it on GitHub")]
    MergeQueue,
    /// GitHub refused the merge command.
    #[error("{message}")]
    MergeRefused {
        /// First sanitized line of `gh` stderr or fallback message.
        message: String,
    },
    /// `gh` returned stdout exceeding the JSON response byte cap.
    #[error("gh answered more than this view reads")]
    OutputOverflow,
    /// `gh` returned invalid or unexpected JSON.
    #[error("gh answered something this view cannot read")]
    JsonParse,
    /// `gh` exited with a non-zero status for another reason.
    #[error("{message}")]
    GhFailed {
        /// First sanitized line of `gh` stderr or fallback message.
        message: String,
    },
}

impl PullRequestError {
    /// Machine-readable Ovis error code.
    #[must_use]
    pub const fn code(&self) -> &'static str {
        match self {
            Self::GhMissing => "gh_missing",
            Self::GhTimeout => "gh_timeout",
            Self::GhSignedOut => "gh_signed_out",
            Self::NoPullRequest => "no_pull_request",
            Self::NotARepository => "not_a_repository",
            Self::NoGithubRemote => "no_github_remote",
            Self::InvalidJob => "invalid_job",
            Self::InvalidHost => "invalid_host",
            Self::PullRequestChanged => "pull_request_changed",
            Self::MergeQueue => "merge_queue",
            Self::MergeRefused { .. } => "merge_refused",
            Self::OutputOverflow | Self::JsonParse | Self::GhFailed { .. } => "gh_failed",
        }
    }

    /// HTTP status code matching Ovis `PullRequestError.status`.
    #[must_use]
    pub const fn status(&self) -> u16 {
        match self {
            Self::InvalidJob | Self::InvalidHost => 400,
            Self::NoPullRequest => 404,
            Self::GhMissing
            | Self::GhSignedOut
            | Self::NotARepository
            | Self::NoGithubRemote
            | Self::PullRequestChanged
            | Self::MergeQueue
            | Self::MergeRefused { .. } => 409,
            Self::OutputOverflow | Self::JsonParse | Self::GhFailed { .. } => 502,
            Self::GhTimeout => 504,
        }
    }
}

/// Normalized status of a CI check or commit status.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum PullRequestCheckState {
    Pass,
    Fail,
    Pending,
    Skipped,
    Neutral,
}

/// One CI check run or commit status on a pull request.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PullRequestCheck {
    pub name: String,
    pub workflow: Option<String>,
    pub state: PullRequestCheckState,
    pub url: Option<String>,
    pub job_id: Option<String>,
}

/// An unresolved review thread on a pull request.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PullRequestThread {
    pub path: String,
    pub line: Option<i64>,
    pub outdated: bool,
    pub author: Option<String>,
    pub body: String,
    pub comments: i64,
    pub url: Option<String>,
}

/// Supported GitHub pull request merge methods.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum PullRequestMergeMethod {
    Merge,
    Squash,
    Rebase,
}

impl PullRequestMergeMethod {
    #[must_use]
    const fn as_flag(self) -> &'static str {
        match self {
            Self::Merge => "--merge",
            Self::Squash => "--squash",
            Self::Rebase => "--rebase",
        }
    }
}

/// Normalized lifecycle state of a pull request.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum PullRequestState {
    Open,
    Closed,
    Merged,
}

/// Full view of a branch's pull request (`GET /api/workspace/pr`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PullRequestView {
    pub number: i64,
    pub title: String,
    pub url: String,
    pub state: PullRequestState,
    pub draft: bool,
    pub head_ref: String,
    pub base_ref: String,
    pub head_oid: String,
    pub merge_state: String,
    pub merge_queue: bool,
    pub mergeable: bool,
    pub merge_method: PullRequestMergeMethod,
    pub checks: Vec<PullRequestCheck>,
    pub threads: Vec<PullRequestThread>,
    pub threads_truncated: bool,
}

/// Tail of an Actions job log (`GET /api/workspace/pr/log`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PullRequestCheckLog {
    pub job_id: String,
    pub text: String,
    pub truncated: bool,
}

/// Validated input for [`merge_pull_request`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MergeInput {
    pub number: i64,
    pub head_oid: String,
    pub base_ref: String,
    pub method: PullRequestMergeMethod,
}

/// Environment variables applied to every `gh` invocation.
#[must_use]
pub fn gh_environment() -> Vec<(String, String)> {
    vec![
        ("GH_PROMPT_DISABLED".to_string(), "1".to_string()),
        ("GH_NO_UPDATE_NOTIFIER".to_string(), "1".to_string()),
        ("GH_PAGER".to_string(), "cat".to_string()),
        ("NO_COLOR".to_string(), "1".to_string()),
        ("CLICOLOR".to_string(), "0".to_string()),
        ("GIT_TERMINAL_PROMPT".to_string(), "0".to_string()),
    ]
}

struct GhRun {
    code: i32,
    stdout: String,
    stderr: String,
    overflow: bool,
}

fn contains_ascii_ci(haystack: &str, needle: &str) -> bool {
    let h = haystack.as_bytes();
    let n = needle.as_bytes();
    if n.is_empty() {
        return true;
    }
    if h.len() < n.len() {
        return false;
    }
    h.windows(n.len())
        .any(|window| window.eq_ignore_ascii_case(n))
}

fn is_no_github_remote(stderr: &str) -> bool {
    contains_ascii_ci(stderr, "none of the git remotes")
        || contains_ascii_ci(stderr, "no git remotes")
}

fn run_gh(
    cwd: &Path,
    args: Vec<String>,
    options: &PullRequestOptions,
    keep_tail: bool,
    runner: &dyn CommandRunner,
) -> Result<GhRun, PullRequestError> {
    let (program, mut full_args) = match &options.gh {
        Some(custom) => {
            let Some((first, rest)) = custom.split_first() else {
                return Err(PullRequestError::GhMissing);
            };
            (first.clone(), rest.to_vec())
        }
        None => ("gh".to_string(), Vec::new()),
    };
    full_args.extend(args);

    let spec = CommandSpec {
        program,
        args: full_args,
        cwd: Some(cwd.to_path_buf()),
        env_set: gh_environment(),
        env_remove: Vec::new(),
        max_stdout_bytes: if keep_tail {
            LOG_KEEP_BYTES
        } else {
            MAX_JSON_BYTES
        },
        stdout_cap_mode: if keep_tail {
            OutputCapMode::TailCap
        } else {
            OutputCapMode::HeadCap
        },
        max_stderr_bytes: MAX_STDERR_BYTES,
        deadline_ms: options.deadline_ms.unwrap_or(PULL_REQUEST_DEADLINE_MS),
    };

    let output = runner.run(&spec).map_err(|err| match err {
        CommandError::SpawnFailed { .. } => PullRequestError::GhMissing,
        CommandError::TimedOut { .. } => PullRequestError::GhTimeout,
        CommandError::Io(io_err) => PullRequestError::GhFailed {
            message: io_err.to_string(),
        },
    })?;

    if output.stdout_overflow && !keep_tail {
        return Err(PullRequestError::OutputOverflow);
    }

    let stderr = String::from_utf8_lossy(&output.stderr).into_owned();
    let code = output.exit_code.unwrap_or(1);
    if code == 4 || (stderr.contains("gh auth login") && !is_no_github_remote(&stderr)) {
        return Err(PullRequestError::GhSignedOut);
    }

    let stdout = String::from_utf8_lossy(&output.stdout).into_owned();
    Ok(GhRun {
        code,
        stdout,
        stderr,
        overflow: output.stdout_overflow,
    })
}

fn slice_utf16_prefix(s: &str, max_units: usize) -> String {
    let mut out = String::new();
    let mut units = 0usize;
    for ch in s.chars() {
        let len = ch.len_utf16();
        if units + len > max_units {
            break;
        }
        out.push(ch);
        units += len;
    }
    out
}

fn slice_utf16_suffix(s: &str, max_units: usize) -> String {
    let total_units: usize = s.chars().map(char::len_utf16).sum();
    if total_units <= max_units {
        return s.to_string();
    }
    let skip_units = total_units - max_units;
    let mut skipped = 0usize;
    let mut byte_start = s.len();
    for (idx, ch) in s.char_indices() {
        if skipped >= skip_units {
            byte_start = idx;
            break;
        }
        skipped += ch.len_utf16();
    }
    s[byte_start..].to_string()
}

fn utf16_len(s: &str) -> usize {
    s.chars().map(char::len_utf16).sum()
}

fn first_line(stderr: &str) -> String {
    let raw = stderr
        .split('\n')
        .find(|line| !is_js_blank(line))
        .unwrap_or("");
    let cleaned: String = raw
        .chars()
        .filter(|&ch| !matches!(ch, '\u{0000}'..='\u{001f}' | '\u{007f}'))
        .collect();
    let stripped = if let Some(rest) = cleaned.strip_prefix('X') {
        let mut iter = rest.chars();
        if iter.next().is_some_and(is_js_whitespace) {
            rest.trim_start_matches(is_js_whitespace)
        } else {
            cleaned.as_str()
        }
    } else {
        cleaned.as_str()
    };
    slice_utf16_prefix(js_trim(stripped), 300)
}

fn failure(stderr: &str, fallback: &str) -> PullRequestError {
    if contains_ascii_ci(stderr, "no pull requests found") {
        return PullRequestError::NoPullRequest;
    }
    if contains_ascii_ci(stderr, "not a git repository") {
        return PullRequestError::NotARepository;
    }
    if is_no_github_remote(stderr) {
        return PullRequestError::NoGithubRemote;
    }
    let line = first_line(stderr);
    PullRequestError::GhFailed {
        message: if line.is_empty() {
            fallback.to_string()
        } else {
            line
        },
    }
}

fn is_sha1_oid(s: &str) -> bool {
    s.len() == 40 && s.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

fn is_valid_job_id(s: &str) -> bool {
    (1..=20).contains(&s.len()) && s.bytes().all(|b| b.is_ascii_digit())
}

fn is_valid_host(s: &str) -> bool {
    let (host, port) = match s.split_once(':') {
        Some((h, p)) => (h, Some(p)),
        None => (s, None),
    };
    if let Some(p) = port
        && (!(1..=5).contains(&p.len()) || !p.bytes().all(|b| b.is_ascii_digit()))
    {
        return false;
    }
    let bytes = host.as_bytes();
    if bytes.is_empty() || bytes.len() > 253 {
        return false;
    }
    if !bytes[0].is_ascii_alphanumeric() {
        return false;
    }
    if bytes.len() == 1 {
        return true;
    }
    if !bytes[bytes.len() - 1].is_ascii_alphanumeric() {
        return false;
    }
    bytes[1..bytes.len() - 1]
        .iter()
        .all(|&b| b.is_ascii_alphanumeric() || b == b'.' || b == b'-')
}

fn as_object(value: Option<&Value>) -> Option<&Map<String, Value>> {
    value.and_then(Value::as_object)
}

fn non_empty_str(value: Option<&Value>) -> Option<String> {
    value
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .map(ToString::to_string)
}

fn http_url(value: Option<&Value>) -> Option<String> {
    let url = non_empty_str(value)?;
    if url.starts_with("http://") || url.starts_with("https://") {
        Some(url)
    } else {
        None
    }
}

fn value_to_js_string(value: Option<&Value>, default_if_nullish: &str) -> String {
    match value {
        None | Some(Value::Null) => default_if_nullish.to_string(),
        Some(Value::String(s)) => s.clone(),
        Some(Value::Bool(b)) => b.to_string(),
        Some(Value::Number(n)) => n.to_string(),
        Some(other) => other.to_string(),
    }
}

fn check_state(item: &Map<String, Value>) -> PullRequestCheckState {
    if item.get("__typename").and_then(Value::as_str) == Some("StatusContext") {
        let state = value_to_js_string(item.get("state"), "").to_ascii_uppercase();
        return match state.as_str() {
            "SUCCESS" => PullRequestCheckState::Pass,
            "FAILURE" | "ERROR" => PullRequestCheckState::Fail,
            _ => PullRequestCheckState::Pending,
        };
    }
    if !value_to_js_string(item.get("status"), "").eq_ignore_ascii_case("COMPLETED") {
        return PullRequestCheckState::Pending;
    }
    match value_to_js_string(item.get("conclusion"), "")
        .to_ascii_uppercase()
        .as_str()
    {
        "SUCCESS" => PullRequestCheckState::Pass,
        "SKIPPED" => PullRequestCheckState::Skipped,
        "NEUTRAL" | "STALE" => PullRequestCheckState::Neutral,
        _ => PullRequestCheckState::Fail,
    }
}

const fn check_order(state: PullRequestCheckState) -> u8 {
    match state {
        PullRequestCheckState::Fail => 0,
        PullRequestCheckState::Pending => 1,
        PullRequestCheckState::Pass => 2,
        PullRequestCheckState::Neutral | PullRequestCheckState::Skipped => 3,
    }
}

fn extract_actions_job_id(url: &str) -> Option<String> {
    let marker = "/actions/runs/";
    let mut search = url;
    while let Some(pos) = search.find(marker) {
        let after_runs = &search[pos + marker.len()..];
        let run_digits = after_runs.bytes().take_while(u8::is_ascii_digit).count();
        if run_digits > 0 {
            let after_run_id = &after_runs[run_digits..];
            if let Some(after_job) = after_run_id.strip_prefix("/job/") {
                let job_digits = after_job.bytes().take_while(u8::is_ascii_digit).count();
                if job_digits > 0 {
                    return Some(after_job[..job_digits].to_string());
                }
            }
        }
        search = &search[pos + 1..];
    }
    None
}

fn checks_of(rollup: Option<&Value>) -> Vec<PullRequestCheck> {
    let empty_map = Map::new();
    let Some(items) = rollup.and_then(Value::as_array) else {
        return Vec::new();
    };
    let mut checks: Vec<PullRequestCheck> = items
        .iter()
        .map(|val| {
            let item = val.as_object().unwrap_or(&empty_map);
            let is_status = item.get("__typename").and_then(Value::as_str) == Some("StatusContext");
            let url = http_url(if is_status {
                item.get("targetUrl")
            } else {
                item.get("detailsUrl")
            });
            let name = non_empty_str(if is_status {
                item.get("context")
            } else {
                item.get("name")
            })
            .unwrap_or_else(|| "check".to_string());
            let workflow = if is_status {
                None
            } else {
                non_empty_str(item.get("workflowName"))
            };
            let job_id = if is_status {
                None
            } else {
                url.as_deref().and_then(extract_actions_job_id)
            };
            PullRequestCheck {
                name,
                workflow,
                state: check_state(item),
                url,
                job_id,
            }
        })
        .collect();
    checks.sort_by_key(|check| check_order(check.state));
    checks
}

fn json_number_to_i64(value: Option<&Value>) -> Option<i64> {
    match value {
        Some(Value::Number(n)) => n.as_i64().or_else(|| n.as_f64().map(|f| f as i64)),
        _ => None,
    }
}

fn threads_of(connection: &Map<String, Value>) -> Vec<PullRequestThread> {
    let empty_map = Map::new();
    let Some(nodes) = connection.get("nodes").and_then(Value::as_array) else {
        return Vec::new();
    };
    nodes
        .iter()
        .map(|v| v.as_object().unwrap_or(&empty_map))
        .filter(|node| node.get("isResolved").and_then(Value::as_bool) != Some(true))
        .map(|node| {
            let comments = as_object(node.get("comments")).unwrap_or(&empty_map);
            let first = comments
                .get("nodes")
                .and_then(Value::as_array)
                .and_then(|arr| arr.first())
                .and_then(Value::as_object)
                .unwrap_or(&empty_map);
            let author = as_object(first.get("author")).and_then(|a| non_empty_str(a.get("login")));
            let body_raw = non_empty_str(first.get("body")).unwrap_or_default();
            PullRequestThread {
                path: non_empty_str(node.get("path")).unwrap_or_default(),
                line: json_number_to_i64(node.get("line")),
                outdated: node.get("isOutdated").and_then(Value::as_bool) == Some(true),
                author,
                body: slice_utf16_prefix(&body_raw, PULL_REQUEST_MAX_COMMENT_CHARS),
                comments: json_number_to_i64(comments.get("totalCount")).unwrap_or(1),
                url: http_url(first.get("url")),
            }
        })
        .collect()
}

struct RepoPlace {
    host: String,
    owner: String,
    name: String,
}

fn place_of(url: &str) -> Option<RepoPlace> {
    let rest = url
        .strip_prefix("https://")
        .or_else(|| url.strip_prefix("http://"))?;
    let mut parts = rest.split('/');
    let host = parts.next()?;
    let owner = parts.next()?;
    let name = parts.next()?;
    let pull = parts.next()?;
    let num_part = parts.next()?;
    if host.is_empty()
        || owner.is_empty()
        || name.is_empty()
        || pull != "pull"
        || !num_part.bytes().next().is_some_and(|b| b.is_ascii_digit())
    {
        return None;
    }
    Some(RepoPlace {
        host: host.to_string(),
        owner: owner.to_string(),
        name: name.to_string(),
    })
}

fn parse_json_object(stdout: &str) -> Result<Map<String, Value>, PullRequestError> {
    let value: Value = serde_json::from_str(stdout).map_err(|_| PullRequestError::JsonParse)?;
    Ok(value.as_object().cloned().unwrap_or_default())
}

fn repository_variables(owner: &str, name: &str) -> [String; 4] {
    [
        "-f".to_string(),
        format!("owner={owner}"),
        "-f".to_string(),
        format!("name={name}"),
    ]
}

/// Read the pull request for the branch checked out in `cwd`.
pub fn pull_request_view(
    cwd: &Path,
    options: &PullRequestOptions,
    runner: &dyn CommandRunner,
) -> Result<PullRequestView, PullRequestError> {
    let viewed = run_gh(
        cwd,
        vec![
            "pr".to_string(),
            "view".to_string(),
            "--json".to_string(),
            PR_FIELDS.to_string(),
        ],
        options,
        false,
        runner,
    )?;
    if viewed.code != 0 {
        return Err(failure(
            &viewed.stderr,
            "gh could not read this branch's pull request",
        ));
    }
    let pr = parse_json_object(&viewed.stdout)?;
    let url = http_url(pr.get("url")).ok_or(PullRequestError::JsonParse)?;
    let number = json_number_to_i64(pr.get("number")).ok_or(PullRequestError::JsonParse)?;
    let head_oid = non_empty_str(pr.get("headRefOid")).ok_or(PullRequestError::JsonParse)?;
    if !is_sha1_oid(&head_oid) {
        return Err(PullRequestError::JsonParse);
    }
    let place = place_of(&url).ok_or(PullRequestError::JsonParse)?;
    let base_ref = non_empty_str(pr.get("baseRefName")).unwrap_or_default();

    let mut threads: Vec<PullRequestThread> = Vec::new();
    let mut repository: Map<String, Value> = Map::new();
    let mut after: Option<String> = None;
    let mut more = false;
    let empty_map = Map::new();

    for _page in 0..THREAD_PAGES {
        if threads.len() > PULL_REQUEST_MAX_THREADS {
            break;
        }
        let mut args = vec!["api".to_string(), "graphql".to_string()];
        if place.host != "github.com" {
            args.push("--hostname".to_string());
            args.push(place.host.clone());
        }
        args.push("-f".to_string());
        args.push(format!("query={THREADS_QUERY}"));
        args.extend(repository_variables(&place.owner, &place.name));
        args.push("-F".to_string());
        args.push(format!("number={number}"));
        args.push("-f".to_string());
        args.push(format!("base={base_ref}"));
        if let Some(cursor) = &after {
            args.push("-f".to_string());
            args.push(format!("after={cursor}"));
        }

        let queried = run_gh(cwd, args, options, false, runner)?;
        if queried.code != 0 {
            return Err(failure(
                &queried.stderr,
                "gh could not read the review threads",
            ));
        }
        let parsed = parse_json_object(&queried.stdout)?;
        repository = as_object(parsed.get("data"))
            .and_then(|d| as_object(d.get("repository")))
            .cloned()
            .unwrap_or_default();
        let connection = as_object(repository.get("pullRequest"))
            .and_then(|p| as_object(p.get("reviewThreads")))
            .unwrap_or(&empty_map);
        threads.extend(threads_of(connection));
        let page_info = as_object(connection.get("pageInfo")).unwrap_or(&empty_map);
        after = non_empty_str(page_info.get("endCursor"));
        more =
            page_info.get("hasNextPage").and_then(Value::as_bool) == Some(true) && after.is_some();
        if !more {
            break;
        }
    }

    let method_str = value_to_js_string(repository.get("viewerDefaultMergeMethod"), "MERGE")
        .to_ascii_lowercase();
    let merge_method = match method_str.as_str() {
        "squash" => PullRequestMergeMethod::Squash,
        "rebase" => PullRequestMergeMethod::Rebase,
        _ => PullRequestMergeMethod::Merge,
    };
    let merge_queue = matches!(repository.get("mergeQueue"), Some(v) if !v.is_null());
    let state_str = value_to_js_string(pr.get("state"), "").to_ascii_lowercase();
    let state = match state_str.as_str() {
        "merged" => PullRequestState::Merged,
        "closed" => PullRequestState::Closed,
        _ => PullRequestState::Open,
    };
    let merge_state =
        value_to_js_string(pr.get("mergeStateStatus"), "unknown").to_ascii_lowercase();
    let draft = pr.get("isDraft").and_then(Value::as_bool) == Some(true);
    let mergeable = state == PullRequestState::Open
        && !draft
        && !merge_queue
        && matches!(merge_state.as_str(), "clean" | "unstable" | "has_hooks");
    let threads_truncated = more || threads.len() > PULL_REQUEST_MAX_THREADS;
    threads.truncate(PULL_REQUEST_MAX_THREADS);

    Ok(PullRequestView {
        number,
        title: non_empty_str(pr.get("title")).unwrap_or_default(),
        url,
        state,
        draft,
        head_ref: non_empty_str(pr.get("headRefName")).unwrap_or_default(),
        base_ref,
        head_oid,
        merge_state,
        merge_queue,
        mergeable,
        merge_method,
        checks: checks_of(pr.get("statusCheckRollup")),
        threads,
        threads_truncated,
    })
}

fn strip_timestamp_prefix(line: &str) -> &str {
    let b = line.as_bytes();
    // YYYY-MM-DDTHH:MM:SS(?:\.\d+)?Z ?
    if b.len() < 20 {
        return line;
    }
    let digits = |idxs: &[usize]| idxs.iter().all(|&i| b[i].is_ascii_digit());
    if !digits(&[0, 1, 2, 3, 5, 6, 8, 9, 11, 12, 14, 15, 17, 18])
        || b[4] != b'-'
        || b[7] != b'-'
        || b[10] != b'T'
        || b[13] != b':'
        || b[16] != b':'
    {
        return line;
    }
    let mut pos = 19;
    if pos < b.len() && b[pos] == b'.' {
        let start = pos + 1;
        let mut end = start;
        while end < b.len() && b[end].is_ascii_digit() {
            end += 1;
        }
        if end == start {
            return line;
        }
        pos = end;
    }
    if pos >= b.len() || b[pos] != b'Z' {
        return line;
    }
    pos += 1;
    if pos < b.len() && b[pos] == b' ' {
        pos += 1;
    }
    &line[pos..]
}

fn strip_ansi_escapes(line: &str) -> String {
    let b = line.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0usize;
    while i < b.len() {
        if b[i] == 0x1b && i + 1 < b.len() {
            let next = b[i + 1];
            if next == b']' {
                // OSC: \x1b][^\x07\x1b]*(?:\x07|\x1b\\)
                let mut j = i + 2;
                while j < b.len() && b[j] != 0x07 && b[j] != 0x1b {
                    j += 1;
                }
                if j < b.len() && b[j] == 0x07 {
                    i = j + 1;
                    continue;
                }
                if j + 1 < b.len() && b[j] == 0x1b && b[j + 1] == b'\\' {
                    i = j + 2;
                    continue;
                }
            } else if next == b'[' {
                // CSI: \x1b\[[0-9;?]*[ -/]*[@-~]
                let mut j = i + 2;
                while j < b.len() && (b[j].is_ascii_digit() || b[j] == b';' || b[j] == b'?') {
                    j += 1;
                }
                while j < b.len() && (0x20..=0x2f).contains(&b[j]) {
                    j += 1;
                }
                if j < b.len() && (0x40..=0x7e).contains(&b[j]) {
                    i = j + 1;
                    continue;
                }
            } else {
                // Two-byte / Fe: \x1b[ -/]*[0-~]
                let mut j = i + 1;
                while j < b.len() && (0x20..=0x2f).contains(&b[j]) {
                    j += 1;
                }
                if j < b.len() && (0x30..=0x7e).contains(&b[j]) {
                    i = j + 1;
                    continue;
                }
            }
        }
        out.push(b[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn sanitize_log_line(line: &str) -> String {
    let no_ts = strip_timestamp_prefix(line);
    let no_esc = strip_ansi_escapes(no_ts);
    no_esc
        .chars()
        .filter(|&ch| !matches!(ch, '\u{0000}'..='\u{0008}' | '\u{000b}'..='\u{001f}' | '\u{007f}'))
        .collect()
}

/// Read the tail of an Actions job's log, stripping timestamps and ANSI escape codes.
pub fn pull_request_log(
    cwd: &Path,
    job_id: &str,
    host: &str,
    options: &PullRequestOptions,
    runner: &dyn CommandRunner,
) -> Result<PullRequestCheckLog, PullRequestError> {
    if !is_valid_job_id(job_id) {
        return Err(PullRequestError::InvalidJob);
    }
    if !is_valid_host(host) {
        return Err(PullRequestError::InvalidHost);
    }
    let mut args = vec!["api".to_string()];
    if host != "github.com" {
        args.push("--hostname".to_string());
        args.push(host.to_string());
    }
    args.push(format!(
        "repos/{{owner}}/{{repo}}/actions/jobs/{job_id}/logs"
    ));

    let run = run_gh(cwd, args, options, true, runner)?;
    if run.code != 0 {
        return Err(failure(&run.stderr, "gh could not read that job's log"));
    }

    let stripped_bom = run.stdout.strip_prefix('\u{FEFF}').unwrap_or(&run.stdout);
    let normalized = stripped_bom.replace("\r\n", "\n").replace('\r', "\n");
    let mut lines: Vec<String> = normalized.split('\n').map(sanitize_log_line).collect();
    if run.overflow && !lines.is_empty() {
        lines.remove(0);
    }
    while lines.last().is_some_and(|line| is_js_blank(line)) {
        lines.pop();
    }

    let start = lines.len().saturating_sub(PULL_REQUEST_LOG_LINES);
    let mut kept = lines[start..].to_vec();
    while kept.len() > 1 && utf16_len(&kept.join("\n")) > PULL_REQUEST_LOG_CHARS {
        kept.remove(0);
    }
    let joined = kept.join("\n");
    let joined_units = utf16_len(&joined);
    let text = slice_utf16_suffix(&joined, PULL_REQUEST_LOG_CHARS);
    let truncated =
        run.overflow || kept.len() < lines.len() || joined_units > PULL_REQUEST_LOG_CHARS;

    Ok(PullRequestCheckLog {
        job_id: job_id.to_string(),
        text,
        truncated,
    })
}

/// Validate a JSON body into a [`MergeInput`], returning `None` if any field is invalid.
#[must_use]
pub fn merge_input_of(body: &Value) -> Option<MergeInput> {
    let obj = body.as_object()?;
    let number = match obj.get("number")? {
        Value::Number(n) => {
            let v = n.as_i64()?;
            if v <= 0 || v > 9_007_199_254_740_991 {
                return None;
            }
            v
        }
        _ => return None,
    };
    let head_oid = obj.get("head_oid")?.as_str()?;
    if !is_sha1_oid(head_oid) {
        return None;
    }
    let base_ref = obj.get("base_ref")?.as_str()?;
    if base_ref.is_empty() || utf16_len(base_ref) > 255 {
        return None;
    }
    let method = match obj.get("method")?.as_str()? {
        "merge" => PullRequestMergeMethod::Merge,
        "squash" => PullRequestMergeMethod::Squash,
        "rebase" => PullRequestMergeMethod::Rebase,
        _ => return None,
    };
    Some(MergeInput {
        number,
        head_oid: head_oid.to_string(),
        base_ref: base_ref.to_string(),
        method,
    })
}

/// Merge a pull request only while its head OID and base branch match the shown view and no merge queue is enabled.
pub fn merge_pull_request(
    cwd: &Path,
    input: &MergeInput,
    options: &PullRequestOptions,
    runner: &dyn CommandRunner,
) -> Result<(), PullRequestError> {
    let viewed = run_gh(
        cwd,
        vec![
            "pr".to_string(),
            "view".to_string(),
            input.number.to_string(),
            "--json".to_string(),
            "baseRefName,headRefOid,url".to_string(),
        ],
        options,
        false,
        runner,
    )?;
    if viewed.code != 0 {
        return Err(failure(
            &viewed.stderr,
            "gh could not read the pull request",
        ));
    }
    let now = parse_json_object(&viewed.stdout)?;
    let base_matches =
        now.get("baseRefName").and_then(Value::as_str) == Some(input.base_ref.as_str());
    let head_matches =
        now.get("headRefOid").and_then(Value::as_str) == Some(input.head_oid.as_str());
    if !base_matches || !head_matches {
        return Err(PullRequestError::PullRequestChanged);
    }

    let url = http_url(now.get("url")).ok_or(PullRequestError::JsonParse)?;
    let place = place_of(&url).ok_or(PullRequestError::JsonParse)?;

    let mut gql_args = vec!["api".to_string(), "graphql".to_string()];
    if place.host != "github.com" {
        gql_args.push("--hostname".to_string());
        gql_args.push(place.host);
    }
    gql_args.push("-f".to_string());
    gql_args.push(format!("query={MERGE_QUEUE_QUERY}"));
    gql_args.extend(repository_variables(&place.owner, &place.name));
    gql_args.push("-f".to_string());
    gql_args.push(format!("base={}", input.base_ref));

    let queued = run_gh(cwd, gql_args, options, false, runner)?;
    if queued.code != 0 {
        return Err(failure(
            &queued.stderr,
            "gh could not read the base branch's merge rules",
        ));
    }
    let queued_json = parse_json_object(&queued.stdout)?;
    let has_queue = as_object(queued_json.get("data"))
        .and_then(|d| as_object(d.get("repository")))
        .and_then(|r| r.get("mergeQueue"))
        .is_some_and(|v| !v.is_null());
    if has_queue {
        return Err(PullRequestError::MergeQueue);
    }

    let run = run_gh(
        cwd,
        vec![
            "pr".to_string(),
            "merge".to_string(),
            input.number.to_string(),
            input.method.as_flag().to_string(),
            "--match-head-commit".to_string(),
            input.head_oid.clone(),
        ],
        options,
        false,
        runner,
    )?;
    if run.code != 0 {
        let msg = first_line(&run.stderr);
        return Err(PullRequestError::MergeRefused {
            message: if msg.is_empty() {
                "GitHub did not merge the pull request".to_string()
            } else {
                msg
            },
        });
    }
    Ok(())
}
