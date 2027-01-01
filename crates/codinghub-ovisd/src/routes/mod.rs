pub mod agent_catalog;
pub mod agents;
pub mod files;
pub mod panes;
pub mod system;
pub mod workspaces;
pub mod ws;

use crate::state::{AppState, BlockingError};
use axum::body::Body;
use axum::extract::Request;
use axum::http::{header, HeaderName, HeaderValue, Method, StatusCode};
use axum::middleware::{self, Next};
use axum::response::Response;
use axum::routing::{get, post};
use axum::Router;
use serde::Serialize;
use serde_json::{json, Value};

pub fn build_router(state: AppState) -> Router {
    Router::new()
        // Group 1: Independent Read-Only (ro_independent)
        .route("/api/health", get(system::get_health))
        .route("/api/system", get(system::get_system))
        .route("/api/herdr-ui", get(system::get_herdr_ui))
        .route("/api/session", get(system::get_session))
        .route("/api/machines", get(system::get_machines))
        .route("/api/machines/events", get(system::get_machines_events))
        .route(
            "/api/preferences",
            get(system::get_preferences).put(system::put_preferences),
        )
        .route("/api/agents", get(agents::get_agents))
        .route("/api/agent-catalog", get(agent_catalog::get_agent_catalog))
        .route("/api/agent/commands", get(agents::get_agent_commands))
        .route("/api/agent/rename", post(panes::post_agent_rename))
        .route("/api/worktree/list", get(workspaces::get_worktree_list))
        .route(
            "/api/worktree/inventory",
            get(workspaces::get_worktree_inventory),
        )
        .route("/api/worktree/remove", post(workspaces::post_worktree_remove))
        .route(
            "/api/worktree/remove-checked",
            post(workspaces::post_worktree_remove_checked),
        )
        .route("/api/fs/stat", get(files::get_fs_stat))
        .route("/api/fs/file", get(files::get_fs_file))
        .route("/api/fs/favicon", get(files::get_fs_favicon))
        .route(
            "/api/fs/text",
            get(files::get_fs_text).put(files::put_fs_text),
        )
        .route(
            "/api/workspace/directories",
            get(workspaces::get_workspace_directories).post(workspaces::post_workspace_directories),
        )
        .route(
            "/api/workspace/create",
            post(workspaces::post_workspace_create),
        )
        .route(
            "/api/workspace/rename",
            post(workspaces::post_workspace_rename),
        )
        .route(
            "/api/workspace/move",
            post(workspaces::post_workspace_move),
        )
        .route(
            "/api/workspace/close",
            post(workspaces::post_workspace_close),
        )
        .route("/api/tab/create", post(workspaces::post_tab_create))
        .route("/api/tab/rename", post(workspaces::post_tab_rename))
        .route("/api/tab/move", post(workspaces::post_tab_move))
        .route(
            "/api/tab/move-to-workspace",
            post(workspaces::post_tab_move_to_workspace),
        )
        .route("/api/tab/close", post(workspaces::post_tab_close))
        .route(
            "/api/workspace/diff/refs",
            get(workspaces::get_workspace_diff_refs),
        )
        .route(
            "/api/workspace/diff/files",
            get(workspaces::get_workspace_diff_files),
        )
        .route(
            "/api/workspace/diff/file",
            get(workspaces::get_workspace_diff_file),
        )
        .route("/api/workspace/pr", get(workspaces::get_workspace_pr))
        .route(
            "/api/workspace/pr/log",
            get(workspaces::get_workspace_pr_log),
        )
        .route(
            "/api/workspace/pr/merge",
            post(workspaces::post_workspace_pr_merge),
        )
        .route("/api/pane/commands", get(panes::get_pane_commands))
        .route("/api/pane/files", get(panes::get_pane_files))
        .route("/api/pane/docs", get(panes::get_pane_docs))
        .route("/api/pane/read", get(panes::get_pane_read))
        .route("/api/pane/find", post(panes::post_pane_find))
        .route(
            "/api/pane/scroll",
            get(panes::get_pane_scroll).post(panes::post_pane_scroll),
        )
        .route(
            "/api/telemetry",
            get(system::get_telemetry).post(system::post_telemetry),
        )
        .route("/api/pane/selection", get(panes::get_pane_selection))
        .route("/api/pane/image", post(panes::post_pane_image))
        .route("/api/pane/artifacts", get(panes::get_pane_artifacts))
        .route("/api/pane/plan", get(panes::get_pane_plan))
        .route(
            "/api/pane/background-agent",
            get(panes::get_pane_background_agent),
        )
        .route("/api/pane/split", post(panes::post_pane_split))
        .route("/api/pane/close", post(panes::post_pane_close))
        .route("/api/pane/focus", post(panes::post_pane_focus))
        .route("/api/pane/rename", post(panes::post_pane_rename))
        .route("/api/pane/zoom", post(panes::post_pane_zoom))
        .route("/api/pane/swap", post(panes::post_pane_swap))
        .route("/api/pane/resize", post(panes::post_pane_resize))
        .route("/api/pane/clear", post(panes::post_pane_clear))
        .route("/api/pane/move", post(panes::post_pane_move))
        .route("/api/layout/ratio", post(panes::post_layout_ratio))
        // Track B (SessionHub): WebSocket + conversation/prompt/keys/input/model/turn/seen
        .route("/ws", get(ws::get_ws))
        .route("/api/pane/conversation", get(ws::get_pane_conversation))
        .route(
            "/api/pane/conversation/tool-output",
            get(ws::get_pane_conversation_tool_output),
        )
        .route(
            "/api/pane/conversation/search",
            get(ws::get_pane_conversation_search),
        )
        .route(
            "/api/pane/conversation/image",
            get(ws::get_pane_conversation_image),
        )
        .route("/api/pane/summary", get(ws::get_pane_summary))
        .route("/api/pane/prompt", get(ws::get_pane_prompt))
        .route("/api/pane/prompt/answer", post(ws::post_pane_prompt_answer))
        .route("/api/pane/keys", post(ws::post_pane_keys))
        .route("/api/pane/input", post(ws::post_pane_input))
        .route(
            "/api/pane/model",
            get(ws::get_pane_model).post(ws::post_pane_model),
        )
        .route("/api/pane/turn/cancel", post(ws::post_pane_turn_cancel))
        .route("/api/pane/turn/release", post(ws::post_pane_turn_release))
        .route(
            "/api/pane/turn/cancel-children",
            post(ws::post_pane_turn_cancel_children),
        )
        .route("/api/seen", get(ws::get_seen).post(ws::post_seen))
        .fallback(not_found_handler)
        .layer(middleware::from_fn(enforce_api_role_policy))
        .with_state(state)
}

