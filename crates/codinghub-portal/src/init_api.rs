//! Portal initializer API routes (`/_init/api/{browse,project,save}`).
//!
//! Direct port of `initializer/src/server.mjs` (5497-5945), delegating allowlist,
//! project reading, member validation, roster rendering, runtime dirs, sync, and
//! watchdog registration to `codinghub_scaffold`, `codinghub_project`, and `codinghub_engines`.

use axum::body::Bytes;
use axum::extract::{Query, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::Response;
use axum::routing::{get, post};
use axum::Router;
use codinghub_engines::load_engine_capabilities;
use codinghub_project::path_util::lexical_resolve;
use codinghub_project::roster::{
    default_engine_specs, derive_verifier_mode, is_local_runtime, is_valid_subcli_name_pattern,
    member_name, normalize_seat_runtime, parse_roster, validate_subcli_rows, RosterMember,
    SubcliConfig, SubcliRow, SUBCLI_RESERVED_NAMES,
};
use codinghub_scaffold::allowlist::{
    for_browse_with_roots, for_save_file_with_roots, homedir_with_home, parse_allowed_roots_env,
};
use codinghub_scaffold::project::{read_project, ProjectInfo};
use codinghub_scaffold::render::{roster_md, RosterRenderOptions};
use codinghub_scaffold::scaffold::{
    ensure_member_runtime_dirs, register_watchdog_project, sha1_hex, sync_project,
    validate_unified_members, SyncOptions,
};
use serde::Deserialize;
use serde_json::{json, Map, Value};
use sha2::{Digest, Sha256};
use std::collections::{HashMap, HashSet};
use std::fmt::Write as _;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use crate::rotate_heal::{self_heal_and_clear_rotate_locks, with_project_save_lock, write_file_atomic};
use crate::{check_json_ct, check_same_origin, expand_home, json_resp, parse_json_body, PortalState};

const MAX_SAVE_BODY: usize = 1_048_576;
const MAX_BROWSE_DIRS: usize = 300;
const HOOK_KEYS: &[&str] = &["worktreeSeed", "worktreeSetup", "worktreeTeardown", "worktree_seed", "worktree_setup", "worktree_teardown"];

pub fn routes() -> Router<Arc<PortalState>> {
    Router::new()
        .route("/_init/api/browse", get(handle_browse))
        .route("/_init/api/project", get(handle_project))
        .route("/_init/api/save", post(handle_save))
}

#[derive(Debug, Deserialize)] struct BrowseQuery { path: Option<String> }
#[derive(Debug, Deserialize)] struct ProjectQuery { dir: Option<String> }
fn err_resp(status: StatusCode, msg: impl Into<String>) -> Response { json_resp(status, json!({ "error": msg.into() })) }
fn err_code(status: StatusCode, msg: impl Into<String>, code: &str) -> Response { json_resp(status, json!({ "error": msg.into(), "code": code })) }
fn home_dir(state: &PortalState) -> PathBuf { homedir_with_home(state.env_var("HOME").as_deref()) }
fn allowed_roots(state: &PortalState) -> Vec<PathBuf> {
    state.env_var("INITIALIZER_ALLOWED_ROOTS").map(|r| parse_allowed_roots_env(&r)).unwrap_or_else(|| vec![lexical_resolve(&home_dir(state))])
}

/// SHA-256 hex digest of `<project_dir>/ledger/roster.md` (mirrors `computeRosterHash`).
pub fn compute_roster_hash(project_dir: &Path) -> Option<String> {
    let raw = project_dir.to_string_lossy();
    if raw.trim().is_empty() || raw.contains('\0') { return None; }
    let bytes = std::fs::read(project_dir.join("ledger").join("roster.md")).ok()?;
    let mut hex = String::with_capacity(64);
    for b in Sha256::digest(&bytes) { let _ = write!(&mut hex, "{b:02x}"); }
    Some(hex)
}

const ENGINE_ORDER: &[&str] = &["claude", "codex", "agy", "zcode", "pi", "kimi", "opencode", "omp"];

fn subcli_capabilities_payload() -> (Value, Vec<String>, Vec<String>) {
    let (catalog, specs) = (load_engine_capabilities(None), default_engine_specs());
    let mut ordered_ids: Vec<&String> = Vec::with_capacity(catalog.len());
    for &known in ENGINE_ORDER {
        if let Some((id, _)) = catalog.get_key_value(known) {
            ordered_ids.push(id);
        }
    }
    for id in catalog.keys() {
        if !ENGINE_ORDER.contains(&id.as_str()) {
            ordered_ids.push(id);
        }
    }
    let (mut caps, mut clis, mut seats) = (Map::new(), Vec::new(), Vec::new());
    for id in ordered_ids {
        let cap = &catalog[id];
        let efforts = specs.get(id).and_then(|s| s.subcli.as_ref()).and_then(|s| s.efforts.clone());
        caps.insert(id.clone(), json!({
            "id": id, "canSpawn": cap.can_spawn_subcli,
            "canBeSubcli": cap.can_be_subcli, "efforts": efforts,
        }));
        if cap.can_be_subcli { clis.push(id.clone()); }
        if cap.seat { seats.push(id.clone()); }
    }
    (Value::Object(caps), clis, seats)
}

fn project_to_json(p: &ProjectInfo) -> Value {
    if !p.initialized { return json!({ "initialized": false }); }
    json!({
        "initialized": true,
        "dir": p.dir.as_ref().map(|d| d.to_string_lossy().into_owned()),
        "mode": p.mode, "fullAccess": p.full_access, "members": p.members,
        "roleDefs": p.role_defs, "subcliConfig": p.subcli_config,
        "subclis": p.subclis, "seatEnvs": p.seat_envs,
        "files": { "agentsMd": p.files.agents_md, "claudeMd": p.files.claude_md, "stagesTemplate": p.files.stages_template },
    })
}

async fn handle_browse(State(state): State<Arc<PortalState>>, headers: HeaderMap, Query(q): Query<BrowseQuery>) -> Response {
    if !state.auth.verify(&headers).await.authenticated {
        return err_code(StatusCode::UNAUTHORIZED, "未鉴权", "unauthorized");
    }
    let asked = expand_home(q.path.as_deref().filter(|s| !s.is_empty()).unwrap_or("~"), &state);
    let roots = allowed_roots(&state);
    let guard = for_browse_with_roots(&asked, &roots);
    if !guard.ok { return err_resp(StatusCode::FORBIDDEN, guard.reason.unwrap_or_default()); }
    let base = guard.resolved.unwrap_or(asked);
    if !base.exists() { return err_resp(StatusCode::BAD_REQUEST, format!("路径不存在: {}", base.display())); }
    let rd = match std::fs::read_dir(&base) {
        Ok(rd) => rd,
        Err(e) => return err_resp(StatusCode::BAD_REQUEST, format!("不可读: {e}")),
    };
    let mut dirs: Vec<String> = rd.filter_map(Result::ok)
        .filter(|e| e.file_type().map(|ft| ft.is_dir()).unwrap_or(false))
        .filter_map(|e| e.file_name().into_string().ok())
        .filter(|name| !name.starts_with('.'))
        .collect();
    dirs.sort();
    dirs.truncate(MAX_BROWSE_DIRS);
    let raw_parent = base.parent().map(Path::to_path_buf).unwrap_or_else(|| base.clone());
    let home_root = lexical_resolve(&home_dir(&state));
    let home_real = std::fs::canonicalize(&home_root).unwrap_or_else(|_| home_root.clone());
    let base_real = std::fs::canonicalize(&base).unwrap_or_else(|_| base.clone());
    let parent = if base == home_root || base == home_real || base_real == home_root
        || base_real == home_real || raw_parent == base || !for_browse_with_roots(&raw_parent, &roots).ok
    { None } else { Some(raw_parent.to_string_lossy().into_owned()) };
    json_resp(StatusCode::OK, json!({ "path": base.to_string_lossy(), "parent": parent, "dirs": dirs }))
}

async fn handle_project(State(state): State<Arc<PortalState>>, headers: HeaderMap, Query(q): Query<ProjectQuery>) -> Response {
    if !state.auth.verify(&headers).await.authenticated {
        return err_code(StatusCode::UNAUTHORIZED, "未鉴权", "unauthorized");
    }
    let dir = expand_home(q.dir.as_deref().filter(|s| !s.is_empty()).unwrap_or("~"), &state);
    let roots = allowed_roots(&state);
    let guard = for_browse_with_roots(&dir, &roots);
    if !guard.ok { return err_resp(StatusCode::FORBIDDEN, guard.reason.unwrap_or_default()); }
    let resolved = guard.resolved.unwrap_or(dir);
    if !resolved.exists() { return err_resp(StatusCode::BAD_REQUEST, format!("目录不存在: {}", resolved.display())); }
    let proj = match read_project(&resolved) {
        Ok(p) => p,
        Err(e) => return err_resp(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()),
    };
    let verifier_mode = if proj.initialized {
        parse_roster(&resolved).ok().map(|r| r.verifier_mode)
            .unwrap_or_else(|| derive_verifier_mode(&proj.members, None))
    } else { "leader".into() };
    let (caps, clis, seats) = subcli_capabilities_payload();
    let mut obj = match project_to_json(&proj) { Value::Object(m) => m, _ => Map::new() };
    obj.insert("verifierMode".into(), Value::String(verifier_mode));
    obj.insert("rosterHash".into(), json!(compute_roster_hash(&resolved)));
    obj.insert("subcliCapabilities".into(), caps);
    obj.insert("subcliClis".into(), json!(clis));
    obj.insert("seatEngines".into(), json!(seats));
    obj.insert("mode".into(), Value::String(proj.mode.as_deref().unwrap_or("M").into()));
    obj.insert("legacyModeS".into(), Value::Bool(proj.mode.as_deref() == Some("S")));
    json_resp(StatusCode::OK, Value::Object(obj))
}

fn value_has_newline(v: &Value) -> bool {
    match v {
        Value::String(s) => s.contains(['\r', '\n']),
        Value::Array(a) => a.iter().any(value_has_newline),
        Value::Object(m) => m.values().any(value_has_newline),
        _ => false,
    }
}

fn hook_sources(body: &Value) -> Vec<&Map<String, Value>> {
    let mut srcs = Vec::new();
    if let Some(o) = body.as_object() {
        srcs.push(o);
        if let Some(c) = o.get("subcliConfig").and_then(Value::as_object) { srcs.push(c); }
    }
    srcs
}

fn find_newline_in_worktree_hooks(body: &Value) -> Option<&'static str> {
    for src in hook_sources(body) {
        for &k in HOOK_KEYS {
            if src.get(k).is_some_and(value_has_newline) { return Some(k); }
        }
    }
    None
}

