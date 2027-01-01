//! Portal workspaces, seat revive, and rotate cancel HTTP routes
//! (port of `initializer/src/server.mjs` 2932–3146 + `workspaces.mjs`).

use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use axum::{Router, body::Bytes, extract::{Path as AxumPath, State}, http::{HeaderMap, StatusCode}, response::Response, routing::{get, patch, post}};
use chrono::Utc;
use codinghub_project::path_util::lexical_resolve;
use codinghub_scaffold::{
    LEDGER_HEADERS, ParseRosterOptions, PlanFile, RosterMember, ScaffoldPlan, SeatEnv,
    derive_agents_md_for_templates, for_target_with_roots, is_member_paused,
    parse_allowed_roots_env, parse_roster_content, read_registry, register_project, unregister_project,
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use crate::rotate_heal::{self_heal_and_clear_rotate_locks, with_workspaces_file_lock, write_file_atomic};
use crate::{PortalState, check_json_ct, check_same_origin, core_rpc_http_error, expand_home, json_resp, parse_json_body};

const MAX_BODY_BYTES: usize = 1_048_576;
const CHAT_AGENTS_HEADER: &str = "> ⚠ 本工作区当前为**聊天模式**。以下内容只在做项目时才用到，**无需预读**；只有 human 交代的任务需要时才按需查阅。聊天模式说明见 `.agents/skills/codinghub-chat/SKILL.md`。\n\n";
const CHAT_AGENTS_FALLBACK: &str = "# 工作区说明（纯聊天模式 · AGENTS.md）\n\n本工作区为纯聊天模式：\n- 不要主动通读 `ledger/`、`work/`、`.agents/skills/` 等项目文件；\n- 按 human 的具体指示，按需读取相关内容；\n- 需要调研时可以使用 skill。\n";
static ID_SEQ: AtomicU64 = AtomicU64::new(0);

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct WorkspaceRecord {
    pub id: String, pub dir: String, pub name: String, pub kind: String,
    #[serde(default)] pub pinned: bool,
    #[serde(default)] pub order: i64,
    #[serde(default = "default_created_at")] pub created_at: String,
    #[serde(default)] pub kind_changed_at: Option<String>,
    #[serde(default)] pub baks: Vec<String>,
}
#[derive(Debug, Clone, Serialize, Deserialize)]
struct WorkspacesStore { version: u32, workspaces: Vec<WorkspaceRecord> }
fn default_created_at() -> String { "1970-01-01T00:00:00.000Z".into() }
fn err_val(code: &str, msg: impl Into<String>) -> Value { json!({ "ok": false, "code": code, "error": msg.into() }) }
fn api_err(status: StatusCode, code: &str, msg: impl Into<String>) -> (StatusCode, Value) { (status, err_val(code, msg)) }

pub fn routes() -> Router<Arc<PortalState>> {
    Router::new()
        .route("/_portal/api/workspaces", get(list_workspaces).post(create_workspace))
        .route("/_portal/api/workspaces/preflight", post(preflight_workspace))
        .route("/_portal/api/workspaces/{id}", patch(update_workspace).delete(delete_workspace))
        .route("/_portal/api/workspaces/{id}/kind", post(change_workspace_kind))
        .route("/_portal/api/seat/revive", post(seat_revive))
        .route("/_portal/api/rotate/cancel", post(rotate_cancel))
}

async fn guard_request(state: &PortalState, headers: &HeaderMap, is_write: bool, allow_empty_ct: bool) -> Result<(), Response> {
    if is_write {
        if let Err(reason) = check_same_origin(headers) { return Err(json_resp(StatusCode::FORBIDDEN, json!({ "error": reason, "code": "invalid_origin" }))); }
        check_json_ct(headers, allow_empty_ct)?;
    }
    let auth = state.auth.verify(headers).await;
    if !auth.authenticated { return Err(json_resp(StatusCode::UNAUTHORIZED, json!({ "error": "未鉴权：请先完成门户设备白名单认证", "code": "unauthorized" }))); }
    if is_write && auth.role == "watch" { return Err(json_resp(StatusCode::FORBIDDEN, json!({ "error": "只读观察设备无权修改工作区", "code": "forbidden_watch_role" }))); }
    Ok(())
}

fn home_dir(state: &PortalState) -> PathBuf { state.env_var("HOME").map(PathBuf::from).unwrap_or_else(codinghub_scaffold::allowlist_homedir) }
fn normalize_dir_str(raw: &str, state: &PortalState) -> String {
    let r = lexical_resolve(&expand_home(raw.trim(), state)).to_string_lossy().into_owned();
    let t = r.trim_end_matches('/');
    if t.is_empty() { "/".into() } else { t.into() }
}
fn projects_file_path(state: &PortalState) -> PathBuf {
    for k in ["CODINGHUB_PROJECTS_FILE", "MULTI_CLI_PROJECTS_FILE"] {
        if let Some(v) = state.env_var(k) { return lexical_resolve(&expand_home(&v, state)); }
    }
    home_dir(state).join(".config/codinghub/projects.json")
}
fn workspaces_file_path(state: &PortalState) -> PathBuf {
    if let Some(v) = state.env_var("CODINGHUB_WORKSPACES_FILE") { return lexical_resolve(&expand_home(&v, state)); }
    for k in ["CODINGHUB_PROJECTS_FILE", "MULTI_CLI_PROJECTS_FILE"] {
        if let Some(v) = state.env_var(k) && let Some(p) = lexical_resolve(&expand_home(&v, state)).parent() { return p.join("workspaces.json"); }
    }
    home_dir(state).join(".config/codinghub/workspaces.json")
}
pub fn resolve_templates_dir_checked(state: &PortalState) -> Result<PathBuf, String> {
    if let Some(v) = state.env_var("CODINGHUB_TEMPLATES_DIR") {
        let p = PathBuf::from(&v);
        if p.is_dir() { return Ok(p); }
        return Err(format!("CODINGHUB_TEMPLATES_DIR 不存在或不是目录: {}", p.display()));
    }
    if let Some(v) = state.env_var("CODINGHUB_DEPLOY_ROOT") {
        let p = PathBuf::from(&v).join("initializer/templates");
        if p.is_dir() { return Ok(p); }
        return Err(format!("部署根下缺少模板目录: {}", p.display()));
    }
    if let Ok(exe) = std::env::current_exe() {
        let real = fs::canonicalize(&exe).unwrap_or(exe);
        let mut cur = real.parent();
        while let Some(dir) = cur {
            let cand = dir.join("initializer/templates");
            if cand.is_dir() { return Ok(cand); }
            cur = dir.parent();
        }
    }
    Err("找不到模板目录 initializer/templates（请设置 CODINGHUB_TEMPLATES_DIR 或检查部署根）".to_string())
}
pub(crate) fn templates_dir(state: &PortalState) -> PathBuf {
    resolve_templates_dir_checked(state).unwrap_or_else(|_| PathBuf::from("initializer/templates"))
}
fn allowed_roots_for_state(state: &PortalState) -> Vec<PathBuf> {
    state.env_var("INITIALIZER_ALLOWED_ROOTS").map(|v| parse_allowed_roots_env(&v)).unwrap_or_else(|| vec![lexical_resolve(&home_dir(state))])
}
fn now_iso() -> String { Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Millis, true) }
fn next_order(list: &[WorkspaceRecord]) -> i64 { list.iter().map(|w| w.order).max().map_or(0, |m| m + 1) }
fn basename_or(dir: &str) -> String { Path::new(dir).file_name().map(|s| s.to_string_lossy().into_owned()).filter(|s| !s.is_empty()).unwrap_or_else(|| dir.into()) }
fn sha256_hex(bytes: &[u8]) -> String { Sha256::digest(bytes).iter().map(|b| format!("{b:02x}")).collect() }
fn normalize_eol(s: &str) -> String { s.replace("\r\n", "\n").replace('\r', "\n") }

fn generate_id(existing: &HashSet<String>) -> String {
    loop {
        let nanos = Utc::now().timestamp_nanos_opt().unwrap_or(0) as u64;
        let seq = ID_SEQ.fetch_add(1, Ordering::Relaxed);
        let id = format!("ws_{:012x}", (nanos ^ ((std::process::id() as u64) << 16) ^ seq.wrapping_mul(0x9E37_79B9)) & 0xFFFF_FFFF_FFFF);
        if !existing.contains(&id) { return id; }
    }
}

