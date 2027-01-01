use base64::Engine;
use bytes::Bytes;
use codinghub_webd::auth::{AuthConfig, AuthEngine, sha256_hex};
use codinghub_webd::ovis_proxy::{OvisProxy, OvisProxyConfig};
use codinghub_webd::pane_keys::PaneKeysHandler;
use codinghub_webd::proxy::{AuthPanelMode, WebdConfig, WsOvisBundle, WsOvisMode, serve_with_ws_ovis};
use codinghub_webd::static_dist::StaticMode;
use codinghub_webd::ws_gate::{WsGate, WsGateConfig};
use futures_util::{SinkExt, StreamExt};
use http::{Method, Request, Response, StatusCode, header};
use http_body_util::{BodyExt, Full};
use hyper::body::Incoming;
use hyper::server::conn::http1 as server_http1;
use hyper::service::service_fn;
use hyper_util::rt::TokioIo;
use serde_json::{Value, json};
use sha2::Digest;
use std::collections::HashMap;
use std::convert::Infallible;
use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tempfile::TempDir;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::{TcpListener, TcpStream, UnixListener};
use tokio::sync::{mpsc, watch};
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::tungstenite::client::IntoClientRequest;

fn ws_accept_key(key: &str) -> String {
    let mut msg = Vec::from(key.as_bytes());
    msg.extend_from_slice(b"258EAFA5-E914-47DA-95CA-C5AB0DC85B11");
    let (mut h, bit_len) = ([0x67452301u32, 0xEFCDAB89, 0x98BADCFE, 0x10325476, 0xC3D2E1F0], (msg.len() as u64) * 8);
    msg.push(0x80);
    while msg.len() % 64 != 56 { msg.push(0); }
    msg.extend_from_slice(&bit_len.to_be_bytes());
    for chunk in msg.chunks_exact(64) {
        let mut w = [0u32; 80];
        for i in 0..16 { w[i] = u32::from_be_bytes(chunk[i * 4..i * 4 + 4].try_into().unwrap()); }
        for i in 16..80 { w[i] = (w[i - 3] ^ w[i - 8] ^ w[i - 14] ^ w[i - 16]).rotate_left(1); }
        let [mut a, mut b, mut c, mut d, mut e] = h;
        for (i, &wi) in w.iter().enumerate() {
            let (f, k) = match i {
                0..=19 => ((b & c) | ((!b) & d), 0x5A827999),
                20..=39 => (b ^ c ^ d, 0x6ED9EBA1),
                40..=59 => ((b & c) | (b & d) | (c & d), 0x8F1BBCDC),
                _ => (b ^ c ^ d, 0xCA62C1D6),
            };
            let t = a.rotate_left(5).wrapping_add(f).wrapping_add(e).wrapping_add(k).wrapping_add(wi);
            e = d; d = c; c = b.rotate_left(30); b = a; a = t;
        }
        for (hv, dv) in h.iter_mut().zip([a, b, c, d, e]) { *hv = hv.wrapping_add(dv); }
    }
    let mut out = [0u8; 20];
    for (i, v) in h.iter().enumerate() { out[i * 4..i * 4 + 4].copy_from_slice(&v.to_be_bytes()); }
    base64::engine::general_purpose::STANDARD.encode(out)
}

struct TestEnv {
    _dir: TempDir,
    addr: SocketAddr,
    drive_tok: String,
    watch_tok: String,
    gate: Arc<WsGate>,
    shutdown_tx: watch::Sender<bool>,
}

async fn spawn_ovisd_mock(sock: PathBuf, seen_ws: Arc<Mutex<Vec<String>>>, seen_http: Arc<Mutex<Vec<(String, String, Bytes)>>>) {
    let listener = UnixListener::bind(&sock).unwrap();
    tokio::spawn(async move {
        while let Ok((stream, _)) = listener.accept().await {
            let (ws_log, http_log) = (Arc::clone(&seen_ws), Arc::clone(&seen_http));
            tokio::spawn(async move {
                let svc = service_fn(move |mut req: Request<Incoming>| {
                    let (ws_log, http_log) = (Arc::clone(&ws_log), Arc::clone(&http_log));
                    async move {
                        let uri = req.uri().path_and_query().map(|p| p.as_str()).unwrap_or("/").to_string();
                        let role = req.headers().get("x-codinghub-role").and_then(|v| v.to_str().ok()).unwrap_or("").to_string();
                        if req.headers().contains_key(header::UPGRADE) {
                            let accept = ws_accept_key(req.headers().get("sec-websocket-key").and_then(|v| v.to_str().ok()).unwrap_or(""));
                            let up = hyper::upgrade::on(&mut req);
                            tokio::spawn(async move {
                                if let Ok(u) = up.await {
                                    let mut ws = tokio_tungstenite::WebSocketStream::from_raw_socket(
                                        TokioIo::new(u), tokio_tungstenite::tungstenite::protocol::Role::Server, None,
                                    ).await;
                                    while let Some(Ok(Message::Text(t))) = ws.next().await {
                                        ws_log.lock().unwrap().push(t.to_string());
                                        let _ = ws.send(Message::Text(format!("echo:{t}").into())).await;
                                    }
                                }
                            });
                            return Ok::<_, Infallible>(Response::builder().status(StatusCode::SWITCHING_PROTOCOLS)
                                .header(header::UPGRADE, "websocket").header(header::CONNECTION, "Upgrade")
                                .header("sec-websocket-accept", accept).body(Full::new(Bytes::new())).unwrap());
                        }
                        let body = req.into_body().collect().await.unwrap().to_bytes();
                        http_log.lock().unwrap().push((uri.clone(), role.clone(), body.clone()));
                        if uri.split('?').next() == Some("/api/codinghub/ovis-route") {
                            return Ok(Response::builder().status(StatusCode::NOT_FOUND).header(header::CONTENT_TYPE, "application/json")
                                .body(Full::new(Bytes::from_static(b"{\"error\":\"not_found\"}"))).unwrap());
                        }
                        let payload = json!({"ok":true,"via":"ovisd","uri":uri,"role":role,"len":body.len(),"sha256":format!("{:x}", sha2::Sha256::digest(&body))}).to_string();
                        Ok(Response::builder().status(StatusCode::OK).header(header::CONTENT_TYPE, "application/json")
                            .header("x-frame-options", "DENY").body(Full::new(Bytes::from(payload))).unwrap())
                    }
                });
                let _ = server_http1::Builder::new().serve_connection(TokioIo::new(stream), svc).with_upgrades().await;
            });
        }
    });
}

