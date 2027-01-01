use bytes::Bytes;
use codinghub_ovisd::EmbeddedOvisdOptions;
use codinghub_webd::auth::{AuthConfig, AuthEngine, sha256_hex};
use codinghub_webd::core_forwards::CoreForwards;
use codinghub_webd::embedded::{EmbedMode, EmbeddedServices, EmbeddedStartOptions, dispatch_approval_hook_args};
use codinghub_webd::ovis_proxy::{OvisProxy, OvisProxyConfig};
use codinghub_webd::panel_proxy::{PanelProxy, PanelProxyConfig};
use codinghub_webd::proxy::{AuthPanelMode, PortalAuthAdapter, RouteMode, S189190Bundle, WebdConfig, WsOvisBundle, WsOvisMode, serve_with_all};
use codinghub_webd::static_dist::StaticMode;
use codinghub_webd::ws_gate::{WsGate, WsGateConfig};
use http::{Method, Request, StatusCode, header};
use http_body_util::{BodyExt, Full};
use hyper_util::rt::TokioIo;
use serde_json::{Value, json};
use std::collections::HashMap;
use std::net::{IpAddr, SocketAddr};
use std::os::unix::fs::{FileTypeExt, PermissionsExt, symlink};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::{TcpListener, TcpStream, UnixListener, UnixStream};
use tokio::sync::watch;
use tokio_tungstenite::tungstenite::client::IntoClientRequest;

struct EmbedHarness {
    addr: SocketAddr, home: PathBuf, panel_sock: PathBuf, devices_file: PathBuf,
    embedded: Arc<EmbeddedServices>, shutdown_tx: watch::Sender<bool>,
    server_task: tokio::task::JoinHandle<std::io::Result<()>>, _dir: tempfile::TempDir,
}