fn read_store_unlocked(path: &Path, state: &PortalState) -> WorkspacesStore {
    let Some(val) = fs::read_to_string(path).ok().and_then(|t| serde_json::from_str::<Value>(&t).ok()) else {
        return WorkspacesStore { version: 1, workspaces: Vec::new() };
    };
    let mut workspaces = Vec::new();
    for (i, item) in val.as_array().or_else(|| val.get("workspaces").and_then(Value::as_array)).into_iter().flatten().enumerate() {
        let Some(raw) = item.get("dir").and_then(Value::as_str).map(str::trim) else { continue };
        if raw.is_empty() || raw.contains('\0') || raw.contains("[object ") { continue; }
        let dir = normalize_dir_str(raw, state);
        let s = |k: &str| item.get(k).and_then(Value::as_str).map(str::trim).filter(|v| !v.is_empty()).map(ToOwned::to_owned);
        let baks = item.get("baks").and_then(Value::as_array).map(|a| a.iter().filter_map(Value::as_str).map(str::trim).filter(|v| !v.is_empty()).map(ToOwned::to_owned).collect()).unwrap_or_default();
        workspaces.push(WorkspaceRecord {
            id: s("id").unwrap_or_else(|| generate_id(&HashSet::new())),
            name: s("name").unwrap_or_else(|| basename_or(&dir)),
            kind: if item.get("kind").and_then(Value::as_str) == Some("project") { "project" } else { "chat" }.into(),
            pinned: item.get("pinned").and_then(Value::as_bool).unwrap_or(false),
            order: item.get("order").and_then(Value::as_i64).unwrap_or(i as i64),
            created_at: s("createdAt").unwrap_or_else(default_created_at), kind_changed_at: s("kindChangedAt"), dir, baks,
        });
    }
    WorkspacesStore { version: 1, workspaces }
}

fn write_store_unlocked(path: &Path, store: &WorkspacesStore) -> Result<(), String> {
    let mut payload = serde_json::to_string_pretty(store).map_err(|e| e.to_string())?;
    payload.push('\n');
    write_file_atomic(path, payload.as_bytes(), 0o600).map_err(|e| e.to_string())
}
fn reconcile_with_projects(state: &PortalState) -> Result<(), String> {
    let (ws_path, proj_path) = (workspaces_file_path(state), projects_file_path(state));
    with_workspaces_file_lock(&ws_path, || {
        let mut store = read_store_unlocked(&ws_path, state);
        let mut dirs: HashSet<String> = store.workspaces.iter().map(|w| normalize_dir_str(&w.dir, state)).collect();
        let mut ids: HashSet<String> = store.workspaces.iter().map(|w| w.id.clone()).collect();
        let (mut order, created, mut added) = (next_order(&store.workspaces), now_iso(), 0usize);
        for p in read_registry(&proj_path).projects {
            let trimmed = p.dir.trim();
            if trimmed.is_empty() || trimmed.contains('\0') { continue; }
            let dir = normalize_dir_str(trimmed, state);
            if !dirs.insert(dir.clone()) { continue; }
            let id = generate_id(&ids);
            ids.insert(id.clone());
            store.workspaces.push(WorkspaceRecord { id, name: basename_or(&dir), dir, kind: "project".into(), pinned: false, order, created_at: created.clone(), kind_changed_at: None, baks: Vec::new() });
            order += 1;
            added += 1;
        }
        if added > 0 || !ws_path.exists() { write_store_unlocked(&ws_path, &store)?; }
        Ok(())
    })?
}
async fn live_terminals_snapshot(state: &PortalState) -> Vec<Value> {
    let Ok(val) = state.rpc.call("hc.list", json!({ "all": true }), 5_000).await else { return Vec::new(); };
    val.as_array().or_else(|| val.get("terminals").and_then(Value::as_array)).or_else(|| val.get("sessions").and_then(Value::as_array)).or_else(|| val.get("items").and_then(Value::as_array)).cloned().unwrap_or_default()
}
pub(crate) fn find_terminal<'a>(hc_term: &str, snapshot: &'a [Value]) -> Option<&'a Value> {
    let t = hc_term.trim();
    if t.is_empty() || t == "—" || t == "-" { return None; }
    let hit = |i: &&Value| ["id", "address", "name", "hcTerm", "terminal", "term", "terminalId", "termId", "hcTerminal"].iter().any(|k| i.get(*k).is_some_and(|v| v.as_str() == Some(t) || v.as_i64().is_some_and(|n| n.to_string() == t)));
    snapshot.iter().find(|i| hit(i) && i.get("state").and_then(Value::as_str).is_some_and(|s| s.eq_ignore_ascii_case("live"))).or_else(|| snapshot.iter().find(hit))
}
fn parse_workspace_roster(dir: &Path) -> (Vec<RosterMember>, Vec<SeatEnv>) {
    let Ok(text) = fs::read_to_string(dir.join("ledger/roster.md")) else { return (Vec::new(), Vec::new()); };
    let p = parse_roster_content(&text, &ParseRosterOptions { include_human: false, require_engine: false, default_mode: Some("M".into()), strip_parens: true, include_role_defs: false, ..Default::default() });
    (p.members, p.seat_envs)
}
fn enrich_members(dir: &Path, snapshot: &[Value]) -> Vec<Value> {
    let (members, seat_envs) = parse_workspace_roster(dir);
    let seat_map: HashMap<&str, &SeatEnv> = seat_envs.iter().filter(|s| !s.name.trim().is_empty()).map(|s| (s.name.trim(), s)).collect();
    members.iter().map(|m| {
        let name = if !m.name.trim().is_empty() { m.name.trim() } else { m.role.trim() };
        let position = if !m.position.trim().is_empty() { m.position.trim() } else { name };
        let hc_term = m.hc_term.as_deref().map(str::trim).filter(|s| !s.is_empty()).unwrap_or("—");
        let native_id = m.native_id.as_deref().map(str::trim).filter(|s| !s.is_empty()).unwrap_or("—");
        let terminal = find_terminal(hc_term, snapshot).and_then(|t| ["id", "address", "name", "hcTerm", "terminal", "term"].iter()
            .find_map(|k| t.get(*k).filter(|v| v.as_str().is_some_and(|s| !s.trim().is_empty()) || v.is_number()).cloned())).unwrap_or(Value::Null);
        let seat_account = seat_map.get(name).map(|s| json!({ "accountHome": s.account_home, "instanceDir": s.instance_dir }));
        json!({ "name": name, "position": position, "hcTerm": hc_term, "terminal": terminal, "nativeId": native_id, "seatAccount": seat_account, "paused": is_member_paused(Some(dir), m) })
    }).collect()
}
fn is_system_dir(abs: &str) -> bool {
    const EXACT: &[&str] = &["/", "/etc", "/usr", "/bin", "/sbin", "/lib", "/lib64", "/proc", "/sys", "/dev", "/boot", "/root", "/var", "/System", "/Library", "/Applications"];
    const PREFIXES: &[&str] = &["/etc/", "/usr/", "/bin/", "/sbin/", "/lib/", "/lib64/", "/proc/", "/sys/", "/dev/", "/boot/", "/root/", "/System/", "/Library/"];
    EXACT.contains(&abs) || PREFIXES.iter().any(|p| abs.starts_with(p))
}
fn agents_signature_info(dir: &Path, tpl_dir: &Path) -> (bool, bool) {
    let (Ok(text), Ok(sig_raw)) = (fs::read_to_string(dir.join("AGENTS.md")), fs::read_to_string(tpl_dir.join("agents-signatures.json"))) else { return (false, false); };
    let Ok(sig) = serde_json::from_str::<Value>(&sig_raw) else { return (false, false); };
    let hash = sha256_hex(normalize_eol(&text).as_bytes());
    let hit = |k: &str| sig.get(k).and_then(Value::as_array).is_some_and(|a| a.iter().any(|e| e.as_str().or_else(|| e.get("sha256").and_then(Value::as_str)).is_some_and(|s| s.trim().eq_ignore_ascii_case(&hash))));
    let (proj, chat) = (hit("project"), hit("chat"));
    (proj || chat, chat)
}
fn detect_path_conflict(target: &str, workspaces: &[WorkspaceRecord]) -> (Option<&'static str>, Option<String>) {
    if let Some(ws) = workspaces.iter().find(|w| w.dir == target) { return (Some("self"), Some(ws.id.clone())); }
    for ws in workspaces {
        if if ws.dir == "/" { target != "/" } else { target.starts_with(&format!("{}/", ws.dir)) } { return (Some("parent"), Some(ws.id.clone())); }
        if if target == "/" { ws.dir != "/" } else { ws.dir.starts_with(&format!("{target}/")) } { return (Some("child"), Some(ws.id.clone())); }
    }
    (None, None)
}
fn list_sorted_entries(dir: &Path) -> Vec<String> {
    let mut entries: Vec<String> = fs::read_dir(dir).into_iter().flatten().filter_map(Result::ok).map(|e| e.file_name().to_string_lossy().into_owned()).collect();
    entries.sort();
    entries
}

