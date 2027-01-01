use crate::auth::{AuthEngine, AuthResult, check_same_origin, json_resp};
use crate::guards::{decode_uri_component, is_loopback_ip};
use crate::static_dist::RespBody;
use codinghub_rpc_types::{MAX_NDJSON_FRAME_BYTES, RpcCaller, RpcRequest, RpcResponse};
use codinghub_scaffold::allowlist::{for_browse, homedir as allowlist_homedir};
use codinghub_scaffold::project::read_project;
use codinghub_scaffold::roster::{expand_tilde, has_engine, parse_roster};
use codinghub_scaffold::scaffold::read_watchdog_registry;
use http::{HeaderMap, Method, Request, Response, StatusCode, header};
use http_body_util::BodyExt;
use hyper::body::Incoming;
use serde_json::{Map, Value, json};
use std::collections::HashMap;
use std::fs;
use std::net::IpAddr;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::UnixStream;

const INTERNAL_MAIL_BODY_MAX: usize = 8 * 1024;
const INTERNAL_MAIL_FIELDS: &[&str] = &["root", "role", "id", "awaitMs", "engine", "term"];
const RECALL_KNOWN_CODES: &[&str] = &[
    "invalid_target", "stash_not_found", "not_found", "stash_without_mail",
    "ambiguous_id", "in_flight", "log_failed", "transition_refused",
];
const INTERNAL_OUT_KEYS: &[&str] = &[
    "via", "state", "hold", "dead", "timeout", "code", "targetTerm", "targetEngine",
];

#[derive(Clone)]
pub struct CoreForwards {
    pub core_sock: PathBuf,
    pub auth: Arc<AuthEngine>,
    pub listen_port: u16,
    pub max_body_bytes: usize,
    pub agent_panel_data_dir: Option<PathBuf>,
}

#[derive(Debug, Clone)]
struct CoreRpcErr {
    code: String,
    message: String,
    exit_code: Option<i32>,
}

impl CoreRpcErr {
    fn transport(code: &str, msg: impl Into<String>) -> Self {
        Self { code: code.to_string(), message: msg.into(), exit_code: None }
    }
    fn http_mapped(&self, fallback: &str) -> (StatusCode, String, String) {
        let msg = if self.message.is_empty() { fallback.to_string() } else { self.message.clone() };
        let status = match self.code.as_str() {
            "INVALID_PARAMS" => StatusCode::BAD_REQUEST,
            "ROLE_FORBIDDEN" | "SUBCLI_FORBIDDEN" | "FORBIDDEN_VERIFIER_SUBCLI" => StatusCode::FORBIDDEN,
            "NOT_FOUND" | "PROJECT_NOT_FOUND" => StatusCode::NOT_FOUND,
            "ETIMEDOUT" | "TIMEOUT" | "BRIDGE_TIMEOUT" => StatusCode::GATEWAY_TIMEOUT,
            "ENOENT" | "ECONNREFUSED" | "ECONNRESET" | "CORE_UNAVAILABLE" | "E_CORE_SOCK_TEST_UNSET" => StatusCode::SERVICE_UNAVAILABLE,
            _ => StatusCode::INTERNAL_SERVER_ERROR,
        };
        let code = if self.code.is_empty() { "INTERNAL_ERROR".to_string() } else { self.code.clone() };
        (status, msg, code)
    }
}

/// Normalize Stage 190 `/api/*` aliases into `/_init/api/*` subpaths.
pub fn normalize_init_subpath(pathname: &str) -> Option<&str> {
    match pathname {
        "/api/rotate/capabilities" | "/api/subcli/omp-models" | "/api/subcli/worktrees" | "/api/subcli/gc" => Some(pathname),
        _ => pathname.strip_prefix("/_init").filter(|p| {
            matches!(
                *p,
                "/api/alerts" | "/api/schedules" | "/api/schedules/toggle" | "/api/schedules/delete"
                    | "/api/schedules/run-now" | "/api/rotate/settings" | "/api/rotate/settings/reset"
                    | "/api/limits" | "/api/rotate/trigger" | "/api/rotate/capabilities" | "/api/subcli/omp-models"
                    | "/api/subcli/worktrees" | "/api/subcli/gc"
            )
        }),
    }
}

/// Returns true if `pathname` is handled by Stage 190 `CoreForwards`.
pub fn is_core_forward_route(pathname: &str) -> bool {
    matches!(
        pathname,
        "/_portal/api/seat-states" | "/_portal/api/mail/state" | "/_portal/api/mail/manual-send"
            | "/_portal/api/mail/copied" | "/_portal/api/mail/recall" | "/_portal/api/rotate/active"
            | "/_portal/api/decision/dismiss"
            | "/_internal/mail/system-now"
    ) || normalize_init_subpath(pathname).is_some()
}

/// Exact `watch` role rejection code matching `initializer/src/server.mjs:5192`.
pub fn watch_reject_code(init_subpath: &str) -> &'static str {
    if init_subpath.starts_with("/api/rotate/") { "forbidden_watch_role" } else { "forbidden_watch" }
}

/// Redact mail card full text fields when serving `watch` role.
pub fn redact_mail_state_for_watch(mut panes: Value) -> Value {
    if let Some(obj) = panes.as_object_mut() {
        for pane in obj.values_mut() {
            let Some(p) = pane.as_object_mut() else { continue };
            for key in ["cards", "stuckCards"] {
                if let Some(arr) = p.get_mut(key).and_then(Value::as_array_mut) {
                    for card in arr.iter_mut() {
                        if let Some(c) = card.as_object_mut() {
                            for secret in ["text", "body", "content", "preview", "raw", "message"] {
                                c.remove(secret);
                            }
                        }
                    }
                }
            }
        }
    }
    panes
}

async fn collect_omp_subcli_models() -> Value {
    use std::sync::{Mutex, OnceLock};
    static CACHE: OnceLock<Mutex<Option<(String, std::time::Instant, Value)>>> = OnceLock::new();
    let bin = std::env::var("CODINGHUB_OMP_BIN").ok().map(|s| s.trim().to_string()).filter(|s| !s.is_empty()).unwrap_or_else(|| "omp".to_string());
    let now = std::time::Instant::now();
    if let Ok(g) = CACHE.get_or_init(|| Mutex::new(None)).lock()
        && let Some((ref cb, at, ref val)) = *g
        && cb == &bin && now.duration_since(at) < Duration::from_secs(60)
    {
        return val.clone();
    }
    let timeout = Duration::from_secs(10);
    let fut = tokio::process::Command::new(&bin).args(["models", "--json"]).stdin(std::process::Stdio::null()).output();
    let res = match tokio::time::timeout(timeout, fut).await {
        Err(_) => json!({ "ok": true, "models": [], "source": "omp-cli", "error": format!("omp models --json 超时（{}ms）", timeout.as_millis()) }),
        Ok(Err(e)) => json!({ "ok": true, "models": [], "source": "omp-cli", "error": e.to_string() }),
        Ok(Ok(out)) if !out.status.success() => json!({ "ok": true, "models": [], "source": "omp-cli", "error": format!("omp models --json exited with {}", out.status) }),
        Ok(Ok(out)) => match serde_json::from_str::<Value>(String::from_utf8_lossy(&out.stdout).trim()) {
            Ok(doc) => {
                let items = doc.as_array().or_else(|| doc.get("models").and_then(Value::as_array)).map(Vec::as_slice).unwrap_or(&[]);
                let (mut models, mut seen) = (Vec::new(), std::collections::HashSet::new());
                for item in items {
                    let Some(obj) = item.as_object() else { continue };
                    let id = obj.get("selector").and_then(Value::as_str).map(str::to_string)
                        .or_else(|| Some(format!("{}/{}", obj.get("provider")?.as_str()?, obj.get("id")?.as_str()?)))
                        .or_else(|| obj.get("id").and_then(Value::as_str).map(str::to_string))
                        .unwrap_or_default().trim().to_string();
                    if id.is_empty() || !seen.insert(id.clone()) { continue; }
                    let raw_name = obj.get("name").and_then(Value::as_str).unwrap_or("").trim();
                    let label = if !raw_name.is_empty() && raw_name != id { format!("{raw_name} ({id})") } else { id.clone() };
                    let efforts: Vec<String> = obj.get("thinking").and_then(Value::as_array)
                        .map(|a| a.iter().filter_map(|v| v.as_str().map(str::to_string).or_else(|| Some(v.to_string()))).filter(|s| !s.is_empty()).collect())
                        .unwrap_or_default();
                    models.push(json!({ "id": id, "label": label, "efforts": efforts }));
                }
                json!({ "ok": true, "models": models, "source": "omp-cli" })
            }
            Err(_) => json!({ "ok": true, "models": [], "source": "omp-cli", "error": "omp models --json 输出不是合法 JSON" }),
        },
    };
    if let Ok(mut g) = CACHE.get_or_init(|| Mutex::new(None)).lock() { *g = Some((bin, now, res.clone())); }
    res
}

