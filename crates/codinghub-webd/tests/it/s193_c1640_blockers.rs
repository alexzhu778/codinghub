use std::collections::HashMap;
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use bytes::Bytes;
use codinghub_webd::auth::{AuthConfig, AuthEngine, sha256_hex};
use codinghub_webd::ovis_proxy::{OvisProxy, OvisProxyConfig};
use codinghub_webd::proxy::{AuthPanelMode, WebdConfig, WsOvisBundle, WsOvisMode, serve_with_limits, serve_with_ws_ovis};
use codinghub_webd::static_dist::StaticMode;
use codinghub_webd::ws_gate::{WsGate, WsGateConfig};
use http_body_util::{BodyExt, Full};
use hyper::body::Incoming;
use hyper::server::conn::http1;
use hyper::service::service_fn;
use hyper::{Method, Request, Response, StatusCode, header};
use hyper_util::rt::TokioIo;
use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::{TcpListener, TcpStream, UnixListener};
use tokio::sync::{Notify, watch};

async fn spawn_slow_probe_fake_ovis(probe_hit: Arc<Notify>, probe_release: Arc<Notify>, close_called: Arc<AtomicBool>) -> String {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap().to_string();
    tokio::spawn(async move {
        while let Ok((stream, _)) = listener.accept().await {
            let probe_hit = Arc::clone(&probe_hit);
            let probe_release = Arc::clone(&probe_release);
            let close_called = Arc::clone(&close_called);
            tokio::spawn(async move {
                let svc = service_fn(move |req: Request<Incoming>| {
                    let probe_hit = Arc::clone(&probe_hit);
                    let probe_release = Arc::clone(&probe_release);
                    let close_called = Arc::clone(&close_called);
                    async move {
                        let p = req.uri().path().to_string();
                        if p == "/api/devices" {
                            probe_hit.notify_one();
                            probe_release.notified().await;
                            return Ok::<_, hyper::Error>(
                                Response::builder()
                                    .status(StatusCode::UNAUTHORIZED)
                                    .body(Full::new(Bytes::from(r#"{"ok":false}"#)))
                                    .unwrap(),
                            );
                        }
                        if matches!(p.as_str(), "/api/pane/close" | "/api/tab/close" | "/api/workspace/close") {
                            close_called.store(true, Ordering::SeqCst);
                            return Ok(Response::builder()
                                .status(StatusCode::OK)
                                .header(header::CONTENT_TYPE, "application/json")
                                .body(Full::new(Bytes::from(r#"{"ok":true}"#)))
                                .unwrap());
                        }
                        if req.headers().contains_key(header::UPGRADE) {
                            let key = req.headers().get("sec-websocket-key").and_then(|v| v.to_str().ok()).unwrap_or("");
                            let accept = tokio_tungstenite::tungstenite::handshake::derive_accept_key(key.as_bytes());
                            tokio::spawn(async move { if let Ok(up) = hyper::upgrade::on(req).await { let mut b = [0u8; 64]; let _ = tokio::time::timeout(Duration::from_secs(2), TokioIo::new(up).read(&mut b)).await; } });
                            return Ok(Response::builder().status(StatusCode::SWITCHING_PROTOCOLS).header(header::UPGRADE, "websocket").header(header::CONNECTION, "Upgrade").header("sec-websocket-accept", accept).body(Full::new(Bytes::new())).unwrap());
                        }
                        Ok(Response::builder()
                            .status(StatusCode::OK)
                            .header(header::CONTENT_TYPE, "application/json")
                            .body(Full::new(Bytes::from(r#"{"snapshot":{"panes":[{"pane_id":"t-lead-a","tab_id":"tab-a","workspace_id":"w-a"}]}}"#)))
                            .unwrap())
                    }
                });
                let _ = http1::Builder::new().serve_connection(TokioIo::new(stream), svc).with_upgrades().await;
            });
        }
    });
    addr
}

async fn spawn_fake_core(sock: &Path) {
    let listener = UnixListener::bind(sock).unwrap();
    tokio::spawn(async move {
        while let Ok((stream, _)) = listener.accept().await {
            tokio::spawn(async move {
                let (r, mut w) = stream.into_split();
                let mut lines = BufReader::new(r).lines();
                if let Ok(Some(line)) = lines.next_line().await {
                    let req: Value = serde_json::from_str(&line).unwrap_or(Value::Null);
                    let id = req.get("id").cloned().unwrap_or(json!(1));
                    let m = req.get("method").and_then(Value::as_str).unwrap_or("");
                    let resp = match m {
                        "hc.list" => json!({ "v": 1, "id": id, "ok": true, "result": [{ "address": "t-lead-a", "terminal_id": "t-lead-a", "name": "leader" }] }),
                        "rotate.active" => json!({ "v": 1, "id": id, "ok": true, "result": { "active": [], "locks": [] } }),
                        _ => json!({ "v": 1, "id": id, "ok": true, "result": {} }),
                    };
                    let _ = w.write_all(format!("{resp}\n").as_bytes()).await;
                }
            });
        }
    });
}

#[tokio::test]
async fn c1640_b1_mobile_ws_revoked_during_probe_is_rejected() {
    let dir = tempfile::tempdir_in("/tmp").unwrap();
    let tok_m = "mobile-tok-b1";
    let tok_admin = "admin-tok-b1";
    let devices_file = dir.path().join("devices.json");
    std::fs::write(
        &devices_file,
        json!({
            "version": 1,
            "devices": [
                { "id": "dev-m", "role": "drive", "token_hash": sha256_hex(tok_m) },
                { "id": "dev-admin", "role": "drive", "token_hash": sha256_hex(tok_admin) }
            ],
            "revoked": []
        }).to_string(),
    ).unwrap();
    let ovis_devices = dir.path().join("ovis-devices.json");
    std::fs::write(&ovis_devices, r#"{"devices":[]}"#).unwrap();

    let probe_hit = Arc::new(Notify::new());
    let probe_release = Arc::new(Notify::new());
    let ovis_tcp = spawn_slow_probe_fake_ovis(Arc::clone(&probe_hit), Arc::clone(&probe_release), Arc::new(AtomicBool::new(false))).await;

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let mut env = HashMap::new();
    env.insert("CODINGHUB_AUTH_FILE".into(), dir.path().join("auth.json").display().to_string());
    env.insert("CODINGHUB_DEVICES_FILE".into(), devices_file.display().to_string());
    env.insert("OVIS_DEVICES_FILE".into(), ovis_devices.display().to_string());
    env.insert("CODINGHUB_PORTAL_AUTH_SCOPE".into(), "web".into());
    let auth = Arc::new(AuthEngine::new(AuthConfig::from_env(&env, addr.port(), format!("http://{addr}"), false)));
    let gate = WsGate::new(WsGateConfig { core_sock: dir.path().join("no-core.sock"), heartbeat_timeout: Duration::from_secs(5), report_throttle: Duration::from_millis(200) });
    let ovis = Arc::new(OvisProxy::new(OvisProxyConfig { ovisd_sock: dir.path().join("no-ovisd.sock"), ovis_tcp_addr: ovis_tcp, core_sock: dir.path().join("no-core.sock") }, Arc::clone(&gate)));
    let cfg = Arc::new(WebdConfig { upstream_sock: dir.path().join("u.sock"), web_dist_root: None, static_mode: StaticMode::Node, auth_panel_mode: AuthPanelMode::Rust, auth: Some(auth), panel: None, shutdown_grace: Duration::from_secs(1), test_peer_ip_override: None });
    let bundle = Arc::new(WsOvisBundle { mode: WsOvisMode::Rust, ws_gate: Some(gate), ovis_proxy: Some(ovis), ..Default::default() });
    let (tx, rx) = watch::channel(false);
    tokio::spawn(async move { let _ = serve_with_ws_ovis(listener, cfg, bundle, rx).await; });

    // Start mobile WS upgrade (pauses at /api/devices probe).
    let mut ws = TcpStream::connect(addr).await.unwrap();
    let req = format!(
        "GET /ws HTTP/1.1\r\nHost: {addr}\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\nSec-WebSocket-Version: 13\r\nX-Requested-With: sh.ovis.app\r\nCookie: ch_device={tok_m}\r\n\r\n"
    );
    ws.write_all(req.as_bytes()).await.unwrap();
    tokio::time::timeout(Duration::from_secs(2), probe_hit.notified()).await.expect("probe not hit");

    // Revoke dev-m inside the async probe window!
    let s2 = TcpStream::connect(addr).await.unwrap();
    let (mut sender, conn) = hyper::client::conn::http1::handshake(TokioIo::new(s2)).await.unwrap();
    tokio::spawn(async move { let _ = conn.await; });
    let rreq = Request::builder().method(Method::POST).uri("/_portal/api/auth/devices/revoke")
        .header(header::HOST, addr.to_string()).header(header::ORIGIN, format!("http://{addr}"))
        .header(header::COOKIE, format!("chw_device={tok_admin}")).header(header::CONTENT_TYPE, "application/json")
        .body(Full::new(Bytes::from(r#"{"id":"dev-m"}"#))).unwrap();
    assert_eq!(sender.send_request(rreq).await.unwrap().status(), StatusCode::OK);

    // Release probe and assert mobile WS is NOT upgraded to 101!
    probe_release.notify_one();
    let mut buf = [0u8; 512];
    let n = tokio::time::timeout(Duration::from_secs(2), ws.read(&mut buf)).await.unwrap().unwrap();
    let resp_head = String::from_utf8_lossy(&buf[..n]);
    assert!(resp_head.starts_with("HTTP/1.1 401 "), "mobile WS revoked mid-probe must return 401, got: {resp_head}");
    let _ = tx.send(true);
}

#[tokio::test]
async fn c1640_b2_login_body_content_length_precheck_and_timeout_frees_512_slots() {
    let dir = tempfile::tempdir_in("/tmp").unwrap();
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let mut env = HashMap::new();
    env.insert("CODINGHUB_AUTH_FILE".into(), dir.path().join("auth.json").display().to_string());
    env.insert("CODINGHUB_DEVICES_FILE".into(), dir.path().join("devices.json").display().to_string());
    env.insert("OVIS_DEVICES_FILE".into(), dir.path().join("ovis-devices.json").display().to_string());
    env.insert("CODINGHUB_PORTAL_AUTH_SCOPE".into(), "web".into());
    std::fs::write(dir.path().join("ovis-devices.json"), r#"{"devices":[]}"#).unwrap();

    let auth = Arc::new(AuthEngine::new(AuthConfig::from_env(&env, addr.port(), format!("http://{addr}"), false)));
    let cfg = Arc::new(WebdConfig { upstream_sock: dir.path().join("u.sock"), web_dist_root: None, static_mode: StaticMode::Node, auth_panel_mode: AuthPanelMode::Rust, auth: Some(auth), panel: None, shutdown_grace: Duration::from_secs(1), test_peer_ip_override: None });
    let bundle = Arc::new(WsOvisBundle { mode: WsOvisMode::Rust, ..Default::default() });
    let (tx, rx) = watch::channel(false);
    tokio::spawn(async move { let _ = serve_with_limits(listener, cfg, bundle, None, 512, 128, Duration::from_secs(15), rx).await; });

    // 1. Oversized Content-Length on unauthenticated login-password must be rejected immediately with 413.
    let mut big = TcpStream::connect(addr).await.unwrap();
    big.write_all(format!("POST /_portal/api/auth/login-password HTTP/1.1\r\nHost: {addr}\r\nOrigin: http://{addr}\r\nContent-Type: application/json\r\nContent-Length: 52428800\r\n\r\n").as_bytes()).await.unwrap();
    let mut bbuf = [0u8; 256];
    let bn = tokio::time::timeout(Duration::from_millis(500), big.read(&mut bbuf))
        .await.expect("oversized login Content-Length blocked waiting for body").unwrap();
    assert!(String::from_utf8_lossy(&bbuf[..bn]).starts_with("HTTP/1.1 413 "), "expected 413, got: {}", String::from_utf8_lossy(&bbuf[..bn]));

    // 2. 512 half-body login-password connections (1 byte sent) must time out (408) within ~10s and free slots for normal users.
    let mut conns = Vec::with_capacity(512);
    let half_req = format!("POST /_portal/api/auth/login-password HTTP/1.1\r\nHost: {addr}\r\nOrigin: http://{addr}\r\nContent-Type: application/json\r\nContent-Length: 100\r\n\r\n{{");
    for _ in 0..512 {
        let mut c = TcpStream::connect(addr).await.unwrap();
        let _ = c.write_all(half_req.as_bytes()).await;
        conns.push(c);
    }
    let mut sbuf = [0u8; 256];
    let sn = tokio::time::timeout(Duration::from_secs(12), conns[0].read(&mut sbuf))
        .await.expect("slow login-password body never timed out").unwrap();
    assert!(String::from_utf8_lossy(&sbuf[..sn]).starts_with("HTTP/1.1 408 "), "expected 408, got: {}", String::from_utf8_lossy(&sbuf[..sn]));
    tokio::time::sleep(Duration::from_millis(500)).await;
    drop(conns);
    let mut normal = TcpStream::connect(addr).await.unwrap();
    normal.write_all(format!("GET /_portal/api/auth/status HTTP/1.1\r\nHost: {addr}\r\nConnection: close\r\n\r\n").as_bytes()).await.unwrap();
    let mut nbuf = [0u8; 256];
    let nn = tokio::time::timeout(Duration::from_secs(2), normal.read(&mut nbuf)).await.expect("normal user starved").unwrap();
    assert!(String::from_utf8_lossy(&nbuf[..nn]).starts_with("HTTP/1.1 200 "), "expected 200 for normal user, got: {}", String::from_utf8_lossy(&nbuf[..nn]));
    let _ = tx.send(true);
}

#[tokio::test]
async fn c1640_b3_ovis_proxy_close_blocks_active_seat() {
    let dir = tempfile::tempdir_in("/tmp").unwrap();
    let proj_dir = dir.path().join("proj-a");
    std::fs::create_dir_all(proj_dir.join("ledger")).unwrap();
    std::fs::write(proj_dir.join("ledger/roster.md"), "| 名字 | 职位 | 引擎 | hc 终端 | 状态 |\n|---|---|---|---|---|\n| leader | leader | claude | t-lead-a | active |\n").unwrap();
    let ws_file = dir.path().join("workspaces.json");
    std::fs::write(&ws_file, json!({ "workspaces": [{ "id": "ws-a", "dir": proj_dir.display().to_string() }] }).to_string()).unwrap();
    let proj_file = dir.path().join("projects.json");
    std::fs::write(&proj_file, json!({ "projects": [] }).to_string()).unwrap();
    let core_sock = dir.path().join("core.sock");
    spawn_fake_core(&core_sock).await;

    let close_called = Arc::new(AtomicBool::new(false));
    let probe_release = Arc::new(Notify::new());
    let ovis_tcp = spawn_slow_probe_fake_ovis(Arc::new(Notify::new()), Arc::clone(&probe_release), Arc::clone(&close_called)).await;
    let pr = Arc::clone(&probe_release);
    tokio::spawn(async move { loop { pr.notify_waiters(); tokio::time::sleep(Duration::from_millis(5)).await; } });
    // Also spawn a unix socket for ovisd_sock pointing at the same mock? For EMBED=off desktop, use mobile header path against ovis_tcp:
    let tok = "tok-b3";
    let devices_file = dir.path().join("devices.json");
    std::fs::write(&devices_file, json!({ "version": 1, "devices": [{ "id": "d1", "role": "drive", "token_hash": sha256_hex(tok) }], "revoked": [] }).to_string()).unwrap();
    let ovis_devices = dir.path().join("ovis-devices.json");
    std::fs::write(&ovis_devices, r#"{"devices":[]}"#).unwrap();

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let mut env = HashMap::new();
    env.insert("CODINGHUB_AUTH_FILE".into(), dir.path().join("auth.json").display().to_string());
    env.insert("CODINGHUB_DEVICES_FILE".into(), devices_file.display().to_string());
    env.insert("OVIS_DEVICES_FILE".into(), ovis_devices.display().to_string());
    env.insert("CODINGHUB_WORKSPACES_FILE".into(), ws_file.display().to_string());
    env.insert("CODINGHUB_PROJECTS_FILE".into(), proj_file.display().to_string());
    env.insert("CODINGHUB_PORTAL_AUTH_SCOPE".into(), "web".into());
    let auth = Arc::new(AuthEngine::new(AuthConfig::from_env(&env, addr.port(), format!("http://{addr}"), false)));
    let gate = WsGate::new(WsGateConfig { core_sock: core_sock.clone(), heartbeat_timeout: Duration::from_secs(5), report_throttle: Duration::from_millis(200) });
    let ovis = Arc::new(OvisProxy::new(OvisProxyConfig { ovisd_sock: dir.path().join("no-ovisd.sock"), ovis_tcp_addr: ovis_tcp, core_sock }, Arc::clone(&gate)));
    ovis.set_env(env);
    let cfg = Arc::new(WebdConfig { upstream_sock: dir.path().join("u.sock"), web_dist_root: None, static_mode: StaticMode::Node, auth_panel_mode: AuthPanelMode::Rust, auth: Some(auth), panel: None, shutdown_grace: Duration::from_secs(1), test_peer_ip_override: None });
    let bundle = Arc::new(WsOvisBundle { mode: WsOvisMode::Rust, ws_gate: Some(gate), ovis_proxy: Some(ovis), ..Default::default() });
    let (tx, rx) = watch::channel(false);
    tokio::spawn(async move { let _ = serve_with_ws_ovis(listener, cfg, bundle, rx).await; });

    // Send mobile-header POST /api/pane/close without confirm_active_seat (should be 409, NOT 200!).
    let s = TcpStream::connect(addr).await.unwrap();
    let (mut sender, conn) = hyper::client::conn::http1::handshake(TokioIo::new(s)).await.unwrap();
    tokio::spawn(async move { let _ = conn.await; });
    let req = Request::builder().method(Method::POST).uri("/api/pane/close")
        .header(header::HOST, addr.to_string()).header(header::ORIGIN, format!("http://{addr}"))
        .header(header::COOKIE, format!("ch_device={tok}"))
        .header("x-requested-with", "sh.ovis.app")
        .header(header::CONTENT_TYPE, "application/json")
        .body(Full::new(Bytes::from(r#"{"pane_id":"t-lead-a"}"#))).unwrap();
    let resp = sender.send_request(req).await.unwrap();
    let st = resp.status();
    let body = resp.into_body().collect().await.unwrap().to_bytes();
    assert_eq!(st, StatusCode::CONFLICT, "ovis_proxy mobile close bypassed guard: {st} {}", String::from_utf8_lossy(&body));
    assert!(!close_called.load(Ordering::SeqCst), "upstream close must not have been called");
    let _ = tx.send(true);
}

#[tokio::test]
async fn c1660_b4_mobile_close_auth_size_watch_and_ws_role() {
    use codinghub_ovisd::EmbeddedOvisdOptions;
    use codinghub_webd::embedded::{EmbeddedServices, EmbeddedStartOptions};
    use futures_util::{SinkExt, StreamExt};
    use tokio_tungstenite::tungstenite::{Message, client::IntoClientRequest};
    let dir = tempfile::tempdir_in("/tmp").unwrap();
    let (home, run_dir, proj_dir) = (dir.path().join("home"), dir.path().join("run"), dir.path().join("proj-b4"));
    for d in [&home, &run_dir, &proj_dir.join("ledger")] { std::fs::create_dir_all(d).unwrap(); }
    std::fs::write(proj_dir.join("ledger/roster.md"), "| 名字 | 职位 | 引擎 | hc 终端 | 状态 |\n|---|---|---|---|---|\n| leader | leader | claude | t-lead-a | active |\n").unwrap();
    let (ws_file, proj_file, core_sock) = (dir.path().join("workspaces.json"), dir.path().join("projects.json"), run_dir.join("core.sock"));
    std::fs::write(&ws_file, json!({ "workspaces": [{ "id": "ws-a", "dir": proj_dir.display().to_string() }] }).to_string()).unwrap();
    std::fs::write(&proj_file, r#"{"projects":[]}"#).unwrap();
    spawn_fake_core(&core_sock).await;
    let (close_called, probe_release) = (Arc::new(AtomicBool::new(false)), Arc::new(Notify::new()));
    let ovis_tcp = spawn_slow_probe_fake_ovis(Arc::new(Notify::new()), Arc::clone(&probe_release), Arc::clone(&close_called)).await;
    let pr = Arc::clone(&probe_release);
    tokio::spawn(async move { loop { pr.notify_waiters(); tokio::time::sleep(Duration::from_millis(5)).await; } });
    let (tok_drive, tok_watch, devices_file, ovis_devices) = ("tok-b4-drive", "tok-b4-watch", dir.path().join("devices.json"), dir.path().join("ovis-devices.json"));
    std::fs::write(&devices_file, json!({ "version": 1, "devices": [{ "id": "d-drive", "role": "drive", "token_hash": sha256_hex(tok_drive) }, { "id": "d-watch", "role": "watch", "token_hash": sha256_hex(tok_watch) }], "revoked": [] }).to_string()).unwrap();
    std::fs::write(&ovis_devices, r#"{"devices":[]}"#).unwrap();
    let mut base_env = HashMap::from([("HOME".into(), home.display().to_string()), ("XDG_RUNTIME_DIR".into(), run_dir.display().to_string()), ("CODINGHUB_AUTH_FILE".into(), dir.path().join("auth.json").display().to_string()), ("CODINGHUB_DEVICES_FILE".into(), devices_file.display().to_string()), ("OVIS_DEVICES_FILE".into(), ovis_devices.display().to_string()), ("CODINGHUB_WORKSPACES_FILE".into(), ws_file.display().to_string()), ("CODINGHUB_PROJECTS_FILE".into(), proj_file.display().to_string()), ("CODINGHUB_PORTAL_AUTH_SCOPE".into(), "web".into()), ("OVIS_URL".into(), format!("http://{ovis_tcp}"))]);
    for embed_on in [false, true] {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let auth = Arc::new(AuthEngine::new(AuthConfig::from_env(&base_env, addr.port(), format!("http://{addr}"), false)));
        let gate = WsGate::new(WsGateConfig { core_sock: core_sock.clone(), heartbeat_timeout: Duration::from_secs(5), report_throttle: Duration::from_millis(200) });
        let ovis = Arc::new(OvisProxy::new(OvisProxyConfig { ovisd_sock: run_dir.join("no-ovisd.sock"), ovis_tcp_addr: ovis_tcp.clone(), core_sock: core_sock.clone() }, Arc::clone(&gate)));
        ovis.set_env(base_env.clone());
        let (tx, rx) = watch::channel(false);
        let embedded = if embed_on {
            base_env.insert("CODINGHUB_AGENT_PANEL_SOCKET".into(), run_dir.join("p-b4.sock").display().to_string());
            Some(EmbeddedServices::start(EmbeddedStartOptions { env: base_env.clone(), core_sock: core_sock.clone(), panel_data_dir: Some(home.join(".agent-panel")), panel_user_home: Some(home.clone()), panel_uds_sock: run_dir.join("p-b4.sock"), panel_run_startup_tasks: false, seat_env_delay: Duration::from_millis(50), ovisd_opts: EmbeddedOvisdOptions { unix_socket: Some(run_dir.join("ovisd-b4.sock")), state_dir: Some(dir.path().join("ovisd-state")), ovis_seed_dir: Some(dir.path().join("ovis-seed-none")), herdr_socket: Some(run_dir.join("no-herdr.sock")), herdr_config_path: None } }, Arc::clone(&gate), Some(Arc::clone(&ovis)), rx.clone()).await.unwrap())
        } else { None };
        let cfg = Arc::new(WebdConfig { upstream_sock: dir.path().join("u.sock"), web_dist_root: None, static_mode: StaticMode::Node, auth_panel_mode: AuthPanelMode::Rust, auth: Some(auth), panel: None, shutdown_grace: Duration::from_secs(1), test_peer_ip_override: None });
        let bundle = Arc::new(WsOvisBundle { mode: WsOvisMode::Rust, ws_gate: Some(gate), ovis_proxy: Some(ovis), embedded: embedded.clone(), ..Default::default() });
        tokio::spawn(async move { let _ = serve_with_ws_ovis(listener, cfg, bundle, rx).await; });
        let post = |path: &'static str, hdr: &'static str, tok: Option<&'static str>, body: &'static str| async move {
            let (mut sender, conn) = hyper::client::conn::http1::handshake(TokioIo::new(TcpStream::connect(addr).await.unwrap())).await.unwrap();
            tokio::spawn(async move { let _ = conn.await; });
            let mut b = Request::builder().method(Method::POST).uri(path).header(header::HOST, addr.to_string()).header(header::CONTENT_TYPE, "application/json");
            let mut cookies = Vec::new();
            if hdr == "xrw" { b = b.header("x-requested-with", "sh.ovis.app"); } else { cookies.push("ch_native_app=1".to_string()); }
            if let Some(t) = tok { cookies.push(format!("ch_device={t}")); }
            if !cookies.is_empty() { b = b.header(header::COOKIE, cookies.join("; ")); }
            let resp = sender.send_request(b.body(Full::new(Bytes::from(body))).unwrap()).await.unwrap();
            (resp.status(), String::from_utf8_lossy(&resp.into_body().collect().await.unwrap().to_bytes()).into_owned())
        };
        for hdr in ["xrw", "cookie"] {
            for &(path, raw_b, ok_b) in &[("/api/pane/close", r#"{"pane_id":"t-lead-a"}"#, r#"{"pane_id":"t-lead-a","confirm_active_seat":true}"#), ("/api/tab/close", r#"{"tab_id":"tab-a"}"#, r#"{"tab_id":"tab-a","confirm_active_seat":true}"#), ("/api/workspace/close", r#"{"workspace_id":"w-a"}"#, r#"{"workspace_id":"w-a","confirm_active_seat":true}"#)] {
                let (st, txt) = post(path, hdr, None, raw_b).await;
                assert!(st == StatusCode::UNAUTHORIZED && !txt.contains("t-lead-a") && !txt.contains("leader"), "embed={embed_on} {hdr} {path} unauth: {st} {txt}");
                assert_eq!(post(path, hdr, Some(tok_watch), raw_b).await.0, StatusCode::FORBIDDEN, "embed={embed_on} {hdr} {path} watch");
                assert_eq!(post(path, hdr, Some(tok_drive), raw_b).await.0, StatusCode::CONFLICT, "embed={embed_on} {hdr} {path} drive");
                close_called.store(false, Ordering::SeqCst);
                assert!(post(path, hdr, Some(tok_drive), ok_b).await.0 == StatusCode::OK && close_called.load(Ordering::SeqCst), "embed={embed_on} {hdr} {path} confirm");
            }
            for (tok, exp) in [(None, "HTTP/1.1 401 "), (Some(tok_drive), "HTTP/1.1 413 ")] {
                let mut c = TcpStream::connect(addr).await.unwrap();
                let hl = match (hdr, tok) { ("xrw", None) => "X-Requested-With: sh.ovis.app\r\n".into(), ("xrw", Some(t)) => format!("X-Requested-With: sh.ovis.app\r\nCookie: ch_device={t}\r\n"), (_, None) => "Cookie: ch_native_app=1\r\n".into(), (_, Some(t)) => format!("Cookie: ch_native_app=1; ch_device={t}\r\n") };
                c.write_all(format!("POST /api/pane/close HTTP/1.1\r\nHost: {addr}\r\n{hl}Content-Type: application/json\r\nContent-Length: 52428800\r\n\r\n").as_bytes()).await.unwrap();
                let mut buf = [0u8; 256];
                let n = tokio::time::timeout(Duration::from_millis(500), c.read(&mut buf)).await.expect("oversized hung").unwrap();
                assert!(String::from_utf8_lossy(&buf[..n]).starts_with(exp), "embed={embed_on} {hdr} exp {exp} got {}", String::from_utf8_lossy(&buf[..n]));
            }
        }
        if !embed_on {
            let mut req = format!("ws://{addr}/ws?pane_id=t-lead-a").into_client_request().unwrap();
            req.headers_mut().insert("x-requested-with", "sh.ovis.app".parse().unwrap());
            req.headers_mut().insert(header::COOKIE, format!("ch_device={tok_watch}").parse().unwrap());
            let (mut ws, _) = tokio_tungstenite::connect_async(req).await.expect("mobile watch ws");
            ws.send(Message::Text(r#"{"type":"input","pane_id":"t-lead-a","data":"ls\n"}"#.into())).await.unwrap();
            let frame = tokio::time::timeout(Duration::from_secs(2), ws.next()).await.expect("watch ws reply").unwrap().unwrap();
            assert!(frame.to_text().unwrap_or("").contains("read_only"), "mobile watch ws: {frame:?}");
        }
        let _ = tx.send(true);
        if let Some(e) = embedded { e.shutdown(Duration::from_secs(1)).await; }
    }
}