struct PreflightData {
    normalized_dir: String, exists: bool, empty: bool, entries: Vec<String>, entry_count: usize,
    registered: Option<String>, conflict: Option<&'static str>, has_project_structure: bool, agents_md_signed: bool,
}

fn run_preflight(body: &Value, workspaces: &[WorkspaceRecord], state: &PortalState) -> Result<PreflightData, (StatusCode, Value)> {
    let folder = body.get("folderName").and_then(Value::as_str).unwrap_or("");
    let candidate = if !folder.is_empty() {
        if folder.trim().is_empty() || folder.contains(['/', '\\', '.', '\0']) { return Err(api_err(StatusCode::BAD_REQUEST, "invalid_path", "folderName 必须为单段合法目录名")); }
        let parent = body.get("parent").and_then(Value::as_str).filter(|s| !s.trim().is_empty())
            .or_else(|| body.get("dir").and_then(Value::as_str).filter(|s| !s.trim().is_empty())).unwrap_or("");
        if parent.is_empty() || parent.contains('\0') { return Err(api_err(StatusCode::BAD_REQUEST, "invalid_path", "parent 不能为空")); }
        lexical_resolve(&expand_home(parent.trim(), state)).join(folder.trim()).to_string_lossy().into_owned()
    } else if let Some(d) = body.get("dir").and_then(Value::as_str).filter(|s| !s.is_empty()) {
        if d.trim().is_empty() || d.contains('\0') { return Err(api_err(StatusCode::BAD_REQUEST, "invalid_path", "dir 不能为空")); }
        d.trim().to_string()
    } else if body.get("parent").and_then(Value::as_str).is_some_and(|s| !s.is_empty()) {
        return Err(api_err(StatusCode::BAD_REQUEST, "invalid_path", "folderName 不能为空"));
    } else {
        return Err(api_err(StatusCode::BAD_REQUEST, "invalid_path", "dir 或 parent+folderName 不能为空"));
    };
    let normalized_dir = normalize_dir_str(&candidate, state);
    if is_system_dir(&normalized_dir) { return Err(api_err(StatusCode::FORBIDDEN, "path_forbidden", format!("路径 {normalized_dir} 为系统目录，拒绝使用"))); }
    let path = Path::new(&normalized_dir);
    if fs::symlink_metadata(path).is_ok_and(|m| m.file_type().is_symlink()) { return Err(api_err(StatusCode::FORBIDDEN, "path_forbidden", format!("目标是符号链接，拒绝使用：{normalized_dir}"))); }
    let allow = for_target_with_roots(path, &allowed_roots_for_state(state));
    if !allow.ok { return Err(api_err(StatusCode::FORBIDDEN, "path_forbidden", allow.reason.unwrap_or_else(|| "路径不在允许范围内".into()))); }
    let exists = fs::symlink_metadata(path).is_ok();
    if exists && !path.is_dir() { return Err(api_err(StatusCode::BAD_REQUEST, "invalid_path", format!("目标路径已存在且不是目录：{normalized_dir}"))); }
    let all = if exists { list_sorted_entries(path) } else { Vec::new() };
    let entry_count = all.len();
    let (conflict, registered) = detect_path_conflict(&normalized_dir, workspaces);
    Ok(PreflightData {
        has_project_structure: exists && path.join("AGENTS.md").is_file() && path.join("ledger/roster.md").is_file(),
        agents_md_signed: exists && agents_signature_info(path, &templates_dir(state)).0,
        normalized_dir, exists, empty: entry_count == 0, entries: all.into_iter().take(20).collect(), entry_count, registered, conflict,
    })
}

fn validate_ref_dir(target_dir: &Path) -> Result<(bool, PathBuf), (StatusCode, Value)> {
    let ref_abs = target_dir.join("ref");
    let Ok(meta) = fs::symlink_metadata(&ref_abs) else { return Ok((false, ref_abs)); };
    let bad = || api_err(StatusCode::FORBIDDEN, "invalid_ref_dir", "ref/ 必须是工作区内的真实目录（拒绝符号链接或非目录）");
    if meta.file_type().is_symlink() || !meta.is_dir() { return Err(bad()); }
    let (Ok(rt), Ok(rr)) = (fs::canonicalize(target_dir), fs::canonicalize(&ref_abs)) else { return Err(bad()); };
    if rr != rt.join("ref") { return Err(bad()); }
    Ok((true, ref_abs))
}
fn allocate_bak_dir(target_dir: &Path) -> Result<(bool, PathBuf, String), (StatusCode, Value)> {
    let (ref_existed, ref_abs) = validate_ref_dir(target_dir)?;
    let base = format!("bak-{}", Utc::now().format("%Y%m%d-%H%M%S"));
    let (mut name, mut idx) = (base.clone(), 2u32);
    while ref_abs.join(&name).exists() { name = format!("{base}-{idx}"); idx += 1; }
    let bak_abs = ref_abs.join(&name);
    fs::create_dir_all(&bak_abs).map_err(|e| api_err(StatusCode::INTERNAL_SERVER_ERROR, "bak_move_failed", e.to_string()))?;
    Ok((ref_existed, bak_abs, format!("ref/{name}")))
}
fn try_remove_empty_dir(p: &Path) { if fs::read_dir(p).is_ok_and(|mut rd| rd.next().is_none()) { let _ = fs::remove_dir(p); } }
struct BakMove { moved: Vec<String>, bak_abs: Option<PathBuf>, bak_rel: Option<String>, ref_existed: bool }
fn move_contents_to_bak(target_dir: &Path) -> Result<BakMove, (StatusCode, Value)> {
    let movable: Vec<String> = list_sorted_entries(target_dir).into_iter().filter(|e| e != "ref").collect();
    let (ref_existed, ref_abs) = validate_ref_dir(target_dir)?;
    if movable.is_empty() { return Ok(BakMove { moved: Vec::new(), bak_abs: None, bak_rel: None, ref_existed }); }
    let (_, bak_abs, bak_rel) = allocate_bak_dir(target_dir)?;
    let mut moved = Vec::new();
    for entry in &movable {
        if let Err(e) = fs::rename(target_dir.join(entry), bak_abs.join(entry)) {
            let mut rb = true;
            for prev in moved.iter().rev() { if fs::rename(bak_abs.join(prev), target_dir.join(prev)).is_err() { rb = false; } }
            try_remove_empty_dir(&bak_abs);
            if !ref_existed { try_remove_empty_dir(&ref_abs); }
            return Err((StatusCode::INTERNAL_SERVER_ERROR, json!({ "ok": false, "code": "bak_move_failed", "error": e.to_string(), "rolledBack": rb, "normalizedDir": target_dir.to_string_lossy() })));
        }
        moved.push(entry.clone());
    }
    Ok(BakMove { moved, bak_abs: Some(bak_abs), bak_rel: Some(bak_rel), ref_existed })
}

fn restore_from_bak_and_cleanup(target_dir: &Path, bak: &BakMove, created_paths: &[String], created_dir: bool) -> bool {
    let mut ok = true;
    for rel in created_paths.iter().filter(|r| !r.is_empty() && *r != "ref" && !r.starts_with("ref/")) {
        let abs = lexical_resolve(&target_dir.join(rel));
        if abs != target_dir && abs.starts_with(target_dir)
            && (if abs.is_dir() { fs::remove_dir_all(&abs) } else { fs::remove_file(&abs) }).is_err() && abs.exists() { ok = false; }
    }
    if let Some(bak_abs) = &bak.bak_abs {
        let _ = fs::create_dir_all(target_dir);
        for entry in bak.moved.iter().rev().filter(|e| *e != "ref") {
            let (src, dst) = (bak_abs.join(entry), target_dir.join(entry));
            if fs::symlink_metadata(&src).is_ok() && (fs::symlink_metadata(&dst).is_ok() || fs::rename(&src, &dst).is_err()) { ok = false; }
        }
        try_remove_empty_dir(bak_abs);
    }
    if !bak.ref_existed { try_remove_empty_dir(&target_dir.join("ref")); }
    if created_dir { try_remove_empty_dir(target_dir); }
    ok
}

