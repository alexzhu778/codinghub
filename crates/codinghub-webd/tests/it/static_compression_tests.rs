use bytes::Bytes;
use codinghub_webd::proxy::{AuthPanelMode, WebdConfig, serve};
use codinghub_webd::static_dist::StaticMode;
use http::{Method, Request, StatusCode, header};
use http_body_util::{BodyExt, Full};
use hyper_util::rt::TokioIo;
use std::fs::{File, FileTimes};
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, SystemTime};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::watch;

async fn start_static_webd(dist: PathBuf) -> (SocketAddr, watch::Sender<bool>, tokio::task::JoinHandle<std::io::Result<()>>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let (tx, rx) = watch::channel(false);
    let cfg = WebdConfig {
        upstream_sock: PathBuf::new(),
        web_dist_root: Some(dist),
        static_mode: StaticMode::Rust,
        auth_panel_mode: AuthPanelMode::Node,
        auth: None,
        panel: None,
        shutdown_grace: Duration::from_secs(2),
        test_peer_ip_override: None,
    };
    let handle = tokio::spawn(serve(listener, Arc::new(cfg), rx));
    (addr, tx, handle)
}

async fn send(addr: SocketAddr, req: Request<Full<Bytes>>) -> (StatusCode, http::HeaderMap, Bytes) {
    let stream = TcpStream::connect(addr).await.unwrap();
    let (mut sender, conn) = hyper::client::conn::http1::handshake(TokioIo::new(stream)).await.unwrap();
    tokio::spawn(async move { let _ = conn.await; });
    let resp = sender.send_request(req).await.unwrap();
    let (st, hdrs) = (resp.status(), resp.headers().clone());
    let body = resp.into_body().collect().await.unwrap().to_bytes();
    (st, hdrs, body)
}

fn set_mtime(path: &Path, t: SystemTime) {
    let f = File::options().write(true).open(path).unwrap();
    f.set_times(FileTimes::new().set_modified(t)).unwrap();
}