fn validate_worktree_seed_payload(body: &Value) -> Option<String> {
    for src in hook_sources(body) {
        for key in ["worktreeSeed", "worktree_seed"] {
            let Some(val) = src.get(key) else { continue };
            let Some(arr) = val.as_array() else {
                return Some(format!("{key} 必须为数组（每项形如 {{ mode: 'link'|'copy', path: '...' }}）"));
            };
            for (i, item) in arr.iter().enumerate() {
                let Some(obj) = item.as_object().filter(|m| !m.is_empty()) else {
                    return Some(format!("{key}[{i}] 必须为非空对象（每项形如 {{ mode: 'link'|'copy', path: '...' }}）"));
                };
                let mode = obj.get("mode").and_then(Value::as_str).unwrap_or("");
                if mode != "link" && mode != "copy" {
                    return Some(format!("{key}[{i}].mode 必须为 'link' 或 'copy'"));
                }
                let path = obj.get("path").and_then(Value::as_str).unwrap_or("");
                if path.trim().is_empty() { return Some(format!("{key}[{i}].path 必须为非空字符串")); }
                if path.contains("[object Object]") || path.contains(['\r', '\n', '·']) {
                    return Some(format!("{key}[{i}].path 包含非法字符"));
                }
            }
        }
    }
    None
}

