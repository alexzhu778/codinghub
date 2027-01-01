use bytes::Bytes;
use codinghub_webd::proxy::{AuthPanelMode, WebdConfig, serve};
use codinghub_webd::static_dist::StaticMode;
use futures_util::{SinkExt, StreamExt};
use http::{Request, Response, StatusCode, header};
use http_body_util::{BodyExt, Full, StreamBody, combinators::BoxBody};
use hyper::body::{Frame, Incoming};
use hyper::server::conn::http1 as server_http1;
use hyper::service::service_fn;
use hyper_util::rt::TokioIo;
use serde_json::{Value, json};
use std::convert::Infallible;
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream, UnixListener};
use tokio::sync::{mpsc, oneshot, watch};
use tokio_tungstenite::tungstenite::{Message, client::IntoClientRequest};

type TestBody = BoxBody<Bytes, Infallible>;
fn full_body(data: impl Into<Bytes>) -> TestBody {
    Full::new(data.into()).boxed()
}

fn make_web_dist(dir: &Path) -> PathBuf {
    let dist = dir.join("web").join("dist");
    std::fs::create_dir_all(dist.join("assets")).unwrap();
    std::fs::write(dist.join("index.html"), "<!doctype html><title>DESKTOP</title>").unwrap();
    std::fs::write(dist.join("assets").join("app.js"), "console.log('ok');").unwrap();
    std::fs::write(dist.join("favicon.ico"), b"ICO").unwrap();
    std::fs::canonicalize(dist).unwrap()
}

struct TestWebd {
    addr: SocketAddr,
    shutdown_tx: watch::Sender<bool>,
    handle: tokio::task::JoinHandle<std::io::Result<()>>,
}

impl TestWebd {
    async fn start(cfg: WebdConfig) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let (shutdown_tx, shutdown_rx) = watch::channel(false);
        let handle = tokio::spawn(serve(listener, Arc::new(cfg), shutdown_rx));
        Self { addr, shutdown_tx, handle }
    }

    async fn stop(self) -> Duration {
        let t0 = Instant::now();
        let _ = self.shutdown_tx.send(true);
        let res = tokio::time::timeout(Duration::from_secs(4), self.handle)
            .await
            .expect("webd shutdown timeout")
            .unwrap();
        assert!(res.is_ok());
        t0.elapsed()
    }
}

fn webd_cfg(sock: PathBuf, dist: Option<PathBuf>, static_mode: StaticMode, peer: Option<IpAddr>) -> WebdConfig {
    WebdConfig {
        upstream_sock: sock,
        web_dist_root: dist,
        static_mode,
        auth_panel_mode: AuthPanelMode::Node,
        auth: None,
        panel: None,
        shutdown_grace: Duration::from_secs(3),
        test_peer_ip_override: peer,
    }
}

async fn send_http(addr: SocketAddr, req: Request<Full<Bytes>>) -> (StatusCode, http::HeaderMap, Bytes) {
    let stream = TcpStream::connect(addr).await.unwrap();
    let (mut sender, conn) = hyper::client::conn::http1::handshake(TokioIo::new(stream)).await.unwrap();
    tokio::spawn(async move { let _ = conn.await; });
    let resp = sender.send_request(req).await.unwrap();
    let (st, hdrs) = (resp.status(), resp.headers().clone());
    let body = resp.into_body().collect().await.unwrap().to_bytes();
    (st, hdrs, body)
}

