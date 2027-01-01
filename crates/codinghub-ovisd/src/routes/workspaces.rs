//! Group 1 Workspace & Worktree read-only endpoints wired to `ovis_git_pr_watch` & `ovis_herdr_env`.
//! - `GET /api/workspace/directories` (`ovis_git_pr_watch::directories::list_directories`)
//! - `GET /api/workspace/diff/refs` (`ovis_git_pr_watch::repo_diff::repo_diff_refs`)
//! - `GET /api/workspace/diff/files` (`ovis_git_pr_watch::repo_diff::repo_diff_files`)
//! - `GET /api/workspace/diff/file` (`ovis_git_pr_watch::repo_diff::repo_diff_file`)
//! - `GET /api/workspace/pr` (`ovis_git_pr_watch::pull_request::pull_request_view`)
//! - `GET /api/workspace/pr/log` (`ovis_git_pr_watch::pull_request::pull_request_log`)
//! - `GET /api/worktree/list` (`ovis_herdr_env::worktrees::{repository_of, facts_of}`)
//! - `GET /api/worktree/inventory` (`ovis_herdr_env::worktrees::{repository_of, facts_of}`)

use crate::adapter_bridge::call_adapter;
use crate::routes::{
    api_error, blocking_error_response, json_utf8, json_utf8_with_headers, resolve_pane,
};
use crate::session_hub::SessionHub;
use crate::state::AppState;
use axum::body::Bytes;
use axum::extract::{Query, RawQuery, State};
use axum::http::{header, HeaderMap, HeaderValue, StatusCode};
use axum::response::Response;
use ovis_agent_rules::capabilities::herdr_core_capabilities;
use ovis_approvals_hub::APPROVAL_ADAPTER_KINDS;
use ovis_git_pr_watch::command::SystemCommandRunner as GitPrCommandRunner;
use ovis_git_pr_watch::directories::{
    create_directory, expanded_directory, list_directories, DirectoryError,
    ListDirectoriesOptions, OwnShares, PathStyle,
};
use ovis_git_pr_watch::pull_request::{
    merge_input_of, merge_pull_request, pull_request_log, pull_request_view, PullRequestOptions,
};
use ovis_git_pr_watch::repo_diff::{
    repo_diff_file, repo_diff_files, repo_diff_refs, RepoDiffError, RepoDiffOptions, RepoDiffQuery,
};
use ovis_herdr_client::{AgentStartOptions, PaneInfo, SessionSnapshot};
use ovis_herdr_env::env_traits::{Clock as EnvClock, Platform};
use ovis_launch_process_utils::agent_launch::{
    agent_fault, agent_launch, first_message_fault, AgentLaunchContext, AgentLaunchOptions,
    AgentLaunchRequest, AgentLaunchResult, AgentProbeInfo, ApprovalHubHooks, CodexLauncherHooks,
    HerdrLaunchClient,
};
use ovis_launch_process_utils::launched_agents::LaunchedAgents;
use ovis_launch_process_utils::{is_supported_engine, LaunchProcessError};
use serde::Deserialize;
use serde_json::{json, Map, Value};
use std::collections::{BTreeMap, HashSet, LinkedList};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

const MAX_INVENTORY_WORKSPACES: usize = 64;

fn check_cross_site(headers: &HeaderMap, message: &str) -> Option<Response> {
    if headers
        .get("sec-fetch-site")
        .and_then(|v| v.to_str().ok())
        == Some("cross-site")
    {
        return Some(api_error(StatusCode::FORBIDDEN, "cross_site", message));
    }
    None
}

async fn resolve_route_folder(
    state: &AppState,
    pane_id: Option<&str>,
    directory: Option<&str>,
) -> Result<PathBuf, Response> {
    let dir_trimmed = directory.unwrap_or("").trim();
    if let Some(pid) = pane_id.filter(|s| !s.is_empty()) {
        let pane = resolve_pane(state, pid).await?;
        if !pane.cwd.is_empty() {
            return Ok(PathBuf::from(pane.cwd));
        }
    }
    if !dir_trimmed.is_empty() {
        let home = std::env::var("HOME").unwrap_or_else(|_| "/".to_string());
        let proc_cwd = std::env::current_dir()
            .map(|p| p.to_string_lossy().into_owned())
            .unwrap_or_else(|_| home.clone());
        let shares = HashSet::new();
        if let Some(expanded) = expanded_directory(
            dir_trimmed,
            OwnShares::Chosen,
            PathStyle::Posix,
            &home,
            &proc_cwd,
            &shares,
        ) {
            return Ok(PathBuf::from(expanded));
        }
        return Err(api_error(
            StatusCode::BAD_REQUEST,
            "invalid_cwd",
            "directory must be an existing directory",
        ));
    }
    Err(api_error(
        StatusCode::BAD_REQUEST,
        "missing_directory",
        "pane_id or directory query parameter is required",
    ))
}

fn repo_diff_err_response(err: RepoDiffError) -> Response {
    let status = StatusCode::from_u16(err.status()).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR);
    api_error(status, err.code(), err.to_string())
}

#[derive(Debug, Deserialize)]
pub struct DirectoriesQuery {
    pub path: Option<String>,
    pub hidden: Option<String>,
    pub files: Option<String>,
    pub pane_id: Option<String>,
}

/// `GET /api/workspace/directories`
pub async fn get_workspace_directories(
    State(state): State<AppState>,
    Query(query): Query<DirectoriesQuery>,
) -> Response {
    let mut base: Option<String> = None;
    let path_raw = query.path.unwrap_or_default();
    let trimmed = path_raw.trim();

    if let Some(ref pid) = query.pane_id {
        if !pid.is_empty() {
            if let Ok(p) = resolve_pane(&state, pid).await {
                if !p.cwd.is_empty() {
                    base = Some(p.cwd);
                }
            }
            if base.is_none()
                && !trimmed.is_empty()
                && trimmed != "~"
                && !trimmed.starts_with("~/")
                && !Path::new(trimmed).is_absolute()
            {
                return api_error(
                    StatusCode::BAD_REQUEST,
                    "invalid_cwd",
                    "the pane a relative path belongs to is gone",
                );
            }
        }
    }

    let hidden = query.hidden.as_deref() == Some("1");
    let with_files = query.files.as_deref() == Some("1");

    match state
        .blocking
        .run(move || {
            let home = std::env::var("HOME").unwrap_or_else(|_| "/".to_string());
            let cwd = std::env::current_dir()
                .map(|p| p.to_string_lossy().into_owned())
                .unwrap_or_else(|_| home.clone());
            let opts = ListDirectoriesOptions {
                hidden,
                with_files,
                base: base.as_deref(),
            };
            let shares = HashSet::new();
            list_directories(&path_raw, opts, &home, &cwd, PathStyle::Posix, &shares)
        })
        .await
    {
        Ok(Ok(listing)) => json_utf8(StatusCode::OK, &listing),
        Ok(Err(DirectoryError::PermissionDenied)) => api_error(
            StatusCode::FORBIDDEN,
            "permission_denied",
            "this user cannot read that folder",
        ),
        Ok(Err(_)) => api_error(
            StatusCode::BAD_REQUEST,
            "invalid_cwd",
            "path must be a directory this user can read",
        ),
        Err(err) => blocking_error_response(err),
    }
}

#[derive(Debug, Deserialize)]
pub struct DiffParams {
    pub pane_id: Option<String>,
    pub directory: Option<String>,
    pub scope: Option<String>,
    pub base: Option<String>,
    pub head: Option<String>,
    pub comparison: Option<String>,
    pub path: Option<String>,
    pub old_path: Option<String>,
}

fn to_repo_diff_query(q: &DiffParams) -> RepoDiffQuery {
    RepoDiffQuery {
        scope: q.scope.clone(),
        base: q.base.clone(),
        head: q.head.clone(),
        comparison: q.comparison.clone(),
        path: q.path.clone(),
        old_path: q.old_path.clone(),
    }
}

/// `GET /api/workspace/diff/refs`
pub async fn get_workspace_diff_refs(
    State(state): State<AppState>,
    headers: HeaderMap,
    Query(query): Query<DiffParams>,
) -> Response {
    if let Some(resp) = check_cross_site(&headers, "A repository's changes are read from this app")
    {
        return resp;
    }
    let cwd = match resolve_route_folder(
        &state,
        query.pane_id.as_deref(),
        query.directory.as_deref(),
    )
    .await
    {
        Ok(p) => p,
        Err(resp) => return resp,
    };

    match state
        .blocking
        .run(move || {
            let opts = RepoDiffOptions::default();
            let runner = GitPrCommandRunner;
            repo_diff_refs(&cwd, &opts, &runner)
        })
        .await
    {
        Ok(Ok(refs)) => json_utf8_with_headers(
            StatusCode::OK,
            &[(
                header::CACHE_CONTROL,
                HeaderValue::from_static("private, no-store"),
            )],
            &refs,
        ),
        Ok(Err(err)) => repo_diff_err_response(err),
        Err(err) => blocking_error_response(err),
    }
}

