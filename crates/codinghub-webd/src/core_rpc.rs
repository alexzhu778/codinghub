use codinghub_rpc_types::{RpcCaller, RpcRequest, RpcResponse};
use codinghub_scaffold::allowlist::homedir;
use codinghub_scaffold::roster::parse_roster;
use serde_json::{Value, json};
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::UnixStream;
use tracing::debug;

#[derive(Debug, Clone)]
pub struct ActiveSeatHit {
    pub project_dir: String,
    pub workspace_id: Option<String>,
    pub member: Value,
}

fn env_nonempty<'a>(env: &'a HashMap<String, String>, keys: &[&str]) -> Option<&'a str> {
    keys.iter().find_map(|k| env.get(*k).map(|s| s.trim()).filter(|s| !s.is_empty()))
}

pub fn resolve_core_socket(env: &HashMap<String, String>) -> PathBuf {
    if let Some(v) = env_nonempty(env, &["CODINGHUB_CORE_SOCKET", "CODINGHUB_CORE_SOCK"]) {
        return PathBuf::from(v);
    }
    if let Some(dir) = env_nonempty(env, &["XDG_RUNTIME_DIR"]) {
        return PathBuf::from(dir).join("codinghub-core.sock");
    }
    homedir().join(".local/state/codinghub/codinghub-core.sock")
}

pub async fn call_core_rpc(sock: &Path, method: &str, params: Value, timeout: Duration) -> Option<Value> {
    tokio::time::timeout(timeout, async {
        let (reader, mut writer) = UnixStream::connect(sock).await.ok()?.into_split();
        let req = RpcRequest {
            v: 1,
            id: json!(1),
            method: method.to_string(),
            caller: Some(RpcCaller {
                pid: Some(std::process::id()),
                cwd: std::env::current_dir().ok().map(|p| p.to_string_lossy().into_owned()),
                ..Default::default()
            }),
            params,
            ..Default::default()
        };
        let mut line = serde_json::to_string(&req).ok()?;
        line.push('\n');
        writer.write_all(line.as_bytes()).await.ok()?;
        writer.flush().await.ok()?;
        let mut resp_line = String::new();
        let n = BufReader::new(reader).read_line(&mut resp_line).await.ok()?;
        if n == 0 || resp_line.len() > codinghub_rpc_types::MAX_NDJSON_FRAME_BYTES { return None; }
        let resp: RpcResponse<Value> = serde_json::from_str(&resp_line).ok()?;
        resp.ok.then_some(resp.result).flatten()
    }).await.ok().flatten()
}

fn terminal_ids(t: &Value) -> Vec<String> {
    let Some(obj) = t.as_object() else {
        return t.as_str().map(str::trim).filter(|s| !s.is_empty()).map(String::from).into_iter().collect();
    };
    ["id", "name", "address", "pane_id", "terminal_id", "terminal", "terminalId", "pane"]
        .iter()
        .filter_map(|k| match obj.get(*k) {
            Some(Value::String(s)) if !s.trim().is_empty() => Some(s.trim().to_string()),
            Some(Value::Number(n)) => Some(n.to_string()),
            _ => None,
        })
        .collect()
}