impl EmbedHarness {
    async fn start(peer_ip_override: Option<IpAddr>, core_sock: Option<PathBuf>) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let (home, run_dir) = (dir.path().join("home"), dir.path().join("run"));
        std::fs::create_dir_all(&home).unwrap();
        std::fs::create_dir_all(&run_dir).unwrap();
        let (auth_file, devices_file) = (dir.path().join("auth.json"), dir.path().join("devices.json"));
        let panel_sock = run_dir.join("codinghub-agent-panel.sock");
        let core_sock = core_sock.unwrap_or_else(|| run_dir.join("core.sock"));
        let env = HashMap::from([
            ("HOME".into(), home.to_string_lossy().into_owned()),
            ("XDG_RUNTIME_DIR".into(), run_dir.to_string_lossy().into_owned()),
            ("CODINGHUB_AUTH_FILE".into(), auth_file.to_string_lossy().into_owned()),
            ("CODINGHUB_DEVICES_FILE".into(), devices_file.to_string_lossy().into_owned()),
            ("OVIS_DEVICES_FILE".into(), dir.path().join("ovis-devices.json").to_string_lossy().into_owned()),
            ("OVIS_ENV_FILE".into(), dir.path().join("ovis-env").to_string_lossy().into_owned()),
            ("OVIS_URL".into(), "http://127.0.0.1:1".into()),
        ]);
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let (shutdown_tx, shutdown_rx) = watch::channel(false);
        let gate = WsGate::new(WsGateConfig::new(core_sock.clone()));
        let ovis_proxy = Arc::new(OvisProxy::new(OvisProxyConfig::from_env(&env, core_sock.clone()), Arc::clone(&gate)));
        let emb_opts = EmbeddedStartOptions {
            env: env.clone(), core_sock: core_sock.clone(), panel_data_dir: Some(home.join(".agent-panel")),
            panel_user_home: Some(home.clone()), panel_uds_sock: panel_sock.clone(),
            panel_run_startup_tasks: false, seat_env_delay: Duration::from_millis(50),
            ovisd_opts: EmbeddedOvisdOptions {
                unix_socket: Some(run_dir.join("ovisd.sock")), state_dir: Some(dir.path().join("ovisd-state")),
                ovis_seed_dir: Some(dir.path().join("ovis-seed-missing")),
                herdr_socket: Some(run_dir.join("herdr-missing.sock")), herdr_config_path: None,
            },
        };
        let embedded = EmbeddedServices::start(emb_opts, Arc::clone(&gate), Some(Arc::clone(&ovis_proxy)), shutdown_rx.clone()).await.unwrap();
        let panel_cfg = PanelProxyConfig::from_env(&env, core_sock.clone());
        let auth_cfg = AuthConfig::from_env(&env, addr.port(), panel_cfg.panel_origin.clone(), false);
        let auth_engine = Arc::new(AuthEngine::new(auth_cfg));
        let p_state = Arc::new(codinghub_portal::PortalState {
            auth: Arc::new(PortalAuthAdapter(Arc::clone(&auth_engine))),
            rpc: Arc::new(codinghub_portal::UdsCoreRpcClient { socket_override: Some(core_sock.clone()) }),
            env: env.iter().map(|(k, v)| (k.clone(), v.clone())).collect(),
        });
        let s189_190 = Arc::new(S189190Bundle {
            workspaces_mode: RouteMode::Rust, core_thin_mode: RouteMode::Rust,
            portal_router: Some(codinghub_portal::router(p_state)),
            core_forwards: Some(Arc::new(CoreForwards::new(core_sock, Arc::clone(&auth_engine), addr.port(), auth_engine.cfg.max_body_bytes))),
        });
        let cfg = Arc::new(WebdConfig {
            upstream_sock: run_dir.join("node.sock"), web_dist_root: None, static_mode: StaticMode::Node,
            auth_panel_mode: AuthPanelMode::Rust, auth: Some(auth_engine),
            panel: Some(Arc::new(PanelProxy::new(panel_cfg))), shutdown_grace: Duration::from_millis(1200),
            test_peer_ip_override: peer_ip_override,
        });
        let ws_ovis = Arc::new(WsOvisBundle {
            mode: WsOvisMode::Rust, ws_gate: Some(gate), ovis_proxy: Some(ovis_proxy),
            home_dir: Some(home.clone()), embedded: Some(Arc::clone(&embedded)), ..Default::default()
        });
        let server_task = tokio::spawn(serve_with_all(listener, cfg, ws_ovis, Some(s189_190), shutdown_rx));
        Self { addr, home, panel_sock, devices_file, embedded, shutdown_tx, server_task, _dir: dir }
    }
    async fn stop(self) {
        let _ = self.shutdown_tx.send(true);
        let _ = tokio::time::timeout(Duration::from_secs(3), self.server_task).await;
        self.embedded.shutdown(Duration::from_secs(1)).await;
    }
}

fn seed_device(devices_file: &Path, id: &str, role: &str, raw_token: &str) {
    let mut obj = std::fs::read_to_string(devices_file).ok().and_then(|t| serde_json::from_str::<Value>(&t).ok())
        .unwrap_or_else(|| json!({ "version": 1, "devices": [], "revoked": [] }));
    obj["devices"].as_array_mut().unwrap().push(json!({
        "id": id, "label": id, "role": role, "token_hash": sha256_hex(raw_token),
        "created_at": "2026-01-01T00:00:00.000Z", "last_seen_at": "2026-01-01T00:00:00.000Z", "source": "codinghub"
    }));
    std::fs::write(devices_file, serde_json::to_string_pretty(&obj).unwrap()).unwrap();
}

async fn api_json(addr: SocketAddr, method: Method, path: &str, cookie: Option<&str>, body: Option<Value>) -> (StatusCode, Value) {
    let mut b = Request::builder().method(method).uri(path)
        .header(header::HOST, addr.to_string()).header(header::ORIGIN, format!("http://{addr}"));
    if let Some(c) = cookie { b = b.header(header::COOKIE, c); }
    let bytes = if let Some(v) = body { b = b.header(header::CONTENT_TYPE, "application/json"); Bytes::from(v.to_string()) } else { Bytes::new() };
    let (mut sender, conn) = hyper::client::conn::http1::handshake(TokioIo::new(TcpStream::connect(addr).await.unwrap())).await.unwrap();
    tokio::spawn(async move { let _ = conn.await; });
    let resp = sender.send_request(b.body(Full::new(bytes)).unwrap()).await.unwrap();
    let st = resp.status();
    let raw = resp.into_body().collect().await.unwrap().to_bytes();
    (st, serde_json::from_slice(&raw).unwrap_or(json!({ "_raw": String::from_utf8_lossy(&raw) })))
}

