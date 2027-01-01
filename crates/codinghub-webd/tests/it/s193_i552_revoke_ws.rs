use std::collections::HashMap;
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::{Duration, Instant};

use bytes::Bytes;
use codinghub_webd::auth::{AuthConfig, AuthEngine, sha256_hex};
use codinghub_webd::ovis_proxy::{OvisProxy, OvisProxyConfig};
use codinghub_webd::pane_keys::PaneKeysHandler;
use codinghub_webd::proxy::{AuthPanelMode, WebdConfig, WsOvisBundle, WsOvisMode, serve_with_ws_ovis};
use codinghub_webd::static_dist::StaticMode;
use codinghub_webd::ws_gate::{WsGate, WsGateConfig, encode_ws_frame};
use http_body_util::{BodyExt, Full};
use hyper::body::Incoming;
use hyper::server::conn::http1;
use hyper::service::service_fn;
use hyper::{Method, Request, Response, StatusCode, header};
use hyper_util::rt::TokioIo;
use serde_json::json;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpStream, UnixListener};
use tokio::sync::watch;

async fn spawn_echo_ws_ovisd(sock: &std::path::Path) {
    let listener = UnixListener::bind(sock).unwrap();
    tokio::spawn(async move {
        while let Ok((stream, _)) = listener.accept().await {
            tokio::spawn(async move {
                let svc = service_fn(|mut req: Request<Incoming>| async move {
                    if req.headers().get(header::UPGRADE).is_some() {
                        let up = hyper::upgrade::on(&mut req);
                        tokio::spawn(async move {
                            if let Ok(io) = up.await {
                                let mut s = TokioIo::new(io);
                                let mut buf = [0u8; 4096];
                                loop {
                                    match s.read(&mut buf).await {
                                        Ok(0) | Err(_) => break,
                                        Ok(n) => {
                                            if s.write_all(&buf[..n]).await.is_err() {
                                                break;
                                            }
                                        }
                                    }
                                }
                            }
                        });
                        return Ok::<_, hyper::Error>(
                            Response::builder()
                                .status(StatusCode::SWITCHING_PROTOCOLS)
                                .header(header::UPGRADE, "websocket")
                                .header(header::CONNECTION, "Upgrade")
                                .header("sec-websocket-accept", "s3pPLMBiTxaQ9kYGzzhZRbK+xOo=")
                                .body(Full::new(Bytes::new()))
                                .unwrap(),
                        );
                    }
                    Ok(Response::builder()
                        .status(StatusCode::OK)
                        .body(Full::new(Bytes::from(r#"{"ok":true}"#)))
                        .unwrap())
                });
                let _ = http1::Builder::new()
                    .serve_connection(TokioIo::new(stream), svc)
                    .with_upgrades()
                    .await;
            });
        }
    });
}

async fn connect_ws(addr: SocketAddr, cookie: &str) -> TcpStream {
    let mut s = TcpStream::connect(addr).await.unwrap();
    let req = format!(
        "GET /ws HTTP/1.1\r\nHost: {addr}\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\nSec-WebSocket-Version: 13\r\nCookie: {cookie}\r\n\r\n"
    );
    s.write_all(req.as_bytes()).await.unwrap();
    let mut hdr = Vec::new();
    let mut b = [0u8; 1];
    while !hdr.ends_with(b"\r\n\r\n") {
        let n = s.read(&mut b).await.unwrap();
        assert!(n > 0, "unexpected EOF waiting for 101");
        hdr.push(b[0]);
    }
    let text = String::from_utf8_lossy(&hdr);
    assert!(text.starts_with("HTTP/1.1 101 "), "expected 101, got: {text}");
    s
}

async fn post_json(addr: SocketAddr, uri: &str, cookie: &str, body: serde_json::Value) -> StatusCode {
    let stream = TcpStream::connect(addr).await.unwrap();
    let (mut sender, conn) = hyper::client::conn::http1::handshake(TokioIo::new(stream)).await.unwrap();
    tokio::spawn(async move { let _ = conn.await; });
    let req = Request::builder()
        .method(Method::POST)
        .uri(uri)
        .header(header::HOST, addr.to_string())
        .header(header::ORIGIN, format!("http://{addr}"))
        .header(header::COOKIE, cookie)
        .header(header::CONTENT_TYPE, "application/json")
        .body(Full::new(Bytes::from(body.to_string())))
        .unwrap();
    let resp = sender.send_request(req).await.unwrap();
    let st = resp.status();
    let _ = resp.into_body().collect().await;
    st
}

#[tokio::test]
async fn i552_revoke_device_disconnects_only_revoked_device_ws_within_1s() {
    let dir = tempfile::tempdir_in("/tmp").unwrap();
    let ovisd_sock = dir.path().join("ovisd.sock");
    spawn_echo_ws_ovisd(&ovisd_sock).await;

    let tok_a = "dev-a-token-i552";
    let tok_b = "dev-b-token-i552";
    let devices_file = dir.path().join("devices.json");
    let auth_file = dir.path().join("auth.json");
    let ovis_devices_file = dir.path().join("ovis-devices.json");
    std::fs::write(&ovis_devices_file, r#"{"devices":[]}"#).unwrap();
    std::fs::write(
        &devices_file,
        json!({
            "version": 1,
            "devices": [
                { "id": "dev-a", "label": "A", "role": "drive", "token_hash": sha256_hex(tok_a) },
                { "id": "dev-b", "label": "B", "role": "drive", "token_hash": sha256_hex(tok_b) }
            ],
            "revoked": []
        })
        .to_string(),
    )
    .unwrap();

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let mut env = HashMap::new();
    env.insert("CODINGHUB_AUTH_FILE".into(), auth_file.display().to_string());
    env.insert("CODINGHUB_DEVICES_FILE".into(), devices_file.display().to_string());
    env.insert("OVIS_DEVICES_FILE".into(), ovis_devices_file.display().to_string());
    env.insert("CODINGHUB_PORTAL_AUTH_SCOPE".into(), "web".into());
    let auth = Arc::new(AuthEngine::new(AuthConfig::from_env(&env, addr.port(), format!("http://{addr}"), false)));

    let core_sock = dir.path().join("nonexistent-core.sock");
    let ws_gate = WsGate::new(WsGateConfig {
        core_sock: core_sock.clone(),
        heartbeat_timeout: Duration::from_secs(5),
        report_throttle: Duration::from_millis(200),
    });
    let ovis_proxy = Arc::new(OvisProxy::new(
        OvisProxyConfig {
            ovisd_sock,
            ovis_tcp_addr: "127.0.0.1:1".into(),
            core_sock: core_sock.clone(),
        },
        Arc::clone(&ws_gate),
    ));

    let cfg = Arc::new(WebdConfig {
        upstream_sock: dir.path().join("unused.sock"),
        static_mode: StaticMode::Node,
        web_dist_root: None,
        auth_panel_mode: AuthPanelMode::Rust,
        auth: Some(auth),
        panel: None,
        shutdown_grace: Duration::from_secs(2),
        test_peer_ip_override: None,
    });
    let bundle = Arc::new(WsOvisBundle {
        mode: WsOvisMode::Rust,
        ws_gate: Some(Arc::clone(&ws_gate)),
        ovis_proxy: Some(ovis_proxy),
        pane_keys: Some(Arc::new(PaneKeysHandler::new(core_sock, ws_gate))),
        home_dir: Some(dir.path().to_path_buf()),
        ..Default::default()
    });
    let (tx, rx) = watch::channel(false);
    tokio::spawn(async move {
        let _ = serve_with_ws_ovis(listener, cfg, bundle, rx).await;
    });

    let mut ws_a = connect_ws(addr, &format!("chw_device={tok_a}")).await;
    let mut ws_b = connect_ws(addr, &format!("chw_device={tok_b}")).await;

    // Revoke dev-a using dev-b (admin drive device).
    let status = post_json(
        addr,
        "/_portal/api/auth/devices/revoke",
        &format!("chw_device={tok_b}"),
        json!({ "id": "dev-a" }),
    )
    .await;
    assert_eq!(status, StatusCode::OK);

    // dev-a WS must disconnect within 1 second.
    let start = Instant::now();
    let mut buf = [0u8; 256];
    let read_res = tokio::time::timeout(Duration::from_secs(1), ws_a.read(&mut buf)).await;
    assert!(
        matches!(read_res, Ok(Ok(0)) | Ok(Err(_))),
        "revoked device A WS did not close within 1s (elapsed {:?}): {read_res:?}",
        start.elapsed()
    );

    // dev-b WS must stay alive and keep echoing frames.
    let ping = encode_ws_frame(0x9, b"hi");
    ws_b.write_all(&ping).await.unwrap();
    let mut echo = [0u8; 64];
    let n = tokio::time::timeout(Duration::from_secs(1), ws_b.read(&mut echo))
        .await
        .expect("device B WS timed out")
        .expect("device B WS read error");
    assert!(n > 0, "device B WS unexpectedly closed after revoking device A");

    let _ = tx.send(true);
}