/// Dual-key active seat check matching `workspaces.mjs:findActiveSeatByTerminal`.
pub async fn find_active_seat_by_terminal(raw_target: &str, env: &HashMap<String, String>, core_sock: &Path) -> Option<ActiveSeatHit> {
    let target = raw_target.trim();
    if target.is_empty() || target == "—" || target == "-" { return None; }
    let home = env_nonempty(env, &["HOME"]).map(PathBuf::from).unwrap_or_else(homedir);
    let proj_path = env_nonempty(env, &["CODINGHUB_PROJECTS_FILE", "MULTI_CLI_PROJECTS_FILE"])
        .map(PathBuf::from).unwrap_or_else(|| home.join(".config/codinghub/projects.json"));
    let ws_path = env_nonempty(env, &["CODINGHUB_WORKSPACES_FILE"]).map(PathBuf::from).unwrap_or_else(|| {
        if env_nonempty(env, &["CODINGHUB_PROJECTS_FILE", "MULTI_CLI_PROJECTS_FILE"]).is_some() {
            proj_path.parent().unwrap_or(Path::new(".")).join("workspaces.json")
        } else {
            home.join(".config/codinghub/workspaces.json")
        }
    });

    let (mut dirs, mut ws_ids, mut seen) = (Vec::new(), HashMap::new(), HashSet::new());
    let mut add_dir = |raw: &str, ws_id: Option<&str>| {
        let d = raw.trim().trim_end_matches('/');
        if d.is_empty() || d.contains('\0') { return; }
        let d = d.to_string();
        if let Some(id) = ws_id { ws_ids.entry(d.clone()).or_insert_with(|| id.to_string()); }
        if seen.insert(d.clone()) { dirs.push(d); }
    };
    if let Ok(txt) = std::fs::read_to_string(&ws_path)
        && let Ok(v) = serde_json::from_str::<Value>(&txt)
        && let Some(arr) = v.get("workspaces").and_then(Value::as_array)
    {
        for ws in arr {
            if let Some(dir) = ws.get("dir").and_then(Value::as_str) {
                add_dir(dir, ws.get("id").and_then(Value::as_str));
            }
        }
    }
    if let Ok(txt) = std::fs::read_to_string(&proj_path)
        && let Ok(v) = serde_json::from_str::<Value>(&txt)
        && let Some(arr) = v.get("projects").and_then(Value::as_array)
    {
        for p in arr {
            if let Some(dir) = p.get("dir").and_then(Value::as_str) { add_dir(dir, None); }
        }
    }
    if dirs.is_empty() { return None; }

    let snapshot: Vec<Value> = call_core_rpc(core_sock, "hc.list", json!({ "all": true }), Duration::from_secs(2))
        .await
        .and_then(|v| {
            v.as_array().cloned()
                .or_else(|| ["terminals", "sessions", "snapshots"].iter().find_map(|k| v.get(*k).and_then(Value::as_array).cloned()))
        })
        .unwrap_or_default();

    for project_dir in dirs {
        let Ok(roster) = parse_roster(Path::new(&project_dir)) else { continue };
        for member in roster.members {
            let hc_term = member.hc_term.as_deref().map(str::trim).unwrap_or("");
            if hc_term.is_empty() || hc_term == "—" || hc_term == "-" { continue; }
            let matched = hc_term == target || snapshot.iter().any(|t| {
                let ids = terminal_ids(t);
                ids.iter().any(|x| x == hc_term) && ids.iter().any(|x| x == target)
            });
            if matched {
                return Some(ActiveSeatHit {
                    workspace_id: ws_ids.get(&project_dir).cloned(),
                    project_dir,
                    member: serde_json::to_value(&member).unwrap_or_else(|_| json!({ "name": member.name })),
                });
            }
        }
    }
    None
}

fn collect_project_dirs(env: &HashMap<String, String>) -> (Vec<String>, HashMap<String, String>) {
    let home = env_nonempty(env, &["HOME"]).map(PathBuf::from).unwrap_or_else(homedir);
    let proj_path = env_nonempty(env, &["CODINGHUB_PROJECTS_FILE", "MULTI_CLI_PROJECTS_FILE"])
        .map(PathBuf::from).unwrap_or_else(|| home.join(".config/codinghub/projects.json"));
    let ws_path = env_nonempty(env, &["CODINGHUB_WORKSPACES_FILE"]).map(PathBuf::from).unwrap_or_else(|| {
        if env_nonempty(env, &["CODINGHUB_PROJECTS_FILE", "MULTI_CLI_PROJECTS_FILE"]).is_some() {
            proj_path.parent().unwrap_or(Path::new(".")).join("workspaces.json")
        } else {
            home.join(".config/codinghub/workspaces.json")
        }
    });

    let (mut dirs, mut ws_ids, mut seen) = (Vec::new(), HashMap::new(), HashSet::new());
    let mut add_dir = |raw: &str, ws_id: Option<&str>| {
        let d = raw.trim().trim_end_matches('/');
        if d.is_empty() || d.contains('\0') { return; }
        let d = d.to_string();
        if let Some(id) = ws_id { ws_ids.entry(d.clone()).or_insert_with(|| id.to_string()); }
        if seen.insert(d.clone()) { dirs.push(d); }
    };
    if let Ok(txt) = std::fs::read_to_string(&ws_path)
        && let Ok(v) = serde_json::from_str::<Value>(&txt)
        && let Some(arr) = v.get("workspaces").and_then(Value::as_array)
    {
        for ws in arr {
            if let Some(dir) = ws.get("dir").and_then(Value::as_str) {
                add_dir(dir, ws.get("id").and_then(Value::as_str));
            }
        }
    }
    if let Ok(txt) = std::fs::read_to_string(&proj_path)
        && let Ok(v) = serde_json::from_str::<Value>(&txt)
        && let Some(arr) = v.get("projects").and_then(Value::as_array)
    {
        for p in arr {
            if let Some(dir) = p.get("dir").and_then(Value::as_str) { add_dir(dir, None); }
        }
    }
    (dirs, ws_ids)
}