fn err_resp(status: StatusCode, msg: impl Into<String>, code: &str) -> Response<RespBody> {
    json_resp(status, json!({ "error": msg.into(), "code": code }), &[])
}
fn ok_err_resp(status: StatusCode, msg: impl Into<String>, code: &str) -> Response<RespBody> {
    json_resp(status, json!({ "ok": false, "error": msg.into(), "code": code }), &[])
}
fn internal_err_resp(status: StatusCode, code: &str) -> Response<RespBody> {
    json_resp(status, json!({ "ok": false, "code": code }), &[])
}
fn is_json_content_type(headers: &HeaderMap) -> bool {
    headers.get(header::CONTENT_TYPE).and_then(|v| v.to_str().ok())
        .is_some_and(|s| s.trim().to_ascii_lowercase().starts_with("application/json"))
}
fn parse_query_map(query: Option<&str>) -> HashMap<String, String> {
    let mut map = HashMap::new();
    let Some(q) = query else { return map };
    for pair in q.split('&').filter(|p| !p.is_empty()) {
        let (k, v) = pair.split_once('=').unwrap_or((pair, ""));
        map.insert(
            decode_uri_component(&k.replace('+', " ")).unwrap_or_else(|| k.to_string()),
            decode_uri_component(&v.replace('+', " ")).unwrap_or_else(|| v.to_string()),
        );
    }
    map
}
fn is_valid_pane_id(s: &str) -> bool {
    !s.is_empty() && !s.starts_with('-') && s.len() <= 64
        && s.bytes().all(|b| b.is_ascii_alphanumeric() || b"._:@/-".contains(&b))
}
fn is_valid_mail_id(s: &str) -> bool {
    let b = s.as_bytes();
    b.len() >= 22 && b[13] == b'-' && b[20] == b'-'
        && b[..13].iter().all(u8::is_ascii_digit)
        && b[14..20].iter().all(u8::is_ascii_digit)
        && b[21..].iter().all(|c| c.is_ascii_alphanumeric() || *c == b'_' || *c == b'-')
}
fn is_valid_engine_short(s: &str) -> bool {
    (1..=16).contains(&s.len()) && s.bytes().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
}
fn is_allowed_internal_host(headers: &HeaderMap, port: u16) -> bool {
    let h = headers.get(header::HOST).and_then(|v| v.to_str().ok()).map(|s| s.trim().to_ascii_lowercase()).unwrap_or_default();
    h == format!("127.0.0.1:{port}") || h == format!("localhost:{port}") || h == format!("[::1]:{port}")
}
fn expand_home_path(raw: &str) -> String {
    expand_tilde(raw, &allowlist_homedir()).unwrap_or_else(|| raw.to_string())
}
fn sanitize_rotate_target_arg(raw: Option<&str>, kind: &str) -> Result<Option<String>, String> {
    let s = raw.unwrap_or("").trim();
    if s.is_empty() { return Ok(None); }
    if s.len() > 128 { return Err("长度不能超过 128".into()); }
    match kind {
        "model" if !s.bytes().all(|b| b.is_ascii_alphanumeric() || b"._:/@()[] -".contains(&b)) => {
            Err("模型名仅允许字符 [A-Za-z0-9._:/@()\\[\\] -] 且长度 ≤ 128".into())
        }
        "profile" if !s.bytes().all(|b| b.is_ascii_alphanumeric() || b"._:-".contains(&b)) => {
            Err("目标副本标识仅允许字符 [A-Za-z0-9._:-] 且长度 ≤ 128".into())
        }
        "model" | "profile" => Ok(Some(s.to_string())),
        _ => {
            if !s.bytes().all(|b| b.is_ascii_alphanumeric() || b"._:/@-".contains(&b)) {
                return Err("仅允许字符 [A-Za-z0-9._:/@-] 且长度 ≤ 128".into());
            }
            if kind == "engine" && !has_engine(s) { return Err(format!("不支持的引擎: {s}")); }
            Ok(Some(s.to_string()))
        }
    }
}

async fn read_json_limited(req: Request<Incoming>, max_bytes: usize, reject_non_obj: bool) -> Result<Value, Response<RespBody>> {
    let declared = req.headers().get(header::CONTENT_LENGTH).and_then(|v| v.to_str().ok()).map(|s| s.trim().to_string());
    if let Some(ref raw) = declared {
        if raw.is_empty() || !raw.bytes().all(|b| b.is_ascii_digit()) {
            return Err(ok_err_resp(StatusCode::BAD_REQUEST, "invalid_body", "invalid_body"));
        }
        if raw.parse::<usize>().unwrap_or(usize::MAX) > max_bytes {
            return Err(err_resp(StatusCode::PAYLOAD_TOO_LARGE, "请求体超过大小限制", "payload_too_large"));
        }
    }
    let (mut acc, mut body) = (Vec::new(), req.into_body());
    while let Some(frame) = body.frame().await {
        let frame = frame.map_err(|_| err_resp(StatusCode::BAD_REQUEST, "非法 JSON 请求体", "invalid_body"))?;
        if let Some(d) = frame.data_ref() {
            if acc.len() + d.len() > max_bytes {
                return Err(err_resp(StatusCode::PAYLOAD_TOO_LARGE, "请求体超过大小限制", "payload_too_large"));
            }
            acc.extend_from_slice(d);
        }
    }
    if let Some(raw) = declared && let Ok(n) = raw.parse::<usize>() && acc.len() != n {
        return Err(ok_err_resp(StatusCode::BAD_REQUEST, "invalid_body", "invalid_body"));
    }
    if acc.is_empty() {
        return if reject_non_obj { Err(ok_err_resp(StatusCode::BAD_REQUEST, "invalid_json", "invalid_json")) } else { Ok(json!({})) };
    }
    let val: Value = serde_json::from_slice(&acc).map_err(|_| err_resp(StatusCode::BAD_REQUEST, "非法 JSON 请求体", "invalid_json"))?;
    if reject_non_obj && !val.is_object() {
        return Err(ok_err_resp(StatusCode::BAD_REQUEST, "invalid_body", "invalid_body"));
    }
    Ok(val)
}

async fn read_internal_mail_body(req: Request<Incoming>) -> Result<Value, Response<RespBody>> {
    let declared = req.headers().get(header::CONTENT_LENGTH).and_then(|v| v.to_str().ok()).map(|s| s.trim().to_string());
    if let Some(ref raw) = declared {
        if raw.is_empty() || !raw.bytes().all(|b| b.is_ascii_digit()) {
            return Err(internal_err_resp(StatusCode::BAD_REQUEST, "invalid_body"));
        }
        if raw.parse::<usize>().unwrap_or(usize::MAX) > INTERNAL_MAIL_BODY_MAX {
            return Err(internal_err_resp(StatusCode::PAYLOAD_TOO_LARGE, "body_too_large"));
        }
    }
    let (mut acc, mut body) = (Vec::new(), req.into_body());
    while let Some(frame) = body.frame().await {
        let frame = frame.map_err(|_| internal_err_resp(StatusCode::BAD_REQUEST, "invalid_body"))?;
        if let Some(d) = frame.data_ref() {
            if acc.len() + d.len() > INTERNAL_MAIL_BODY_MAX {
                return Err(internal_err_resp(StatusCode::PAYLOAD_TOO_LARGE, "body_too_large"));
            }
            acc.extend_from_slice(d);
        }
    }
    if let Some(raw) = declared && let Ok(n) = raw.parse::<usize>() && acc.len() != n {
        return Err(internal_err_resp(StatusCode::BAD_REQUEST, "invalid_body"));
    }
    let val: Value = serde_json::from_slice(&acc).map_err(|_| internal_err_resp(StatusCode::BAD_REQUEST, "invalid_json"))?;
    let Some(obj) = val.as_object() else {
        return Err(internal_err_resp(StatusCode::BAD_REQUEST, "invalid_body"));
    };
    if obj.keys().any(|k| !INTERNAL_MAIL_FIELDS.contains(&k.as_str())) {
        return Err(internal_err_resp(StatusCode::BAD_REQUEST, "unknown_field"));
    }
    Ok(val)
}