/// `GET /api/workspace/diff/files`
pub async fn get_workspace_diff_files(
    State(state): State<AppState>,
    headers: HeaderMap,
    Query(query): Query<DiffParams>,
) -> Response {
    if let Some(resp) = check_cross_site(&headers, "A repository's changes are read from this app")
    {
        return resp;
    }
    let cwd = match resolve_route_folder(
        &state,
        query.pane_id.as_deref(),
        query.directory.as_deref(),
    )
    .await
    {
        Ok(p) => p,
        Err(resp) => return resp,
    };
    let diff_q = to_repo_diff_query(&query);

    match state
        .blocking
        .run(move || {
            let opts = RepoDiffOptions::default();
            let runner = GitPrCommandRunner;
            repo_diff_files(&cwd, &diff_q, &opts, &runner)
        })
        .await
    {
        Ok(Ok(files)) => json_utf8_with_headers(
            StatusCode::OK,
            &[(
                header::CACHE_CONTROL,
                HeaderValue::from_static("private, no-store"),
            )],
            &files,
        ),
        Ok(Err(err)) => repo_diff_err_response(err),
        Err(err) => blocking_error_response(err),
    }
}

/// `GET /api/workspace/diff/file`
pub async fn get_workspace_diff_file(
    State(state): State<AppState>,
    headers: HeaderMap,
    Query(query): Query<DiffParams>,
) -> Response {
    if let Some(resp) = check_cross_site(&headers, "A repository's changes are read from this app")
    {
        return resp;
    }
    let cwd = match resolve_route_folder(
        &state,
        query.pane_id.as_deref(),
        query.directory.as_deref(),
    )
    .await
    {
        Ok(p) => p,
        Err(resp) => return resp,
    };
    let diff_q = to_repo_diff_query(&query);

    match state
        .blocking
        .run(move || {
            let opts = RepoDiffOptions::default();
            let runner = GitPrCommandRunner;
            repo_diff_file(&cwd, &diff_q, &opts, &runner)
        })
        .await
    {
        Ok(Ok(patch)) => json_utf8_with_headers(
            StatusCode::OK,
            &[(
                header::CACHE_CONTROL,
                HeaderValue::from_static("private, no-store"),
            )],
            &patch,
        ),
        Ok(Err(err)) => repo_diff_err_response(err),
        Err(err) => blocking_error_response(err),
    }
}

#[derive(Debug, Deserialize)]
pub struct PrQuery {
    pub pane_id: Option<String>,
    pub directory: Option<String>,
    pub job_id: Option<String>,
    pub host: Option<String>,
}

/// `GET /api/workspace/pr`
pub async fn get_workspace_pr(
    State(state): State<AppState>,
    headers: HeaderMap,
    Query(query): Query<PrQuery>,
) -> Response {
    if let Some(resp) = check_cross_site(&headers, "A pull request is read from this app") {
        return resp;
    }
    let cwd = match resolve_route_folder(
        &state,
        query.pane_id.as_deref(),
        query.directory.as_deref(),
    )
    .await
    {
        Ok(p) => p,
        Err(resp) => return resp,
    };

    match state
        .blocking
        .run(move || {
            let opts = PullRequestOptions::default();
            let runner = GitPrCommandRunner;
            pull_request_view(&cwd, &opts, &runner)
        })
        .await
    {
        Ok(Ok(view)) => json_utf8_with_headers(
            StatusCode::OK,
            &[(
                header::CACHE_CONTROL,
                HeaderValue::from_static("private, no-store"),
            )],
            &view,
        ),
        Ok(Err(err)) => {
            let status =
                StatusCode::from_u16(err.status()).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR);
            api_error(status, err.code(), err.to_string())
        }
        Err(err) => blocking_error_response(err),
    }
}

/// `GET /api/workspace/pr/log`
pub async fn get_workspace_pr_log(
    State(state): State<AppState>,
    headers: HeaderMap,
    Query(query): Query<PrQuery>,
) -> Response {
    if let Some(resp) = check_cross_site(&headers, "A pull request is read from this app") {
        return resp;
    }
    let cwd = match resolve_route_folder(
        &state,
        query.pane_id.as_deref(),
        query.directory.as_deref(),
    )
    .await
    {
        Ok(p) => p,
        Err(resp) => return resp,
    };
    let job_id = query.job_id.unwrap_or_default();
    let host = query
        .host
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "github.com".to_string());

    match state
        .blocking
        .run(move || {
            let opts = PullRequestOptions::default();
            let runner = GitPrCommandRunner;
            pull_request_log(&cwd, &job_id, &host, &opts, &runner)
        })
        .await
    {
        Ok(Ok(log)) => json_utf8_with_headers(
            StatusCode::OK,
            &[(
                header::CACHE_CONTROL,
                HeaderValue::from_static("private, no-store"),
            )],
            &log,
        ),
        Ok(Err(err)) => {
            let status =
                StatusCode::from_u16(err.status()).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR);
            api_error(status, err.code(), err.to_string())
        }
        Err(err) => blocking_error_response(err),
    }
}

#[derive(Debug, Deserialize)]
pub struct WorktreeListQuery {
    pub workspace_id: Option<String>,
}

/// `GET /api/worktree/list` — via `ovis_herdr_adapter_core::answers::AdapterAnswers` (`worktree.list`).
pub async fn get_worktree_list(
    State(state): State<AppState>,
    Query(query): Query<WorktreeListQuery>,
) -> Response {
    let workspace_id = query.workspace_id.unwrap_or_default();
    if workspace_id.is_empty() {
        return api_error(
            StatusCode::BAD_REQUEST,
            "missing_workspace_id",
            "workspace_id is required",
        );
    }

    let mut params = Map::new();
    params.insert("workspace_id".to_string(), Value::String(workspace_id));
    match call_adapter(&state, "worktree.list", params).await {
        Ok(val) => json_utf8(
            StatusCode::OK,
            &json!({
                "source": val.get("source").cloned().unwrap_or(Value::Null),
                "worktrees": val.get("worktrees").cloned().unwrap_or_else(|| json!([])),
            }),
        ),
        Err(resp) => resp,
    }
}

fn parse_repeated_workspace_ids(raw_query: Option<&str>) -> Vec<String> {
    let Some(raw) = raw_query else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for pair in raw.split('&') {
        if pair.is_empty() {
            continue;
        }
        let mut kv = pair.splitn(2, '=');
        let k = kv.next().unwrap_or("");
        let v = kv.next().unwrap_or("");
        if k == "workspace_id" {
            out.push(v.to_string());
        }
    }
    out
}

/// `GET /api/worktree/inventory` — via `ovis_herdr_adapter_core::answers::AdapterAnswers` (`worktree.list`).
pub async fn get_worktree_inventory(
    State(state): State<AppState>,
    RawQuery(raw_query): RawQuery,
) -> Response {
    let asked = parse_repeated_workspace_ids(raw_query.as_deref());
    if asked.is_empty() || asked.iter().any(|s| s.is_empty()) {
        return api_error(
            StatusCode::BAD_REQUEST,
            "missing_workspace_id",
            "workspace_id is required",
        );
    }

    let mut seen = HashSet::new();
    let mut workspace_ids = LinkedList::new();
    for id in asked {
        if seen.insert(id.clone()) {
            workspace_ids.push_back(id);
        }
    }
    if workspace_ids.len() > MAX_INVENTORY_WORKSPACES {
        return api_error(
            StatusCode::BAD_REQUEST,
            "too_many_workspaces",
            format!("at most {MAX_INVENTORY_WORKSPACES} workspaces per read"),
        );
    }

    let mut entries = Vec::with_capacity(workspace_ids.len());
    for ws_id in workspace_ids {
        let mut params = Map::new();
        params.insert("workspace_id".to_string(), Value::String(ws_id.clone()));
        match call_adapter(&state, "worktree.list", params).await {
            Ok(val) => {
                entries.push(json!({
                    "workspace_id": ws_id,
                    "listing": {
                        "source": val.get("source").cloned().unwrap_or(Value::Null),
                        "worktrees": val.get("worktrees").cloned().unwrap_or_else(|| json!([])),
                    },
                }));
            }
            Err(resp) => {
                let status = resp.status().as_u16();
                let bytes = axum::body::to_bytes(resp.into_body(), 16 * 1024)
                    .await
                    .unwrap_or_default();
                let parsed: Value = serde_json::from_slice(&bytes).unwrap_or_else(|_| json!({}));
                let code = parsed
                    .get("error")
                    .and_then(|e| e.get("code"))
                    .and_then(Value::as_str)
                    .unwrap_or("worktree_error");
                let message = parsed
                    .get("error")
                    .and_then(|e| e.get("message"))
                    .and_then(Value::as_str)
                    .unwrap_or("worktree lookup failed");
                entries.push(json!({
                    "workspace_id": ws_id,
                    "error": {
                        "status": status,
                        "code": code,
                        "message": message,
                    },
                }));
            }
        }
    }

    json_utf8(StatusCode::OK, &json!({ "entries": entries }))
}