async fn spawn_tcp_ovis_mock(auth_status: StatusCode) -> (SocketAddr, Arc<Mutex<Vec<String>>>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let (addr, hits) = (listener.local_addr().unwrap(), Arc::new(Mutex::new(Vec::new())));
    let hits_c = Arc::clone(&hits);
    tokio::spawn(async move {
        while let Ok((stream, _)) = listener.accept().await {
            let hits_c = Arc::clone(&hits_c);
            tokio::spawn(async move {
                let svc = service_fn(move |req: Request<Incoming>| {
                    let hits_c = Arc::clone(&hits_c);
                    async move {
                        let uri = req.uri().path_and_query().map(|p| p.as_str()).unwrap_or("/").to_string();
                        if uri == "/api/devices" {
                            return Ok::<_, Infallible>(Response::builder().status(auth_status).body(Full::new(Bytes::from("{}"))).unwrap());
                        }
                        hits_c.lock().unwrap().push(uri.clone());
                        Ok(Response::builder().status(StatusCode::OK).header(header::CONTENT_TYPE, "application/json")
                            .body(Full::new(Bytes::from(json!({"ok":true,"via":"ovis7317","uri":uri}).to_string()))).unwrap())
                    }
                });
                let _ = server_http1::Builder::new().serve_connection(TokioIo::new(stream), svc).await;
            });
        }
    });
    (addr, hits)
}

async fn setup_webd(ovisd_sock: PathBuf, core_sock: PathBuf, ovis_tcp: String, node_sock: PathBuf, mode: WsOvisMode) -> TestEnv {
    let dir = TempDir::new().unwrap();
    let (drive_tok, watch_tok) = ("drive-secret-token-123".to_string(), "watch-secret-token-456".to_string());
    let devices_file = dir.path().join("devices.json");
    std::fs::write(&devices_file, json!({"version":1,"devices":[
        {"id":"d1","role":"drive","token_hash":sha256_hex(&drive_tok)},
        {"id":"w1","role":"watch","token_hash":sha256_hex(&watch_tok)}
    ],"revoked":[]}).to_string()).unwrap();

    let mut env = HashMap::new();
    env.insert("CODINGHUB_AUTH_FILE".into(), dir.path().join("auth.json").display().to_string());
    env.insert("CODINGHUB_DEVICES_FILE".into(), devices_file.display().to_string());
    env.insert("CODINGHUB_PORTAL_AUTH_SCOPE".into(), "web".into());
    let auth = Arc::new(AuthEngine::new(AuthConfig::from_env(&env, 0, "http://127.0.0.1:0".into(), false)));
    let gate = WsGate::new(WsGateConfig { core_sock: core_sock.clone(), heartbeat_timeout: Duration::from_secs(5), report_throttle: Duration::from_millis(200) });
    let (shutdown_tx, shutdown_rx) = watch::channel(false);
    gate.spawn_core_subscriber(shutdown_rx.clone());

    let ovis = Arc::new(OvisProxy::new(OvisProxyConfig { ovisd_sock, ovis_tcp_addr: ovis_tcp, core_sock: core_sock.clone() }, Arc::clone(&gate)));
    let pk = Arc::new(PaneKeysHandler::new(core_sock, Arc::clone(&gate)));
    let cfg = Arc::new(WebdConfig {
        upstream_sock: node_sock, web_dist_root: None, static_mode: StaticMode::Node, auth_panel_mode: AuthPanelMode::Rust,
        auth: Some(auth), panel: None, shutdown_grace: Duration::from_secs(1), test_peer_ip_override: None,
    });
    let bundle = Arc::new(WsOvisBundle { mode, ws_gate: Some(Arc::clone(&gate)), ovis_proxy: Some(ovis), pane_keys: Some(pk), ..Default::default() });
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move { let _ = serve_with_ws_ovis(listener, cfg, bundle, shutdown_rx).await; });
    TestEnv { _dir: dir, addr, drive_tok, watch_tok, gate, shutdown_tx }
}

async fn http_req(addr: SocketAddr, method: Method, uri: &str, headers: &[(&str, &str)], body: Bytes) -> (StatusCode, Bytes) {
    let stream = TcpStream::connect(addr).await.unwrap();
    let (mut sender, conn) = hyper::client::conn::http1::handshake(TokioIo::new(stream)).await.unwrap();
    tokio::spawn(async move { let _ = conn.await; });
    let mut b = Request::builder().method(method).uri(uri).header(header::HOST, addr.to_string());
    for (k, v) in headers { b = b.header(*k, *v); }
    let resp = sender.send_request(b.body(Full::new(body)).unwrap()).await.unwrap();
    (resp.status(), resp.into_body().collect().await.unwrap().to_bytes())
}

async fn connect_ws(addr: SocketAddr, tok: &str) -> tokio_tungstenite::WebSocketStream<tokio_tungstenite::MaybeTlsStream<TcpStream>> {
    let mut req = format!("ws://{addr}/ws?pane_id=pane-1").into_client_request().unwrap();
    req.headers_mut().insert(header::COOKIE, format!("chw_device={tok}").parse().unwrap());
    tokio_tungstenite::connect_async(req).await.unwrap().0
}