async fn spawn_mock_core_active_seat(sock_path: PathBuf, active_term: String) {
    let listener = UnixListener::bind(&sock_path).unwrap();
    tokio::spawn(async move {
        while let Ok((stream, _)) = listener.accept().await {
            let term = active_term.clone();
            tokio::spawn(async move {
                let (r, mut w) = stream.into_split();
                let mut line = String::new();
                if BufReader::new(r).read_line(&mut line).await.unwrap_or(0) == 0 { return; }
                let req: Value = serde_json::from_str(line.trim()).unwrap_or(json!({}));
                let id = req.get("id").cloned().unwrap_or(json!(1));
                let resp = match req.get("method").and_then(Value::as_str).unwrap_or("") {
                    "hc.list" => json!({ "v": 1, "id": id, "ok": true, "result": { "terminals": [{ "id": term, "pane_id": "%99" }] } }),
                    "seat.env" => json!({ "v": 1, "id": id, "ok": true, "result": { "refreshed": true } }),
                    _ => json!({ "v": 1, "id": id, "ok": false }),
                };
                let _ = w.write_all(format!("{resp}\n").as_bytes()).await;
            });
        }
    });
}

#[tokio::test]
async fn t1_t2_t3_panel_auth_watch_and_lan_ip_allowed() {
    assert_eq!((EmbedMode::from_env_str(None), EmbedMode::from_env_str(Some("off"))), (EmbedMode::On, EmbedMode::Off));
    let h = EmbedHarness::start(Some("192.168.1.50".parse().unwrap()), None).await;
    seed_device(&h.devices_file, "d-drive", "drive", "tok-drive-1");
    seed_device(&h.devices_file, "d-watch", "watch", "tok-watch-1");

    // 1. Unauth -> 401; 2. watch -> 403; 3. LAN IP auth -> 200; embedded ovisd /api/health -> 200
    let (st, v) = api_json(h.addr, Method::GET, "/_panel/api/v1/profiles", None, None).await;
    assert_eq!((st, &v["code"]), (StatusCode::UNAUTHORIZED, &json!("unauthorized")));
    let (st, v) = api_json(h.addr, Method::GET, "/_panel/api/v1/profiles", Some("ch_device=tok-watch-1"), None).await;
    assert_eq!((st, &v["code"]), (StatusCode::FORBIDDEN, &json!("forbidden_watch")));
    let (st, v) = api_json(h.addr, Method::GET, "/_panel/api/v1/system/engines", Some("ch_device=tok-drive-1"), None).await;
    assert_eq!(st, StatusCode::OK, "LAN /_panel 200: {v}");
    let (st, v) = api_json(h.addr, Method::GET, "/api/health", Some("ch_device=tok-drive-1"), None).await;
    assert_eq!((st, &v["auth"]["authenticated"]), (StatusCode::OK, &json!(true)));
    h.stop().await;
}