fn collect_rotating_keys(rot_val: Option<&Value>) -> (HashSet<String>, HashSet<(String, String)>) {
    let (mut terms, mut proj_roles) = (HashSet::new(), HashSet::new());
    let Some(arr) = rot_val.and_then(|v| v.get("active")).and_then(Value::as_array) else {
        return (terms, proj_roles);
    };
    for entry in arr {
        for tk in ["hcTerm", "address"] {
            if let Some(s) = entry.get(tk).and_then(Value::as_str).map(str::trim).filter(|s| !s.is_empty()) {
                terms.insert(s.to_string());
            }
        }
        if let Some(p) = entry.get("dir").and_then(Value::as_str).map(|s| s.trim().trim_end_matches('/')).filter(|s| !s.is_empty())
            && let Some(role) = entry.get("role").and_then(Value::as_str).map(str::trim).filter(|s| !s.is_empty())
        {
            proj_roles.insert((p.to_string(), role.to_string()));
        }
    }
    (terms, proj_roles)
}

/// I-548: Find active (non-rotating) seats whose terminal matches any ID in `targets`.
pub async fn find_active_non_rotating_seats_for_terminals(
    targets: &[String],
    env: &HashMap<String, String>,
    core_sock: &Path,
) -> Vec<ActiveSeatHit> {
    let clean_targets: Vec<&str> = targets.iter().map(|s| s.trim()).filter(|s| !s.is_empty() && *s != "—" && *s != "-").collect();
    if clean_targets.is_empty() { return Vec::new(); }
    let (dirs, ws_ids) = collect_project_dirs(env);
    if dirs.is_empty() { return Vec::new(); }

    let snapshot: Vec<Value> = call_core_rpc(core_sock, "hc.list", json!({ "all": true }), Duration::from_secs(2))
        .await
        .and_then(|v| {
            v.as_array().cloned()
                .or_else(|| ["terminals", "sessions", "snapshots"].iter().find_map(|k| v.get(*k).and_then(Value::as_array).cloned()))
        })
        .unwrap_or_default();
    let rot_val = call_core_rpc(core_sock, "rotate.active", json!({}), Duration::from_secs(2)).await;
    let (rot_terms, rot_proj_names) = collect_rotating_keys(rot_val.as_ref());

    let mut out = Vec::new();
    let mut seen_hits = HashSet::new();
    for project_dir in dirs {
        let Ok(roster) = parse_roster(Path::new(&project_dir)) else { continue };
        for member in roster.members {
            let hc_term = member.hc_term.as_deref().map(str::trim).unwrap_or("");
            if hc_term.is_empty() || hc_term == "—" || hc_term == "-" { continue; }
            if rot_terms.contains(hc_term) || rot_proj_names.contains(&(project_dir.clone(), member.name.clone())) { continue; }
            let matched = clean_targets.iter().any(|target| {
                hc_term == *target || snapshot.iter().any(|t| {
                    let ids = terminal_ids(t);
                    ids.iter().any(|x| x == hc_term) && ids.iter().any(|x| x == *target)
                })
            });
            if matched && seen_hits.insert((project_dir.clone(), member.name.clone())) {
                out.push(ActiveSeatHit {
                    workspace_id: ws_ids.get(&project_dir).cloned(),
                    project_dir: project_dir.clone(),
                    member: serde_json::to_value(&member).unwrap_or_else(|_| json!({ "name": member.name })),
                });
            }
        }
    }
    out
}

pub fn seat_close_conflict_json(seats: &[ActiveSeatHit]) -> Value {
    let mut names = Vec::new();
    let mut list = Vec::new();
    for hit in seats {
        let name = hit.member.get("name").and_then(Value::as_str).unwrap_or("unknown");
        let pos = hit.member.get("position").and_then(Value::as_str).unwrap_or("");
        let hc_term = hit.member.get("hcTerm").cloned().unwrap_or(Value::Null);
        let label = if pos.is_empty() { name.to_string() } else { format!("[{pos}] {name}") };
        names.push(label);
        list.push(json!({
            "name": name,
            "position": pos,
            "hcTerm": hc_term,
            "workspaceId": hit.workspace_id,
            "projectDir": hit.project_dir,
        }));
    }
    json!({
        "error": {
            "code": "seat_active_confirm_required",
            "message": format!("包含在职席位终端：{}（确认后将关闭）", names.join("、")),
        },
        "seats": list,
    })
}

