use bytes::Bytes;
use codinghub_webd::auth::{AuthConfig, AuthEngine, sha256_hex};
use codinghub_webd::core_forwards::{
    CoreForwards, is_core_forward_route, normalize_init_subpath, redact_mail_state_for_watch,
    watch_reject_code,
};
use codinghub_webd::runtime_status::handle_runtime_status;
use codinghub_webd::static_dist::RespBody;
use http::{Method, Request, Response, StatusCode, header};
use http_body_util::{BodyExt, Full};
use hyper::body::Incoming;
use hyper::server::conn::http1;
use hyper::service::service_fn;
use hyper_util::rt::TokioIo;
use serde_json::{Value, json};
use std::collections::HashMap;
use std::convert::Infallible;
use std::net::{IpAddr, Ipv4Addr};
use std::sync::Arc;
use tempfile::TempDir;
use tokio::net::{TcpListener, TcpStream};

async fn send_to_service_with_host<F, Fut>(
    handler: F,
    method: Method,
    uri: &str,
    host: Option<&str>,
    headers: &[(&str, &str)],
    body: &str,
) -> (StatusCode, Value)
where
    F: FnOnce(Request<Incoming>) -> Fut + Send + 'static,
    Fut: std::future::Future<Output = Response<RespBody>> + Send,
{
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let opt = Arc::new(std::sync::Mutex::new(Some(handler)));
    let server = tokio::spawn(async move {
        let (tcp, _) = listener.accept().await.unwrap();
        let _ = http1::Builder::new()
            .serve_connection(
                TokioIo::new(tcp),
                service_fn(move |req: Request<Incoming>| {
                    let f = opt.lock().unwrap().take().unwrap();
                    async move { Ok::<_, Infallible>(f(req).await) }
                }),
            )
            .await;
    });
    let tcp = TcpStream::connect(addr).await.unwrap();
    let (mut sender, conn) = hyper::client::conn::http1::handshake(TokioIo::new(tcp)).await.unwrap();
    tokio::spawn(async move { let _ = conn.await; });
    let mut b = Request::builder()
        .method(method)
        .uri(uri)
        .header(header::HOST, host.map(String::from).unwrap_or_else(|| addr.to_string()));
    for (k, v) in headers {
        b = b.header(*k, *v);
    }
    let req = b.body(Full::new(Bytes::from(body.to_string()))).unwrap();
    let resp = sender.send_request(req).await.unwrap();
    let status = resp.status();
    let bytes = resp.into_body().collect().await.unwrap().to_bytes();
    drop(sender);
    let _ = server.await;
    (status, serde_json::from_slice(&bytes).unwrap_or(Value::Null))
}

async fn send_to_service<F, Fut>(
    handler: F,
    method: Method,
    uri: &str,
    headers: &[(&str, &str)],
    body: &str,
) -> (StatusCode, Value)
where
    F: FnOnce(Request<Incoming>) -> Fut + Send + 'static,
    Fut: std::future::Future<Output = Response<RespBody>> + Send,
{
    send_to_service_with_host(handler, method, uri, None, headers, body).await
}

fn make_test_auth_with_devices(tmp: &TempDir) -> Arc<AuthEngine> {
    let devices_file = tmp.path().join("devices.json");
    let devices = json!({
        "version": 1,
        "devices": [
            {
                "id": "d-drive",
                "label": "drive",
                "role": "drive",
                "token_hash": sha256_hex("tok-drive"),
                "created_at": "2026-01-01T00:00:00.000Z",
                "last_seen_at": "2026-01-01T00:00:00.000Z",
                "source": "codinghub"
            },
            {
                "id": "d-watch",
                "label": "watch",
                "role": "watch",
                "token_hash": sha256_hex("tok-watch"),
                "created_at": "2026-01-01T00:00:00.000Z",
                "last_seen_at": "2026-01-01T00:00:00.000Z",
                "source": "codinghub"
            }
        ],
        "revoked": []
    });
    std::fs::write(&devices_file, serde_json::to_string_pretty(&devices).unwrap()).unwrap();
    let mut env = HashMap::new();
    env.insert("HOME".into(), tmp.path().to_string_lossy().into_owned());
    env.insert("CODINGHUB_DEVICES_FILE".into(), devices_file.to_string_lossy().into_owned());
    Arc::new(AuthEngine::new(AuthConfig::from_env(
        &env,
        7320,
        "http://127.0.0.1:7319".into(),
        false,
    )))
}