async fn spawn_http_upstream(
    sock: PathBuf,
    seen_peers: Arc<Mutex<Vec<Vec<String>>>>,
    sse_gate: Arc<Mutex<Option<oneshot::Receiver<()>>>>,
) -> tokio::task::JoinHandle<()> {
    let listener = UnixListener::bind(&sock).unwrap();
    tokio::spawn(async move {
        while let Ok((stream, _)) = listener.accept().await {
            let (peers, gate) = (Arc::clone(&seen_peers), Arc::clone(&sse_gate));
            tokio::spawn(async move {
                let svc = service_fn(move |req: Request<Incoming>| {
                    let (peers, gate) = (Arc::clone(&peers), Arc::clone(&gate));
                    async move {
                        let peer_vals: Vec<String> = req
                            .headers()
                            .get_all("x-codinghub-peer")
                            .iter()
                            .filter_map(|v| v.to_str().ok().map(String::from))
                            .collect();
                        peers.lock().unwrap().push(peer_vals.clone());
                        let path = req.uri().path().to_string();
                        let query = req.uri().query().unwrap_or("").to_string();
                        let method = req.method().to_string();
                        if path == "/sse" {
                            let (tx, mut rx) = mpsc::channel::<Result<Frame<Bytes>, Infallible>>(4);
                            let gate_rx = gate.lock().unwrap().take();
                            tokio::spawn(async move {
                                let _ = tx.send(Ok(Frame::data(Bytes::from_static(b"data: chunk-1\n\n")))).await;
                                if let Some(rx_gate) = gate_rx {
                                    let _ = rx_gate.await;
                                    let _ = tx.send(Ok(Frame::data(Bytes::from_static(b"data: chunk-2\n\n")))).await;
                                } else {
                                    std::future::pending::<()>().await;
                                }
                            });
                            let stream = futures_util::stream::poll_fn(move |cx| rx.poll_recv(cx));
                            return Ok::<_, Infallible>(
                                Response::builder()
                                    .status(StatusCode::OK)
                                    .header(header::CONTENT_TYPE, "text/event-stream")
                                    .header(header::CACHE_CONTROL, "no-cache")
                                    .body(BodyExt::boxed(StreamBody::new(stream)))
                                    .unwrap(),
                            );
                        }
                        let req_body = req.into_body().collect().await.unwrap().to_bytes();
                        let payload = json!({
                            "upstream": true, "method": method, "path": path,
                            "query": query, "peers": peer_vals,
                            "body": String::from_utf8_lossy(&req_body),
                        })
                        .to_string();
                        Ok(Response::builder()
                            .status(StatusCode::OK)
                            .header(header::CONTENT_TYPE, "application/json")
                            .header(header::SET_COOKIE, "a=1; Path=/")
                            .header(header::SET_COOKIE, "b=2; Path=/")
                            .body(full_body(payload))
                            .unwrap())
                    }
                });
                let _ = server_http1::Builder::new().serve_connection(TokioIo::new(stream), svc).await;
            });
        }
    })
}

#[tokio::test]
async fn normal_http_forwarding_and_static_serving() {
    let tmp = tempfile::tempdir().unwrap();
    let dist = make_web_dist(tmp.path());
    let sock = tmp.path().join("node.sock");
    let peers = Arc::new(Mutex::new(Vec::new()));
    let _up = spawn_http_upstream(sock.clone(), Arc::clone(&peers), Arc::new(Mutex::new(None))).await;
    let webd = TestWebd::start(webd_cfg(sock.clone(), Some(dist.clone()), StaticMode::Rust, None)).await;

    // 1. Static root `/` -> index.html + no-cache
    let (st, hdrs, body) = send_http(webd.addr, Request::get("/").body(Full::new(Bytes::new())).unwrap()).await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(hdrs.get(header::CACHE_CONTROL).unwrap(), "no-cache");
    assert_eq!(body.as_ref(), b"<!doctype html><title>DESKTOP</title>");

    // 2. HEAD / -> empty body with exact Content-Length
    let (st, hdrs, body) = send_http(webd.addr, Request::head("/").body(Full::new(Bytes::new())).unwrap()).await;
    assert_eq!(st, StatusCode::OK);
    assert!(body.is_empty());
    assert_eq!(hdrs.get(header::CONTENT_LENGTH).unwrap(), &b"<!doctype html><title>DESKTOP</title>".len().to_string());

    // 3. Static /assets/app.js -> immutable
    let (st, hdrs, body) = send_http(webd.addr, Request::get("/assets/app.js").body(Full::new(Bytes::new())).unwrap()).await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(hdrs.get(header::CACHE_CONTROL).unwrap(), "public, max-age=31536000, immutable");
    assert_eq!(body.as_ref(), b"console.log('ok');");

    // 4. Static traversal -> 403
    let (st, _, _) = send_http(webd.addr, Request::get("/assets/../../etc/passwd").body(Full::new(Bytes::new())).unwrap()).await;
    assert_eq!(st, StatusCode::FORBIDDEN);

    // 5. Missing static path `/portal` falls through to Node upstream (NOT 404) + multi Set-Cookie
    let (st, hdrs, body) = send_http(
        webd.addr,
        Request::post("/portal?x=1").body(Full::new(Bytes::from_static(b"hello-node"))).unwrap(),
    ).await;
    assert_eq!(st, StatusCode::OK);
    let cookies: Vec<&str> = hdrs.get_all(header::SET_COOKIE).iter().map(|v| v.to_str().unwrap()).collect();
    assert_eq!(cookies, vec!["a=1; Path=/", "b=2; Path=/"]);
    let v: Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(v["upstream"], true);
    assert_eq!(v["method"], "POST");
    assert_eq!(v["query"], "x=1");
    assert_eq!(v["body"], "hello-node");
    webd.stop().await;

    // 6. CODINGHUB_WEBD_STATIC=node disables Rust static and forwards `/` to upstream
    let webd_node = TestWebd::start(webd_cfg(sock, Some(dist), StaticMode::from_env_str(Some("node")), None)).await;
    let (st, _, body) = send_http(webd_node.addr, Request::get("/").body(Full::new(Bytes::new())).unwrap()).await;
    assert_eq!(st, StatusCode::OK);
    let v: Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(v["upstream"], true);
    assert_eq!(v["path"], "/");
    webd_node.stop().await;
}

