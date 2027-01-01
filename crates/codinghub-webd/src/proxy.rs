use crate::auth::AuthEngine;
use crate::core_forwards::{CoreForwards, is_core_forward_route};
use crate::deny_paths::{
    check_json_body_credential_paths, check_query_credential_paths, is_credential_guarded_path,
};
use crate::embedded::EmbeddedServices;
use crate::guards::{
    check_suspicious_api_path, format_peer_ip, is_internal_path, is_loopback_ip,
    is_native_ovis_app_request,
};
use crate::ovis_proxy::OvisProxy;
use crate::pane_keys::PaneKeysHandler;
use crate::runtime_status::handle_runtime_status;
use crate::panel_proxy::PanelProxy;
use crate::plugin_chat_feed::handle_portal_plugin_chat_feeds_api;
use crate::plugin_registry::{
    get_plugins_dir, handle_init_plugins_api, handle_portal_plugins_registry_api,
    is_portal_plugins_registry_path, is_unmatched_plugin_path, unmatched_plugin_not_found,
};
use crate::session_preview::{
    SessionStorageCache, handle_session_preview_request, handle_session_storage_request,
};
use crate::static_dist::{RespBody, StaticMode, try_serve_web_dist_static};
use crate::ws_gate::WsGate;
use bytes::Bytes;
use codinghub_scaffold::allowlist::homedir;
use http::header::{HeaderName, HeaderValue};
use http::{Method, Request, Response, StatusCode, header};
use http_body_util::{BodyExt, Full, Limited};
use hyper::body::Incoming;
use hyper::server::conn::http1 as server_http1;
use hyper::service::service_fn;
use hyper_util::rt::TokioIo;
use serde_json::json;
use std::collections::HashMap;
use std::convert::Infallible;
use std::net::IpAddr;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::net::{TcpListener, UnixStream};
use tokio::sync::watch;
use tokio::task::JoinSet;
use tracing::{debug, warn};

const PEER_HEADER: HeaderName = HeaderName::from_static("x-codinghub-peer");

/// Maximum concurrent client TCP connections accepted by `codinghub-webd`.
/// Sized generously for multi-tab desktops, mobile clients, and long-lived WS
/// streams on a LAN gateway, while capping file-descriptor exhaustion under floods.
pub const MAX_CONCURRENT_CONNECTIONS: usize = 512;

/// Timeout for reading small bounded JSON/guard request bodies (<= 2 MiB) in total (not per-frame).
/// Streaming file uploads and long-lived HTTP/WS connections bypass this timeout.
pub const BODY_READ_TIMEOUT: Duration = Duration::from_secs(10);

/// Maximum concurrent client TCP connections from a single non-loopback IP.
/// Loopback (`127.0.0.1` / `::1`) is exempt so local tooling and self-proxies never starve.
pub const MAX_CONNS_PER_IP: usize = 128;

/// Maximum time to wait for request headers (including idle keep-alive wait between requests).
/// Upgraded WebSockets and active streaming bodies are unaffected.
pub const HEADER_READ_TIMEOUT: Duration = Duration::from_secs(15);

