use crate::auth::{AuthEngine, AuthResult, json_resp};
use crate::core_rpc::{call_core_rpc, check_close_active_seat, is_close_guard_path};
use crate::guards::{decode_uri_component, is_native_ovis_app_request};
use crate::pane_keys::detect_pane_engine;
use crate::static_dist::RespBody;
use crate::ws_gate::WsGate;
use bytes::Bytes;
use http::header::{HeaderName, HeaderValue};
use http::{HeaderMap, Method, Request, Response, StatusCode, Uri, header};
use http_body_util::{BodyExt, Full};
use hyper::body::Incoming;
use hyper_util::rt::TokioIo;
use serde_json::{Value, json};
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tokio::net::{TcpStream, UnixStream};
use tokio::sync::watch;
use tracing::{debug, warn};

const ROLE_HEADER: HeaderName = HeaderName::from_static("x-codinghub-role");
const MOBILE_AUTH_CACHE_TTL: Duration = Duration::from_secs(5);
const STRIP_COOKIE_NAMES: &[&str] = &[
    "ch_device", "chw_device", "ch_ovis_device", "mc_device", "mc_ovis_device", "ovis_device",
    "ch_herdr_web_device", "mc_herdr_web_device", "herdr_web_device", "ch_ovis_token",
    "mc_ovis_token", "ovis_token", "ch_herdr_web_token", "mc_herdr_web_token", "herdr_web_token",
    "ch_pw_ok", "chw_pw_ok",
];
pub(crate) const MOBILE_AGY_READONLY_PATHS: &[&str] = &[
    "/api/pane/conversation", "/api/pane/conversation/tool-output",
    "/api/pane/conversation/search", "/api/pane/summary", "/api/pane/conversation/summaries",
];

#[derive(Debug, Clone)]
pub struct OvisProxyConfig {
    pub ovisd_sock: PathBuf,
    pub ovis_tcp_addr: String,
    pub core_sock: PathBuf,
}

fn default_ovisd_runtime_dir(env: &HashMap<String, String>) -> PathBuf {
    if let Some(rt) = env.get("XDG_RUNTIME_DIR").map(|s| s.trim()).filter(|s| !s.is_empty()) {
        return PathBuf::from(rt).join("codinghub-ovisd");
    }
    #[cfg(unix)]
    let uid = { use std::os::unix::fs::MetadataExt; std::fs::metadata("/proc/self").map(|m| m.uid()).unwrap_or(0) };
    #[cfg(not(unix))]
    let uid = 0u32;
    PathBuf::from(format!("/tmp/codinghub-ovisd-{uid}"))
}

impl OvisProxyConfig {
    pub fn from_env(env: &HashMap<String, String>, core_sock: PathBuf) -> Self {
        let ovisd_sock = ["CODINGHUB_OVISD_SOCKET", "OVISD_UNIX_SOCKET"].iter()
            .find_map(|k| env.get(*k).map(|s| s.trim()).filter(|s| !s.is_empty()).map(PathBuf::from))
            .unwrap_or_else(|| default_ovisd_runtime_dir(env).join("ovisd.sock"));
        let raw_url = env.get("OVIS_URL").map(|s| s.trim()).filter(|s| !s.is_empty()).unwrap_or("http://127.0.0.1:7317");
        let ovis_tcp_addr = raw_url.split_once("://").map(|(_, r)| r).unwrap_or(raw_url)
            .split('/').next().unwrap_or("127.0.0.1:7317").to_string();
        Self { ovisd_sock, ovis_tcp_addr, core_sock }
    }
}

pub struct OvisProxy {
    pub cfg: OvisProxyConfig,
    pub ws_gate: Arc<WsGate>,
    mobile_auth_cache: Mutex<Option<(bool, Instant)>>,
    env: Mutex<HashMap<String, String>>,
}

#[derive(Clone, Copy)]
enum UpstreamKind { OvisdSock, OvisTcp }

impl OvisProxy {
    pub fn new(cfg: OvisProxyConfig, ws_gate: Arc<WsGate>) -> Self {
        Self { cfg, ws_gate, mobile_auth_cache: Mutex::new(None), env: Mutex::new(std::env::vars().collect()) }
    }
    pub fn set_env(&self, env: HashMap<String, String>) {
        *self.env.lock().unwrap() = env;
    }