/// Matches `ref/ovis-src-0.5.16/server/machine-api.ts:178` (`nonCanonicalPath`).
fn is_non_canonical_api_path(raw_path: &str) -> bool {
    if !raw_path.starts_with("/api/") {
        return false;
    }
    if raw_path.contains("//") || (raw_path.len() > 1 && raw_path.ends_with('/')) {
        return true;
    }
    let lower = raw_path.to_ascii_lowercase();
    lower.contains("%2f") || lower.contains("%5c")
}

/// Strips optional `/api/machines/<id>/` prefix, returning the suffix after `/api/` (or `None` if not `/api/...`).
fn api_subpath(pathname: &str) -> Option<&str> {
    let rest = pathname.strip_prefix("/api/")?;
    if let Some(after_machines) = rest.strip_prefix("machines/") {
        let (_, tail) = after_machines.split_once('/')?;
        Some(tail)
    } else {
        Some(rest)
    }
}

/// Matches `ref/ovis-src-0.5.16/server/dispatch.ts:436-484`: read endpoints forbidden to `watch` devices (M33).
fn is_watch_forbidden_read(pathname: &str) -> bool {
    if pathname == "/api/relay/pairings" {
        return true;
    }
    let Some(sub) = api_subpath(pathname) else {
        return false;
    };
    // fileRead: /^\/api\/(?:machines\/[^/]+\/)?fs\//
    if sub.starts_with("fs/") {
        return true;
    }
    // directoryListing: /^\/api\/(?:machines\/[^/]+\/)?workspace\/directories$/
    if sub == "workspace/directories" {
        return true;
    }
    // repositoryDiff: /^\/api\/(?:machines\/[^/]+\/)?workspace\/(?:diff|git)\//
    if sub.starts_with("workspace/diff/") || sub.starts_with("workspace/git/") {
        return true;
    }
    // pullRequest: /^\/api\/(?:machines\/[^/]+\/)?workspace\/pr(?:\/|$)/
    if sub == "workspace/pr" || sub.starts_with("workspace/pr/") {
        return true;
    }
    // sessionHistory: /^\/api\/(?:machines\/[^/]+\/)?sessions\/history$/
    if sub == "sessions/history" {
        return true;
    }
    // commandRows: /^\/api\/(?:machines\/[^/]+\/)?(?:agent|pane)\/commands$/
    if sub == "agent/commands" || sub == "pane/commands" {
        return true;
    }
    // paneFiles: /^\/api\/(?:machines\/[^/]+\/)?pane\/(?:files|docs)$/
    if sub == "pane/files" || sub == "pane/docs" {
        return true;
    }
    // pluginRun: /^\/api\/(?:machines\/[^/]+\/)?plugin\/action$/
    if sub == "plugin/action" {
        return true;
    }
    // worktreeList: /^\/api\/(?:machines\/[^/]+\/)?worktree\/(?:list|inventory)$/
    if sub == "worktree/list" || sub == "worktree/inventory" {
        return true;
    }
    // modelList: /^\/api\/(?:machines\/[^/]+\/)?agents\/models$/
    if sub == "agents/models" {
        return true;
    }
    false
}

