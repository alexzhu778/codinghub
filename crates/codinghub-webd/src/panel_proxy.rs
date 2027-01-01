use crate::auth::{AuthEngine, check_same_origin, json_resp};
use crate::core_rpc::{SeatEnvScheduler, find_active_seat_by_terminal};
use crate::guards::decode_uri_component;
use crate::static_dist::RespBody;
use bytes::Bytes;
use codinghub_scaffold::allowlist::homedir;
use http::header::HeaderValue;
use http::{Method, Request, Response, StatusCode, Uri, header};
use http_body_util::{BodyExt, Full};
use hyper::body::Incoming;
use hyper_util::rt::TokioIo;
use serde_json::json;
use std::collections::HashMap;
use std::path::PathBuf;
use std::time::Duration;
use tokio::net::{TcpStream, UnixStream};
use tokio::sync::watch;
use tracing::{debug, warn};

#[derive(Debug, Clone)]
pub enum PanelTarget {
    Unix(PathBuf),
    Tcp(String),
}

#[derive(Debug, Clone)]
pub struct PanelProxyConfig {
    pub target: PanelTarget,
    pub panel_origin: String,
    pub upstream_token: Option<String>,
    pub core_sock: PathBuf,
    pub env: HashMap<String, String>,
    pub seat_env_delay: Duration,
}

impl PanelProxyConfig {
    pub fn from_env(env: &HashMap<String, String>, core_sock: PathBuf) -> Self {
        let (target, panel_origin) = if let Some(u) = env.get("AGENT_PANEL_URL").map(|s| s.trim()).filter(|s| !s.is_empty()) {
            let hp = u.split_once("://").map(|(_, r)| r).unwrap_or(u).split('/').next().unwrap_or("127.0.0.1:80").to_string();
            (PanelTarget::Tcp(hp), u.trim_end_matches('/').to_string())
        } else {
            let sock = ["AGENT_PANEL_UNIX_SOCKET", "CODINGHUB_AGENT_PANEL_SOCKET", "CODINGHUB_PANEL_SOCKET"]
                .iter().find_map(|k| env.get(*k).map(|s| s.trim()).filter(|s| !s.is_empty()).map(PathBuf::from))
                .unwrap_or_else(|| {
                    let base = env.get("XDG_RUNTIME_DIR").map(|s| s.trim()).filter(|s| !s.is_empty())
                        .map(PathBuf::from).unwrap_or_else(|| homedir().join(".local/state/codinghub"));
                    base.join("codinghub-agent-panel.sock")
                });
            let origin = format!("unix://{}", sock.display());
            (PanelTarget::Unix(sock), origin)
        };
        let upstream_token = env.get("AGENT_PANEL_TOKEN").map(|s| s.trim().to_string()).filter(|s| !s.is_empty());
        Self { target, panel_origin, upstream_token, core_sock, env: env.clone(), seat_env_delay: Duration::from_millis(1500) }
    }
}

pub struct PanelProxy {
    pub cfg: PanelProxyConfig,
    seat_env: SeatEnvScheduler,
}

fn strip_panel_prefix(raw_uri: &str) -> String {
    let rest = raw_uri.strip_prefix("/_panel").unwrap_or(raw_uri);
    if rest.starts_with('/') { rest.to_string() } else { format!("/{rest}") }
}

fn seat_block_target<'a>(method: &Method, pathname: &'a str) -> Option<&'a str> {
    let rest = pathname.strip_prefix("/_panel/api/v1/instances/")?;
    if *method == Method::POST {
        rest.strip_suffix("/kill").filter(|t| !t.is_empty() && !t.contains('/'))
    } else if *method == Method::DELETE {
        (!rest.is_empty() && !rest.contains('/')).then_some(rest)
    } else {
        None
    }
}

fn is_seat_env_trigger(method: &Method, pathname: &str) -> bool {
    let Some(rest) = (*method == Method::POST).then(|| pathname.strip_prefix("/_panel/api/v1/instances/")).flatten() else { return false };
    if rest == "resume" { return true; }
    let mut parts = rest.split('/');
    matches!((parts.next(), parts.next(), parts.next()), (Some(id), Some("restart" | "switch-profile"), None) if !id.is_empty())
}