    pub async fn handle_request(
        &self,
        mut req: Request<Incoming>,
        raw_uri: &str,
        pathname: &str,
        wants_upgrade: bool,
        auth: &AuthEngine,
        shutdown_rx: watch::Receiver<bool>,
    ) -> Response<RespBody> {
        if !wants_upgrade && *req.method() == Method::GET && pathname == "/sw.js" {
            return text_resp(StatusCode::NOT_FOUND, "sw disabled behind portal");
        }
        if is_ovis_update_path_blocked(req.method(), pathname) {
            return json_resp(StatusCode::FORBIDDEN, json!({"error":"CodingHub 门户已禁用此接口","code":"disabled_in_codinghub"}), &[]);
        }
        if is_native_ovis_app_request(req.headers()) {
            return self.handle_mobile(req, raw_uri, pathname, wants_upgrade, auth, shutdown_rx).await;
        }
        if *req.method() == Method::POST && pathname == "/_portal/api/pair/start" && auth.is_strict_web_browser(req.headers()) {
            return json_resp(StatusCode::FORBIDDEN, json!({"error":"CodingHub 门户已禁用此接口","code":"disabled_in_codinghub"}), &[]);
        }

        let revoked_rx = wants_upgrade.then(|| auth.subscribe_revoked());
        let auth_res = auth.verify_portal_auth(req.headers()).await;
        if !wants_upgrade && *req.method() == Method::GET && pathname == "/api/health" {
            return self.handle_browser_health(&auth_res).await;
        }
        if wants_upgrade || pathname.starts_with("/api/") {
            if !auth_res.authenticated {
                return json_resp(StatusCode::UNAUTHORIZED, json!({"error":"未鉴权：请先完成门户设备白名单认证","code":"unauthorized"}), &[]);
            }
            if !wants_upgrade && auth_res.role == "watch" && !matches!(*req.method(), Method::GET | Method::HEAD | Method::OPTIONS) {
                return json_resp(StatusCode::FORBIDDEN, json!({"error":"只读角色无权执行写操作","code":"forbidden_watch"}), &[]);
            }
            if !wants_upgrade && is_browser_api_write_blocked(req.method(), pathname, auth.is_strict_web_browser(req.headers())) {
                return json_resp(StatusCode::FORBIDDEN, json!({"error":"CodingHub 门户已禁用此接口","code":"disabled_in_codinghub"}), &[]);
            }
        }

        let role = if auth_res.authenticated && auth_res.role == "watch" { "watch" } else { "drive" };
        let revoked_watch = revoked_rx.zip(auth_res.device_id).map(|(rx, id)| (id, rx));
        strip_browser_auth_headers(req.headers_mut());
        req.headers_mut().insert(ROLE_HEADER, HeaderValue::from_static(role));
        self.forward_request(req, raw_uri, pathname, wants_upgrade, UpstreamKind::OvisdSock, role == "watch", shutdown_rx, revoked_watch).await
    }