/// Matches `ref/ovis-src-0.5.16/server/dispatch.ts:444,472`: mutations allowed for `watch` devices.
fn is_watch_allowed_mutation(pathname: &str) -> bool {
    matches!(
        pathname,
        "/api/auth"
            | "/api/push/subscribe"
            | "/api/push/status"
            | "/api/connection-diagnostics"
            | "/api/fap"
    )
}

/// Fail-closed role guard aligned with `ref/ovis-src-0.5.16/server/dispatch.ts:431-484` (M33 + S24):
/// - Rejects non-canonical `/api/` paths (`//`, trailing `/`, `%2f`/`%5c`) with `404`.
/// - For `watch` / missing / conflicting `X-CodingHub-Role` headers, rejects both sensitive read
///   endpoints (`fs/*`, `workspace/directories`, `workspace/diff|git/*`, `workspace/pr*`,
///   `sessions/history`, `agent|pane/commands`, `pane/files|docs`, `plugin/action`,
///   `worktree/list|inventory`, `relay/pairings`, `agents/models`) and mutating requests with `403`.
/// - For `drive` devices, preserves upstream Ovis behavior with no extra directory boundary.
async fn enforce_api_role_policy(req: Request, next: Next) -> Response {
    let pathname = req.uri().path();
    if is_non_canonical_api_path(pathname) {
        return api_error(StatusCode::NOT_FOUND, "not_found", "not found");
    }
    if !ws::is_drive_role_header(req.headers()) {
        let is_write = matches!(
            *req.method(),
            Method::POST | Method::PUT | Method::PATCH | Method::DELETE
        );
        if is_watch_forbidden_read(pathname) || (is_write && !is_watch_allowed_mutation(pathname)) {
            return api_error(
                StatusCode::FORBIDDEN,
                "read_only",
                "this device can only watch",
            );
        }
    }
    next.run(req).await
}

async fn not_found_handler() -> Response {
    api_error(StatusCode::NOT_FOUND, "not_found", "not found")
}

pub fn json_utf8<T: Serialize>(status: StatusCode, value: &T) -> Response {
    json_utf8_with_headers(status, &[], value)
}

pub fn json_utf8_with_headers<T: Serialize>(
    status: StatusCode,
    headers: &[(HeaderName, HeaderValue)],
    value: &T,
) -> Response {
    let body = serde_json::to_vec(value).unwrap_or_else(|_| b"{}".to_vec());
    let mut builder = Response::builder()
        .status(status)
        .header(
            header::CONTENT_TYPE,
            HeaderValue::from_static("application/json; charset=utf-8"),
        );
    for (k, v) in headers {
        builder = builder.header(k.clone(), v.clone());
    }
    builder
        .body(Body::from(body))
        .unwrap_or_else(|_| Response::new(Body::empty()))
}

pub fn api_error(status: StatusCode, code: &str, message: impl Into<String>) -> Response {
    json_utf8(
        status,
        &json!({
            "error": {
                "code": code,
                "message": message.into()
            }
        }),
    )
}

pub fn blocking_error_response(err: BlockingError) -> Response {
    match err {
        BlockingError::Overloaded => api_error(
            StatusCode::SERVICE_UNAVAILABLE,
            "server_busy",
            "too many concurrent blocking requests",
        ),
        BlockingError::Timeout => api_error(
            StatusCode::GATEWAY_TIMEOUT,
            "timeout",
            "blocking operation timed out",
        ),
        BlockingError::Join(msg) => api_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "internal_error",
            format!("blocking task failed: {msg}"),
        ),
    }
}