#[tokio::test]
async fn non_negotiables_1_2_3_ws_lock_once_per_epoch_unlock_and_disconnect() {
    let tmp = TempDir::new().unwrap();
    let (ovisd, core) = (tmp.path().join("ovisd.sock"), tmp.path().join("core.sock"));
    let seen_ws = Arc::new(Mutex::new(Vec::new()));
    spawn_ovisd_mock(ovisd.clone(), Arc::clone(&seen_ws), Arc::new(Mutex::new(Vec::new()))).await;

    let core_listener = UnixListener::bind(&core).unwrap();
    let (ev_tx, mut ev_rx) = mpsc::unbounded_channel::<Option<String>>();
    tokio::spawn(async move {
        if let Ok((stream, _)) = core_listener.accept().await {
            let (r, mut w) = stream.into_split();
            let mut lines = BufReader::new(r).lines();
            let _ = lines.next_line().await;
            let _ = w.write_all(b"{\"v\":1,\"id\":1,\"ok\":true,\"result\":{}}\n").await;
            let _ = lines.next_line().await;
            let _ = w.write_all(b"{\"v\":1,\"id\":2,\"ok\":true,\"result\":{\"panes\":{\"pane-1\":{\"locked\":true,\"epoch\":1,\"reason\":\"mail_delivering\"}}}}\n").await;
            while let Some(cmd) = ev_rx.recv().await {
                match cmd { Some(l) => { let _ = w.write_all(format!("{l}\n").as_bytes()).await; } None => break }
            }
        }
    });

    let env = setup_webd(ovisd, core, "127.0.0.1:1".into(), tmp.path().join("node.sock"), WsOvisMode::Rust).await;
    tokio::time::sleep(Duration::from_millis(80)).await;
    assert!(env.gate.get_lock("pane-1").is_some());

    let mut ws = connect_ws(env.addr, &env.drive_tok).await;
    ws.send(Message::Text(json!({"type":"input","pane_id":"pane-1","text":"a"}).to_string().into())).await.unwrap();
    ws.send(Message::Text(json!({"type":"input","pane_id":"pane-1","text":"b"}).to_string().into())).await.unwrap();
    let msg1 = tokio::time::timeout(Duration::from_secs(1), ws.next()).await.unwrap().unwrap().unwrap();
    assert_eq!(serde_json::from_str::<Value>(msg1.to_text().unwrap()).unwrap()["code"], "input_not_ready");
    assert!(tokio::time::timeout(Duration::from_millis(120), ws.next()).await.is_err());
    assert!(seen_ws.lock().unwrap().is_empty());

    ev_tx.send(Some(json!({"event":"gate.event","type":"unlock","pane_id":"pane-1"}).to_string())).unwrap();
    let ready = tokio::time::timeout(Duration::from_secs(1), ws.next()).await.unwrap().unwrap().unwrap();
    assert_eq!(serde_json::from_str::<Value>(ready.to_text().unwrap()).unwrap()["type"], "input-ready");

    ev_tx.send(Some(json!({"event":"gate.event","type":"lock","pane_id":"pane-1","epoch":2,"reason":"rotating"}).to_string())).unwrap();
    tokio::time::sleep(Duration::from_millis(60)).await;
    ws.send(Message::Text(json!({"type":"submit","pane_id":"pane-1","text":"hi"}).to_string().into())).await.unwrap();
    let rot = tokio::time::timeout(Duration::from_secs(1), ws.next()).await.unwrap().unwrap().unwrap();
    assert_eq!(serde_json::from_str::<Value>(rot.to_text().unwrap()).unwrap()["code"], "rotating");

    ev_tx.send(None).unwrap();
    let ready2 = tokio::time::timeout(Duration::from_secs(1), ws.next()).await.unwrap().unwrap().unwrap();
    assert_eq!(serde_json::from_str::<Value>(ready2.to_text().unwrap()).unwrap()["type"], "input-ready");
    assert_eq!(env.gate.lock_count(), 0);
    let _ = env.shutdown_tx.send(true);
}

#[tokio::test]
async fn non_negotiable_4_snapshot_buffers_and_replays_events_in_order() {
    let tmp = TempDir::new().unwrap();
    let core = tmp.path().join("core.sock");
    let listener = UnixListener::bind(&core).unwrap();
    tokio::spawn(async move {
        if let Ok((stream, _)) = listener.accept().await {
            let (r, mut w) = stream.into_split();
            let mut lines = BufReader::new(r).lines();
            let _ = lines.next_line().await;
            let _ = w.write_all(b"{\"v\":1,\"id\":1,\"ok\":true,\"result\":{}}\n").await;
            let _ = lines.next_line().await;
            let _ = w.write_all(b"{\"event\":\"gate.event\",\"type\":\"lock\",\"pane_id\":\"p-delta\",\"epoch\":7}\n").await;
            let _ = w.write_all(b"{\"event\":\"gate.event\",\"type\":\"unlock\",\"pane_id\":\"p-snap\"}\n").await;
            tokio::time::sleep(Duration::from_millis(40)).await;
            let _ = w.write_all(b"{\"v\":1,\"id\":2,\"ok\":true,\"result\":{\"panes\":{\"p-snap\":{\"locked\":true,\"epoch\":1}}}}\n").await;
            tokio::time::sleep(Duration::from_secs(2)).await;
        }
    });
    let gate = WsGate::new(WsGateConfig::new(core));
    let (tx, rx) = watch::channel(false);
    gate.spawn_core_subscriber(rx);
    tokio::time::sleep(Duration::from_millis(160)).await;
    assert!(gate.get_lock("p-snap").is_none());
    assert_eq!(gate.get_lock("p-delta").map(|l| l.epoch), Some(7));
    let _ = tx.send(true);
}