fn parse_json_object(body: &[u8]) -> Result<serde_json::Map<String, Value>, Response> {
    let val: Value = serde_json::from_slice(body).map_err(|_| {
        api_error(
            StatusCode::BAD_REQUEST,
            "invalid_json",
            "request body must be JSON",
        )
    })?;
    match val {
        Value::Object(map) => Ok(map),
        _ => Err(api_error(
            StatusCode::BAD_REQUEST,
            "invalid_body",
            "request body must be a JSON object",
        )),
    }
}

/// `POST /api/workspace/directories` — `ovis_git_pr_watch::directories::create_directory`.
pub async fn post_workspace_directories(
    State(state): State<AppState>,
    body: Bytes,
) -> Response {
    let obj = match parse_json_object(&body) {
        Ok(o) => o,
        Err(resp) => return resp,
    };
    let parent = obj
        .get("path")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    let name = obj
        .get("name")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    if parent.trim().is_empty() {
        return api_error(
            StatusCode::BAD_REQUEST,
            "invalid_cwd",
            "path must be a directory this user can read",
        );
    }

    match state
        .blocking
        .run(move || {
            let home = std::env::var("HOME").unwrap_or_else(|_| "/".to_string());
            let cwd = std::env::current_dir()
                .map(|p| p.to_string_lossy().into_owned())
                .unwrap_or_else(|_| home.clone());
            let shares = HashSet::new();
            create_directory(&parent, &name, &home, &cwd, PathStyle::Posix, &shares)
        })
        .await
    {
        Ok(Ok(created)) => json_utf8(StatusCode::OK, &created),
        Ok(Err(DirectoryError::FolderExists)) => api_error(
            StatusCode::CONFLICT,
            "folder_exists",
            "a file or folder with that name is already there",
        ),
        Ok(Err(DirectoryError::PermissionDenied)) => api_error(
            StatusCode::FORBIDDEN,
            "permission_denied",
            "this user cannot make a folder there",
        ),
        Ok(Err(DirectoryError::InvalidCwd)) => api_error(
            StatusCode::BAD_REQUEST,
            "invalid_cwd",
            "path must be a directory this user can read",
        ),
        Ok(Err(_)) => api_error(
            StatusCode::BAD_REQUEST,
            "invalid_name",
            "name must be one folder name: not empty, `.` or `..`, without a slash, at most 255 bytes",
        ),
        Err(err) => blocking_error_response(err),
    }
}

/// `POST /api/workspace/pr/merge` — `ovis_git_pr_watch::pull_request::{merge_input_of, merge_pull_request}`.
pub async fn post_workspace_pr_merge(
    State(state): State<AppState>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    if let Some(resp) = check_cross_site(&headers, "A pull request is read from this app") {
        return resp;
    }
    let val: Value = match serde_json::from_slice::<Value>(&body) {
        Ok(v) if v.is_object() => v,
        Ok(_) => {
            return api_error(
                StatusCode::BAD_REQUEST,
                "invalid_body",
                "request body must be a JSON object",
            );
        }
        Err(_) => {
            return api_error(
                StatusCode::BAD_REQUEST,
                "invalid_json",
                "request body must be JSON",
            );
        }
    };
    let Some(merge_input) = merge_input_of(&val) else {
        return api_error(
            StatusCode::BAD_REQUEST,
            "invalid_body",
            "number, head_oid (a full commit hash) and method (merge, squash or rebase) are required",
        );
    };
    let pane_id = val.get("pane_id").and_then(Value::as_str);
    let directory = val.get("directory").and_then(Value::as_str);
    let cwd = match resolve_route_folder(&state, pane_id, directory).await {
        Ok(p) => p,
        Err(resp) => return resp,
    };

    match state
        .blocking
        .run(move || {
            let opts = PullRequestOptions::default();
            let runner = GitPrCommandRunner;
            merge_pull_request(&cwd, &merge_input, &opts, &runner)
        })
        .await
    {
        Ok(Ok(())) => json_utf8(StatusCode::OK, &json!({ "ok": true })),
        Ok(Err(err)) => {
            let status =
                StatusCode::from_u16(err.status()).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR);
            api_error(status, err.code(), err.to_string())
        }
        Err(err) => blocking_error_response(err),
    }
}

async fn adapter_mutation(state: &AppState, method: &str, params: Map<String, Value>) -> Response {
    match call_adapter(state, method, params).await {
        Ok(val) => {
            if val.is_object() && !val.as_object().map(|m| m.is_empty()).unwrap_or(true) {
                json_utf8(StatusCode::OK, &val)
            } else {
                json_utf8(StatusCode::OK, &json!({ "ok": true }))
            }
        }
        Err(resp) => resp,
    }
}

struct WorkspaceLaunchClock;
impl EnvClock for WorkspaceLaunchClock {
    fn now_ms(&self) -> u64 {
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_millis() as u64)
            .unwrap_or(0)
    }
}

fn extract_semver(raw: &str) -> Option<String> {
    for tok in raw.split(|c: char| !(c.is_ascii_alphanumeric() || c == '.' || c == '-')) {
        let trimmed = tok.strip_prefix('v').unwrap_or(tok);
        let core = trimmed.split('-').next().unwrap_or(trimmed);
        let mut parts = core.split('.');
        if let (Some(a), Some(b), Some(c)) = (parts.next(), parts.next(), parts.next()) {
            if !a.is_empty()
                && !b.is_empty()
                && !c.is_empty()
                && a.chars().all(|ch| ch.is_ascii_digit())
                && b.chars().all(|ch| ch.is_ascii_digit())
                && c.chars().all(|ch| ch.is_ascii_digit())
            {
                return Some(format!("{a}.{b}.{c}"));
            }
        }
    }
    None
}