/// Resolved pane metadata from `herdr-core`.
#[allow(dead_code)]
#[derive(Debug, Clone)]
pub struct PaneInfo {
    pub pane_id: String,
    pub cwd: String,
    pub agent: Option<String>,
    pub agent_session: Option<String>,
    pub workspace_id: Option<String>,
    pub pid: Option<u32>,
    pub argv: Vec<String>,
    pub foreground_pid: Option<u32>,
    pub foreground_argv: Vec<String>,
}

/// Resolves the canonical agent engine name (`"claude"`, `"codex"`, `"agy"`, ...) for a raw
/// `herdr-core` `terminal.list` entry using the exact same `ovis_herdr_layout::agent::pane_agent`
/// normalization used by `build_snapshot` (so `claude-code` -> `claude`, `antigravity` -> `agy`, etc.).
pub fn resolve_terminal_agent(term: &Value) -> Option<String> {
    let labels = term.get("labels").and_then(Value::as_object);
    let raw_reported = term
        .get("agent")
        .and_then(Value::as_str)
        .or_else(|| {
            term.get("status")
                .and_then(|s| s.get("app"))
                .and_then(Value::as_str)
        })
        .or_else(|| {
            labels
                .and_then(|l| l.get("herdr.agent"))
                .and_then(Value::as_str)
        })
        .or_else(|| {
            labels
                .and_then(|l| l.get("agent_panel.agent"))
                .and_then(Value::as_str)
        });
    let fg = term.get("foreground").and_then(Value::as_object);
    let fg_argv: Vec<String> = fg
        .and_then(|f| f.get("argv"))
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(Value::as_str)
                .map(ToString::to_string)
                .collect()
        })
        .unwrap_or_default();
    let fg_pid = fg.and_then(|f| f.get("pid")).and_then(Value::as_i64);
    let launcher_argv: Vec<String> = term
        .get("argv")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(Value::as_str)
                .map(ToString::to_string)
                .collect()
        })
        .unwrap_or_default();
    let launcher_pid = term.get("pid").and_then(Value::as_i64);
    let facts = ovis_herdr_layout::agent::PaneFacts {
        reported: raw_reported,
        foreground: if fg_argv.is_empty() {
            None
        } else {
            Some(&fg_argv)
        },
        foreground_pid: fg_pid,
        launcher_argv: if launcher_argv.is_empty() {
            None
        } else {
            Some(&launcher_argv)
        },
        launcher_pid,
    };
    ovis_herdr_layout::agent::pane_agent(&facts, None)
}