#[tokio::test]
async fn non_negotiable_5_human_input_immediate_then_throttled_200ms() {
    let tmp = TempDir::new().unwrap();
    let (ovisd, core) = (tmp.path().join("ovisd.sock"), tmp.path().join("core.sock"));
    spawn_ovisd_mock(ovisd.clone(), Arc::new(Mutex::new(Vec::new())), Arc::new(Mutex::new(Vec::new()))).await;
    let reports = Arc::new(Mutex::new(Vec::<String>::new()));
    let reports_c = Arc::clone(&reports);
    let core_listener = UnixListener::bind(&core).unwrap();
    tokio::spawn(async move {
        while let Ok((stream, _)) = core_listener.accept().await {
            let rep = Arc::clone(&reports_c);
            tokio::spawn(async move {
                let (r, mut w) = stream.into_split();
                let mut lines = BufReader::new(r).lines();
                while let Ok(Some(line)) = lines.next_line().await {
                    let Ok(v) = serde_json::from_str::<Value>(&line) else { continue };
                    match v["method"].as_str().unwrap_or("") {
                        "gate.reportHumanInput" => { rep.lock().unwrap().push(v["params"]["pane_id"].as_str().unwrap_or("").into()); let _ = w.write_all(b"{\"v\":1,\"id\":1,\"ok\":true,\"result\":{}}\n").await; break; }
                        "gate.events.subscribe" => { let _ = w.write_all(b"{\"v\":1,\"id\":1,\"ok\":true,\"result\":{}}\n").await; }
                        "gate.list" => { let _ = w.write_all(b"{\"v\":1,\"id\":2,\"ok\":true,\"result\":{\"panes\":{}}}\n").await; }
                        _ => {}
                    }
                }
            });
        }
    });
    let env = setup_webd(ovisd, core, "127.0.0.1:1".into(), tmp.path().join("node.sock"), WsOvisMode::Rust).await;
    let mut ws = connect_ws(env.addr, &env.drive_tok).await;
    ws.send(Message::Text(json!({"type":"input","pane_id":"pane-1","automatic":true,"text":"\x1b[1;2R"}).to_string().into())).await.unwrap();
    let _ = ws.next().await;
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert_eq!(reports.lock().unwrap().len(), 0);

    ws.send(Message::Text(json!({"type":"input","pane_id":"pane-1","text":"x"}).to_string().into())).await.unwrap();
    ws.send(Message::Text(json!({"type":"keys","pane_id":"pane-1","keys":["a"]}).to_string().into())).await.unwrap();
    let _ = ws.next().await;
    let _ = ws.next().await;
    tokio::time::sleep(Duration::from_millis(80)).await;
    assert_eq!(reports.lock().unwrap().len(), 1);

    tokio::time::sleep(Duration::from_millis(160)).await;
    ws.send(Message::Text(json!({"type":"insert","pane_id":"pane-1","text":"y"}).to_string().into())).await.unwrap();
    let _ = ws.next().await;
    tokio::time::sleep(Duration::from_millis(60)).await;
    assert_eq!(reports.lock().unwrap().len(), 2);
    let _ = env.shutdown_tx.send(true);
}

async fn spawn_identity_core(sock: PathBuf) {
    let listener = UnixListener::bind(&sock).unwrap();
    tokio::spawn(async move {
        use tokio::io::AsyncBufReadExt;
        while let Ok((stream, _)) = listener.accept().await {
            tokio::spawn(async move {
                let (r, mut w) = stream.into_split();
                let mut lines = tokio::io::BufReader::new(r).lines();
                if let Ok(Some(line)) = lines.next_line().await {
                    let req: Value = serde_json::from_str(&line).unwrap_or(Value::Null);
                    let id = req.get("id").cloned().unwrap_or(json!(1));
                    let method = req.get("method").and_then(Value::as_str).unwrap_or("");
                    if method == "hc.get" {
                        let term = req.pointer("/params/terminal").and_then(Value::as_str).unwrap_or("").trim();
                        let resp = json!({ "v": 1, "id": id, "ok": true, "result": { "fromCache": false, "terminal": { "address": term, "labels": {} } } });
                        let _ = w.write_all(format!("{resp}\n").as_bytes()).await;
                    }
                }
            });
        }
    });
}

#[tokio::test]
async fn non_negotiable_6_watch_and_subcli_readonly_blocked() {
    let tmp = TempDir::new().unwrap();
    let ovisd = tmp.path().join("ovisd.sock");
    let core = tmp.path().join("core.sock");
    let seen_ws = Arc::new(Mutex::new(Vec::new()));
    spawn_ovisd_mock(ovisd.clone(), Arc::clone(&seen_ws), Arc::new(Mutex::new(Vec::new()))).await;
    spawn_identity_core(core.clone()).await;
    let env = setup_webd(ovisd, core, "127.0.0.1:1".into(), tmp.path().join("node.sock"), WsOvisMode::Rust).await;

    let mut ws = connect_ws(env.addr, &env.watch_tok).await;
    ws.send(Message::Text(json!({"type":"input","pane_id":"pane-1","text":"hi"}).to_string().into())).await.unwrap();
    let err = tokio::time::timeout(Duration::from_secs(1), ws.next()).await.unwrap().unwrap().unwrap();
    assert_eq!(serde_json::from_str::<Value>(err.to_text().unwrap()).unwrap()["code"], "read_only");
    ws.send(Message::Text(json!({"type":"notice-answer","answer":{"id":"n1"}}).to_string().into())).await.unwrap();
    let err_na = tokio::time::timeout(Duration::from_secs(1), ws.next()).await.unwrap().unwrap().unwrap();
    assert_eq!(serde_json::from_str::<Value>(err_na.to_text().unwrap()).unwrap()["code"], "read_only");
    assert!(seen_ws.lock().unwrap().is_empty());
    let mut ws_drive = connect_ws(env.addr, &env.drive_tok).await;
    ws_drive.send(Message::Text(json!({"type":"notice-answer","answer":{"id":"n1"}}).to_string().into())).await.unwrap();
    tokio::time::sleep(Duration::from_millis(60)).await;
    assert!(seen_ws.lock().unwrap().iter().any(|s| s.contains("\"notice-answer\"")));

    let (st, b) = http_req(env.addr, Method::POST, "/api/pane/input", &[("cookie", &format!("chw_device={}", env.watch_tok))], Bytes::from_static(b"{\"pane_id\":\"pane-1\"}")).await;
    assert_eq!(st, StatusCode::FORBIDDEN);
    assert_eq!(serde_json::from_slice::<Value>(&b).unwrap()["code"], "forbidden_watch");

    env.gate.apply_gate_event(&json!({"type":"lock","pane_id":"sub-1","epoch":3,"reason":"subcli_readonly","read_only":true}));
    let (st2, b2) = http_req(env.addr, Method::POST, "/api/pane/input", &[("cookie", &format!("chw_device={}", env.drive_tok))], Bytes::from_static(b"{\"pane_id\":\"sub-1\",\"text\":\"x\"}")).await;
    assert_eq!(st2, StatusCode::LOCKED);
    assert_eq!(serde_json::from_slice::<Value>(&b2).unwrap()["code"], "subcli_readonly");
    let _ = env.shutdown_tx.send(true);
}

