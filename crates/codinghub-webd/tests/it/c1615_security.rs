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
use codinghub_webd::ws_gate::{WsGate, WsGateConfig, encode_ws_frame, extract_pane_id};
use http_body_util::Full;
use hyper::body::Incoming;
use hyper::server::conn::http1;
use hyper::service::service_fn;
use hyper::{Method, Request, Response, StatusCode, header};
use hyper_util::rt::TokioIo;
use serde_json::json;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, UnixListener};
use tokio::sync::watch;

async fn spawn_rfc6265_fake_ovis(hits: Arc<AtomicUsize>, rev_toks: Vec<String>) -> String {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap().to_string();
    tokio::spawn(async move {
        while let Ok((stream, _)) = listener.accept().await {
            let (hits, rev_toks) = (Arc::clone(&hits), rev_toks.clone());
            tokio::spawn(async move {
                let svc = service_fn(move |req: Request<Incoming>| {
                    let (hits, rev_toks) = (Arc::clone(&hits), rev_toks.clone());
                    async move {
                        if req.uri().path() == "/api/devices" {
                            return Ok::<_, hyper::Error>(Response::builder().status(StatusCode::UNAUTHORIZED).body(Full::new(Bytes::from(r#"{"authRequired":true}"#))).unwrap());
                        }
                        hits.fetch_add(1, Ordering::SeqCst);
                        // Real `ref/ovis-src/server/auth.ts:69` parseCookies: Map.set takes LAST valid value, skips malformed (%zz).
                        let mut last_cookie: Option<String> = None;
                        for hv in req.headers().get_all(header::COOKIE) {
                            let raw: String = hv.as_bytes().iter().map(|&b| b as char).collect();
                            for p in raw.split(';') {
                                if let Some((k, v)) = p.split_once('=') && k.trim() == "ovis_device" {
                                    let vt = v.trim();
                                    if vt.contains("%zz") { continue; }
                                    last_cookie = Some(vt.to_string());
                                }
                            }
                        }
                        if last_cookie.as_deref().is_some_and(|c| rev_toks.iter().any(|r| r == c)) {
                            return Ok(Response::builder().status(StatusCode::OK).body(Full::new(Bytes::from(r#"{"bypass":true}"#))).unwrap());
                        }
                        if req.headers().get(header::UPGRADE).is_some() {
                            return Ok(Response::builder().status(StatusCode::SWITCHING_PROTOCOLS).header(header::UPGRADE, "websocket").header(header::CONNECTION, "Upgrade").body(Full::new(Bytes::new())).unwrap());
                        }
                        Ok(Response::builder().status(StatusCode::OK).body(Full::new(Bytes::from(r#"{"ok":true}"#))).unwrap())
                    }
                });
                let _ = http1::Builder::new().serve_connection(TokioIo::new(stream), svc).await;
            });
        }
    });
    addr
}

async fn send_req(addr: SocketAddr, method: Method, uri: &str, headers: &[(&str, &str)], body: &'static [u8]) -> StatusCode {
    let stream = tokio::net::TcpStream::connect(addr).await.unwrap();
    let (mut sender, conn) = hyper::client::conn::http1::handshake(TokioIo::new(stream)).await.unwrap();
    tokio::spawn(async move { let _ = conn.await; });
    let mut b = Request::builder().method(method).uri(uri).header(header::HOST, addr.to_string());
    for (k, v) in headers { b = b.header(*k, *v); }
    sender.send_request(b.body(Full::new(Bytes::from_static(body))).unwrap()).await.unwrap().status()
}

fn masked_frame(opcode: u8, payload: &[u8]) -> Vec<u8> {
    let mut out = vec![0x80 | opcode];
    let mask = [0x11, 0x22, 0x33, 0x44];
    if payload.len() <= 125 {
        out.push(0x80 | payload.len() as u8);
    } else {
        out.push(0x80 | 126);
        out.extend_from_slice(&(payload.len() as u16).to_be_bytes());
    }
    out.extend_from_slice(&mask);
    for (i, b) in payload.iter().enumerate() { out.push(b ^ mask[i & 3]); }
    out
}

#[test]
fn c1615_extract_pane_id_strict_and_notice_answer() {
    assert_eq!(extract_pane_id(&json!({"type":"input","pane_id":"p1"})).as_deref(), Some("p1"));
    assert_eq!(extract_pane_id(&json!({"type":"input","pane_id":" p1 "})).as_deref(), Some(" p1 "));
    assert_eq!(extract_pane_id(&json!({"type":"input","paneId":"p1"})), None);
    assert_eq!(extract_pane_id(&json!({"type":"input","pane":"p1"})), None);
    assert_eq!(extract_pane_id(&json!({"type":"notice-answer","answer":{"pane_id":"p2"}})).as_deref(), Some("p2"));
    assert_eq!(extract_pane_id(&json!({"type":"notice-answer","pane_id":"pane-open","answer":{"pane_id":"p2"}})).as_deref(), Some("p2"));
    assert_eq!(extract_pane_id(&json!({"type":"notice-answer","pane_id":"pane-open","answer":"its_me"})), None);
}

#[tokio::test]
async fn c1615_b1_duplicate_cookie_and_auth_header_rejected() {
    let dir = tempfile::tempdir_in("/tmp").unwrap();
    let (rev_hash_tok, rev_id_tok, ok_tok) = ("rev-hash-1615", "rev-id-1615", "active-1615");
    let devices_file = dir.path().join("devices.json");
    std::fs::write(&devices_file, json!({
        "version": 1,
        "devices": [{"id": "d-ok", "role": "drive", "token_hash": sha256_hex(ok_tok)}],
        "revoked": [{"id": "d-rh", "token_hash": sha256_hex(rev_hash_tok)}, {"id": "d-rid"}]
    }).to_string()).unwrap();
    let ovis_devices_file = dir.path().join("ovis-devices.json");
    std::fs::write(&ovis_devices_file, json!({
        "devices": [{"id": "d-rid", "role": "drive", "token_hash": sha256_hex(rev_id_tok)}]
    }).to_string()).unwrap();

    let hits = Arc::new(AtomicUsize::new(0));
    let ovis_tcp = spawn_rfc6265_fake_ovis(Arc::clone(&hits), vec![rev_hash_tok.into(), rev_id_tok.into()]).await;
    let mut env = HashMap::new();
    env.insert("CODINGHUB_AUTH_FILE".into(), dir.path().join("auth.json").display().to_string());
    env.insert("CODINGHUB_DEVICES_FILE".into(), devices_file.display().to_string());
    env.insert("OVIS_DEVICES_FILE".into(), ovis_devices_file.display().to_string());
    env.insert("CODINGHUB_PORTAL_AUTH_SCOPE".into(), "web".into());

    let core_sock = dir.path().join("no-core.sock");
    let auth = Arc::new(AuthEngine::new(AuthConfig::from_env(&env, 0, format!("http://{ovis_tcp}"), false)));
    let gate = WsGate::new(WsGateConfig { core_sock: core_sock.clone(), heartbeat_timeout: Duration::from_secs(5), report_throttle: Duration::from_millis(200) });
    let (_sd_tx, sd_rx) = watch::channel(false);
    let ovis = Arc::new(OvisProxy::new(OvisProxyConfig { ovisd_sock: dir.path().join("no-ovisd.sock"), ovis_tcp_addr: ovis_tcp, core_sock: core_sock.clone() }, Arc::clone(&gate)));
    let pk = Arc::new(PaneKeysHandler::new(core_sock, Arc::clone(&gate)));
    let cfg = Arc::new(WebdConfig { upstream_sock: dir.path().join("no-node.sock"), web_dist_root: None, static_mode: StaticMode::Node, auth_panel_mode: AuthPanelMode::Rust, auth: Some(auth), panel: None, shutdown_grace: Duration::from_secs(1), test_peer_ip_override: None });
    let bundle = Arc::new(WsOvisBundle { mode: WsOvisMode::Rust, ws_gate: Some(Arc::clone(&gate)), ovis_proxy: Some(ovis), pane_keys: Some(pk), ..Default::default() });
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move { let _ = serve_with_ws_ovis(listener, cfg, bundle, sd_rx).await; });

    // B1: duplicate cookies & duplicate Authorization must be rejected with 401 and 0 upstream hits.
    for tok in [rev_hash_tok, rev_id_tok] {
        let dup_cookie = format!("ovis_device={tok}; ovis_device=dummy");
        assert_eq!(send_req(addr, Method::GET, "/api/session", &[("x-requested-with", "sh.ovis.app"), ("cookie", &dup_cookie)], b"").await, StatusCode::UNAUTHORIZED);
        assert_eq!(send_req(addr, Method::GET, "/ws", &[("x-requested-with", "sh.ovis.app"), ("cookie", &dup_cookie), ("upgrade", "websocket"), ("connection", "Upgrade")], b"").await, StatusCode::UNAUTHORIZED);
    }
    let dup_a1 = format!("Bearer {rev_hash_tok}");
    assert_eq!(send_req(addr, Method::GET, "/api/session", &[("x-requested-with", "sh.ovis.app"), ("authorization", &dup_a1), ("authorization", "Bearer dummy")], b"").await, StatusCode::UNAUTHORIZED);
    // C1616 #1 & #4: duplicate with %zz AND latin1 non-ASCII 0xA0 NBSP prefix must be rejected (401, 0 hits).
    let rev_zz = format!("ovis_device={rev_hash_tok}; ovis_device=%zz");
    assert_eq!(send_req(addr, Method::GET, "/api/session", &[("x-requested-with", "sh.ovis.app"), ("cookie", &rev_zz)], b"").await, StatusCode::UNAUTHORIZED);
    let nbsp_cookie_bytes = format!("\u{00a0}ovis_device={rev_hash_tok}").into_bytes();
    let nbsp_latin1: Vec<u8> = nbsp_cookie_bytes.iter().filter(|&&b| b != 0xc2).copied().collect();
    let nbsp_hv = http::HeaderValue::from_bytes(&nbsp_latin1).unwrap();
    {
        let stream = tokio::net::TcpStream::connect(addr).await.unwrap();
        let (mut sender, conn) = hyper::client::conn::http1::handshake(TokioIo::new(stream)).await.unwrap();
        tokio::spawn(async move { let _ = conn.await; });
        let req = Request::builder().method(Method::GET).uri("/api/session").header(header::HOST, addr.to_string()).header("x-requested-with", "sh.ovis.app").header(header::COOKIE, nbsp_hv).body(Full::new(Bytes::new())).unwrap();
        assert_eq!(sender.send_request(req).await.unwrap().status(), StatusCode::UNAUTHORIZED);
    }
    assert_eq!(hits.load(Ordering::SeqCst), 0, "duplicate/nbsp/revoked credentials must never hit :7317");

    // Normal valid single credential (including unrelated non-ASCII cookie) still passes.
    let ok_cookie_bytes = [b"other=\xfffoo; ovis_device=".as_slice(), ok_tok.as_bytes()].concat();
    let ok_hv = http::HeaderValue::from_bytes(&ok_cookie_bytes).unwrap();
    {
        let stream = tokio::net::TcpStream::connect(addr).await.unwrap();
        let (mut sender, conn) = hyper::client::conn::http1::handshake(TokioIo::new(stream)).await.unwrap();
        tokio::spawn(async move { let _ = conn.await; });
        let req = Request::builder().method(Method::GET).uri("/api/session").header(header::HOST, addr.to_string()).header("x-requested-with", "sh.ovis.app").header(header::COOKIE, ok_hv).body(Full::new(Bytes::new())).unwrap();
        assert_eq!(sender.send_request(req).await.unwrap().status(), StatusCode::OK);
    }
    assert_eq!(hits.load(Ordering::SeqCst), 1);

    // HTTP conflicting pane_id rejected.
    let err_st = send_req(addr, Method::POST, "/api/pane/input?pane_id=pane-a", &[("cookie", &format!("chw_device={ok_tok}")), ("content-type", "application/json")], br#"{"pane_id":"pane-b","text":"x"}"#).await;
    assert_eq!(err_st, StatusCode::BAD_REQUEST);
}

#[tokio::test]
async fn c1615_b2_ws_binary_and_notice_answer_blocked_on_locked_pane() {
    let dir = tempfile::tempdir_in("/tmp").unwrap();
    let core_sock = dir.path().join("core.sock");
    let core_listener = UnixListener::bind(&core_sock).unwrap();
    tokio::spawn(async move {
        while let Ok((mut s, _)) = core_listener.accept().await {
            use tokio::io::{AsyncBufReadExt, BufReader};
            let mut line = String::new();
            let mut r = BufReader::new(&mut s);
            if r.read_line(&mut line).await.unwrap_or(0) > 0 {
                let req: serde_json::Value = serde_json::from_str(&line).unwrap_or(json!({}));
                let id = req.get("id").cloned().unwrap_or(json!(1));
                let target = req.pointer("/params/terminal").and_then(|v| v.as_str()).unwrap_or("");
                let addr = if target.trim() == "supervisor" { "pane-ro" } else { target.trim() };
                let resp = format!("{{\"v\":1,\"id\":{id},\"ok\":true,\"result\":{{\"fromCache\":false,\"terminal\":{{\"address\":\"{addr}\"}}}}}}\n");
                let _ = r.get_mut().write_all(resp.as_bytes()).await;
            }
        }
    });
    let gate = WsGate::new(WsGateConfig { core_sock, heartbeat_timeout: Duration::from_secs(5), report_throttle: Duration::from_millis(200) });
    gate.apply_gate_event(&json!({"pane_id":"pane-ro","phase":"locked","read_only":true,"reason":"subcli_readonly"}));
    gate.apply_gate_event(&json!({"pane_id":"pane-rot","phase":"rotating","rotating":true,"reason":"rotating"}));

    let (client_io, server_io) = tokio::io::duplex(64 * 1024);
    let (up_client, mut up_server) = tokio::io::duplex(64 * 1024);
    let (_sd_tx, sd_rx) = watch::channel(false);
    tokio::spawn(async move { gate.relay_websocket(server_io, up_client, false, None, sd_rx).await; });

    let (mut cr, mut cw) = tokio::io::split(client_io);
    // 1. Binary JSON frame on read-only pane -> blocked!
    cw.write_all(&masked_frame(0x2, br#"{"type":"submit","pane_id":"pane-ro","text":"hi"}"#)).await.unwrap();
    // 2. Binary non-JSON garbage -> blocked!
    cw.write_all(&masked_frame(0x2, &[0xff, 0xfe, 0x00])).await.unwrap();
    // 3. notice-answer with unlocked outer pane_id but locked inner answer.pane_id -> blocked!
    cw.write_all(&masked_frame(0x2, br#"{"type":"notice-answer","pane_id":"pane-open","answer":{"pane_id":"pane-rot"}}"#)).await.unwrap();
    // 4. C1616 #3: terminal name alias "supervisor" -> resolves to locked "pane-ro" -> blocked!
    cw.write_all(&masked_frame(0x1, br#"{"type":"submit","pane_id":"supervisor","text":"alias"}"#)).await.unwrap();
    // 5. notice-answer with answer:"its_me" (no answer.pane_id) -> forwarded!
    cw.write_all(&masked_frame(0x1, br#"{"type":"notice-answer","answer":"its_me"}"#)).await.unwrap();

    let mut up_buf = vec![0u8; 512];
    let n = tokio::time::timeout(Duration::from_secs(2), up_server.read(&mut up_buf)).await.unwrap().unwrap();
    let frame_bytes = &up_buf[..n];
    assert_eq!(frame_bytes[0] & 0x0f, 0x1, "expected single forwarded text frame (its_me)");
    let plen = (frame_bytes[1] & 0x7f) as usize;
    let mask = &frame_bytes[2..6];
    let decoded: Vec<u8> = frame_bytes[6..6 + plen].iter().enumerate().map(|(i, b)| b ^ mask[i & 3]).collect();
    let forwarded = String::from_utf8_lossy(&decoded);
    assert!(forwarded.contains("its_me"), "its_me must forward: {forwarded}");
    assert!(!forwarded.contains("pane-ro") && !forwarded.contains("pane-rot") && !forwarded.contains("supervisor"), "locked frames leaked: {forwarded}");

    let mut cli_buf = vec![0u8; 1024];
    let cn = tokio::time::timeout(Duration::from_secs(2), cr.read(&mut cli_buf)).await.unwrap().unwrap();
    let errors = String::from_utf8_lossy(&cli_buf[..cn]);
    assert!(errors.contains("subcli_readonly") && errors.contains("invalid_frame") && errors.contains("rotating"), "expected error frames, got: {errors}");

    let _ = encode_ws_frame(0x1, b"{}");
}