fn copy_dir_recursive(src: &Path, dst: &Path) -> std::io::Result<()> {
    fs::create_dir_all(dst)?;
    for entry in fs::read_dir(src)? { let entry = entry?; let (s, d) = (entry.path(), dst.join(entry.file_name())); if s.is_dir() { copy_dir_recursive(&s, &d)?; } else { fs::copy(&s, &d)?; } }
    Ok(())
}
fn dir_trees_equal(a: &Path, b: &Path) -> bool {
    let (Ok(ma), Ok(mb)) = (fs::symlink_metadata(a), fs::symlink_metadata(b)) else { return false; };
    if ma.is_file() && mb.is_file() { return fs::read_to_string(a).ok().zip(fs::read_to_string(b).ok()).is_some_and(|(ta, tb)| normalize_eol(&ta) == normalize_eol(&tb)); }
    ma.is_dir() && mb.is_dir() && { let (ea, eb) = (list_sorted_entries(a), list_sorted_entries(b)); ea == eb && ea.iter().all(|n| dir_trees_equal(&a.join(n), &b.join(n))) }
}
struct SwapResult {
    bak_rel: Option<String>, bak_abs: Option<PathBuf>, agents_md_signed: bool, ref_existed: bool,
    agents_existed: bool, agents_orig: Option<Vec<u8>>, claude_existed: bool, claude_orig: Option<Vec<u8>>, moved_files: Vec<String>,
}
impl SwapResult {
    fn rollback(&self, target_dir: &Path) {
        for name in &self.moved_files {
            if let Some(bak) = &self.bak_abs && bak.join(name).exists() { let _ = fs::remove_file(target_dir.join(name)); let _ = fs::rename(bak.join(name), target_dir.join(name)); }
        }
        for (name, existed, orig) in [("AGENTS.md", self.agents_existed, &self.agents_orig), ("CLAUDE.md", self.claude_existed, &self.claude_orig)] {
            if !self.moved_files.iter().any(|n| n == name) {
                match (existed, orig) { (true, Some(b)) => { let _ = fs::write(target_dir.join(name), b); } (false, _) => { let _ = fs::remove_file(target_dir.join(name)); } _ => {} }
            }
        }
        if let Some(bak) = &self.bak_abs { try_remove_empty_dir(bak); }
        if !self.ref_existed { try_remove_empty_dir(&target_dir.join("ref")); }
    }
}

fn swap_agents_and_claude_md(target_dir: &Path, target_kind: &str, tpl_dir: &Path) -> Result<SwapResult, (StatusCode, Value)> {
    let target_content = if target_kind == "chat" {
        fs::read_to_string(tpl_dir.join("AGENTS.chat.md")).unwrap_or_else(|_| derive_agents_md_for_templates(tpl_dir).map(|d| format!("{CHAT_AGENTS_HEADER}{d}")).unwrap_or_else(|_| CHAT_AGENTS_FALLBACK.into()))
    } else {
        derive_agents_md_for_templates(tpl_dir).map_err(|e| api_err(StatusCode::INTERNAL_SERVER_ERROR, "swap_failed", e.to_string()))?
    };
    let standard_claude = fs::read_to_string(tpl_dir.join("CLAUDE.md")).unwrap_or_else(|_| "@AGENTS.md\n".into());
    let (ap, cp) = (target_dir.join("AGENTS.md"), target_dir.join("CLAUDE.md"));
    let (ao, co) = (fs::read(&ap).ok(), fs::read(&cp).ok());
    let signed = agents_signature_info(target_dir, tpl_dir).0;
    let mut res = SwapResult {
        bak_rel: None, bak_abs: None, agents_md_signed: signed, ref_existed: fs::symlink_metadata(target_dir.join("ref")).is_ok(),
        agents_existed: fs::symlink_metadata(&ap).is_ok(), agents_orig: ao.clone(), claude_existed: fs::symlink_metadata(&cp).is_ok(), claude_orig: co.clone(), moved_files: Vec::new(),
    };
    let ensure_bak = |r: &mut SwapResult| -> Result<PathBuf, (StatusCode, Value)> {
        if let Some(p) = &r.bak_abs { return Ok(p.clone()); }
        let (_, abs, rel) = allocate_bak_dir(target_dir)?;
        r.bak_abs = Some(abs.clone()); r.bak_rel = Some(rel);
        Ok(abs)
    };
    let swap_one = |r: &mut SwapResult, path: &Path, name: &str, existed: bool, needs_bak: bool, content: &str| -> Result<(), (StatusCode, Value)> {
        if existed && needs_bak {
            let bak = ensure_bak(r)?;
            fs::rename(path, bak.join(name)).map_err(|e| { r.rollback(target_dir); api_err(StatusCode::INTERNAL_SERVER_ERROR, "swap_failed", e.to_string()) })?;
            r.moved_files.push(name.into());
        }
        fs::write(path, content).map_err(|e| { r.rollback(target_dir); api_err(StatusCode::INTERNAL_SERVER_ERROR, "swap_failed", e.to_string()) })
    };
    let agents_existed = res.agents_existed;
    let claude_existed = res.claude_existed;
    if ao.as_deref().and_then(|b| std::str::from_utf8(b).ok()).is_none_or(|t| normalize_eol(t) != normalize_eol(&target_content)) {
        swap_one(&mut res, &ap, "AGENTS.md", agents_existed, !signed, &target_content)?;
    }
    if co.as_deref().and_then(|b| std::str::from_utf8(b).ok()).is_none_or(|t| normalize_eol(t) != normalize_eol(&standard_claude) && t.trim() != "@AGENTS.md") {
        swap_one(&mut res, &cp, "CLAUDE.md", claude_existed, true, &standard_claude)?;
    }
    let skills_dir = target_dir.join(".agents/skills");
    if target_kind == "chat" {
        for name in list_sorted_entries(&skills_dir).into_iter().filter(|n| n != "codinghub-chat") {
            let src = skills_dir.join(&name);
            let tpl = [tpl_dir.join("skills").join(&name), tpl_dir.join("m/skills").join(&name)].into_iter().find(|p| p.is_dir());
            if tpl.is_some_and(|t| dir_trees_equal(&src, &t)) { let _ = fs::remove_dir_all(&src); }
            else if let Ok(bak) = ensure_bak(&mut res) { let d = bak.join(".agents/skills"); let _ = fs::create_dir_all(&d); let _ = fs::rename(&src, d.join(&name)); }
        }
        let chat_tpl = tpl_dir.join("skills/codinghub-chat");
        if chat_tpl.is_dir() { let d = skills_dir.join("codinghub-chat"); let _ = fs::remove_dir_all(&d); let _ = copy_dir_recursive(&chat_tpl, &d); }
    } else {
        let _ = fs::remove_dir_all(skills_dir.join("codinghub-chat"));
        let members = parse_workspace_roster(target_dir).0;
        let mut desired = vec!["codinghub-discipline", "codinghub-leader"];
        if members.iter().any(|m| m.position == "supervisor") { desired.push("codinghub-supervisor"); }
        if members.iter().any(|m| m.position == "verifier") { desired.push("codinghub-verifier"); }
        for name in desired {
            let tpl = if name == "codinghub-discipline" { tpl_dir.join("skills").join(name) } else { tpl_dir.join("m/skills").join(name) };
            if tpl.is_dir() { let d = skills_dir.join(name); let _ = fs::remove_dir_all(&d); let _ = copy_dir_recursive(&tpl, &d); }
        }
    }
    Ok(res)
}