    async fn handle_mobile(
        &self,
        mut req: Request<Incoming>,
        raw_uri: &str,
        pathname: &str,
        wants_upgrade: bool,
        auth: &AuthEngine,
        shutdown_rx: watch::Receiver<bool>,
    ) -> Response<RespBody> {
        // B1 (I-552): subscribe to revocation BEFORE any async await (probe or verify).
        let revoked_rx = wants_upgrade.then(|| auth.subscribe_revoked());
        if auth.is_request_revoked(req.headers()) {
            return json_resp(StatusCode::UNAUTHORIZED, json!({
                "error": "设备已被吊销",
                "code": "device_revoked"
            }), &[]);
        }
        if !wants_upgrade && is_close_guard_path(req.method(), pathname) {
            let auth_res = auth.verify_portal_auth(req.headers()).await;
            if !auth_res.authenticated { return json_resp(StatusCode::UNAUTHORIZED, json!({"error":"未鉴权：请先完成门户设备白名单认证","code":"unauthorized"}), &[]); }
            if auth_res.role == "watch" { return json_resp(StatusCode::FORBIDDEN, json!({"error":"只读角色无权执行写操作","code":"forbidden_watch"}), &[]); }
            if content_length_exceeds(req.headers(), 1024 * 1024) { return json_resp(StatusCode::PAYLOAD_TOO_LARGE, json!({"error":{"code":"payload_too_large","message":"请求体过大"}}), &[]); }
        }
        if !self.verify_mobile_ovis_auth_enforced().await {
            return json_resp(StatusCode::FORBIDDEN, json!({
                "error": "手机端鉴权状态未确认，拒绝直通",
                "code": "native_app_ovis_auth_unverified"
            }), &[]);
        }
        // Re-check revocation after the async probe window closes.
        if auth.is_request_revoked(req.headers()) {
            return json_resp(StatusCode::UNAUTHORIZED, json!({
                "error": "设备已被吊销",
                "code": "device_revoked"
            }), &[]);
        }
        // 188-D1: 5 agy read-only GET routes -> ovisd.sock (ONLY when caller is authenticated,
        // and strictly keyed by a single unambiguous `pane_id` verified via core `hc.get`).
        if !wants_upgrade && *req.method() == Method::GET && MOBILE_AGY_READONLY_PATHS.contains(&pathname)
            && let Some(pane) = extract_strict_pane_id(raw_uri)
        {
            let auth_res = auth.verify_portal_auth(req.headers()).await;
            if auth_res.authenticated && self.is_agy_pane(&pane).await {
                let role = if auth_res.role == "watch" { "watch" } else { "drive" };
                strip_all_auth_headers(req.headers_mut());
                req.headers_mut().insert(ROLE_HEADER, HeaderValue::from_static(role));
                let rewritten = if pathname == "/api/pane/conversation/summaries" {
                    raw_uri.replacen("/api/pane/conversation/summaries", "/api/pane/summary", 1)
                } else { raw_uri.to_string() };
                if let Ok(u) = rewritten.parse::<Uri>() { *req.uri_mut() = u; }
                return self.forward_request(req, &rewritten, pathname, false, UpstreamKind::OvisdSock, role == "watch", shutdown_rx, None).await;
            }
        }
        let (is_watch, revoked_watch) = if wants_upgrade {
            let auth_res = auth.verify_portal_auth(req.headers()).await;
            if !auth_res.authenticated {
                return json_resp(StatusCode::UNAUTHORIZED, json!({"error":"设备未授权或已被吊销","code":"device_revoked"}), &[]);
            }
            (auth_res.role == "watch", revoked_rx.zip(auth_res.device_id).map(|(rx, id)| (id, rx)))
        } else { (false, None) };
        self.forward_request(req, raw_uri, pathname, wants_upgrade, UpstreamKind::OvisTcp, is_watch, shutdown_rx, revoked_watch).await
    }

    async fn verify_mobile_ovis_auth_enforced(&self) -> bool {
        if let Some((ok, ts)) = *self.mobile_auth_cache.lock().unwrap() && ts.elapsed() < MOBILE_AUTH_CACHE_TTL {
            return ok;
        }
        let ok = tokio::time::timeout(Duration::from_secs(2), async {
            let stream = TcpStream::connect(&self.cfg.ovis_tcp_addr).await.ok()?;
            let (mut sender, conn) = hyper::client::conn::http1::handshake(TokioIo::new(stream)).await.ok()?;
            tokio::spawn(async move { let _ = conn.await; });
            let req = Request::builder().method(Method::GET).uri("/api/devices")
                .header(header::HOST, &self.cfg.ovis_tcp_addr).header("x-forwarded-for", "192.0.2.1")
                .body(Full::new(Bytes::new())).ok()?;
            let resp = sender.send_request(req).await.ok()?;
            Some(matches!(resp.status(), StatusCode::UNAUTHORIZED | StatusCode::FORBIDDEN))
        }).await.ok().flatten().unwrap_or(false);
        *self.mobile_auth_cache.lock().unwrap() = Some((ok, Instant::now()));
        ok
    }

    pub(crate) async fn is_agy_pane(&self, pane_id: &str) -> bool {
        let info = call_core_rpc(&self.cfg.core_sock, "hc.get", json!({"terminal":pane_id}), Duration::from_secs(2)).await;
        detect_pane_engine(info.as_ref(), pane_id).as_deref() == Some("agy")
    }

