//! Stage 191-W: In-process `agent-panel` + `codinghub-ovisd`, `0600` internal UDS, `approval-hook` dispatch, and bounded shutdown.
use crate::auth::{AuthEngine, AuthResult, check_same_origin, json_resp};
use crate::core_rpc::{
    SeatEnvScheduler, check_close_active_seat, find_active_seat_by_terminal, is_close_guard_path,
};
use crate::guards::decode_uri_component;
use crate::ovis_proxy::extract_strict_pane_id;
use crate::ovis_proxy::{OvisProxy, is_ovis_update_path_blocked};
use crate::static_dist::RespBody;
use crate::ws_gate::WsGate;
use agent_panel::{EmbeddedPanelOptions, init_embedded_panel};
use axum::{Router, body::Body as AxumBody};
use bytes::Bytes;
use codinghub_ovisd::{EmbeddedOvisdHandle, EmbeddedOvisdOptions, UnixSocketGuard, bind_unix_socket_safely, init_embedded_ovisd, run_approval_hook_relay};
use codinghub_scaffold::allowlist::homedir;
use http::{HeaderMap, Method, Request, Response, StatusCode, Uri, header, header::{HeaderName, HeaderValue}};
use http_body_util::{BodyExt, Full};
use hyper::{body::Incoming, server::conn::http1 as server_http1, service::service_fn};
use hyper_util::rt::TokioIo;
use serde_json::{Value, json};
use std::{collections::HashMap, convert::Infallible, path::{Path, PathBuf}, pin::Pin, sync::{Arc, Mutex}, task::{Context, Poll}, time::Duration};
use tokio::{net::UnixListener, sync::watch, task::JoinHandle};
use tower::ServiceExt;
use tracing::{debug, info, warn};