#[tokio::test]
async fn streaming_sse_response_no_buffering() {
    let tmp = tempfile::tempdir().unwrap();
    let sock = tmp.path().join("sse.sock");
    let (gate_tx, gate_rx) = oneshot::channel();
    let _up = spawn_http_upstream(sock.clone(), Arc::new(Mutex::new(Vec::new())), Arc::new(Mutex::new(Some(gate_rx)))).await;
    let webd = TestWebd::start(webd_cfg(sock, None, StaticMode::Rust, None)).await;

    let stream = TcpStream::connect(webd.addr).await.unwrap();
    let (mut sender, conn) = hyper::client::conn::http1::handshake(TokioIo::new(stream)).await.unwrap();
    tokio::spawn(async move { let _ = conn.await; });
    let mut resp = sender.send_request(Request::get("/sse").body(Full::new(Bytes::new())).unwrap()).await.unwrap();
    assert_eq!(resp.status(), StatusCode::OK);

    // Must receive chunk-1 BEFORE releasing gate_tx (proves zero buffering)
    let first = tokio::time::timeout(Duration::from_secs(2), resp.body_mut().frame())
        .await.expect("chunk-1 must arrive immediately").unwrap().unwrap().into_data().unwrap();
    assert_eq!(first.as_ref(), b"data: chunk-1\n\n");

    let _ = gate_tx.send(());
    let second = tokio::time::timeout(Duration::from_secs(2), resp.body_mut().frame())
        .await.expect("chunk-2 must arrive after gate").unwrap().unwrap().into_data().unwrap();
    assert_eq!(second.as_ref(), b"data: chunk-2\n\n");
    webd.stop().await;
}

#[tokio::test]
async fn websocket_70kb_bidirectional_and_peer_sanitization() {
    let tmp = tempfile::tempdir().unwrap();
    let sock = tmp.path().join("ws.sock");
    let ws_seen_peers = Arc::new(Mutex::new(Vec::<String>::new()));
    let peers_clone = Arc::clone(&ws_seen_peers);

    let listener = UnixListener::bind(&sock).unwrap();
    tokio::spawn(async move {
        while let Ok((uds, _)) = listener.accept().await {
            let peers_clone = Arc::clone(&peers_clone);
            tokio::spawn(async move {
                #[allow(clippy::result_large_err)]
                let cb = |req: &tokio_tungstenite::tungstenite::handshake::server::Request,
                          resp: tokio_tungstenite::tungstenite::handshake::server::Response| {
                    *peers_clone.lock().unwrap() = req.headers().get_all("x-codinghub-peer")
                        .iter().filter_map(|v| v.to_str().ok().map(String::from)).collect();
                    Ok(resp)
                };
                if let Ok(mut ws) = tokio_tungstenite::accept_hdr_async(uds, cb).await {
                    while let Some(Ok(msg)) = ws.next().await {
                        if msg.is_text() || msg.is_binary() {
                            if ws.send(msg).await.is_err() { break; }
                        } else if msg.is_close() {
                            break;
                        }
                    }
                }
            });
        }
    });

    let webd = TestWebd::start(webd_cfg(sock, None, StaticMode::Rust, None)).await;
    let mut req = format!("ws://{}/ws/pty", webd.addr).into_client_request().unwrap();
    req.headers_mut().append("X-CodingHub-Peer", "10.9.9.9".parse().unwrap());
    req.headers_mut().append("x-codinghub-peer", "192.168.1.1".parse().unwrap());

    let (mut ws, _) = tokio_tungstenite::connect_async(req).await.expect("ws connect");
    assert_eq!(*ws_seen_peers.lock().unwrap(), vec!["127.0.0.1".to_string()]);

    let big_text = "A".repeat(72 * 1024);
    ws.send(Message::Text(big_text.clone().into())).await.unwrap();
    assert_eq!(ws.next().await.unwrap().unwrap().into_text().unwrap().as_str(), big_text.as_str());

    let big_bin: Vec<u8> = (0..(72 * 1024)).map(|i| (i % 251) as u8).collect();
    ws.send(Message::Binary(big_bin.clone().into())).await.unwrap();
    assert_eq!(ws.next().await.unwrap().unwrap().into_data().as_ref(), big_bin.as_slice());

    let _ = ws.close(None).await;
    webd.stop().await;
}