fn clean_term(raw: Option<&str>) -> Option<&str> {
    raw.map(str::trim).filter(|t| !t.is_empty() && *t != "—")
}

fn normalize_live_engine(raw: &str) -> Option<String> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "" | "bash" | "zsh" | "sh" | "fish" => None,
        "claude-code" => Some("claude".into()),
        "antigravity" => Some("agy".into()),
        "kimi-code" | "kimi-cli" => Some("kimi".into()),
        other => Some(other.into()),
    }
}

fn build_by_term_ctx<'a>(raw: &[Value], existing: &'a [RosterMember]) -> (HashMap<String, &'a RosterMember>, HashMap<String, usize>, HashSet<String>) {
    let (mut existing_counts, mut by_term): (HashMap<String, usize>, HashMap<String, &'a RosterMember>) = (HashMap::new(), HashMap::new());
    for m in existing {
        if let Some(t) = clean_term(m.hc_term.as_deref()) {
            *existing_counts.entry(t.to_string()).or_default() += 1;
            by_term.entry(t.to_string()).or_insert(m);
        }
    }
    by_term.retain(|t, _| existing_counts.get(t) == Some(&1));
    let (mut raw_counts, mut raw_names): (HashMap<String, usize>, HashSet<String>) = (HashMap::new(), HashSet::new());
    for item in raw {
        if let Some(obj) = item.as_object() {
            let gs = |k: &str| obj.get(k).and_then(Value::as_str).map(str::trim).filter(|s| !s.is_empty());
            if let Some(n) = gs("name").or_else(|| gs("role")) { raw_names.insert(n.to_string()); }
            if let Some(t) = clean_term(gs("hcTerm")) { *raw_counts.entry(t.to_string()).or_default() += 1; }
        }
    }
    (by_term, raw_counts, raw_names)
}

fn fallback_prev_by_term<'a>(term: &str, pos: &str, by_term: &HashMap<String, &'a RosterMember>, raw_counts: &HashMap<String, usize>, raw_names: &HashSet<String>) -> Option<&'a RosterMember> {
    if pos.is_empty() || raw_counts.get(term) != Some(&1) { return None; }
    let cand = by_term.get(term).copied()?;
    if cand.position.trim() != pos || raw_names.contains(&member_name(cand)) { return None; }
    Some(cand)
}

