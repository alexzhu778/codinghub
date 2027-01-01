//! Group 1 Pane read-only endpoints wired to real `ovis_*` crates:
//! - `GET /api/pane/commands` (`ovis_skills_scanner::pane_commands` + `ovis_grok_omp_acp_readers::commands::pane_commands`)
//! - `GET /api/pane/files` (`ovis_workspace_readers::files::pane_files`)
//! - `GET /api/pane/docs` (`ovis_workspace_readers::files::pane_documents`)
//! - `GET /api/pane/artifacts` (`ovis_claude_history_artifacts::claude_artifacts::ClaudeArtifactsStore` + `ovis_claude_store::paths::directory_key`)
//! - `GET /api/pane/plan` (`ovis_workspace_readers::session_plan_reader::read_plan` + `ovis_claude_history_artifacts::claude_plan::claude_plan_file`)
//! - `GET /api/pane/background-agent` (`ovis_acp_tasks::background_agent::handle_background_agent_request`)

use crate::adapter_bridge::call_adapter;
use crate::routes::{api_error, blocking_error_response, json_utf8, resolve_pane, PaneInfo};
use crate::state::AppState;
use axum::body::Bytes;
use axum::extract::{Query, State};
use axum::http::StatusCode;
use axum::response::Response;
use chrono::{SecondsFormat, Utc};
use ovis_acp_tasks::background_agent::{
    handle_background_agent_request, BackgroundAgentDeps, BackgroundAgentRequest,
    BackgroundAgentResponseBody, PaneLookupError,
};
use ovis_claude_store::cli::{claude_attach_args, is_claude_process};
use ovis_claude_store::paths::{claude_project_dir, is_session_id};
use ovis_claude_store::types::ProcessCandidate;
use ovis_claude_subagents::{AgentSessionRef, HerdrPane, PaneSessionInfo};
use ovis_grok_omp_acp_readers::commands as grok_commands;
use ovis_grok_omp_acp_readers::skills::index::ProcessRoots as GrokProcessRoots;
use ovis_skills_scanner::{
    agent_source as skills_agent_source, pane_commands as skills_pane_commands,
    ProcessRoots as SkillsProcessRoots,
};
use ovis_workspace_readers::files::{pane_documents, pane_files};
use ovis_workspace_readers::session_plan_reader::{read_plan, PlanBudget, PlanSource};
use serde::Deserialize;
use serde_json::{json, Value};
use std::collections::HashMap;
use std::path::{Path, PathBuf};

fn read_proc_cmdline(pid: u32) -> Option<Vec<String>> {
    let bytes = std::fs::read(format!("/proc/{pid}/cmdline")).ok()?;
    let parts: Vec<String> = bytes
        .split(|&b| b == 0)
        .filter(|s| !s.is_empty())
        .map(|s| String::from_utf8_lossy(s).into_owned())
        .collect();
    if parts.is_empty() {
        None
    } else {
        Some(parts)
    }
}

fn live_process_argv(pane: &PaneInfo) -> Option<Vec<String>> {
    // Prefer verifying the actual OS process cmdline via /proc/<pid>/cmdline when a PID is reported,
    // so a pane running an unrelated process (e.g. node/sleep) cannot spoof an agent session.
    if let Some(pid) = pane.foreground_pid.or(pane.pid) {
        return read_proc_cmdline(pid);
    }
    if !pane.foreground_argv.is_empty() {
        return Some(pane.foreground_argv.clone());
    }
    if !pane.argv.is_empty() {
        return Some(pane.argv.clone());
    }
    None
}

fn is_codex_argv(argv: &[String]) -> bool {
    let Some(arg0) = argv.first() else {
        return false;
    };
    let base = Path::new(arg0)
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or(arg0);
    // Strict Codex binary check (matches Ovis: codex is a native binary, never a node script).
    base.eq_ignore_ascii_case("codex")
}

fn codex_resume_session_from_argv(argv: &[String]) -> Option<String> {
    for i in 0..argv.len() {
        let arg = argv[i].as_str();
        if arg == "resume" || arg == "--resume" || arg == "--session" {
            if let Some(sid) = argv.get(i + 1) {
                let trimmed = sid.trim();
                if !trimmed.starts_with('-') && !trimmed.is_empty() {
                    return Some(trimmed.to_string());
                }
            }
        }
        for prefix in ["--resume=", "--session="] {
            if let Some(rest) = arg.strip_prefix(prefix) {
                let trimmed = rest.trim();
                if !trimmed.is_empty() {
                    return Some(trimmed.to_string());
                }
            }
        }
    }
    None
}

fn read_proc_start_ticks(pid: u32) -> Option<String> {
    let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    let after_comm = stat.rsplit_once(") ")?.1;
    let fields: Vec<&str> = after_comm.split(' ').collect();
    let ticks = *fields.get(19)?;
    if !ticks.is_empty() && ticks.bytes().all(|b| b.is_ascii_digit()) {
        Some(ticks.to_string())
    } else {
        None
    }
}

fn read_claude_pid_session(config_dir: &Path, pid: u32) -> Option<String> {
    let path = config_dir.join("sessions").join(format!("{pid}.json"));
    let text = std::fs::read_to_string(path).ok()?;
    let record: Value = serde_json::from_str(&text).ok()?;
    if record.get("pid").and_then(Value::as_u64) != Some(pid as u64) {
        return None;
    }
    if record.get("kind").and_then(Value::as_str) != Some("interactive") {
        return None;
    }
    let sid = record.get("sessionId").and_then(Value::as_str)?;
    if !is_session_id(sid) {
        return None;
    }
    let proc_start = record.get("procStart").and_then(Value::as_str)?;
    if read_proc_start_ticks(pid).as_deref() != Some(proc_start) {
        return None;
    }
    Some(sid.to_string())
}

fn resolve_claude_session_file(pane: &PaneInfo) -> Option<PathBuf> {
    if pane.agent.as_deref() != Some("claude") {
        return None;
    }
    // Strict process ownership verification (matches Ovis claude-store.ts):
    // Refuse if no live Claude process matches this pane's PID/argv.
    let argv = live_process_argv(pane)?;
    let arg0_name = argv
        .first()
        .and_then(|s| Path::new(s).file_name())
        .and_then(|s| s.to_str())
        .map(ToString::to_string);
    let candidate = ProcessCandidate {
        name: arg0_name,
        argv0: argv.first().cloned(),
        argv: Some(argv.clone()),
    };
    if !is_claude_process(&candidate) {
        return None;
    }

    let home = std::env::var("HOME").unwrap_or_default();
    let env_map: std::collections::HashMap<String, String> = std::env::vars().collect();
    let config_dir = PathBuf::from(
        ovis_claude_store::paths::default_claude_config_dir_with_env(&home, &env_map),
    );

    // Session ID must come from explicit attach args, verified PID session record (`sessions/<pid>.json` with matching /proc/<pid>/stat procStart), or bound `agent_session`.
    // Never fall back to an arbitrary most-recent JSONL file in the directory (prevents cross-pane session leakage).
    let pid = pane.foreground_pid.or(pane.pid);
    let sid = claude_attach_args(Some(&argv))
        .map(|a| a.r#ref)
        .or_else(|| pid.and_then(|p| read_claude_pid_session(&config_dir, p)))
        .or_else(|| pane.agent_session.clone())?;
    if !is_session_id(&sid) {
        return None;
    }

    let session_path = config_dir
        .join("projects")
        .join(claude_project_dir(&pane.cwd))
        .join(format!("{sid}.jsonl"));
    if session_path.is_file() {
        Some(session_path)
    } else {
        None
    }
}

fn codex_home_from_proc_environ(pid: u32) -> Option<String> {
    // Whitelisted directory variable only: never read or log other process environment entries.
    let bytes = std::fs::read(format!("/proc/{pid}/environ")).ok()?;
    bytes
        .split(|&b| b == 0)
        .filter_map(|entry| std::str::from_utf8(entry).ok())
        .find_map(|entry| entry.strip_prefix("CODEX_HOME="))
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(ToString::to_string)
}

fn resolve_codex_rollout_file(pane: &PaneInfo) -> Option<PathBuf> {
    if pane.agent.as_deref() != Some("codex") {
        return None;
    }
    // Strict process ownership verification: refuse if live process is not codex.
    let argv = live_process_argv(pane)?;
    if !is_codex_argv(&argv) {
        return None;
    }

    // The pane's bound session label is authoritative; `codex resume <id>` / `--session` argv is
    // only the fallback. Never guess an arbitrary latest file, and never fall back to argv when
    // the label's rollout file is missing (fail-closed).
    let pane_sid = pane
        .agent_session
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToString::to_string);
    let sid = pane_sid.or_else(|| codex_resume_session_from_argv(&argv))?;

    let mut codex_homes: Vec<PathBuf> = Vec::new();
    for pid in [pane.foreground_pid, pane.pid].into_iter().flatten() {
        if let Some(child_ch) = codex_home_from_proc_environ(pid) {
            let path = PathBuf::from(child_ch);
            if !codex_homes.contains(&path) {
                codex_homes.push(path);
            }
        }
    }
    let env_codex = std::env::var("CODEX_HOME").ok();
    let home = std::env::var("HOME").ok().map(PathBuf::from);
    let default_home = ovis_codex_rollout_parser::paths::default_codex_home_with(
        env_codex.as_deref(),
        home.as_deref(),
    );
    if !codex_homes.contains(&default_home) {
        codex_homes.push(default_home);
    }

    for codex_home in &codex_homes {
        if let Some(found) =
            crate::conv_runtime::find_codex_rollout_for_session(&codex_home.join("sessions"), &sid)
        {
            return Some(found);
        }
    }
    None
}