#[tokio::test]
async fn forged_peer_stripped_internal_403_and_malformed_paths() {
    let tmp = tempfile::tempdir().unwrap();
    let sock = tmp.path().join("sec.sock");
    let peers = Arc::new(Mutex::new(Vec::new()));
    let _up = spawn_http_upstream(sock.clone(), Arc::clone(&peers), Arc::new(Mutex::new(None))).await;

    let ext_ip = IpAddr::V4(Ipv4Addr::new(203, 0, 113, 5));
    let webd = TestWebd::start(webd_cfg(sock, None, StaticMode::Rust, Some(ext_ip))).await;

    // 1. Forged x-codinghub-peer stripped & replaced with real peer IP
    let req = Request::get("/api/ping")
        .header("X-CodingHub-Peer", "127.0.0.1")
        .header("x-codinghub-peer", "::1")
        .body(Full::new(Bytes::new())).unwrap();
    let (st, _, body) = send_http(webd.addr, req).await;
    assert_eq!(st, StatusCode::OK);
    let v: Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(v["peers"], json!(["203.0.113.5"]));

    // 2. External access to /_internal/* -> 403, never forwarded to upstream
    let before = peers.lock().unwrap().len();
    let (st, _, body) = send_http(
        webd.addr,
        Request::post("/_internal/mail/system-now")
            .header("x-codinghub-peer", "127.0.0.1")
            .body(Full::new(Bytes::new())).unwrap(),
    ).await;
    assert_eq!(st, StatusCode::FORBIDDEN);
    assert_eq!(serde_json::from_slice::<Value>(&body).unwrap(), json!({ "ok": false, "code": "forbidden" }));
    assert_eq!(peers.lock().unwrap().len(), before);

    // 3. Malformed paths -> 400 invalid_path
    for bad in ["//api/health", "/%61pi/health", "/API/health", "/_PORTAL/health", "/%ZZ"] {
        let mut raw = TcpStream::connect(webd.addr).await.unwrap();
        let req_bytes = format!("GET {bad} HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n");
        raw.write_all(req_bytes.as_bytes()).await.unwrap();
        let mut resp = String::new();
        raw.read_to_string(&mut resp).await.unwrap();
        assert!(resp.starts_with("HTTP/1.1 400"), "path={bad} resp={resp}");
        assert!(resp.contains("\"code\":\"invalid_path\""), "path={bad} resp={resp}");
    }
    webd.stop().await;
}

#[tokio::test]
async fn mobile_ovis_app_root_bypasses_desktop_static() {
    let tmp = tempfile::tempdir().unwrap();
    let dist = make_web_dist(tmp.path());
    let sock = tmp.path().join("mobile.sock");
    let _up = spawn_http_upstream(sock.clone(), Arc::new(Mutex::new(Vec::new())), Arc::new(Mutex::new(None))).await;
    let webd = TestWebd::start(webd_cfg(sock, Some(dist), StaticMode::Rust, None)).await;

    for req in [
        Request::get("/").header("X-Requested-With", "Sh.Ovis.App").body(Full::new(Bytes::new())).unwrap(),
        Request::get("/").header(header::COOKIE, "theme=dark; ch_native_app=1").body(Full::new(Bytes::new())).unwrap(),
    ] {
        let (st, _, body) = send_http(webd.addr, req).await;
        assert_eq!(st, StatusCode::OK);
        let v: Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(v["upstream"], true);
        assert_eq!(v["path"], "/");
    }
    webd.stop().await;
}