fn probe_cli_version(kind: &str) -> Option<String> {
    if let Ok(forced) = std::env::var("CODINGHUB_OVISD_TEST_AGENT_VERSION") {
        let v = forced.trim().to_string();
        if !v.is_empty() {
            return Some(v);
        }
    }
    let out = std::process::Command::new(kind)
        .arg("--version")
        .stdin(std::process::Stdio::null())
        .output()
        .ok()?;
    let combined = format!(
        "{}\n{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    extract_semver(&combined)
}

struct WorkspaceHerdrLaunchClient {
    state: AppState,
    rt: tokio::runtime::Handle,
}

impl HerdrLaunchClient for WorkspaceHerdrLaunchClient {
    fn agent_start(&mut self, options: AgentStartOptions) -> Result<(), LaunchProcessError> {
        let mut params = Map::new();
        params.insert("pane_id".to_string(), json!(options.pane_id));
        params.insert("kind".to_string(), json!(options.kind));
        if !options.name.is_empty() {
            params.insert("name".to_string(), json!(options.name));
        }
        if let Some(args) = options.args {
            params.insert("args".to_string(), json!(args));
        }
        if let Some(program) = options.program {
            params.insert("program".to_string(), json!(program));
        }
        if let Some(agent_program) = options.agent_program {
            params.insert("agent_program".to_string(), json!(agent_program));
        }
        if let Some(door) = options.tool_door {
            params.insert("ovis_agent_socket".to_string(), json!(door.socket));
            params.insert("ovis_agent_token_file".to_string(), json!(door.token_file));
        }
        if let Some(browser) = options.browser_door {
            params.insert("ovis_browser_url".to_string(), json!(browser.url));
            params.insert(
                "ovis_browser_token_file".to_string(),
                json!(browser.token_file),
            );
        }
        let state = self.state.clone();
        self.rt
            .block_on(async move { call_adapter(&state, "agent.start", params).await })
            .map(|_| ())
            .map_err(|resp| {
                let status = resp.status().as_u16();
                let code = if status == 409 {
                    "agent_pane_busy"
                } else {
                    "agent_start_failed"
                };
                LaunchProcessError::Herdr {
                    code: code.to_string(),
                    message: format!("agent.start failed (HTTP {status})"),
                }
            })
    }

    fn pane_get(&self, pane_id: &str) -> Result<PaneInfo, LaunchProcessError> {
        let state = self.state.clone();
        let pid = pane_id.to_string();
        let val = self
            .rt
            .block_on(async move {
                state
                    .herdr
                    .call("terminal.get", json!({ "terminal": pid }))
                    .await
            })
            .map_err(|e| LaunchProcessError::Herdr {
                code: "pane_not_found".to_string(),
                message: e.to_string(),
            })?;
        let mut extra = serde_json::Map::new();
        if let Some(obj) = val.as_object() {
            for (k, v) in obj {
                extra.insert(k.clone(), v.clone());
            }
        }
        Ok(PaneInfo {
            pane_id: pane_id.to_string(),
            tab_id: String::new(),
            workspace_id: String::new(),
            terminal_id: pane_id.to_string(),
            agent_status: String::new(),
            focused: false,
            revision: 0,
            label: None,
            scroll: None,
            extra,
        })
    }

    fn session_snapshot(&self) -> Result<SessionSnapshot, LaunchProcessError> {
        let state = self.state.clone();
        let val = self
            .rt
            .block_on(async move { state.session_hub.client_snapshot(false).await })
            .map_err(|e| LaunchProcessError::Herdr {
                code: "snapshot_failed".to_string(),
                message: e.to_string(),
            })?;
        serde_json::from_value(val).map_err(|e| LaunchProcessError::Herdr {
            code: "snapshot_decode_failed".to_string(),
            message: e.to_string(),
        })
    }
}

struct WorkspaceApprovalHooks {
    session_hub: Arc<SessionHub>,
    rt: tokio::runtime::Handle,
}

impl ApprovalHubHooks for WorkspaceApprovalHooks {
    fn handles(&self, kind: &str) -> bool {
        APPROVAL_ADAPTER_KINDS.contains(&kind)
    }

    fn probe(&mut self, kind: &str) -> Option<AgentProbeInfo> {
        let version = probe_cli_version(kind);
        Some(AgentProbeInfo {
            version,
            executable: Some(kind.to_string()),
        })
    }

    fn launch_args(
        &mut self,
        kind: &str,
        pane_id: &str,
        args: Option<&[String]>,
        version: Option<&str>,
        cwd: Option<&str>,
    ) -> Option<Vec<String>> {
        self.rt.block_on(self.session_hub.prepare_launch_args(
            kind,
            pane_id,
            args.map(|a| a.to_vec()),
            version.map(ToOwned::to_owned),
            cwd.map(PathBuf::from),
        ))
    }

    fn forget(&mut self, pane_id: &str) {
        self.rt.block_on(self.session_hub.forget_pane(pane_id));
    }
}

struct WorkspaceCodexHooks {
    session_hub: Arc<SessionHub>,
    rt: tokio::runtime::Handle,
}

impl CodexLauncherHooks for WorkspaceCodexHooks {
    fn launch(
        &mut self,
        pane_id: &str,
        args: Option<&[String]>,
        version: Option<&str>,
    ) -> Option<String> {
        let probed;
        let ver = match version {
            Some(v) if !v.is_empty() => Some(v),
            _ => {
                probed = probe_cli_version("codex");
                probed.as_deref()
            }
        };
        self.rt
            .block_on(self.session_hub.codex_launch(
                pane_id,
                args.map(|a| a.to_vec()),
                ver.map(ToOwned::to_owned),
            ))
            .map(|(p, _)| p.to_string_lossy().into_owned())
    }

    fn abandon(&mut self, pane_id: &str, _program: &str) {
        self.rt.block_on(self.session_hub.forget_pane(pane_id));
    }
}

struct ExtractedLaunch {
    agent: Option<AgentLaunchRequest>,
    first_message: Option<String>,
    first_message_connection: Option<String>,
}

fn validate_and_extract_launch(obj: &mut Map<String, Value>) -> Result<ExtractedLaunch, Response> {
    let agent_raw = match obj.remove("agent") {
        Some(Value::Null) | None => None,
        Some(v) => Some(v),
    };
    let first_msg_raw = match obj.remove("first_message") {
        Some(Value::Null) | None => None,
        Some(v) => Some(v),
    };
    let first_message_connection = obj
        .remove("first_message_connection")
        .and_then(|v| v.as_str().map(str::trim).map(ToOwned::to_owned))
        .filter(|s| !s.is_empty());

    if let Some(fault) = agent_fault(agent_raw.as_ref()) {
        return Err(api_error(StatusCode::BAD_REQUEST, "invalid_agent", fault));
    }
    if let Some(fault) = first_message_fault(first_msg_raw.as_ref(), agent_raw.is_some()) {
        return Err(api_error(
            StatusCode::BAD_REQUEST,
            "invalid_first_message",
            fault,
        ));
    }

    let agent = if let Some(ref v) = agent_raw {
        let kind = v
            .get("kind")
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim()
            .to_string();
        if !is_supported_engine(&kind) {
            return Err(api_error(
                StatusCode::BAD_REQUEST,
                "invalid_agent",
                format!("unsupported agent kind: {kind}"),
            ));
        }
        let name = v
            .get("name")
            .and_then(Value::as_str)
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty());
        let args = v.get("args").and_then(Value::as_array).map(|arr| {
            arr.iter()
                .filter_map(Value::as_str)
                .map(ToOwned::to_owned)
                .collect::<Vec<String>>()
        });
        Some(AgentLaunchRequest { kind, name, args })
    } else {
        None
    };

    let first_message = first_msg_raw
        .as_ref()
        .and_then(Value::as_str)
        .map(ToOwned::to_owned);

    Ok(ExtractedLaunch {
        agent,
        first_message,
        first_message_connection,
    })
}

async fn finish_create_with_launch(
    state: &AppState,
    workspace_id: String,
    pane_id: String,
    launch: ExtractedLaunch,
) -> Response {
    let Some(req) = launch.agent else {
        return json_utf8(
            StatusCode::OK,
            &json!({
                "workspace_id": workspace_id,
                "pane_id": pane_id,
                "agent_started": false,
            }),
        );
    };

    let state_clone = state.clone();
    let pid_clone = pane_id.clone();
    let req_clone = req.clone();
    let rt = tokio::runtime::Handle::current();

    let launched = match state
        .blocking
        .run(move || {
            let clock = WorkspaceLaunchClock;
            let mut herdr_client = WorkspaceHerdrLaunchClient {
                state: state_clone.clone(),
                rt: rt.clone(),
            };
            let mut approvals_hooks = WorkspaceApprovalHooks {
                session_hub: Arc::clone(&state_clone.session_hub),
                rt: rt.clone(),
            };
            let mut codex_hooks = WorkspaceCodexHooks {
                session_hub: Arc::clone(&state_clone.session_hub),
                rt,
            };
            let mut launched_agents = LaunchedAgents::new();
            let mut ctx = AgentLaunchContext {
                capabilities: herdr_core_capabilities(),
                remote_machine: false,
                clock: &clock,
                herdr: &mut herdr_client,
                shell: None,
                approvals: Some(&mut approvals_hooks),
                codex: Some(&mut codex_hooks),
                aliases: BTreeMap::new(),
                browser_tools: None,
                launched_agents: &mut launched_agents,
                failure_worder: None,
                command_runner: None,
                harness_tool: None,
                on_launched_pid: None,
                on_restore_warning: None,
            };
            let opts = AgentLaunchOptions {
                platform: Platform::current(),
                settings_dir: Some(state_clone.config.approvals_dir.clone()),
                home: std::env::var("HOME").ok(),
            };
            agent_launch(&pid_clone, &req_clone, &opts, &mut ctx)
        })
        .await
    {
        Ok(res) => res,
        Err(err) => return blocking_error_response(err),
    };

    let mut resp = Map::new();
    resp.insert("workspace_id".to_string(), json!(workspace_id));
    resp.insert("pane_id".to_string(), json!(pane_id));
    match launched {
        AgentLaunchResult::Started { .. } => {
            resp.insert("agent_started".to_string(), json!(true));
            if let Some(msg) = launch.first_message {
                // M36: route first_message strictly through SessionCore's PendingController
                // (`queue_first_message`); never sleep blindly or write into an unverified shell.
                match state
                    .session_hub
                    .queue_first_message(
                        &pane_id,
                        &msg,
                        &req.kind,
                        launch.first_message_connection,
                        None,
                    )
                    .await
                {
                    Ok(pending_msg) => {
                        resp.insert("first_message".to_string(), pending_msg);
                    }
                    Err((code, message)) => {
                        resp.insert("first_message".to_string(), Value::Null);
                        resp.insert(
                            "first_message_error".to_string(),
                            json!({ "code": code, "message": message }),
                        );
                    }
                }
            }
        }
        AgentLaunchResult::Failed { error, .. } => {
            resp.insert("agent_started".to_string(), json!(false));
            resp.insert(
                "error".to_string(),
                json!({ "code": error.code, "message": error.message }),
            );
            if launch.first_message.is_some() {
                resp.insert("first_message".to_string(), Value::Null);
            }
        }
    }
    json_utf8(StatusCode::OK, &Value::Object(resp))
}

