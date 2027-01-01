use bytes::Bytes;
use codinghub_webd::auth::{AuthConfig, AuthEngine, sha256_hex};
use codinghub_webd::panel_proxy::{PanelProxy, PanelProxyConfig, PanelTarget};
use codinghub_webd::proxy::{AuthPanelMode, WebdConfig, serve};
use codinghub_webd::static_dist::StaticMode;
use futures_util::{SinkExt, StreamExt};
use http::{Method, Request, Response, StatusCode, header};
use http_body_util::{BodyExt, Full, combinators::BoxBody};
use hyper::body::Incoming;
use hyper::server::conn::http1 as server_http1;
use hyper::service::service_fn;
use hyper_util::rt::TokioIo;
use serde_json::{Value, json};
use std::collections::HashMap;
use std::convert::Infallible;
use std::net::SocketAddr;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::{TcpListener, TcpStream, UnixListener};
use tokio::sync::watch;
use tokio_tungstenite::tungstenite::{Message, client::IntoClientRequest};

type TestBody = BoxBody<Bytes, Infallible>;
fn full_body(data: impl Into<Bytes>) -> TestBody { Full::new(data.into()).boxed() }

struct Harness {
    addr: SocketAddr,
    auth_file: PathBuf,
    devices_file: PathBuf,
    _dir: tempfile::TempDir,
    shutdown_tx: watch::Sender<bool>,
    handle: tokio::task::JoinHandle<std::io::Result<()>>,
}

impl Harness {
    async fn start(mode: AuthPanelMode, env_extra: HashMap<String, String>, panel_sock: Option<PathBuf>, core_sock: Option<PathBuf>, node_sock: Option<PathBuf>, max_body: Option<usize>) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let (auth_file, devices_file) = (dir.path().join("auth.json"), dir.path().join("devices.json"));
        let mut env = HashMap::from([
            ("HOME".into(), dir.path().to_string_lossy().into_owned()),
            ("CODINGHUB_AUTH_FILE".into(), auth_file.to_string_lossy().into_owned()),
            ("CODINGHUB_DEVICES_FILE".into(), devices_file.to_string_lossy().into_owned()),
            ("OVIS_DEVICES_FILE".into(), dir.path().join("ovis-devices.json").to_string_lossy().into_owned()),
            ("OVIS_ENV_FILE".into(), dir.path().join("ovis-env").to_string_lossy().into_owned()),
            ("OVIS_URL".into(), "http://127.0.0.1:1".into()),
        ]);
        if let Some(mb) = max_body { env.insert("CODINGHUB_MAX_BODY_BYTES".into(), mb.to_string()); }
        env.extend(env_extra);
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let p_sock = panel_sock.unwrap_or_else(|| dir.path().join("panel.sock"));
        let panel_cfg = PanelProxyConfig {
            target: PanelTarget::Unix(p_sock.clone()), panel_origin: format!("unix://{}", p_sock.display()),
            upstream_token: Some("panel-secret-tok".into()), core_sock: core_sock.unwrap_or_else(|| dir.path().join("core.sock")),
            env: env.clone(), seat_env_delay: Duration::from_millis(80),
        };
        let auth_cfg = AuthConfig::from_env(&env, addr.port(), panel_cfg.panel_origin.clone(), false);
        let cfg = WebdConfig {
            upstream_sock: node_sock.unwrap_or_else(|| dir.path().join("node.sock")), web_dist_root: None, static_mode: StaticMode::Node,
            auth_panel_mode: mode, auth: Some(Arc::new(AuthEngine::new(auth_cfg))), panel: Some(Arc::new(PanelProxy::new(panel_cfg))),
            shutdown_grace: Duration::from_secs(2), test_peer_ip_override: None,
        };
        let (shutdown_tx, shutdown_rx) = watch::channel(false);
        let handle = tokio::spawn(serve(listener, Arc::new(cfg), shutdown_rx));
        Self { addr, auth_file, devices_file, _dir: dir, shutdown_tx, handle }
    }
    async fn stop(self) { let _ = self.shutdown_tx.send(true); let _ = tokio::time::timeout(Duration::from_secs(3), self.handle).await; }
}