async fn call_core_rpc_detailed(sock: &Path, method: &str, params: Value, timeout: Duration) -> Result<Value, CoreRpcErr> {
    let inner = tokio::time::timeout(timeout, async {
        let stream = UnixStream::connect(sock).await.map_err(|e| {
            CoreRpcErr::transport(if e.kind() == std::io::ErrorKind::NotFound { "ENOENT" } else { "ECONNREFUSED" }, e.to_string())
        })?;
        let (reader, mut writer) = stream.into_split();
        let req = RpcRequest {
            v: 1, id: json!(1), method: method.to_string(),
            caller: Some(RpcCaller {
                pid: Some(std::process::id()),
                cwd: std::env::current_dir().ok().map(|p| p.to_string_lossy().into_owned()),
                ..Default::default()
            }),
            params, ..Default::default()
        };
        let mut line = serde_json::to_string(&req).map_err(|e| CoreRpcErr::transport("INTERNAL_ERROR", e.to_string()))?;
        line.push('\n');
        writer.write_all(line.as_bytes()).await.map_err(|e| CoreRpcErr::transport("ECONNRESET", e.to_string()))?;
        writer.flush().await.map_err(|e| CoreRpcErr::transport("ECONNRESET", e.to_string()))?;
        let mut resp_line = String::new();
        let n = BufReader::new(reader).read_line(&mut resp_line).await.map_err(|e| CoreRpcErr::transport("ECONNRESET", e.to_string()))?;
        if n == 0 || resp_line.len() > MAX_NDJSON_FRAME_BYTES {
            return Err(CoreRpcErr::transport("ECONNRESET", "核心响应为空或超过大小限制"));
        }
        let resp: RpcResponse<Value> = serde_json::from_str(&resp_line).map_err(|e| CoreRpcErr::transport("INTERNAL_ERROR", e.to_string()))?;
        if resp.ok {
            Ok(resp.result.unwrap_or_else(|| json!({})))
        } else if let Some(err) = resp.error {
            Err(CoreRpcErr { code: err.code, message: err.message, exit_code: Some(err.exit_code) })
        } else {
            Err(CoreRpcErr::transport("INTERNAL_ERROR", "核心返回未知错误"))
        }
    }).await;
    inner.unwrap_or_else(|_| Err(CoreRpcErr::transport("ETIMEDOUT", format!("核心 RPC {method} 超时"))))
}

fn recall_status_for(code: &str) -> StatusCode {
    match code {
        "invalid_target" => StatusCode::BAD_REQUEST,
        "stash_not_found" | "not_found" => StatusCode::NOT_FOUND,
        "stash_without_mail" | "ambiguous_id" | "in_flight" => StatusCode::CONFLICT,
        "log_failed" | "transition_refused" => StatusCode::INTERNAL_SERVER_ERROR,
        _ => StatusCode::CONFLICT,
    }
}
fn recall_error_msg(code: &str, id: &str, stash_id: &str, fallback: &str) -> String {
    match code {
        "stash_not_found" => format!("未找到暂存 {stash_id}"),
        "not_found" => format!("未找到信件 {id}"),
        "stash_without_mail" => "暂存未绑定信件，无法撤回".to_string(),
        "ambiguous_id" => "信件 ID 在多个项目重号，拒绝猜测".to_string(),
        "invalid_target" => "必须且只能提供 id 或 stash_id".to_string(),
        _ => fallback.to_string(),
    }
}
fn resolve_schedule_project_guard(raw_dir: &str) -> Result<PathBuf, (StatusCode, String)> {
    let trimmed = raw_dir.trim();
    if trimmed.is_empty() { return Err((StatusCode::BAD_REQUEST, "缺少 dir".to_string())); }
    let expanded = expand_home_path(trimmed);
    let guard = for_browse(Path::new(&expanded));
    if !guard.ok { return Err((StatusCode::FORBIDDEN, guard.reason.unwrap_or_else(|| "路径不在允许根之内".into()))); }
    let resolved = guard.resolved.unwrap_or_else(|| PathBuf::from(&expanded));
    if !resolved.exists() { return Err((StatusCode::BAD_REQUEST, format!("目录不存在: {}", resolved.display()))); }
    let proj = read_project(&resolved).map_err(|_| (StatusCode::BAD_REQUEST, "目标项目 roster.md 解析失败".into()))?;
    if !proj.initialized { return Err((StatusCode::CONFLICT, "目标未初始化（无 ledger/roster.md）".into())); }
    Ok(resolved)
}
fn find_registered_project_root(raw_root: &str) -> Option<PathBuf> {
    let real = fs::canonicalize(raw_root.trim()).ok()?;
    read_watchdog_registry().into_iter().find_map(|entry| {
        let dir = Path::new(&entry.dir);
        if !dir.join("ledger/roster.md").exists() { return None; }
        fs::canonicalize(dir).ok().filter(|r| *r == real)
    })
}
fn normalize_seat_states(res: &Value) -> Value {
    let baseline_ready = res.get("baselineReady").and_then(Value::as_bool).unwrap_or(false);
    let seq = res.get("seq").and_then(Value::as_u64).unwrap_or(0);
    if let Some(bt) = res.get("byTerminal").and_then(Value::as_object) {
        return json!({ "ok": true, "baselineReady": baseline_ready, "seq": seq, "byTerminal": bt });
    }
    let mut by_term = Map::new();
    for entry in res.get("seats").and_then(Value::as_array).into_iter().flatten() {
        let key = entry.get("terminal").and_then(Value::as_str).map(str::trim).filter(|s| !s.is_empty())
            .or_else(|| entry.get("terminalName").and_then(Value::as_str).map(str::trim).filter(|s| !s.is_empty()));
        if let Some(k) = key { by_term.insert(k.to_string(), entry.clone()); }
    }
    json!({ "ok": true, "baselineReady": baseline_ready, "seq": seq, "byTerminal": by_term })
}

impl CoreForwards {
    pub fn new(core_sock: PathBuf, auth: Arc<AuthEngine>, listen_port: u16, max_body_bytes: usize) -> Self {
        let agent_panel_data_dir = std::env::var("AGENT_PANEL_DATA_DIR").ok().map(|s| s.trim().to_string()).filter(|s| !s.is_empty()).map(PathBuf::from);
        Self { core_sock, auth, listen_port, max_body_bytes, agent_panel_data_dir }
    }

    async fn rpc(&self, method: &str, params: Value, timeout: Duration) -> Result<Value, CoreRpcErr> {
        call_core_rpc_detailed(&self.core_sock, method, params, timeout).await
    }

    async fn require_portal_auth(&self, headers: &HeaderMap) -> Result<AuthResult, Response<RespBody>> {
        let auth = self.auth.verify_portal_auth(headers).await;
        if !auth.authenticated {
            return Err(err_resp(StatusCode::UNAUTHORIZED, "未鉴权：请先完成门户设备白名单认证", "unauthorized"));
        }
        Ok(auth)
    }

    async fn guard_mail_json_post(&self, method: &Method, headers: &HeaderMap) -> Result<AuthResult, Response<RespBody>> {
        if let Err(reason) = check_same_origin(method, headers) { return Err(err_resp(StatusCode::FORBIDDEN, reason, "invalid_origin")); }
        if !is_json_content_type(headers) {
            return Err(err_resp(StatusCode::UNSUPPORTED_MEDIA_TYPE, "POST 请求必须携带 Content-Type: application/json", "unsupported_media_type"));
        }
        let auth = self.require_portal_auth(headers).await?;
        if auth.role == "watch" { return Err(err_resp(StatusCode::FORBIDDEN, "只读观察设备无权操作邮局投递", "forbidden_watch_role")); }
        Ok(auth)
    }

    pub async fn handle(&self, req: Request<Incoming>, pathname: &str, query: Option<&str>, peer_ip: IpAddr) -> Response<RespBody> {
        match pathname {
            "/_portal/api/seat-states" => self.portal_seat_states(req).await,
            "/_portal/api/mail/state" => self.portal_mail_state(req).await,
            "/_portal/api/mail/manual-send" => self.portal_mail_manual_send(req).await,
            "/_portal/api/mail/copied" => self.portal_mail_copied(req).await,
            "/_portal/api/mail/recall" => self.portal_mail_recall(req).await,
            "/_portal/api/rotate/active" => self.portal_rotate_active(req).await,
            "/_portal/api/decision/dismiss" => self.portal_decision_dismiss(req).await,
            "/_internal/mail/system-now" => self.internal_mail_system_now(req, peer_ip).await,
            _ => match normalize_init_subpath(pathname) {
                Some(sub) => self.handle_init(req, sub, query).await,
                None => err_resp(StatusCode::NOT_FOUND, "not found", "not_found"),
            },
        }
    }