#[tokio::test]
async fn runtime_status_requires_auth_and_reports_real_core_health() {
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
    use tokio::net::UnixListener;
    let tmp = TempDir::new().unwrap();
    let auth = make_test_auth_with_devices(&tmp);

    // Unauthenticated -> 401
    let a1 = Arc::clone(&auth);
    let miss_sock = tmp.path().join("missing-core.sock");
    let (st, v) = send_to_service(
        move |req| async move { handle_runtime_status(req, &a1, &miss_sock).await },
        Method::GET,
        "/_portal/api/runtime-status",
        &[],
        "",
    ).await;
    assert_eq!(st, StatusCode::UNAUTHORIZED);
    assert_eq!(v["code"], "unauthorized");

    // Authenticated with core stopped -> ok:false + error
    let a2 = Arc::clone(&auth);
    let miss_sock2 = tmp.path().join("missing-core.sock");
    let (st, v) = send_to_service(
        move |req| async move { handle_runtime_status(req, &a2, &miss_sock2).await },
        Method::GET,
        "/_portal/api/runtime-status",
        &[("cookie", "ch_device=tok-drive")],
        "",
    ).await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(v["ok"], true);
    assert_eq!(v["codinghubCore"]["ok"], false);
    assert_eq!(v["codinghubCore"]["error"], "core_unavailable");

    // Authenticated with mock core.health -> live fields
    let sock = tmp.path().join("mock-core.sock");
    let ul = UnixListener::bind(&sock).unwrap();
    let srv = tokio::spawn(async move {
        if let Ok((s, _)) = ul.accept().await {
            let (r, mut w) = s.into_split();
            let mut line = String::new();
            let _ = BufReader::new(r).read_line(&mut line).await;
            let resp = json!({
                "v": 1, "id": 1, "ok": true,
                "result": {
                    "ok": true, "pid": 4242, "version": "1B",
                    "socketPath": "/tmp/mock-core.sock",
                    "herdr": { "connected": true, "terminalCount": 3 }
                }
            });
            let _ = w.write_all(format!("{resp}\n").as_bytes()).await;
        }
    });
    let a3 = Arc::clone(&auth);
    let sock_clone = sock.clone();
    let (st, v) = send_to_service(
        move |req| async move { handle_runtime_status(req, &a3, &sock_clone).await },
        Method::GET,
        "/_portal/api/runtime-status",
        &[("cookie", "ch_device=tok-drive")],
        "",
    ).await;
    let _ = srv.await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(v["codinghubCore"]["ok"], true);
    assert_eq!(v["codinghubCore"]["pid"], 4242);
    assert_eq!(v["codinghubCore"]["version"], "1B");
    assert_eq!(v["codinghubCore"]["herdrConnected"], true);
    assert_eq!(v["codinghubCore"]["terminalCount"], 3);
    assert!(v["codinghubCore"]["error"].is_null());
}