/// Resolve a pane's metadata via `herdr-core` (`terminal.list` / `pane.get`).
pub async fn resolve_pane(state: &AppState, pane_id: &str) -> Result<PaneInfo, Response> {
    if let Ok(val) = state
        .herdr
        .call("terminal.list", json!({}))
        .await
    {
        if let Some(terminals) = val.get("terminals").and_then(Value::as_array) {
            for term in terminals {
                let tid = term
                    .get("address")
                    .or_else(|| term.get("id"))
                    .or_else(|| term.get("pane_id"))
                    .and_then(Value::as_str)
                    .unwrap_or("");
                if tid == pane_id {
                    let cwd = term
                        .get("foreground")
                        .and_then(|f| f.get("cwd"))
                        .and_then(Value::as_str)
                        .or_else(|| term.get("cwd").and_then(Value::as_str))
                        .unwrap_or("")
                        .to_string();
                    let labels = term.get("labels").and_then(Value::as_object);
                    let agent = resolve_terminal_agent(term);
                    let label_selection =
                        crate::codex_binding::select_terminal_session_label(labels);
                    let agent_session = match label_selection {
                        crate::codex_binding::TerminalSessionLabel::Conflict => None,
                        selection => {
                            let label_value = match selection {
                                crate::codex_binding::TerminalSessionLabel::Value(v) => Some(v),
                                crate::codex_binding::TerminalSessionLabel::Absent
                                | crate::codex_binding::TerminalSessionLabel::Conflict => None,
                            };
                            term.get("agent_session")
                                .and_then(Value::as_str)
                                .filter(|s| !s.trim().is_empty())
                                .map(ToString::to_string)
                                .or(label_value)
                        }
                    };
                    let workspace_id = labels
                        .and_then(|l| l.get("herdr.space"))
                        .and_then(Value::as_str)
                        .or_else(|| term.get("workspace_id").and_then(Value::as_str))
                        .or_else(|| {
                            labels
                                .and_then(|l| l.get("herdr.workspace_id"))
                                .and_then(Value::as_str)
                        })
                        .map(ToString::to_string);
                    let pid = term
                        .get("pid")
                        .and_then(Value::as_u64)
                        .and_then(|v| u32::try_from(v).ok());
                    let argv = term
                        .get("argv")
                        .and_then(Value::as_array)
                        .map(|a| {
                            a.iter()
                                .filter_map(|v| v.as_str().map(ToString::to_string))
                                .collect()
                        })
                        .unwrap_or_default();
                    let fg = term.get("foreground").and_then(Value::as_object);
                    let foreground_pid = fg
                        .and_then(|f| f.get("pid"))
                        .and_then(Value::as_u64)
                        .and_then(|v| u32::try_from(v).ok());
                    let foreground_argv = fg
                        .and_then(|f| f.get("argv"))
                        .and_then(Value::as_array)
                        .map(|a| {
                            a.iter()
                                .filter_map(|v| v.as_str().map(ToString::to_string))
                                .collect()
                        })
                        .unwrap_or_default();
                    return Ok(PaneInfo {
                        pane_id: tid.to_string(),
                        cwd,
                        agent,
                        agent_session,
                        workspace_id,
                        pid,
                        argv,
                        foreground_pid,
                        foreground_argv,
                    });
                }
            }
        }
    }
    Err(api_error(
        StatusCode::NOT_FOUND,
        "pane_not_found",
        format!("pane not found: {pane_id}"),
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resolves_real_herdr_terminal_list_apps_for_claude_codex_agy_and_shell() {
        // Real herdr-core terminal.list shape (sanitized paths) matching live evidence:
        // status.app uses `claude-code`, `antigravity`, `codex`, or `null` for plain bash.
        let list_val = json!({
            "terminals": [
                {
                    "address": "t-shell",
                    "argv": ["/bin/bash"],
                    "cwd": "/workspace/proj",
                    "pid": 1637,
                    "status": null,
                    "foreground": { "pid": 1637, "name": "bash", "argv": ["/bin/bash"], "cwd": "/workspace/proj" },
                    "labels": { "ovis.workspace": "proj" }
                },
                {
                    "address": "t-claude",
                    "argv": ["/bin/bash"],
                    "cwd": "/workspace/proj",
                    "pid": 1650,
                    "status": { "app": "claude-code", "state": "working" },
                    "foreground": { "pid": 2001, "name": "claude", "argv": ["claude"], "cwd": "/workspace/proj" },
                    "labels": { "agent_panel.agent": "claude" }
                },
                {
                    "address": "t-codex",
                    "argv": ["/bin/bash"],
                    "cwd": "/workspace/proj",
                    "pid": 1651,
                    "status": { "app": "codex", "state": "done" },
                    "foreground": { "pid": 2002, "name": "codex", "argv": ["codex"], "cwd": "/workspace/proj" },
                    "labels": { "agent_panel.agent": "codex" }
                },
                {
                    "address": "t-agy",
                    "argv": ["/bin/bash"],
                    "cwd": "/workspace/proj",
                    "pid": 1652,
                    "status": { "app": "antigravity", "state": "done" },
                    "foreground": { "pid": 2003, "name": "agy", "argv": ["/usr/local/bin/agy"], "cwd": "/workspace/proj" },
                    "labels": { "agent_panel.agent": "antigravity" }
                },
                {
                    "address": "t-agy-fallback",
                    "argv": ["/bin/bash"],
                    "cwd": "/workspace/proj",
                    "pid": 1653,
                    "status": { "app": "antigravity", "state": "done" },
                    "foreground": { "pid": 1653, "name": "bash", "argv": ["/bin/bash"], "cwd": "/workspace/proj" },
                    "labels": { "agent_panel.agent": "antigravity" }
                }
            ]
        });

        let terms = list_val["terminals"].as_array().unwrap();
        assert_eq!(resolve_terminal_agent(&terms[0]), None);
        assert_eq!(resolve_terminal_agent(&terms[1]).as_deref(), Some("claude"));
        assert_eq!(resolve_terminal_agent(&terms[2]).as_deref(), Some("codex"));
        assert_eq!(resolve_terminal_agent(&terms[3]).as_deref(), Some("agy"));
        assert_eq!(resolve_terminal_agent(&terms[4]).as_deref(), Some("agy"));
    }
}