#[derive(Debug, Deserialize)]
pub struct PaneIdQuery {
    pub pane_id: Option<String>,
}

#[derive(Debug, Deserialize)]
pub struct PaneFilesQuery {
    pub pane_id: Option<String>,
    pub q: Option<String>,
    pub limit: Option<String>,
}

/// `GET /api/pane/commands`
pub async fn get_pane_commands(
    State(state): State<AppState>,
    Query(query): Query<PaneIdQuery>,
) -> Response {
    let pane_id = query.pane_id.unwrap_or_default();
    if pane_id.is_empty() {
        return api_error(
            StatusCode::BAD_REQUEST,
            "missing_pane_id",
            "pane_id query parameter is required",
        );
    }
    let pane = match resolve_pane(&state, &pane_id).await {
        Ok(p) => p,
        Err(resp) => return resp,
    };

    match state
        .blocking
        .run(move || {
            let home = std::env::var("HOME").unwrap_or_else(|_| "/".to_string());
            let env_map: HashMap<String, String> = std::env::vars().collect();
            let agent = pane.agent.as_deref();
            let cwd_opt = if pane.cwd.is_empty() {
                None
            } else {
                Some(pane.cwd.as_str())
            };

            let commands_val = match agent {
                Some(a) if skills_agent_source(a).is_some() => {
                    let cmds = skills_pane_commands(
                        Some(a),
                        cwd_opt,
                        &home,
                        SkillsProcessRoots::default(),
                        None,
                        Some(env_map),
                    );
                    serde_json::to_value(cmds).unwrap_or_else(|_| json!([]))
                }
                Some(a) => {
                    let proc_roots = GrokProcessRoots::default();
                    let cmds = grok_commands::pane_commands(
                        a,
                        cwd_opt.map(Path::new),
                        Path::new(&home),
                        &proc_roots,
                        None,
                        Some(env_map),
                    )
                    .unwrap_or_default();
                    serde_json::to_value(cmds).unwrap_or_else(|_| json!([]))
                }
                None => json!([]),
            };
            json!({ "commands": commands_val })
        })
        .await
    {
        Ok(body) => json_utf8(StatusCode::OK, &body),
        Err(err) => blocking_error_response(err),
    }
}

/// `GET /api/pane/files`
pub async fn get_pane_files(
    State(state): State<AppState>,
    Query(query): Query<PaneFilesQuery>,
) -> Response {
    let pane_id = query.pane_id.unwrap_or_default();
    if pane_id.is_empty() {
        return api_error(
            StatusCode::BAD_REQUEST,
            "missing_pane_id",
            "pane_id query parameter is required",
        );
    }

    let limit: i64 = match query.limit {
        None => 20,
        Some(ref raw) => match raw.parse::<i64>() {
            Ok(n) if n >= 1 => n.min(100),
            _ => {
                return api_error(
                    StatusCode::BAD_REQUEST,
                    "invalid_limit",
                    "limit must be a positive integer",
                );
            }
        },
    };

    let pane = match resolve_pane(&state, &pane_id).await {
        Ok(p) => p,
        Err(resp) => return resp,
    };
    let q = query.q.unwrap_or_default();

    match state
        .blocking
        .run(move || pane_files(Path::new(&pane.cwd), &q, limit))
        .await
    {
        Ok(files) => json_utf8(StatusCode::OK, &json!({ "files": files })),
        Err(err) => blocking_error_response(err),
    }
}

/// `GET /api/pane/docs`
pub async fn get_pane_docs(
    State(state): State<AppState>,
    Query(query): Query<PaneIdQuery>,
) -> Response {
    let pane_id = query.pane_id.unwrap_or_default();
    if pane_id.is_empty() {
        return api_error(
            StatusCode::BAD_REQUEST,
            "missing_pane_id",
            "pane_id query parameter is required",
        );
    }
    let pane = match resolve_pane(&state, &pane_id).await {
        Ok(p) => p,
        Err(resp) => return resp,
    };

    match state
        .blocking
        .run(move || pane_documents(Path::new(&pane.cwd)))
        .await
    {
        Ok(docs) => json_utf8(StatusCode::OK, &docs),
        Err(err) => blocking_error_response(err),
    }
}

/// `GET /api/pane/artifacts`
pub async fn get_pane_artifacts(
    State(state): State<AppState>,
    Query(query): Query<PaneIdQuery>,
) -> Response {
    let pane_id = query.pane_id.unwrap_or_default();
    if pane_id.is_empty() {
        return api_error(
            StatusCode::BAD_REQUEST,
            "missing_pane_id",
            "pane_id query parameter is required",
        );
    }
    let pane_opt = resolve_pane(&state, &pane_id).await.ok();
    let artifacts_store = state.claude_artifacts.clone();

    match state
        .blocking
        .run(move || {
            let Some(pane) = pane_opt else {
                return Vec::new();
            };
            let Some(session_file) = resolve_claude_session_file(&pane) else {
                return Vec::new();
            };
            let mut store = artifacts_store
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            store.claude_artifacts(&session_file)
        })
        .await
    {
        Ok(artifacts) => json_utf8(StatusCode::OK, &json!({ "artifacts": artifacts })),
        Err(err) => blocking_error_response(err),
    }
}

/// `GET /api/pane/plan`
pub async fn get_pane_plan(
    State(state): State<AppState>,
    Query(query): Query<PaneIdQuery>,
) -> Response {
    let pane_id = query.pane_id.unwrap_or_default();
    if pane_id.is_empty() {
        return api_error(
            StatusCode::BAD_REQUEST,
            "missing_pane_id",
            "pane_id query parameter is required",
        );
    }
    let pane_opt = resolve_pane(&state, &pane_id).await.ok();

    match state
        .blocking
        .run(move || {
            let steps = pane_opt.and_then(|pane| {
                let mut budget = PlanBudget::default();
                match pane.agent.as_deref() {
                    Some("claude") => {
                        let path = resolve_claude_session_file(&pane)?;
                        read_plan(PlanSource::ClaudeTranscript, &path, &mut budget)
                    }
                    Some("codex") => {
                        let path = resolve_codex_rollout_file(&pane)?;
                        read_plan(PlanSource::CodexTranscript, &path, &mut budget)
                    }
                    _ => None,
                }
            });
            let server_time = Utc::now().to_rfc3339_opts(SecondsFormat::Millis, true);
            json!({
                "plan": steps.map(|s| json!({ "steps": s })),
                "server_time": server_time,
            })
        })
        .await
    {
        Ok(body) => json_utf8(StatusCode::OK, &body),
        Err(err) => blocking_error_response(err),
    }
}