#[tokio::test]
async fn t4_t6_active_seat_409_and_uds_0600() {
    let tmp = tempfile::tempdir().unwrap();
    let core_sock = tmp.path().join("core.sock");
    spawn_mock_core_active_seat(core_sock.clone(), "term-active-1".into()).await;
    let h = EmbedHarness::start(None, Some(core_sock)).await;
    seed_device(&h.devices_file, "d1", "drive", "tok-d1");

    let proj_dir = tmp.path().join("demo-proj");
    std::fs::create_dir_all(proj_dir.join("ledger")).unwrap();
    std::fs::write(proj_dir.join("ledger/roster.md"), "## 成员\n\n| 名字 | 职位 | 引擎 | hc终端 | 原生会话id | 主目录 | space | 状态 | 备注 |\n|---|---|---|---|---|---|---|---|---|\n| leader | leader | claude | term-active-1 | — | /tmp | — | 🟢 | Lead |\n").unwrap();
    let cfg_dir = h.home.join(".config/codinghub");
    std::fs::create_dir_all(&cfg_dir).unwrap();
    std::fs::write(cfg_dir.join("workspaces.json"), json!({ "workspaces": [{ "id": "ws-1", "dir": proj_dir.to_string_lossy() }] }).to_string()).unwrap();

    // 4. Active seat DELETE -> 409 seat_active
    let (st, v) = api_json(h.addr, Method::DELETE, "/_panel/api/v1/instances/term-active-1", Some("ch_device=tok-d1"), None).await;
    assert_eq!((st, &v["code"]), (StatusCode::CONFLICT, &json!("seat_active")));

    // 6. Internal UDS 0600 + no-cookie health
    let meta = std::fs::symlink_metadata(&h.panel_sock).unwrap();
    assert!(meta.file_type().is_socket() && (meta.permissions().mode() & 0o777) == 0o600);
    let (mut sender, conn) = hyper::client::conn::http1::handshake(TokioIo::new(UnixStream::connect(&h.panel_sock).await.unwrap())).await.unwrap();
    tokio::spawn(async move { let _ = conn.await; });
    let req = Request::builder().method(Method::GET).uri("/api/v1/health").header(header::HOST, "localhost").body(Full::new(Bytes::new())).unwrap();
    assert_eq!(sender.send_request(req).await.unwrap().status(), StatusCode::OK);
    let panel_sock = h.panel_sock.clone();
    h.stop().await;
    assert!(!panel_sock.exists());
}

#[tokio::test]
async fn t5_credential_denylist_direct_symlink_and_normal_dir() {
    let h = EmbedHarness::start(None, None).await;
    seed_device(&h.devices_file, "d1", "drive", "tok-d1");
    let cookie = Some("ch_device=tok-d1");
    let normal_dir = h.home.join("my-project");
    std::fs::create_dir_all(&normal_dir).unwrap();
    let normal_file = normal_dir.join("hello.txt");
    std::fs::write(&normal_file, "ok").unwrap();
    for rel in [".agent-panel", ".config/codinghub/web", ".config/codinghub/plugins", ".claude", ".codex", ".gemini"] {
        std::fs::create_dir_all(h.home.join(rel)).unwrap();
    }
    let sym = normal_dir.join("sneaky-link");
    symlink(h.home.join(".agent-panel"), &sym).unwrap();

    for target in [h.home.join(".agent-panel"), h.home.join(".config/codinghub/web"), h.home.join(".claude"), sym.clone(), normal_dir.join("../.codex")] {
        let enc = target.to_string_lossy().replace('/', "%2F");
        for ep in ["/_init/api/browse?path=", "/api/fs/stat?path=", "/api/fs/text?path=", "/api/workspace/directories?path="] {
            let (st, v) = api_json(h.addr, Method::GET, &format!("{ep}{enc}"), cookie, None).await;
            assert_eq!((st, &v["code"]), (StatusCode::FORBIDDEN, &json!("forbidden_path")), "case {ep}{target:?}");
        }
    }
    let (st, v) = api_json(h.addr, Method::POST, "/_init/api/save", cookie, Some(json!({ "dir": sym.to_string_lossy() }))).await;
    assert_eq!((st, &v["code"]), (StatusCode::FORBIDDEN, &json!("forbidden_path")));

    let enc_file = normal_file.to_string_lossy().replace('/', "%2F");
    assert_eq!(api_json(h.addr, Method::GET, &format!("/api/fs/stat?path={enc_file}"), cookie, None).await.0, StatusCode::OK);
    let enc_dir = normal_dir.to_string_lossy().replace('/', "%2F");
    assert_eq!(api_json(h.addr, Method::GET, &format!("/api/workspace/directories?path={enc_dir}"), cookie, None).await.0, StatusCode::OK);
    h.stop().await;
}