fn is_upgrade_req<B>(req: &Request<B>) -> bool {
    req.headers().contains_key(header::UPGRADE)
        && req.headers().get_all(header::CONNECTION).iter().filter_map(|v| v.to_str().ok())
            .any(|v| v.split(',').any(|t| t.trim().eq_ignore_ascii_case("upgrade")))
}

fn html_resp(status: StatusCode, html: String) -> Response<RespBody> {
    Response::builder().status(status).header(header::CONTENT_TYPE, "text/html; charset=utf-8")
        .body(Full::new(Bytes::from(html)).map_err(|e| match e {}).boxed()).expect("html resp")
}

impl PanelProxy {
    pub fn new(cfg: PanelProxyConfig) -> Self {
        let seat_env = SeatEnvScheduler::new(cfg.core_sock.clone(), cfg.seat_env_delay);
        Self { cfg, seat_env }
    }

    pub async fn handle_request(&self, mut req: Request<Incoming>, raw_uri: &str, pathname: &str, auth: &AuthEngine, shutdown_rx: watch::Receiver<bool>) -> Response<RespBody> {
        let wants_upgrade = is_upgrade_req(&req);
        let revoked_rx = wants_upgrade.then(|| auth.subscribe_revoked());
        let auth_res = auth.verify_portal_auth(req.headers()).await;
        if !auth_res.authenticated {
            return if wants_upgrade || pathname.starts_with("/_panel/api/") {
                json_resp(StatusCode::UNAUTHORIZED, json!({ "error": "未鉴权：请先完成门户设备白名单认证", "code": "unauthorized" }), &[])
            } else {
                html_resp(StatusCode::UNAUTHORIZED, "<!doctype html><meta charset=\"utf-8\"><body>🔒 请先在门户顶层完成设备白名单登录认证。</body>".into())
            };
        }
        if auth_res.role == "watch" {
            return json_resp(StatusCode::FORBIDDEN, json!({ "error": "只读角色无权访问管理面板", "code": "forbidden_watch" }), &[]);
        }
        if (wants_upgrade || !matches!(*req.method(), Method::GET | Method::HEAD | Method::OPTIONS))
            && let Err(reason) = check_same_origin(req.method(), req.headers())
        {
            return json_resp(StatusCode::FORBIDDEN, json!({ "error": reason, "code": "invalid_origin" }), &[]);
        }
        if let Some(raw_target) = seat_block_target(req.method(), pathname) {
            let decoded = decode_uri_component(raw_target).unwrap_or_else(|| raw_target.to_string());
            if let Some(hit) = find_active_seat_by_terminal(&decoded, &self.cfg.env, &self.cfg.core_sock).await {
                let m = &hit.member;
                let hc_term = m.get("hcTerm").cloned().unwrap_or(serde_json::Value::Null);
                let member_json = json!({
                    "name": m.get("name").cloned().unwrap_or(serde_json::Value::Null),
                    "position": m.get("position").cloned().unwrap_or(serde_json::Value::Null),
                    "hcTerm": hc_term,
                    "terminal": hc_term,
                    "nativeId": m.get("nativeId").cloned().unwrap_or(serde_json::Value::Null),
                    "paused": m.get("paused").and_then(serde_json::Value::as_bool).unwrap_or(false),
                    "seatAccount": m.get("seatAccount").cloned().unwrap_or(serde_json::Value::Null),
                });
                return json_resp(StatusCode::CONFLICT, json!({
                    "error": "该终端为项目在职席位，请先在团队配置中撤席", "code": "seat_active",
                    "projectDir": hit.project_dir, "workspaceId": hit.workspace_id, "member": member_json,
                }), &[]);
            }
        }

        let trigger_seat_env = is_seat_env_trigger(req.method(), pathname);
        let target_path = strip_panel_prefix(raw_uri);
        if let Ok(uri) = target_path.parse::<Uri>() { *req.uri_mut() = uri; }
        let host_hdr = match &self.cfg.target { PanelTarget::Unix(_) => "localhost", PanelTarget::Tcp(hp) => hp.as_str() };
        let hdrs = req.headers_mut();
        for h in [header::ORIGIN, header::REFERER, header::COOKIE, header::AUTHORIZATION] { hdrs.remove(h); }
        if let Ok(hv) = HeaderValue::from_str(host_hdr) { hdrs.insert(header::HOST, hv); }
        if let Some(tok) = &self.cfg.upstream_token && let Ok(hv) = HeaderValue::from_str(&format!("Bearer {tok}")) {
            hdrs.insert(header::AUTHORIZATION, hv);
        }

        let client_upgrade = wants_upgrade.then(|| hyper::upgrade::on(&mut req));
        let revoked_watch = revoked_rx.zip(auth_res.device_id).map(|(rx, id)| (id, rx));
        let resp_res = match &self.cfg.target {
            PanelTarget::Unix(sock) => match UnixStream::connect(sock).await {
                Ok(s) => self.forward_stream(TokioIo::new(s), req, wants_upgrade, client_upgrade, shutdown_rx, revoked_watch).await,
                Err(e) => Err(e.to_string()),
            },
            PanelTarget::Tcp(hp) => match TcpStream::connect(hp).await {
                Ok(s) => self.forward_stream(TokioIo::new(s), req, wants_upgrade, client_upgrade, shutdown_rx, revoked_watch).await,
                Err(e) => Err(e.to_string()),
            },
        };
        match resp_res {
            Ok(mut resp) => {
                resp.headers_mut().remove("x-frame-options");
                if trigger_seat_env && resp.status().is_success() { self.seat_env.schedule(); }
                resp
            }
            Err(err_msg) => {
                warn!(error = %err_msg, origin = %self.cfg.panel_origin, "agent-panel upstream error");
                if target_path.starts_with("/api/") {
                    json_resp(StatusCode::BAD_GATEWAY, json!({ "error": format!("Agent 面板后端不可达 ({}): {err_msg}", self.cfg.panel_origin) }), &[])
                } else {
                    html_resp(StatusCode::BAD_GATEWAY, format!("<!doctype html><meta charset=\"utf-8\"><body><h3>⚠ Agent 面板后端暂未就绪 ({})</h3><p>{}</p></body>", self.cfg.panel_origin, err_msg.replace('<', "&lt;")))
                }
            }
        }
    }