    async fn portal_seat_states(&self, req: Request<Incoming>) -> Response<RespBody> {
        if req.method() != Method::GET { return json_resp(StatusCode::METHOD_NOT_ALLOWED, json!({ "error": "仅支持 GET" }), &[]); }
        if let Err(r) = self.require_portal_auth(req.headers()).await { return r; }
        match self.rpc("seat.state.list", json!({ "fresh": false }), Duration::from_secs(5)).await {
            Ok(v) => json_resp(StatusCode::OK, normalize_seat_states(&v), &[]),
            Err(_) => json_resp(StatusCode::OK, json!({ "ok": true, "baselineReady": false, "seq": 0, "byTerminal": {} }), &[]),
        }
    }

    async fn portal_rotate_active(&self, req: Request<Incoming>) -> Response<RespBody> {
        if req.method() != Method::GET { return json_resp(StatusCode::METHOD_NOT_ALLOWED, json!({ "error": "仅支持 GET" }), &[]); }
        if let Err(r) = self.require_portal_auth(req.headers()).await { return r; }
        match self.rpc("rotate.active", json!({}), Duration::from_secs(5)).await {
            Ok(res) => json_resp(StatusCode::OK, json!({
                "ok": true,
                "active": res.get("active").and_then(Value::as_array).cloned().unwrap_or_default(),
                "locks": res.get("locks").and_then(Value::as_array).cloned().unwrap_or_default(),
                "overThresholds": res.get("overThresholds").and_then(Value::as_array).cloned().unwrap_or_default(),
            }), &[]),
            Err(e) => { let (st, msg, code) = e.http_mapped("读取活跃会话新生状态失败"); ok_err_resp(st, msg, &code) }
        }
    }

    async fn portal_decision_dismiss(&self, req: Request<Incoming>) -> Response<RespBody> {
        if req.method() != Method::POST { return json_resp(StatusCode::METHOD_NOT_ALLOWED, json!({ "error": "仅支持 POST" }), &[]); }
        if let Err(r) = self.guard_mail_json_post(req.method(), req.headers()).await { return r; }
        let body = match read_json_limited(req, self.max_body_bytes, false).await { Ok(v) => v, Err(r) => return r };
        let project_root = body.get("projectRoot").or_else(|| body.get("dir")).and_then(Value::as_str).unwrap_or("").trim();
        let seat = body.get("seat").and_then(Value::as_str).unwrap_or("").trim();
        if project_root.is_empty() || seat.is_empty() {
            return err_resp(StatusCode::BAD_REQUEST, "缺少 projectRoot 或 seat", "invalid_params");
        }
        match self.rpc("decision.dismiss", json!({ "projectRoot": project_root, "seat": seat }), Duration::from_secs(5)).await {
            Ok(res) => json_resp(StatusCode::OK, json!({
                "ok": true,
                "seat": seat,
                "dismissed": res.get("dismissed").and_then(Value::as_bool).unwrap_or(false),
            }), &[]),
            Err(e) => { let (st, msg, code) = e.http_mapped("清除决策标记失败"); ok_err_resp(st, msg, &code) }
        }
    }

    async fn portal_mail_state(&self, req: Request<Incoming>) -> Response<RespBody> {
        if req.method() != Method::GET { return json_resp(StatusCode::METHOD_NOT_ALLOWED, json!({ "error": "仅支持 GET" }), &[]); }
        let auth = match self.require_portal_auth(req.headers()).await { Ok(a) => a, Err(r) => return r };
        let is_watch = auth.role == "watch";
        match self.rpc("mail.state", json!({ "watch": is_watch }), Duration::from_secs(5)).await {
            Ok(res) => {
                let raw = res.get("panes").cloned().unwrap_or_else(|| json!({}));
                let panes = if is_watch { redact_mail_state_for_watch(raw) } else { raw };
                json_resp(StatusCode::OK, json!({ "ok": res.get("ok").and_then(Value::as_bool).unwrap_or(true), "panes": panes }), &[])
            }
            Err(e) => { let (st, msg, code) = e.http_mapped("读取邮局状态失败"); err_resp(st, msg, &code) }
        }
    }

    async fn portal_mail_manual_send(&self, req: Request<Incoming>) -> Response<RespBody> {
        if req.method() != Method::POST { return json_resp(StatusCode::METHOD_NOT_ALLOWED, json!({ "error": "仅支持 POST" }), &[]); }
        if let Err(r) = self.guard_mail_json_post(req.method(), req.headers()).await { return r; }
        let body = match read_json_limited(req, self.max_body_bytes, false).await { Ok(v) => v, Err(r) => return r };
        let pane_id = body.get("pane_id").and_then(Value::as_str).unwrap_or("").trim();
        if !is_valid_pane_id(pane_id) { return err_resp(StatusCode::BAD_REQUEST, "缺少或非法的 pane_id", "invalid_pane_id"); }
        match self.rpc("mail.admin.manualSend", json!({ "pane_id": pane_id }), Duration::from_secs(90)).await {
            Ok(res) => {
                let ec = res.get("error").or_else(|| res.get("code")).and_then(Value::as_str).unwrap_or("");
                if res.get("ok").and_then(Value::as_bool) == Some(false) && ec == "no_route" {
                    return ok_err_resp(StatusCode::NOT_FOUND, "no_route", "no_route");
                }
                let mut out = res.as_object().cloned().unwrap_or_default();
                let ok = if ec == "not_empty" && res.get("ok").and_then(Value::as_bool) == Some(false) {
                    out.insert("error".into(), json!("not_empty")); false
                } else {
                    out.get("ok").and_then(Value::as_bool).unwrap_or(false)
                };
                out.insert("ok".into(), json!(ok));
                json_resp(StatusCode::OK, Value::Object(out), &[])
            }
            Err(e) if e.code == "no_route" || e.code == "NOT_FOUND" => ok_err_resp(StatusCode::NOT_FOUND, "no_route", "no_route"),
            Err(e) if e.code == "not_empty" => ok_err_resp(StatusCode::OK, "not_empty", "not_empty"),
            Err(e) => { let (st, msg, code) = e.http_mapped("手动投递失败"); ok_err_resp(st, msg, &code) }
        }
    }

    async fn portal_mail_copied(&self, req: Request<Incoming>) -> Response<RespBody> {
        if req.method() != Method::POST { return json_resp(StatusCode::METHOD_NOT_ALLOWED, json!({ "error": "仅支持 POST" }), &[]); }
        if let Err(r) = self.guard_mail_json_post(req.method(), req.headers()).await { return r; }
        let body = match read_json_limited(req, self.max_body_bytes, false).await { Ok(v) => v, Err(r) => return r };
        let stash_id = body.get("stash_id").and_then(Value::as_str).unwrap_or("").trim();
        if stash_id.is_empty() { return err_resp(StatusCode::BAD_REQUEST, "缺少 stash_id", "invalid_stash_id"); }
        match self.rpc("mail.admin.copied", json!({ "stash_id": stash_id }), Duration::from_secs(10)).await {
            Ok(r) if r.get("ok").and_then(Value::as_bool) == Some(true) => {
                json_resp(StatusCode::OK, json!({ "ok": true, "stashId": stash_id, "role": r.get("role").cloned().unwrap_or(Value::Null) }), &[])
            }
            Ok(_) => err_resp(StatusCode::NOT_FOUND, format!("未找到暂存 {stash_id}"), "stash_not_found"),
            Err(e) => { let (st, msg, code) = e.http_mapped("标记已复制失败"); ok_err_resp(st, msg, &code) }
        }
    }