/// `POST /api/workspace/create` — via `ovis_herdr_adapter_core` (`workspace.create` -> `terminal.run` + `doc.set`)
/// plus `ovis_launch_process_utils::agent_launch` (12+1 agents, model/args, approval hooks, `first_message`).
pub async fn post_workspace_create(State(state): State<AppState>, body: Bytes) -> Response {
    let mut obj = match parse_json_object(&body) {
        Ok(o) => o,
        Err(resp) => return resp,
    };
    if let Some(cwd_val) = obj.get("cwd") {
        if !cwd_val.is_null() {
            let Some(cwd_str) = cwd_val.as_str() else {
                return api_error(
                    StatusCode::BAD_REQUEST,
                    "invalid_cwd",
                    "cwd must be an existing directory",
                );
            };
            if !Path::new(cwd_str).is_dir() {
                return api_error(
                    StatusCode::BAD_REQUEST,
                    "invalid_cwd",
                    "cwd must be an existing directory",
                );
            }
        } else {
            obj.remove("cwd");
        }
    }
    let launch = match validate_and_extract_launch(&mut obj) {
        Ok(l) => l,
        Err(resp) => return resp,
    };
    match call_adapter(&state, "workspace.create", obj).await {
        Ok(val) => {
            let ws_id = val
                .get("tab")
                .and_then(|t| t.get("workspace_id"))
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string();
            let pane_id = val
                .get("root_pane")
                .and_then(|p| p.get("pane_id"))
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string();
            finish_create_with_launch(&state, ws_id, pane_id, launch).await
        }
        Err(resp) => resp,
    }
}

/// `POST /api/workspace/rename` — via `ovis_herdr_adapter_core` (`workspace.rename` -> `terminal.label`).
pub async fn post_workspace_rename(State(state): State<AppState>, body: Bytes) -> Response {
    let obj = match parse_json_object(&body) {
        Ok(o) => o,
        Err(resp) => return resp,
    };
    let ws_id = obj
        .get("workspace_id")
        .and_then(Value::as_str)
        .unwrap_or("");
    let label = obj.get("label").and_then(Value::as_str);
    if ws_id.is_empty() {
        return api_error(
            StatusCode::BAD_REQUEST,
            "missing_workspace_id",
            "workspace_id is required",
        );
    }
    if label.is_none() {
        return api_error(
            StatusCode::BAD_REQUEST,
            "invalid_label",
            "label must be a string",
        );
    }
    adapter_mutation(&state, "workspace.rename", obj).await
}

/// `POST /api/workspace/move` — via `ovis_herdr_adapter_core` (`workspace.move` -> `doc.get` + `doc.set`).
pub async fn post_workspace_move(State(state): State<AppState>, body: Bytes) -> Response {
    let obj = match parse_json_object(&body) {
        Ok(o) => o,
        Err(resp) => return resp,
    };
    let ws_id = obj
        .get("workspace_id")
        .and_then(Value::as_str)
        .unwrap_or("");
    if ws_id.is_empty() {
        return api_error(
            StatusCode::BAD_REQUEST,
            "missing_workspace_id",
            "workspace_id is required",
        );
    }
    let idx = obj.get("insert_index").and_then(Value::as_i64);
    if !matches!(idx, Some(n) if n >= 0) {
        return api_error(
            StatusCode::BAD_REQUEST,
            "invalid_insert_index",
            "insert_index must be a non-negative integer",
        );
    }
    adapter_mutation(&state, "workspace.move", obj).await
}

/// `POST /api/workspace/close` — via `ovis_herdr_adapter_core` (`workspace.close` -> `terminal.kill` + `terminal.rm`).
pub async fn post_workspace_close(State(state): State<AppState>, body: Bytes) -> Response {
    let obj = match parse_json_object(&body) {
        Ok(o) => o,
        Err(resp) => return resp,
    };
    let ws_id = obj
        .get("workspace_id")
        .and_then(Value::as_str)
        .unwrap_or("");
    if ws_id.is_empty() {
        return api_error(
            StatusCode::BAD_REQUEST,
            "missing_workspace_id",
            "workspace_id is required",
        );
    }
    if let Some(cg) = obj.get("close_group") {
        if !cg.is_boolean() {
            return api_error(
                StatusCode::BAD_REQUEST,
                "invalid_close_group",
                "close_group must be a boolean",
            );
        }
    }
    adapter_mutation(&state, "workspace.close", obj).await
}

/// `POST /api/tab/create` — via `ovis_herdr_adapter_core` (`tab.create` -> `terminal.run` + `doc.set`).
pub async fn post_tab_create(State(state): State<AppState>, body: Bytes) -> Response {
    let mut obj = match parse_json_object(&body) {
        Ok(o) => o,
        Err(resp) => return resp,
    };
    let ws_id = obj
        .get("workspace_id")
        .and_then(Value::as_str)
        .map(str::trim)
        .unwrap_or("")
        .to_string();
    if ws_id.is_empty() {
        return api_error(
            StatusCode::BAD_REQUEST,
            "missing_workspace_id",
            "workspace_id is required",
        );
    }
    if let Some(cwd_val) = obj.get("cwd") {
        if !cwd_val.is_null() {
            let Some(cwd_str) = cwd_val.as_str() else {
                return api_error(
                    StatusCode::BAD_REQUEST,
                    "invalid_cwd",
                    "cwd must be an existing directory",
                );
            };
            if !Path::new(cwd_str).is_dir() {
                return api_error(
                    StatusCode::BAD_REQUEST,
                    "invalid_cwd",
                    "cwd must be an existing directory",
                );
            }
        } else {
            obj.remove("cwd");
        }
    }
    let launch = match validate_and_extract_launch(&mut obj) {
        Ok(l) => l,
        Err(resp) => return resp,
    };
    match call_adapter(&state, "tab.create", obj).await {
        Ok(val) => {
            let out_ws = val
                .get("tab")
                .and_then(|t| t.get("workspace_id"))
                .and_then(Value::as_str)
                .unwrap_or(&ws_id)
                .to_string();
            let pane_id = val
                .get("root_pane")
                .and_then(|p| p.get("pane_id"))
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string();
            finish_create_with_launch(&state, out_ws, pane_id, launch).await
        }
        Err(resp) => resp,
    }
}

/// `POST /api/tab/rename` — via `ovis_herdr_adapter_core` (`tab.rename` -> `terminal.label`).
pub async fn post_tab_rename(State(state): State<AppState>, body: Bytes) -> Response {
    let obj = match parse_json_object(&body) {
        Ok(o) => o,
        Err(resp) => return resp,
    };
    let tab_id = obj.get("tab_id").and_then(Value::as_str).unwrap_or("");
    let label = obj.get("label").and_then(Value::as_str);
    if tab_id.is_empty() {
        return api_error(
            StatusCode::BAD_REQUEST,
            "missing_tab_id",
            "tab_id is required",
        );
    }
    if label.is_none() {
        return api_error(
            StatusCode::BAD_REQUEST,
            "invalid_label",
            "label must be a string",
        );
    }
    adapter_mutation(&state, "tab.rename", obj).await
}

/// `POST /api/tab/move` — via `ovis_herdr_adapter_core` (`tab.move` -> `doc.get` + `doc.set`).
pub async fn post_tab_move(State(state): State<AppState>, body: Bytes) -> Response {
    let obj = match parse_json_object(&body) {
        Ok(o) => o,
        Err(resp) => return resp,
    };
    let tab_id = obj.get("tab_id").and_then(Value::as_str).unwrap_or("");
    if tab_id.is_empty() {
        return api_error(
            StatusCode::BAD_REQUEST,
            "missing_tab_id",
            "tab_id is required",
        );
    }
    let idx = obj.get("insert_index").and_then(Value::as_i64);
    if !matches!(idx, Some(n) if n >= 0) {
        return api_error(
            StatusCode::BAD_REQUEST,
            "invalid_insert_index",
            "insert_index must be a non-negative integer",
        );
    }
    adapter_mutation(&state, "tab.move", obj).await
}