    async fn forward_stream<IO: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin + Send + 'static>(
        &self, io: TokioIo<IO>, req: Request<Incoming>, wants_upgrade: bool,
        client_upgrade: Option<hyper::upgrade::OnUpgrade>, shutdown_rx: watch::Receiver<bool>,
        revoked_watch: Option<(String, tokio::sync::broadcast::Receiver<String>)>,
    ) -> Result<Response<RespBody>, String> {
        let (mut sender, conn) = hyper::client::conn::http1::Builder::new().preserve_header_case(true).handshake(io).await.map_err(|e| e.to_string())?;
        let mut conn_shutdown = shutdown_rx.clone();
        tokio::spawn(async move {
            let conn = conn.with_upgrades();
            tokio::pin!(conn);
            tokio::select! {
                res = &mut conn => { if let Err(e) = res { debug!(error = %e, "panel http1 conn closed"); } }
                _ = conn_shutdown.changed() => {}
            }
        });
        let mut up_resp = sender.send_request(req).await.map_err(|e| e.to_string())?;
        if wants_upgrade && up_resp.status() == StatusCode::SWITCHING_PROTOCOLS {
            let up_upgrade = hyper::upgrade::on(&mut up_resp);
            if let Some(c_upgrade) = client_upgrade {
                let mut ws_shutdown = shutdown_rx.clone();
                tokio::spawn(async move {
                    let (Ok(c_up), Ok(u_up)) = tokio::join!(c_upgrade, up_upgrade) else { return };
                    let (mut c_io, mut u_io) = (TokioIo::new(c_up), TokioIo::new(u_up));
                    tokio::select! {
                        _ = tokio::io::copy_bidirectional(&mut c_io, &mut u_io) => {}
                        _ = ws_shutdown.changed() => {}
                        _ = async {
                            match revoked_watch {
                                Some((id, rx)) => crate::ws_gate::wait_device_revoked(rx, &id).await,
                                None => std::future::pending::<()>().await,
                            }
                        } => {}
                    }
                });
            }
        }
        Ok(up_resp.map(|b| b.boxed()))
    }
}