fn init_project_first_step(target_dir: &Path, tpl_dir: &Path, projects_path: &Path) -> Result<(), (StatusCode, Value)> {
    if target_dir.join("ledger").exists() {
        return Err((StatusCode::CONFLICT, json!({ "ok": false, "code": "already_initialized", "error": "目标已有 ledger/（已初始化项目）——拒绝覆盖", "dir": target_dir.to_string_lossy() })));
    }
    let dir_s = target_dir.to_string_lossy().into_owned();
    let leader = RosterMember::new("leader", "leader", "—", "—", "—", &dir_s, "—", "local", "⚪", "未绑定会话");
    let pf = |p: &str, s: String| PlanFile { path: p.into(), source: s, note: String::new() };
    let t = |rel: &str| tpl_dir.join(rel).to_string_lossy().into_owned();
    let mut files = vec![pf("AGENTS.md", "generate:agents-md".into()), pf("CLAUDE.md", t("CLAUDE.md"))];
    for (name, _) in LEDGER_HEADERS { files.push(PlanFile { path: format!("ledger/{name}"), source: format!("text:{name}"), note: String::new() }); }
    for (p, s) in [
        ("ledger/archive/.keep", "text:".into()), ("ledger/roster.md", "generate:roster".into()),
        ("work/stages/_template/contract.md", t("work/stages/_template/contract.md")), ("work/stages/_template/execution.md", t("work/stages/_template/execution.md")),
        ("work/stages/_template/submission.md", t("work/stages/_template/submission.md")), (".agents/skills/codinghub-discipline", t("skills/codinghub-discipline")),
        ("repo", "mkdir:repo".into()), ("work/handoffs/leader/archive/.keep", "text:".into()),
        (".agents/skills/codinghub-leader", t("m/skills/codinghub-leader")), (".agents/skills/codinghub-supervisor", t("m/skills/codinghub-supervisor")),
        (".agents/skills/codinghub-verifier", t("m/skills/codinghub-verifier")), ("work/coordination/README.md", t("m/work/coordination-README.md")),
        ("work/status/README.md", t("m/work/status-README.md")), ("work/verification/README.md", t("m/work/verification-README.md")), (".gitignore", "gitignore:guard".into()),
    ] { files.push(pf(p, s)); }
    let plan = ScaffoldPlan {
        is_unsafe: false, reason: None, mode: "M".into(), full_access: true, verifier_mode: "leader".into(),
        members: vec![leader], files, templates_dir: tpl_dir.to_path_buf(), scripts_src: None, subcli_config: None,
        subclis: Vec::new(), seat_envs: Vec::new(), skip_registry: true, registry_path: Some(projects_path.to_path_buf()), backup_dir: None, agents_source: None,
    };
    fs::create_dir_all(target_dir).map_err(|e| api_err(StatusCode::INTERNAL_SERVER_ERROR, "init_failed", e.to_string()))?;
    codinghub_scaffold::apply_plan(&plan, target_dir).map_err(|e| api_err(StatusCode::INTERNAL_SERVER_ERROR, "init_failed", e.to_string()))?;
    register_project(&dir_s, Some("M"), projects_path).map_err(|e| api_err(StatusCode::INTERNAL_SERVER_ERROR, "init_failed", e.to_string()))?;
    Ok(())
}

fn check_downgrade_blockers(dir: &Path, snapshot: &[Value]) -> Option<(&'static str, String)> {
    for ent in fs::read_dir(dir.join("work/handoffs")).into_iter().flatten().filter_map(Result::ok).filter(|e| e.path().is_dir()) {
        let seat = ent.file_name().to_string_lossy().into_owned();
        let (lock_path, legacy) = (ent.path().join(".rotate.lock"), ent.path().join(".rotating"));
        if lock_path.exists() {
            let lock = fs::read_to_string(&lock_path).ok().and_then(|s| serde_json::from_str::<Value>(&s).ok());
            let pid_dead = lock.as_ref().and_then(|v| v.get("pid").and_then(Value::as_i64)).is_some_and(|p| p > 0 && unsafe { libc::kill(p as libc::pid_t, 0) != 0 });
            if lock.as_ref().is_none_or(|v| v.get("blocked") == Some(&json!(true)) || v.get("phase").and_then(Value::as_str) == Some("rotate_failed")) || pid_dead {
                let _ = fs::remove_file(&lock_path); let _ = fs::remove_file(&legacy);
            } else { return Some(("rotating", format!("席位 {seat} 处于重生中，暂不可降级"))); }
        } else if legacy.exists() { return Some(("rotating", format!("席位 {seat} 处于重生中，暂不可降级"))); }
    }
    for m in parse_workspace_roster(dir).0 {
        if let Some(hc) = m.hc_term.as_deref() && let Some(t) = find_terminal(hc, snapshot) {
            let life = t.get("labels").and_then(|l| l.get("codinghub.lifecycle").or_else(|| l.get("lifecycle"))).or_else(|| t.get("lifecycle")).and_then(Value::as_str).unwrap_or("");
            if life == "rotating" { return Some(("rotating", format!("席位 {} 处于重生中，暂不可降级", m.name))); }
        }
    }
    for ent in fs::read_dir(dir.join("work/subcli/jobs")).into_iter().flatten().filter_map(Result::ok) {
        if let Some(v) = fs::read_to_string(ent.path().join("meta.json")).ok().and_then(|s| serde_json::from_str::<Value>(&s).ok())
            && ["status", "state", "phase"].iter().any(|k| v.get(*k).and_then(Value::as_str) == Some("running"))
        { return Some(("subcli_running", format!("项目有 subcli 任务正在运行（{}），暂不可降级", ent.file_name().to_string_lossy()))); }
    }
    for ent in fs::read_dir(dir.join("work/mail")).into_iter().flatten().filter_map(Result::ok) {
        if fs::read_dir(ent.path().join("queue")).into_iter().flatten().filter_map(Result::ok).any(|f| f.file_name().to_string_lossy().ends_with(".json")) {
            return Some(("mail_pending", format!("项目邮局有待投信件（{}），暂不可降级", ent.file_name().to_string_lossy())));
        }
    }
    None
}

fn bak_confirm_err(entries: &[String], entry_count: usize, dir: &str, has_proj: bool, signed: bool, swap_only: bool) -> (StatusCode, Value) {
    (StatusCode::CONFLICT, json!({ "ok": false, "code": "bak_confirm_required", "error": "目标目录非空，确认后将把现有内容移入 ref/bak-* 备份", "entries": entries, "entryCount": entry_count, "normalizedDir": dir, "hasProjectStructure": has_proj, "agentsMdSigned": signed, "swapOnly": swap_only }))
}
fn workspace_ok_json(ws: &WorkspaceRecord, swap_info: Option<(bool, bool)>) -> Value {
    let mut v = serde_json::to_value(ws).unwrap_or_else(|_| json!({}));
    if let Some(m) = v.as_object_mut() {
        m.insert("ok".into(), json!(true));
        m.insert("workspace".into(), serde_json::to_value(ws).unwrap_or_else(|_| json!({})));
        if let Some((swap_only, signed)) = swap_info { m.insert("swapOnly".into(), json!(swap_only)); m.insert("agentsMdSigned".into(), json!(signed)); }
    }
    v
}

#[allow(clippy::too_many_arguments)]
fn provision_dir_and_init(
    dir_path: &Path, exists: bool, non_empty: bool, confirm_bak: bool, is_project: bool,
    tpl_dir: &Path, proj_path: &Path, commit: impl FnOnce(Option<String>) -> Result<Value, String>,
) -> (StatusCode, Value, Option<String>) {
    let dir_s = dir_path.to_string_lossy().into_owned();
    let created_dir = !exists;
    let bak = if created_dir {
        if let Err(e) = fs::create_dir_all(dir_path) { return (StatusCode::INTERNAL_SERVER_ERROR, err_val("init_failed", e.to_string()), None); }
        BakMove { moved: Vec::new(), bak_abs: None, bak_rel: None, ref_existed: false }
    } else if non_empty && confirm_bak {
        match move_contents_to_bak(dir_path) { Ok(b) => b, Err((st, v)) => return (st, v, None) }
    } else {
        BakMove { moved: Vec::new(), bak_abs: None, bak_rel: None, ref_existed: fs::symlink_metadata(dir_path.join("ref")).is_ok() }
    };
    let before: HashSet<String> = list_sorted_entries(dir_path).into_iter().filter(|e| e != "ref").collect();
    let created_now = || -> Vec<String> { list_sorted_entries(dir_path).into_iter().filter(|e| e != "ref" && !before.contains(e)).collect() };
    if is_project && let Err((st, mut v)) = init_project_first_step(dir_path, tpl_dir, proj_path) {
        let _ = unregister_project(&dir_s, proj_path);
        let rb = restore_from_bak_and_cleanup(dir_path, &bak, &created_now(), created_dir);
        if let Some(m) = v.as_object_mut() { m.insert("rolledBack".into(), json!(rb)); }
        return (st, v, None);
    }
    match commit(bak.bak_rel.clone()) {
        Ok(val) => (StatusCode::OK, val, is_project.then_some(dir_s)),
        Err(e) => {
            if is_project { let _ = unregister_project(&dir_s, proj_path); }
            let rb = restore_from_bak_and_cleanup(dir_path, &bak, &created_now(), created_dir);
            (StatusCode::INTERNAL_SERVER_ERROR, json!({ "ok": false, "code": "write_failed", "error": e, "rolledBack": rb }), None)
        }
    }
}