    async fn portal_mail_recall(&self, req: Request<Incoming>) -> Response<RespBody> {
        if req.method() != Method::POST { return json_resp(StatusCode::METHOD_NOT_ALLOWED, json!({ "error": "仅支持 POST" }), &[]); }
        if let Err(r) = self.guard_mail_json_post(req.method(), req.headers()).await { return r; }
        let body = match read_json_limited(req, self.max_body_bytes, false).await { Ok(v) => v, Err(r) => return r };
        let id = body.get("id").and_then(Value::as_str).unwrap_or("").trim();
        let stash_id = body.get("stash_id").and_then(Value::as_str).unwrap_or("").trim();
        if id.is_empty() == stash_id.is_empty() { return err_resp(StatusCode::BAD_REQUEST, "必须且只能提供 id 或 stash_id", "invalid_target"); }
        let params = if !stash_id.is_empty() { json!({ "stash_id": stash_id }) } else { json!({ "id": id }) };
        match self.rpc("mail.admin.recall", params, Duration::from_secs(15)).await {
            Ok(res) if res.get("ok").and_then(Value::as_bool) == Some(true) => json_resp(StatusCode::OK, json!({
                "ok": true, "id": res.get("id").cloned().unwrap_or_else(|| if id.is_empty() { Value::Null } else { json!(id) }),
                "role": res.get("role").cloned().unwrap_or(Value::Null),
                "deadReason": res.get("deadReason").cloned().unwrap_or_else(|| json!("recalled")),
                "stashesDeleted": res.get("stashesDeleted").cloned().unwrap_or_else(|| json!(0)),
                "idempotent": res.get("idempotent").and_then(Value::as_bool).unwrap_or(false),
            }), &[]),
            Ok(res) => {
                let mut code = res.get("code").or_else(|| res.get("error")).and_then(Value::as_str).unwrap_or("recall_failed").trim();
                if code == "NOT_FOUND" { code = if !stash_id.is_empty() { "stash_not_found" } else { "not_found" }; }
                let msg = res.get("message").and_then(Value::as_str).map(str::trim).filter(|m| !m.is_empty() && *m != code)
                    .map(String::from).unwrap_or_else(|| recall_error_msg(code, id, stash_id, &format!("撤回信件失败：{code}")));
                json_resp(recall_status_for(code), json!({ "ok": false, "error": msg, "code": code, "state": res.get("state").cloned().unwrap_or(Value::Null), "deadReason": res.get("deadReason").cloned().unwrap_or(Value::Null) }), &[])
            }
            Err(e) => {
                let code = if RECALL_KNOWN_CODES.contains(&e.code.as_str()) { e.code.as_str() }
                    else if RECALL_KNOWN_CODES.contains(&e.message.trim()) { e.message.trim() }
                    else if e.code == "NOT_FOUND" { if !stash_id.is_empty() { "stash_not_found" } else { "not_found" } }
                    else { "" };
                if !code.is_empty() {
                    let fb = if !e.message.trim().is_empty() && e.message.trim() != code { e.message.trim().to_string() } else { format!("撤回信件失败：{code}") };
                    return json_resp(recall_status_for(code), json!({ "ok": false, "error": recall_error_msg(code, id, stash_id, &fb), "code": code, "state": null, "deadReason": null }), &[]);
                }
                let (st, msg, mapped) = e.http_mapped("撤回信件失败");
                ok_err_resp(st, msg, &mapped)
            }
        }
    }

    async fn internal_mail_system_now(&self, req: Request<Incoming>, peer_ip: IpAddr) -> Response<RespBody> {
        if !is_loopback_ip(peer_ip) {
            return internal_err_resp(StatusCode::FORBIDDEN, "forbidden");
        }
        if !is_allowed_internal_host(req.headers(), self.listen_port) {
            return internal_err_resp(StatusCode::FORBIDDEN, "forbidden");
        }
        if check_same_origin(req.method(), req.headers()).is_err() {
            return internal_err_resp(StatusCode::FORBIDDEN, "invalid_origin");
        }
        if req.method() != Method::POST {
            return internal_err_resp(StatusCode::METHOD_NOT_ALLOWED, "method_not_allowed");
        }
        if !is_json_content_type(req.headers()) {
            return internal_err_resp(StatusCode::UNSUPPORTED_MEDIA_TYPE, "unsupported_media_type");
        }
        let body = match read_internal_mail_body(req).await { Ok(v) => v, Err(r) => return r };
        let Some(obj) = body.as_object() else { return internal_err_resp(StatusCode::BAD_REQUEST, "invalid_body"); };
        let Some(dir) = obj.get("root").and_then(Value::as_str).and_then(find_registered_project_root) else {
            return internal_err_resp(StatusCode::NOT_FOUND, "no_route");
        };
        let role = obj.get("role").and_then(Value::as_str).unwrap_or("").trim();
        if role.is_empty() { return internal_err_resp(StatusCode::BAD_REQUEST, "invalid_role"); }
        let Ok(roster) = parse_roster(&dir) else { return internal_err_resp(StatusCode::NOT_FOUND, "no_route"); };
        let Some(m) = roster.members.iter().find(|m| m.role == role) else { return internal_err_resp(StatusCode::NOT_FOUND, "no_route"); };
        if role == "human" || m.hc_term.as_deref().map(str::trim).is_none_or(|t| t.is_empty() || t == "—") {
            return internal_err_resp(StatusCode::NOT_FOUND, "no_route");
        }
        let id = obj.get("id").and_then(Value::as_str).unwrap_or("").trim();
        if !is_valid_mail_id(id) { return internal_err_resp(StatusCode::BAD_REQUEST, "invalid_id"); }
        let mut params = json!({ "root": dir.to_string_lossy(), "role": role, "id": id });
        if let Some(eng) = obj.get("engine").and_then(Value::as_str).filter(|s| !s.is_empty()) {
            if !is_valid_engine_short(eng) { return internal_err_resp(StatusCode::BAD_REQUEST, "invalid_engine"); }
            params.as_object_mut().unwrap().insert("engine".into(), json!(eng));
        }
        if let Some(term) = obj.get("term").and_then(Value::as_str).filter(|s| !s.is_empty()) {
            if !is_valid_pane_id(term) { return internal_err_resp(StatusCode::BAD_REQUEST, "invalid_term"); }
            params.as_object_mut().unwrap().insert("term".into(), json!(term));
        }
        let await_ms: u64 = match obj.get("awaitMs") {
            None | Some(Value::Null) => 60_000,
            Some(v) => match v.as_f64().filter(|n| n.is_finite()) {
                Some(n) => n.trunc().clamp(1.0, 90_000.0) as u64,
                None => return internal_err_resp(StatusCode::BAD_REQUEST, "invalid_await_ms"),
            },
        };
        params.as_object_mut().unwrap().insert("awaitMs".into(), json!(await_ms));
        match self.rpc("mail.systemNow", params, Duration::from_millis((await_ms + 5_000).max(5_000))).await {
            Ok(res) => {
                let ok = res.get("ok").and_then(Value::as_bool).unwrap_or(false);
                let mut out = Map::new();
                out.insert("ok".into(), json!(ok));
                out.insert("id".into(), json!(id));
                for k in INTERNAL_OUT_KEYS {
                    if let Some(v) = res.get(*k).filter(|v| !v.is_null()) { out.insert((*k).into(), v.clone()); }
                }
                let st = if !ok && out.get("code").and_then(Value::as_str) == Some("busy") { StatusCode::CONFLICT } else { StatusCode::OK };
                json_resp(st, Value::Object(out), &[])
            }
            Err(e) => {
                let (st, msg, code) = e.http_mapped("系统信同步投递失败");
                json_resp(st, json!({ "ok": false, "id": id, "code": code, "error": msg }), &[])
            }
        }
    }