#[tokio::test]
async fn non_negotiable_7_http_write_guard_lossless_replay_and_limits() {
    let tmp = TempDir::new().unwrap();
    let ovisd = tmp.path().join("ovisd.sock");
    let core = tmp.path().join("core.sock");
    let seen_http = Arc::new(Mutex::new(Vec::new()));
    spawn_ovisd_mock(ovisd.clone(), Arc::new(Mutex::new(Vec::new())), Arc::clone(&seen_http)).await;
    spawn_identity_core(core.clone()).await;
    let env = setup_webd(ovisd, core, "127.0.0.1:1".into(), tmp.path().join("node.sock"), WsOvisMode::Rust).await;
    let cookie = format!("chw_device={}", env.drive_tok);

    let (st413, _) = http_req(env.addr, Method::POST, "/api/pane/input", &[("cookie", &cookie)], Bytes::from(vec![b'a'; 1024 * 1024 + 8])).await;
    assert_eq!(st413, StatusCode::PAYLOAD_TOO_LARGE);

    env.gate.apply_gate_event(&json!({"type":"lock","pane_id":"p1","epoch":1}));
    let (st423, b423) = http_req(env.addr, Method::POST, "/api/pane/input", &[("cookie", &cookie)], Bytes::from_static(b"{\"pane_id\":\"p1\"}")).await;
    assert_eq!(st423, StatusCode::LOCKED);
    assert_eq!(serde_json::from_slice::<Value>(&b423).unwrap()["code"], "mail_delivering");

    env.gate.apply_gate_event(&json!({"type":"unlock","pane_id":"p1"}));
    let exact = Bytes::from("  { \"pane_id\" : \"p1\", \"text\" : \"你好🚀\\nline2\" }  ");
    let (st200, _) = http_req(env.addr, Method::POST, "/api/pane/input", &[("cookie", &cookie)], exact.clone()).await;
    assert_eq!(st200, StatusCode::OK);
    assert_eq!(seen_http.lock().unwrap().last().unwrap().2, exact);
    let _ = env.shutdown_tx.send(true);
}

#[tokio::test]
async fn non_negotiable_8_mobile_app_routing_and_188_d1() {
    let tmp = TempDir::new().unwrap();
    let ovisd = tmp.path().join("ovisd.sock");
    spawn_ovisd_mock(ovisd.clone(), Arc::new(Mutex::new(Vec::new())), Arc::new(Mutex::new(Vec::new()))).await;

    let (open_addr, _) = spawn_tcp_ovis_mock(StatusCode::OK).await;
    let env_open = setup_webd(ovisd.clone(), tmp.path().join("no-core.sock"), open_addr.to_string(), tmp.path().join("node.sock"), WsOvisMode::Rust).await;
    let (st_open, b_open) = http_req(env_open.addr, Method::GET, "/api/pane/summary?pane=agy-1", &[("x-requested-with", "sh.ovis.app")], Bytes::new()).await;
    assert_eq!(st_open, StatusCode::FORBIDDEN);
    assert_eq!(serde_json::from_slice::<Value>(&b_open).unwrap()["code"], "native_app_ovis_auth_unverified");
    let _ = env_open.shutdown_tx.send(true);

    let (auth_addr, tcp_hits) = spawn_tcp_ovis_mock(StatusCode::UNAUTHORIZED).await;
    let agy_core_sock = tmp.path().join("agy-core.sock");
    let agy_core_listener = UnixListener::bind(&agy_core_sock).unwrap();
    tokio::spawn(async move {
        while let Ok((mut s, _)) = agy_core_listener.accept().await {
            use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
            let mut line = String::new();
            let mut r = BufReader::new(&mut s);
            if r.read_line(&mut line).await.unwrap_or(0) > 0 {
                let req: Value = serde_json::from_str(&line).unwrap_or(json!({}));
                let id = req.get("id").cloned().unwrap_or(json!(1));
                let resp = match req.pointer("/params/terminal").and_then(Value::as_str) {
                    Some("agy-main") => format!("{{\"v\":1,\"id\":{id},\"ok\":true,\"result\":{{\"fromCache\":false,\"terminal\":{{\"address\":\"agy-main\",\"status\":{{\"app\":\"antigravity\"}},\"labels\":{{}}}}}}}}\n"),
                    Some(_) => format!("{{\"v\":1,\"id\":{id},\"ok\":true,\"result\":{{\"fromCache\":false,\"terminal\":{{\"address\":\"codex-1\",\"status\":{{\"app\":\"codex\"}},\"labels\":{{}}}}}}}}\n"),
                    None => format!("{{\"v\":1,\"id\":{id},\"ok\":false,\"error\":{{\"code\":\"INVALID_PARAMS\",\"message\":\"missing terminal\"}}}}\n"),
                };
                let _ = r.get_mut().write_all(resp.as_bytes()).await;
            }
        }
    });
    let env_ok = setup_webd(ovisd, agy_core_sock, auth_addr.to_string(), tmp.path().join("node.sock"), WsOvisMode::Rust).await;
    let bearer_drive = format!("Bearer {}", env_ok.drive_tok);
    let (st_agy, b_agy) = http_req(env_ok.addr, Method::GET, "/api/pane/conversation/summaries?pane_id=agy-main", &[("x-requested-with", "sh.ovis.app"), ("authorization", &bearer_drive)], Bytes::new()).await;
    assert_eq!(st_agy, StatusCode::OK);
    let v_agy: Value = serde_json::from_slice(&b_agy).unwrap();
    assert_eq!((v_agy["via"].as_str(), v_agy["uri"].as_str(), v_agy["role"].as_str()), (Some("ovisd"), Some("/api/pane/summary?pane_id=agy-main"), Some("drive")));

    let (st_other, b_other) = http_req(env_ok.addr, Method::GET, "/api/pane/summary?pane_id=codex-1", &[("x-requested-with", "sh.ovis.app"), ("authorization", &bearer_drive)], Bytes::new()).await;
    assert_eq!(st_other, StatusCode::OK);
    assert_eq!(serde_json::from_slice::<Value>(&b_other).unwrap()["via"], "ovis7317");
    assert_eq!(tcp_hits.lock().unwrap().len(), 1);
    let _ = env_ok.shutdown_tx.send(true);
}