#[test]
fn route_matching_and_three_api_aliases() {
    assert_eq!(normalize_init_subpath("/api/rotate/capabilities"), Some("/api/rotate/capabilities"));
    assert_eq!(normalize_init_subpath("/_init/api/rotate/capabilities"), Some("/api/rotate/capabilities"));
    assert_eq!(normalize_init_subpath("/api/subcli/worktrees"), Some("/api/subcli/worktrees"));
    assert_eq!(normalize_init_subpath("/_init/api/subcli/worktrees"), Some("/api/subcli/worktrees"));
    assert_eq!(normalize_init_subpath("/api/subcli/omp-models"), Some("/api/subcli/omp-models"));
    assert_eq!(normalize_init_subpath("/_init/api/subcli/omp-models"), Some("/api/subcli/omp-models"));
    assert_eq!(normalize_init_subpath("/api/subcli/gc"), Some("/api/subcli/gc"));
    assert_eq!(normalize_init_subpath("/_init/api/subcli/gc"), Some("/api/subcli/gc"));
    assert_eq!(normalize_init_subpath("/_init/api/health"), None);

    for p in [
        "/_portal/api/seat-states", "/_portal/api/mail/state", "/_portal/api/mail/manual-send",
        "/_portal/api/mail/copied", "/_portal/api/mail/recall", "/_portal/api/rotate/active",
        "/_init/api/alerts", "/_init/api/schedules", "/_init/api/schedules/toggle",
        "/_init/api/schedules/delete", "/_init/api/schedules/run-now",
        "/_init/api/rotate/settings", "/_init/api/rotate/settings/reset",
        "/_init/api/rotate/trigger", "/_init/api/rotate/capabilities",
        "/_init/api/subcli/worktrees", "/_init/api/subcli/gc",
        "/api/rotate/capabilities", "/api/subcli/worktrees", "/api/subcli/gc",
        "/_internal/mail/system-now",
    ] {
        assert!(is_core_forward_route(p), "expected route match: {p}");
    }
    assert!(!is_core_forward_route("/_init/api/scaffold"));
    assert!(!is_core_forward_route("/_init/api/sessions"));
}

#[test]
fn watch_reject_codes_match_server_mjs() {
    assert_eq!(watch_reject_code("/api/rotate/settings"), "forbidden_watch_role");
    assert_eq!(watch_reject_code("/api/rotate/settings/reset"), "forbidden_watch_role");
    assert_eq!(watch_reject_code("/api/rotate/trigger"), "forbidden_watch_role");
    assert_eq!(watch_reject_code("/api/schedules"), "forbidden_watch");
    assert_eq!(watch_reject_code("/api/schedules/toggle"), "forbidden_watch");
    assert_eq!(watch_reject_code("/api/schedules/delete"), "forbidden_watch");
    assert_eq!(watch_reject_code("/api/schedules/run-now"), "forbidden_watch");
    assert_eq!(watch_reject_code("/api/subcli/gc"), "forbidden_watch");
}

#[test]
fn mail_state_redacts_card_text_for_watch() {
    let panes = json!({
        "p1": {
            "phase": "manual_clear",
            "cards": [{ "stashId": "s1", "createdAt": "2026-01-01", "text": "SECRET", "body": "SECRET2", "preview": "SECRET3" }],
            "stuckCards": [{ "stashId": "s2", "content": "SECRET4", "raw": "SECRET5", "message": "SECRET6" }]
        }
    });
    let redacted = redact_mail_state_for_watch(panes);
    let c = &redacted["p1"]["cards"][0];
    assert_eq!(c["stashId"], "s1");
    assert!(c.get("text").is_none() && c.get("body").is_none() && c.get("preview").is_none());
    let sc = &redacted["p1"]["stuckCards"][0];
    assert_eq!(sc["stashId"], "s2");
    assert!(sc.get("content").is_none() && sc.get("raw").is_none() && sc.get("message").is_none());
}

#[tokio::test]
async fn internal_mail_system_now_rejects_non_loopback_with_403() {
    let tmp = TempDir::new().unwrap();
    let mut env = HashMap::new();
    env.insert("HOME".into(), tmp.path().to_string_lossy().into_owned());
    let auth = Arc::new(AuthEngine::new(AuthConfig::from_env(&env, 7320, "http://127.0.0.1:7319".into(), false)));
    let fwd = Arc::new(CoreForwards::new(tmp.path().join("missing.sock"), auth, 7320, 1024 * 1024));
    let non_loopback = IpAddr::V4(Ipv4Addr::new(192, 168, 1, 10));
    let (st, v) = send_to_service(
        move |req| async move { fwd.handle(req, "/_internal/mail/system-now", None, non_loopback).await },
        Method::POST,
        "/_internal/mail/system-now",
        &[("content-type", "application/json"), ("sec-fetch-site", "same-origin")],
        "{}",
    ).await;
    assert_eq!(st, StatusCode::FORBIDDEN);
    assert_eq!(v, json!({ "ok": false, "code": "forbidden" }));
}

