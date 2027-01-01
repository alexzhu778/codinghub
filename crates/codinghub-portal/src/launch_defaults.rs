//! Global launch defaults (`launch-defaults.json`) and `/_portal/api/launch-defaults`.
use crate::rotate_heal::write_file_atomic;
use crate::{PortalState, check_json_ct, check_same_origin, expand_home, json_resp, parse_json_body};
use axum::{Router, body::Body, extract::State, http::{HeaderMap, Method, StatusCode}, response::Response, routing::any};
use serde_json::{Map, Value, json};
use std::{fs, os::unix::fs::PermissionsExt, path::{Path, PathBuf}, sync::Arc};

pub const LAUNCH_DEFAULTS_FILENAME: &str = "launch-defaults.json";
const WRAPPERS: &[&str] = &["config", "launchDefaults", "settings", "launch_defaults"];
const ENVELOPE: &[&str] = &["ok", "path", "config", "launchDefaults", "settings", "launch_defaults"];

fn default_cfg() -> Value { json!({ "version": 1, "agents": {} }) }

fn is_valid_agent_name(name: &str) -> bool {
    !name.is_empty() && name.len() <= 64
        && !matches!(name, "__proto__" | "constructor" | "prototype")
        && name.as_bytes()[0].is_ascii_alphanumeric()
        && name.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
}

fn has_ctrl(s: &str) -> bool {
    s.bytes().any(|b| matches!(b, 0x00..=0x08 | 0x0B | 0x0C | 0x0E..=0x1F | 0x7F))
}

pub fn normalize_launch_extra_args(raw: &str) -> String {
    raw.split(['\r', '\n']).map(str::trim).filter(|s| !s.is_empty()).collect::<Vec<_>>().join(" ")
}

pub fn resolve_launch_defaults_path(state: &PortalState) -> PathBuf {
    if let Some(pf) = state.env_var("CODINGHUB_PROJECTS_FILE").or_else(|| state.env_var("MULTI_CLI_PROJECTS_FILE")) {
        let p = expand_home(&pf, state);
        return p.parent().unwrap_or_else(|| Path::new(".")).join(LAUNCH_DEFAULTS_FILENAME);
    }
    expand_home("~", state).join(".config").join("codinghub").join(LAUNCH_DEFAULTS_FILENAME)
}

fn unwrap_envelope(body: &Value) -> &Value {
    if let Some(obj) = body.as_object() && !obj.contains_key("agents") && !obj.contains_key("version") {
        for key in WRAPPERS {
            if let Some(inner) = obj.get(*key) && inner.is_object() { return inner; }
        }
    }
    body
}

pub fn validate_launch_defaults_payload(body: &Value) -> Result<Value, String> {
    let obj = unwrap_envelope(body).as_object().ok_or_else(|| "launch-defaults 配置必须是普通对象".to_string())?;
    let unknown: Vec<&str> = obj.keys().map(String::as_str).filter(|k| *k != "version" && *k != "agents" && !ENVELOPE.contains(k)).collect();
    if !unknown.is_empty() { return Err(format!("launch-defaults 配置含未知键：{}", unknown.join("、"))); }
    if let Some(v) = obj.get("version") && v.as_u64() != Some(1) { return Err("launch-defaults 配置 version 必须为 1".into()); }
    let mut agents = Map::new();
    if let Some(raw_agents) = obj.get("agents") {
        let map = raw_agents.as_object().ok_or_else(|| "launch-defaults 配置 agents 必须是普通对象".to_string())?;
        for (name, entry) in map {
            if !is_valid_agent_name(name) { return Err(format!("agent 名非法：{name:?}（仅允许字母数字与 ._-，且不得为保留名）")); }
            let em = entry.as_object().ok_or_else(|| format!("agents.{name} 必须是普通对象"))?;
            let bad: Vec<&str> = em.keys().map(String::as_str).filter(|k| *k != "fullAccess" && *k != "extraArgs").collect();
            if !bad.is_empty() { return Err(format!("agents.{name} 含未知键：{}", bad.join("、"))); }
            let fa = em.get("fullAccess").and_then(Value::as_bool).ok_or_else(|| format!("agents.{name}.fullAccess 必须是布尔值"))?;
            let ea = em.get("extraArgs").and_then(Value::as_str).ok_or_else(|| format!("agents.{name}.extraArgs 必须是字符串"))?;
            if has_ctrl(ea) { return Err(format!("agents.{name}.extraArgs 含非法控制字符")); }
            agents.insert(name.clone(), json!({"fullAccess": fa, "extraArgs": normalize_launch_extra_args(ea)}));
        }
    }
    Ok(json!({ "version": 1, "agents": agents }))
}