#[tokio::test]
async fn browser_routes_188_d2_pane_keys_and_node_switch() {
    let tmp = TempDir::new().unwrap();
    let claude_core_sock = tmp.path().join("claude-core.sock");
    let claude_core_listener = UnixListener::bind(&claude_core_sock).unwrap();
    tokio::spawn(async move {
        while let Ok((mut s, _)) = claude_core_listener.accept().await {
            use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
            let mut line = String::new();
            let mut r = BufReader::new(&mut s);
            if r.read_line(&mut line).await.unwrap_or(0) > 0 {
                let req: Value = serde_json::from_str(&line).unwrap_or(json!({}));
                let id = req.get("id").cloned().unwrap_or(json!(1));
                let resp = if req.pointer("/params/terminal").and_then(Value::as_str).is_some() {
                    format!("{{\"v\":1,\"id\":{id},\"ok\":true,\"result\":{{\"fromCache\":false,\"terminal\":{{\"address\":\"claude-1\",\"status\":{{\"app\":\"claude-code\"}},\"labels\":{{}}}}}}}}\n")
                } else {
                    format!("{{\"v\":1,\"id\":{id},\"ok\":false,\"error\":{{\"code\":\"INVALID_PARAMS\",\"message\":\"missing terminal\"}}}}\n")
                };
                let _ = r.get_mut().write_all(resp.as_bytes()).await;
            }
        }
    });
    let env = setup_webd(tmp.path().join("missing-ovisd.sock"), claude_core_sock, "127.0.0.1:1".into(), tmp.path().join("node.sock"), WsOvisMode::Rust).await;
    let cookie = format!("chw_device={}", env.drive_tok);

    assert_eq!(http_req(env.addr, Method::GET, "/sw.js", &[], Bytes::new()).await.0, StatusCode::NOT_FOUND);
    let (st_upd, b_upd) = http_req(env.addr, Method::POST, "/api/updates", &[("x-requested-with", "sh.ovis.app")], Bytes::new()).await;
    assert_eq!((st_upd, serde_json::from_slice::<Value>(&b_upd).unwrap()["code"].as_str()), (StatusCode::FORBIDDEN, Some("disabled_in_codinghub")));
    let (st_h, b_h) = http_req(env.addr, Method::GET, "/api/health", &[], Bytes::new()).await;
    assert_eq!((st_h, serde_json::from_slice::<Value>(&b_h).unwrap()["auth"]["reason"].as_str()), (StatusCode::OK, Some("pairing_required")));

    let (st_503, b_503) = http_req(env.addr, Method::GET, "/api/panes", &[("cookie", &cookie)], Bytes::new()).await;
    let s_503 = String::from_utf8_lossy(&b_503);
    assert_eq!(st_503, StatusCode::SERVICE_UNAVAILABLE);
    assert!(s_503.contains("ovisd_unavailable") && !s_503.contains("7318"));

    let (st_pk, b_pk) = http_req(env.addr, Method::POST, "/_portal/api/pane/keys", &[("cookie", &cookie), ("content-type", "application/json"), ("sec-fetch-site", "same-origin")], Bytes::from_static(b"{\"pane_id\":\"claude-1\"}")).await;
    assert_eq!((st_pk, serde_json::from_slice::<Value>(&b_pk).unwrap()["skipped"].as_bool()), (StatusCode::OK, Some(true)));
    let _ = env.shutdown_tx.send(true);

    let node_sock = tmp.path().join("node-fallback.sock");
    let node_listener = UnixListener::bind(&node_sock).unwrap();
    tokio::spawn(async move {
        if let Ok((stream, _)) = node_listener.accept().await {
            let svc = service_fn(|_: Request<Incoming>| async { Ok::<_, Infallible>(Response::new(Full::new(Bytes::from("from-node")))) });
            let _ = server_http1::Builder::new().serve_connection(TokioIo::new(stream), svc).await;
        }
    });
    let env_node = setup_webd(tmp.path().join("x.sock"), tmp.path().join("y.sock"), "127.0.0.1:1".into(), node_sock, WsOvisMode::Node).await;
    let (st_n, b_n) = http_req(env_node.addr, Method::GET, "/sw.js", &[], Bytes::new()).await;
    assert_eq!((st_n, b_n), (StatusCode::OK, Bytes::from_static(b"from-node")));
    let _ = env_node.shutdown_tx.send(true);
}

