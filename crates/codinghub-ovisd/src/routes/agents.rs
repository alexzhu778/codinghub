//! Group 1 Agents & Agent Commands endpoints.
//! - `GET /api/agents` — uses `ovis_agent_rules::agent_identity::RETAINED_ENGINES` + `ovis_workspace_readers::shell_agent::which_in_path` + `herdr` `agent.list`
//! - `GET /api/agent/commands` — uses `ovis_skills_scanner::pane_commands` + `ovis_grok_omp_acp_readers::commands::pane_commands`

use crate::routes::{api_error, blocking_error_response, json_utf8};
use crate::state::AppState;
use axum::extract::{Query, State};
use axum::http::StatusCode;
use axum::response::Response;
use ovis_agent_rules::agent_identity::RETAINED_ENGINES;
use ovis_git_pr_watch::directories::{expanded_directory, OwnShares, PathStyle};
use ovis_grok_omp_acp_readers::commands as grok_commands;
use ovis_grok_omp_acp_readers::skills::index::ProcessRoots as GrokProcessRoots;
use ovis_skills_scanner::{
    agent_source as skills_agent_source, pane_commands as skills_pane_commands,
    ProcessRoots as SkillsProcessRoots,
};
use ovis_workspace_readers::shell_agent::{shell_agent_executable, which_in_path};
use serde::Deserialize;
use serde_json::{json, Value};
use std::collections::{BTreeSet, HashMap, HashSet};
use std::path::Path;

fn agent_label(kind: &str) -> &str {
    match kind {
        "claude" => "Claude Code",
        "codex" => "Codex",
        "omp" => "Oh My Pi",
        "pi" => "pi",
        "gemini" => "Gemini CLI",
        "opencode" => "OpenCode",
        "copilot" => "GitHub Copilot",
        "kimi" => "Kimi",
        "grok" => "Grok",
        "agy" => "Antigravity",
        "devin" => "Devin",
        "muse" => "Muse",
        "zcode" => "Zcode",
        other => other,
    }
}

/// `GET /api/agents` — uses `RETAINED_ENGINES` + `ovis_workspace_readers::shell_agent` (herdr-core has no `agent.list` RPC).
pub async fn get_agents(State(state): State<AppState>) -> Response {
    match state
        .blocking
        .run(move || {
            let path_env = std::env::var("PATH").unwrap_or_default();
            let platform = if cfg!(target_os = "macos") {
                "darwin"
            } else if cfg!(target_os = "windows") {
                "win32"
            } else {
                "linux"
            };

            let all_kinds: BTreeSet<String> = RETAINED_ENGINES
                .iter()
                .map(|s| (*s).to_string())
                .collect();

            let mut agents: Vec<Value> = all_kinds
                .into_iter()
                .map(|kind| {
                    let installed = shell_agent_executable(&kind, platform, &path_env).is_some()
                        || which_in_path(&kind, platform, &path_env).is_some();
                    json!({
                        "kind": kind,
                        "label": agent_label(&kind),
                        "installed": installed,
                    })
                })
                .collect();

            agents.sort_by(|a, b| {
                let la = a.get("label").and_then(Value::as_str).unwrap_or("");
                let lb = b.get("label").and_then(Value::as_str).unwrap_or("");
                let ka = a.get("kind").and_then(Value::as_str).unwrap_or("");
                let kb = b.get("kind").and_then(Value::as_str).unwrap_or("");
                la.to_lowercase()
                    .cmp(&lb.to_lowercase())
                    .then_with(|| ka.cmp(kb))
            });
            agents
        })
        .await
    {
        Ok(agents) => json_utf8(StatusCode::OK, &json!({ "agents": agents })),
        Err(err) => blocking_error_response(err),
    }
}

#[derive(Debug, Deserialize)]
pub struct AgentCommandsQuery {
    pub agent: Option<String>,
    pub cwd: Option<String>,
}

/// `GET /api/agent/commands`
pub async fn get_agent_commands(
    State(state): State<AppState>,
    Query(query): Query<AgentCommandsQuery>,
) -> Response {
    let agent = query.agent.unwrap_or_default();
    if agent.trim().is_empty() {
        return api_error(
            StatusCode::BAD_REQUEST,
            "missing_agent",
            "agent query parameter is required",
        );
    }
    let cwd_raw = query.cwd.unwrap_or_default().trim().to_string();

    match state
        .blocking
        .run(move || -> Result<Value, (StatusCode, &'static str, String)> {
            let home = std::env::var("HOME").unwrap_or_else(|_| "/".to_string());
            let cwd_resolved = if cwd_raw.is_empty() {
                None
            } else {
                let proc_cwd = std::env::current_dir()
                    .map(|p| p.to_string_lossy().into_owned())
                    .unwrap_or_else(|_| home.clone());
                let shares = HashSet::new();
                match expanded_directory(
                    &cwd_raw,
                    OwnShares::Chosen,
                    PathStyle::Posix,
                    &home,
                    &proc_cwd,
                    &shares,
                ) {
                    Some(dir) => Some(dir),
                    None => {
                        return Err((
                            StatusCode::BAD_REQUEST,
                            "invalid_cwd",
                            "cwd must be an existing directory".to_string(),
                        ));
                    }
                }
            };

            let env_map: HashMap<String, String> = std::env::vars().collect();
            let commands_val = if skills_agent_source(&agent).is_some() {
                let cmds = skills_pane_commands(
                    Some(&agent),
                    cwd_resolved.as_deref(),
                    &home,
                    SkillsProcessRoots::default(),
                    None,
                    Some(env_map),
                );
                serde_json::to_value(cmds).unwrap_or_else(|_| json!([]))
            } else {
                let proc_roots = GrokProcessRoots::default();
                let cmds = grok_commands::pane_commands(
                    &agent,
                    cwd_resolved.as_deref().map(Path::new),
                    Path::new(&home),
                    &proc_roots,
                    None,
                    Some(env_map),
                )
                .unwrap_or_default();
                serde_json::to_value(cmds).unwrap_or_else(|_| json!([]))
            };

            Ok(json!({ "commands": commands_val }))
        })
        .await
    {
        Ok(Ok(body)) => json_utf8(StatusCode::OK, &body),
        Ok(Err((status, code, msg))) => api_error(status, code, msg),
        Err(err) => blocking_error_response(err),
    }
}
