use std::collections::HashMap;
use std::net::SocketAddr;
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use bytes::Bytes;
use codinghub_webd::auth::{AuthConfig, AuthEngine, sha256_hex};
use codinghub_webd::ovis_proxy::{OvisProxy, OvisProxyConfig};
use codinghub_webd::pane_keys::PaneKeysHandler;
use codinghub_webd::proxy::{AuthPanelMode, WebdConfig, WsOvisBundle, WsOvisMode, serve_with_ws_ovis};
use codinghub_webd::static_dist::StaticMode;
use codinghub_webd::ws_gate::{WsGate, WsGateConfig};
use http_body_util::{BodyExt, Full};
use hyper::body::Incoming;
use hyper::server::conn::http1;
use hyper::service::service_fn;
use hyper::{Method, Request, Response, StatusCode, header};
use hyper_util::rt::TokioIo;
use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::{TcpStream, UnixListener};
use tokio::sync::watch;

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
                    let method = req.get("method").and_then(Value::as_str).unwrap_or("");
                    let resp = if method == "hc.get" {
                        let term = req
                            .pointer("/params/terminal")
                            .and_then(Value::as_str)
                            .unwrap_or("")
                            .trim();
                        if term == "leader" || term == "t99" {
                            json!({
                                "v": 1, "id": id, "ok": true,
                                "result": { "fromCache": false, "terminal": { "address": "t99", "name": "leader", "status": { "app": "claude" }, "labels": {} } }
                            })
                        } else {
                            json!({ "v": 1, "id": id, "ok": false, "error": { "code": "not_found", "message": "terminal not found" } })
                        }
                    } else {
                        json!({ "v": 1, "id": id, "ok": true, "result": {} })
                    };
                    let _ = w.write_all(format!("{resp}\n").as_bytes()).await;
                }
            });
        }
    });
}