fn needs_hc_snapshot(raw: &[Value], existing: &[RosterMember]) -> bool {
    let by_name: HashMap<String, &RosterMember> = existing.iter().map(|m| (member_name(m), m)).collect();
    let (by_term, raw_counts, raw_names) = build_by_term_ctx(raw, existing);
    raw.iter().any(|item| {
        let Some(obj) = item.as_object() else { return false };
        let gs = |k: &str| obj.get(k).and_then(Value::as_str).map(str::trim).filter(|s| !s.is_empty());
        let name = gs("name").or_else(|| gs("role")).unwrap_or_default();
        let position = gs("position").or_else(|| gs("role")).unwrap_or_default();
        let new_term = clean_term(gs("hcTerm"));
        let prev = by_name.get(name).copied().or_else(|| new_term.and_then(|t| fallback_prev_by_term(t, position, &by_term, &raw_counts, &raw_names)));
        let rt = normalize_seat_runtime(gs("runtime").or_else(|| prev.map(|p| p.runtime.as_str())).unwrap_or(""));
        is_local_runtime(&rt) && new_term.is_some() && new_term != prev.and_then(|p| clean_term(p.hc_term.as_deref()))
    })
}

fn resolve_members_for_save(raw: &[Value], existing: &[RosterMember], snapshot: Option<&[Value]>) -> Result<(Vec<RosterMember>, HashSet<String>), String> {
    let by_name: HashMap<String, &RosterMember> = existing.iter().map(|m| (member_name(m), m)).collect();
    let (by_term, raw_counts, raw_names) = build_by_term_ctx(raw, existing);
    let catalog = load_engine_capabilities(None);
    let (mut out, mut rebound) = (Vec::with_capacity(raw.len()), HashSet::new());
    for item in raw {
        let obj = item.as_object().ok_or_else(|| "members 元素必须为对象".to_string())?;
        let gs = |k: &str| obj.get(k).and_then(Value::as_str).map(str::trim).filter(|s| !s.is_empty()).map(str::to_string);
        let name = gs("name").or_else(|| gs("role")).unwrap_or_default();
        let position = gs("position").or_else(|| gs("role")).unwrap_or_default();
        let hc_term = gs("hcTerm");
        let prev = by_name.get(&name).copied().or_else(|| clean_term(hc_term.as_deref()).and_then(|t| fallback_prev_by_term(t, &position, &by_term, &raw_counts, &raw_names)));
        let runtime = normalize_seat_runtime(gs("runtime").as_deref().or_else(|| prev.map(|p| p.runtime.as_str())).unwrap_or(""));
        let note = gs("note").or_else(|| prev.map(|p| p.note.trim().to_string()).filter(|s| !s.is_empty())).unwrap_or_else(|| "离线保留原映射".to_string());
        let (old_t, new_t) = (prev.and_then(|p| clean_term(p.hc_term.as_deref())), clean_term(hc_term.as_deref()));
        let mut live_term: Option<&Value> = None;
        let term_changed = if is_local_runtime(&runtime) && new_t.is_some() && new_t != old_t {
            let snap = snapshot.ok_or_else(|| "终端变更需要在线终端快照 (hc.list)".to_string())?;
            let nt = new_t.unwrap();
            let resolved_new = crate::workspaces::find_terminal(nt, snap).ok_or_else(|| format!("未找到终端 {nt}，请刷新后重试"))?;
            let same_term = old_t.and_then(|ot| crate::workspaces::find_terminal(ot, snap)).is_some_and(|ro| std::ptr::eq(ro, resolved_new));
            if same_term { false } else { live_term = Some(resolved_new); true }
        } else { false };
        let (engine, native_id, home, space) = if term_changed {
            let t = live_term.unwrap();
            let eng = gs("engine").or_else(|| {
                t.pointer("/labels/agent_panel.agent").or_else(|| t.get("agent")).or_else(|| t.pointer("/status/app"))
                    .and_then(Value::as_str).and_then(normalize_live_engine)
            });
            if let Some(ref e) = eng && catalog.get(e).is_some_and(|c| !c.seat) {
                return Err(format!("引擎 {e} 不允许作为常驻席位 (seat=false)"));
            }
            let nid = gs("nativeId").or_else(|| Some("?".to_string()));
            let h = t.get("cwd").and_then(Value::as_str).map(str::trim).filter(|s| !s.is_empty()).map(str::to_string).or_else(|| gs("home"));
            let sp = t.pointer("/labels/herdr.space").and_then(Value::as_str).map(str::trim).filter(|s| !s.is_empty()).map(str::to_string).or_else(|| gs("space"));
            rebound.insert(name.trim().to_string());
            (eng, nid, h, sp)
        } else {
            (
                gs("engine").or_else(|| prev.and_then(|p| p.engine.clone())),
                gs("nativeId").or_else(|| prev.and_then(|p| p.native_id.clone())),
                gs("home").or_else(|| prev.and_then(|p| p.home.clone())),
                gs("space").or_else(|| prev.and_then(|p| p.space.clone())),
            )
        };
        out.push(RosterMember {
            role: name.clone(), name, position, engine, hc_term, native_id, home, space, runtime,
            status: gs("status").or_else(|| prev.and_then(|p| p.status.clone())).or_else(|| Some("🟢".into())),
            note,
        });
    }
    Ok((out, rebound))
}