#[tokio::test]
async fn t7_t8_t9_approval_hook_sigterm_3s_and_single_process_tree() {
    // 7. approval-hook dispatch (direct + codinghub-ovisd symlink)
    assert_eq!(dispatch_approval_hook_args(&["codinghub-webd".into(), "approval-hook".into(), "--help".into()]), Some(0));
    assert_eq!(dispatch_approval_hook_args(&["codinghub-ovisd".into(), "approval-hook".into(), "--help".into()]), Some(0));
    let bin = PathBuf::from(env!("CARGO_BIN_EXE_codinghub-webd"));
    let tmp = tempfile::tempdir().unwrap();
    let sym_bin = tmp.path().join("codinghub-ovisd");
    symlink(&bin, &sym_bin).unwrap();
    for exe in [&bin, &sym_bin] { assert!(Command::new(exe).args(["approval-hook", "--help"]).output().unwrap().status.success()); }

    // 8 & 9. Single process tree + active WS SIGTERM <= 3s (exit 0 + socket removed)
    let (home, run_dir) = (tmp.path().join("home"), tmp.path().join("run"));
    std::fs::create_dir_all(&home).unwrap();
    std::fs::create_dir_all(&run_dir).unwrap();
    let devices_file = tmp.path().join("devices.json");
    seed_device(&devices_file, "d-ws", "drive", "tok-ws-1");
    let port = TcpListener::bind("127.0.0.1:0").await.unwrap().local_addr().unwrap().port();
    let panel_sock = run_dir.join("codinghub-agent-panel.sock");

    let mut child = Command::new(&bin)
        .env("HOME", &home).env("XDG_RUNTIME_DIR", &run_dir).env("CODINGHUB_TEST", "1")
        .env("CODINGHUB_WEBD_EMBED", "on").env("CODINGHUB_WEBD_HOST", "127.0.0.1").env("CODINGHUB_WEBD_PORT", port.to_string())
        .env("CODINGHUB_AUTH_FILE", tmp.path().join("auth.json")).env("CODINGHUB_DEVICES_FILE", &devices_file)
        .env("CODINGHUB_OVISD_STATE_DIR", tmp.path().join("ovisd-state")).env("CODINGHUB_OVIS_SEED_DIR", tmp.path().join("seed-missing"))
        .env("HERDR_CORE_SOCKET", run_dir.join("herdr-missing.sock"))
        .stdout(Stdio::null()).stderr(Stdio::null()).spawn().unwrap();
    let pid = child.id();

    let deadline = Instant::now() + Duration::from_secs(10);
    while Instant::now() < deadline && (!panel_sock.exists() || TcpStream::connect(("127.0.0.1", port)).await.is_err()) {
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert!(panel_sock.exists());

    let ps = Command::new("ps").args(["-eo", "pid=,ppid=,comm=,args="]).output().unwrap();
    for line in String::from_utf8_lossy(&ps.stdout).lines() {
        let parts: Vec<&str> = line.split_whitespace().collect();
        if parts.len() >= 3 && parts[1] == pid.to_string() {
            let lower = line.to_ascii_lowercase();
            assert!(!lower.contains("agent-panel") && !lower.contains("codinghub-ovisd"), "forbidden child: {line}");
        }
    }

    let mut ws_req = format!("ws://127.0.0.1:{port}/ws").into_client_request().unwrap();
    ws_req.headers_mut().insert(header::COOKIE, "ch_device=tok-ws-1".parse().unwrap());
    ws_req.headers_mut().insert(header::ORIGIN, format!("http://127.0.0.1:{port}").parse().unwrap());
    let (_ws_stream, _) = tokio_tungstenite::connect_async(ws_req).await.expect("ws connect");

    let t0 = Instant::now();
    let _ = Command::new("kill").args(["-TERM", &pid.to_string()]).status();
    let status = loop {
        if let Some(st) = child.try_wait().unwrap() { break st; }
        if t0.elapsed() > Duration::from_secs(4) { let _ = child.kill(); panic!("shutdown > 3s"); }
        tokio::time::sleep(Duration::from_millis(25)).await;
    };
    assert!(status.success() && t0.elapsed() <= Duration::from_secs(3) && !panel_sock.exists());
}

#[tokio::test]
async fn t10_c1585_unified_denylist_encoded_keys_189_190_and_ovis_paths() {
    let h = EmbedHarness::start(None, None).await;
    seed_device(&h.devices_file, "d1", "drive", "tok-d1");
    let cookie = Some("ch_device=tok-d1");
    let normal_dir = h.home.join("ok-proj");
    std::fs::create_dir_all(&normal_dir).unwrap();
    for rel in [".agent-panel", ".config/codinghub/web", ".claude", ".codex", ".gemini"] {
        std::fs::create_dir_all(h.home.join(rel)).unwrap();
    }
    let cred_claude = h.home.join(".claude").to_string_lossy().into_owned();
    let cred_codex = h.home.join(".codex").to_string_lossy().into_owned();
    let cred_panel = h.home.join(".agent-panel").to_string_lossy().into_owned();
    let ok_s = normal_dir.to_string_lossy().into_owned();

    // 1. Stage 189 POST /_init/api/save body must be blocked BEFORE 189 router
    let (st, v) = api_json(h.addr, Method::POST, "/_init/api/save", cookie, Some(json!({ "dir": cred_panel }))).await;
    assert_eq!((st, &v["code"]), (StatusCode::FORBIDDEN, &json!("forbidden_path")), "189 save: {v}");

    // 2. Encoded query key (%70ath, %64ir) + duplicate query keys
    let enc_ok = ok_s.replace('/', "%2F");
    let enc_cl = cred_claude.replace('/', "%2F");
    let enc_cx = cred_codex.replace('/', "%2F");
    for uri in [
        format!("/_init/api/browse?%70ath={enc_cl}"),
        format!("/api/fs/stat?%70ath={enc_cl}"),
        format!("/_init/api/browse?path={enc_ok}&path={enc_cl}"),
        format!("/_init/api/project?%64ir={enc_cx}"),
    ] {
        let (st, v) = api_json(h.addr, Method::GET, &uri, cookie, None).await;
        assert_eq!((st, &v["code"]), (StatusCode::FORBIDDEN, &json!("forbidden_path")), "query {uri}: {v}");
    }

    // 3. Stage 189 POST /_portal/api/workspaces & /preflight (dir, parent, parent+folderName)
    for (ep, body) in [
        ("/_portal/api/workspaces", json!({ "dir": cred_claude })),
        ("/_portal/api/workspaces", json!({ "parent": cred_panel, "folderName": "sub" })),
        ("/_portal/api/workspaces", json!({ "parent": h.home.to_string_lossy(), "folderName": ".agent-panel" })),
        ("/_portal/api/workspaces/preflight", json!({ "dir": cred_codex })),
        ("/_portal/api/workspaces/preflight", json!({ "parent": h.home.join(".config/codinghub").to_string_lossy(), "folderName": "web" })),
    ] {
        let (st, v) = api_json(h.addr, Method::POST, ep, cookie, Some(body)).await;
        assert_eq!((st, &v["code"]), (StatusCode::FORBIDDEN, &json!("forbidden_path")), "{ep}: {v}");
    }

    // 4. Newly audited ovisd + Stage 190 endpoints
    for uri in [
        format!("/api/workspace/diff/files?directory={enc_cl}"),
        format!("/api/workspace/pr?directory={enc_cl}"),
        format!("/_init/api/schedules?dir={enc_cl}"),
        format!("/api/subcli/worktrees?dir={enc_cl}"),
    ] {
        let (st, v) = api_json(h.addr, Method::GET, &uri, cookie, None).await;
        assert_eq!((st, &v["code"]), (StatusCode::FORBIDDEN, &json!("forbidden_path")), "get {uri}: {v}");
    }
    for (ep, body) in [
        ("/api/workspace/create", json!({ "cwd": cred_claude })),
        ("/api/workspace/pr/merge", json!({ "directory": cred_claude, "number": 1, "head_oid": "a", "method": "merge" })),
        ("/api/worktree/remove-checked", json!({ "workspace_id": "w", "expected_checkout": cred_claude })),
        ("/_init/api/rotate/trigger", json!({ "dir": cred_claude, "role": "leader", "mode": "auto" })),
        ("/api/subcli/gc", json!({ "dir": cred_claude })),
    ] {
        let (st, v) = api_json(h.addr, Method::POST, ep, cookie, Some(body)).await;
        assert_eq!((st, &v["code"]), (StatusCode::FORBIDDEN, &json!("forbidden_path")), "post {ep}: {v}");
    }
    h.stop().await;
}

#[tokio::test]
async fn t11_c1596_browse_revoked_and_cred_files() {
    let h = EmbedHarness::start(None, None).await;
    seed_device(&h.devices_file, "d-drv", "drive", "tok-drv");
    seed_device(&h.devices_file, "d-wat", "watch", "tok-wat");
    let normal = h.home.join("ok-proj");
    std::fs::create_dir_all(&normal).unwrap();
    let enc_norm = normal.to_string_lossy().replace('/', "%2F");

    // B1: watch blocked on /_init/api/browse (403 forbidden_watch), drive allowed (200)
    let (st_w, vw) = api_json(h.addr, Method::GET, &format!("/_init/api/browse?path={enc_norm}"), Some("ch_device=tok-wat"), None).await;
    assert_eq!((st_w, &vw["code"]), (StatusCode::FORBIDDEN, &json!("forbidden_watch")), "watch browse: {vw}");
    let (st_d, _) = api_json(h.addr, Method::GET, &format!("/_init/api/browse?path={enc_norm}"), Some("ch_device=tok-drv"), None).await;
    assert_eq!(st_d, StatusCode::OK);

    // B2: revoked legacy Ovis token with X-Requested-With: sh.ovis.app -> 401, non-revoked -> 200
    let ovis_devs = h._dir.path().join("ovis-devices.json");
    std::fs::write(&ovis_devs, json!({ "devices": [
        { "id": "ov-rev-id", "role": "drive", "token_hash": sha256_hex("ov-tok-rev-id") },
        { "id": "ov-rev-h", "role": "drive", "token_hash": sha256_hex("ov-tok-rev-h") },
        { "id": "ov-ok", "role": "drive", "token_hash": sha256_hex("ov-tok-ok") },
    ] }).to_string()).unwrap();
    let mut djson: Value = serde_json::from_str(&std::fs::read_to_string(&h.devices_file).unwrap()).unwrap();
    djson["revoked"] = json!([{ "id": "ov-rev-id" }, { "token_hash": sha256_hex("ov-tok-rev-h") }]);
    std::fs::write(&h.devices_file, djson.to_string()).unwrap();
    for (tok, expect) in [("ov-tok-rev-id", StatusCode::UNAUTHORIZED), ("ov-tok-rev-h", StatusCode::UNAUTHORIZED), ("ov-tok-ok", StatusCode::OK)] {
        let req = Request::builder().method(Method::GET).uri(format!("/_init/api/browse?path={enc_norm}"))
            .header(header::HOST, h.addr.to_string()).header("x-requested-with", "sh.ovis.app")
            .header(header::AUTHORIZATION, format!("Device {tok}")).body(Full::new(Bytes::new())).unwrap();
        let (mut s, c) = hyper::client::conn::http1::handshake(TokioIo::new(TcpStream::connect(h.addr).await.unwrap())).await.unwrap();
        tokio::spawn(async move { let _ = c.await; });
        assert_eq!(s.send_request(req).await.unwrap().status(), expect, "ovis tok={tok}");
    }

    // B5: default & resolved credential files -> 403 forbidden_path, sibling normal file -> 200
    let cfg_ch = h.home.join(".config/codinghub");
    let cfg_ov = h.home.join(".config/ovis");
    std::fs::create_dir_all(&cfg_ch).unwrap();
    std::fs::create_dir_all(&cfg_ov).unwrap();
    for p in [cfg_ch.join("auth.json"), cfg_ch.join("devices.json"), cfg_ov.join("devices.json"), cfg_ov.join("env"), h._dir.path().join("auth.json")] {
        std::fs::write(&p, "{}").unwrap();
        let enc = p.to_string_lossy().replace('/', "%2F");
        let (st, v) = api_json(h.addr, Method::GET, &format!("/api/fs/stat?path={enc}"), Some("ch_device=tok-drv"), None).await;
        assert_eq!((st, &v["code"]), (StatusCode::FORBIDDEN, &json!("forbidden_path")), "cred file {p:?}: {v}");
    }
    let ok_file = cfg_ch.parent().unwrap().join("ok.txt");
    std::fs::write(&ok_file, "ok").unwrap();
    let (st_ok, _) = api_json(h.addr, Method::GET, &format!("/api/fs/stat?path={}", ok_file.to_string_lossy().replace('/', "%2F")), Some("ch_device=tok-drv"), None).await;
    assert_eq!(st_ok, StatusCode::OK);
    h.stop().await;
}