#[derive(Debug, Deserialize)]
pub struct BackgroundAgentQuery {
    pub pane_id: Option<String>,
    pub agent_id: Option<String>,
}

struct LiveBackgroundAgentDeps {
    pane: Option<PaneInfo>,
    claude_session: Option<PaneSessionInfo>,
}

impl BackgroundAgentDeps for LiveBackgroundAgentDeps {
    fn pane_get(&mut self, pane_id: &str) -> Result<HerdrPane, PaneLookupError> {
        let Some(ref pane) = self.pane else {
            return Err(PaneLookupError::not_found(pane_id));
        };
        if pane.pane_id != pane_id {
            return Err(PaneLookupError::not_found(pane_id));
        }
        Ok(HerdrPane {
            pane_id: pane.pane_id.clone(),
            agent: pane.agent.clone(),
            cwd: Some(pane.cwd.clone()),
            agent_session: pane
                .agent_session
                .as_ref()
                .map(|v| AgentSessionRef { value: v.clone() }),
        })
    }

    fn ensure_claude(&mut self, _pane: &HerdrPane) {
        if self.claude_session.is_none() {
            if let Some(ref pane) = self.pane {
                if let Some(path) = resolve_claude_session_file(pane) {
                    self.claude_session = Some(PaneSessionInfo {
                        path: path.to_string_lossy().into_owned(),
                        live: true,
                        started_at: None,
                        read: 0,
                    });
                }
            }
        }
    }

    fn claude_session_of(&self, pane_id: &str) -> Option<PaneSessionInfo> {
        if self.pane.as_ref().map(|p| p.pane_id.as_str()) == Some(pane_id) {
            self.claude_session.clone()
        } else {
            None
        }
    }

    fn now_ms(&self) -> i64 {
        Utc::now().timestamp_millis()
    }
}

/// `GET /api/pane/background-agent`
pub async fn get_pane_background_agent(
    State(state): State<AppState>,
    Query(query): Query<BackgroundAgentQuery>,
) -> Response {
    let pane_id = query.pane_id.unwrap_or_default();
    let agent_id = query.agent_id.unwrap_or_default();
    let pane_opt = if pane_id.is_empty() {
        None
    } else {
        resolve_pane(&state, &pane_id).await.ok()
    };

    match state
        .blocking
        .run(move || {
            let req = BackgroundAgentRequest::get(pane_id, agent_id);
            let mut deps = LiveBackgroundAgentDeps {
                pane: pane_opt,
                claude_session: None,
            };
            handle_background_agent_request(&req, &mut deps)
        })
        .await
    {
        Ok(resp) => {
            let status = StatusCode::from_u16(resp.status).unwrap_or(StatusCode::OK);
            let body: Value = match resp.body {
                BackgroundAgentResponseBody::Detail(detail) => {
                    serde_json::to_value(detail).unwrap_or_else(|_| json!({}))
                }
                BackgroundAgentResponseBody::Error(err) => {
                    serde_json::to_value(err).unwrap_or_else(|_| json!({}))
                }
            };
            json_utf8(status, &body)
        }
        Err(err) => blocking_error_response(err),
    }
}

fn parse_pane_json(body: &[u8]) -> Result<serde_json::Map<String, Value>, Response> {
    let val: Value = serde_json::from_slice(body).map_err(|_| {
        api_error(
            StatusCode::BAD_REQUEST,
            "invalid_json",
            "request body must be JSON",
        )
    })?;
    match val {
        Value::Object(m) => Ok(m),
        _ => Err(api_error(
            StatusCode::BAD_REQUEST,
            "invalid_body",
            "request body must be a JSON object",
        )),
    }
}