async fn send_req(addr: SocketAddr, req: Request<Full<Bytes>>) -> (StatusCode, http::HeaderMap, Bytes) {
    let (mut sender, conn) = hyper::client::conn::http1::handshake(TokioIo::new(TcpStream::connect(addr).await.unwrap())).await.unwrap();
    tokio::spawn(async move { let _ = conn.await; });
    let resp = sender.send_request(req).await.unwrap();
    let (st, hdrs) = (resp.status(), resp.headers().clone());
    (st, hdrs, resp.into_body().collect().await.unwrap().to_bytes())
}

async fn api_json(addr: SocketAddr, method: Method, path: &str, cookie: Option<&str>, body: Option<Value>) -> (StatusCode, http::HeaderMap, Value) {
    let mut b = Request::builder().method(method).uri(path).header(header::HOST, addr.to_string()).header(header::ORIGIN, format!("http://{addr}"));
    if let Some(c) = cookie { b = b.header(header::COOKIE, c); }
    let bytes = if let Some(v) = body { b = b.header(header::CONTENT_TYPE, "application/json"); Bytes::from(v.to_string()) } else { Bytes::new() };
    let (st, hdrs, raw) = send_req(addr, b.body(Full::new(bytes)).unwrap()).await;
    (st, hdrs, serde_json::from_slice(&raw).unwrap_or(json!({ "_raw": String::from_utf8_lossy(&raw) })))
}

fn extract_cookie(hdrs: &http::HeaderMap, name: &str) -> Option<String> {
    hdrs.get_all(header::SET_COOKIE).iter().filter_map(|v| v.to_str().ok()).find_map(|s| {
        s.split(';').next()?.trim().strip_prefix(&format!("{name}=")).map(|v| format!("{name}={v}"))
    })
}

fn seed_device(devices_file: &Path, id: &str, role: &str, raw_token: &str, extra: Option<(&str, Value)>) {
    let mut obj = std::fs::read_to_string(devices_file).ok().and_then(|t| serde_json::from_str::<Value>(&t).ok())
        .unwrap_or_else(|| json!({ "version": 1, "devices": [], "revoked": [] }));
    if let Some((k, v)) = extra { obj.as_object_mut().unwrap().insert(k.into(), v); }
    obj["devices"].as_array_mut().unwrap().push(json!({
        "id": id, "label": id, "role": role, "token_hash": sha256_hex(raw_token),
        "created_at": "2026-01-01T00:00:00.000Z", "last_seen_at": "2026-01-01T00:00:00.000Z", "source": "codinghub"
    }));
    std::fs::write(devices_file, serde_json::to_string_pretty(&obj).unwrap()).unwrap();
}

