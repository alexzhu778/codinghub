//! CodingHub portal HTTP API crate (`launch-defaults`, `init_api`, `workspaces`).
#![allow(clippy::result_large_err)]
pub use codinghub_rpc_types::CORE_PROTOCOL_VERSION;
pub mod init_api;
pub mod launch_defaults;
pub mod rotate_heal;
pub mod workspaces;

use axum::{Router, http::{HeaderMap, StatusCode, header}, response::{IntoResponse, Response}};
use serde_json::{Value, json};
use std::{collections::BTreeMap, future::Future, io::ErrorKind, path::PathBuf, pin::Pin, sync::Arc, time::Duration};
use tokio::{io::{AsyncBufReadExt, AsyncWriteExt, BufReader}, net::UnixStream};

pub fn crate_name() -> &'static str { "codinghub-portal" }

#[derive(Debug, Clone)]
pub struct AuthInfo { pub authenticated: bool, pub role: String }

pub trait PortalAuth: Send + Sync {
    fn verify<'a>(&'a self, headers: &'a HeaderMap) -> Pin<Box<dyn Future<Output = AuthInfo> + Send + 'a>>;
}

#[derive(Debug, Clone)]
pub struct CoreRpcError { pub code: String, pub message: String, pub exit_code: Option<i32>, pub status: Option<u16> }

fn rpc_err(code: impl Into<String>, msg: impl Into<String>, exit_code: Option<i32>, status: Option<u16>) -> CoreRpcError {
    CoreRpcError { code: code.into(), message: msg.into(), exit_code, status }
}

pub trait CoreRpcClient: Send + Sync {
    fn call<'a>(&'a self, method: &'a str, params: Value, timeout_ms: u64) -> Pin<Box<dyn Future<Output = Result<Value, CoreRpcError>> + Send + 'a>>;
}

pub struct UdsCoreRpcClient { pub socket_override: Option<PathBuf> }

impl UdsCoreRpcClient {
    fn resolve_socket(&self) -> Result<PathBuf, CoreRpcError> {
        if let Some(p) = &self.socket_override { return Ok(p.clone()); }
        if let Ok(v) = std::env::var("CODINGHUB_CORE_SOCK") && !v.trim().is_empty() { return Ok(PathBuf::from(v.trim())); }
        if std::env::var("CODINGHUB_TEST").ok().as_deref().map(str::trim) == Some("1") {
            return Err(rpc_err("E_CORE_SOCK_TEST_UNSET", "CODINGHUB_TEST=1 时必须显式设置 CODINGHUB_CORE_SOCK", Some(3), Some(503)));
        }
        let runtime = std::env::var("XDG_RUNTIME_DIR").ok().map(|s| s.trim().to_string()).filter(|s| !s.is_empty())
            .unwrap_or_else(|| format!("/run/user/{}", unsafe { libc::geteuid() }));
        Ok(PathBuf::from(runtime).join("codinghub-core.sock"))
    }
}

fn io_rpc_err(err: std::io::Error) -> CoreRpcError {
    let code = match err.kind() {
        ErrorKind::NotFound => "ENOENT",
        ErrorKind::ConnectionRefused => "ECONNREFUSED",
        ErrorKind::ConnectionReset => "ECONNRESET",
        ErrorKind::TimedOut | ErrorKind::WouldBlock => "ETIMEDOUT",
        _ => "CORE_UNAVAILABLE",
    };
    rpc_err(code, err.to_string(), None, None)
}

impl CoreRpcClient for UdsCoreRpcClient {
    fn call<'a>(&'a self, method: &'a str, params: Value, timeout_ms: u64) -> Pin<Box<dyn Future<Output = Result<Value, CoreRpcError>> + Send + 'a>> {
        let method = method.to_string();
        Box::pin(async move {
            let sock = self.resolve_socket()?;
            let dur = Duration::from_millis(timeout_ms.max(1));
            let fut = async move {
                let (rd, mut wr) = UnixStream::connect(&sock).await.map_err(io_rpc_err)?.into_split();
                let caller = match std::env::current_dir().ok().map(|p| p.to_string_lossy().into_owned()) {
                    Some(cwd) => json!({ "pid": std::process::id(), "cwd": cwd }),
                    None => json!({ "pid": std::process::id() }),
                };
                let req = json!({"v": CORE_PROTOCOL_VERSION, "id": 1, "method": method, "params": params, "caller": caller});
                let mut line = serde_json::to_string(&req).map_err(|e| rpc_err("INVALID_PARAMS", e.to_string(), None, Some(400)))?;
                line.push('\n');
                wr.write_all(line.as_bytes()).await.map_err(io_rpc_err)?;
                wr.flush().await.map_err(io_rpc_err)?;
                let mut resp = String::new();
                if BufReader::new(rd).read_line(&mut resp).await.map_err(io_rpc_err)? == 0 {
                    return Err(rpc_err("ECONNRESET", "核心 RPC 连接已关闭", None, Some(503)));
                }
                let val: Value = serde_json::from_str(&resp).map_err(|e| rpc_err("INVALID_RESPONSE", e.to_string(), None, Some(502)))?;
                if val.get("ok").and_then(Value::as_bool) == Some(true) {
                    return Ok(val.get("result").cloned().unwrap_or(Value::Null));
                }
                let err_obj = val.get("error");
                let code = err_obj.and_then(|e| e.get("code")).and_then(Value::as_str).unwrap_or("CORE_RPC_ERROR");
                let msg = err_obj.and_then(|e| e.get("message")).and_then(Value::as_str)
                    .or_else(|| err_obj.and_then(Value::as_str)).unwrap_or("核心 RPC 调用失败");
                let exit_code = err_obj.and_then(|e| e.get("exitCode")).and_then(Value::as_i64).and_then(|n| i32::try_from(n).ok());
                Err(rpc_err(code, msg, exit_code, None))
            };
            tokio::time::timeout(dur, fut).await
                .map_err(|_| rpc_err("ETIMEDOUT", format!("核心 RPC 超时 ({timeout_ms}ms)"), None, Some(504)))?
        })
    }
}