fn merge_subcli_config(base: &SubcliConfig, patch: Option<&Value>) -> SubcliConfig {
    let Some(patch_obj) = patch.and_then(Value::as_object) else { return base.clone() };
    let mut merged = serde_json::to_value(base).unwrap_or_else(|_| json!({}));
    if let Some(m) = merged.as_object_mut() {
        for (k, v) in patch_obj {
            let key = match k.as_str() {
                "worktree_seed" => "worktreeSeed", "worktree_setup" => "worktreeSetup",
                "worktree_teardown" => "worktreeTeardown", other => other,
            };
            m.insert(key.to_string(), v.clone());
        }
    }
    serde_json::from_value(merged).unwrap_or_else(|_| base.clone())
}

fn process_subclis(body: &Value, members: &[RosterMember], existing: &[SubcliRow]) -> Result<(Vec<SubcliRow>, Vec<String>), Response> {
    let by_name: HashMap<String, &RosterMember> = members.iter().map(|m| (member_name(m), m)).collect();
    let Some(raw_val) = body.get("subclis") else {
        let kept = existing.iter().cloned().map(|mut s| {
            if let Some(t) = by_name.get(&s.parent_name).and_then(|p| p.hc_term.as_deref()).filter(|t| !t.is_empty()) {
                s.parent_term = t.to_string();
            }
            s
        }).collect();
        return Ok((kept, Vec::new()));
    };
    let Some(arr) = raw_val.as_array() else {
        return Err(json_resp(StatusCode::BAD_REQUEST, json!({ "error": "subcli 列表必须为数组", "errors": ["subcli 列表必须为数组"] })));
    };
    let mut used: HashSet<String> = by_name.keys().cloned().chain(SUBCLI_RESERVED_NAMES.iter().map(|s| (*s).into())).collect();
    for r in arr {
        if let Some(n) = r.get("name").and_then(Value::as_str).map(str::trim) && !n.is_empty() && !n.contains(['|', '\r', '\n']) {
            used.insert(n.to_string());
        }
    }
    let (mut auto_idx, mut rows) = (1usize, Vec::with_capacity(arr.len()));
    for row in arr {
        let Some(obj) = row.as_object() else {
            return Err(json_resp(StatusCode::BAD_REQUEST, json!({ "error": "subcli 行必须为对象", "errors": ["subcli 行必须为对象"] })));
        };
        let gs = |k: &str| obj.get(k).and_then(Value::as_str).unwrap_or("").to_string();
        let raw_name = gs("name");
        let name = if raw_name.trim().is_empty() && !raw_name.contains(['|', '\r', '\n']) {
            loop {
                let cand = format!("subcli{auto_idx}");
                auto_idx += 1;
                if !used.contains(&cand) && is_valid_subcli_name_pattern(&cand) { used.insert(cand.clone()); break cand; }
            }
        } else { raw_name };
        let parent_name = gs("parentName");
        let parent_term = by_name.get(parent_name.trim()).and_then(|p| p.hc_term.clone())
            .filter(|t| !t.is_empty()).unwrap_or_else(|| "—".into());
        let raw_st = gs("status");
        let status = if raw_st.trim().is_empty() && !raw_st.contains(['|', '\r', '\n']) { "🟢".into() } else { raw_st };
        rows.push(SubcliRow { name, parent_name, parent_term, cli: gs("cli"), model: gs("model"), effort: gs("effort"), status, note: gs("note") });
    }
    let v = validate_subcli_rows(members, &rows, None);
    let mut warnings = Vec::new();
    if !v.ok {
        let mut blocked = Vec::new();
        for rep in &v.rows {
            if rep.ok { continue; }
            if !rep.errors.is_empty() && rep.errors.iter().all(|e| e.contains("不允许派发 subcli（canSpawn=false）")) {
                let reason = rep.errors.join("；").replace('|', "／");
                if let Some(r) = rows.get_mut(rep.index) {
                    r.status = "⏸".into();
                    r.note = format!("（已停用：{reason}）");
                    warnings.push(format!("subcli{} {}（父级 {}）已停用：{reason}", rep.index, r.name, r.parent_name));
                }
            } else { blocked.extend(rep.errors.iter().cloned()); }
        }
        if !blocked.is_empty() {
            return Err(json_resp(StatusCode::BAD_REQUEST, json!({ "error": blocked[0], "errors": blocked })));
        }
    }
    Ok((rows, warnings))
}