#[tokio::test]
async fn stage188_sessions_plugins_wiring_auth_and_404_never_fallthrough() {
    let tmp = TempDir::new().unwrap();
    let node_sock = tmp.path().join("node-unused.sock");
    let node_listener = UnixListener::bind(&node_sock).unwrap();
    let node_hits = Arc::new(Mutex::new(0usize));
    let node_hits_c = Arc::clone(&node_hits);
    tokio::spawn(async move {
        while let Ok((stream, _)) = node_listener.accept().await {
            let hits = Arc::clone(&node_hits_c);
            tokio::spawn(async move {
                let svc = service_fn(move |_: Request<Incoming>| {
                    let h = Arc::clone(&hits);
                    async move { *h.lock().unwrap() += 1; Ok::<_, Infallible>(Response::new(Full::new(Bytes::from("from-node")))) }
                });
                let _ = server_http1::Builder::new().serve_connection(TokioIo::new(stream), svc).await;
            });
        }
    });
    let env = setup_webd(tmp.path().join("o.sock"), tmp.path().join("c.sock"), "127.0.0.1:1".into(), node_sock.clone(), WsOvisMode::Rust).await;
    let cookie = format!("chw_device={}", env.drive_tok);
    for p in ["/_portal/api/sessions/preview", "/_portal/api/sessions/storage", "/_portal/api/plugins", "/_init/api/plugins", "/_portal/api/plugins/chat-feeds"] {
        assert_eq!(http_req(env.addr, Method::GET, p, &[], Bytes::new()).await.0, StatusCode::UNAUTHORIZED, "unauth {p}");
    }
    assert_eq!(http_req(env.addr, Method::GET, "/_portal/api/sessions/preview", &[("cookie", &cookie)], Bytes::new()).await.0, StatusCode::OK);
    assert_eq!(http_req(env.addr, Method::GET, "/_portal/api/sessions/storage", &[("cookie", &cookie)], Bytes::new()).await.0, StatusCode::BAD_REQUEST);
    assert_eq!(http_req(env.addr, Method::GET, "/_portal/api/plugins", &[("cookie", &cookie)], Bytes::new()).await.0, StatusCode::OK);
    assert_eq!(http_req(env.addr, Method::GET, "/_init/api/plugins", &[("cookie", &cookie)], Bytes::new()).await.0, StatusCode::OK);
    assert_eq!(http_req(env.addr, Method::GET, "/_portal/api/plugins/chat-feeds", &[("cookie", &cookie)], Bytes::new()).await.0, StatusCode::OK);
    for p in ["/_portal/plugins", "/_portal/plugins/unknown", "/_portal/api/plugins/unknown"] {
        let (st, body) = http_req(env.addr, Method::GET, p, &[("cookie", &cookie)], Bytes::new()).await;
        assert_eq!((st, serde_json::from_slice::<Value>(&body).unwrap()["code"].as_str()), (StatusCode::NOT_FOUND, Some("not_found")), "404 {p}");
    }
    assert_eq!(*node_hits.lock().unwrap(), 0, "rust mode must never fall through unmatched plugin routes to node");
    let _ = env.shutdown_tx.send(true);

    let env_node = setup_webd(tmp.path().join("o2.sock"), tmp.path().join("c2.sock"), "127.0.0.1:1".into(), node_sock, WsOvisMode::Node).await;
    assert_eq!(http_req(env_node.addr, Method::GET, "/_portal/plugins/unknown", &[], Bytes::new()).await.0, StatusCode::OK);
    assert_eq!(*node_hits.lock().unwrap(), 1);
    let _ = env_node.shutdown_tx.send(true);
}

#[tokio::test]
async fn c1569_panel_reaches_node_when_auth_panel_node_and_ws_ovis_rust() {
    let tmp = TempDir::new().unwrap();
    let (ovisd_sock, node_sock) = (tmp.path().join("ovisd.sock"), tmp.path().join("node.sock"));
    let ovisd_hits = Arc::new(Mutex::new(Vec::new()));
    spawn_ovisd_mock(ovisd_sock.clone(), Arc::new(Mutex::new(Vec::new())), Arc::clone(&ovisd_hits)).await;
    let node_listener = UnixListener::bind(&node_sock).unwrap();
    tokio::spawn(async move {
        while let Ok((stream, _)) = node_listener.accept().await {
            tokio::spawn(async move {
                let svc = service_fn(|_: Request<Incoming>| async { Ok::<_, Infallible>(Response::new(Full::new(Bytes::from("from-node")))) });
                let _ = server_http1::Builder::new().serve_connection(TokioIo::new(stream), svc).await;
            });
        }
    });
    let gate = WsGate::new(WsGateConfig { core_sock: tmp.path().join("no-core.sock"), heartbeat_timeout: Duration::from_secs(5), report_throttle: Duration::from_millis(200) });
    let (shutdown_tx, shutdown_rx) = watch::channel(false);
    let auth = Arc::new(AuthEngine::new(AuthConfig::from_env(&HashMap::new(), 0, "http://127.0.0.1:0".into(), false)));
    let ovis = Arc::new(OvisProxy::new(OvisProxyConfig { ovisd_sock, ovis_tcp_addr: "127.0.0.1:1".into(), core_sock: tmp.path().join("no-core.sock") }, Arc::clone(&gate)));
    let cfg = Arc::new(WebdConfig { upstream_sock: node_sock, web_dist_root: None, static_mode: StaticMode::Node, auth_panel_mode: AuthPanelMode::Node, auth: Some(auth), panel: None, shutdown_grace: Duration::from_secs(1), test_peer_ip_override: None });
    let bundle = Arc::new(WsOvisBundle { mode: WsOvisMode::Rust, ws_gate: Some(gate), ovis_proxy: Some(ovis), ..Default::default() });
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move { let _ = serve_with_ws_ovis(listener, cfg, bundle, shutdown_rx).await; });
    for p in ["/_panel", "/_panel/api/ping"] {
        let (st, body) = http_req(addr, Method::GET, p, &[], Bytes::new()).await;
        assert_eq!((st, body), (StatusCode::OK, Bytes::from_static(b"from-node")), "path {p}");
    }
    assert!(ovisd_hits.lock().unwrap().is_empty(), "panel must never reach ovisd");
    let _ = shutdown_tx.send(true);
}

