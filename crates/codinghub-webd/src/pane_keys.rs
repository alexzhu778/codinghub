use crate::auth::{AuthEngine, check_same_origin, json_resp};
use crate::core_rpc::call_core_rpc;
use crate::static_dist::RespBody;
use crate::ws_gate::WsGate;
use http::{Method, Request, Response, StatusCode, header};
use hyper::body::Incoming;
use serde_json::{Value, json};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

const ALLOWED_PORTAL_KEYS: &[&str] = &["alt+m", "esc", "ctrl+c", "ctrl+o", "shift+tab", "ctrl+u"];

#[derive(Clone)]
pub struct PaneKeysHandler {
    pub core_sock: PathBuf,
    pub ws_gate: Arc<WsGate>,
}

impl PaneKeysHandler {
    pub fn new(core_sock: PathBuf, ws_gate: Arc<WsGate>) -> Self { Self { core_sock, ws_gate } }

    pub async fn handle(&self, req: Request<Incoming>, auth: &AuthEngine) -> Response<RespBody> {
        if *req.method() != Method::POST {
            return json_resp(StatusCode::METHOD_NOT_ALLOWED, json!({"error":"仅支持 POST","code":"method_not_allowed"}), &[]);
        }
        if let Err(reason) = check_same_origin(req.method(), req.headers()) {
            return json_resp(StatusCode::FORBIDDEN, json!({"error":reason,"code":"invalid_origin"}), &[]);
        }
        let ct = req.headers().get(header::CONTENT_TYPE).and_then(|v| v.to_str().ok()).unwrap_or("");
        if !ct.to_ascii_lowercase().contains("application/json") {
            return json_resp(StatusCode::UNSUPPORTED_MEDIA_TYPE, json!({"error":"Content-Type 必须为 application/json","code":"unsupported_media_type"}), &[]);
        }
        let auth_res = auth.verify_portal_auth(req.headers()).await;
        if !auth_res.authenticated {
            return json_resp(StatusCode::UNAUTHORIZED, json!({"error":"未鉴权","code":"unauthorized"}), &[]);
        }
        if auth_res.role == "watch" {
            return json_resp(StatusCode::FORBIDDEN, json!({"error":"只读角色无权发送快捷键","code":"forbidden_watch_role"}), &[]);
        }

        let body_bytes = match self.ws_gate.http_guard_body(req.into_body(), None).await {
            Ok(b) => b,
            Err(resp) => return resp,
        };
        let Ok(body) = serde_json::from_slice::<Value>(&body_bytes) else {
            return json_resp(StatusCode::BAD_REQUEST, json!({"error":"JSON 格式错误","code":"invalid_json"}), &[]);
        };
        let mut pane_vals: Vec<&str> = Vec::new();
        for key in ["pane_id", "paneId", "pane", "id"] {
            if let Some(v) = body.get(key).and_then(Value::as_str).map(str::trim).filter(|s| !s.is_empty()) {
                pane_vals.push(v);
            }
        }
        let pane_id = match pane_vals.as_slice() {
            [single] => *single,
            [] => "",
            many if many.iter().all(|v| *v == many[0]) => many[0],
            _ => return json_resp(StatusCode::BAD_REQUEST, json!({"error":"pane 参数冲突","code":"conflicting_pane_id"}), &[]),
        };
        if !is_valid_pane_id(pane_id) {
            return json_resp(StatusCode::BAD_REQUEST, json!({"error":"非法 pane_id","code":"invalid_pane_id"}), &[]);
        }

        let explicit_key = body.get("key").and_then(Value::as_str).map(|s| s.trim().to_ascii_lowercase()).filter(|s| !s.is_empty());
        let action = body.get("action").and_then(Value::as_str).map(|s| s.trim().to_ascii_lowercase())
            .unwrap_or_else(|| if explicit_key.is_some() { "key".into() } else { "steer".into() });

        let info = call_core_rpc(&self.core_sock, "hc.get", json!({"terminal":pane_id}), Duration::from_secs(2)).await;
        let canonical_pane = info
            .as_ref()
            .and_then(|v| v.pointer("/terminal/address").and_then(Value::as_str))
            .unwrap_or(pane_id);
        if let Some(lock) = self.ws_gate.get_lock(canonical_pane) {
            let (code, msg) = if lock.read_only { ("subcli_readonly", "只读 · subcli 任务窗格不接收输入") }
                else if lock.rotating { ("rotating", "会话新生中，暂拒输入") }
                else { ("mail_delivering", "邮局投递中，输入暂停") };
            return json_resp(StatusCode::LOCKED, json!({"error":msg,"code":code,"pane_id":canonical_pane}), &[]);
        }

        let target_key = if action == "key" {
            let Some(k) = explicit_key.filter(|k| ALLOWED_PORTAL_KEYS.contains(&k.as_str())) else {
                return json_resp(StatusCode::BAD_REQUEST, json!({"error":"不允许的快捷键","code":"disallowed_key"}), &[]);
            };
            k
        } else {
            match detect_pane_engine(info.as_ref(), canonical_pane).as_deref() {
                Some("agy") => "alt+m".to_string(),
                Some("codex" | "zcode" | "pi" | "kimi") => "esc".to_string(),
                Some("claude") => return json_resp(StatusCode::OK, json!({
                    "ok": true, "skipped": true, "pane_id": canonical_pane, "engine": "claude",
                    "message": "Claude 直接回车即可插话，无需前置快捷键"
                }), &[]),
                _ => return json_resp(StatusCode::BAD_REQUEST, json!({"error":"不支持自动 steer 的引擎","code":"unsupported_engine","pane_id":canonical_pane}), &[]),
            }
        };

        let hc_bin = resolve_hc_binary();
        let Some(hc_bin) = hc_bin else {
            return json_resp(StatusCode::BAD_GATEWAY, json!({"error":"未找到 hc 命令","code":"hc_not_found"}), &[]);
        };
        if !tokio::process::Command::new(hc_bin).args(["keys", pane_id, &target_key]).status().await.is_ok_and(|s| s.success()) {
            return json_resp(StatusCode::BAD_GATEWAY, json!({"error":"发送快捷键失败","code":"hc_keys_failed"}), &[]);
        }
        json_resp(StatusCode::OK, json!({"ok":true,"pane_id":pane_id,"key":target_key}), &[])
    }
}