pub struct PortalState {
    pub auth: Arc<dyn PortalAuth>,
    pub rpc: Arc<dyn CoreRpcClient>,
    pub env: BTreeMap<String, String>,
}

impl PortalState {
    pub fn env_var(&self, key: &str) -> Option<String> {
        let raw = match self.env.get(key) { Some(v) => v.clone(), None => std::env::var(key).ok()? };
        let t = raw.trim();
        if t.is_empty() { None } else { Some(t.to_string()) }
    }
}

fn hdr<'a>(headers: &'a HeaderMap, key: &str) -> Option<&'a str> {
    headers.get(key).and_then(|v| v.to_str().ok()).map(str::trim).filter(|s| !s.is_empty())
}

fn parse_origin_host(origin: &str) -> Option<&str> {
    let (scheme, rest) = origin.split_once("://")?;
    if !scheme.eq_ignore_ascii_case("http") && !scheme.eq_ignore_ascii_case("https") { return None; }
    let host = rest.split(['/', '?', '#']).next().unwrap_or("");
    if host.is_empty() || host.contains('@') || host.bytes().any(|b| b.is_ascii_whitespace()) { None } else { Some(host) }
}

pub fn check_same_origin(headers: &HeaderMap) -> Result<(), String> {
    let sfs = hdr(headers, "sec-fetch-site");
    if let Some(s) = sfs && s != "same-origin" && s != "none" {
        return Err(format!("拒绝跨站请求 (Sec-Fetch-Site: {s})"));
    }
    let origin = hdr(headers, "origin");
    if let Some(o) = origin {
        let oh = parse_origin_host(o).ok_or_else(|| format!("非法 Origin 头: {o}"))?;
        if let Some(rh) = hdr(headers, "host") && !oh.eq_ignore_ascii_case(rh) {
            return Err(format!("拒绝跨源请求 (Origin {oh} !== Host {rh})"));
        }
    }
    if hdr(headers, "cookie").is_some() && hdr(headers, "authorization").is_none() && origin.is_none() && sfs != Some("same-origin") {
        return Err("拒绝无来源的 Cookie 写请求（缺少 Origin 与 Sec-Fetch-Site: same-origin）".into());
    }
    Ok(())
}

pub fn json_resp(status: StatusCode, body: Value) -> Response {
    (status, [(header::CONTENT_TYPE, "application/json; charset=utf-8")], body.to_string()).into_response()
}

pub fn check_json_ct(headers: &HeaderMap, allow_empty: bool) -> Result<(), Response> {
    match hdr(headers, "content-type") {
        None if allow_empty => Ok(()),
        Some(ct) if ct.to_ascii_lowercase().contains("application/json") => Ok(()),
        _ => Err(json_resp(StatusCode::UNSUPPORTED_MEDIA_TYPE, json!({"ok": false, "code": "unsupported_media_type", "error": "请求必须携带 Content-Type: application/json"}))),
    }
}

pub fn parse_json_body(bytes: &[u8], max_bytes: usize) -> Result<Value, Response> {
    if bytes.len() > max_bytes {
        return Err(json_resp(StatusCode::PAYLOAD_TOO_LARGE, json!({"ok": false, "code": "payload_too_large", "error": "请求体超过大小限制"})));
    }
    if bytes.is_empty() { return Ok(json!({})); }
    serde_json::from_slice(bytes).map_err(|_| json_resp(StatusCode::BAD_REQUEST, json!({"ok": false, "code": "invalid_json", "error": "非法 JSON 请求体"})))
}

pub fn core_rpc_http_error(err: &CoreRpcError, fallback_msg: &str) -> (StatusCode, String, String) {
    let code = err.code.as_str();
    let msg = if err.message.is_empty() { fallback_msg.to_string() } else { err.message.clone() };
    let status = match code {
        "INVALID_PARAMS" => StatusCode::BAD_REQUEST,
        "ROLE_FORBIDDEN" | "SUBCLI_FORBIDDEN" | "FORBIDDEN_VERIFIER_SUBCLI" => StatusCode::FORBIDDEN,
        "NOT_FOUND" | "PROJECT_NOT_FOUND" => StatusCode::NOT_FOUND,
        "ETIMEDOUT" => StatusCode::GATEWAY_TIMEOUT,
        "ENOENT" | "ECONNREFUSED" | "ECONNRESET" | "CORE_UNAVAILABLE" | "E_CORE_SOCK_TEST_UNSET" => StatusCode::SERVICE_UNAVAILABLE,
        _ => StatusCode::INTERNAL_SERVER_ERROR,
    };
    (status, if code.is_empty() { "INTERNAL_ERROR".into() } else { code.into() }, msg)
}

pub fn expand_home(raw: &str, state: &PortalState) -> PathBuf {
    let s = raw.trim();
    let home = || state.env_var("HOME").unwrap_or_else(|| "/".to_string());
    if s == "~" { PathBuf::from(home()) } else if let Some(r) = s.strip_prefix("~/") { PathBuf::from(home()).join(r) } else { PathBuf::from(s) }
}

pub fn router(state: Arc<PortalState>) -> Router {
    Router::new().merge(launch_defaults::routes()).merge(init_api::routes()).merge(workspaces::routes()).with_state(state)
}