/// `POST /api/tab/move-to-workspace` — single-pane tab moves as its pane into a new tab in target workspace.
pub async fn post_tab_move_to_workspace(State(state): State<AppState>, body: Bytes) -> Response {
    let obj = match parse_json_object(&body) {
        Ok(o) => o,
        Err(resp) => return resp,
    };
    let tab_id = obj
        .get("tab_id")
        .and_then(Value::as_str)
        .unwrap_or("");
    if tab_id.is_empty() {
        return api_error(
            StatusCode::BAD_REQUEST,
            "missing_tab_id",
            "tab_id is required",
        );
    }
    let workspace_id = obj
        .get("workspace_id")
        .and_then(Value::as_str)
        .unwrap_or("");
    if workspace_id.is_empty() {
        return api_error(
            StatusCode::BAD_REQUEST,
            "missing_workspace_id",
            "workspace_id is required",
        );
    }
    let snapshot = match call_adapter(&state, "session.snapshot", serde_json::Map::new()).await {
        Ok(v) => v,
        Err(resp) => return resp,
    };
    let sess = snapshot.get("snapshot").unwrap_or(&snapshot);
    let tabs = sess
        .get("tabs")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let Some(tab) = tabs
        .iter()
        .find(|t| t.get("tab_id").and_then(Value::as_str) == Some(tab_id))
    else {
        return api_error(
            StatusCode::NOT_FOUND,
            "tab_not_found",
            "no tab has that ID",
        );
    };
    let src_ws = tab
        .get("workspace_id")
        .and_then(Value::as_str)
        .unwrap_or("");
    if src_ws == workspace_id {
        return api_error(
            StatusCode::CONFLICT,
            "same_workspace",
            "the tab is already in that workspace",
        );
    }
    let panes: Vec<&Value> = sess
        .get("panes")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter(|p| p.get("tab_id").and_then(Value::as_str) == Some(tab_id))
                .collect()
        })
        .unwrap_or_default();
    if panes.len() != 1 {
        return api_error(
            StatusCode::CONFLICT,
            "multi_pane_tab",
            "only a tab with one pane can move to another workspace",
        );
    }
    let pane_id = panes[0]
        .get("pane_id")
        .and_then(Value::as_str)
        .unwrap_or("");
    let place = tabs
        .iter()
        .filter(|t| t.get("workspace_id").and_then(Value::as_str) == Some(src_ws))
        .position(|t| t.get("tab_id").and_then(Value::as_str) == Some(tab_id))
        .map(|i| i + 1)
        .unwrap_or(0);
    let named = tab
        .get("label")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim();
    let label = if named.is_empty() || named == place.to_string() {
        Value::Null
    } else {
        Value::String(named.to_string())
    };
    let mut move_params = serde_json::Map::new();
    move_params.insert("pane_id".to_string(), Value::String(pane_id.to_string()));
    move_params.insert(
        "destination".to_string(),
        json!({
            "type": "new_tab",
            "workspace_id": workspace_id,
            "label": label,
        }),
    );
    move_params.insert("focus".to_string(), Value::Bool(false));
    match call_adapter(&state, "pane.move", move_params).await {
        Ok(val) => {
            let mv = val.get("move_result").unwrap_or(&val);
            let out_pane = mv
                .get("pane")
                .and_then(|p| p.get("pane_id"))
                .and_then(Value::as_str)
                .unwrap_or(pane_id);
            let out_tab = mv
                .get("pane")
                .and_then(|p| p.get("tab_id"))
                .and_then(Value::as_str)
                .unwrap_or("");
            json_utf8(
                StatusCode::OK,
                &json!({ "ok": true, "pane_id": out_pane, "tab_id": out_tab }),
            )
        }
        Err(resp) => resp,
    }
}

/// `POST /api/tab/close` — via `ovis_herdr_adapter_core` (`tab.close` -> `terminal.kill` + `terminal.rm`).
pub async fn post_tab_close(State(state): State<AppState>, body: Bytes) -> Response {
    let obj = match parse_json_object(&body) {
        Ok(o) => o,
        Err(resp) => return resp,
    };
    let tab_id = obj.get("tab_id").and_then(Value::as_str).unwrap_or("");
    if tab_id.is_empty() {
        return api_error(
            StatusCode::BAD_REQUEST,
            "missing_tab_id",
            "tab_id is required",
        );
    }
    adapter_mutation(&state, "tab.close", obj).await
}

/// `POST /api/worktree/remove` — removes a linked git worktree via `ovis_herdr_adapter_core`
/// (`worktree.remove`), refusing main repos (`not_linked_worktree` 409) and dirty checkouts
/// (`worktree_dirty` 409) unless `force: true`.
pub async fn post_worktree_remove(State(state): State<AppState>, body: Bytes) -> Response {
    handle_worktree_remove_http(&state, body, false).await
}

/// `POST /api/worktree/remove-checked` — confirmed worktree removal variant.
pub async fn post_worktree_remove_checked(State(state): State<AppState>, body: Bytes) -> Response {
    handle_worktree_remove_http(&state, body, true).await
}

async fn handle_worktree_remove_http(state: &AppState, body: Bytes, checked: bool) -> Response {
    let mut obj = match parse_json_object(&body) {
        Ok(o) => o,
        Err(resp) => return resp,
    };
    let ws_id = obj
        .get("workspace_id")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    if ws_id.is_empty() {
        return api_error(
            StatusCode::BAD_REQUEST,
            "missing_workspace_id",
            "workspace_id is required",
        );
    }
    if let Some(force_val) = obj.get("force") {
        if !force_val.is_boolean() {
            return api_error(
                StatusCode::BAD_REQUEST,
                "invalid_force",
                "force must be a boolean",
            );
        }
    }
    if checked {
        let valid_str = |k: &str| {
            obj.get(k)
                .and_then(Value::as_str)
                .is_some_and(|s| !s.is_empty())
        };
        let valid_checkout = obj
            .get("expected_checkout")
            .and_then(Value::as_str)
            .is_some_and(|s| Path::new(s).is_absolute());
        if !valid_str("expected_core")
            || !valid_str("expected_repo")
            || !valid_checkout
            || !valid_str("expected_git_id")
        {
            return api_error(
                StatusCode::BAD_REQUEST,
                "invalid_worktree_target",
                "the confirmed core, repository, checkout and git directory identity are required",
            );
        }
        obj.insert("force".to_string(), Value::Bool(false));
    } else {
        if let Some(ec) = obj.get("expected_checkout") {
            if !ec.as_str().is_some_and(|s| Path::new(s).is_absolute()) {
                return api_error(
                    StatusCode::BAD_REQUEST,
                    "invalid_expected_checkout",
                    "expected_checkout must be an absolute path",
                );
            }
        }
        if let Some(eg) = obj.get("expected_git_id") {
            if !eg.as_str().is_some_and(|s| !s.is_empty()) {
                return api_error(
                    StatusCode::BAD_REQUEST,
                    "invalid_expected_git_id",
                    "expected_git_id must be a non-empty string",
                );
            }
        }
    }
    let method = if checked {
        "worktree.remove_checked"
    } else {
        "worktree.remove"
    };
    match call_adapter(state, method, obj).await {
        Ok(val) => {
            let path = val
                .get("path")
                .and_then(Value::as_str)
                .unwrap_or("");
            let forced = val
                .get("forced")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            json_utf8(
                StatusCode::OK,
                &json!({ "ok": true, "path": path, "forced": forced }),
            )
        }
        Err(resp) => resp,
    }
}

#[cfg(test)]
mod launch_tests {
    use super::*;
    use crate::routes::system::{get_machines, get_machines_events};
    use crate::state::{
        BackendConfig, BoxFuture, HerdrEventStream, HerdrTransport, PtyAttachOpts, PtyStreamHandle,
    };
    use std::sync::Mutex;

    struct FakeLaunchHerdr {
        cwd: String,
        next_id: Mutex<u64>,
        terminals: Mutex<Vec<Value>>,
        doc: Mutex<Option<(u64, Value)>>,
        rpc_log: Mutex<Vec<(String, Value)>>,
    }

    impl FakeLaunchHerdr {
        fn new(cwd: &Path) -> Self {
            Self {
                cwd: cwd.to_string_lossy().into_owned(),
                next_id: Mutex::new(1),
                terminals: Mutex::new(Vec::new()),
                doc: Mutex::new(None),
                rpc_log: Mutex::new(Vec::new()),
            }
        }
    }