fn resolve_hc_binary() -> Option<PathBuf> {
    if let Some(p) = std::env::var_os("HC_BIN").filter(|v| !v.is_empty()) {
        let pb = PathBuf::from(p);
        if pb.is_file() { return Some(pb); }
    }
    let fallback = codinghub_scaffold::allowlist::homedir().join(".local/bin/hc");
    if fallback.is_file() { return Some(fallback); }
    std::env::var_os("PATH").and_then(|paths| {
        std::env::split_paths(&paths).map(|d| d.join("hc")).find(|p| p.is_file())
    })
}

pub fn is_valid_pane_id(s: &str) -> bool {
    !s.is_empty() && s.len() <= 64 && !s.starts_with('-')
        && s.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b':' | b'@' | b'/' | b'-'))
}

fn normalize_exact_engine(raw: &str) -> Option<&'static str> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "antigravity" | "agy" | "jetski" => Some("agy"),
        "claude-code" | "claude" => Some("claude"),
        "codex" => Some("codex"),
        "zcode" => Some("zcode"),
        "kimi" => Some("kimi"),
        "pi" => Some("pi"),
        "omp" => Some("omp"),
        "opencode" => Some("opencode"),
        _ => None,
    }
}

pub fn detect_pane_engine(info: Option<&Value>, _pane_id: &str) -> Option<String> {
    let v = info?;
    let term = v.get("terminal").unwrap_or(v);
    if let Some(app) = term.pointer("/status/app").and_then(Value::as_str)
        && let Some(eng) = normalize_exact_engine(app)
    {
        return Some(eng.to_string());
    }
    if let Some(la) = term.pointer("/labels/agent_panel.agent").and_then(Value::as_str)
        && let Some(eng) = normalize_exact_engine(la)
    {
        return Some(eng.to_string());
    }
    None
}