    async fn fetch_session_snapshot(&self, kind: UpstreamKind) -> Option<Value> {
        let req = Request::builder().method(Method::GET).uri("/api/session")
            .header(header::HOST, "localhost").header(ROLE_HEADER, "drive")
            .body(Full::new(Bytes::new())).ok()?;
        let resp = match kind {
            UpstreamKind::OvisdSock => {
                let s = UnixStream::connect(&self.cfg.ovisd_sock).await.ok()?;
                let (mut sender, conn) = hyper::client::conn::http1::handshake(TokioIo::new(s)).await.ok()?;
                tokio::spawn(async move { let _ = conn.await; });
                sender.send_request(req).await.ok()?
            }
            UpstreamKind::OvisTcp => {
                let s = TcpStream::connect(&self.cfg.ovis_tcp_addr).await.ok()?;
                let (mut sender, conn) = hyper::client::conn::http1::handshake(TokioIo::new(s)).await.ok()?;
                tokio::spawn(async move { let _ = conn.await; });
                sender.send_request(req).await.ok()?
            }
        };
        let b = resp.into_body().collect().await.ok()?.to_bytes();
        serde_json::from_slice::<Value>(&b).ok()
    }

    async fn handle_browser_health(&self, auth_res: &AuthResult) -> Response<RespBody> {
        if !auth_res.authenticated {
            return json_resp(StatusCode::OK, json!({
                "ok": true, "bridge_protocol": 1,
                "auth": {"required":true,"authenticated":false,"via":"none","role":"drive","reason":"pairing_required"}
            }), &[]);
        }
        let Ok(stream) = UnixStream::connect(&self.cfg.ovisd_sock).await else { return ovisd_unavailable_resp(true) };
        let Ok((mut sender, conn)) = hyper::client::conn::http1::handshake(TokioIo::new(stream)).await else { return ovisd_unavailable_resp(true) };
        tokio::spawn(async move { let _ = conn.await; });
        let role = if auth_res.role == "watch" { "watch" } else { "drive" };
        let req = Request::builder().method(Method::GET).uri("/api/health")
            .header(header::HOST, "localhost").header(ROLE_HEADER, role)
            .body(Full::new(Bytes::new())).expect("health req");
        let Ok(resp) = sender.send_request(req).await else { return ovisd_unavailable_resp(true) };
        let status = resp.status();
        let body = resp.into_body().collect().await.map(|c| c.to_bytes()).unwrap_or_default();
        let mut obj = serde_json::from_slice::<Value>(&body).unwrap_or_else(|_| json!({"ok":true}));
        if let Some(map) = obj.as_object_mut() {
            map.insert("auth".into(), json!({"required":true,"authenticated":true,"via":"device","bearer":false,"role":role}));
        }
        json_resp(status, obj, &[])
    }