async fn finish_locked(state: &PortalState, locked: Result<(StatusCode, Value, Option<String>), String>) -> Response {
    match locked {
        Ok((st, val, tick_dir)) => {
            if let Some(d) = tick_dir { let _ = state.rpc.call("watchdog.tick", json!({ "projectRoot": d, "dir": d }), 5_000).await; }
            json_resp(st, val)
        }
        Err(e) => json_resp(StatusCode::INTERNAL_SERVER_ERROR, err_val("internal_error", e)),
    }
}
async fn list_workspaces(State(state): State<Arc<PortalState>>, headers: HeaderMap) -> Response {
    if let Err(r) = guard_request(&state, &headers, false, false).await { return r; }
    let _ = reconcile_with_projects(&state);
    let snapshot = live_terminals_snapshot(&state).await;
    let mut list = read_store_unlocked(&workspaces_file_path(&state), &state).workspaces;
    list.sort_by(|a, b| (!a.pinned).cmp(&(!b.pinned)).then_with(|| a.order.cmp(&b.order)).then_with(|| a.created_at.cmp(&b.created_at)));
    let workspaces: Vec<Value> = list.into_iter().map(|ws| {
        let p = Path::new(&ws.dir);
        let mut obj = serde_json::to_value(&ws).unwrap_or_else(|_| json!({}));
        if let Some(m) = obj.as_object_mut() {
            m.insert("health".into(), json!(if p.exists() { "ok" } else { "missing" }));
            if ws.kind == "project" { m.insert("rosterHash".into(), json!(fs::read(p.join("ledger/roster.md")).ok().map(|b| sha256_hex(&b)))); m.insert("members".into(), json!(enrich_members(p, &snapshot))); }
        }
        obj
    }).collect();
    json_resp(StatusCode::OK, json!({ "workspaces": workspaces }))
}
async fn preflight_workspace(State(state): State<Arc<PortalState>>, headers: HeaderMap, bytes: Bytes) -> Response {
    if let Err(r) = guard_request(&state, &headers, true, false).await { return r; }
    let body = match parse_json_body(&bytes, MAX_BODY_BYTES) { Ok(v) => v, Err(r) => return r };
    let store = read_store_unlocked(&workspaces_file_path(&state), &state);
    match run_preflight(&body, &store.workspaces, &state) {
        Ok(pf) => json_resp(StatusCode::OK, json!({ "ok": true, "normalizedDir": pf.normalized_dir, "exists": pf.exists, "empty": pf.empty, "entries": pf.entries, "entryCount": pf.entry_count, "registered": pf.registered, "conflict": pf.conflict, "hasProjectStructure": pf.has_project_structure, "agentsMdSigned": pf.agents_md_signed, "swapOnly": pf.has_project_structure })),
        Err((st, v)) => json_resp(st, v),
    }
}

async fn create_workspace(State(state): State<Arc<PortalState>>, headers: HeaderMap, bytes: Bytes) -> Response {
    if let Err(r) = guard_request(&state, &headers, true, false).await { return r; }
    let body = match parse_json_body(&bytes, MAX_BODY_BYTES) { Ok(v) => v, Err(r) => return r };
    let kind = body.get("kind").and_then(Value::as_str).unwrap_or("");
    if kind != "chat" && kind != "project" { return json_resp(StatusCode::BAD_REQUEST, err_val("invalid_kind", "kind 必须为 chat 或 project")); }
    let (confirm_bak, reuse_project) = (body.get("confirmBak") == Some(&json!(true)), body.get("reuseProject") == Some(&json!(true)));
    let (ws_path, proj_path) = (workspaces_file_path(&state), projects_file_path(&state));
    let tpl_dir = match resolve_templates_dir_checked(&state) {
        Ok(p) => p,
        Err(e) => return json_resp(StatusCode::INTERNAL_SERVER_ERROR, json!({ "ok": false, "code": "templates_missing", "error": e })),
    };
    let locked = with_workspaces_file_lock(&ws_path, || {
        let mut store = read_store_unlocked(&ws_path, &state);
        let pf = match run_preflight(&body, &store.workspaces, &state) { Ok(p) => p, Err((st, v)) => return (st, v, None) };
        if let Some(c) = pf.conflict {
            return (StatusCode::CONFLICT, json!({ "ok": false, "code": "workspace_conflict", "error": format!("路径与已登记工作区冲突（{c}）：{}", pf.registered.as_deref().unwrap_or("")), "conflict": c, "registered": pf.registered, "normalizedDir": pf.normalized_dir, "entries": pf.entries, "entryCount": pf.entry_count }), None);
        }
        let dir = pf.normalized_dir.clone();
        let dir_path = Path::new(&dir);
        let name = body.get("name").and_then(Value::as_str).map(str::trim).filter(|s| !s.is_empty()).map(ToOwned::to_owned).unwrap_or_else(|| basename_or(&dir));
        let ids: HashSet<String> = store.workspaces.iter().map(|w| w.id.clone()).collect();
        let ord = next_order(&store.workspaces);
        let make_rec = |baks: Vec<String>| WorkspaceRecord { id: generate_id(&ids), dir: dir.clone(), name: name.clone(), kind: kind.into(), pinned: false, order: ord, created_at: now_iso(), kind_changed_at: None, baks };
        if reuse_project {
            if !(kind == "project" && pf.has_project_structure) { return (StatusCode::CONFLICT, json!({ "ok": false, "code": "project_structure_missing", "error": "复用已有项目须为 project 且目录已具备项目结构（AGENTS.md 与 ledger/roster.md）", "normalizedDir": dir }), None); }
            if let Err(e) = register_project(&dir, Some("M"), &proj_path) { return (StatusCode::INTERNAL_SERVER_ERROR, err_val("register_failed", e.to_string()), None); }
            let rec = make_rec(Vec::new());
            store.workspaces.push(rec.clone());
            if let Err(e) = write_store_unlocked(&ws_path, &store) { let _ = unregister_project(&dir, &proj_path); return (StatusCode::INTERNAL_SERVER_ERROR, err_val("write_failed", e), None); }
            return (StatusCode::OK, workspace_ok_json(&rec, None), Some(dir));
        }
        if pf.exists && !pf.empty && !confirm_bak {
            let (st, v) = bak_confirm_err(&pf.entries, pf.entry_count, &dir, pf.has_project_structure, pf.agents_md_signed, pf.has_project_structure);
            return (st, v, None);
        }
        if kind == "chat" && pf.has_project_structure && confirm_bak {
            let swap = match swap_agents_and_claude_md(dir_path, "chat", &tpl_dir) { Ok(s) => s, Err((st, v)) => return (st, v, None) };
            let rec = make_rec(swap.bak_rel.clone().into_iter().collect());
            store.workspaces.push(rec.clone());
            if let Err(e) = write_store_unlocked(&ws_path, &store) { swap.rollback(dir_path); return (StatusCode::INTERNAL_SERVER_ERROR, err_val("write_failed", e), None); }
            return (StatusCode::OK, workspace_ok_json(&rec, Some((true, swap.agents_md_signed))), None);
        }
        provision_dir_and_init(dir_path, pf.exists, !pf.empty, confirm_bak, kind == "project", &tpl_dir, &proj_path, |bak_rel| {
            let rec = make_rec(bak_rel.into_iter().collect());
            store.workspaces.push(rec.clone());
            write_store_unlocked(&ws_path, &store)?;
            Ok(workspace_ok_json(&rec, None))
        })
    });
    finish_locked(&state, locked).await
}