#[tokio::test]
async fn portal_health_unauth_vs_auth_and_node_fallback() {
    let h = Harness::start(AuthPanelMode::Rust, HashMap::new(), None, None, None, None).await;
    let (st, _, v) = api_json(h.addr, Method::GET, "/_portal/health", None, None).await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(v["auth"]["authenticated"], json!(false));
    assert!(v.get("homeDir").is_none());

    seed_device(&h.devices_file, "d1", "drive", "tok-health-1", None);
    let (st, _, v) = api_json(h.addr, Method::GET, "/_portal/health", Some("ch_device=tok-health-1"), None).await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(v["auth"]["authenticated"], json!(true));
    assert!(v.get("homeDir").and_then(Value::as_str).is_some() && v.get("allowedRoots").and_then(Value::as_array).is_some());
    h.stop().await;

    let node_dir = tempfile::tempdir().unwrap();
    let node_sock = node_dir.path().join("node.sock");
    let listener = UnixListener::bind(&node_sock).unwrap();
    let seen = Arc::new(Mutex::new(Vec::<String>::new()));
    let seen_c = Arc::clone(&seen);
    let _srv = tokio::spawn(async move {
        while let Ok((s, _)) = listener.accept().await {
            let sc = Arc::clone(&seen_c);
            tokio::spawn(async move {
                let svc = service_fn(move |req: Request<Incoming>| {
                    let sc = Arc::clone(&sc);
                    async move {
                        sc.lock().unwrap().push(req.uri().path().to_string());
                        Ok::<_, Infallible>(Response::builder().status(200).body(full_body(r#"{"from":"node"}"#)).unwrap())
                    }
                });
                let _ = server_http1::Builder::new().serve_connection(TokioIo::new(s), svc).await;
            });
        }
    });
    let hn = Harness::start(AuthPanelMode::Node, HashMap::new(), None, None, Some(node_sock), None).await;
    let (st1, _, v1) = api_json(hn.addr, Method::GET, "/_portal/health", None, None).await;
    let (st2, _, v2) = api_json(hn.addr, Method::GET, "/_panel/api/v1/ping", None, None).await;
    assert_eq!((st1, &v1["from"], st2, &v2["from"]), (StatusCode::OK, &json!("node"), StatusCode::OK, &json!("node")));
    assert_eq!(seen.lock().unwrap().as_slice(), &["/_portal/health", "/_panel/api/v1/ping"]);
    hn.stop().await;
}

#[tokio::test]
async fn same_origin_content_type_and_body_limit_guards() {
    let h = Harness::start(AuthPanelMode::Rust, HashMap::new(), None, None, None, Some(64)).await;
    let cases = [
        ("/_portal/api/auth/logout", vec![("sec-fetch-site", "cross-site"), ("content-type", "application/json")], "{}".into(), StatusCode::FORBIDDEN, "invalid_origin"),
        ("/_portal/api/auth/logout", vec![("origin", "http://evil.example:9999"), ("content-type", "application/json")], "{}".into(), StatusCode::FORBIDDEN, "invalid_origin"),
        ("/_portal/api/auth/logout", vec![("cookie", "ch_device=abc"), ("content-type", "application/json")], "{}".into(), StatusCode::FORBIDDEN, "invalid_origin"),
        ("/_portal/api/auth/logout", vec![("sec-fetch-site", "same-origin"), ("content-type", "text/plain")], "{}".into(), StatusCode::UNSUPPORTED_MEDIA_TYPE, "unsupported_media_type"),
        ("/_portal/api/auth/login-password", vec![("sec-fetch-site", "same-origin"), ("content-type", "application/json")], format!(r#"{{"username":"admin","password":"{}"}}"#, "x".repeat(100)), StatusCode::PAYLOAD_TOO_LARGE, "payload_too_large"),
    ];
    for (path, hdrs, body, exp_st, exp_code) in cases {
        let mut b = Request::post(path).header(header::HOST, h.addr.to_string());
        for (k, v) in hdrs { b = b.header(k, v); }
        let (st, _, raw) = send_req(h.addr, b.body(Full::new(Bytes::from(body))).unwrap()).await;
        assert_eq!(st, exp_st, "case {exp_code}");
        assert_eq!(serde_json::from_slice::<Value>(&raw).unwrap()["code"], json!(exp_code));
    }
    h.stop().await;
}

#[tokio::test]
async fn bootstrap_first_device_concurrent_claim_guard_and_0600_perms() {
    let h = Harness::start(AuthPanelMode::Rust, HashMap::new(), None, None, None, None).await;
    let (st, hdrs, v) = api_json(h.addr, Method::POST, "/_portal/api/auth/login-password", None, Some(json!({ "username": "admin", "password": "111111" }))).await;
    assert_eq!((st, &v["step"]), (StatusCode::OK, &json!("bootstrap_change_password_required")));
    let pw_cookie = extract_cookie(&hdrs, "ch_pw_ok").unwrap();

    let (st_def, _, v_def) = api_json(h.addr, Method::POST, "/_portal/api/auth/bootstrap-complete", Some(&pw_cookie), Some(json!({ "newPassword": "111111" }))).await;
    assert_eq!((st_def, &v_def["code"]), (StatusCode::BAD_REQUEST, &json!("default_password_forbidden")));

    let (r1, r2) = tokio::join!(
        api_json(h.addr, Method::POST, "/_portal/api/auth/bootstrap-complete", Some(&pw_cookie), Some(json!({ "newPassword": "StrongPass#1", "label": "Mac1" }))),
        api_json(h.addr, Method::POST, "/_portal/api/auth/bootstrap-complete", Some(&pw_cookie), Some(json!({ "newPassword": "StrongPass#2", "label": "Mac2" }))),
    );
    let mut statuses = [r1.0, r2.0];
    statuses.sort();
    assert_eq!(statuses, [StatusCode::OK, StatusCode::UNAUTHORIZED]);
    let rejected = if r1.0 == StatusCode::UNAUTHORIZED { &r1.2 } else { &r2.2 };
    assert_eq!(rejected["code"], json!("password_step_required"));
    assert_eq!(std::fs::metadata(&h.auth_file).unwrap().permissions().mode() & 0o777, 0o600);
    assert_eq!(std::fs::metadata(&h.devices_file).unwrap().permissions().mode() & 0o777, 0o600);
    h.stop().await;
}

#[tokio::test]
async fn two_step_login_one_time_token_status_close_and_logout() {
    let h = Harness::start(AuthPanelMode::Rust, HashMap::new(), None, None, None, None).await;
    let (_, hdrs, _) = api_json(h.addr, Method::POST, "/_portal/api/auth/login-password", None, Some(json!({ "username": "admin", "password": "111111" }))).await;
    let pw1 = extract_cookie(&hdrs, "ch_pw_ok").unwrap();
    let (st, hdrs, _) = api_json(h.addr, Method::POST, "/_portal/api/auth/bootstrap-complete", Some(&pw1), Some(json!({ "newPassword": "NewPass!99", "label": "Dev1" }))).await;
    assert_eq!(st, StatusCode::OK);
    let dev1 = extract_cookie(&hdrs, "ch_device").unwrap();

    let (st, _, tok_v) = api_json(h.addr, Method::POST, "/_portal/api/auth/token/generate", Some(&dev1), Some(json!({}))).await;
    assert_eq!(st, StatusCode::OK);
    let token_str = tok_v["token"].as_str().unwrap().to_string();

    let (st, hdrs2, v2) = api_json(h.addr, Method::POST, "/_portal/api/auth/login-password", None, Some(json!({ "username": "admin", "password": "NewPass!99" }))).await;
    assert_eq!((st, &v2["step"], &v2["tokenWindowOpen"]), (StatusCode::OK, &json!("token_required"), &json!(true)));
    let pw2 = extract_cookie(&hdrs2, "ch_pw_ok").unwrap();

    let (st, hdrs_d2, v_d2) = api_json(h.addr, Method::POST, "/_portal/api/auth/verify-token", Some(&pw2), Some(json!({ "token": token_str.to_lowercase(), "label": "Dev2" }))).await;
    assert_eq!((st, &v_d2["whitelisted"]), (StatusCode::OK, &json!(true)));
    let dev2 = extract_cookie(&hdrs_d2, "ch_device").unwrap();

    // Second use of same one-time pairing token -> 403 token_closed
    let (st, _, v_again) = api_json(h.addr, Method::POST, "/_portal/api/auth/verify-token", Some(&pw2), Some(json!({ "token": token_str }))).await;
    assert_eq!((st, &v_again["code"]), (StatusCode::FORBIDDEN, &json!("token_closed")));

    let (st, _, st_v) = api_json(h.addr, Method::GET, "/_portal/api/auth/status", Some(&dev2), None).await;
    assert_eq!((st, &st_v["authenticated"], st_v["devices"].as_array().unwrap().len()), (StatusCode::OK, &json!(true), 2));
    assert!(st_v["devices"][0].get("token_hash").is_none());

    let _ = api_json(h.addr, Method::POST, "/_portal/api/auth/token/generate", Some(&dev1), Some(json!({}))).await;
    let (st, _, cl_v) = api_json(h.addr, Method::POST, "/_portal/api/auth/token/close", Some(&dev1), Some(json!({}))).await;
    assert_eq!((st, &cl_v["wasOpen"]), (StatusCode::OK, &json!(true)));

    let (st, lo_hdrs, lo_v) = api_json(h.addr, Method::POST, "/_portal/api/auth/logout", Some(&dev2), Some(json!({}))).await;
    assert_eq!((st, &lo_v["loggedOut"]), (StatusCode::OK, &json!(true)));
    assert!(lo_hdrs.get_all(header::SET_COOKIE).iter().any(|v| v.to_str().unwrap_or("").contains("ch_device=;")));
    h.stop().await;
}

#[tokio::test]
async fn rate_limits_for_login_verify_token_and_change_password() {
    let h = Harness::start(AuthPanelMode::Rust, HashMap::new(), None, None, None, None).await;
    let (_, hdrs, _) = api_json(h.addr, Method::POST, "/_portal/api/auth/login-password", None, Some(json!({ "username": "admin", "password": "111111" }))).await;
    let pw1 = extract_cookie(&hdrs, "ch_pw_ok").unwrap();
    let (_, hdrs, _) = api_json(h.addr, Method::POST, "/_portal/api/auth/bootstrap-complete", Some(&pw1), Some(json!({ "newPassword": "RealPass#1" }))).await;
    let dev_cookie = extract_cookie(&hdrs, "ch_device").unwrap();
    let (_, hdrs2, _) = api_json(h.addr, Method::POST, "/_portal/api/auth/login-password", None, Some(json!({ "username": "admin", "password": "RealPass#1" }))).await;
    let pw2 = extract_cookie(&hdrs2, "ch_pw_ok").unwrap();

    for _ in 0..5 { assert_eq!(api_json(h.addr, Method::POST, "/_portal/api/auth/verify-token", Some(&pw2), Some(json!({ "token": "AAAA-BBBB-CCCC-DDDD" }))).await.0, StatusCode::FORBIDDEN); }
    let (st, _, v) = api_json(h.addr, Method::POST, "/_portal/api/auth/verify-token", Some(&pw2), Some(json!({ "token": "AAAA-BBBB-CCCC-DDDD" }))).await;
    assert_eq!((st, &v["code"]), (StatusCode::TOO_MANY_REQUESTS, &json!("rate_limited")));

    for _ in 0..5 { assert_eq!(api_json(h.addr, Method::POST, "/_portal/api/auth/change-password", Some(&dev_cookie), Some(json!({ "currentPassword": "wrong", "newPassword": "NextPass#2" }))).await.0, StatusCode::UNAUTHORIZED); }
    let (st, _, v) = api_json(h.addr, Method::POST, "/_portal/api/auth/change-password", Some(&dev_cookie), Some(json!({ "currentPassword": "wrong", "newPassword": "NextPass#2" }))).await;
    assert_eq!((st, &v["code"]), (StatusCode::TOO_MANY_REQUESTS, &json!("rate_limited")));

    for i in 0..8 {
        let u = if i == 0 { "admin" } else { "wrong-user" };
        assert_eq!(api_json(h.addr, Method::POST, "/_portal/api/auth/login-password", None, Some(json!({ "username": u, "password": "wrong" }))).await.0, StatusCode::UNAUTHORIZED);
    }
    assert_eq!(api_json(h.addr, Method::POST, "/_portal/api/auth/login-password", None, Some(json!({ "username": "wrong-user", "password": "wrong" }))).await.0, StatusCode::TOO_MANY_REQUESTS);
    h.stop().await;
}

#[tokio::test]
async fn change_password_revoke_and_unknown_field_preservation() {
    let h = Harness::start(AuthPanelMode::Rust, HashMap::new(), None, None, None, None).await;
    let _ = api_json(h.addr, Method::GET, "/_portal/api/auth/status", None, None).await;
    let mut auth_v: Value = serde_json::from_str(&std::fs::read_to_string(&h.auth_file).unwrap()).unwrap();
    auth_v.as_object_mut().unwrap().insert("customAuthField".into(), json!("keep-auth-extra"));
    std::fs::write(&h.auth_file, serde_json::to_string_pretty(&auth_v).unwrap()).unwrap();
    seed_device(&h.devices_file, "dev-keep", "drive", "tok-keep", Some(("customDevicesField", json!({ "nested": 7 }))));
    seed_device(&h.devices_file, "dev-drop", "drive", "tok-drop", None);
    seed_device(&h.devices_file, "dev-rev", "drive", "tok-rev", None);

    let (st, _, rv) = api_json(h.addr, Method::POST, "/_portal/api/auth/devices/revoke", Some("ch_device=tok-keep"), Some(json!({ "id": "dev-rev" }))).await;
    assert_eq!((st, &rv["removed"]["id"]), (StatusCode::OK, &json!("dev-rev")));

    let (st, _, cv) = api_json(h.addr, Method::POST, "/_portal/api/auth/change-password", Some("ch_device=tok-keep"), Some(json!({ "currentPassword": "111111", "newPassword": "RotatedPass#8" }))).await;
    assert_eq!((st, &cv["revokedCount"]), (StatusCode::OK, &json!(1)));
    assert_eq!(api_json(h.addr, Method::GET, "/_portal/api/auth/status", Some("ch_device=tok-keep"), None).await.2["authenticated"], json!(true));
    assert_eq!(api_json(h.addr, Method::GET, "/_portal/api/auth/status", Some("ch_device=tok-drop"), None).await.2["authenticated"], json!(false));

    let auth_after: Value = serde_json::from_str(&std::fs::read_to_string(&h.auth_file).unwrap()).unwrap();
    let devs_after: Value = serde_json::from_str(&std::fs::read_to_string(&h.devices_file).unwrap()).unwrap();
    assert_eq!((&auth_after["customAuthField"], &devs_after["customDevicesField"]), (&json!("keep-auth-extra"), &json!({ "nested": 7 })));
    assert_eq!(std::fs::metadata(&h.auth_file).unwrap().permissions().mode() & 0o777, 0o600);
    assert_eq!(std::fs::metadata(&h.devices_file).unwrap().permissions().mode() & 0o777, 0o600);
    h.stop().await;
}

#[tokio::test]
async fn watch_role_blocked_on_auth_admin_and_panel_http_and_ws() {
    let h = Harness::start(AuthPanelMode::Rust, HashMap::new(), None, None, None, None).await;
    seed_device(&h.devices_file, "dev-watch", "watch", "tok-watch", None);
    for path in ["/_portal/api/auth/token/generate", "/_portal/api/auth/token/close", "/_portal/api/auth/devices/revoke"] {
        assert_eq!(api_json(h.addr, Method::POST, path, Some("ch_device=tok-watch"), Some(json!({ "id": "x" }))).await.0, StatusCode::FORBIDDEN);
    }
    let (st, _, v) = api_json(h.addr, Method::GET, "/_panel/api/v1/instances", Some("ch_device=tok-watch"), None).await;
    assert_eq!((st, &v["code"]), (StatusCode::FORBIDDEN, &json!("forbidden_watch")));
    let mut ws_req = format!("ws://{}/_panel/ws", h.addr).into_client_request().unwrap();
    ws_req.headers_mut().insert(header::COOKIE, "ch_device=tok-watch".parse().unwrap());
    ws_req.headers_mut().insert(header::ORIGIN, format!("http://{}", h.addr).parse().unwrap());
    assert!(tokio_tungstenite::connect_async(ws_req).await.unwrap_err().to_string().contains("403"));
    h.stop().await;
}

#[tokio::test]
async fn panel_proxy_redirect_http_ws_72kb_seat_409_and_async_seat_env() {
    let tmp = tempfile::tempdir().unwrap();
    let (panel_sock, core_sock, proj_dir) = (tmp.path().join("panel.sock"), tmp.path().join("core.sock"), tmp.path().join("demo-proj"));
    std::fs::create_dir_all(proj_dir.join("ledger")).unwrap();
    std::fs::write(proj_dir.join("ledger/roster.md"), "## 成员\n\n| 名字 | 职位 | 引擎 | hc终端 | 原生会话id | 主目录 | space | 状态 | 备注 |\n|---|---|---|---|---|---|---|---|---|\n| leader | leader | claude | term-seat-1 | — | /tmp | — | 🟢 | Lead |\n").unwrap();
    let ws_file = tmp.path().join("workspaces.json");
    std::fs::write(&ws_file, json!({ "workspaces": [{ "id": "ws-1", "dir": proj_dir.to_string_lossy() }] }).to_string()).unwrap();

    let core_listener = UnixListener::bind(&core_sock).unwrap();
    let seat_env_hits = Arc::new(Mutex::new(0usize));
    let seat_env_c = Arc::clone(&seat_env_hits);
    let _core_srv = tokio::spawn(async move {
        while let Ok((stream, _)) = core_listener.accept().await {
            let hits = Arc::clone(&seat_env_c);
            tokio::spawn(async move {
                let (r, mut w) = stream.into_split();
                let mut line = String::new();
                if BufReader::new(r).read_line(&mut line).await.unwrap_or(0) > 0 {
                    let req: Value = serde_json::from_str(&line).unwrap_or(json!({}));
                    let resp = match req.get("method").and_then(Value::as_str).unwrap_or("") {
                        "hc.list" => json!({ "v": 1, "id": 1, "ok": true, "result": { "terminals": [{ "id": "term-seat-1", "pane_id": "%99" }] } }),
                        "seat.env" => { *hits.lock().unwrap() += 1; json!({ "v": 1, "id": 1, "ok": true, "result": { "refreshed": true } }) }
                        _ => json!({ "v": 1, "id": 1, "ok": false }),
                    };
                    let _ = w.write_all(format!("{resp}\n").as_bytes()).await;
                }
            });
        }
    });

    let panel_listener = UnixListener::bind(&panel_sock).unwrap();
    let upstream_paths = Arc::new(Mutex::new(Vec::<String>::new()));
    let up_c = Arc::clone(&upstream_paths);
    let _panel_srv = tokio::spawn(async move {
        while let Ok((stream, _)) = panel_listener.accept().await {
            let up = Arc::clone(&up_c);
            tokio::spawn(async move {
                let svc = service_fn(move |mut req: Request<Incoming>| {
                    let up = Arc::clone(&up);
                    async move {
                        up.lock().unwrap().push(format!("{} {}", req.method(), req.uri()));
                        if req.uri().path() == "/ws" {
                            let accept = tokio_tungstenite::tungstenite::handshake::derive_accept_key(req.headers().get("sec-websocket-key").unwrap().as_bytes());
                            let on_up = hyper::upgrade::on(&mut req);
                            tokio::spawn(async move {
                                if let Ok(upgraded) = on_up.await {
                                    let mut ws = tokio_tungstenite::WebSocketStream::from_raw_socket(TokioIo::new(upgraded), tokio_tungstenite::tungstenite::protocol::Role::Server, None).await;
                                    while let Some(Ok(msg)) = ws.next().await { if msg.is_binary() || msg.is_text() { let _ = ws.send(msg).await; } }
                                }
                            });
                            return Ok::<_, Infallible>(Response::builder().status(StatusCode::SWITCHING_PROTOCOLS).header(header::UPGRADE, "websocket").header(header::CONNECTION, "Upgrade").header("sec-websocket-accept", accept).body(full_body(Bytes::new())).unwrap());
                        }
                        let body = json!({ "path": req.uri().path(), "auth": req.headers().get(header::AUTHORIZATION).and_then(|v| v.to_str().ok()).unwrap_or(""), "hasCookie": req.headers().contains_key(header::COOKIE) }).to_string();
                        Ok(Response::builder().status(200).header("x-frame-options", "DENY").header(header::CONTENT_TYPE, "application/json").body(full_body(body)).unwrap())
                    }
                });
                let _ = server_http1::Builder::new().serve_connection(TokioIo::new(stream), svc).with_upgrades().await;
            });
        }
    });

    let env = HashMap::from([("CODINGHUB_WORKSPACES_FILE".into(), ws_file.to_string_lossy().into_owned())]);
    let h = Harness::start(AuthPanelMode::Rust, env, Some(panel_sock), Some(core_sock), None, None).await;
    seed_device(&h.devices_file, "dev-drive", "drive", "tok-drive", None);

    let (st, hdrs, _) = api_json(h.addr, Method::GET, "/_panel", Some("ch_device=tok-drive"), None).await;
    assert_eq!((st, hdrs.get(header::LOCATION).unwrap().to_str().unwrap()), (StatusCode::FOUND, "/_panel/"));

    let (st, hdrs, v) = api_json(h.addr, Method::GET, "/_panel/api/v1/ping", Some("ch_device=tok-drive"), None).await;
    assert_eq!((st, &v["path"], &v["auth"], &v["hasCookie"]), (StatusCode::OK, &json!("/api/v1/ping"), &json!("Bearer panel-secret-tok"), &json!(false)));
    assert!(hdrs.get("x-frame-options").is_none());

    let (st_k, _, vk) = api_json(h.addr, Method::POST, "/_panel/api/v1/instances/term-seat-1/kill", Some("ch_device=tok-drive"), Some(json!({}))).await;
    assert_eq!((st_k, &vk["code"], &vk["workspaceId"]), (StatusCode::CONFLICT, &json!("seat_active"), &json!("ws-1")));
    let (st_d, _, vd) = api_json(h.addr, Method::DELETE, "/_panel/api/v1/instances/%2599", Some("ch_device=tok-drive"), None).await;
    assert_eq!((st_d, &vd["code"]), (StatusCode::CONFLICT, &json!("seat_active")));
    assert!(!upstream_paths.lock().unwrap().iter().any(|p| p.contains("term-seat-1") || p.contains("%99") || p.contains("%2599")));
    assert_eq!(api_json(h.addr, Method::DELETE, "/_panel/api/v1/instances/free-term", Some("ch_device=tok-drive"), None).await.0, StatusCode::OK);

    let mut ws_req = format!("ws://{}/_panel/ws", h.addr).into_client_request().unwrap();
    ws_req.headers_mut().insert(header::COOKIE, "ch_device=tok-drive".parse().unwrap());
    ws_req.headers_mut().insert(header::ORIGIN, format!("http://{}", h.addr).parse().unwrap());
    let (mut ws, _) = tokio_tungstenite::connect_async(ws_req).await.unwrap();
    let payload = vec![0x5Au8; 72 * 1024];
    ws.send(Message::Binary(payload.clone().into())).await.unwrap();
    assert_eq!(ws.next().await.unwrap().unwrap().into_data().as_ref(), payload.as_slice());
    let _ = ws.close(None).await;

    assert_eq!(api_json(h.addr, Method::POST, "/_panel/api/v1/instances/resume", Some("ch_device=tok-drive"), Some(json!({}))).await.0, StatusCode::OK);
    assert_eq!(api_json(h.addr, Method::POST, "/_panel/api/v1/instances/abc/restart", Some("ch_device=tok-drive"), Some(json!({}))).await.0, StatusCode::OK);
    tokio::time::sleep(Duration::from_millis(250)).await;
    assert_eq!(*seat_env_hits.lock().unwrap(), 1);
    h.stop().await;
}