struct IpConnGuard {
    map: Arc<Mutex<HashMap<IpAddr, usize>>>,
    ip: IpAddr,
}
impl Drop for IpConnGuard {
    fn drop(&mut self) {
        let mut m = self.map.lock().unwrap();
        if let Some(c) = m.get_mut(&self.ip) {
            if *c <= 1 { m.remove(&self.ip); } else { *c -= 1; }
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AuthPanelMode {
    Rust,
    Node,
}

impl AuthPanelMode {
    /// Parsed once at startup from `CODINGHUB_WEBD_AUTH_PANEL=rust|node` (default `rust`).
    pub fn from_env_str(val: Option<&str>) -> Self {
        match val.map(|s| s.trim().to_ascii_lowercase()).as_deref() {
            Some("node") => Self::Node,
            _ => Self::Rust,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum WsOvisMode {
    Rust,
    #[default]
    Node,
}

impl WsOvisMode {
    /// Parsed once at startup from `CODINGHUB_WEBD_WS_OVIS=rust|node` (default `rust`).
    pub fn from_env_str(val: Option<&str>) -> Self {
        match val.map(|s| s.trim().to_ascii_lowercase()).as_deref() {
            Some("node") => Self::Node,
            _ => Self::Rust,
        }
    }
}

#[derive(Clone, Default)]
pub struct WsOvisBundle {
    pub mode: WsOvisMode,
    pub ws_gate: Option<Arc<WsGate>>,
    pub ovis_proxy: Option<Arc<OvisProxy>>,
    pub pane_keys: Option<Arc<PaneKeysHandler>>,
    pub storage_cache: Arc<Mutex<SessionStorageCache>>,
    pub plugins_dir: Option<PathBuf>,
    pub home_dir: Option<PathBuf>,
    pub embedded: Option<Arc<EmbeddedServices>>,
}

const MAX_PLUGIN_REGISTRY_BODY_BYTES: usize = 64 * 1024;
// === Stage 189/190 wiring (C1565) ===
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum RouteMode {
    #[default]
    Rust,
    Node,
}

impl RouteMode {
    /// Parsed once at startup (`rust|node`, default `rust`).
    pub fn from_env_str(val: Option<&str>) -> Self {
        match val.map(|s| s.trim().to_ascii_lowercase()).as_deref() {
            Some("node") => Self::Node,
            _ => Self::Rust,
        }
    }
}

#[derive(Clone, Default)]
pub struct S189190Bundle {
    pub workspaces_mode: RouteMode,
    pub core_thin_mode: RouteMode,
    pub portal_router: Option<axum::Router>,
    pub core_forwards: Option<Arc<CoreForwards>>,
}

pub struct PortalAuthAdapter(pub Arc<AuthEngine>);

impl codinghub_portal::PortalAuth for PortalAuthAdapter {
    fn verify<'a>(
        &'a self,
        headers: &'a http::HeaderMap,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = codinghub_portal::AuthInfo> + Send + 'a>>
    {
        Box::pin(async move {
            let res = self.0.verify_portal_auth(headers).await;
            codinghub_portal::AuthInfo {
                authenticated: res.authenticated,
                role: res.role,
            }
        })
    }
}

pub fn is_portal_189_route(pathname: &str) -> bool {
    matches!(
        pathname,
        "/_portal/api/workspaces"
            | "/_portal/api/workspaces/preflight"
            | "/_portal/api/seat/revive"
            | "/_portal/api/rotate/cancel"
            | "/_portal/api/launch-defaults"
            | "/_init/api/browse"
            | "/_init/api/project"
            | "/_init/api/save"
    ) || pathname.starts_with("/_portal/api/workspaces/")
}

async fn dispatch_axum_router(router: axum::Router, req: Request<Incoming>) -> Response<RespBody> {
    use tower_service::Service;
    let axum_req = req.map(axum::body::Body::new);
    let mut svc = router;
    let resp = match axum::Router::as_service::<axum::body::Body>(&mut svc)
        .call(axum_req)
        .await
    {
        Ok(r) => r,
        Err(e) => match e {},
    };
    let (parts, body) = resp.into_parts();
    let bytes = body.collect().await.map(|c| c.to_bytes()).unwrap_or_default();
    Response::from_parts(parts, Full::new(bytes).map_err(|e| match e {}).boxed())
}
// === end Stage 189/190 wiring (C1565) ===

#[derive(Clone)]
pub struct WebdConfig {
    pub upstream_sock: PathBuf,
    pub web_dist_root: Option<PathBuf>,
    pub static_mode: StaticMode,
    pub auth_panel_mode: AuthPanelMode,
    pub auth: Option<Arc<AuthEngine>>,
    pub panel: Option<Arc<PanelProxy>>,
    pub shutdown_grace: Duration,
    /// Optional peer IP override for tests verifying non-loopback rejection on loopback sockets.
    pub test_peer_ip_override: Option<IpAddr>,
}

fn raw_json_response(status: StatusCode, payload: String) -> Response<RespBody> {
    Response::builder()
        .status(status)
        .header(header::CONTENT_TYPE, "application/json; charset=utf-8")
        .header(header::CACHE_CONTROL, "no-store")
        .body(Full::new(Bytes::from(payload)).map_err(|e| match e {}).boxed())
        .expect("json response")
}

fn json_response(status: StatusCode, body: serde_json::Value) -> Response<RespBody> {
    raw_json_response(status, body.to_string())
}

fn is_upgrade_request<B>(req: &Request<B>) -> bool {
    req.headers().contains_key(header::UPGRADE)
        && req
            .headers()
            .get_all(header::CONNECTION)
            .iter()
            .filter_map(|v| v.to_str().ok())
            .any(|v| {
                v.split(',')
                    .any(|tok| tok.trim().eq_ignore_ascii_case("upgrade"))
            })
}

fn is_node_only_path(pathname: &str, strict_web_browser: bool) -> bool {
    if pathname == "/_portal/api/pair/start" && strict_web_browser {
        return false;
    }
    pathname == "/_panel"
        || pathname.starts_with("/_panel/")
        || pathname.starts_with("/_portal/")
        || pathname == "/_portal"
        || pathname.starts_with("/_init/")
        || pathname == "/_init"
        || pathname.starts_with("/_internal/")
        || pathname == "/_internal"
        || matches!(
            pathname,
            "/api/rotate/capabilities"
                | "/api/subcli/omp-models"
                | "/api/subcli/worktrees"
                | "/api/subcli/gc"
                | "/portal"
        )
}

async fn handle_request(
    mut req: Request<Incoming>,
    peer_ip: IpAddr,
    cfg: Arc<WebdConfig>,
    ws_ovis: Arc<WsOvisBundle>,
    s189_190: Option<Arc<S189190Bundle>>,
    shutdown_rx: watch::Receiver<bool>,
) -> Result<Response<RespBody>, Infallible> {
    let raw_uri = req
        .uri()
        .path_and_query()
        .map(|pq| pq.as_str())
        .unwrap_or("/")
        .to_string();

    let wants_upgrade = is_upgrade_request(&req);

    if let Err(reason) = check_suspicious_api_path(&raw_uri) {
        if wants_upgrade {
            return Ok(Response::builder()
                .status(StatusCode::BAD_REQUEST)
                .header(header::CONNECTION, "close")
                .body(Full::new(Bytes::new()).map_err(|e| match e {}).boxed())
                .expect("upgrade 400"));
        }
        let msg = serde_json::to_string(&format!("非法请求路径（{reason}）")).expect("json str");
        return Ok(raw_json_response(
            StatusCode::BAD_REQUEST,
            format!(r#"{{"error":{msg},"code":"invalid_path"}}"#),
        ));
    }

    let pathname = raw_uri.split('?').next().unwrap_or("/");
    let effective_peer = cfg.test_peer_ip_override.unwrap_or(peer_ip);

    if is_internal_path(pathname)
        && (!is_loopback_ip(effective_peer) || has_non_loopback_forwarded_for(req.headers()))
    {
        return Ok(raw_json_response(
            StatusCode::FORBIDDEN,
            r#"{"ok":false,"code":"forbidden"}"#.to_string(),
        ));
    }

    let home_dir = ws_ovis.home_dir.clone().unwrap_or_else(homedir);
    let extra_cred: Vec<PathBuf> = cfg.auth.as_deref().map(|a| {
        vec![a.cfg.auth_file.clone(), a.cfg.devices_file.clone(), a.cfg.ovis_devices_file.clone(), a.cfg.ovis_env_file.clone()]
    }).unwrap_or_default();
    if !wants_upgrade
        && let Some(resp) = check_query_credential_paths(pathname, &raw_uri, &home_dir, &extra_cred)
    {
        return Ok(resp);
    }
    let _body_guard = if !wants_upgrade
        && is_credential_guarded_path(pathname)
        && matches!(*req.method(), Method::POST | Method::PUT | Method::PATCH)
    {
        if !pathname.starts_with("/_internal/")
            && let Some(auth) = cfg.auth.as_deref()
        {
            let auth_res = auth.verify_portal_auth(req.headers()).await;
            if !auth_res.authenticated {
                return Ok(json_response(
                    StatusCode::UNAUTHORIZED,
                    json!({ "error": "未鉴权：请先完成门户设备白名单认证", "code": "unauthorized" }),
                ));
            }
        }
        let (parts, incoming) = req.into_parts();
        let collected = match tokio::time::timeout(
            BODY_READ_TIMEOUT,
            Limited::new(incoming, 2 * 1024 * 1024).collect(),
        )
        .await
        {
            Ok(Ok(c)) => c,
            Ok(Err(_)) => {
                return Ok(json_response(
                    StatusCode::PAYLOAD_TOO_LARGE,
                    json!({ "error": "请求体过大", "code": "payload_too_large" }),
                ));
            }
            Err(_) => {
                return Ok(json_response(
                    StatusCode::REQUEST_TIMEOUT,
                    json!({ "error": "读取请求体超时", "code": "body_read_timeout" }),
                ));
            }
        };
        let bytes = collected.to_bytes();
        if let Some(resp) = check_json_body_credential_paths(pathname, &bytes, &home_dir, &extra_cred) {
            return Ok(resp);
        }
        let Some((rebuilt, guard)) = rewrap_incoming_request(parts, bytes).await else {
            return Ok(json_response(
                StatusCode::INTERNAL_SERVER_ERROR,
                json!({ "error": "内部请求重建失败", "code": "internal_error" }),
            ));
        };
        req = rebuilt;
        Some(guard)
    } else {
        None
    };

    if cfg.auth_panel_mode == AuthPanelMode::Rust
        && let Some(auth) = cfg.auth.as_deref()
    {
        if *req.method() == Method::GET && pathname == "/_portal/health" {
            return Ok(auth.handle_health(req.headers()).await);
        }
        if let Some(sub) = pathname.strip_prefix("/_portal/api/auth")
            && (sub.starts_with('/') || sub.is_empty())
        {
            let sub_path = if sub.is_empty() { "/" } else { sub };
            return Ok(auth.handle_auth_api(sub_path, req, &format_peer_ip(effective_peer)).await);
        }
        if pathname == "/_panel" {
            return Ok(Response::builder()
                .status(StatusCode::FOUND)
                .header(header::LOCATION, "/_panel/")
                .body(Full::new(Bytes::new()).map_err(|e| match e {}).boxed())
                .expect("panel redirect"));
        }
        if pathname.starts_with("/_panel/") {
            if let Some(emb) = ws_ovis.embedded.as_deref() {
                return Ok(emb
                    .handle_panel_request(req, &raw_uri, pathname, wants_upgrade, auth)
                    .await);
            }
            if let Some(panel) = cfg.panel.as_deref() {
                return Ok(panel.handle_request(req, &raw_uri, pathname, auth, shutdown_rx).await);
            }
        }
    }

    // === Stage 189/190 dispatch (C1565) ===
    if let Some(bundle) = s189_190.as_deref() {
        if bundle.workspaces_mode == RouteMode::Rust
            && is_portal_189_route(pathname)
            && let Some(router) = bundle.portal_router.as_ref()
        {
            if pathname == "/_init/api/browse"
                && let Some(auth) = cfg.auth.as_deref()
            {
                let res = auth.verify_portal_auth(req.headers()).await;
                if res.authenticated && res.role == "watch" {
                    return Ok(json_response(
                        StatusCode::FORBIDDEN,
                        json!({ "error": "只读角色无权浏览目录", "code": "forbidden_watch" }),
                    ));
                }
            }
            return Ok(dispatch_axum_router(router.clone(), req).await);
        }
        if bundle.core_thin_mode == RouteMode::Rust {
            if pathname == "/_portal/api/runtime-status" {
                if cfg.auth.is_none() {
                    return Ok(json_response(
                        StatusCode::UNAUTHORIZED,
                        json!({ "error": "未鉴权：请先完成门户设备白名单认证", "code": "unauthorized" }),
                    ));
                }
                if let (Some(auth), Some(cf)) = (cfg.auth.as_deref(), bundle.core_forwards.as_deref()) {
                    return Ok(handle_runtime_status(req, auth, &cf.core_sock).await);
                }
            }
            if is_core_forward_route(pathname)
                && let Some(cf) = bundle.core_forwards.as_deref()
            {
                let query = raw_uri.split_once('?').map(|(_, q)| q);
                return Ok(cf.handle(req, pathname, query, effective_peer).await);
            }
        }
    }
    // === end Stage 189/190 dispatch (C1565) ===

    if !wants_upgrade
        && cfg.static_mode == StaticMode::Rust
        && let Some(dist_root) = cfg.web_dist_root.as_deref()
        && !is_native_ovis_app_request(req.headers())
        && let Some(resp) = try_serve_web_dist_static(dist_root, req.method(), req.headers(), &raw_uri, pathname)
    {
        return Ok(resp);
    }

    if ws_ovis.mode == WsOvisMode::Rust
        && let Some(auth) = cfg.auth.as_deref()
    {
        let query = raw_uri.split_once('?').map(|(_, q)| q);
        if !wants_upgrade
            && pathname == "/_portal/api/pane/keys"
            && let Some(pk) = ws_ovis.pane_keys.as_deref()
        {
            return Ok(pk.handle(req, auth).await);
        }
        if !wants_upgrade && pathname == "/_portal/api/sessions/preview" {
            let auth_res = auth.verify_portal_auth(req.headers()).await;
            if !auth_res.authenticated {
                return Ok(json_response(
                    StatusCode::UNAUTHORIZED,
                    json!({ "error": "未鉴权：请先完成门户设备白名单认证", "code": "unauthorized" }),
                ));
            }
            let home = ws_ovis.home_dir.clone().unwrap_or_else(homedir);
            return Ok(handle_session_preview_request(req.method(), &raw_uri, &home));
        }
        if !wants_upgrade && pathname == "/_portal/api/sessions/storage" {
            let auth_res = auth.verify_portal_auth(req.headers()).await;
            if !auth_res.authenticated {
                return Ok(json_response(
                    StatusCode::UNAUTHORIZED,
                    json!({ "error": "未鉴权：请先完成门户设备白名单认证", "code": "unauthorized" }),
                ));
            }
            let home = ws_ovis.home_dir.clone().unwrap_or_else(homedir);
            let mut cache = ws_ovis
                .storage_cache
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            return Ok(handle_session_storage_request(
                req.method(),
                &raw_uri,
                &home,
                Path::new("/proc"),
                &mut cache,
            ));
        }
        if !wants_upgrade
            && (pathname == "/_portal/api/plugins/chat-feeds"
                || pathname.starts_with("/_portal/api/plugins/chat-feeds/"))
        {
            return Ok(handle_portal_plugin_chat_feeds_api(auth, req, pathname, query).await);
        }
        if !wants_upgrade && is_portal_plugins_registry_path(pathname) {
            let auth_res = auth.verify_portal_auth(req.headers()).await;
            let plugins_dir = ws_ovis.plugins_dir.clone().unwrap_or_else(get_plugins_dir);
            return Ok(handle_portal_plugins_registry_api(
                &plugins_dir,
                req,
                &auth_res,
                MAX_PLUGIN_REGISTRY_BODY_BYTES,
            )
            .await);
        }
        if !wants_upgrade && is_unmatched_plugin_path(pathname) {
            return Ok(unmatched_plugin_not_found());
        }
        if !wants_upgrade && *req.method() == Method::GET && pathname == "/_init/api/plugins" {
            let auth_res = auth.verify_portal_auth(req.headers()).await;
            if !auth_res.authenticated {
                return Ok(json_response(
                    StatusCode::UNAUTHORIZED,
                    json!({
                        "error": "未鉴权：请先完成门户登录认证（账号密码 + 一次性 Token），认证通过后本设备永久入白名单",
                        "code": "unauthorized",
                        "reason": "codinghub_auth_required",
                        "authRequired": true,
                    }),
                ));
            }
            let plugins_dir = ws_ovis.plugins_dir.clone().unwrap_or_else(get_plugins_dir);
            return Ok(handle_init_plugins_api(&plugins_dir, query).await);
        }
        if !is_node_only_path(pathname, auth.is_strict_web_browser(req.headers())) {
            if let Some(emb) = ws_ovis.embedded.as_deref() {
                return Ok(emb
                    .handle_ovis_request(req, &raw_uri, pathname, wants_upgrade, auth, shutdown_rx)
                    .await);
            }
            if let Some(ovis) = ws_ovis.ovis_proxy.as_deref() {
                return Ok(ovis
                    .handle_request(req, &raw_uri, pathname, wants_upgrade, auth, shutdown_rx)
                    .await);
            }
        }
    }

    // Strip ALL incoming x-codinghub-peer headers (case-insensitive) and inject real peer IP.
    req.headers_mut().remove(&PEER_HEADER);
    if let Ok(val) = HeaderValue::from_str(&format_peer_ip(effective_peer)) {
        req.headers_mut().insert(PEER_HEADER, val);
    }

    let client_upgrade = if wants_upgrade {
        Some(hyper::upgrade::on(&mut req))
    } else {
        None
    };

    if cfg.upstream_sock.as_os_str().is_empty() {
        return Ok(json_response(
            StatusCode::NOT_FOUND,
            json!({ "ok": false, "code": "not_found", "error": "接口不存在" }),
        ));
    }

    let req_body_guarded: Request<RespBody> = req.map(|b| b.boxed());

    let uds = match UnixStream::connect(&cfg.upstream_sock).await {
        Ok(s) => s,
        Err(err) => {
            warn!(error = %err, sock = %cfg.upstream_sock.display(), "upstream UDS connect failed");
            return Ok(json_response(
                StatusCode::BAD_GATEWAY,
                json!({ "ok": false, "code": "upstream_unavailable" }),
            ));
        }
    };

    let (mut sender, conn) = match hyper::client::conn::http1::Builder::new()
        .preserve_header_case(true)
        .handshake(TokioIo::new(uds))
        .await
    {
        Ok(pair) => pair,
        Err(err) => {
            warn!(error = %err, "upstream http1 handshake failed");
            return Ok(json_response(
                StatusCode::BAD_GATEWAY,
                json!({ "ok": false, "code": "upstream_handshake_failed" }),
            ));
        }
    };

    let mut conn_shutdown = shutdown_rx.clone();
    tokio::spawn(async move {
        let conn = conn.with_upgrades();
        tokio::pin!(conn);
        tokio::select! {
            res = &mut conn => {
                if let Err(err) = res {
                    debug!(error = %err, "upstream http1 conn closed");
                }
            }
            _ = conn_shutdown.changed() => {}
        }
    });

    let mut upstream_resp = match sender.send_request(req_body_guarded).await {
        Ok(r) => r,
        Err(err) => {
            warn!(error = %err, "upstream send_request failed");
            return Ok(json_response(
                StatusCode::BAD_GATEWAY,
                json!({ "ok": false, "code": "upstream_error" }),
            ));
        }
    };

    if wants_upgrade && upstream_resp.status() == StatusCode::SWITCHING_PROTOCOLS {
        let upstream_upgrade = hyper::upgrade::on(&mut upstream_resp);
        if let Some(client_upgrade) = client_upgrade {
            let mut ws_shutdown = shutdown_rx.clone();
            tokio::spawn(async move {
                let (c_res, u_res) = tokio::join!(client_upgrade, upstream_upgrade);
                let (Ok(c_up), Ok(u_up)) = (c_res, u_res) else {
                    return;
                };
                let mut c_io = TokioIo::new(c_up);
                let mut u_io = TokioIo::new(u_up);
                tokio::select! {
                    _ = tokio::io::copy_bidirectional(&mut c_io, &mut u_io) => {}
                    _ = ws_shutdown.changed() => {}
                }
            });
        }
    }

    Ok(upstream_resp.map(|b| b.boxed()))
}

/// Run the HTTP/WS front-door server until `shutdown_rx` becomes `true`, then
/// drain active connections and exit within `cfg.shutdown_grace` (<= 3s).
pub async fn serve(
    listener: TcpListener,
    cfg: Arc<WebdConfig>,
    shutdown_rx: watch::Receiver<bool>,
) -> std::io::Result<()> {
    serve_with_ws_ovis(listener, cfg, Arc::new(WsOvisBundle::default()), shutdown_rx).await
}

/// Run the HTTP/WS front-door server with Stage 188 WS-gate / ovis proxy bundle.
pub async fn serve_with_ws_ovis(
    listener: TcpListener,
    cfg: Arc<WebdConfig>,
    ws_ovis: Arc<WsOvisBundle>,
    shutdown_rx: watch::Receiver<bool>,
) -> std::io::Result<()> {
    serve_with_all(listener, cfg, ws_ovis, None, shutdown_rx).await
}

/// Run the HTTP/WS front-door server with Stage 188/189/190 bundles.
pub async fn serve_with_all(
    listener: TcpListener,
    cfg: Arc<WebdConfig>,
    ws_ovis: Arc<WsOvisBundle>,
    s189_190: Option<Arc<S189190Bundle>>,
    shutdown_rx: watch::Receiver<bool>,
) -> std::io::Result<()> {
    serve_with_limits(listener, cfg, ws_ovis, s189_190, MAX_CONCURRENT_CONNECTIONS, MAX_CONNS_PER_IP, HEADER_READ_TIMEOUT, shutdown_rx).await
}

#[allow(clippy::too_many_arguments)]
pub async fn serve_with_limits(
    listener: TcpListener,
    cfg: Arc<WebdConfig>,
    ws_ovis: Arc<WsOvisBundle>,
    s189_190: Option<Arc<S189190Bundle>>,
    max_total_conns: usize,
    max_conns_per_ip: usize,
    header_read_timeout: Duration,
    mut shutdown_rx: watch::Receiver<bool>,
) -> std::io::Result<()> {
    let mut tasks = JoinSet::new();
    let conn_limit = Arc::new(tokio::sync::Semaphore::new(max_total_conns));
    let per_ip_conns: Arc<Mutex<HashMap<IpAddr, usize>>> = Arc::new(Mutex::new(HashMap::new()));

    loop {
        tokio::select! {
            _ = shutdown_rx.changed() => {
                if *shutdown_rx.borrow() {
                    break;
                }
            }
            accepted = listener.accept() => {
                let (stream, peer_addr) = match accepted {
                    Ok(pair) => pair,
                    Err(err) => {
                        warn!(error = %err, "tcp accept error; backing off 50ms");
                        if accept_error_backoff(&mut shutdown_rx).await {
                            break;
                        }
                        continue;
                    }
                };
                let peer_ip = peer_addr.ip();
                let ip_guard = if !peer_ip.is_loopback() {
                    let mut map = per_ip_conns.lock().unwrap();
                    let count = map.entry(peer_ip).or_insert(0);
                    if *count >= max_conns_per_ip {
                        warn!(max = max_conns_per_ip, peer = %peer_ip, "per-ip connection limit reached; dropping connection");
                        drop(map);
                        drop(stream);
                        continue;
                    }
                    *count += 1;
                    drop(map);
                    Some(IpConnGuard { map: Arc::clone(&per_ip_conns), ip: peer_ip })
                } else {
                    None
                };
                let Ok(permit) = Arc::clone(&conn_limit).try_acquire_owned() else {
                    warn!(max = max_total_conns, peer = %peer_addr, "connection limit reached; dropping connection");
                    drop(stream);
                    continue;
                };
                let _ = stream.set_nodelay(true);
                let cfg_clone = Arc::clone(&cfg);
                let ws_ovis_clone = Arc::clone(&ws_ovis);
                let s189_190_clone = s189_190.clone();
                let conn_shutdown = shutdown_rx.clone();
                let mut watch_rx = shutdown_rx.clone();
                tasks.spawn(async move {
                    let _permit = permit;
                    let _ip_guard = ip_guard;
                    let service = service_fn(move |req| {
                        handle_request(
                            req,
                            peer_ip,
                            Arc::clone(&cfg_clone),
                            Arc::clone(&ws_ovis_clone),
                            s189_190_clone.clone(),
                            conn_shutdown.clone(),
                        )
                    });
                    let conn = server_http1::Builder::new()
                        .preserve_header_case(true)
                        .timer(hyper_util::rt::TokioTimer::new())
                        .header_read_timeout(header_read_timeout)
                        .serve_connection(TokioIo::new(stream), service)
                        .with_upgrades();
                    tokio::pin!(conn);
                    tokio::select! {
                        res = &mut conn => {
                            if let Err(err) = res {
                                debug!(error = %err, "client http1 conn ended");
                            }
                        }
                        _ = watch_rx.changed() => {
                            conn.as_mut().graceful_shutdown();
                            let _ = tokio::time::timeout(Duration::from_millis(500), &mut conn).await;
                        }
                    }
                });
                while tasks.try_join_next().is_some() {}
            }
        }
    }

    drop(listener);
    let _ = tokio::time::timeout(cfg.shutdown_grace, async {
        while tasks.join_next().await.is_some() {}
    })
    .await;
    tasks.abort_all();
    Ok(())
}

pub(crate) async fn rewrap_incoming_request(
    parts: http::request::Parts,
    bytes: Bytes,
) -> Option<(Request<Incoming>, tokio::sync::oneshot::Sender<()>)> {
    let (client_io, server_io) = tokio::io::duplex((bytes.len() + 4096).clamp(8192, 256 * 1024));
    let req = Request::from_parts(parts, Full::new(bytes));
    tokio::spawn(async move {
        if let Ok((mut sender, conn)) = hyper::client::conn::http1::Builder::new()
            .preserve_header_case(true)
            .handshake(TokioIo::new(client_io))
            .await
        {
            tokio::spawn(async move { let _ = conn.await; });
            let _ = sender.send_request(req).await;
        }
    });
    let (tx, rx) = tokio::sync::oneshot::channel();
    let tx = Arc::new(Mutex::new(Some(tx)));
    tokio::spawn(async move {
        let svc = service_fn(move |r: Request<Incoming>| {
            let tx = Arc::clone(&tx);
            async move {
                let (done_tx, done_rx) = tokio::sync::oneshot::channel::<()>();
                if let Some(ch) = tx.lock().unwrap_or_else(|e| e.into_inner()).take() {
                    let _ = ch.send((r, done_tx));
                }
                let _ = done_rx.await;
                Ok::<_, Infallible>(Response::new(Full::new(Bytes::new())))
            }
        });
        let _ = server_http1::Builder::new()
            .preserve_header_case(true)
            .serve_connection(TokioIo::new(server_io), svc)
            .await;
    });
    rx.await.ok()
}

fn has_non_loopback_forwarded_for(headers: &http::HeaderMap) -> bool {
    headers.get_all("x-forwarded-for").iter().filter_map(|v| v.to_str().ok()).any(|raw| {
        raw.split(',').map(str::trim).filter(|s| !s.is_empty()).any(|tok| {
            tok.parse::<IpAddr>().map(|ip| !is_loopback_ip(ip)).unwrap_or(true)
        })
    })
}

/// Sleep 50ms on accept error to avoid CPU spin, returning true if shutdown fired.
pub async fn accept_error_backoff(shutdown_rx: &mut watch::Receiver<bool>) -> bool {
    tokio::select! {
        _ = shutdown_rx.changed() => *shutdown_rx.borrow(),
        _ = tokio::time::sleep(Duration::from_millis(50)) => false,
    }
}