#[tokio::test]
async fn c1573_internal_system_now_guard_order_and_exact_body() {
    let tmp = TempDir::new().unwrap();
    let mut env = HashMap::new();
    env.insert("HOME".into(), tmp.path().to_string_lossy().into_owned());
    let auth = Arc::new(AuthEngine::new(AuthConfig::from_env(&env, 7320, "http://127.0.0.1:7319".into(), false)));
    let fwd = Arc::new(CoreForwards::new(tmp.path().join("missing.sock"), auth, 7320, 1024 * 1024));
    let loopback = IpAddr::V4(Ipv4Addr::new(127, 0, 0, 1));
    let non_loopback = IpAddr::V4(Ipv4Addr::new(192, 168, 1, 10));

    // 1. non-loopback beats bad host, bad origin, wrong method, wrong content-type
    let f = Arc::clone(&fwd);
    let (st, v) = send_to_service_with_host(
        move |req| async move { f.handle(req, "/_internal/mail/system-now", None, non_loopback).await },
        Method::GET,
        "/_internal/mail/system-now",
        Some("evil.example:7320"),
        &[("sec-fetch-site", "cross-site"), ("content-type", "text/plain")],
        "{}",
    ).await;
    assert_eq!(st, StatusCode::FORBIDDEN);
    assert_eq!(v, json!({ "ok": false, "code": "forbidden" }));
    assert!(v.get("error").is_none());

    // 2. bad host beats bad origin, wrong method, wrong content-type
    let f = Arc::clone(&fwd);
    let (st, v) = send_to_service_with_host(
        move |req| async move { f.handle(req, "/_internal/mail/system-now", None, loopback).await },
        Method::GET,
        "/_internal/mail/system-now",
        Some("evil.example:7320"),
        &[("sec-fetch-site", "cross-site"), ("content-type", "text/plain")],
        "{}",
    ).await;
    assert_eq!(st, StatusCode::FORBIDDEN);
    assert_eq!(v, json!({ "ok": false, "code": "forbidden" }));
    assert!(v.get("error").is_none());

    // 3. bad origin beats wrong method, wrong content-type
    let f = Arc::clone(&fwd);
    let (st, v) = send_to_service_with_host(
        move |req| async move { f.handle(req, "/_internal/mail/system-now", None, loopback).await },
        Method::GET,
        "/_internal/mail/system-now",
        Some("127.0.0.1:7320"),
        &[("sec-fetch-site", "cross-site"), ("content-type", "text/plain")],
        "{}",
    ).await;
    assert_eq!(st, StatusCode::FORBIDDEN);
    assert_eq!(v, json!({ "ok": false, "code": "invalid_origin" }));
    assert!(v.get("error").is_none());

    // 4. wrong method beats wrong content-type
    let f = Arc::clone(&fwd);
    let (st, v) = send_to_service_with_host(
        move |req| async move { f.handle(req, "/_internal/mail/system-now", None, loopback).await },
        Method::GET,
        "/_internal/mail/system-now",
        Some("127.0.0.1:7320"),
        &[("sec-fetch-site", "same-origin"), ("content-type", "text/plain")],
        "{}",
    ).await;
    assert_eq!(st, StatusCode::METHOD_NOT_ALLOWED);
    assert_eq!(v, json!({ "ok": false, "code": "method_not_allowed" }));
    assert!(v.get("error").is_none());

    // 5. wrong content-type beats invalid body
    let f = Arc::clone(&fwd);
    let (st, v) = send_to_service_with_host(
        move |req| async move { f.handle(req, "/_internal/mail/system-now", None, loopback).await },
        Method::POST,
        "/_internal/mail/system-now",
        Some("127.0.0.1:7320"),
        &[("sec-fetch-site", "same-origin"), ("content-type", "text/plain")],
        "not json",
    ).await;
    assert_eq!(st, StatusCode::UNSUPPORTED_MEDIA_TYPE);
    assert_eq!(v, json!({ "ok": false, "code": "unsupported_media_type" }));
    assert!(v.get("error").is_none());

    // 6. valid guards reach JSON validation -> unknown_field without error key
    let f = Arc::clone(&fwd);
    let (st, v) = send_to_service_with_host(
        move |req| async move { f.handle(req, "/_internal/mail/system-now", None, loopback).await },
        Method::POST,
        "/_internal/mail/system-now",
        Some("127.0.0.1:7320"),
        &[("sec-fetch-site", "same-origin"), ("content-type", "application/json")],
        r#"{"project":"demo","recipient":"leader"}"#,
    ).await;
    assert_eq!(st, StatusCode::BAD_REQUEST);
    assert_eq!(v, json!({ "ok": false, "code": "unknown_field" }));
    assert!(v.get("error").is_none());

    // Item 5: /_init/* 401 matches Node exact body (no authRequired / reason)
    let f = Arc::clone(&fwd);
    let (st, v) = send_to_service_with_host(
        move |req| async move { f.handle(req, "/_init/api/alerts", None, loopback).await },
        Method::GET,
        "/_init/api/alerts",
        Some("127.0.0.1:7320"),
        &[],
        "",
    ).await;
    assert_eq!(st, StatusCode::UNAUTHORIZED);
    assert_eq!(v, json!({
        "code": "unauthorized",
        "error": "未鉴权：请先完成门户设备白名单认证"
    }));
}