    #[allow(clippy::too_many_arguments)]
    async fn forward_request(
        &self,
        mut req: Request<Incoming>,
        raw_uri: &str,
        pathname: &str,
        wants_upgrade: bool,
        kind: UpstreamKind,
        is_watch: bool,
        shutdown_rx: watch::Receiver<bool>,
        revoked_watch: Option<(String, tokio::sync::broadcast::Receiver<String>)>,
    ) -> Response<RespBody> {
        let (is_api, query_pane) = (pathname.starts_with("/api/") || wants_upgrade, extract_strict_pane_id(raw_uri));
        if wants_upgrade {
            req.headers_mut().remove("sec-websocket-extensions");
            let client_upgrade = hyper::upgrade::on(&mut req);
            let mut up_resp = match kind {
                UpstreamKind::OvisdSock => {
                    let Ok(s) = UnixStream::connect(&self.cfg.ovisd_sock).await else { return ovisd_unavailable_resp(true) };
                    match send_http1_upgrade(TokioIo::new(s), req, shutdown_rx.clone()).await {
                        Ok(r) => r,
                        Err(_) => return ovisd_unavailable_resp(true),
                    }
                }
                UpstreamKind::OvisTcp => {
                    let Ok(s) = TcpStream::connect(&self.cfg.ovis_tcp_addr).await else { return ovis_tcp_err("手机端上游不可用") };
                    match send_http1_upgrade(TokioIo::new(s), req, shutdown_rx.clone()).await {
                        Ok(r) => r,
                        Err(_) => return ovis_tcp_err("手机端握手失败"),
                    }
                }
            };
            up_resp.headers_mut().remove("x-frame-options");
            if up_resp.status() == StatusCode::SWITCHING_PROTOCOLS {
                let (up_upgrade, gate, ws_sd) = (hyper::upgrade::on(&mut up_resp), Arc::clone(&self.ws_gate), shutdown_rx);
                tokio::spawn(async move {
                    if let (Ok(c_up), Ok(u_up)) = tokio::join!(client_upgrade, up_upgrade) {
                        gate.relay_websocket_with_device(TokioIo::new(c_up), TokioIo::new(u_up), is_watch, query_pane, ws_sd, revoked_watch).await;
                    }
                });
            }
            return up_resp.map(|b| b.boxed());
        }

        let (parts, incoming_body) = req.into_parts();
        let body: RespBody = if is_close_guard_path(&parts.method, pathname) {
            if content_length_exceeds(&parts.headers, 1024 * 1024) { return json_resp(StatusCode::PAYLOAD_TOO_LARGE, json!({"error":{"code":"payload_too_large","message":"请求体过大"}}), &[]); }
            let bytes = match tokio::time::timeout(
                crate::proxy::BODY_READ_TIMEOUT,
                http_body_util::Limited::new(incoming_body, 1024 * 1024).collect(),
            ).await {
                Ok(Ok(c)) => c.to_bytes(),
                Ok(Err(_)) => return json_resp(StatusCode::PAYLOAD_TOO_LARGE, json!({"error":{"code":"payload_too_large","message":"请求体过大"}}), &[]),
                Err(_) => return json_resp(StatusCode::REQUEST_TIMEOUT, json!({"error":{"code":"body_read_timeout","message":"读取请求体超时"}}), &[]),
            };
            let snap = if pathname == "/api/pane/close" {
                None
            } else {
                self.fetch_session_snapshot(kind).await
            };
            let env_map = self.env.lock().unwrap().clone();
            if let Some(conflict) = check_close_active_seat(pathname, &bytes, &env_map, &self.cfg.core_sock, snap.as_ref()).await {
                return json_resp(StatusCode::CONFLICT, conflict, &[]);
            }
            Full::new(bytes).map_err(|e| match e {}).boxed()
        } else if parts.method == Method::POST && WsGate::is_guarded_http_path(pathname) {
            match self.ws_gate.http_guard_body(incoming_body, query_pane.as_deref()).await {
                Ok(bytes) => Full::new(bytes).map_err(|e| match e {}).boxed(),
                Err(resp) => return resp,
            }
        } else { incoming_body.boxed() };

        let mut up_resp = match kind {
            UpstreamKind::OvisdSock => {
                let Ok(s) = UnixStream::connect(&self.cfg.ovisd_sock).await else { return ovisd_unavailable_resp(is_api) };
                match send_http1_body(TokioIo::new(s), parts, body, shutdown_rx).await {
                    Ok(r) => r,
                    Err(e) => { warn!(error = %e, "ovisd forward failed"); return ovisd_unavailable_resp(is_api); }
                }
            }
            UpstreamKind::OvisTcp => {
                let Ok(s) = TcpStream::connect(&self.cfg.ovis_tcp_addr).await else { return ovis_tcp_err("手机端上游不可用") };
                match send_http1_body(TokioIo::new(s), parts, body, shutdown_rx).await {
                    Ok(r) => r,
                    Err(e) => { warn!(error = %e, "ovis tcp forward failed"); return ovis_tcp_err("手机端转发失败"); }
                }
            }
        };
        up_resp.headers_mut().remove("x-frame-options");
        up_resp.map(|b| b.boxed())
    }
}

async fn send_http1_upgrade<IO>(io: IO, req: Request<Incoming>, mut shutdown_rx: watch::Receiver<bool>) -> Result<Response<Incoming>, String>
where IO: hyper::rt::Read + hyper::rt::Write + Unpin + Send + 'static {
    let (mut sender, conn) = hyper::client::conn::http1::Builder::new().preserve_header_case(true).handshake(io).await.map_err(|e| e.to_string())?;
    tokio::spawn(async move {
        let conn = conn.with_upgrades();
        tokio::pin!(conn);
        tokio::select! {
            res = &mut conn => if let Err(e) = res { debug!(error = %e, "ovis ws conn closed"); },
            _ = shutdown_rx.changed() => {}
        }
    });
    sender.send_request(req).await.map_err(|e| e.to_string())
}

async fn send_http1_body<IO>(io: IO, parts: http::request::Parts, body: RespBody, mut shutdown_rx: watch::Receiver<bool>) -> Result<Response<Incoming>, String>
where IO: hyper::rt::Read + hyper::rt::Write + Unpin + Send + 'static {
    let (mut sender, conn) = hyper::client::conn::http1::Builder::new().preserve_header_case(true).handshake(io).await.map_err(|e| e.to_string())?;
    tokio::spawn(async move {
        tokio::pin!(conn);
        tokio::select! {
            res = &mut conn => if let Err(e) = res { debug!(error = %e, "ovis http conn closed"); },
            _ = shutdown_rx.changed() => {}
        }
    });
    sender.send_request(Request::from_parts(parts, body)).await.map_err(|e| e.to_string())
}