async fn spawn_fake_ovisd(sock: &Path) {
    let listener = UnixListener::bind(sock).unwrap();
    tokio::spawn(async move {
        while let Ok((stream, _)) = listener.accept().await {
            tokio::spawn(async move {
                let svc = service_fn(|_req: Request<Incoming>| async move {
                    Ok::<_, hyper::Error>(
                        Response::builder()
                            .status(StatusCode::OK)
                            .header(header::CONTENT_TYPE, "application/json")
                            .body(Full::new(Bytes::from(r#"{"ok":true}"#)))
                            .unwrap(),
                    )
                });
                let _ = http1::Builder::new().serve_connection(TokioIo::new(stream), svc).await;
            });
        }
    });
}

async fn post_json(addr: SocketAddr, uri: &str, cookie: &str, body: Value) -> (StatusCode, Value) {
    let stream = TcpStream::connect(addr).await.unwrap();
    let (mut sender, conn) = hyper::client::conn::http1::handshake(TokioIo::new(stream)).await.unwrap();
    tokio::spawn(async move { let _ = conn.await; });
    let req = Request::builder()
        .method(Method::POST)
        .uri(uri)
        .header(header::HOST, addr.to_string())
        .header(header::COOKIE, cookie)
        .header(header::CONTENT_TYPE, "application/json")
        .body(Full::new(Bytes::from(body.to_string())))
        .unwrap();
    let resp = sender.send_request(req).await.unwrap();
    let st = resp.status();
    let b = resp.into_body().collect().await.unwrap().to_bytes();
    let v = serde_json::from_slice(&b).unwrap_or(Value::Null);
    (st, v)
}

#[tokio::test]
async fn i553_http_write_paths_resolve_name_and_whitespace_and_reject_unknown() {
    let dir = tempfile::tempdir_in("/tmp").unwrap();
    let core_sock = dir.path().join("core.sock");
    let ovisd_sock = dir.path().join("ovisd.sock");
    spawn_fake_core(&core_sock).await;
    spawn_fake_ovisd(&ovisd_sock).await;

    let tok = "dev-tok-i553";
    let devices_file = dir.path().join("devices.json");
    let auth_file = dir.path().join("auth.json");
    let ovis_devices_file = dir.path().join("ovis-devices.json");
    std::fs::write(&ovis_devices_file, r#"{"devices":[]}"#).unwrap();
    std::fs::write(
        &devices_file,
        json!({ "version": 1, "devices": [{ "id": "d1", "role": "drive", "token_hash": sha256_hex(tok) }], "revoked": [] }).to_string(),
    ).unwrap();

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let mut env = HashMap::new();
    env.insert("CODINGHUB_AUTH_FILE".into(), auth_file.display().to_string());
    env.insert("CODINGHUB_DEVICES_FILE".into(), devices_file.display().to_string());
    env.insert("OVIS_DEVICES_FILE".into(), ovis_devices_file.display().to_string());
    env.insert("CODINGHUB_PORTAL_AUTH_SCOPE".into(), "web".into());
    let auth = Arc::new(AuthEngine::new(AuthConfig::from_env(&env, addr.port(), format!("http://{addr}"), false)));

    let gate = WsGate::new(WsGateConfig {
        core_sock: core_sock.clone(),
        heartbeat_timeout: Duration::from_secs(5),
        report_throttle: Duration::from_millis(200),
    });
    // Lock ONLY the canonical address t99.
    gate.apply_gate_event(&json!({ "pane_id": "t99", "phase": "locked", "reason": "mail_delivering", "epoch": 1 }));

    let ovis_proxy = Arc::new(OvisProxy::new(
        OvisProxyConfig { ovisd_sock, ovis_tcp_addr: "127.0.0.1:1".into(), core_sock: core_sock.clone() },
        Arc::clone(&gate),
    ));
    let cfg = Arc::new(WebdConfig {
        upstream_sock: dir.path().join("unused.sock"),
        static_mode: StaticMode::Node,
        web_dist_root: None,
        auth_panel_mode: AuthPanelMode::Rust,
        auth: Some(auth),
        panel: None,
        shutdown_grace: Duration::from_secs(1),
        test_peer_ip_override: None,
    });
    let bundle = Arc::new(WsOvisBundle {
        mode: WsOvisMode::Rust,
        ws_gate: Some(Arc::clone(&gate)),
        ovis_proxy: Some(ovis_proxy),
        pane_keys: Some(Arc::new(PaneKeysHandler::new(core_sock, gate))),
        home_dir: Some(dir.path().to_path_buf()),
        ..Default::default()
    });
    let (tx, rx) = watch::channel(false);
    tokio::spawn(async move { let _ = serve_with_ws_ovis(listener, cfg, bundle, rx).await; });
    let cookie = format!("chw_device={tok}");

    // 1. Terminal name with leading/trailing whitespace must hit t99 lock -> 423.
    let (st1, _) = post_json(addr, "/api/pane/input", &cookie, json!({ "pane_id": "  leader  ", "data": "hi" })).await;
    assert_eq!(st1, StatusCode::LOCKED, "whitespace-padded terminal name bypassed lock");

    let (st2, _) = post_json(addr, "/api/pane/keys", &cookie, json!({ "pane_id": " leader ", "keys": ["Enter"] })).await;
    assert_eq!(st2, StatusCode::LOCKED, "keys with terminal name bypassed lock");

    let (st3, _) = post_json(addr, "/api/pane/prompt", &cookie, json!({ "pane_id": "leader", "text": "go" })).await;
    assert_eq!(st3, StatusCode::LOCKED, "prompt with terminal name bypassed lock");

    let (st4, _) = post_json(addr, "/api/pane/prompt/answer", &cookie, json!({ "pane_id": "\tleader\n", "answer": "yes" })).await;
    assert_eq!(st4, StatusCode::LOCKED, "prompt/answer with terminal name bypassed lock");

    // 2. Lookup failure must reject (not pass through as 200 OK).
    let (st5, _) = post_json(addr, "/api/pane/input", &cookie, json!({ "pane_id": "no-such-term", "data": "hi" })).await;
    assert_ne!(st5, StatusCode::OK, "lookup failure must be rejected, not forwarded");

    let _ = tx.send(true);
}