async fn pane_adapter_call(
    state: &AppState,
    method: &str,
    params: serde_json::Map<String, Value>,
) -> Response {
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

#[derive(Debug, Deserialize)]
pub struct PaneReadQuery {
    pub pane_id: Option<String>,
    pub lines: Option<String>,
    pub source: Option<String>,
    pub format: Option<String>,
}

/// `GET /api/pane/read` — via `ovis_herdr_adapter_core` (`pane.read` -> `terminal.read`).
pub async fn get_pane_read(
    State(state): State<AppState>,
    Query(query): Query<PaneReadQuery>,
) -> Response {
    let pane_id = query.pane_id.unwrap_or_default();
    if pane_id.is_empty() {
        return api_error(
            StatusCode::BAD_REQUEST,
            "missing_pane_id",
            "pane_id query parameter is required",
        );
    }
    let mut params = serde_json::Map::new();
    params.insert("pane_id".to_string(), Value::String(pane_id));
    if let Some(ref raw) = query.lines {
        if !raw.bytes().all(|b| b.is_ascii_digit()) || raw.parse::<u32>().is_err() {
            return api_error(
                StatusCode::BAD_REQUEST,
                "invalid_lines",
                "lines must be an integer from 0 to 4294967295 in decimal digits",
            );
        }
        if let Ok(n) = raw.parse::<u32>() {
            params.insert("lines".to_string(), json!(n));
        }
    }
    let source = query.source.unwrap_or_else(|| "visible".to_string());
    if !matches!(source.as_str(), "visible" | "scrollback" | "recent" | "recent_unwrapped") {
        return api_error(
            StatusCode::BAD_REQUEST,
            "invalid_source",
            "source must be one of visible, scrollback, recent, recent_unwrapped",
        );
    }
    let format = query.format.unwrap_or_else(|| "text".to_string());
    if !matches!(format.as_str(), "text" | "ansi") {
        return api_error(
            StatusCode::BAD_REQUEST,
            "invalid_format",
            "format must be one of text, ansi",
        );
    }
    params.insert("source".to_string(), Value::String(source));
    params.insert("format".to_string(), Value::String(format));
    match call_adapter(&state, "pane.read", params).await {
        Ok(val) => {
            if val.get("read").is_some() {
                json_utf8(StatusCode::OK, &val)
            } else {
                json_utf8(StatusCode::OK, &json!({ "read": val }))
            }
        }
        Err(resp) => resp,
    }
}

const MAX_FIND_MATCHES: usize = 1024;

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
struct PaneTextPoint {
    row: usize,
    col: usize,
}

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
struct PaneFindMatch {
    start: PaneTextPoint,
    end: PaneTextPoint,
}

/// Lightweight terminal cell display width (0 for combining/zero-width/control, 2 for CJK/fullwidth/emoji, 1 otherwise).
fn char_display_width(ch: char) -> usize {
    let cp = ch as u32;
    // Control chars and zero-width combining/format characters
    if cp < 0x20
        || (0x7F..=0x9F).contains(&cp)
        || (0x0300..=0x036F).contains(&cp)
        || (0x1AB0..=0x1AFF).contains(&cp)
        || (0x1DC0..=0x1DFF).contains(&cp)
        || (0x200B..=0x200F).contains(&cp)
        || (0x202A..=0x202E).contains(&cp)
        || (0x2060..=0x206F).contains(&cp)
        || (0x20D0..=0x20FF).contains(&cp)
        || (0xFE00..=0xFE0F).contains(&cp)
        || (0xFE20..=0xFE2F).contains(&cp)
        || cp == 0xFEFF
        || (0xE0100..=0xE01EF).contains(&cp)
    {
        return 0;
    }
    // East Asian Wide / Fullwidth + Emoji blocks
    if (0x1100..=0x115F).contains(&cp)
        || cp == 0x231A
        || cp == 0x231B
        || (0x2329..=0x232A).contains(&cp)
        || (0x23E9..=0x23F3).contains(&cp)
        || (0x23F8..=0x23FA).contains(&cp)
        || (0x25FD..=0x25FE).contains(&cp)
        || (0x2600..=0x27BF).contains(&cp)
        || cp == 0x2B50
        || cp == 0x2B55
        || ((0x2E80..=0xA4CF).contains(&cp) && cp != 0x303F)
        || (0xAC00..=0xD7A3).contains(&cp)
        || (0xF900..=0xFAFF).contains(&cp)
        || (0xFE10..=0xFE19).contains(&cp)
        || (0xFE30..=0xFE6F).contains(&cp)
        || (0xFF00..=0xFF60).contains(&cp)
        || (0xFFE0..=0xFFE6).contains(&cp)
        || (0x1F300..=0x1FAFF).contains(&cp)
        || (0x20000..=0x3FFFD).contains(&cp)
    {
        return 2;
    }
    1
}

#[cfg(test)]
fn str_display_width(s: &str) -> usize {
    s.chars().map(char_display_width).sum()
}

/// Deterministic JS-safe 53-bit revision derived from `(herdr_revision, screen_text)` so any
/// terminal content change reliably advances `content_revision`.
fn compute_content_revision(herdr_revision: u64, text: &str) -> u64 {
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    for b in herdr_revision.to_le_bytes() {
        h ^= u64::from(b);
        h = h.wrapping_mul(0x0000_0100_0000_01b3);
    }
    for b in text.as_bytes() {
        h ^= u64::from(*b);
        h = h.wrapping_mul(0x0000_0100_0000_01b3);
    }
    h & ((1u64 << 53) - 1)
}

fn build_pane_scroll_info(text: &str, viewport_rows_hint: Option<usize>) -> Value {
    let total_lines = text.split('\n').count().max(1);
    let viewport_rows = viewport_rows_hint
        .filter(|&r| r > 0)
        .unwrap_or(total_lines)
        .max(1);
    let max_offset_from_bottom = total_lines.saturating_sub(viewport_rows);
    json!({
        "offset_from_bottom": 0,
        "max_offset_from_bottom": max_offset_from_bottom,
        "viewport_rows": viewport_rows,
    })
}

fn find_matches_in_text(text: &str, query: &str) -> Vec<PaneFindMatch> {
    let q_lower = query.to_lowercase();
    if q_lower.is_empty() {
        return Vec::new();
    }
    let mut matches = Vec::new();
    for (row, line) in text.split('\n').enumerate() {
        // Walk original line characters so column widths are computed on the original Unicode chars.
        let chars: Vec<(usize, usize, char)> = {
            let mut col = 0usize;
            let mut out = Vec::new();
            for (byte_idx, ch) in line.char_indices() {
                let w = char_display_width(ch);
                out.push((byte_idx, col, ch));
                col += w;
            }
            out
        };
        if chars.is_empty() {
            continue;
        }
        // Build lowercase string + map from lowercase byte offset -> char index in `chars`.
        let mut lower_line = String::with_capacity(line.len());
        let mut lower_byte_to_char_idx: Vec<usize> = Vec::with_capacity(line.len() + 1);
        for (idx, (_, _, ch)) in chars.iter().enumerate() {
            for lc in ch.to_lowercase() {
                let len = lc.len_utf8();
                lower_line.push(lc);
                for _ in 0..len {
                    lower_byte_to_char_idx.push(idx);
                }
            }
        }
        lower_byte_to_char_idx.push(chars.len());

        let mut search_from = 0usize;
        while search_from < lower_line.len() {
            let Some(rel_idx) = lower_line[search_from..].find(&q_lower) else {
                break;
            };
            let byte_start = search_from + rel_idx;
            let byte_end = byte_start + q_lower.len();
            let start_ci = lower_byte_to_char_idx[byte_start];
            let end_ci = lower_byte_to_char_idx[byte_end.min(lower_line.len())];
            if start_ci < chars.len() && end_ci > start_ci {
                let col_start = chars[start_ci].1;
                let matched_width: usize = chars[start_ci..end_ci]
                    .iter()
                    .map(|(_, _, c)| char_display_width(*c))
                    .sum();
                let col_end = col_start + matched_width.saturating_sub(1);
                matches.push(PaneFindMatch {
                    start: PaneTextPoint {
                        row,
                        col: col_start,
                    },
                    end: PaneTextPoint { row, col: col_end },
                });
            }
            let step = lower_line[byte_start..]
                .chars()
                .next()
                .map(char::len_utf8)
                .unwrap_or(1);
            search_from = byte_start + step;
        }
    }
    matches
}

fn cap_find_matches_window(
    matches: &[PaneFindMatch],
    selected_idx: Option<usize>,
) -> Vec<PaneFindMatch> {
    if matches.len() <= MAX_FIND_MATCHES {
        return matches.to_vec();
    }
    let center = selected_idx.unwrap_or(0);
    let half = MAX_FIND_MATCHES / 2;
    let start = center
        .saturating_sub(half)
        .min(matches.len() - MAX_FIND_MATCHES);
    matches[start..start + MAX_FIND_MATCHES].to_vec()
}

fn slice_selection_by_display_cols(
    text: &str,
    start: (usize, usize),
    end: (usize, usize),
) -> String {
    let lines: Vec<&str> = text.split('\n').collect();
    if lines.is_empty() {
        return String::new();
    }
    let (a, b) = if start <= end {
        (start, end)
    } else {
        (end, start)
    };
    let mut out = Vec::new();
    for row in a.0..=b.0.min(lines.len().saturating_sub(1)) {
        let mut line_out = String::new();
        let mut col = 0usize;
        for ch in lines[row].chars() {
            let w = char_display_width(ch);
            let ch_start = col;
            let ch_end = if w == 0 { col } else { col + w - 1 };
            let in_range = if a.0 == b.0 {
                ch_end >= a.1 && ch_start <= b.1
            } else if row == a.0 {
                ch_end >= a.1
            } else if row == b.0 {
                ch_start <= b.1
            } else {
                true
            };
            if in_range {
                line_out.push(ch);
            }
            col += w;
        }
        out.push(line_out);
    }
    out.join("\n")
}

fn select_find_match_index(
    matches: &[PaneFindMatch],
    direction: &str,
    previous: Option<&PaneFindMatch>,
) -> Option<usize> {
    if matches.is_empty() {
        return None;
    }
    if let Some(prev) = previous {
        let prev_key = (prev.start.row, prev.start.col);
        if direction == "forward" {
            if let Some(idx) = matches
                .iter()
                .position(|m| (m.start.row, m.start.col) > prev_key)
            {
                return Some(idx);
            }
            return Some(0);
        } else {
            if let Some(idx) = matches
                .iter()
                .rposition(|m| (m.start.row, m.start.col) < prev_key)
            {
                return Some(idx);
            }
            return Some(matches.len() - 1);
        }
    }
    if direction == "backward" {
        Some(matches.len() - 1)
    } else {
        Some(0)
    }
}

/// `POST /api/pane/find` — searches terminal scrollback/visible text via `herdr-core` `terminal.read`
/// using terminal cell display widths, caps the returned match window at 1024, tracks content-derived
/// `content_revision` (returning 409 `stale_content` on mismatch with `previous`), and returns a valid
/// `PaneScrollInfo` (`validScroll`) for viewport highlight rendering.
pub async fn post_pane_find(State(state): State<AppState>, body: Bytes) -> Response {
    let obj = match parse_pane_json(&body) {
        Ok(o) => o,
        Err(resp) => return resp,
    };
    let pane_id = obj
        .get("pane_id")
        .and_then(Value::as_str)
        .map(str::trim)
        .unwrap_or("");
    if pane_id.is_empty() {
        return api_error(
            StatusCode::BAD_REQUEST,
            "missing_pane_id",
            "pane_id is required",
        );
    }
    let query = obj.get("query").and_then(Value::as_str).unwrap_or("");
    if query.is_empty() || query.chars().count() > 1024 {
        return api_error(
            StatusCode::BAD_REQUEST,
            "invalid_query",
            "query must contain 1 to 1024 characters",
        );
    }
    let direction = obj
        .get("direction")
        .and_then(Value::as_str)
        .unwrap_or("");
    if direction != "forward" && direction != "backward" {
        return api_error(
            StatusCode::BAD_REQUEST,
            "invalid_direction",
            "direction must be forward or backward",
        );
    }
    if let Some(jump) = obj.get("jump") {
        if !jump.is_boolean() {
            return api_error(
                StatusCode::BAD_REQUEST,
                "invalid_jump",
                "jump must be a boolean",
            );
        }
    }
    let req_revision = obj.get("content_revision").and_then(Value::as_u64);
    let previous: Option<PaneFindMatch> = match obj.get("previous") {
        None | Some(Value::Null) => None,
        Some(v) => match serde_json::from_value::<PaneFindMatch>(v.clone()) {
            Ok(m) => Some(m),
            Err(_) => {
                return api_error(
                    StatusCode::BAD_REQUEST,
                    "invalid_previous",
                    "previous requires valid start and end points",
                );
            }
        },
    };

    let read_res = match state
        .herdr
        .call(
            "terminal.read",
            json!({ "terminal": pane_id, "lines": 2000 }),
        )
        .await
    {
        Ok(v) => v,
        Err(err) => {
            let msg = err.to_string();
            let status = if msg.to_ascii_lowercase().contains("not found") {
                StatusCode::NOT_FOUND
            } else {
                StatusCode::BAD_GATEWAY
            };
            return api_error(status, "pane_not_found", msg);
        }
    };
    let text = read_res
        .get("text")
        .and_then(Value::as_str)
        .or_else(|| read_res.get("content").and_then(Value::as_str))
        .unwrap_or("");
    let herdr_rev = read_res
        .get("revision")
        .and_then(Value::as_u64)
        .unwrap_or(0);
    let content_revision = compute_content_revision(herdr_rev, text);

    if previous.is_some() && req_revision.is_some_and(|r| r != content_revision) {
        return api_error(
            StatusCode::CONFLICT,
            "stale_content",
            "Pane changed. Search again.",
        );
    }

    let viewport_rows_hint = state
        .herdr
        .call("terminal.get", json!({ "terminal": pane_id }))
        .await
        .ok()
        .and_then(|v| v.get("rows").and_then(Value::as_u64))
        .and_then(|r| usize::try_from(r).ok());
    let scroll = build_pane_scroll_info(text, viewport_rows_hint);

    let all_matches = find_matches_in_text(text, query);
    let selected_idx = select_find_match_index(&all_matches, direction, previous.as_ref());
    let current_match = selected_idx.and_then(|i| all_matches.get(i).cloned());
    let current = selected_idx.map(|i| i + 1);
    let windowed_matches = cap_find_matches_window(&all_matches, selected_idx);

    json_utf8(
        StatusCode::OK,
        &json!({
            "total": all_matches.len(),
            "current": current,
            "match": current_match,
            "matches": windowed_matches,
            "content_revision": content_revision,
            "scroll": scroll,
        }),
    )
}

/// `GET /api/pane/scroll` — matches upstream Ovis `server/pane-routes.ts:243-246`:
/// `herdr-core` keeps no server-side viewport to scroll (the browser xterm.js keeps the history),
/// and the viewer polls this endpoint every 250 ms while output flows. Calling `terminal.read`
/// with `lines > 0` here would force `herdr-core` to synthetically scroll alternate-screen TUIs
/// (e.g. Codex) and repaint every viewer (#3128), freezing input for ~2 s per poll.
pub async fn get_pane_scroll(
    State(_state): State<AppState>,
    Query(query): Query<PaneIdQuery>,
) -> Response {
    let Some(_pane_id) = query.pane_id.as_deref().map(str::trim).filter(|s| !s.is_empty()) else {
        return api_error(
            StatusCode::BAD_REQUEST,
            "missing_pane_id",
            "pane_id query parameter is required",
        );
    };
    crate::routes::json_utf8(StatusCode::OK, &json!({ "scroll": Value::Null }))
}

/// `POST /api/pane/scroll` — via `ovis_herdr_adapter_core` (returns 501 `unsupported` on herdr-core).
pub async fn post_pane_scroll(State(state): State<AppState>, body: Bytes) -> Response {
    let obj = match parse_pane_json(&body) {
        Ok(o) => o,
        Err(resp) => return resp,
    };
    pane_adapter_call(&state, "pane.scroll", obj).await
}

#[derive(Debug, Deserialize)]
pub struct PaneSelectionQuery {
    pub pane_id: Option<String>,
    pub anchor_row: Option<usize>,
    pub anchor_col: Option<usize>,
    pub cursor_row: Option<usize>,
    pub cursor_col: Option<usize>,
}

/// `GET /api/pane/selection` — slices scrollback text from `herdr-core` `terminal.read` between
/// `(anchor_row, anchor_col)` and `(cursor_row, cursor_col)` inclusive.
pub async fn get_pane_selection(
    State(state): State<AppState>,
    Query(query): Query<PaneSelectionQuery>,
) -> Response {
    let pane_id = query.pane_id.unwrap_or_default();
    if pane_id.trim().is_empty() {
        return api_error(
            StatusCode::BAD_REQUEST,
            "missing_pane_id",
            "pane_id query parameter is required",
        );
    }
    let read_res = match state
        .herdr
        .call(
            "terminal.read",
            json!({ "terminal": pane_id, "lines": 2000 }),
        )
        .await
    {
        Ok(v) => v,
        Err(err) => return api_error(StatusCode::NOT_FOUND, "pane_not_found", err.to_string()),
    };
    let text = read_res
        .get("text")
        .and_then(Value::as_str)
        .or_else(|| read_res.get("content").and_then(Value::as_str))
        .unwrap_or("");
    let a = (query.anchor_row.unwrap_or(0), query.anchor_col.unwrap_or(0));
    let b = (
        query.cursor_row.unwrap_or(a.0),
        query.cursor_col.unwrap_or(a.1),
    );
    let selected = slice_selection_by_display_cols(text, a, b);
    json_utf8(StatusCode::OK, &json!({ "text": selected }))
}

/// `POST /api/pane/image` — delegates to `SessionHub::pane_image_post` (local paste-dir + `terminal.put`).
pub async fn post_pane_image(State(state): State<AppState>, body: Bytes) -> Response {
    state.session_hub.pane_image_post(&body).await.into_response()
}

fn is_pane_direction(v: Option<&Value>) -> bool {
    matches!(
        v.and_then(Value::as_str),
        Some("left" | "right" | "up" | "down")
    )
}

/// `POST /api/pane/split` — via `ovis_herdr_adapter_core` (`pane.split` -> `terminal.run` + `doc.set`).
pub async fn post_pane_split(State(state): State<AppState>, body: Bytes) -> Response {
    let obj = match parse_pane_json(&body) {
        Ok(o) => o,
        Err(resp) => return resp,
    };
    let pane_id = obj
        .get("pane_id")
        .and_then(Value::as_str)
        .map(str::trim)
        .unwrap_or("");
    if pane_id.is_empty() {
        return api_error(
            StatusCode::BAD_REQUEST,
            "missing_pane_id",
            "pane_id is required",
        );
    }
    let direction = obj.get("direction").and_then(Value::as_str);
    if !matches!(direction, Some("right" | "down")) {
        return api_error(
            StatusCode::BAD_REQUEST,
            "invalid_direction",
            "direction must be right or down",
        );
    }
    if let Some(f) = obj.get("focus") {
        if !f.is_boolean() {
            return api_error(
                StatusCode::BAD_REQUEST,
                "invalid_focus",
                "focus must be a boolean",
            );
        }
    }
    let mut params = serde_json::Map::new();
    params.insert(
        "target_pane_id".to_string(),
        Value::String(pane_id.to_string()),
    );
    params.insert(
        "direction".to_string(),
        Value::String(direction.unwrap().to_string()),
    );
    params.insert(
        "focus".to_string(),
        Value::Bool(obj.get("focus").and_then(Value::as_bool).unwrap_or(false)),
    );
    if let Some(cwd) = obj.get("cwd").cloned() {
        params.insert("cwd".to_string(), cwd);
    }
    match call_adapter(&state, "pane.split", params).await {
        Ok(val) => json_utf8(
            StatusCode::OK,
            &json!({ "ok": true, "pane": val.get("pane").cloned().unwrap_or(Value::Null) }),
        ),
        Err(resp) => resp,
    }
}

/// `POST /api/pane/close` — via `ovis_herdr_adapter_core` (`pane.close` -> `terminal.kill` + `terminal.rm`).
pub async fn post_pane_close(State(state): State<AppState>, body: Bytes) -> Response {
    let obj = match parse_pane_json(&body) {
        Ok(o) => o,
        Err(resp) => return resp,
    };
    let pane_id = obj
        .get("pane_id")
        .and_then(Value::as_str)
        .map(str::trim)
        .unwrap_or("")
        .to_string();
    if pane_id.is_empty() {
        return api_error(
            StatusCode::BAD_REQUEST,
            "missing_pane_id",
            "pane_id is required",
        );
    }
    let resp = pane_adapter_call(&state, "pane.close", obj).await;
    if resp.status().is_success() {
        state.session_hub.forget_pane(&pane_id).await;
    }
    resp
}

/// `POST /api/pane/focus` — via `ovis_herdr_adapter_core` (returns 501 `unsupported` on herdr-core).
pub async fn post_pane_focus(State(state): State<AppState>, body: Bytes) -> Response {
    let obj = match parse_pane_json(&body) {
        Ok(o) => o,
        Err(resp) => return resp,
    };
    let pane_id = obj.get("pane_id").and_then(Value::as_str).unwrap_or("");
    if pane_id.is_empty() {
        return api_error(
            StatusCode::BAD_REQUEST,
            "missing_pane_id",
            "pane_id is required",
        );
    }
    // `herdr-core` is headless (no desktop TUI focus window); verify pane exists and return `{ ok: true }`.
    match state
        .herdr
        .call("terminal.get", json!({ "terminal": pane_id }))
        .await
    {
        Ok(_) => json_utf8(StatusCode::OK, &json!({ "ok": true })),
        Err(err) => api_error(StatusCode::NOT_FOUND, "pane_not_found", err.to_string()),
    }
}

/// `POST /api/pane/rename` — via `ovis_herdr_adapter_core` (`pane.rename` -> `terminal.label`).
pub async fn post_pane_rename(State(state): State<AppState>, body: Bytes) -> Response {
    let mut obj = match parse_pane_json(&body) {
        Ok(o) => o,
        Err(resp) => return resp,
    };
    let pane_id = obj.get("pane_id").and_then(Value::as_str).unwrap_or("");
    if pane_id.is_empty() {
        return api_error(
            StatusCode::BAD_REQUEST,
            "missing_pane_id",
            "pane_id is required",
        );
    }
    let val = obj.get("label").or_else(|| obj.get("name")).cloned();
    if !matches!(val, Some(Value::String(_)) | Some(Value::Null)) {
        return api_error(
            StatusCode::BAD_REQUEST,
            "invalid_name",
            "label/name must be a string, or null to clear it",
        );
    }
    if let Some(v) = val {
        obj.entry("name".to_string()).or_insert_with(|| v.clone());
        obj.entry("label".to_string()).or_insert(v);
    }
    pane_adapter_call(&state, "pane.rename", obj).await
}

/// `POST /api/agent/rename` — via `ovis_herdr_adapter_core` (`agent.rename`).
pub async fn post_agent_rename(State(state): State<AppState>, body: Bytes) -> Response {
    let obj = match parse_pane_json(&body) {
        Ok(o) => o,
        Err(resp) => return resp,
    };
    let pane_id = obj.get("pane_id").and_then(Value::as_str).unwrap_or("");
    if pane_id.is_empty() {
        return api_error(
            StatusCode::BAD_REQUEST,
            "missing_pane_id",
            "pane_id is required",
        );
    }
    let name = obj.get("name");
    if !matches!(name, Some(Value::String(_)) | Some(Value::Null)) {
        return api_error(
            StatusCode::BAD_REQUEST,
            "invalid_name",
            "name must be a string, or null to clear it",
        );
    }
    pane_adapter_call(&state, "agent.rename", obj).await
}

/// `POST /api/pane/zoom` — via `ovis_herdr_adapter_core` (`pane.zoom` -> `doc.get` + `doc.set`).
pub async fn post_pane_zoom(State(state): State<AppState>, body: Bytes) -> Response {
    let obj = match parse_pane_json(&body) {
        Ok(o) => o,
        Err(resp) => return resp,
    };
    let pane_id = obj.get("pane_id").and_then(Value::as_str).unwrap_or("");
    if pane_id.is_empty() {
        return api_error(
            StatusCode::BAD_REQUEST,
            "missing_pane_id",
            "pane_id is required",
        );
    }
    pane_adapter_call(&state, "pane.zoom", obj).await
}

/// `POST /api/pane/swap` — via `ovis_herdr_adapter_core` (`pane.swap` -> `doc.get` + `doc.set`).
pub async fn post_pane_swap(State(state): State<AppState>, body: Bytes) -> Response {
    let obj = match parse_pane_json(&body) {
        Ok(o) => o,
        Err(resp) => return resp,
    };
    let pane_id = obj
        .get("pane_id")
        .and_then(Value::as_str)
        .map(str::trim)
        .unwrap_or("");
    if pane_id.is_empty() {
        return api_error(
            StatusCode::BAD_REQUEST,
            "missing_pane_id",
            "pane_id is required",
        );
    }
    let has_target = obj.contains_key("target_pane_id");
    let has_dir = obj.contains_key("direction");
    if has_target && has_dir {
        return api_error(
            StatusCode::BAD_REQUEST,
            "invalid_pane_swap",
            "provide exactly one of direction or target_pane_id",
        );
    }
    let mut params = serde_json::Map::new();
    if has_target {
        let target = obj
            .get("target_pane_id")
            .and_then(Value::as_str)
            .map(str::trim)
            .unwrap_or("");
        if target.is_empty() {
            return api_error(
                StatusCode::BAD_REQUEST,
                "invalid_target_pane_id",
                "target_pane_id must be a non-empty string",
            );
        }
        params.insert(
            "source_pane_id".to_string(),
            Value::String(pane_id.to_string()),
        );
        params.insert(
            "target_pane_id".to_string(),
            Value::String(target.to_string()),
        );
    } else {
        if !is_pane_direction(obj.get("direction")) {
            return api_error(
                StatusCode::BAD_REQUEST,
                "invalid_direction",
                "direction must be left, right, up or down",
            );
        }
        params.insert("pane_id".to_string(), Value::String(pane_id.to_string()));
        params.insert(
            "direction".to_string(),
            obj.get("direction").cloned().unwrap(),
        );
    }
    match call_adapter(&state, "pane.swap", params).await {
        Ok(val) => {
            let swap = val.get("swap").unwrap_or(&val);
            json_utf8(
                StatusCode::OK,
                &json!({
                    "ok": true,
                    "changed": swap.get("changed").and_then(Value::as_bool).unwrap_or(false),
                    "reason": swap.get("reason").cloned().unwrap_or(Value::Null),
                    "target_pane_id": swap.get("target_pane_id").cloned().unwrap_or(Value::Null),
                }),
            )
        }
        Err(resp) => resp,
    }
}

/// `POST /api/pane/resize` — via `ovis_herdr_adapter_core` (`pane.resize` -> `doc.get` + `doc.set`).
pub async fn post_pane_resize(State(state): State<AppState>, body: Bytes) -> Response {
    let obj = match parse_pane_json(&body) {
        Ok(o) => o,
        Err(resp) => return resp,
    };
    let pane_id = obj
        .get("pane_id")
        .and_then(Value::as_str)
        .map(str::trim)
        .unwrap_or("");
    if pane_id.is_empty() {
        return api_error(
            StatusCode::BAD_REQUEST,
            "missing_pane_id",
            "pane_id is required",
        );
    }
    if !is_pane_direction(obj.get("direction")) {
        return api_error(
            StatusCode::BAD_REQUEST,
            "invalid_direction",
            "direction must be left, right, up or down",
        );
    }
    if let Some(amt) = obj.get("amount") {
        let valid = amt
            .as_f64()
            .map(|n| n.is_finite() && n > 0.0 && n <= 0.5)
            .unwrap_or(false);
        if !valid {
            return api_error(
                StatusCode::BAD_REQUEST,
                "invalid_amount",
                "amount must be a number above 0 and at most 0.5",
            );
        }
    }
    match call_adapter(&state, "pane.resize", obj).await {
        Ok(val) => {
            let resize = val.get("resize").unwrap_or(&val);
            json_utf8(
                StatusCode::OK,
                &json!({
                    "ok": true,
                    "changed": resize.get("changed").and_then(Value::as_bool).unwrap_or(false),
                    "reason": resize.get("reason").cloned().unwrap_or(Value::Null),
                }),
            )
        }
        Err(resp) => resp,
    }
}

/// `POST /api/pane/clear` — via `ovis_herdr_adapter_core` (returns 501 `unsupported` on herdr-core).
pub async fn post_pane_clear(State(state): State<AppState>, body: Bytes) -> Response {
    let obj = match parse_pane_json(&body) {
        Ok(o) => o,
        Err(resp) => return resp,
    };
    let pane_id = obj.get("pane_id").and_then(Value::as_str).unwrap_or("");
    if pane_id.is_empty() {
        return api_error(
            StatusCode::BAD_REQUEST,
            "missing_pane_id",
            "pane_id is required",
        );
    }
    // Send Ctrl+L (`\x0c`) to clear the terminal screen on `herdr-core` cleanly.
    match state
        .herdr
        .write_pane_raw(pane_id, Bytes::from_static(b"\x0c"), false)
        .await
    {
        Ok(()) => json_utf8(StatusCode::OK, &json!({ "ok": true })),
        Err(err) => api_error(StatusCode::BAD_GATEWAY, "clear_failed", err.to_string()),
    }
}

/// `POST /api/pane/move` — via `ovis_herdr_adapter_core` (`pane.move` -> `terminal.label` + `doc.set`).
pub async fn post_pane_move(State(state): State<AppState>, body: Bytes) -> Response {
    let obj = match parse_pane_json(&body) {
        Ok(o) => o,
        Err(resp) => return resp,
    };
    let pane_id = obj
        .get("pane_id")
        .and_then(Value::as_str)
        .map(str::trim)
        .unwrap_or("");
    if pane_id.is_empty() {
        return api_error(
            StatusCode::BAD_REQUEST,
            "missing_pane_id",
            "pane_id is required",
        );
    }
    let target_pane_id = obj
        .get("target_pane_id")
        .and_then(Value::as_str)
        .map(str::trim)
        .unwrap_or("");
    if target_pane_id.is_empty() {
        return api_error(
            StatusCode::BAD_REQUEST,
            "invalid_target_pane_id",
            "target_pane_id must be a non-empty string",
        );
    }
    let side = obj.get("side").and_then(Value::as_str).unwrap_or("");
    if !matches!(side, "left" | "right" | "up" | "down") {
        return api_error(
            StatusCode::BAD_REQUEST,
            "invalid_side",
            "side must be left, right, up or down",
        );
    }
    let snapshot = match call_adapter(&state, "session.snapshot", serde_json::Map::new()).await {
        Ok(v) => v,
        Err(resp) => return resp,
    };
    let sess = snapshot.get("snapshot").unwrap_or(&snapshot);
    let panes = sess
        .get("panes")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let has_pane = panes
        .iter()
        .any(|p| p.get("pane_id").and_then(Value::as_str) == Some(pane_id));
    let target_pane = panes
        .iter()
        .find(|p| p.get("pane_id").and_then(Value::as_str) == Some(target_pane_id));
    if !has_pane || target_pane.is_none() {
        let missing = if has_pane { target_pane_id } else { pane_id };
        return api_error(
            StatusCode::NOT_FOUND,
            "pane_not_found",
            format!("pane {missing} not found"),
        );
    }
    if pane_id == target_pane_id {
        return json_utf8(
            StatusCode::OK,
            &json!({ "ok": true, "changed": false, "reason": "same_pane" }),
        );
    }
    let target_tab_id = target_pane
        .and_then(|p| p.get("tab_id"))
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    let split = if side == "left" || side == "right" {
        "right"
    } else {
        "down"
    };
    let mut move_params = serde_json::Map::new();
    move_params.insert("pane_id".to_string(), Value::String(pane_id.to_string()));
    move_params.insert(
        "destination".to_string(),
        json!({
            "type": "tab",
            "tab_id": target_tab_id,
            "target_pane_id": target_pane_id,
            "split": split,
        }),
    );
    move_params.insert("focus".to_string(), Value::Bool(false));
    let moved = match call_adapter(&state, "pane.move", move_params).await {
        Ok(v) => v,
        Err(resp) => return resp,
    };
    let move_res = moved.get("move_result").unwrap_or(&moved);
    let changed = move_res
        .get("changed")
        .and_then(Value::as_bool)
        .unwrap_or(true);
    let mut reason = move_res.get("reason").cloned().unwrap_or(Value::Null);
    if changed && (side == "left" || side == "up") {
        let moved_id = move_res
            .get("pane")
            .and_then(|p| p.get("pane_id"))
            .and_then(Value::as_str)
            .unwrap_or(pane_id);
        let mut swap_params = serde_json::Map::new();
        swap_params.insert(
            "source_pane_id".to_string(),
            Value::String(moved_id.to_string()),
        );
        swap_params.insert(
            "target_pane_id".to_string(),
            Value::String(target_pane_id.to_string()),
        );
        if let Ok(sw) = call_adapter(&state, "pane.swap", swap_params).await {
            if let Some(r) = sw.get("swap").and_then(|s| s.get("reason")) {
                if !r.is_null() {
                    reason = r.clone();
                }
            }
        }
    }
    if changed {
        let moved_id = move_res
            .get("pane")
            .and_then(|p| p.get("pane_id"))
            .and_then(Value::as_str)
            .unwrap_or(pane_id);
        state.session_hub.on_pane_moved(pane_id, moved_id);
    }
    json_utf8(
        StatusCode::OK,
        &json!({ "ok": true, "changed": changed, "reason": reason }),
    )
}

/// `POST /api/layout/ratio` — via `ovis_herdr_adapter_core` (`layout.set_split_ratio` -> `doc.get` + `doc.set`).
pub async fn post_layout_ratio(State(state): State<AppState>, body: Bytes) -> Response {
    let obj = match parse_pane_json(&body) {
        Ok(o) => o,
        Err(resp) => return resp,
    };
    let tab_id = obj
        .get("tab_id")
        .and_then(Value::as_str)
        .map(str::trim)
        .unwrap_or("");
    if tab_id.is_empty() {
        return api_error(
            StatusCode::BAD_REQUEST,
            "missing_tab_id",
            "tab_id is required",
        );
    }
    let path_ok = obj
        .get("path")
        .and_then(Value::as_array)
        .map(|arr| arr.iter().all(Value::is_boolean))
        .unwrap_or(false);
    if !path_ok {
        return api_error(
            StatusCode::BAD_REQUEST,
            "invalid_path",
            "path must be an array of booleans",
        );
    }
    let ratio = obj.get("ratio").and_then(Value::as_f64);
    if !matches!(ratio, Some(r) if r.is_finite() && (0.1..=0.9).contains(&r)) {
        return api_error(
            StatusCode::BAD_REQUEST,
            "invalid_ratio",
            "ratio must be a number from 0.1 to 0.9",
        );
    }
    pane_adapter_call(&state, "layout.set_split_ratio", obj).await
}

#[cfg(test)]
mod find_tests {
    use super::*;

    #[test]
    fn pane_find_matches_case_insensitively_and_steps_forward_and_backward() {
        let screen = "hello world\nFOO bar foo\nend";
        let matches = find_matches_in_text(screen, "foo");
        assert_eq!(matches.len(), 2);
        assert_eq!(matches[0].start, PaneTextPoint { row: 1, col: 0 });
        assert_eq!(matches[0].end, PaneTextPoint { row: 1, col: 2 });
        assert_eq!(matches[1].start, PaneTextPoint { row: 1, col: 8 });
        assert_eq!(matches[1].end, PaneTextPoint { row: 1, col: 10 });

        // First backward search picks last match (index 1)
        assert_eq!(select_find_match_index(&matches, "backward", None), Some(1));
        // Backward from index 1 steps to index 0
        assert_eq!(
            select_find_match_index(&matches, "backward", Some(&matches[1])),
            Some(0)
        );
        // Forward from index 0 steps to index 1, then wraps to 0
        assert_eq!(
            select_find_match_index(&matches, "forward", Some(&matches[0])),
            Some(1)
        );
        assert_eq!(
            select_find_match_index(&matches, "forward", Some(&matches[1])),
            Some(0)
        );
        // Empty matches returns None
        assert_eq!(select_find_match_index(&[], "backward", None), None);
    }

    #[test]
    fn cjk_display_width_for_find_and_selection() {
        let line = "中文ONE";
        assert_eq!(str_display_width(line), 7);
        let matches = find_matches_in_text(line, "ONE");
        assert_eq!(matches.len(), 1);
        assert_eq!(matches[0].start, PaneTextPoint { row: 0, col: 4 });
        assert_eq!(matches[0].end, PaneTextPoint { row: 0, col: 6 });

        // Selecting terminal display columns 4..=6 on "中文ONE" returns "ONE"
        assert_eq!(slice_selection_by_display_cols(line, (0, 4), (0, 6)), "ONE");
        // Selecting columns 0..=3 returns "中文"
        assert_eq!(slice_selection_by_display_cols(line, (0, 0), (0, 3)), "中文");
    }

    #[test]
    fn find_matches_window_caps_at_1024_and_content_revision_tracks_changes() {
        let screen = (0..1300).map(|_| "hit").collect::<Vec<_>>().join("\n");
        let all = find_matches_in_text(&screen, "hit");
        assert_eq!(all.len(), 1300);
        let windowed = cap_find_matches_window(&all, Some(700));
        assert_eq!(windowed.len(), MAX_FIND_MATCHES);
        assert!(windowed.contains(&all[700]));

        let rev1 = compute_content_revision(0, "screen v1");
        let rev2 = compute_content_revision(0, "screen v2");
        assert_ne!(rev1, rev2);
        assert!(rev1 < (1u64 << 53));
        assert!(rev2 < (1u64 << 53));

        let scroll = build_pane_scroll_info(&screen, Some(40));
        assert_eq!(scroll["offset_from_bottom"], 0);
        assert_eq!(scroll["viewport_rows"], 40);
        assert_eq!(scroll["max_offset_from_bottom"], 1260);
    }

    struct MockReadHerdr;
    impl crate::state::HerdrTransport for MockReadHerdr {
        fn call(
            &self,
            method: &str,
            _params: Value,
        ) -> crate::state::BoxFuture<'_, anyhow::Result<Value>> {
            let m = method.to_string();
            Box::pin(async move {
                match m.as_str() {
                    "terminal.list" => Ok(json!({
                        "terminals": [{
                            "address": "t-i500",
                            "state": "live",
                            "cols": 80,
                            "rows": 24,
                            "cwd": "/tmp",
                            "labels": {},
                            "revision": 7,
                        }]
                    })),
                    "terminal.get" => Ok(json!({
                        "address": "t-i500",
                        "state": "live",
                        "cols": 80,
                        "rows": 24,
                        "cwd": "/tmp",
                        "labels": {},
                        "revision": 7,
                    })),
                    "terminal.read" => Ok(json!({
                        "text": "❯ \n",
                        "complete": true,
                    })),
                    "doc.get" => Ok(json!({ "version": 0, "value": null })),
                    "hello" => Ok(json!({
                        "version": "0.1.23",
                        "generation": 1,
                        "methods": ["hello", "doc.get", "terminal.list", "terminal.get", "terminal.read"],
                    })),
                    other => anyhow::bail!("unexpected rpc: {other}"),
                }
            })
        }

        fn socket_path(&self) -> Option<PathBuf> {
            None
        }

        fn subscribe_events(
            &self,
        ) -> crate::state::BoxFuture<'_, anyhow::Result<crate::state::HerdrEventStream>> {
            Box::pin(async { anyhow::bail!("unused") })
        }

        fn attach_pane(
            &self,
            _pane_id: &str,
            _opts: crate::state::PtyAttachOpts,
        ) -> crate::state::BoxFuture<'_, anyhow::Result<crate::state::PtyStreamHandle>> {
            Box::pin(async { anyhow::bail!("unused") })
        }
    }

    #[tokio::test]
    async fn pane_read_returns_single_read_envelope() {
        let cfg = crate::state::BackendConfig {
            version: "test".to_string(),
            boot_id: "boot".to_string(),
            unix_socket: PathBuf::from("/nonexistent/ovisd.sock"),
            runtime_dir: PathBuf::from("/nonexistent/rt"),
            state_dir: PathBuf::from("/nonexistent/state"),
            approvals_dir: PathBuf::from("/nonexistent/approvals"),
            ovis_seed_dir: None,
            herdr_socket: None,
            herdr_config_path: None,
        };
        let state = AppState::new(cfg, std::sync::Arc::new(MockReadHerdr));
        let resp = get_pane_read(
            State(state),
            Query(PaneReadQuery {
                pane_id: Some("t-i500".to_string()),
                lines: None,
                source: Some("visible".to_string()),
                format: Some("text".to_string()),
            }),
        )
        .await;
        assert_eq!(resp.status(), StatusCode::OK);
        let body = axum::body::to_bytes(resp.into_body(), 1024 * 1024)
            .await
            .expect("body bytes");
        let parsed: Value = serde_json::from_slice(&body).expect("json body");
        assert!(
            parsed.get("read").and_then(|r| r.get("read")).is_none(),
            "must NOT double-wrap read.read: {parsed}"
        );
        assert_eq!(
            parsed.get("read").and_then(|r| r.get("text")).and_then(Value::as_str),
            Some("❯ \n"),
            "read.text must be directly under read: {parsed}"
        );
    }
}
