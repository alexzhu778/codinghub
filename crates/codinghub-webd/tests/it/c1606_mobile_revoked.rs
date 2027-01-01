use std::collections::HashMap;
use std::net::SocketAddr;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use bytes::Bytes;
use codinghub_webd::auth::{AuthConfig, AuthEngine, sha256_hex};
use codinghub_webd::ovis_proxy::{OvisProxy, OvisProxyConfig};
use codinghub_webd::pane_keys::PaneKeysHandler;
use codinghub_webd::proxy::{AuthPanelMode, WebdConfig, WsOvisBundle, WsOvisMode, serve_with_ws_ovis};
use codinghub_webd::static_dist::StaticMode;
use codinghub_webd::ws_gate::{WsGate, WsGateConfig};
use http_body_util::Full;
use hyper::body::Incoming;
use hyper::server::conn::http1;
use hyper::service::service_fn;
use hyper::{Method, Request, Response, StatusCode, header};
use hyper_util::rt::TokioIo;
use serde_json::json;
use tokio::net::TcpListener;
use tokio::sync::watch;

async fn spawn_fake_ovis(hits: Arc<AtomicUsize>, ovis_tok: &'static str) -> String {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap().to_string();
    tokio::spawn(async move {
        while let Ok((stream, _)) = listener.accept().await {
            let hits = Arc::clone(&hits);
            tokio::spawn(async move {
                let svc = service_fn(move |req: Request<Incoming>| {
                    let hits = Arc::clone(&hits);
                    async move {
                        let path = req.uri().path().to_string();
                        if path == "/api/devices" {
                            // Report Ovis auth enforced for verify_mobile_ovis_auth_enforced.
                            let body = json!({"ok":true,"authRequired":true}).to_string();
                            return Ok::<_, hyper::Error>(
                                Response::builder()
                                    .status(StatusCode::UNAUTHORIZED)
                                    .header(header::CONTENT_TYPE, "application/json")
                                    .body(Full::new(Bytes::from(body)))
                                    .unwrap(),
                            );
                        }
                        hits.fetch_add(1, Ordering::SeqCst);
                        let is_ws = req.headers().get(header::UPGRADE).is_some();
                        let auth_hdr = req.headers().get(header::AUTHORIZATION).and_then(|v| v.to_str().ok()).unwrap_or("");
                        let _ = (auth_hdr, ovis_tok);
                        if is_ws {
                            return Ok(Response::builder()
                                .status(StatusCode::SWITCHING_PROTOCOLS)
                                .header(header::UPGRADE, "websocket")
                                .header(header::CONNECTION, "Upgrade")
                                .body(Full::new(Bytes::new()))
                                .unwrap());
                        }
                        Ok(Response::builder()
                            .status(StatusCode::OK)
                            .header(header::CONTENT_TYPE, "application/json")
                            .body(Full::new(Bytes::from(r#"{"ok":true}"#)))
                            .unwrap())
                    }
                });
                let _ = http1::Builder::new().serve_connection(TokioIo::new(stream), svc).await;
            });
        }
    });
    addr
}

async fn send_raw(addr: SocketAddr, uri: &str, headers: &[(&str, &str)]) -> StatusCode {
    let stream = tokio::net::TcpStream::connect(addr).await.unwrap();
    let (mut sender, conn) = hyper::client::conn::http1::handshake(TokioIo::new(stream)).await.unwrap();
    tokio::spawn(async move { let _ = conn.await; });
    let mut b = Request::builder().method(Method::GET).uri(uri).header(header::HOST, addr.to_string());
    for (k, v) in headers {
        b = b.header(*k, *v);
    }
    sender.send_request(b.body(Full::new(Bytes::new())).unwrap()).await.unwrap().status()
}

#[tokio::test]
async fn c1606_mobile_blocks_revoked_devices_by_id_and_hash_for_http_and_ws() {
    let dir = tempfile::tempdir_in("/tmp").unwrap();
    let rev_hash_tok = "revoked-by-hash-tok";
    let rev_id_tok = "revoked-by-id-tok";
    let active_tok = "active-mobile-tok";
    let ovis_env_tok = "ovis-master-env-tok";

    let devices_file = dir.path().join("devices.json");
    std::fs::write(
        &devices_file,
        json!({
            "version": 1,
            "devices": [
                {"id": "dev-active", "role": "drive", "token_hash": sha256_hex(active_tok)}
            ],
            "revoked": [
                {"id": "dev-rev-hash", "token_hash": sha256_hex(rev_hash_tok)},
                {"id": "dev-rev-id"}
            ]
        })
        .to_string(),
    )
    .unwrap();
    let ovis_devices_file = dir.path().join("ovis-devices.json");
    std::fs::write(
        &ovis_devices_file,
        json!({
            "devices": [
                {"id": "dev-rev-id", "role": "drive", "token_hash": sha256_hex(rev_id_tok)},
                {"id": "dev-active", "role": "drive", "token_hash": sha256_hex(active_tok)}
            ]
        })
        .to_string(),
    )
    .unwrap();
    let ovis_env = dir.path().join("ovis.env");
    std::fs::write(&ovis_env, format!("OVIS_TOKEN={ovis_env_tok}\n")).unwrap();

    let hits = Arc::new(AtomicUsize::new(0));
    let ovis_tcp = spawn_fake_ovis(Arc::clone(&hits), ovis_env_tok).await;

    let mut env = HashMap::new();
    env.insert("CODINGHUB_AUTH_FILE".into(), dir.path().join("auth.json").display().to_string());
    env.insert("CODINGHUB_DEVICES_FILE".into(), devices_file.display().to_string());
    env.insert("OVIS_DEVICES_FILE".into(), ovis_devices_file.display().to_string());
    env.insert("CODINGHUB_OVIS_ENV_FILE".into(), ovis_env.display().to_string());
    env.insert("CODINGHUB_PORTAL_AUTH_SCOPE".into(), "web".into());

    let core_sock = dir.path().join("no-core.sock");
    let ovisd_sock = dir.path().join("no-ovisd.sock");
    let auth = Arc::new(AuthEngine::new(AuthConfig::from_env(&env, 0, format!("http://{ovis_tcp}"), false)));
    let gate = WsGate::new(WsGateConfig { core_sock: core_sock.clone(), heartbeat_timeout: Duration::from_secs(5), report_throttle: Duration::from_millis(200) });
    let (_shutdown_tx, shutdown_rx) = watch::channel(false);
    let ovis = Arc::new(OvisProxy::new(OvisProxyConfig { ovisd_sock, ovis_tcp_addr: ovis_tcp, core_sock: core_sock.clone() }, Arc::clone(&gate)));
    let pk = Arc::new(PaneKeysHandler::new(core_sock, Arc::clone(&gate)));
    let cfg = Arc::new(WebdConfig {
        upstream_sock: dir.path().join("no-node.sock"), web_dist_root: None, static_mode: StaticMode::Node, auth_panel_mode: AuthPanelMode::Rust,
        auth: Some(auth), panel: None, shutdown_grace: Duration::from_secs(1), test_peer_ip_override: None,
    });
    let bundle = Arc::new(WsOvisBundle { mode: WsOvisMode::Rust, ws_gate: Some(Arc::clone(&gate)), ovis_proxy: Some(ovis), pane_keys: Some(pk), ..Default::default() });
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move { let _ = serve_with_ws_ovis(listener, cfg, bundle, shutdown_rx).await; });

    let mobile_hdrs: [(&str, &str); 2] = [
        ("x-requested-with", "sh.ovis.app"),
        ("cookie", "ch_native_app=1"),
    ];

    // 1. Revoked by token_hash AND revoked by legacy Ovis id -> 401 with 0 upstream hits.
    for (label, tok) in [("rev-hash", rev_hash_tok), ("rev-id", rev_id_tok)] {
        for (hk, hv) in mobile_hdrs {
            let bearer = format!("Bearer {tok}");
            let st_api = send_raw(addr, "/api/session", &[(hk, hv), ("authorization", &bearer)]).await;
            assert_eq!(st_api, StatusCode::UNAUTHORIZED, "{label} {hk} /api/session");
            let st_ws = send_raw(addr, "/ws", &[(hk, hv), ("authorization", &bearer), ("upgrade", "websocket"), ("connection", "Upgrade")]).await;
            assert_eq!(st_ws, StatusCode::UNAUTHORIZED, "{label} {hk} /ws");
        }
    }
    assert_eq!(hits.load(Ordering::SeqCst), 0, "revoked mobile devices must NEVER hit :7317");

    // 2. Active (non-revoked) mobile device & OVIS_TOKEN -> still allowed (200 / 101).
    for (label, tok) in [("active", active_tok), ("ovis-token", ovis_env_tok)] {
        let bearer = format!("Bearer {tok}");
        let st_api = send_raw(addr, "/api/session", &[("x-requested-with", "sh.ovis.app"), ("authorization", &bearer)]).await;
        assert_eq!(st_api, StatusCode::OK, "{label} /api/session should pass through");
        let st_ws = send_raw(addr, "/ws", &[("x-requested-with", "sh.ovis.app"), ("authorization", &bearer), ("upgrade", "websocket"), ("connection", "Upgrade")]).await;
        assert_eq!(st_ws, StatusCode::SWITCHING_PROTOCOLS, "{label} /ws should pass through");
    }
    assert_eq!(hits.load(Ordering::SeqCst), 4, "valid mobile requests must reach :7317");
}

#[tokio::test]
async fn c1607_unauth_mobile_agy_bypass_blocked_and_route_scan() {
    use codinghub_webd::pane_keys::detect_pane_engine;
    // Literal pane_id containing "agy" must NEVER spoof engine detection when hc.get is absent.
    assert_eq!(detect_pane_engine(None, "agy-fake-pane"), None);
    // Exact-match on real hc.get shape: result.terminal.status.app / labels["agent_panel.agent"].
    assert_eq!(detect_pane_engine(Some(&json!({"fromCache": false, "terminal": {"status": {"app": "claude-code"}}})), "agy-fake-pane").as_deref(), Some("claude"));
    assert_eq!(detect_pane_engine(Some(&json!({"fromCache": false, "terminal": {"status": {"app": "antigravity"}}})), "t1").as_deref(), Some("agy"));
    assert_eq!(detect_pane_engine(Some(&json!({"fromCache": false, "terminal": {"labels": {"agent_panel.agent": "agy"}}})), "t2").as_deref(), Some("agy"));
    // Substring traps ("api", "pipeline", name/title) must NEVER match "pi" or any engine!
    assert_eq!(detect_pane_engine(Some(&json!({"fromCache": false, "terminal": {"name": "agy-leader", "status": {"app": "pipeline"}}})), "pi-fake"), None);
    assert_eq!(detect_pane_engine(Some(&json!({"fromCache": false, "terminal": {"name": "claude", "status": {"app": "api"}}})), "t3"), None);

    let dir = tempfile::tempdir_in("/tmp").unwrap();
    let ovisd_sock = dir.path().join("ovisd.sock");
    let ovisd_hits = Arc::new(AtomicUsize::new(0));
    let ovisd_listener = tokio::net::UnixListener::bind(&ovisd_sock).unwrap();
    let ovisd_hits_bg = Arc::clone(&ovisd_hits);
    tokio::spawn(async move {
        while let Ok((stream, _)) = ovisd_listener.accept().await {
            let h = Arc::clone(&ovisd_hits_bg);
            tokio::spawn(async move {
                let svc = service_fn(move |_req: Request<Incoming>| {
                    h.fetch_add(1, Ordering::SeqCst);
                    async {
                        Ok::<_, hyper::Error>(
                            Response::builder()
                                .status(StatusCode::OK)
                                .header(header::CONTENT_TYPE, "application/json")
                                .body(Full::new(Bytes::from(r#"{"leaked":true}"#)))
                                .unwrap(),
                        )
                    }
                });
                let _ = http1::Builder::new().serve_connection(TokioIo::new(stream), svc).await;
            });
        }
    });

    // Fake :7317 enforces auth and returns 401 for unauthenticated requests.
    let ovis_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let ovis_tcp = ovis_listener.local_addr().unwrap().to_string();
    tokio::spawn(async move {
        while let Ok((stream, _)) = ovis_listener.accept().await {
            tokio::spawn(async move {
                let svc = service_fn(move |_req: Request<Incoming>| async {
                    Ok::<_, hyper::Error>(
                        Response::builder()
                            .status(StatusCode::UNAUTHORIZED)
                            .header(header::CONTENT_TYPE, "application/json")
                            .body(Full::new(Bytes::from(r#"{"error":"unauthorized"}"#)))
                            .unwrap(),
                    )
                });
                let _ = http1::Builder::new().serve_connection(TokioIo::new(stream), svc).await;
            });
        }
    });

    let devices_file = dir.path().join("devices.json");
    std::fs::write(&devices_file, json!({"version":1,"devices":[],"revoked":[]}).to_string()).unwrap();
    let ovis_devices_file = dir.path().join("ovis-devices.json");
    std::fs::write(&ovis_devices_file, json!({"devices":[],"gate_closed_at":"2026-01-01T00:00:00Z"}).to_string()).unwrap();
    let mut env = HashMap::new();
    env.insert("CODINGHUB_AUTH_FILE".into(), dir.path().join("auth.json").display().to_string());
    env.insert("CODINGHUB_DEVICES_FILE".into(), devices_file.display().to_string());
    env.insert("OVIS_DEVICES_FILE".into(), ovis_devices_file.display().to_string());
    env.insert("CODINGHUB_PORTAL_AUTH_SCOPE".into(), "web".into());

    let core_sock = dir.path().join("no-core.sock");
    let auth = Arc::new(AuthEngine::new(AuthConfig::from_env(&env, 0, format!("http://{ovis_tcp}"), false)));
    let gate = WsGate::new(WsGateConfig { core_sock: core_sock.clone(), heartbeat_timeout: Duration::from_secs(5), report_throttle: Duration::from_millis(200) });
    let (_shutdown_tx, shutdown_rx) = watch::channel(false);
    let ovis = Arc::new(OvisProxy::new(OvisProxyConfig { ovisd_sock, ovis_tcp_addr: ovis_tcp, core_sock: core_sock.clone() }, Arc::clone(&gate)));
    let pk = Arc::new(PaneKeysHandler::new(core_sock, Arc::clone(&gate)));
    let cfg = Arc::new(WebdConfig {
        upstream_sock: dir.path().join("no-node.sock"), web_dist_root: None, static_mode: StaticMode::Node, auth_panel_mode: AuthPanelMode::Rust,
        auth: Some(auth), panel: None, shutdown_grace: Duration::from_secs(1), test_peer_ip_override: None,
    });
    let bundle = Arc::new(WsOvisBundle { mode: WsOvisMode::Rust, ws_gate: Some(Arc::clone(&gate)), ovis_proxy: Some(ovis), pane_keys: Some(pk), ..Default::default() });
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move { let _ = serve_with_ws_ovis(listener, cfg, bundle, shutdown_rx).await; });

    let mobile_hdrs: [(&str, &str); 2] = [
        ("x-requested-with", "sh.ovis.app"),
        ("cookie", "ch_native_app=1"),
    ];
    let paths = [
        "/api/pane/conversation",
        "/api/pane/conversation/tool-output",
        "/api/pane/conversation/search",
        "/api/pane/summary",
        "/api/pane/conversation/summaries",
    ];
    let queries = [
        "pane=agy&pane_id=t1",
        "pane_id=t1&pane=agy",
        "pane_id=t1&pane_id=t2",
        "id=t1",
        "paneId=t1",
        "PANE_ID=t1",
        "pane%5Fid=t1",
    ];
    for p in paths {
        for q in queries {
            for (hk, hv) in mobile_hdrs {
                let st = send_raw(addr, &format!("{p}?{q}"), &[(hk, hv)]).await;
                assert_ne!(st, StatusCode::OK, "unauth mobile bypass on {p}?{q} ({hk})");
                assert!(matches!(st, StatusCode::UNAUTHORIZED | StatusCode::FORBIDDEN | StatusCode::NOT_FOUND), "unexpected {st} on {p}?{q}");
            }
        }
    }
    assert_eq!(ovisd_hits.load(Ordering::SeqCst), 0, "unauth mobile MUST NOT reach ovisd.sock");

    // Full unauthenticated route scan across browser + 2 mobile headers.
    // Explicit public allowlist (status 200 allowed without login):
    // - `/api/health`: portal browser health probe returns minimal `{auth:{authenticated:false}}` (no sensitive data).
    let public_allowlist = ["/api/health"];
    let protected_routes = [
        "/api/pane/conversation?pane_id=t1",
        "/api/pane/conversation/tool-output?pane_id=t1",
        "/api/pane/conversation/search?pane_id=t1&q=x",
        "/api/pane/summary?pane_id=t1",
        "/api/pane/conversation/summaries?pane_id=t1",
        "/api/pane/input",
        "/api/sessions",
        "/api/devices",
        "/_portal/api/pane/keys",
        "/_portal/api/sessions/preview",
        "/api/health",
    ];
    let clients: [Option<(&str, &str)>; 3] = [
        None,
        Some(("x-requested-with", "sh.ovis.app")),
        Some(("cookie", "ch_native_app=1")),
    ];
    for route in protected_routes {
        let base_path = route.split('?').next().unwrap();
        for cli in clients {
            let hdrs: Vec<(&str, &str)> = cli.into_iter().collect();
            let st = send_raw(addr, route, &hdrs).await;
            if public_allowlist.contains(&base_path) && cli.is_none() {
                assert_eq!(st, StatusCode::OK, "public browser health should be 200");
            } else {
                assert!(
                    matches!(st, StatusCode::UNAUTHORIZED | StatusCode::FORBIDDEN | StatusCode::NOT_FOUND | StatusCode::METHOD_NOT_ALLOWED),
                    "unauth route {route} ({cli:?}) returned {st}"
                );
            }
        }
    }
    assert_eq!(ovisd_hits.load(Ordering::SeqCst), 0, "unauth route scan MUST NOT reach ovisd.sock");
}