#[tokio::test]
async fn s231_static_precompressed_negotiation_edge_cases_and_security() {
    let tmp = tempfile::tempdir().unwrap();
    let dist = tmp.path().join("web").join("dist");
    std::fs::create_dir_all(dist.join("assets")).unwrap();

    let raw_js = "console.log('codinghub-payload');\n".repeat(80);
    let br_bytes = b"BR_FAKE_SMALLER_PAYLOAD".to_vec();
    let gz_bytes = b"GZ_FAKE_SMALLER_PAYLOAD_2".to_vec();
    let now = SystemTime::now();
    let older = now - Duration::from_secs(60);

    std::fs::write(dist.join("index.html"), "<!doctype html><title>CH</title>").unwrap();
    std::fs::write(dist.join("assets/app.js"), &raw_js).unwrap();
    std::fs::write(dist.join("assets/app.js.br"), &br_bytes).unwrap();
    std::fs::write(dist.join("assets/app.js.gz"), &gz_bytes).unwrap();
    set_mtime(&dist.join("assets/app.js"), now);
    set_mtime(&dist.join("assets/app.js.br"), now);
    set_mtime(&dist.join("assets/app.js.gz"), now);

    // Stale sidecar: .br older than original
    std::fs::write(dist.join("assets/stale.js"), &raw_js).unwrap();
    std::fs::write(dist.join("assets/stale.js.br"), &br_bytes).unwrap();
    set_mtime(&dist.join("assets/stale.js"), now);
    set_mtime(&dist.join("assets/stale.js.br"), older);

    // No sidecars at all (baseline uncompressed behavior)
    std::fs::write(dist.join("assets/plain.js"), &raw_js).unwrap();

    let dist = std::fs::canonicalize(dist).unwrap();
    let (addr, tx, handle) = start_static_webd(dist).await;

    // 1. Baseline: no Accept-Encoding -> original exact bytes & length, Vary set
    let (st, hdrs, body) = send(addr, Request::get("/assets/app.js").body(Full::new(Bytes::new())).unwrap()).await;
    assert_eq!(st, StatusCode::OK);
    assert!(hdrs.get(header::CONTENT_ENCODING).is_none());
    assert_eq!(hdrs.get(header::VARY).unwrap(), "Accept-Encoding");
    assert_eq!(hdrs.get(header::CONTENT_TYPE).unwrap(), "application/javascript; charset=utf-8");
    assert_eq!(hdrs.get(header::CACHE_CONTROL).unwrap(), "public, max-age=31536000, immutable");
    assert_eq!(body.as_ref(), raw_js.as_bytes());

    // 1b. No sidecars even with Accept-Encoding: br -> original size
    let (st, hdrs, body) = send(addr, Request::get("/assets/plain.js").header(header::ACCEPT_ENCODING, "br, gzip").body(Full::new(Bytes::new())).unwrap()).await;
    assert_eq!(st, StatusCode::OK);
    assert!(hdrs.get(header::CONTENT_ENCODING).is_none());
    assert_eq!(body.len(), raw_js.len());

    // 2. Accept-Encoding: gzip, br -> prefers br, preserves Content-Type & Cache-Control
    let (st, hdrs, body) = send(addr, Request::get("/assets/app.js").header(header::ACCEPT_ENCODING, "gzip, deflate, br").body(Full::new(Bytes::new())).unwrap()).await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(hdrs.get(header::CONTENT_ENCODING).unwrap(), "br");
    assert_eq!(hdrs.get(header::VARY).unwrap(), "Accept-Encoding");
    assert_eq!(hdrs.get(header::CONTENT_TYPE).unwrap(), "application/javascript; charset=utf-8");
    assert_eq!(hdrs.get(header::CACHE_CONTROL).unwrap(), "public, max-age=31536000, immutable");
    assert_eq!(body.as_ref(), br_bytes.as_slice());

    // 3. q=0 rejects br -> falls back to gzip
    let (st, hdrs, body) = send(addr, Request::get("/assets/app.js").header(header::ACCEPT_ENCODING, "br;q=0, gzip;q=1").body(Full::new(Bytes::new())).unwrap()).await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(hdrs.get(header::CONTENT_ENCODING).unwrap(), "gzip");
    assert_eq!(body.as_ref(), gz_bytes.as_slice());

    // 4. q=0 rejects both -> serves uncompressed original
    let (st, hdrs, body) = send(addr, Request::get("/assets/app.js").header(header::ACCEPT_ENCODING, "br;q=0, gzip;q=0").body(Full::new(Bytes::new())).unwrap()).await;
    assert_eq!(st, StatusCode::OK);
    assert!(hdrs.get(header::CONTENT_ENCODING).is_none());
    assert_eq!(body.as_ref(), raw_js.as_bytes());

    // 5. Accept-Encoding: * -> prefers br
    let (st, hdrs, body) = send(addr, Request::get("/assets/app.js").header(header::ACCEPT_ENCODING, "*").body(Full::new(Bytes::new())).unwrap()).await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(hdrs.get(header::CONTENT_ENCODING).unwrap(), "br");
    assert_eq!(body.as_ref(), br_bytes.as_slice());

    // 6. HEAD with Accept-Encoding: br -> empty body, compressed Content-Length & headers
    let (st, hdrs, body) = send(addr, Request::builder().method(Method::HEAD).uri("/assets/app.js").header(header::ACCEPT_ENCODING, "br").body(Full::new(Bytes::new())).unwrap()).await;
    assert_eq!(st, StatusCode::OK);
    assert!(body.is_empty());
    assert_eq!(hdrs.get(header::CONTENT_ENCODING).unwrap(), "br");
    assert_eq!(hdrs.get(header::VARY).unwrap(), "Accept-Encoding");
    assert_eq!(hdrs.get(header::CONTENT_LENGTH).unwrap(), br_bytes.len().to_string().as_str());

    // 7. Stale sidecar (mtime < original) -> falls back to original
    let (st, hdrs, body) = send(addr, Request::get("/assets/stale.js").header(header::ACCEPT_ENCODING, "br").body(Full::new(Bytes::new())).unwrap()).await;
    assert_eq!(st, StatusCode::OK);
    assert!(hdrs.get(header::CONTENT_ENCODING).is_none());
    assert_eq!(body.as_ref(), raw_js.as_bytes());

    // 8. Direct request to .br / .gz -> 404 Not Found
    for direct in ["/assets/app.js.br", "/assets/app.js.gz"] {
        let (st, _, _) = send(addr, Request::get(direct).body(Full::new(Bytes::new())).unwrap()).await;
        assert_eq!(st, StatusCode::NOT_FOUND, "direct {direct} must return 404");
    }

    // 9. Path traversal with .br -> still 403 Forbidden (security check runs before 404)
    let (st, _, _) = send(addr, Request::get("/assets/../../etc/passwd.br").body(Full::new(Bytes::new())).unwrap()).await;
    assert_eq!(st, StatusCode::FORBIDDEN);

    let _ = tx.send(true);
    let _ = handle.await;
}