pub fn read_launch_defaults(state: &PortalState) -> Value {
    let Ok(text) = fs::read_to_string(resolve_launch_defaults_path(state)) else { return default_cfg() };
    let Ok(parsed) = serde_json::from_str::<Value>(text.trim()) else { return default_cfg() };
    let Some(obj) = unwrap_envelope(&parsed).as_object() else { return default_cfg() };
    if let Some(v) = obj.get("version") && v.as_u64() != Some(1) { return default_cfg(); }
    let Some(raw) = obj.get("agents").and_then(Value::as_object) else { return default_cfg() };
    let mut agents = Map::new();
    for (name, entry) in raw {
        if !is_valid_agent_name(name) { continue; }
        let Some(em) = entry.as_object() else { continue };
        let (Some(fa), Some(ea)) = (em.get("fullAccess").and_then(Value::as_bool), em.get("extraArgs").and_then(Value::as_str)) else { continue };
        if !has_ctrl(ea) { agents.insert(name.clone(), json!({"fullAccess": fa, "extraArgs": normalize_launch_extra_args(ea)})); }
    }
    json!({ "version": 1, "agents": agents })
}

pub fn write_launch_defaults(payload: &Value, state: &PortalState) -> Result<Value, (StatusCode, &'static str, String)> {
    let normalized = validate_launch_defaults_payload(payload).map_err(|e| (StatusCode::BAD_REQUEST, "invalid_launch_defaults", e))?;
    let file = resolve_launch_defaults_path(state);
    if let Some(p) = file.parent() {
        let _ = fs::create_dir_all(p);
        let _ = fs::set_permissions(p, fs::Permissions::from_mode(0o700));
    }
    let content = format!("{}\n", serde_json::to_string_pretty(&normalized).unwrap_or_default());
    write_file_atomic(&file, content.as_bytes(), 0o600)
        .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, "launch_defaults_write_failed", e.to_string()))?;
    Ok(normalized)
}

fn err_resp(st: StatusCode, code: &str, msg: impl Into<String>) -> Response {
    json_resp(st, json!({"ok": false, "code": code, "error": msg.into()}))
}

async fn handle_launch_defaults(State(state): State<Arc<PortalState>>, method: Method, headers: HeaderMap, body: Body) -> Response {
    let auth = state.auth.verify(&headers).await;
    if !auth.authenticated { return err_resp(StatusCode::UNAUTHORIZED, "unauthorized", "未鉴权：请先完成门户设备白名单认证"); }
    if method == Method::GET { return json_resp(StatusCode::OK, read_launch_defaults(&state)); }
    if method != Method::PUT { return err_resp(StatusCode::METHOD_NOT_ALLOWED, "method_not_allowed", "仅支持 GET / PUT"); }
    if auth.role == "watch" { return err_resp(StatusCode::FORBIDDEN, "forbidden_watch_role", "只读观察设备无权修改全局启动默认配置"); }
    if let Err(reason) = check_same_origin(&headers) { return err_resp(StatusCode::FORBIDDEN, "invalid_origin", reason); }
    if let Err(resp) = check_json_ct(&headers, false) { return resp; }
    let max_bytes = state.env_var("CODINGHUB_MAX_BODY_BYTES").and_then(|s| s.parse::<usize>().ok()).unwrap_or(1024 * 1024);
    let Ok(bytes) = axum::body::to_bytes(body, max_bytes.saturating_add(1)).await else {
        return err_resp(StatusCode::PAYLOAD_TOO_LARGE, "payload_too_large", "请求体超过大小限制");
    };
    let parsed = match parse_json_body(&bytes, max_bytes) { Ok(v) => v, Err(resp) => return resp };
    match write_launch_defaults(&parsed, &state) {
        Ok(saved) => json_resp(StatusCode::OK, saved),
        Err((st, code, msg)) => err_resp(st, code, msg),
    }
}

pub fn routes() -> Router<Arc<PortalState>> {
    Router::new().route("/_portal/api/launch-defaults", any(handle_launch_defaults))
}