#[tokio::test]
async fn c1574_node_only_paths_reach_node_and_never_ovisd() {
    let tmp = TempDir::new().unwrap();
    let (ovisd_sock, node_sock) = (tmp.path().join("ovisd.sock"), tmp.path().join("node.sock"));
    let ovisd_hits = Arc::new(Mutex::new(Vec::new()));
    spawn_ovisd_mock(ovisd_sock.clone(), Arc::new(Mutex::new(Vec::new())), Arc::clone(&ovisd_hits)).await;
    let node_listener = UnixListener::bind(&node_sock).unwrap();
    let node_hits = Arc::new(Mutex::new(Vec::new()));
    let node_hits_c = Arc::clone(&node_hits);
    tokio::spawn(async move {
        while let Ok((stream, _)) = node_listener.accept().await {
            let nh = Arc::clone(&node_hits_c);
            tokio::spawn(async move {
                let svc = service_fn(move |req: Request<Incoming>| {
                    let nh = Arc::clone(&nh);
                    async move {
                        let p = req.uri().path().to_string();
                        nh.lock().unwrap().push(p.clone());
                        Ok::<_, Infallible>(Response::new(Full::new(Bytes::from(format!("node:{p}")))))
                    }
                });
                let _ = server_http1::Builder::new().serve_connection(TokioIo::new(stream), svc).await;
            });
        }
    });
    let env = setup_webd(ovisd_sock, tmp.path().join("c.sock"), "127.0.0.1:1".into(), node_sock, WsOvisMode::Rust).await;
    let cases = [
        (Method::GET, "/api/rotate/capabilities"),
        (Method::GET, "/api/subcli/omp-models"),
        (Method::GET, "/api/subcli/worktrees"),
        (Method::POST, "/api/subcli/gc"),
        (Method::GET, "/portal"),
        (Method::GET, "/_portal/i18n.js"),
    ];
    let cookie = format!("chw_device={}", env.drive_tok);
    let node_expected = cases.len();
    for (method, path) in cases {
        let hdrs: &[(&str, &str)] = if method == Method::POST { &[("cookie", cookie.as_str())] } else { &[] };
        let (st, body) = http_req(env.addr, method.clone(), path, hdrs, Bytes::new()).await;
        assert_eq!((st, body), (StatusCode::OK, Bytes::from(format!("node:{path}"))), "{method} {path}");
    }
    assert!(ovisd_hits.lock().unwrap().is_empty(), "node-only paths must never reach ovisd: {:?}", *ovisd_hits.lock().unwrap());
    let node_before = node_hits.lock().unwrap().len();
    assert_eq!(node_before, node_expected, "node-only paths hit node");
    // Stage 230 removed /api/codinghub/ovis-route: unauth 401, authenticated -> ovisd (404), never node.
    let (st, _) = http_req(env.addr, Method::GET, "/api/codinghub/ovis-route", &[], Bytes::new()).await;
    assert_eq!(st, StatusCode::UNAUTHORIZED, "removed ovis-route unauth must be 401");
    assert!(ovisd_hits.lock().unwrap().is_empty(), "unauth removed route must not reach ovisd");
    let (st, _) = http_req(env.addr, Method::GET, "/api/codinghub/ovis-route", &[("cookie", cookie.as_str())], Bytes::new()).await;
    assert_eq!(st, StatusCode::NOT_FOUND, "removed ovis-route authenticated must 404 from ovisd");
    assert_eq!(node_hits.lock().unwrap().len(), node_before, "removed ovis-route must never reach node");
    assert!(ovisd_hits.lock().unwrap().iter().any(|(u, _, _)| u == "/api/codinghub/ovis-route"), "authenticated removed route should reach ovisd: {:?}", *ovisd_hits.lock().unwrap());
    let _ = env.shutdown_tx.send(true);
}

#[test]
fn c1590_default_ovisd_socket_matches_ovisd_with_and_without_xdg_runtime_dir() {
    use std::os::unix::fs::MetadataExt;
    let with_rt = HashMap::from([("XDG_RUNTIME_DIR".into(), "/tmp/ch-rt-test".into())]);
    assert_eq!(OvisProxyConfig::from_env(&with_rt, PathBuf::from("/c")).ovisd_sock, PathBuf::from("/tmp/ch-rt-test/codinghub-ovisd/ovisd.sock"));
    let uid = std::fs::metadata("/proc/self").unwrap().uid();
    assert_eq!(OvisProxyConfig::from_env(&HashMap::new(), PathBuf::from("/c")).ovisd_sock, PathBuf::from(format!("/tmp/codinghub-ovisd-{uid}/ovisd.sock")));
}

#[tokio::test]
async fn c1590_default_ovis_proxy_reaches_fake_backend_without_socket_env() {
    let tmp = TempDir::new().unwrap();
    let sock = tmp.path().join("codinghub-ovisd").join("ovisd.sock");
    std::fs::create_dir_all(sock.parent().unwrap()).unwrap();
    let hits = Arc::new(Mutex::new(Vec::new()));
    spawn_ovisd_mock(sock, Arc::new(Mutex::new(Vec::new())), Arc::clone(&hits)).await;
    let env_map = HashMap::from([("XDG_RUNTIME_DIR".into(), tmp.path().to_string_lossy().into_owned())]);
    let ovis_cfg = OvisProxyConfig::from_env(&env_map, tmp.path().join("no-core.sock"));
    let env = setup_webd(ovis_cfg.ovisd_sock, ovis_cfg.core_sock, "127.0.0.1:1".into(), tmp.path().join("no-node.sock"), WsOvisMode::Rust).await;
    let (st, _) = http_req(env.addr, Method::GET, "/_ovis/ping", &[], Bytes::new()).await;
    assert_eq!(st, StatusCode::OK, "expected fake ovisd response, not 503");
    assert!(hits.lock().unwrap().iter().any(|(u, _, _)| u == "/_ovis/ping"), "hits={:?}", *hits.lock().unwrap());
    let _ = env.shutdown_tx.send(true);
}
