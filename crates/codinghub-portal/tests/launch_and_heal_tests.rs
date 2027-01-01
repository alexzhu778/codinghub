use axum::body::Body;
use axum::http::{HeaderMap, Method, Request, StatusCode};
use codinghub_portal::rotate_heal::{self_heal_and_clear_rotate_locks, with_project_save_lock, with_workspaces_file_lock};
use codinghub_portal::{AuthInfo, CoreRpcClient, CoreRpcError, PortalAuth, PortalState};
use http_body_util::BodyExt;
use serde_json::{Value, json};
use std::collections::BTreeMap;
use std::fs;
use std::future::Future;
use std::os::unix::fs::PermissionsExt;
use std::pin::Pin;
use std::sync::Arc;
use tempfile::TempDir;
use tower::ServiceExt;

struct StaticAuth { authenticated: bool, role: String }
impl PortalAuth for StaticAuth {
    fn verify<'a>(&'a self, _: &'a HeaderMap) -> Pin<Box<dyn Future<Output = AuthInfo> + Send + 'a>> {
        let info = AuthInfo { authenticated: self.authenticated, role: self.role.clone() };
        Box::pin(async move { info })
    }
}

struct NoopRpc;
impl CoreRpcClient for NoopRpc {
    fn call<'a>(&'a self, _: &'a str, _: Value, _: u64) -> Pin<Box<dyn Future<Output = Result<Value, CoreRpcError>> + Send + 'a>> {
        Box::pin(async { Ok(json!({})) })
    }
}

fn make_state(auth: bool, role: &str, env: BTreeMap<String, String>) -> Arc<PortalState> {
    Arc::new(PortalState { auth: Arc::new(StaticAuth { authenticated: auth, role: role.into() }), rpc: Arc::new(NoopRpc), env })
}

async fn send(state: Arc<PortalState>, req: Request<Body>) -> (StatusCode, Value) {
    let app = codinghub_portal::launch_defaults::routes().with_state(state);
    let resp = app.oneshot(req).await.expect("oneshot");
    let status = resp.status();
    let bytes = resp.into_body().collect().await.expect("body").to_bytes();
    (status, serde_json::from_slice(&bytes).unwrap_or(Value::Null))
}

fn put_json(body: &str) -> Request<Body> {
    Request::builder()
        .method(Method::PUT)
        .uri("/_portal/api/launch-defaults")
        .header("content-type", "application/json")
        .body(Body::from(body.to_string()))
        .unwrap()
}

#[tokio::test]
async fn launch_defaults_auth_guards_and_roundtrip() {
    let td = TempDir::new().unwrap();
    let mut env = BTreeMap::new();
    env.insert("CODINGHUB_PROJECTS_FILE".into(), td.path().join("projects.json").to_string_lossy().into_owned());

    // 401 unauthenticated
    let get = || Request::builder().uri("/_portal/api/launch-defaults").body(Body::empty()).unwrap();
    let (st, j) = send(make_state(false, "admin", env.clone()), get()).await;
    assert_eq!((st, j["code"].as_str()), (StatusCode::UNAUTHORIZED, Some("unauthorized")));

    // 200 GET for watch (does not create file)
    let (st, j) = send(make_state(true, "watch", env.clone()), get()).await;
    assert_eq!((st, j), (StatusCode::OK, json!({"version": 1, "agents": {}})));
    assert!(!td.path().join("launch-defaults.json").exists());

    // 403 PUT for watch
    let (st, j) = send(make_state(true, "watch", env.clone()), put_json("{}")).await;
    assert_eq!((st, j["code"].as_str()), (StatusCode::FORBIDDEN, Some("forbidden_watch_role")));

    // 403 cross-origin
    let req = Request::builder()
        .method(Method::PUT)
        .uri("/_portal/api/launch-defaults")
        .header("host", "127.0.0.1:7320")
        .header("origin", "http://evil.test")
        .header("content-type", "application/json")
        .body(Body::from("{}"))
        .unwrap();
    let (st, j) = send(make_state(true, "admin", env.clone()), req).await;
    assert_eq!((st, j["code"].as_str()), (StatusCode::FORBIDDEN, Some("invalid_origin")));

    // 415 missing content-type
    let req = Request::builder().method(Method::PUT).uri("/_portal/api/launch-defaults").body(Body::from("{}")).unwrap();
    let (st, j) = send(make_state(true, "admin", env.clone()), req).await;
    assert_eq!((st, j["code"].as_str()), (StatusCode::UNSUPPORTED_MEDIA_TYPE, Some("unsupported_media_type")));

    // 413 payload too large
    let mut small_env = env.clone();
    small_env.insert("CODINGHUB_MAX_BODY_BYTES".into(), "8".into());
    let (st, j) = send(make_state(true, "admin", small_env), put_json(r#"{"version":1,"agents":{}}"#)).await;
    assert_eq!((st, j["code"].as_str()), (StatusCode::PAYLOAD_TOO_LARGE, Some("payload_too_large")));

    // 400 invalid payload (__proto__)
    let bad = json!({"version": 1, "agents": {"__proto__": {"fullAccess": true, "extraArgs": ""}}}).to_string();
    let (st, j) = send(make_state(true, "admin", env.clone()), put_json(&bad)).await;
    assert_eq!((st, j["code"].as_str()), (StatusCode::BAD_REQUEST, Some("invalid_launch_defaults")));

    // 200 valid PUT (envelope + newline normalization) + 0600 mode + GET roundtrip
    let ok = json!({"config": {"version": 1, "agents": {"codex": {"fullAccess": true, "extraArgs": " --a \n\n --b "}}}}).to_string();
    let (st, j) = send(make_state(true, "admin", env.clone()), put_json(&ok)).await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(j["agents"]["codex"]["extraArgs"], "--a --b");
    assert_eq!(fs::metadata(td.path().join("launch-defaults.json")).unwrap().permissions().mode() & 0o777, 0o600);
    let (st, j2) = send(make_state(true, "admin", env), get()).await;
    assert_eq!((st, j2), (StatusCode::OK, j));
}

#[test]
fn file_locks_takeover_stale_pid_and_self_heal_keeps_rotate_flock() {
    let td = TempDir::new().unwrap();
    let ws = td.path().join("workspaces.json");
    fs::write(td.path().join("workspaces.json.lock"), "999999\n1\n").unwrap();
    assert_eq!(with_workspaces_file_lock(&ws, || 42).unwrap(), 42);
    assert!(!td.path().join("workspaces.json.lock").exists());

    let save_lock = td.path().join("work/runtime/.project-save.lock");
    fs::create_dir_all(save_lock.parent().unwrap()).unwrap();
    fs::write(&save_lock, "999999\n1\n").unwrap();
    assert_eq!(with_project_save_lock(td.path(), || 7).unwrap(), 7);
    assert!(!save_lock.exists());

    let seat = td.path().join("work/handoffs/leader");
    fs::create_dir_all(&seat).unwrap();
    fs::write(seat.join(".rotate.lock"), r#"{"pid":999999}"#).unwrap();
    fs::write(seat.join(".rotating"), "1").unwrap();
    fs::write(seat.join(".rotate.flock"), "").unwrap();
    let cleaned = self_heal_and_clear_rotate_locks(td.path(), "leader", None);
    assert_eq!(cleaned, vec!["leader".to_string()]);
    assert!(!seat.join(".rotate.lock").exists());
    assert!(!seat.join(".rotating").exists());
    assert!(seat.join(".rotate.flock").exists(), ".rotate.flock MUST NEVER be deleted");
}