async fn update_workspace(State(state): State<Arc<PortalState>>, headers: HeaderMap, AxumPath(id): AxumPath<String>, bytes: Bytes) -> Response {
    if let Err(r) = guard_request(&state, &headers, true, false).await { return r; }
    let body = match parse_json_body(&bytes, MAX_BODY_BYTES) { Ok(v) => v, Err(r) => return r };
    let ws_path = workspaces_file_path(&state);
    match with_workspaces_file_lock(&ws_path, || {
        let mut store = read_store_unlocked(&ws_path, &state);
        let Some(ws) = store.workspaces.iter_mut().find(|w| w.id == id) else { return api_err(StatusCode::NOT_FOUND, "not_found", "工作区不存在"); };
        if let Some(v) = body.get("name") { let Some(s) = v.as_str().map(str::trim).filter(|s| !s.is_empty()) else { return api_err(StatusCode::BAD_REQUEST, "invalid_name", "name 不能为空"); }; ws.name = s.into(); }
        if let Some(v) = body.get("pinned") { let Some(b) = v.as_bool() else { return api_err(StatusCode::BAD_REQUEST, "invalid_pinned", "pinned 必须为布尔值"); }; ws.pinned = b; }
        if let Some(v) = body.get("order") { let Some(n) = v.as_i64() else { return api_err(StatusCode::BAD_REQUEST, "invalid_order", "order 必须为有限数字"); }; ws.order = n; }
        let updated = ws.clone();
        if let Err(e) = write_store_unlocked(&ws_path, &store) { return api_err(StatusCode::INTERNAL_SERVER_ERROR, "write_failed", e); }
        (StatusCode::OK, workspace_ok_json(&updated, None))
    }) {
        Ok((st, v)) => json_resp(st, v),
        Err(e) => json_resp(StatusCode::INTERNAL_SERVER_ERROR, err_val("internal_error", e)),
    }
}

async fn change_workspace_kind(State(state): State<Arc<PortalState>>, headers: HeaderMap, AxumPath(id): AxumPath<String>, bytes: Bytes) -> Response {
    if let Err(r) = guard_request(&state, &headers, true, false).await { return r; }
    let body = match parse_json_body(&bytes, MAX_BODY_BYTES) { Ok(v) => v, Err(r) => return r };
    let target_kind = body.get("kind").and_then(Value::as_str).unwrap_or("");
    if target_kind != "chat" && target_kind != "project" { return json_resp(StatusCode::BAD_REQUEST, err_val("invalid_kind", "kind 必须为 chat 或 project")); }
    let (confirm_bak, force, reuse_project) = (body.get("confirmBak") == Some(&json!(true)), body.get("force") == Some(&json!(true)), body.get("reuseProject") == Some(&json!(true)));
    let snapshot = live_terminals_snapshot(&state).await;
    let (ws_path, proj_path) = (workspaces_file_path(&state), projects_file_path(&state));
    let tpl_dir = match resolve_templates_dir_checked(&state) {
        Ok(p) => p,
        Err(e) => return json_resp(StatusCode::INTERNAL_SERVER_ERROR, json!({ "ok": false, "code": "templates_missing", "error": e })),
    };
    let locked = with_workspaces_file_lock(&ws_path, || {
        let mut store = read_store_unlocked(&ws_path, &state);
        let Some(idx) = store.workspaces.iter().position(|w| w.id == id) else { return (StatusCode::NOT_FOUND, err_val("not_found", "工作区不存在"), None); };
        if store.workspaces[idx].kind == target_kind { return (StatusCode::OK, workspace_ok_json(&store.workspaces[idx], None), None); }
        let dir = store.workspaces[idx].dir.clone();
        let dir_path = Path::new(&dir);
        let all = if dir_path.is_dir() { list_sorted_entries(dir_path) } else { Vec::new() };
        let (entry_count, entries): (usize, Vec<String>) = (all.len(), all.into_iter().take(20).collect());

        if store.workspaces[idx].kind == "chat" {
            let has_proj = dir_path.join("AGENTS.md").is_file() && dir_path.join("ledger/roster.md").is_file();
            let has_roster = dir_path.join("ledger/roster.md").is_file();
            let (signed, chat_signed) = agents_signature_info(dir_path, &tpl_dir);
            if reuse_project || has_proj || has_roster {
                if reuse_project && !has_proj { return (StatusCode::CONFLICT, err_val("incomplete_project_structure", "目标目录缺少完整 CodingHub 项目结构（须同时存在 AGENTS.md 与 ledger/roster.md），无法沿用"), None); }
                if !reuse_project && !confirm_bak { let (st, v) = bak_confirm_err(&entries, entry_count, &dir, true, signed, true); return (st, v, None); }
                let swap = if !reuse_project || chat_signed {
                    match swap_agents_and_claude_md(dir_path, "project", &tpl_dir) { Ok(s) => Some(s), Err((st, v)) => return (st, v, None) }
                } else { None };
                if let Err(e) = register_project(&dir, Some("M"), &proj_path) { if let Some(s) = &swap { s.rollback(dir_path); } return (StatusCode::INTERNAL_SERVER_ERROR, err_val("register_failed", e.to_string()), None); }
                if let Some(b) = swap.as_ref().and_then(|s| s.bak_rel.clone()) { store.workspaces[idx].baks.push(b); }
                store.workspaces[idx].kind = "project".into();
                if swap.is_some() { store.workspaces[idx].kind_changed_at = Some(now_iso()); }
                if let Err(e) = write_store_unlocked(&ws_path, &store) {
                    let _ = unregister_project(&dir, &proj_path);
                    if let Some(s) = &swap { s.rollback(dir_path); }
                    return (StatusCode::INTERNAL_SERVER_ERROR, err_val("write_failed", e), None);
                }
                let mut v = workspace_ok_json(&store.workspaces[idx], swap.as_ref().map(|s| (true, s.agents_md_signed)));
                if reuse_project && let Some(m) = v.as_object_mut() { m.insert("reusedProject".into(), json!(true)); }
                return (StatusCode::OK, v, Some(dir));
            }
            if entry_count > 0 && !confirm_bak { let (st, v) = bak_confirm_err(&entries, entry_count, &dir, false, signed, false); return (st, v, None); }
            return provision_dir_and_init(dir_path, dir_path.exists(), entry_count > 0, confirm_bak, true, &tpl_dir, &proj_path, |bak_rel| {
                if let Some(b) = bak_rel { store.workspaces[idx].baks.push(b); }
                store.workspaces[idx].kind = "project".into();
                store.workspaces[idx].kind_changed_at = Some(now_iso());
                write_store_unlocked(&ws_path, &store)?;
                Ok(workspace_ok_json(&store.workspaces[idx], None))
            });
        }

        if !force { return (StatusCode::CONFLICT, err_val("force_required", "降级为普通文件夹须显式确认 force"), None); }
        if let Some((code, reason)) = check_downgrade_blockers(dir_path, &snapshot) { return (StatusCode::CONFLICT, json!({ "ok": false, "code": code, "error": reason, "reason": reason }), None); }
        let signed = agents_signature_info(dir_path, &tpl_dir).0;
        if !confirm_bak { let (st, v) = bak_confirm_err(&entries, entry_count, &dir, true, signed, true); return (st, v, None); }
        let _ = self_heal_and_clear_rotate_locks(dir_path, "", None);
        let swap = match swap_agents_and_claude_md(dir_path, "chat", &tpl_dir) { Ok(s) => s, Err((st, v)) => return (st, v, None) };
        if let Err(e) = unregister_project(&dir, &proj_path) { swap.rollback(dir_path); return (StatusCode::INTERNAL_SERVER_ERROR, err_val("unregister_failed", e.to_string()), None); }
        if let Some(b) = &swap.bak_rel { store.workspaces[idx].baks.push(b.clone()); }
        store.workspaces[idx].kind = "chat".into();
        store.workspaces[idx].kind_changed_at = Some(now_iso());
        if let Err(e) = write_store_unlocked(&ws_path, &store) { let _ = register_project(&dir, Some("M"), &proj_path); swap.rollback(dir_path); return (StatusCode::INTERNAL_SERVER_ERROR, err_val("write_failed", e), None); }
        (StatusCode::OK, workspace_ok_json(&store.workspaces[idx], Some((true, swap.agents_md_signed))), None)
    });
    finish_locked(&state, locked).await
}