    async fn handle_init(&self, req: Request<Incoming>, sub: &str, query: Option<&str>) -> Response<RespBody> {
        let (method, headers) = (req.method().clone(), req.headers().clone());
        let is_write = !matches!(method, Method::GET | Method::HEAD | Method::OPTIONS);
        if is_write {
            if let Err(reason) = check_same_origin(&method, &headers) { return err_resp(StatusCode::FORBIDDEN, reason, "invalid_origin"); }
            if !is_json_content_type(&headers) {
                return err_resp(StatusCode::UNSUPPORTED_MEDIA_TYPE, "POST 请求必须携带 Content-Type: application/json", "unsupported_media_type");
            }
        }
        let auth = match self.require_portal_auth(&headers).await {
            Ok(a) => a,
            Err(r) => return r,
        };
        if is_write && auth.role == "watch" {
            return err_resp(StatusCode::FORBIDDEN, "只读角色无权执行写操作", watch_reject_code(sub));
        }
        let q = parse_query_map(query);
        match (method, sub) {
            (Method::GET, "/api/alerts") => match self.rpc("watchdog.alerts", json!({}), Duration::from_secs(10)).await {
                Ok(res) => json_resp(StatusCode::OK, json!({ "ok": true, "alerts": res.get("alerts").cloned().unwrap_or_else(|| json!([])), "projects": res.get("projects").cloned().unwrap_or_else(|| json!([])) }), &[]),
                Err(_) => json_resp(StatusCode::OK, json!({ "ok": true, "alerts": [], "projects": [] }), &[]),
            },
            (Method::GET, "/api/rotate/settings") => match self.rpc("rotate.settingsGet", json!({}), Duration::from_secs(10)).await {
                Ok(r) => json_resp(StatusCode::OK, json!({ "ok": true, "settings": r.get("settings").cloned().unwrap_or_else(|| json!({})), "defaults": r.get("defaults").cloned().unwrap_or_else(|| json!({})), "path": r.get("path").cloned().unwrap_or(Value::Null) }), &[]),
                Err(e) => { let (st, msg, code) = e.http_mapped("读取全局会话新生设置失败"); ok_err_resp(st, msg, &code) }
            },
            (Method::POST, "/api/rotate/settings") => {
                let body = match read_json_limited(req, self.max_body_bytes, false).await { Ok(v) => v, Err(r) => return r };
                let patch = body.get("settings").filter(|v| v.is_object()).cloned().unwrap_or(body);
                match self.rpc("rotate.settingsSave", json!({ "settings": patch }), Duration::from_secs(10)).await {
                    Ok(r) => json_resp(StatusCode::OK, json!({ "ok": true, "settings": r.get("settings").cloned().unwrap_or(patch), "path": r.get("path").cloned().unwrap_or(Value::Null) }), &[]),
                    Err(e) => {
                        let (st, msg, code) = e.http_mapped("保存全局会话新生设置失败");
                        if st == StatusCode::BAD_REQUEST { err_resp(st, format!("保存全局会话新生设置失败：{msg}"), "invalid_rotate_settings") } else { err_resp(st, msg, &code) }
                    }
                }
            }
            (Method::POST, "/api/rotate/settings/reset") => match self.rpc("rotate.settingsReset", json!({}), Duration::from_secs(10)).await {
                Ok(r) => json_resp(StatusCode::OK, json!({ "ok": true, "settings": r.get("settings").cloned().unwrap_or_else(|| json!({})), "path": r.get("path").cloned().unwrap_or(Value::Null) }), &[]),
                Err(e) => { let (st, msg, code) = e.http_mapped("重置全局会话新生设置失败"); ok_err_resp(st, msg, &code) }
            },
            (Method::GET, "/api/limits") => match self.rpc("limits.get", json!({}), Duration::from_secs(10)).await {
                Ok(r) => json_resp(StatusCode::OK, json!({ "ok": true, "limits": r.get("limits").cloned().unwrap_or_else(|| json!({})), "defaults": r.get("defaults").cloned().unwrap_or_else(|| json!({})), "ranges": r.get("ranges").cloned().unwrap_or_else(|| json!({})), "path": r.get("path").cloned().unwrap_or(Value::Null) }), &[]),
                Err(e) => { let (st, msg, code) = e.http_mapped("读取并行上限失败"); ok_err_resp(st, msg, &code) }
            },
            (Method::POST, "/api/limits") => {
                let body = match read_json_limited(req, self.max_body_bytes, false).await { Ok(v) => v, Err(r) => return r };
                match self.rpc("limits.set", body, Duration::from_secs(10)).await {
                    Ok(r) => json_resp(StatusCode::OK, json!({ "ok": true, "limits": r.get("limits").cloned().unwrap_or_else(|| json!({})), "defaults": r.get("defaults").cloned().unwrap_or_else(|| json!({})), "ranges": r.get("ranges").cloned().unwrap_or_else(|| json!({})), "clamped": r.get("clamped").cloned().unwrap_or_else(|| json!([])), "path": r.get("path").cloned().unwrap_or(Value::Null) }), &[]),
                    Err(e) => {
                        let (st, msg, code) = e.http_mapped("保存并行上限失败");
                        if st == StatusCode::BAD_REQUEST { err_resp(st, format!("保存并行上限失败：{msg}"), "invalid_limits") } else { err_resp(st, msg, &code) }
                    }
                }
            }
            (Method::GET, "/api/rotate/capabilities") => self.init_rotate_capabilities().await,
            (Method::POST, "/api/rotate/trigger") => self.init_rotate_trigger(req).await,
            (Method::GET, "/api/schedules") => {
                let dir = match resolve_schedule_project_guard(q.get("dir").map(String::as_str).unwrap_or("")) { Ok(p) => p, Err((st, msg)) => return json_resp(st, json!({ "error": msg }), &[]) };
                let dir_s = dir.to_string_lossy().into_owned();
                let recipients: Vec<String> = {
                    let members = parse_roster(&dir).ok().map(|r| r.members).filter(|m| !m.is_empty())
                        .or_else(|| read_project(&dir).ok().map(|p| p.members)).unwrap_or_default();
                    let (mut out, mut seen) = (Vec::new(), std::collections::HashSet::new());
                    for m in members {
                        if m.role == "human" || m.name == "human" || m.position == "human" { continue; }
                        let name = if m.name.trim().is_empty() { m.role.trim() } else { m.name.trim() };
                        if name.is_empty() || name == "human" || !seen.insert(name.to_string()) { continue; }
                        out.push(name.to_string());
                    }
                    out
                };
                match self.rpc("schedule.list", json!({ "projectRoot": dir_s }), Duration::from_secs(10)).await {
                    Ok(r) => json_resp(StatusCode::OK, json!({ "ok": true, "projectRoot": r.get("projectRoot").cloned().unwrap_or_else(|| json!(dir_s)), "recipients": recipients, "tasks": r.get("tasks").and_then(Value::as_array).cloned().unwrap_or_default() }), &[]),
                    Err(e) => { let (st, msg, code) = e.http_mapped("计划任务操作失败"); err_resp(st, msg, &code) }
                }
            }
            (Method::POST, "/api/schedules") => self.init_schedule_post(req, "schedule.upsert").await,
            (Method::POST, "/api/schedules/toggle") => self.init_schedule_post(req, "schedule.toggle").await,
            (Method::POST, "/api/schedules/delete") => self.init_schedule_post(req, "schedule.delete").await,
            (Method::POST, "/api/schedules/run-now") => self.init_schedule_post(req, "schedule.runNow").await,
            (Method::GET, "/api/subcli/omp-models") => json_resp(StatusCode::OK, collect_omp_subcli_models().await, &[]),
            (Method::GET, "/api/subcli/worktrees") => {
                let dir = match resolve_schedule_project_guard(q.get("dir").map(String::as_str).unwrap_or("")) { Ok(p) => p, Err((st, msg)) => return json_resp(st, json!({ "error": msg }), &[]) };
                match self.rpc("subcli.worktrees", json!({ "projectRoot": dir.to_string_lossy() }), Duration::from_secs(15)).await {
                    Ok(r) => json_resp(StatusCode::OK, r, &[]),
                    Err(e) => { let (st, msg, code) = e.http_mapped("读取 worktree 状态失败"); ok_err_resp(st, msg, &code) }
                }
            }
            (Method::POST, "/api/subcli/gc") => self.init_subcli_gc(req).await,
            _ => json_resp(StatusCode::METHOD_NOT_ALLOWED, json!({ "error": "不支持的方法" }), &[]),
        }
    }

    async fn init_rotate_capabilities(&self) -> Response<RespBody> {
        let cap_obj = |v: &Value| json!({ "ok": true, "updatedAt": v.get("updatedAt").cloned().unwrap_or(Value::Null), "agents": v.get("agents").and_then(Value::as_array).cloned().unwrap_or_default() });
        if let Ok(r) = self.rpc("rotate.capabilities", json!({}), Duration::from_secs(5)).await && r.is_object() {
            return json_resp(StatusCode::OK, cap_obj(&r), &[]);
        }
        let path = self.agent_panel_data_dir.clone().unwrap_or_else(|| allowlist_homedir().join(".agent-panel")).join("rotate-capabilities.json");
        if let Ok(txt) = fs::read_to_string(path) && let Ok(v) = serde_json::from_str::<Value>(&txt) && v.is_object() {
            return json_resp(StatusCode::OK, cap_obj(&v), &[]);
        }
        json_resp(StatusCode::OK, json!({ "ok": true, "updatedAt": null, "agents": [] }), &[])
    }