fn check_if_match(resolved: &Path, if_match: Option<&Value>) -> Result<(), Response> {
    if let Some(expected) = if_match {
        let current = compute_roster_hash(resolved);
        if expected.as_str() != current.as_deref() {
            return Err(json_resp(StatusCode::CONFLICT, json!({
                "error": "团队配置已变更，请重新加载后再保存", "code": "roster_changed", "currentHash": current,
            })));
        }
    }
    Ok(())
}

fn backup_roster_file(project_root: &Path, roster_path: &Path, state: &PortalState) -> std::io::Result<String> {
    let base = project_root.file_name().and_then(|s| s.to_str()).unwrap_or("project");
    let slug: String = base.chars().map(|c| if c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-') { c } else { '_' }).take(40).collect();
    let slug = if slug.is_empty() { "project".to_string() } else { slug };
    let hash8 = &sha1_hex(&project_root.to_string_lossy())[..8];
    let dir = state.env_var("CODINGHUB_BACKUP_DIR").or_else(|| state.env_var("MULTI_CLI_BACKUP_DIR"))
        .map(PathBuf::from).unwrap_or_else(|| home_dir(state).join(".cache/codinghub/backups"))
        .join(format!("{slug}-{hash8}"));
    std::fs::create_dir_all(&dir)?;
    let prefix = "roster.md.bak-";
    let dst = dir.join(format!("{prefix}{}", chrono::Utc::now().format("%Y-%m-%dT%H-%M-%S-%3fZ")));
    std::fs::copy(roster_path, &dst)?;
    if let Ok(rd) = std::fs::read_dir(&dir) {
        let mut olds: Vec<String> = rd.filter_map(Result::ok).filter_map(|e| e.file_name().into_string().ok())
            .filter(|n| n.starts_with(prefix)).collect();
        olds.sort();
        olds.reverse();
        for old in olds.into_iter().skip(10) { let _ = std::fs::remove_file(dir.join(old)); }
    }
    Ok(dst.to_string_lossy().into_owned())
}

fn mark_watchdog_stopped(path: &Path) {
    let Ok(txt) = std::fs::read_to_string(path) else { return };
    let mut replaced = false;
    let lines: Vec<String> = txt.lines().map(|l| {
        if !replaced && l.trim_start().starts_with("state:") { replaced = true; "state: stopped".into() } else { l.into() }
    }).collect();
    let next = if replaced { format!("{}\n", lines.join("\n")) } else { format!("state: stopped\n{txt}") };
    let _ = write_file_atomic(path, next.as_bytes(), 0o644);
}

fn validate_s_members(members: &[RosterMember]) -> Result<String, Response> {
    let mut seen = HashSet::new();
    for m in members {
        if m.position != "agent" { return Err(err_resp(StatusCode::BAD_REQUEST, format!("S 模式不支持角色 {}", m.position))); }
        if !seen.insert(&m.name) { return Err(err_resp(StatusCode::BAD_REQUEST, "角色名不能重复")); }
    }
    if seen.is_empty() { return Err(err_resp(StatusCode::BAD_REQUEST, "S 模式必须包含角色 agent")); }
    Ok("leader".into())
}

async fn handle_save(State(state): State<Arc<PortalState>>, headers: HeaderMap, bytes: Bytes) -> Response {
    if let Err(err) = check_same_origin(&headers) {
        return json_resp(StatusCode::FORBIDDEN, json!({ "ok": false, "code": "invalid_origin", "error": err }));
    }
    if let Err(resp) = check_json_ct(&headers, false) { return resp; }
    let auth = state.auth.verify(&headers).await;
    if !auth.authenticated { return err_code(StatusCode::UNAUTHORIZED, "未鉴权", "unauthorized"); }
    if auth.role == "watch" { return err_code(StatusCode::FORBIDDEN, "只读角色无权执行写操作", "forbidden_watch"); }
    let body = match parse_json_body(&bytes, MAX_SAVE_BODY) { Ok(v) => v, Err(r) => return r };
    let raw_dir = body.get("dir").and_then(Value::as_str).unwrap_or("").trim();
    if raw_dir.is_empty() { return err_resp(StatusCode::BAD_REQUEST, "缺少 dir"); }
    let dir = expand_home(raw_dir, &state);
    let roots = allowed_roots(&state);
    let guard = for_browse_with_roots(&dir, &roots);
    if !guard.ok { return err_resp(StatusCode::FORBIDDEN, guard.reason.unwrap_or_default()); }
    let resolved = guard.resolved.unwrap_or(dir);
    let mut save_env = codinghub_project::test_guard::process_env();
    for (k, v) in &state.env {
        save_env.insert(k.clone(), v.clone());
    }
    if let Err(e) = codinghub_project::test_guard::assert_writable_root(
        &resolved,
        "portal.init.save",
        Some(&save_env),
    ) {
        return err_code(StatusCode::FORBIDDEN, e.message, "test_guard_blocked");
    }
    let st = Arc::clone(&state);
    let hc_snapshot: Option<Vec<Value>> = if let Some(raw_members) = body.get("members").and_then(Value::as_array)
        && let Ok(pre) = read_project(&resolved)
        && pre.initialized
        && needs_hc_snapshot(raw_members, &pre.members)
    {
        match state.rpc.call("hc.list", json!({ "all": true, "includeForeground": true }), 5_000).await {
            Ok(val) => Some(val.as_array().or_else(|| val.get("terminals").and_then(Value::as_array))
                .or_else(|| val.get("sessions").and_then(Value::as_array))
                .or_else(|| val.get("items").and_then(Value::as_array)).cloned().unwrap_or_default()),
            Err(e) => return err_resp(StatusCode::BAD_GATEWAY, format!("无法查询在线终端列表 (hc.list 失败): {}", e.message)),
        }
    } else { None };

    let locked = with_project_save_lock(&resolved, || -> Result<Value, Response> {
        let proj = read_project(&resolved).map_err(|e| err_resp(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;
        if !proj.initialized { return Err(err_resp(StatusCode::CONFLICT, "目标未初始化（无 ledger/roster.md）——先铺设")); }
        let if_match = body.get("ifMatch").filter(|v| !v.is_null());
        check_if_match(&resolved, if_match)?;
        let mode = body.get("mode").and_then(Value::as_str).filter(|s| !s.trim().is_empty()).map(str::to_uppercase).unwrap_or_else(|| "M".into());
        if mode != "S" && mode != "M" { return Err(err_resp(StatusCode::BAD_REQUEST, format!("非法 mode: {mode}"))); }
        let upgraded_s = proj.mode.as_deref() == Some("S") && mode == "M";
        let full_access = body.get("fullAccess").and_then(Value::as_bool).unwrap_or(proj.full_access);
        let raw_members = body.get("members").and_then(Value::as_array).filter(|a| !a.is_empty())
            .ok_or_else(|| err_resp(StatusCode::BAD_REQUEST, "members 不能为空"))?;
        let (members, rebound_seats) = resolve_members_for_save(raw_members, &proj.members, hc_snapshot.as_deref())
            .map_err(|e| err_resp(StatusCode::BAD_REQUEST, e))?;
        let ext = json!({ "externalPlugins": body.get("externalPlugins"), "externalSeats": body.get("externalSeats") });
        let eff_vm = if mode == "S" {
            validate_s_members(&members)?
        } else {
            validate_unified_members(&members, body.get("verifierMode").and_then(Value::as_str), Some(&ext))
                .map_err(|e| err_resp(StatusCode::BAD_REQUEST, e.to_string()))?
        };
        if let Some(f) = find_newline_in_worktree_hooks(&body) {
            return Err(err_code(StatusCode::BAD_REQUEST, format!("{f} 包含非法换行符"), "invalid_worktree_hook"));
        }
        if let Some(e) = validate_worktree_seed_payload(&body) {
            return Err(err_code(StatusCode::BAD_REQUEST, e, "invalid_worktree_seed"));
        }
        let roster_path = resolved.join("ledger").join("roster.md");
        let escape = for_save_file_with_roots(&roster_path, &roots);
        if !escape.ok { return Err(err_resp(StatusCode::FORBIDDEN, escape.reason.unwrap_or_default())); }
        let subcli_cfg = merge_subcli_config(&proj.subcli_config, body.get("subcliConfig"));
        let (next_subclis, subcli_warnings) = process_subclis(&body, &members, &proj.subclis)?;
        let next_seat_envs: Vec<_> = proj.seat_envs.iter().filter(|se| !rebound_seats.contains(se.name.trim())).cloned().collect();
        let next_roster = roster_md(Some(&mode), &members, &proj.role_defs, &RosterRenderOptions {
            full_access, verifier_mode: Some(eff_vm.clone()), include_runtime_column: false,
            subcli_config: Some(subcli_cfg), subclis: next_subclis,
            seat_envs: next_seat_envs, home_dir: Some(home_dir(&st)),
        });
        // 锁内写入前二次校验 ifMatch
        check_if_match(&resolved, if_match)?;
        let next_keys: HashSet<String> = members.iter().map(|m| member_name(m).trim().to_string()).filter(|s| !s.is_empty()).collect();
        for prev in &proj.members {
            let pk = member_name(prev).trim().to_string();
            if pk.is_empty() || next_keys.contains(&pk) { continue; }
            let term = prev.hc_term.as_deref().map(str::trim).filter(|t| !t.is_empty() && *t != "—");
            let _ = self_heal_and_clear_rotate_locks(&resolved, &pk, term);
        }
        let backed_up = if roster_path.exists() { backup_roster_file(&resolved, &roster_path, &st).ok() } else { None };
        write_file_atomic(&roster_path, next_roster.as_bytes(), 0o644)
            .map_err(|e| err_resp(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;
        let runtime_dirs = if mode == "M" { ensure_member_runtime_dirs(&resolved, &members).unwrap_or_default() } else { Vec::new() };
        let real_target = std::fs::canonicalize(&resolved).unwrap_or_else(|_| resolved.clone());
        let (mut wd_stopped, mut mode_synced) = (None, None);
        if mode == "S" && proj.mode.as_deref() == Some("M") {
            mark_watchdog_stopped(&real_target.join("work/status/watchdog.md"));
            wd_stopped = Some("已切回 S 模式（M 协作看门狗已停用，总台保持 S 模式轻量看门狗巡检）");
        } else if mode == "M" {
            if upgraded_s {
                mark_watchdog_stopped(&real_target.join("work/runtime/watchdog.md"));
                wd_stopped = Some("已从旧版 S 升级为统一架构（旧 work/runtime/watchdog.md 已标记 stopped）");
            }
            let has_marker = real_target.join(".agents/skills/codinghub-leader/SKILL.md").exists() || real_target.join("scripts/send.mjs").exists();
            if proj.mode.as_deref() != Some("M") || !has_marker {
                let tpl = crate::workspaces::templates_dir(&st);
                if tpl.is_dir()
                    && let Ok(res) = sync_project(&SyncOptions::new(real_target.clone(), tpl))
                    && !res.missing
                {
                    mode_synced = Some(res.updated);
                }
            }
        }
        let reg_path = codinghub_project::test_guard::effective_registry_path(Some(&save_env));
        let wd_reg = register_watchdog_project(&real_target, Some(&mode), &reg_path).ok().map(|r| {
            json!({
                "dir": r.entry.dir,
                "mode": r.entry.mode,
                "time": r.entry.time,
                "registeredAt": r.entry.registered_at,
                "updatedAt": r.entry.updated_at,
                "count": r.count,
                "registryPath": r.registry_path,
            })
        });
        let mut after = read_project(&resolved).map(|p| project_to_json(&p)).unwrap_or_else(|_| json!({ "initialized": false }));
        if let Some(o) = after.as_object_mut() { o.insert("verifierMode".into(), Value::String(eff_vm)); }
        let mut resp = json!({
            "saved": true, "rosterHash": compute_roster_hash(&resolved), "backedUpTo": backed_up,
            "watchdogStopped": wd_stopped, "watchdogRegistered": wd_reg, "modeSynced": mode_synced,
            "subcliWarnings": subcli_warnings, "runtimeDirsCreated": runtime_dirs,
            "externalHooks": [],
            "project": after, "_tickDir": real_target.to_string_lossy(), "_refreshSeatEnv": !rebound_seats.is_empty(),
        });
        if upgraded_s && let Some(o) = resp.as_object_mut() { o.insert("upgradedFromLegacyS".into(), Value::Bool(true)); }
        Ok(resp)
    });

    let mut payload = match locked {
        Ok(Ok(v)) => v,
        Ok(Err(resp)) => return resp,
        Err(e) => return err_code(StatusCode::CONFLICT, e, "save_lock_timeout"),
    };
    let refresh_seat_env = payload.as_object_mut().and_then(|m| m.remove("_refreshSeatEnv")).and_then(|v| v.as_bool()).unwrap_or(false);
    let tick_dir = payload.as_object_mut().and_then(|m| m.remove("_tickDir"))
        .and_then(|v| v.as_str().map(str::to_string))
        .unwrap_or_else(|| resolved.to_string_lossy().into_owned());
    if refresh_seat_env {
        let _ = state.rpc.call("seat.env", json!({ "projectRoot": tick_dir }), 2_000).await;
    }
    let _ = state.rpc.call("watchdog.tick", json!({ "projectDir": tick_dir }), 5_000).await;
    json_resp(StatusCode::OK, payload)
}