    impl HerdrTransport for FakeLaunchHerdr {
        fn call(&self, method: &str, params: Value) -> BoxFuture<'_, anyhow::Result<Value>> {
            let m = method.to_string();
            Box::pin(async move {
                self.rpc_log.lock().unwrap().push((m.clone(), params.clone()));
                match m.as_str() {
                    "hello" => Ok(json!({
                        "generation": 1,
                        "framed": true,
                        "version": "0.1.21",
                        "core": { "id": "test-core", "name": "test" },
                        "methods": [
                            "hello", "doc.get", "doc.set", "terminal.list", "terminal.get",
                            "terminal.run", "terminal.label", "terminal.send", "terminal.keys",
                            "terminal.read", "terminal.kill", "terminal.rm"
                        ],
                        "features": ["automatic_input"]
                    })),
                    "doc.get" => {
                        let g = self.doc.lock().unwrap();
                        if let Some((ver, ref val)) = *g {
                            Ok(json!({ "value": val, "version": ver }))
                        } else {
                            Ok(json!({ "value": null, "version": 0 }))
                        }
                    }
                    "doc.set" => {
                        let mut g = self.doc.lock().unwrap();
                        let cur = g.as_ref().map(|(v, _)| *v).unwrap_or(0);
                        let next = cur + 1;
                        *g = Some((next, params.get("value").cloned().unwrap_or(Value::Null)));
                        Ok(json!({ "version": next }))
                    }
                    "terminal.run" => {
                        let mut nid = self.next_id.lock().unwrap();
                        let addr = format!("t-{}", *nid);
                        *nid += 1;
                        let cwd = params
                            .get("cwd")
                            .and_then(Value::as_str)
                            .unwrap_or(&self.cwd)
                            .to_string();
                        let labels = params
                            .get("labels")
                            .cloned()
                            .unwrap_or_else(|| json!({}));
                        let term = json!({
                            "address": addr,
                            "cols": 120,
                            "rows": 40,
                            "created_ms": 1_700_000_000_000u64,
                            "cwd": cwd,
                            "state": "live",
                            "pid": std::process::id(),
                            "name": addr,
                            "labels": labels,
                            "argv": ["/bin/bash"],
                            "foreground": {
                                "pid": std::process::id(),
                                "name": "bash",
                                "argv": ["/bin/bash"],
                                "cwd": cwd
                            }
                        });
                        self.terminals.lock().unwrap().push(term.clone());
                        Ok(term)
                    }
                    "terminal.list" => {
                        let list = self.terminals.lock().unwrap().clone();
                        Ok(json!({ "terminals": list }))
                    }
                    "terminal.get" => {
                        let addr = params.get("terminal").and_then(Value::as_str).unwrap_or("");
                        let list = self.terminals.lock().unwrap();
                        if let Some(t) = list
                            .iter()
                            .find(|t| t.get("address").and_then(Value::as_str) == Some(addr))
                        {
                            Ok(t.clone())
                        } else {
                            Err(anyhow::anyhow!("not_found: {addr}"))
                        }
                    }
                    "terminal.label" => {
                        let addr = params.get("terminal").and_then(Value::as_str).unwrap_or("");
                        let mut list = self.terminals.lock().unwrap();
                        if let Some(t) = list
                            .iter_mut()
                            .find(|t| t.get("address").and_then(Value::as_str) == Some(addr))
                        {
                            if let (Some(dst), Some(src)) = (
                                t.get_mut("labels").and_then(Value::as_object_mut),
                                params.get("labels").and_then(Value::as_object),
                            ) {
                                for (k, v) in src {
                                    if v.as_str() == Some("") {
                                        dst.remove(k);
                                    } else {
                                        dst.insert(k.clone(), v.clone());
                                    }
                                }
                            }
                            Ok(t.clone())
                        } else {
                            Err(anyhow::anyhow!("not_found: {addr}"))
                        }
                    }
                    "terminal.send" => {
                        let addr = params.get("terminal").and_then(Value::as_str).unwrap_or("");
                        let text = params.get("text").and_then(Value::as_str).unwrap_or("");
                        let matched_engine = ovis_launch_process_utils::SUPPORTED_ENGINES
                            .iter()
                            .copied()
                            .find(|eng| text.contains(eng));
                        if let Some(cmd_name) = matched_engine {
                            let mut list = self.terminals.lock().unwrap();
                            if let Some(t) = list
                                .iter_mut()
                                .find(|t| t.get("address").and_then(Value::as_str) == Some(addr))
                            {
                                t["foreground"] = json!({
                                    "pid": std::process::id().saturating_add(1),
                                    "name": cmd_name,
                                    "argv": [cmd_name],
                                    "cwd": self.cwd
                                });
                            }
                        }
                        Ok(json!({ "ok": true }))
                    }
                    "terminal.kill" => {
                        let addr = params.get("terminal").and_then(Value::as_str).unwrap_or("");
                        let mut list = self.terminals.lock().unwrap();
                        if let Some(t) = list
                            .iter_mut()
                            .find(|t| t.get("address").and_then(Value::as_str) == Some(addr))
                        {
                            t["state"] = json!("exited");
                        }
                        Ok(json!({ "ok": true }))
                    }
                    "terminal.rm" => {
                        let addr = params.get("terminal").and_then(Value::as_str).unwrap_or("");
                        let mut list = self.terminals.lock().unwrap();
                        list.retain(|t| t.get("address").and_then(Value::as_str) != Some(addr));
                        Ok(json!({ "ok": true }))
                    }
                    "terminal.keys" => Ok(json!({ "ok": true })),
                    "terminal.read" => Ok(json!({ "text": "$ ", "complete": true })),
                    _ => Ok(json!({ "ok": true })),
                }
            })
        }

        fn socket_path(&self) -> Option<PathBuf> {
            None
        }