    async fn init_rotate_trigger(&self, req: Request<Incoming>) -> Response<RespBody> {
        let body = match read_json_limited(req, self.max_body_bytes, false).await { Ok(v) => v, Err(r) => return r };
        let raw_dir = body.get("dir").and_then(Value::as_str).unwrap_or("").trim();
        if raw_dir.is_empty() { return json_resp(StatusCode::BAD_REQUEST, json!({ "error": "缺少 dir" }), &[]); }
        let expanded = expand_home_path(raw_dir);
        let guard = for_browse(Path::new(&expanded));
        if !guard.ok { return json_resp(StatusCode::FORBIDDEN, json!({ "error": guard.reason.unwrap_or_default() }), &[]); }
        let resolved = guard.resolved.unwrap_or_else(|| PathBuf::from(&expanded));
        let role = body.get("role").and_then(Value::as_str).unwrap_or("").trim();
        let mode = body.get("mode").and_then(Value::as_str).unwrap_or("").trim().to_ascii_lowercase();
        if !matches!(mode.as_str(), "auto" | "force" | "cancel") {
            return err_resp(StatusCode::BAD_REQUEST, format!("非法 mode: {mode}（仅 auto / force / cancel）"), "invalid_mode");
        }
        let Ok(proj) = read_project(&resolved) else { return json_resp(StatusCode::BAD_REQUEST, json!({ "error": "目标项目 roster.md 解析失败" }), &[]); };
        if !proj.initialized { return err_resp(StatusCode::BAD_REQUEST, "目标未初始化（无 ledger/roster.md）", "not_initialized"); }
        let Some(member) = proj.members.iter().find(|m| m.role == role && m.role != "human") else {
            return err_resp(StatusCode::BAD_REQUEST, format!("角色 {} 不在目标项目 roster 成员表中", if role.is_empty() { "（空）" } else { role }), "invalid_role");
        };
        let hc_term = member.hc_term.as_deref().unwrap_or("").trim();
        if hc_term.is_empty() || hc_term == "—" { return err_resp(StatusCode::BAD_REQUEST, format!("角色 {role} 未锁定 hc 终端，无法触发会话新生"), "role_no_term"); }
        let engine_v = match sanitize_rotate_target_arg(body.get("targetEngine").and_then(Value::as_str), "engine") { Ok(v) => v, Err(r) => return err_resp(StatusCode::BAD_REQUEST, format!("targetEngine {r}"), "invalid_target_engine") };
        let model_v = match sanitize_rotate_target_arg(body.get("targetModel").and_then(Value::as_str), "model") { Ok(v) => v, Err(r) => return err_resp(StatusCode::BAD_REQUEST, format!("targetModel {r}"), "invalid_target_model") };
        let effort_v = match sanitize_rotate_target_arg(body.get("targetEffort").and_then(Value::as_str), "effort") { Ok(v) => v, Err(r) => return err_resp(StatusCode::BAD_REQUEST, format!("targetEffort {r}"), "invalid_target_effort") };
        let profile_v = match sanitize_rotate_target_arg(body.get("targetProfile").and_then(Value::as_str), "profile") { Ok(v) => v, Err(r) => return err_resp(StatusCode::BAD_REQUEST, format!("targetProfile {r}"), "invalid_target_profile") };
        let dir_s = resolved.to_string_lossy().into_owned();
        let mut params = json!({ "projectRoot": dir_s, "dir": dir_s, "role": role, "seat": role, "mode": mode });
        if let Some(m) = params.as_object_mut() {
            if let Some(v) = engine_v { m.insert("targetEngine".into(), json!(v)); }
            if let Some(v) = model_v { m.insert("targetModel".into(), json!(v)); }
            if let Some(v) = effort_v { m.insert("targetEffort".into(), json!(v)); }
            if let Some(v) = profile_v { m.insert("targetProfile".into(), json!(v)); }
        }
        if mode == "force" {
            let skip_wait = body.get("skipWait").and_then(Value::as_bool).unwrap_or(false);
            params.as_object_mut().unwrap().insert("skipWait".into(), json!(skip_wait));
            return match self.rpc("rotate.force", params, Duration::from_secs(30)).await {
                Ok(r) if r.get("ok").and_then(Value::as_bool) != Some(false) && r.get("started").and_then(Value::as_bool) == Some(true) => {
                    json_resp(StatusCode::OK, json!({ "ok": true, "started": true, "mode": mode, "role": role, "hcTerm": hc_term, "pid": r.get("pid").cloned().unwrap_or(Value::Null), "skipWait": skip_wait, "message": r.get("message").and_then(Value::as_str).unwrap_or("强制重生已启动") }), &[])
                }
                Ok(r) => {
                    let code = r.get("code").and_then(Value::as_str).unwrap_or("rotate_force_failed");
                    let st = match code { "profile_not_found" | "profile_engine_mismatch" => StatusCode::BAD_REQUEST, "rotate_in_progress" | "folded_draft_unrecoverable" | "CONFLICT" => StatusCode::CONFLICT, _ => StatusCode::BAD_GATEWAY };
                    json_resp(st, json!({ "ok": false, "started": false, "mode": mode, "role": role, "hcTerm": hc_term, "error": r.get("error").or_else(|| r.get("message")).and_then(Value::as_str).unwrap_or("核心未确认强制重生已启动"), "code": code }), &[])
                }
                Err(e) if e.code == "rotate_in_progress" || e.code == "folded_draft_unrecoverable" || e.code == "CONFLICT" => err_resp(StatusCode::CONFLICT, e.message, &e.code),
                Err(e) if e.code == "profile_not_found" || e.code == "profile_engine_mismatch" => err_resp(StatusCode::BAD_REQUEST, e.message, &e.code),
                Err(e) => { let (st, msg, code) = e.http_mapped("强制重生触发失败"); ok_err_resp(st, msg, &code) }
            };
        }
        let rpc_method = if mode == "auto" { "rotate.prepare" } else { "rotate.cancel" };
        if mode == "auto" { params.as_object_mut().unwrap().insert("shout".into(), json!(true)); }
        match self.rpc(rpc_method, params, Duration::from_secs(30)).await {
            Ok(r) => {
                let raw_out = r.get("output").and_then(Value::as_str).map(String::from)
                    .unwrap_or_else(|| format!("{}{}", r.get("stdout").and_then(Value::as_str).unwrap_or(""), r.get("stderr").and_then(Value::as_str).unwrap_or("")));
                let output = if raw_out.trim().is_empty() { "（无输出）".to_string() } else { raw_out.trim().to_string() };
                if r.get("ok").and_then(Value::as_bool) == Some(false) {
                    if let Some(c) = r.get("code").and_then(Value::as_str).filter(|c| matches!(*c, "profile_not_found" | "profile_engine_mismatch")) {
                        return ok_err_resp(StatusCode::BAD_REQUEST, r.get("error").and_then(Value::as_str).unwrap_or("profile error"), c);
                    }
                    return json_resp(StatusCode::OK, json!({ "ok": false, "mode": mode, "role": role, "hcTerm": hc_term, "exitCode": r.get("exitCode").and_then(Value::as_i64).unwrap_or(1), "output": output }), &[]);
                }
                let mut out = json!({ "ok": true, "mode": mode, "role": role, "hcTerm": hc_term, "exitCode": r.get("exitCode").and_then(Value::as_i64).unwrap_or(0), "output": output });
                if mode == "auto" && let Some(m) = out.as_object_mut() {
                    m.insert("shoutQueued".into(), json!(r.get("shoutQueued").and_then(Value::as_bool).unwrap_or(false)));
                    m.insert("shoutBackground".into(), json!(r.get("shoutBackground").and_then(Value::as_bool).unwrap_or(false)));
                }
                json_resp(StatusCode::OK, out, &[])
            }
            Err(e) if e.code == "profile_not_found" || e.code == "profile_engine_mismatch" => err_resp(StatusCode::BAD_REQUEST, e.message, &e.code),
            Err(e) if e.exit_code.is_some_and(|c| c > 0) && e.code != "INVALID_PARAMS" => json_resp(StatusCode::OK, json!({ "ok": false, "mode": mode, "role": role, "hcTerm": hc_term, "exitCode": e.exit_code.unwrap_or(1), "output": if e.message.trim().is_empty() { "（无输出）" } else { e.message.trim() } }), &[]),
            Err(e) => {
                let (st, msg, code) = e.http_mapped(&format!("{rpc_method} 执行失败"));
                let mut out = json!({ "ok": false, "error": msg, "code": code });
                if st == StatusCode::GATEWAY_TIMEOUT { out.as_object_mut().unwrap().insert("timeout".into(), json!(true)); }
                json_resp(st, out, &[])
            }
        }
    }

    async fn init_schedule_post(&self, req: Request<Incoming>, rpc_method: &str) -> Response<RespBody> {
        let body = match read_json_limited(req, self.max_body_bytes, false).await { Ok(v) => v, Err(r) => return r };
        let dir = match resolve_schedule_project_guard(body.get("dir").and_then(Value::as_str).unwrap_or("")) { Ok(p) => p, Err((st, msg)) => return json_resp(st, json!({ "error": msg }), &[]) };
        let mut params = Map::new();
        params.insert("projectRoot".into(), json!(dir.to_string_lossy()));
        match rpc_method {
            "schedule.upsert" => { params.insert("task".into(), body.get("task").cloned().unwrap_or(Value::Null)); }
            "schedule.toggle" => { params.insert("id".into(), body.get("id").cloned().unwrap_or(Value::Null)); params.insert("enabled".into(), body.get("enabled").cloned().unwrap_or(Value::Null)); }
            _ => { params.insert("id".into(), body.get("id").cloned().unwrap_or(Value::Null)); }
        }
        match self.rpc(rpc_method, Value::Object(params), Duration::from_secs(15)).await {
            Ok(r) => match rpc_method {
                "schedule.delete" => json_resp(StatusCode::OK, json!({ "ok": true, "deleted": r.get("deleted").and_then(Value::as_bool).unwrap_or(false), "id": r.get("id").cloned().unwrap_or_else(|| body.get("id").cloned().unwrap_or(Value::Null)), "tasks": r.get("tasks").and_then(Value::as_array).cloned().unwrap_or_default() }), &[]),
                "schedule.runNow" => json_resp(StatusCode::OK, json!({ "ok": r.get("ok").and_then(Value::as_bool).unwrap_or(false), "task": r.get("task").cloned().unwrap_or(Value::Null), "mailId": r.get("mailId").cloned().unwrap_or(Value::Null), "error": r.get("error").cloned().unwrap_or(Value::Null) }), &[]),
                _ => json_resp(StatusCode::OK, json!({ "ok": true, "task": r.get("task").cloned().unwrap_or(Value::Null), "tasks": r.get("tasks").and_then(Value::as_array).cloned().unwrap_or_default() }), &[]),
            },
            Err(e) => { let (st, msg, code) = e.http_mapped("计划任务操作失败"); err_resp(st, msg, &code) }
        }
    }