#[tokio::test]
async fn c1578_schedule_recipients_are_strings() {
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
    use tokio::net::UnixListener;
    let tmp = TempDir::new().unwrap();
    let proj_tmp = tempfile::Builder::new().prefix(".c1578-proj-").tempdir_in(codinghub_scaffold::allowlist::homedir()).unwrap();
    let proj = proj_tmp.path().join("proj");
    std::fs::create_dir_all(proj.join("ledger")).unwrap();
    std::fs::write(
        proj.join("ledger/roster.md"),
        "## 成员\n\n| 名字 | 职位 | 引擎 | hc终端 | 原生会话id |\n|---|---|---|---|---|\n| human | human | — | — | — |\n| lead | leader | claude | ch-1 | s-1 |\n| sup | supervisor | codex | ch-2 | s-2 |\n",
    ).unwrap();
    let sock = tmp.path().join("core.sock");
    let ul = UnixListener::bind(&sock).unwrap();
    let rpc_task = tokio::spawn(async move {
        if let Ok((s, _)) = ul.accept().await {
            let (r, mut w) = s.into_split();
            let mut line = String::new();
            let _ = BufReader::new(r).read_line(&mut line).await;
            let _ = w.write_all(b"{\"v\":1,\"id\":1,\"ok\":true,\"result\":{\"tasks\":[]}}\n").await;
        }
    });
    let dev_tok = "tok-c1578-drive";
    let mut env = HashMap::new();
    env.insert("HOME".into(), tmp.path().to_string_lossy().into_owned());
    let cfg_dir = tmp.path().join(".config/codinghub");
    std::fs::create_dir_all(&cfg_dir).unwrap();
    std::fs::write(
        cfg_dir.join("devices.json"),
        serde_json::to_string(&json!({ "version": 1, "devices": [{ "id": "d1", "token_hash": codinghub_webd::auth::sha256_hex(dev_tok), "role": "drive", "label": "d", "created_at": "2026-01-01T00:00:00.000Z" }], "revoked": [] })).unwrap(),
    ).unwrap();
    let auth = Arc::new(AuthEngine::new(AuthConfig::from_env(&env, 7320, "http://127.0.0.1:7319".into(), false)));
    let fwd = Arc::new(CoreForwards::new(sock, auth, 7320, 1024 * 1024));
    let q = format!("dir={}", proj.to_string_lossy());
    let cookie = format!("ch_device={dev_tok}");
    let (st, v) = send_to_service(
        move |req| async move { fwd.handle(req, "/_init/api/schedules", Some(&q), IpAddr::V4(Ipv4Addr::LOCALHOST)).await },
        Method::GET,
        "/_init/api/schedules",
        &[("cookie", &cookie)],
        "",
    ).await;
    rpc_task.abort();
    assert_eq!(st, StatusCode::OK);
    assert_eq!(v["recipients"], json!(["lead", "sup"]));
}