async fn delete_workspace(State(state): State<Arc<PortalState>>, headers: HeaderMap, AxumPath(id): AxumPath<String>) -> Response {
    if let Err(r) = guard_request(&state, &headers, true, true).await { return r; }
    let (ws_path, proj_path) = (workspaces_file_path(&state), projects_file_path(&state));
    match with_workspaces_file_lock(&ws_path, || {
        let mut store = read_store_unlocked(&ws_path, &state);
        let Some(idx) = store.workspaces.iter().position(|w| w.id == id) else { return api_err(StatusCode::NOT_FOUND, "not_found", "工作区不存在"); };
        if store.workspaces[idx].kind == "project" {
            let _ = self_heal_and_clear_rotate_locks(Path::new(&store.workspaces[idx].dir), "", None);
            if let Err(e) = unregister_project(&store.workspaces[idx].dir, &proj_path) { return api_err(StatusCode::INTERNAL_SERVER_ERROR, "unregister_failed", e.to_string()); }
        }
        let removed = store.workspaces.remove(idx);
        if let Err(e) = write_store_unlocked(&ws_path, &store) {
            if removed.kind == "project" { let _ = register_project(&removed.dir, Some("M"), &proj_path); }
            return (StatusCode::INTERNAL_SERVER_ERROR, json!({ "ok": false, "code": "write_failed", "error": e, "id": removed.id, "dir": removed.dir }));
        }
        (StatusCode::OK, json!({ "ok": true, "deleted": true, "id": removed.id, "dir": removed.dir, "workspace": removed }))
    }) {
        Ok((st, v)) => json_resp(st, v),
        Err(e) => json_resp(StatusCode::INTERNAL_SERVER_ERROR, err_val("internal_error", e)),
    }
}

fn validate_seat_action(state: &PortalState, body: &Value, not_project_msg: &str) -> Result<(WorkspaceRecord, String, String), Response> {
    let ws_id = body.get("workspaceId").and_then(Value::as_str).unwrap_or("").trim().to_string();
    let Some(ws) = read_store_unlocked(&workspaces_file_path(state), state).workspaces.into_iter().find(|w| w.id == ws_id) else { return Err(json_resp(StatusCode::NOT_FOUND, json!({ "error": "工作区不存在", "code": "not_found", "workspaceId": ws_id }))); };
    if ws.kind != "project" { return Err(json_resp(StatusCode::BAD_REQUEST, json!({ "error": not_project_msg, "code": "not_project", "workspaceId": ws_id }))); }
    let name = body.get("name").and_then(Value::as_str).unwrap_or("").trim().to_string();
    if name.is_empty() || !name.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-') { return Err(json_resp(StatusCode::BAD_REQUEST, json!({ "error": "name 非法：仅允许 [A-Za-z0-9_-]+", "code": "invalid_name", "workspaceId": ws_id }))); }
    Ok((ws, ws_id, name))
}
async fn seat_revive(State(state): State<Arc<PortalState>>, headers: HeaderMap, bytes: Bytes) -> Response {
    if let Err(r) = guard_request(&state, &headers, true, false).await { return r; }
    let body = match parse_json_body(&bytes, MAX_BODY_BYTES) { Ok(v) => v, Err(r) => return r };
    let (ws, ws_id, name) = match validate_seat_action(&state, &body, "仅项目型工作区可恢复席位") { Ok(v) => v, Err(r) => return r };
    match state.rpc.call("seat.revive", json!({ "workspaceId": ws_id, "name": name, "projectRoot": ws.dir }), 60_000).await {
        Ok(res) => {
            let (stdout, stderr) = (res.get("stdout").and_then(Value::as_str).unwrap_or(""), res.get("stderr").and_then(Value::as_str).unwrap_or(""));
            let ok = res.get("ok").and_then(Value::as_bool).unwrap_or(false);
            let ec = res.get("exitCode").and_then(Value::as_i64).unwrap_or(if ok { 0 } else { 1 });
            if ok && ec == 0 { return json_resp(StatusCode::OK, json!({ "ok": true, "workspaceId": ws_id, "name": name, "exitCode": 0, "stdout": stdout, "stderr": stderr })); }
            let err = res.get("error").and_then(Value::as_str).unwrap_or(stderr).trim();
            let code = res.get("code").and_then(Value::as_str).filter(|s| !s.is_empty()).unwrap_or("revive_failed");
            json_resp(StatusCode::BAD_GATEWAY, json!({ "ok": false, "error": if err.is_empty() { "revive 执行失败" } else { err }, "code": code, "workspaceId": ws_id, "name": name, "exitCode": ec, "stdout": stdout, "stderr": stderr }))
        }
        Err(e) => json_resp(StatusCode::BAD_GATEWAY, json!({ "ok": false, "error": e.message, "code": if e.code.is_empty() { "revive_failed" } else { e.code.as_str() }, "workspaceId": ws_id, "name": name, "exitCode": e.exit_code.unwrap_or(-1), "stdout": "", "stderr": "" })),
    }
}
async fn rotate_cancel(State(state): State<Arc<PortalState>>, headers: HeaderMap, bytes: Bytes) -> Response {
    if let Err(r) = guard_request(&state, &headers, true, false).await { return r; }
    let body = match parse_json_body(&bytes, MAX_BODY_BYTES) { Ok(v) => v, Err(r) => return r };
    let (ws, ws_id, name) = match validate_seat_action(&state, &body, "仅项目型工作区可取消会话新生") { Ok(v) => v, Err(r) => return r };
    match state.rpc.call("rotate.cancel", json!({ "workspaceId": ws_id, "projectRoot": ws.dir, "dir": ws.dir, "name": name, "role": name }), 30_000).await {
        Ok(r) if r.get("ok") == Some(&json!(false)) => {
            let err = r.get("error").or_else(|| r.get("stderr")).and_then(Value::as_str).unwrap_or("").trim();
            json_resp(StatusCode::BAD_GATEWAY, json!({ "ok": false, "error": if err.is_empty() { "rotate.cancel 执行失败" } else { err }, "code": r.get("code").and_then(Value::as_str).unwrap_or("rotate_cancel_failed"), "workspaceId": ws_id, "name": name, "exitCode": r.get("exitCode").and_then(Value::as_i64).unwrap_or(-1), "stdout": r.get("stdout").and_then(Value::as_str).unwrap_or(""), "stderr": r.get("stderr").and_then(Value::as_str).unwrap_or("") }))
        }
        Ok(r) => json_resp(StatusCode::OK, json!({ "ok": true, "workspaceId": ws_id, "name": name, "stdout": r.get("stdout").or_else(|| r.get("output")).and_then(Value::as_str).unwrap_or("") })),
        Err(e) => {
            let is_passthrough = matches!(
                e.code.as_str(),
                "INVALID_PARAMS"
                    | "ROLE_FORBIDDEN"
                    | "SUBCLI_FORBIDDEN"
                    | "FORBIDDEN_VERIFIER_SUBCLI"
                    | "NOT_FOUND"
                    | "PROJECT_NOT_FOUND"
                    | "ETIMEDOUT"
                    | "ENOENT"
                    | "ECONNREFUSED"
                    | "ECONNRESET"
                    | "CORE_UNAVAILABLE"
                    | "E_CORE_SOCK_TEST_UNSET"
            );
            if !is_passthrough {
                let err_text = if e.message.trim().is_empty() { "rotate.cancel 执行失败" } else { e.message.trim() };
                return json_resp(StatusCode::BAD_GATEWAY, json!({
                    "ok": false,
                    "error": err_text,
                    "code": "rotate_cancel_failed",
                    "workspaceId": ws_id,
                    "name": name,
                    "exitCode": e.exit_code.unwrap_or(1),
                    "stdout": "",
                    "stderr": err_text,
                }));
            }
            let (status, code, error) = core_rpc_http_error(&e, "取消会话新生失败");
            let mut payload = json!({ "ok": false, "error": error, "code": code, "workspaceId": ws_id, "name": name });
            if status == StatusCode::GATEWAY_TIMEOUT && let Some(m) = payload.as_object_mut() { m.insert("timeout".into(), json!(true)); }
            json_resp(status, payload)
        }
    }
}