    async fn init_subcli_gc(&self, req: Request<Incoming>) -> Response<RespBody> {
        let body = match read_json_limited(req, self.max_body_bytes, false).await { Ok(v) => v, Err(r) => return r };
        let dir = match resolve_schedule_project_guard(body.get("dir").and_then(Value::as_str).unwrap_or("")) { Ok(p) => p, Err((st, msg)) => return json_resp(st, json!({ "error": msg }), &[]) };
        let days: u64 = match body.get("days") {
            None | Some(Value::Null) => read_project(&dir).map(|p| p.subcli_config.gc_days as u64).unwrap_or(7),
            Some(Value::String(s)) if s.trim().is_empty() => read_project(&dir).map(|p| p.subcli_config.gc_days as u64).unwrap_or(7),
            Some(Value::Number(n)) => match n.as_u64() {
                Some(v) => v,
                None => return json_resp(StatusCode::BAD_REQUEST, json!({ "ok": false, "error": "days 必须为非负整数" }), &[]),
            },
            Some(Value::String(s)) if !s.trim().is_empty() && s.trim().bytes().all(|b| b.is_ascii_digit()) => s.trim().parse().unwrap_or(7),
            _ => return json_resp(StatusCode::BAD_REQUEST, json!({ "ok": false, "error": "days 必须为非负整数" }), &[]),
        };
        // Hard-lock: never pass `force` so panel safe GC cannot drop unmerged write jobs.
        match self.rpc("subcli.gc", json!({ "projectRoot": dir.to_string_lossy(), "days": days }), Duration::from_secs(60)).await {
            Ok(r) => {
                let exit_code = r.get("exitCode").and_then(Value::as_i64).unwrap_or(0);
                let ok = r.get("ok").and_then(Value::as_bool).unwrap_or(true) && exit_code == 0;
                json_resp(StatusCode::OK, json!({
                    "ok": ok, "exitCode": exit_code, "stdout": r.get("stdout").and_then(Value::as_str).unwrap_or(""),
                    "stderr": r.get("stderr").and_then(Value::as_str).unwrap_or(""), "days": days,
                    "snapshot": r.get("snapshot").cloned().unwrap_or(Value::Null),
                }), &[])
            }
            Err(e) => { let (st, msg, code) = e.http_mapped("安全 GC 执行失败"); ok_err_resp(st, msg, &code) }
        }
    }
}

#[cfg(test)]
mod limits_tests {
    use super::*;
    use crate::auth::{AuthConfig, sha256_hex};
    use bytes::Bytes;
    use http_body_util::Full;
    use hyper::{server::conn::http1, service::service_fn};
    use hyper_util::rt::TokioIo;
    use std::{convert::Infallible, net::Ipv4Addr};
    use tokio::net::{TcpListener, TcpStream, UnixListener};

    async fn req_limits(fwd: Arc<CoreForwards>, method: Method, headers: &[(&str, &str)], body: &str) -> (StatusCode, Value) {
        let l = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = l.local_addr().unwrap();
        let srv = tokio::spawn(async move {
            let (tcp, _) = l.accept().await.unwrap();
            let _ = http1::Builder::new().serve_connection(TokioIo::new(tcp), service_fn(move |req: Request<Incoming>| {
                let f = Arc::clone(&fwd);
                async move { Ok::<_, Infallible>(f.handle(req, "/_init/api/limits", None, IpAddr::V4(Ipv4Addr::LOCALHOST)).await) }
            })).await;
        });
        let (mut s, c) = hyper::client::conn::http1::handshake(TokioIo::new(TcpStream::connect(addr).await.unwrap())).await.unwrap();
        tokio::spawn(async move { let _ = c.await; });
        let mut b = Request::builder().method(method).uri("/_init/api/limits").header(header::HOST, addr.to_string());
        for (k, v) in headers { b = b.header(*k, *v); }
        let resp = s.send_request(b.body(Full::new(Bytes::from(body.to_string()))).unwrap()).await.unwrap();
        let (st, bytes) = (resp.status(), resp.into_body().collect().await.unwrap().to_bytes());
        drop(s); let _ = srv.await;
        (st, serde_json::from_slice(&bytes).unwrap_or(Value::Null))
    }

    #[tokio::test]
    async fn limits_auth_watch_and_drive_roundtrip() {
        let tmp = tempfile::tempdir().unwrap();
        let devices = tmp.path().join("devices.json");
        fs::write(&devices, serde_json::to_string(&json!({ "version": 1, "devices": [
            { "id": "d1", "label": "drive", "role": "drive", "token_hash": sha256_hex("tok-drive"), "created_at": "2026-01-01T00:00:00Z" },
            { "id": "w1", "label": "watch", "role": "watch", "token_hash": sha256_hex("tok-watch"), "created_at": "2026-01-01T00:00:00Z" }
        ], "revoked": [] })).unwrap()).unwrap();
        let env = HashMap::from([("HOME".into(), tmp.path().to_string_lossy().into_owned()), ("CODINGHUB_DEVICES_FILE".into(), devices.to_string_lossy().into_owned())]);
        let auth = Arc::new(AuthEngine::new(AuthConfig::from_env(&env, 7320, "http://127.0.0.1:7319".into(), false)));
        let (sock, ul) = (tmp.path().join("core.sock"), UnixListener::bind(tmp.path().join("core.sock")).unwrap());
        let rpc = tokio::spawn(async move {
            while let Ok((s, _)) = ul.accept().await {
                let (r, mut w) = s.into_split(); let mut line = String::new(); let _ = BufReader::new(r).read_line(&mut line).await;
                let res = if line.contains("\"limits.get\"") { json!({ "ok": true, "limits": { "maxWrite": 2, "maxRunning": 6, "buildSlots": 1 }, "defaults": { "maxWrite": 2, "maxRunning": 6, "buildSlots": 1 } }) }
                    else { json!({ "ok": true, "limits": { "maxWrite": 6, "maxRunning": 1, "buildSlots": 3 }, "clamped": ["maxWrite", "maxRunning"] }) };
                let _ = w.write_all(format!("{}\n", json!({ "v": 1, "id": 1, "ok": true, "result": res })).as_bytes()).await;
            }
        });
        let fwd = Arc::new(CoreForwards::new(sock, auth, 7320, 1024 * 1024));
        let ph = [("sec-fetch-site", "same-origin"), ("content-type", "application/json")];
        assert_eq!(req_limits(Arc::clone(&fwd), Method::GET, &[], "").await.0, StatusCode::UNAUTHORIZED);
        assert_eq!(req_limits(Arc::clone(&fwd), Method::POST, &ph, r#"{"maxWrite":4}"#).await.0, StatusCode::UNAUTHORIZED);
        let (sw, vw) = req_limits(Arc::clone(&fwd), Method::POST, &[ph[0], ph[1], ("cookie", "ch_device=tok-watch")], r#"{"maxWrite":4}"#).await;
        assert_eq!((sw, vw["code"].as_str()), (StatusCode::FORBIDDEN, Some("forbidden_watch")));
        assert_eq!(req_limits(Arc::clone(&fwd), Method::GET, &[("cookie", "ch_device=tok-drive")], "").await.1["limits"]["maxWrite"], json!(2));
        let (sp, vp) = req_limits(Arc::clone(&fwd), Method::POST, &[ph[0], ph[1], ("cookie", "ch_device=tok-drive")], r#"{"maxWrite":99,"maxRunning":0,"buildSlots":3}"#).await;
        assert_eq!((sp, vp["limits"]["maxWrite"].as_i64(), vp["clamped"].clone()), (StatusCode::OK, Some(6), json!(["maxWrite", "maxRunning"])));
        rpc.abort();
    }
}
