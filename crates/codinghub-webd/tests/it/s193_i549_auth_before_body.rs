use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

use codinghub_webd::auth::{AuthConfig, AuthEngine};
use codinghub_webd::proxy::{AuthPanelMode, WebdConfig, WsOvisBundle, WsOvisMode, serve_with_ws_ovis};
use codinghub_webd::static_dist::StaticMode;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::watch;

#[tokio::test]
async fn i549_unauthenticated_post_returns_401_without_waiting_for_body() {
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
        home_dir: Some(dir.path().to_path_buf()),
        ..Default::default()
    });
    let (tx, rx) = watch::channel(false);
    tokio::spawn(async move { let _ = serve_with_ws_ovis(listener, cfg, bundle, rx).await; });

    // Send headers declaring a 100 KB body, but send ZERO body bytes.
    let mut s = TcpStream::connect(addr).await.unwrap();
    let raw_req = format!(
        "POST /api/workspace HTTP/1.1\r\nHost: {addr}\r\nContent-Type: application/json\r\nContent-Length: 100000\r\n\r\n"
    );
    s.write_all(raw_req.as_bytes()).await.unwrap();

    let mut buf = [0u8; 512];
    let n = tokio::time::timeout(Duration::from_millis(500), s.read(&mut buf))
        .await
        .expect("server blocked waiting for body before returning 401")
        .expect("read failed");
    let text = String::from_utf8_lossy(&buf[..n]);
    assert!(text.starts_with("HTTP/1.1 401 "), "expected 401, got: {text}");

    let _ = tx.send(true);
}

#[tokio::test]
async fn i549_idle_connections_reaped_by_header_timeout_so_normal_client_succeeds() {
    let dir = tempfile::tempdir_in("/tmp").unwrap();
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();

    let cfg = Arc::new(WebdConfig {
        upstream_sock: dir.path().join("unused.sock"),
        static_mode: StaticMode::Node,
        web_dist_root: None,
        auth_panel_mode: AuthPanelMode::Rust,
        auth: None,
        panel: None,
        shutdown_grace: Duration::from_secs(1),
        test_peer_ip_override: None,
    });
    let bundle = Arc::new(WsOvisBundle {
        mode: WsOvisMode::Rust,
        home_dir: Some(dir.path().to_path_buf()),
        ..Default::default()
    });
    let (tx, rx) = watch::channel(false);
    tokio::spawn(async move {
        let _ = codinghub_webd::proxy::serve_with_limits(
            listener, cfg, bundle, None, 2, 1, Duration::from_millis(150), rx,
        )
        .await;
    });

    // Fill all 2 slots with idle connections sending zero bytes.
    let mut idle = vec![
        TcpStream::connect(addr).await.unwrap(),
        TcpStream::connect(addr).await.unwrap(),
    ];
    tokio::time::sleep(Duration::from_millis(350)).await;

    // Normal client must now connect and receive an HTTP response (not blocked forever).
    let mut normal = TcpStream::connect(addr).await.unwrap();
    normal.write_all(format!("GET /health HTTP/1.1\r\nHost: {addr}\r\nConnection: close\r\n\r\n").as_bytes()).await.unwrap();
    let mut buf = [0u8; 256];
    let n = tokio::time::timeout(Duration::from_secs(1), normal.read(&mut buf))
        .await
        .expect("normal client starved after header timeout")
        .expect("read failed");
    assert!(String::from_utf8_lossy(&buf[..n]).starts_with("HTTP/1.1 "), "expected HTTP response");
    drop(idle.pop());
    let _ = tx.send(true);
}