pub fn is_close_guard_path(method: &http::Method, pathname: &str) -> bool {
    *method == http::Method::POST
        && matches!(pathname, "/api/pane/close" | "/api/tab/close" | "/api/workspace/close")
}

/// Shared I-548 active-seat close check used by embedded desktop, mobile header, and `OvisProxy`.
pub async fn check_close_active_seat(
    pathname: &str,
    bytes: &[u8],
    env: &HashMap<String, String>,
    core_sock: &Path,
    snapshot: Option<&Value>,
) -> Option<Value> {
    let body_val = serde_json::from_slice::<Value>(bytes).ok()?;
    if body_val.get("confirm_active_seat").and_then(Value::as_bool) == Some(true) {
        return None;
    }
    let targets = extract_close_target_panes(pathname, &body_val, snapshot);
    let hits = find_active_non_rotating_seats_for_terminals(&targets, env, core_sock).await;
    (!hits.is_empty()).then(|| seat_close_conflict_json(&hits))
}

pub fn extract_close_target_panes(pathname: &str, body: &Value, snapshot_resp: Option<&Value>) -> Vec<String> {
    if pathname == "/api/pane/close" {
        return body.get("pane_id").and_then(Value::as_str).map(|s| vec![s.trim().to_string()]).unwrap_or_default();
    }
    let Some(snap) = snapshot_resp.and_then(|v| v.get("snapshot").or(Some(v))) else {
        return Vec::new();
    };
    let panes = snap.get("panes").and_then(Value::as_array).cloned().unwrap_or_default();
    if pathname == "/api/tab/close" {
        let tab_id = body.get("tab_id").and_then(Value::as_str).map(str::trim).unwrap_or("");
        if tab_id.is_empty() { return Vec::new(); }
        return panes.into_iter()
            .filter(|p| p.get("tab_id").and_then(Value::as_str) == Some(tab_id))
            .filter_map(|p| p.get("pane_id").and_then(Value::as_str).map(String::from))
            .collect();
    }
    if pathname == "/api/workspace/close" {
        let ws_id = body.get("workspace_id").and_then(Value::as_str).map(str::trim).unwrap_or("");
        if ws_id.is_empty() { return Vec::new(); }
        let close_group = body.get("close_group").and_then(Value::as_bool).unwrap_or(false);
        let mut ws_set: HashSet<String> = HashSet::new();
        ws_set.insert(ws_id.to_string());
        if close_group && let Some(wss) = snap.get("workspaces").and_then(Value::as_array) {
            if let Some(repo_root) = wss.iter()
                .find(|w| w.get("workspace_id").and_then(Value::as_str) == Some(ws_id))
                .and_then(|w| w.get("repo_root").and_then(Value::as_str))
            {
                for w in wss {
                    if w.get("repo_root").and_then(Value::as_str) == Some(repo_root)
                        && let Some(id) = w.get("workspace_id").and_then(Value::as_str)
                    {
                        ws_set.insert(id.to_string());
                    }
                }
            }
        }
        return panes.into_iter()
            .filter(|p| p.get("workspace_id").and_then(Value::as_str).is_some_and(|w| ws_set.contains(w)))
            .filter_map(|p| p.get("pane_id").and_then(Value::as_str).map(String::from))
            .collect();
    }
    Vec::new()
}

#[derive(Debug, Clone)]
pub struct SeatEnvScheduler {
    core_sock: PathBuf,
    delay: Duration,
    pending: Arc<AtomicBool>,
}

impl SeatEnvScheduler {
    pub fn new(core_sock: PathBuf, delay: Duration) -> Self {
        Self { core_sock, delay, pending: Arc::new(AtomicBool::new(false)) }
    }
    pub fn schedule(&self) {
        if self.pending.swap(true, Ordering::AcqRel) { return; }
        let (sock, delay, pending) = (self.core_sock.clone(), self.delay, Arc::clone(&self.pending));
        tokio::spawn(async move {
            tokio::time::sleep(delay).await;
            pending.store(false, Ordering::Release);
            let ok = call_core_rpc(&sock, "seat.env", json!({}), Duration::from_secs(10)).await.is_some();
            debug!(ok, "async seat.env refresh finished");
        });
    }
}