#[tokio::test]
async fn graceful_shutdown_within_3s_with_active_long_lived_connections() {
    let tmp = tempfile::tempdir().unwrap();
    let sock = tmp.path().join("shutdown.sock");
    let _up = spawn_http_upstream(sock.clone(), Arc::new(Mutex::new(Vec::new())), Arc::new(Mutex::new(None))).await;
    let webd = TestWebd::start(webd_cfg(sock, None, StaticMode::Rust, None)).await;

    let stream = TcpStream::connect(webd.addr).await.unwrap();
    let (mut sender, conn) = hyper::client::conn::http1::handshake(TokioIo::new(stream)).await.unwrap();
    tokio::spawn(async move { let _ = conn.await; });
    let mut sse_resp = sender.send_request(Request::get("/sse").body(Full::new(Bytes::new())).unwrap()).await.unwrap();
    let first = sse_resp.body_mut().frame().await.unwrap().unwrap().into_data().unwrap();
    assert_eq!(first.as_ref(), b"data: chunk-1\n\n");

    let elapsed = webd.stop().await;
    assert!(elapsed < Duration::from_secs(3), "webd shutdown exceeded 3s: {elapsed:?}");
}

#[tokio::test]
async fn accept_error_backoff_sleeps_50ms_and_wakes_on_shutdown() {
    let (tx, mut rx) = watch::channel(false);
    let t0 = Instant::now();
    assert!(!codinghub_webd::proxy::accept_error_backoff(&mut rx).await);
    assert!(t0.elapsed() >= Duration::from_millis(45));

    let t1 = Instant::now();
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(5)).await;
        let _ = tx.send(true);
    });
    assert!(codinghub_webd::proxy::accept_error_backoff(&mut rx).await);
    assert!(t1.elapsed() < Duration::from_millis(45));
}

#[tokio::test]
async fn websocket_upgrade_on_root_bypasses_static_and_bad_upgrade_returns_bare_400() {
    let tmp = tempfile::tempdir().unwrap();
    let dist = make_web_dist(tmp.path());
    let sock = tmp.path().join("ws-root.sock");
    let listener = UnixListener::bind(&sock).unwrap();
    tokio::spawn(async move { if let Ok((u, _)) = listener.accept().await { let _ = tokio_tungstenite::accept_async(u).await; } });
    let webd = TestWebd::start(webd_cfg(sock, Some(dist), StaticMode::Rust, None)).await;

    let mut ws = TcpStream::connect(webd.addr).await.unwrap();
    ws.write_all(b"GET / HTTP/1.1\r\nHost: localhost\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\nSec-WebSocket-Version: 13\r\n\r\n").await.unwrap();
    let mut buf = vec![0u8; 512];
    let n = ws.read(&mut buf).await.unwrap();
    assert!(String::from_utf8_lossy(&buf[..n]).starts_with("HTTP/1.1 101 "));

    let mut bad = TcpStream::connect(webd.addr).await.unwrap();
    bad.write_all(b"GET //bad HTTP/1.1\r\nHost: localhost\r\nUpgrade: websocket\r\nConnection: Upgrade\r\n\r\n").await.unwrap();
    let mut resp = String::new();
    bad.read_to_string(&mut resp).await.unwrap();
    assert!(resp.starts_with("HTTP/1.1 400"));
    assert!(resp.to_ascii_lowercase().contains("connection: close"));
    assert!(resp.ends_with("\r\n\r\n"));
    webd.stop().await;
}

#[tokio::test]
async fn c1597_no_node_fallback_returns_404_never_503() {
    let webd = TestWebd::start(webd_cfg(PathBuf::new(), None, StaticMode::Rust, None)).await;
    for path in ["/portal", "/_portal/i18n.js", "/_init/api/scaffold", "/_init/api/watchdogs", "/_init/api/subcli/omp-models", "/_init/unknown"] {
        let (st, _, body) = send_http(webd.addr, Request::get(path).body(Full::new(Bytes::new())).unwrap()).await;
        assert_eq!(st, StatusCode::NOT_FOUND, "path {path} returned {st} instead of 404");
        assert!(String::from_utf8_lossy(&body).contains("\"not_found\""), "path {path} body={}", String::from_utf8_lossy(&body));
    }
    webd.stop().await;
}