        fn subscribe_events(&self) -> BoxFuture<'_, anyhow::Result<HerdrEventStream>> {
            Box::pin(async { Err(anyhow::anyhow!("not used in launch_tests")) })
        }

        fn attach_pane(
            &self,
            _pane_id: &str,
            _opts: PtyAttachOpts,
        ) -> BoxFuture<'_, anyhow::Result<PtyStreamHandle>> {
            Box::pin(async { Err(anyhow::anyhow!("not used in launch_tests")) })
        }
    }

    async fn read_body_json(resp: Response) -> Value {
        let bytes = axum::body::to_bytes(resp.into_body(), 1024 * 1024)
            .await
            .unwrap();
        serde_json::from_slice(&bytes).unwrap()
    }

    fn make_state(tmp: &Path, herdr: Arc<FakeLaunchHerdr>) -> AppState {
        let cfg = BackendConfig {
            version: "0.1.0-test".to_string(),
            boot_id: "boot-test".to_string(),
            unix_socket: tmp.join("ovisd.sock"),
            runtime_dir: tmp.join("rt"),
            state_dir: tmp.join("state"),
            approvals_dir: tmp.join("approvals"),
            herdr_socket: Some(tmp.join("herdr.sock")),
            herdr_config_path: None,
            ovis_seed_dir: None,
        };
        AppState::new(cfg, herdr)
    }

    #[tokio::test]
    async fn workspace_and_tab_create_launch_all_13_engines_and_hooks() {
        let tmp = tempfile::tempdir().unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = std::fs::set_permissions(tmp.path(), std::fs::Permissions::from_mode(0o700));
        }
        let work_dir = tmp.path().join("work");
        std::fs::create_dir_all(&work_dir).unwrap();
        let herdr = Arc::new(FakeLaunchHerdr::new(&work_dir));
        let state = make_state(tmp.path(), Arc::clone(&herdr));

        // 1. All 12 + gemini = 13 engines launch via workspace/create & tab/create
        let engines = ovis_launch_process_utils::SUPPORTED_ENGINES;
        assert_eq!(engines.len(), 13, "expected 12 agents + gemini = 13 engines");
        assert!(engines.contains(&"gemini"), "gemini must be supported");

        let mut first_ws_id = String::new();
        for (idx, kind) in engines.iter().enumerate() {
            // Skip codex launcher script probe here (tested explicitly below with forced version)
            let body = if idx == 0 {
                json!({
                    "cwd": work_dir,
                    "label": format!("ws-{kind}"),
                    "agent": { "kind": kind },
                })
            } else {
                json!({
                    "workspace_id": first_ws_id,
                    "cwd": work_dir,
                    "label": format!("tab-{kind}"),
                    "agent": { "kind": kind },
                })
            };
            let resp = if idx == 0 {
                post_workspace_create(State(state.clone()), Bytes::from(body.to_string())).await
            } else {
                post_tab_create(State(state.clone()), Bytes::from(body.to_string())).await
            };
            assert_eq!(resp.status(), StatusCode::OK, "engine {kind} HTTP status");
            let j = read_body_json(resp).await;
            assert_eq!(j["agent_started"], true, "engine {kind} failed: {j}");
            if idx == 0 {
                first_ws_id = j["workspace_id"].as_str().unwrap().to_string();
            }
        }

        // Verify herdr received terminal.run + terminal.send for every launched engine
        let log = herdr.rpc_log.lock().unwrap();
        let run_count = log.iter().filter(|(m, _)| m == "terminal.run").count();
        let send_texts: Vec<String> = log
            .iter()
            .filter(|(m, _)| m == "terminal.send")
            .filter_map(|(_, p)| p.get("text").and_then(Value::as_str).map(ToOwned::to_owned))
            .collect();
        assert_eq!(run_count, 13);
        for kind in engines {
            assert!(
                send_texts.iter().any(|t| t.contains(kind)),
                "expected terminal.send command line for {kind}, got: {send_texts:?}"
            );
        }
    }

    #[tokio::test]
    async fn claude_and_codex_launch_inject_approval_hooks_and_validate_args() {
        let tmp = tempfile::tempdir().unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = std::fs::set_permissions(tmp.path(), std::fs::Permissions::from_mode(0o700));
        }
        let work_dir = tmp.path().join("work");
        std::fs::create_dir_all(&work_dir).unwrap();
        let herdr = Arc::new(FakeLaunchHerdr::new(&work_dir));
        let state = make_state(tmp.path(), Arc::clone(&herdr));

        // Direct test of Claude approval hook injection via unified SessionHub (M34)
        assert!(APPROVAL_ADAPTER_KINDS.contains(&"claude"));
        let base_args = vec![
            "--model".to_string(),
            "claude-sonnet-4-6".to_string(),
            "--effort".to_string(),
            "high".to_string(),
        ];
        let claude_hooked = state
            .session_hub
            .prepare_launch_args(
                "claude",
                "t-claude-1",
                Some(base_args),
                Some("2.1.300".to_string()),
                Some(work_dir.clone()),
            )
            .await
            .expect("claude approval args should be returned");
        let settings_idx = claude_hooked
            .iter()
            .position(|a| a == "--settings")
            .expect("claude launch must inject --settings hook");
        let settings_file = &claude_hooked[settings_idx + 1];
        let settings_content = std::fs::read_to_string(settings_file)
            .expect("claude --settings JSON file must exist");
        assert!(
            settings_content.contains("approval-hook"),
            "claude --settings JSON must point to codinghub-ovisd approval-hook: {settings_content}"
        );

        // Direct test of Codex app-server launcher generation via unified SessionHub (M34)
        let codex_args = vec![
            "--model".to_string(),
            "gpt-5.4".to_string(),
            "-c".to_string(),
            "model_reasoning_effort=high".to_string(),
        ];
        let (launcher_path, _) = state
            .session_hub
            .codex_launch("t-codex-1", Some(codex_args), Some("0.170.0".to_string()))
            .await
            .expect("codex launcher script should be created");
        assert!(
            launcher_path.is_file(),
            "codex launcher script must exist at {}",
            launcher_path.display()
        );

        // Invalid args (--mcp-config) and first_message without agent must return 400
        let bad_agent = post_workspace_create(
            State(state.clone()),
            Bytes::from(
                json!({
                    "cwd": work_dir,
                    "agent": { "kind": "claude", "args": ["--mcp-config", "/tmp/evil.json"] }
                })
                .to_string(),
            ),
        )
        .await;
        assert_eq!(bad_agent.status(), StatusCode::BAD_REQUEST);

        let bad_fm = post_workspace_create(
            State(state.clone()),
            Bytes::from(
                json!({
                    "cwd": work_dir,
                    "first_message": "orphan message without agent"
                })
                .to_string(),
            ),
        )
        .await;
        assert_eq!(bad_fm.status(), StatusCode::BAD_REQUEST);

        // Valid workspace create with Claude + model + effort + first_message
        let ok_resp = post_workspace_create(
            State(state.clone()),
            Bytes::from(
                json!({
                    "cwd": work_dir,
                    "agent": {
                        "kind": "claude",
                        "args": ["--model", "claude-sonnet-4-6", "--effort", "high"]
                    },
                    "first_message": "hello from r7"
                })
                .to_string(),
            ),
        )
        .await;
        assert_eq!(ok_resp.status(), StatusCode::OK);
        let ok_json = read_body_json(ok_resp).await;
        assert_eq!(ok_json["agent_started"], true);
        assert_eq!(ok_json["first_message"]["text"], "hello from r7");
        assert!(
            matches!(
                ok_json["first_message"]["state"].as_str(),
                Some("queued") | Some("held")
            ),
            "first_message must be a real PendingMessage queued/held in SessionCore: {ok_json}"
        );
    }

    #[tokio::test]
    async fn machines_and_machines_events_return_local_roster() {
        let tmp = tempfile::tempdir().unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = std::fs::set_permissions(tmp.path(), std::fs::Permissions::from_mode(0o700));
        }
        let work_dir = tmp.path().join("work");
        std::fs::create_dir_all(&work_dir).unwrap();
        let herdr = Arc::new(FakeLaunchHerdr::new(&work_dir));
        let state = make_state(tmp.path(), Arc::clone(&herdr));

        let m = get_machines(State(state.clone())).await;
        assert_eq!(m.status(), StatusCode::OK);
        let mj = read_body_json(m).await;
        assert_eq!(mj["machines"][0]["id"], "local");
        assert_eq!(mj["machines"][0]["kind"], "local");

        let sse = get_machines_events(State(state)).await;
        assert_eq!(sse.status(), StatusCode::OK);
        let ct = sse
            .headers()
            .get(header::CONTENT_TYPE)
            .and_then(|v| v.to_str().ok())
            .unwrap_or("");
        assert!(ct.starts_with("text/event-stream"), "unexpected content-type: {ct}");
        let mut stream = sse.into_body().into_data_stream();
        let mut collected = String::new();
        for _ in 0..3 {
            let chunk = tokio::time::timeout(
                std::time::Duration::from_secs(2),
                std::future::poll_fn(|cx| {
                    futures_core::Stream::poll_next(std::pin::Pin::new(&mut stream), cx)
                }),
            )
            .await
            .expect("initial SSE chunk timed out")
            .expect("SSE stream must not EOF after initial frame")
            .unwrap();
            collected.push_str(&String::from_utf8_lossy(&chunk));
        }
        assert!(
            collected.contains("data: {\"machines\":") || collected.contains("\"type\":\"machines\""),
            "expected machines frame in initial SSE stream, got: {collected}"
        );
    }

    #[tokio::test]
    async fn worktree_remove_refuses_main_repo_and_dirty_without_force() {
        let tmp = tempfile::tempdir().unwrap();
        let main_repo = tmp.path().join("main-repo");
        let linked_wt = tmp.path().join("linked-wt");
        std::fs::create_dir_all(&main_repo).unwrap();

        let run_git = |cwd: &Path, args: &[&str]| {
            let st = std::process::Command::new("git")
                .current_dir(cwd)
                .args(args)
                .env("GIT_AUTHOR_NAME", "Test")
                .env("GIT_AUTHOR_EMAIL", "test@example.com")
                .env("GIT_COMMITTER_NAME", "Test")
                .env("GIT_COMMITTER_EMAIL", "test@example.com")
                .status()
                .expect("git must run");
            assert!(st.success(), "git {args:?} failed");
        };
        run_git(&main_repo, &["init", "-b", "main"]);
        std::fs::write(main_repo.join("README.md"), "hello\n").unwrap();
        run_git(&main_repo, &["add", "README.md"]);
        run_git(&main_repo, &["commit", "-m", "init"]);
        run_git(
            &main_repo,
            &[
                "worktree",
                "add",
                "-b",
                "wt-branch",
                linked_wt.to_str().unwrap(),
            ],
        );

        let herdr = Arc::new(FakeLaunchHerdr::new(&main_repo));
        let state = make_state(tmp.path(), Arc::clone(&herdr));

        // Create workspace on main repo
        let main_ws_resp = post_workspace_create(
            State(state.clone()),
            Bytes::from(json!({ "cwd": main_repo, "label": "Main" }).to_string()),
        )
        .await;
        assert_eq!(main_ws_resp.status(), StatusCode::OK);
        let main_ws_id = read_body_json(main_ws_resp).await["workspace_id"]
            .as_str()
            .unwrap()
            .to_string();

        // 1. Main repo MUST be refused (409 not_linked_worktree) even with force: true
        let main_rm = post_worktree_remove(
            State(state.clone()),
            Bytes::from(json!({ "workspace_id": main_ws_id, "force": true }).to_string()),
        )
        .await;
        assert_eq!(main_rm.status(), StatusCode::CONFLICT);
        assert!(main_repo.is_dir(), "main repo must NEVER be deleted");

        // Create workspace on linked worktree and dirty it
        let wt_ws_resp = post_workspace_create(
            State(state.clone()),
            Bytes::from(json!({ "cwd": linked_wt, "label": "WT" }).to_string()),
        )
        .await;
        assert_eq!(wt_ws_resp.status(), StatusCode::OK);
        let wt_ws_id = read_body_json(wt_ws_resp).await["workspace_id"]
            .as_str()
            .unwrap()
            .to_string();
        std::fs::write(linked_wt.join("dirty.txt"), "uncommitted\n").unwrap();

        // 2. Dirty linked worktree without force -> 409 worktree_dirty
        let dirty_rm = post_worktree_remove(
            State(state.clone()),
            Bytes::from(json!({ "workspace_id": wt_ws_id, "force": false }).to_string()),
        )
        .await;
        assert_eq!(dirty_rm.status(), StatusCode::CONFLICT);
        assert!(linked_wt.is_dir(), "dirty worktree must remain without force");

        // 3. Dirty linked worktree WITH force: true -> 200 ok & removed
        let force_rm = post_worktree_remove(
            State(state.clone()),
            Bytes::from(json!({ "workspace_id": wt_ws_id, "force": true }).to_string()),
        )
        .await;
        assert_eq!(force_rm.status(), StatusCode::OK);
        let force_json = read_body_json(force_rm).await;
        assert_eq!(force_json["ok"], true);
        assert_eq!(force_json["forced"], true);
        assert!(!linked_wt.exists(), "forced worktree must be removed");
        assert!(main_repo.is_dir(), "main repo must remain intact");
    }
}