fn ovis_tcp_err(msg: &str) -> Response<RespBody> {
    json_resp(StatusCode::BAD_GATEWAY, json!({"error":msg,"code":"ovis_unavailable"}), &[])
}

fn ovisd_unavailable_resp(is_api: bool) -> Response<RespBody> {
    if is_api {
        json_resp(StatusCode::SERVICE_UNAVAILABLE, json!({"error":"终端服务暂不可用，请稍后重试","code":"ovisd_unavailable"}), &[])
    } else {
        text_resp(StatusCode::SERVICE_UNAVAILABLE, "终端服务暂不可用，请稍后刷新重试")
    }
}

fn text_resp(status: StatusCode, body: &str) -> Response<RespBody> {
    Response::builder().status(status).header(header::CONTENT_TYPE, "text/plain; charset=utf-8")
        .header(header::CACHE_CONTROL, "no-store")
        .body(Full::new(Bytes::from(body.to_string())).map_err(|e| match e {}).boxed()).expect("text resp")
}

pub fn is_ovis_update_path_blocked(method: &Method, pathname: &str) -> bool {
    !matches!(*method, Method::GET | Method::HEAD)
        && (pathname == "/api/updates" || pathname.starts_with("/api/updates/")
            || pathname == "/api/herdr/update" || pathname.starts_with("/api/herdr/update/"))
}

fn is_browser_api_write_blocked(method: &Method, pathname: &str, strict_web: bool) -> bool {
    if matches!(*method, Method::GET | Method::HEAD) { return false; }
    for prefix in ["/api/relay", "/api/account", "/api/portal", "/api/machines", "/api/devices/pair"] {
        if pathname == prefix || pathname.starts_with(&format!("{prefix}/")) { return true; }
    }
    strict_web && (pathname == "/api/devices" || pathname.starts_with("/api/devices/"))
}

fn strip_browser_auth_headers(headers: &mut HeaderMap) {
    headers.remove(header::AUTHORIZATION);
    headers.remove(ROLE_HEADER);
    let kept: Vec<String> = headers.get_all(header::COOKIE).iter().filter_map(|v| v.to_str().ok())
        .flat_map(|s| s.split(';')).map(str::trim)
        .filter(|part| {
            let name = part.split_once('=').map(|(k, _)| k.trim()).unwrap_or("");
            !name.is_empty() && !STRIP_COOKIE_NAMES.contains(&name)
        }).map(String::from).collect();
    headers.remove(header::COOKIE);
    if !kept.is_empty() && let Ok(hv) = HeaderValue::from_str(&kept.join("; ")) { headers.insert(header::COOKIE, hv); }
}

fn strip_all_auth_headers(headers: &mut HeaderMap) {
    headers.remove(header::AUTHORIZATION);
    headers.remove(header::COOKIE);
    headers.remove(ROLE_HEADER);
}

pub(crate) fn content_length_exceeds(headers: &HeaderMap, max: usize) -> bool {
    headers.get(header::CONTENT_LENGTH).and_then(|v| v.to_str().ok()).and_then(|s| s.trim().parse::<usize>().ok()).is_some_and(|n| n > max)
}

pub(crate) fn extract_strict_pane_id(raw_uri: &str) -> Option<String> {
    let q = raw_uri.split_once('?')?.1.split('#').next().unwrap_or("");
    let mut found: Option<String> = None;
    for pair in q.split('&') {
        if pair.is_empty() { continue; }
        let (rk, rv) = pair.split_once('=').unwrap_or((pair, ""));
        let k = decode_uri_component(rk).unwrap_or_else(|| rk.to_string());
        let kl = k.to_ascii_lowercase();
        if matches!(kl.as_str(), "pane" | "id" | "paneid" | "pane_id") {
            if k != "pane_id" || found.is_some() {
                return None;
            }
            let v = decode_uri_component(rv).unwrap_or_else(|| rv.to_string());
            let vt = v.trim();
            if vt.is_empty() {
                return None;
            }
            found = Some(vt.to_string());
        }
    }
    found
}