const ROLE_HEADER: HeaderName = HeaderName::from_static("x-codinghub-role");
const STRIP_COOKIE_NAMES: &[&str] = &[
    "ch_device", "chw_device", "ch_ovis_device", "mc_device", "mc_ovis_device", "ovis_device",
    "ch_herdr_web_device", "mc_herdr_web_device", "herdr_web_device", "ch_ovis_token",
    "mc_ovis_token", "ovis_token", "ch_herdr_web_token", "mc_herdr_web_token", "herdr_web_token", "ch_pw_ok", "chw_pw_ok",
];

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum EmbedMode { #[default] On, Off }
impl EmbedMode {
    pub fn from_env_str(val: Option<&str>) -> Self {
        match val.map(|s| s.trim().to_ascii_lowercase()).as_deref() {
            Some("off" | "0" | "false" | "no") => Self::Off,
            _ => Self::On,
        }
    }
}

pub fn dispatch_approval_hook_args(raw_args: &[String]) -> Option<i32> {
    (raw_args.get(1).map(String::as_str) == Some("approval-hook")).then(|| run_approval_hook_relay(&raw_args[2..]))
}

#[derive(Debug, Clone)]
pub struct EmbeddedStartOptions {
    pub env: HashMap<String, String>, pub core_sock: PathBuf,
    pub panel_data_dir: Option<PathBuf>, pub panel_user_home: Option<PathBuf>,
    pub panel_uds_sock: PathBuf, pub panel_run_startup_tasks: bool,
    pub seat_env_delay: Duration, pub ovisd_opts: EmbeddedOvisdOptions,
}

impl EmbeddedStartOptions {
    pub fn from_env(env: &HashMap<String, String>, core_sock: PathBuf) -> Self {
        Self {
            env: env.clone(), core_sock, panel_data_dir: env_path(env, "AGENT_PANEL_DATA_DIR"),
            panel_user_home: env_path(env, "HOME"), panel_uds_sock: resolve_panel_uds_socket(env),
            panel_run_startup_tasks: true, seat_env_delay: Duration::from_millis(1500),
            ovisd_opts: EmbeddedOvisdOptions {
                unix_socket: env_path(env, "CODINGHUB_OVISD_SOCKET"), state_dir: env_path(env, "CODINGHUB_OVISD_STATE_DIR"),
                ovis_seed_dir: env_path(env, "CODINGHUB_OVIS_SEED_DIR"), herdr_socket: env_path(env, "HERDR_CORE_SOCKET"),
                herdr_config_path: env_path(env, "HERDR_CONFIG_PATH"),
            },
        }
    }
}

pub fn resolve_panel_uds_socket(env: &HashMap<String, String>) -> PathBuf {
    ["AGENT_PANEL_UNIX_SOCKET", "CODINGHUB_AGENT_PANEL_SOCKET", "CODINGHUB_PANEL_SOCKET"].into_iter()
        .find_map(|k| env_path(env, k))
        .unwrap_or_else(|| env_path(env, "XDG_RUNTIME_DIR")
            .unwrap_or_else(|| env_path(env, "HOME").unwrap_or_else(homedir).join(".local/state/codinghub"))
            .join("codinghub-agent-panel.sock"))
}

fn env_path(env: &HashMap<String, String>, key: &str) -> Option<PathBuf> {
    env.get(key).map(|s| s.trim()).filter(|s| !s.is_empty()).map(PathBuf::from)
}

struct SyncAxumBody(Mutex<AxumBody>);
impl http_body::Body for SyncAxumBody {
    type Data = Bytes;
    type Error = Infallible;
    fn poll_frame(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Result<http_body::Frame<Bytes>, Infallible>>> {
        match Pin::new(self.get_mut().0.get_mut().unwrap_or_else(|e| e.into_inner())).poll_frame(cx) {
            Poll::Pending => Poll::Pending,
            Poll::Ready(Some(Ok(f))) => Poll::Ready(Some(Ok(f))),
            Poll::Ready(Some(Err(_))) | Poll::Ready(None) => Poll::Ready(None),
        }
    }
    fn is_end_stream(&self) -> bool { self.0.lock().unwrap_or_else(|e| e.into_inner()).is_end_stream() }
    fn size_hint(&self) -> http_body::SizeHint { self.0.lock().unwrap_or_else(|e| e.into_inner()).size_hint() }
}

async fn call_axum_router(router: Router, req: Request<AxumBody>) -> Response<RespBody> {
    let Ok(resp) = router.oneshot(req).await;
    resp.map(|b| SyncAxumBody(Mutex::new(b)).map_err(|e| match e {}).boxed())
}

pub struct EmbeddedServices {
    panel_router: Router, ovis_router: Router, ovis_handle: Arc<EmbeddedOvisdHandle>,
    panel_uds_sock: PathBuf, panel_uds_guard: Mutex<Option<UnixSocketGuard>>,
    panel_uds_task: Mutex<Option<JoinHandle<()>>>, seat_env: SeatEnvScheduler,
    core_sock: PathBuf, env: HashMap<String, String>,
    ws_gate: Arc<WsGate>, mobile_ovis_proxy: Option<Arc<OvisProxy>>,
}

impl EmbeddedServices {
    pub async fn start(
        opts: EmbeddedStartOptions, ws_gate: Arc<WsGate>, mobile_ovis_proxy: Option<Arc<OvisProxy>>, shutdown_rx: watch::Receiver<bool>,
    ) -> Result<Arc<Self>, Box<dyn std::error::Error>> {
        let home_dir = opts.panel_user_home.clone().unwrap_or_else(homedir);
        let panel = init_embedded_panel(EmbeddedPanelOptions {
            data_dir: opts.panel_data_dir, user_home: Some(home_dir),
            token: None, allow_cidrs: Vec::new(), run_startup_tasks: opts.panel_run_startup_tasks,
        })?;
        let (uds_listener, uds_guard) = bind_unix_socket_safely(&opts.panel_uds_sock)?;
        let uds_task = spawn_internal_uds_server(uds_listener, panel.internal_uds_router, shutdown_rx);
        info!(sock = %opts.panel_uds_sock.display(), "embedded agent-panel internal UDS listening (0600)");
        let (ovis_router, ovis_handle) = init_embedded_ovisd(opts.ovisd_opts).await?;
        Ok(Arc::new(Self {
            panel_router: panel.router, ovis_router, ovis_handle: Arc::new(ovis_handle),
            panel_uds_sock: opts.panel_uds_sock, panel_uds_guard: Mutex::new(Some(uds_guard)),
            panel_uds_task: Mutex::new(Some(uds_task)), seat_env: SeatEnvScheduler::new(opts.core_sock.clone(), opts.seat_env_delay),
            core_sock: opts.core_sock, env: opts.env, ws_gate, mobile_ovis_proxy,
        }))
    }

    pub fn panel_uds_sock(&self) -> &Path { &self.panel_uds_sock }

    pub async fn shutdown(&self, timeout: Duration) {
        let task = self.panel_uds_task.lock().unwrap_or_else(|e| e.into_inner()).take();
        if let Some(task) = task && tokio::time::timeout(Duration::from_millis(300), task).await.is_err() {
            debug!("embedded panel UDS server task timed out during drain");
        }
        let _ = self.panel_uds_guard.lock().unwrap_or_else(|e| e.into_inner()).take();
        if !self.ovis_handle.stop_with_timeout(timeout).await { warn!("embedded codinghub-ovisd shutdown timed out"); }
    }

    pub async fn handle_panel_request(
        &self, mut req: Request<Incoming>, raw_uri: &str, pathname: &str, wants_upgrade: bool, auth: &AuthEngine,
    ) -> Response<RespBody> {
        let auth_res = auth.verify_portal_auth(req.headers()).await;
        if !auth_res.authenticated {
            return if wants_upgrade || pathname.starts_with("/_panel/api/") { err_json(StatusCode::UNAUTHORIZED, "unauthorized", "未鉴权：请先完成门户设备白名单认证") }
            else { plain_resp(StatusCode::UNAUTHORIZED, "text/html; charset=utf-8", "<!doctype html><meta charset=\"utf-8\"><body>🔒 请先在门户顶层完成设备白名单登录认证。</body>") };
        }
        if auth_res.role == "watch" { return err_json(StatusCode::FORBIDDEN, "forbidden_watch", "只读角色无权访问管理面板"); }
        if (wants_upgrade || !matches!(*req.method(), Method::GET | Method::HEAD | Method::OPTIONS))
            && let Err(reason) = check_same_origin(req.method(), req.headers())
        { return err_json(StatusCode::FORBIDDEN, "invalid_origin", &reason); }
        if let Some(raw_target) = seat_block_target(req.method(), pathname)
            && let Some(hit) = find_active_seat_by_terminal(&decode_uri_component(raw_target).unwrap_or_else(|| raw_target.to_string()), &self.env, &self.core_sock).await
        {
            let (m, hc_term) = (&hit.member, hit.member.get("hcTerm").cloned().unwrap_or(Value::Null));
            return json_resp(StatusCode::CONFLICT, json!({
                "error": "该终端为项目在职席位，请先在团队配置中撤席", "code": "seat_active", "projectDir": hit.project_dir, "workspaceId": hit.workspace_id,
                "member": { "name": m.get("name").cloned().unwrap_or(Value::Null), "position": m.get("position").cloned().unwrap_or(Value::Null),
                    "hcTerm": hc_term, "terminal": hc_term, "nativeId": m.get("nativeId").cloned().unwrap_or(Value::Null),
                    "paused": m.get("paused").and_then(Value::as_bool).unwrap_or(false), "seatAccount": m.get("seatAccount").cloned().unwrap_or(Value::Null) },
            }), &[]);
        }
        let trigger_seat_env = is_seat_env_trigger(req.method(), pathname);
        if let Ok(uri) = strip_panel_prefix(raw_uri).parse::<Uri>() { *req.uri_mut() = uri; }
        for h in [header::ORIGIN, header::REFERER, header::COOKIE, header::AUTHORIZATION] { req.headers_mut().remove(h); }
        let mut resp = call_axum_router(self.panel_router.clone(), req.map(AxumBody::new)).await;
        resp.headers_mut().remove("x-frame-options");
        if trigger_seat_env && resp.status().is_success() { self.seat_env.schedule(); }
        resp
    }

    pub async fn handle_ovis_request(
        &self, mut req: Request<Incoming>, raw_uri: &str, pathname: &str, wants_upgrade: bool, auth: &AuthEngine, shutdown_rx: watch::Receiver<bool>,
    ) -> Response<RespBody> {
        if !wants_upgrade && *req.method() == Method::GET && pathname == "/sw.js" { return plain_resp(StatusCode::NOT_FOUND, "text/plain; charset=utf-8", "sw disabled behind portal"); }
        if is_ovis_update_path_blocked(req.method(), pathname) { return err_json(StatusCode::FORBIDDEN, "disabled_in_codinghub", "CodingHub 门户已禁用此接口"); }
        if crate::guards::is_native_ovis_app_request(req.headers()) {
            if auth.is_request_revoked(req.headers()) {
                return err_json(StatusCode::UNAUTHORIZED, "device_revoked", "设备已被吊销");
            }
            if !wants_upgrade && is_close_guard_path(req.method(), pathname) {
                let auth_res = auth.verify_portal_auth(req.headers()).await;
                if !auth_res.authenticated { return err_json(StatusCode::UNAUTHORIZED, "unauthorized", "未鉴权：请先完成门户设备白名单认证"); }
                if auth_res.role == "watch" { return err_json(StatusCode::FORBIDDEN, "forbidden_watch", "只读角色无权执行写操作"); }
                if crate::ovis_proxy::content_length_exceeds(req.headers(), 1024 * 1024) { return err_json(StatusCode::PAYLOAD_TOO_LARGE, "payload_too_large", "请求体过大"); }
                let (parts, incoming_body) = req.into_parts();
                let bytes = match tokio::time::timeout(
                    crate::proxy::BODY_READ_TIMEOUT,
                    http_body_util::Limited::new(incoming_body, 1024 * 1024).collect(),
                ).await {
                    Ok(Ok(c)) => c.to_bytes(),
                    Ok(Err(_)) => return err_json(StatusCode::PAYLOAD_TOO_LARGE, "payload_too_large", "请求体过大"),
                    Err(_) => return err_json(StatusCode::REQUEST_TIMEOUT, "body_read_timeout", "读取请求体超时"),
                };
                let snap = if pathname == "/api/pane/close" {
                    None
                } else {
                    let sreq = Request::builder().method(Method::GET).uri("/api/session")
                        .header(header::HOST, "localhost").header(ROLE_HEADER, "drive")
                        .body(AxumBody::empty()).ok();
                    if let Some(sreq) = sreq {
                        let sresp = call_axum_router(self.ovis_router.clone(), sreq).await;
                        let sb = sresp.into_body().collect().await.map(|c| c.to_bytes()).unwrap_or_default();
                        serde_json::from_slice::<Value>(&sb).ok()
                    } else { None }
                };
                if let Some(conflict) = check_close_active_seat(pathname, &bytes, &self.env, &self.core_sock, snap.as_ref()).await {
                    return json_resp(StatusCode::CONFLICT, conflict, &[]);
                }
                req = match crate::proxy::rewrap_incoming_request(parts, bytes).await {
                    Some((r, _guard)) => r,
                    None => return err_json(StatusCode::INTERNAL_SERVER_ERROR, "internal_error", "内部请求重建失败"),
                };
            }
            if let Some(p) = self.mobile_ovis_proxy.as_deref()
                && !wants_upgrade
                && *req.method() == Method::GET
                && crate::ovis_proxy::MOBILE_AGY_READONLY_PATHS.contains(&pathname)
                && let Some(pane) = extract_strict_pane_id(raw_uri)
            {
                let auth_res = auth.verify_portal_auth(req.headers()).await;
                if auth_res.authenticated && p.is_agy_pane(&pane).await {
                    let role = if auth_res.role == "watch" { "watch" } else { "drive" };
                    strip_browser_auth_headers(req.headers_mut());
                    req.headers_mut().remove(header::COOKIE);
                    req.headers_mut().insert(ROLE_HEADER, HeaderValue::from_static(role));
                    let rewritten = if pathname == "/api/pane/conversation/summaries" {
                        raw_uri.replacen("/api/pane/conversation/summaries", "/api/pane/summary", 1)
                    } else { raw_uri.to_string() };
                    if let Ok(u) = rewritten.parse::<Uri>() { *req.uri_mut() = u; }
                    let mut resp = call_axum_router(self.ovis_router.clone(), req.map(AxumBody::new)).await;
                    resp.headers_mut().remove("x-frame-options");
                    return resp;
                }
            }
            return match self.mobile_ovis_proxy.as_deref() {
                Some(p) => p.handle_request(req, raw_uri, pathname, wants_upgrade, auth, shutdown_rx).await,
                None => err_json(StatusCode::BAD_GATEWAY, "ovis_unavailable", "手机端服务未配置"),
            };
        }
        if *req.method() == Method::POST && pathname == "/_portal/api/pair/start" && auth.is_strict_web_browser(req.headers()) {
            return err_json(StatusCode::FORBIDDEN, "disabled_in_codinghub", "CodingHub 门户已禁用此接口");
        }
        let revoked_rx = wants_upgrade.then(|| auth.subscribe_revoked());
        let auth_res = auth.verify_portal_auth(req.headers()).await;
        if !wants_upgrade && *req.method() == Method::GET && pathname == "/api/health" { return self.handle_browser_health(&auth_res).await; }
        if wants_upgrade || pathname.starts_with("/api/") {
            if !auth_res.authenticated { return err_json(StatusCode::UNAUTHORIZED, "unauthorized", "未鉴权：请先完成门户设备白名单认证"); }
            if !wants_upgrade && auth_res.role == "watch" && !matches!(*req.method(), Method::GET | Method::HEAD | Method::OPTIONS) {
                return err_json(StatusCode::FORBIDDEN, "forbidden_watch", "只读角色无权执行写操作");
            }
            if !wants_upgrade && is_browser_api_write_blocked(req.method(), pathname, auth.is_strict_web_browser(req.headers())) {
                return err_json(StatusCode::FORBIDDEN, "disabled_in_codinghub", "CodingHub 门户已禁用此接口");
            }
        }
        let role = if auth_res.authenticated && auth_res.role == "watch" { "watch" } else { "drive" };
        strip_browser_auth_headers(req.headers_mut());
        req.headers_mut().insert(ROLE_HEADER, HeaderValue::from_static(role));

        let query_pane = extract_strict_pane_id(raw_uri);
        if wants_upgrade {
            let revoked_watch = revoked_rx.zip(auth_res.device_id).map(|(rx, id)| (id, rx));
            return self.handle_embedded_ws(req, role == "watch", query_pane, shutdown_rx, revoked_watch).await;
        }
        let (parts, incoming_body) = req.into_parts();
        if is_close_guard_path(&parts.method, pathname) {
            if crate::ovis_proxy::content_length_exceeds(&parts.headers, 1024 * 1024) { return err_json(StatusCode::PAYLOAD_TOO_LARGE, "payload_too_large", "请求体过大"); }
            let bytes = match tokio::time::timeout(
                crate::proxy::BODY_READ_TIMEOUT,
                http_body_util::Limited::new(incoming_body, 1024 * 1024).collect(),
            ).await {
                Ok(Ok(c)) => c.to_bytes(),
                Ok(Err(_)) => return err_json(StatusCode::PAYLOAD_TOO_LARGE, "payload_too_large", "请求体过大"),
                Err(_) => return err_json(StatusCode::REQUEST_TIMEOUT, "body_read_timeout", "读取请求体超时"),
            };
            let snap = if pathname == "/api/pane/close" {
                None
            } else {
                let sreq = Request::builder().method(Method::GET).uri("/api/session")
                    .header(header::HOST, "localhost").header(ROLE_HEADER, role)
                    .body(AxumBody::empty()).ok();
                if let Some(sreq) = sreq {
                    let sresp = call_axum_router(self.ovis_router.clone(), sreq).await;
                    let sb = sresp.into_body().collect().await.map(|c| c.to_bytes()).unwrap_or_default();
                    serde_json::from_slice::<Value>(&sb).ok()
                } else { None }
            };
            if let Some(conflict) = check_close_active_seat(pathname, &bytes, &self.env, &self.core_sock, snap.as_ref()).await {
                return json_resp(StatusCode::CONFLICT, conflict, &[]);
            }
            let mut resp = call_axum_router(self.ovis_router.clone(), Request::from_parts(parts, AxumBody::from(bytes))).await;
            resp.headers_mut().remove("x-frame-options");
            return resp;
        }
        let axum_body = if parts.method == Method::POST && WsGate::is_guarded_http_path(pathname) {
            match self.ws_gate.http_guard_body(incoming_body, query_pane.as_deref()).await { Ok(b) => AxumBody::from(b), Err(r) => return r }
        } else { AxumBody::new(incoming_body) };
        let mut resp = call_axum_router(self.ovis_router.clone(), Request::from_parts(parts, axum_body)).await;
        resp.headers_mut().remove("x-frame-options");
        resp
    }

    async fn handle_browser_health(&self, auth_res: &AuthResult) -> Response<RespBody> {
        if !auth_res.authenticated {
            return json_resp(StatusCode::OK, json!({"ok":true,"bridge_protocol":1,"auth":{"required":true,"authenticated":false,"via":"none","role":"drive","reason":"pairing_required"}}), &[]);
        }
        let role = if auth_res.role == "watch" { "watch" } else { "drive" };
        let req = Request::builder().method(Method::GET).uri("/api/health").header(header::HOST, "localhost").header(ROLE_HEADER, role).body(AxumBody::empty()).expect("health req");
        let resp = call_axum_router(self.ovis_router.clone(), req).await;
        let (status, body) = (resp.status(), resp.into_body().collect().await.map(|c| c.to_bytes()).unwrap_or_default());
        let mut obj = serde_json::from_slice::<Value>(&body).unwrap_or_else(|_| json!({"ok":true}));
        if let Some(map) = obj.as_object_mut() { map.insert("auth".into(), json!({"required":true,"authenticated":true,"via":"device","bearer":false,"role":role})); }
        json_resp(status, obj, &[])
    }

    async fn handle_embedded_ws(
        &self,
        mut req: Request<Incoming>,
        is_watch: bool,
        query_pane: Option<String>,
        shutdown_rx: watch::Receiver<bool>,
        revoked_watch: Option<(String, tokio::sync::broadcast::Receiver<String>)>,
    ) -> Response<RespBody> {
        req.headers_mut().remove("sec-websocket-extensions");
        let client_upgrade = hyper::upgrade::on(&mut req);
        let (client_io, server_io) = tokio::io::duplex(64 * 1024);
        let (router, mut srv_sd, mut cli_sd) = (self.ovis_router.clone(), shutdown_rx.clone(), shutdown_rx.clone());
        tokio::spawn(async move {
            let svc = service_fn(move |r: Request<Incoming>| { let router = router.clone(); async move { Ok::<_, Infallible>(call_axum_router(router, r.map(AxumBody::new)).await) } });
            let conn = server_http1::Builder::new().preserve_header_case(true).serve_connection(TokioIo::new(server_io), svc).with_upgrades();
            tokio::pin!(conn);
            tokio::select! { _ = &mut conn => {} _ = srv_sd.changed() => {} }
        });
        let Ok((mut sender, conn)) = hyper::client::conn::http1::Builder::new().preserve_header_case(true).handshake(TokioIo::new(client_io)).await
        else { return err_json(StatusCode::SERVICE_UNAVAILABLE, "ovisd_unavailable", "终端服务握手失败"); };
        tokio::spawn(async move { let conn = conn.with_upgrades(); tokio::pin!(conn); tokio::select! { _ = &mut conn => {} _ = cli_sd.changed() => {} } });
        let Ok(mut up_resp) = sender.send_request(req).await
        else { return err_json(StatusCode::SERVICE_UNAVAILABLE, "ovisd_unavailable", "终端服务暂不可用，请稍后重试"); };
        up_resp.headers_mut().remove("x-frame-options");
        if up_resp.status() == StatusCode::SWITCHING_PROTOCOLS {
            let (up_upgrade, gate) = (hyper::upgrade::on(&mut up_resp), Arc::clone(&self.ws_gate));
            tokio::spawn(async move {
                if let (Ok(c_up), Ok(u_up)) = tokio::join!(client_upgrade, up_upgrade) {
                    gate.relay_websocket_with_device(TokioIo::new(c_up), TokioIo::new(u_up), is_watch, query_pane, shutdown_rx, revoked_watch).await;
                }
            });
        }
        up_resp.map(|b| b.boxed())
    }
}

fn spawn_internal_uds_server(listener: UnixListener, router: Router, mut shutdown_rx: watch::Receiver<bool>) -> JoinHandle<()> {
    tokio::spawn(async move {
        loop {
            tokio::select! {
                _ = shutdown_rx.changed() => { if *shutdown_rx.borrow() { break; } }
                Ok((stream, _)) = listener.accept() => {
                    let (r, mut conn_sd) = (router.clone(), shutdown_rx.clone());
                    tokio::spawn(async move {
                        let svc = service_fn(move |req: Request<Incoming>| { let r = r.clone(); async move { Ok::<_, Infallible>(call_axum_router(r, req.map(AxumBody::new)).await) } });
                        let conn = server_http1::Builder::new().serve_connection(TokioIo::new(stream), svc);
                        tokio::pin!(conn);
                        tokio::select! { _ = &mut conn => {} _ = conn_sd.changed() => {} }
                    });
                }
            }
        }
    })
}

fn strip_panel_prefix(raw_uri: &str) -> String {
    let rest = raw_uri.strip_prefix("/_panel").unwrap_or(raw_uri);
    if rest.starts_with('/') { rest.to_string() } else { format!("/{rest}") }
}
fn seat_block_target<'a>(method: &Method, pathname: &'a str) -> Option<&'a str> {
    let rest = pathname.strip_prefix("/_panel/api/v1/instances/")?;
    if *method == Method::POST { rest.strip_suffix("/kill").filter(|t| !t.is_empty() && !t.contains('/')) }
    else if *method == Method::DELETE { (!rest.is_empty() && !rest.contains('/')).then_some(rest) } else { None }
}
fn is_seat_env_trigger(method: &Method, pathname: &str) -> bool {
    let Some(rest) = (*method == Method::POST).then(|| pathname.strip_prefix("/_panel/api/v1/instances/")).flatten() else { return false };
    if rest == "resume" { return true; }
    let mut p = rest.split('/');
    matches!((p.next(), p.next(), p.next()), (Some(id), Some("restart" | "switch-profile"), None) if !id.is_empty())
}
fn is_browser_api_write_blocked(method: &Method, pathname: &str, strict_web: bool) -> bool {
    if matches!(*method, Method::GET | Method::HEAD) { return false; }
    ["/api/relay", "/api/account", "/api/portal", "/api/machines", "/api/devices/pair"].iter().any(|p| pathname == *p || pathname.starts_with(&format!("{p}/")))
        || (strict_web && (pathname == "/api/devices" || pathname.starts_with("/api/devices/")))
}
fn strip_browser_auth_headers(headers: &mut HeaderMap) {
    headers.remove(header::AUTHORIZATION);
    headers.remove(ROLE_HEADER);
    let kept: Vec<String> = headers.get_all(header::COOKIE).iter().filter_map(|v| v.to_str().ok()).flat_map(|s| s.split(';')).map(str::trim)
        .filter(|part| { let n = part.split_once('=').map(|(k, _)| k.trim()).unwrap_or(""); !n.is_empty() && !STRIP_COOKIE_NAMES.contains(&n) }).map(String::from).collect();
    headers.remove(header::COOKIE);
    if !kept.is_empty() && let Ok(hv) = HeaderValue::from_str(&kept.join("; ")) { headers.insert(header::COOKIE, hv); }
}
fn err_json(status: StatusCode, code: &str, error: &str) -> Response<RespBody> { json_resp(status, json!({ "error": error, "code": code }), &[]) }
fn plain_resp(status: StatusCode, ct: &str, body: &str) -> Response<RespBody> {
    Response::builder().status(status).header(header::CONTENT_TYPE, ct).header(header::CACHE_CONTROL, "no-store")
        .body(Full::new(Bytes::from(body.to_string())).map_err(|e| match e {}).boxed()).expect("plain resp")
}
