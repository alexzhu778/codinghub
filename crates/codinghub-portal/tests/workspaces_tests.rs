use axum::body::Body;
use axum::http::{HeaderMap, Method, Request, StatusCode};
use codinghub_portal::{AuthInfo, CoreRpcClient, CoreRpcError, PortalAuth, PortalState};
use http_body_util::BodyExt;
use serde_json::{Value, json};
use std::collections::BTreeMap;
use std::fs;
use std::future::Future;
use std::os::unix::fs::symlink;
use std::pin::Pin;
use std::sync::{Arc, Mutex};
use tempfile::TempDir;
use tower::ServiceExt;

struct StaticAuth { authenticated: bool, role: String }
impl PortalAuth for StaticAuth {
    fn verify<'a>(&'a self, _: &'a HeaderMap) -> Pin<Box<dyn Future<Output = AuthInfo> + Send + 'a>> {
        let info = AuthInfo { authenticated: self.authenticated, role: self.role.clone() };
        Box::pin(async move { info })
    }
}

type RpcHandler = Box<dyn Fn(&str, &Value) -> Result<Value, CoreRpcError> + Send>;
struct MockRpc {
    calls: Mutex<Vec<(String, Value, u64)>>,
    handler: Mutex<RpcHandler>,
}
impl MockRpc {
    fn new<F: Fn(&str, &Value) -> Result<Value, CoreRpcError> + Send + 'static>(f: F) -> Arc<Self> {
        Arc::new(Self { calls: Mutex::new(Vec::new()), handler: Mutex::new(Box::new(f)) })
    }
}
impl CoreRpcClient for MockRpc {
    fn call<'a>(&'a self, method: &'a str, params: Value, timeout_ms: u64) -> Pin<Box<dyn Future<Output = Result<Value, CoreRpcError>> + Send + 'a>> {
        self.calls.lock().unwrap().push((method.to_string(), params.clone(), timeout_ms));
        let res = (self.handler.lock().unwrap())(method, &params);
        Box::pin(async move { res })
    }
}

fn base_env(td: &TempDir) -> BTreeMap<String, String> {
    let mut env = BTreeMap::new();
    let root = td.path().to_string_lossy().into_owned();
    env.insert("HOME".into(), root.clone());
    env.insert("INITIALIZER_ALLOWED_ROOTS".into(), root);
    env.insert("CODINGHUB_WORKSPACES_FILE".into(), td.path().join("cfg/workspaces.json").to_string_lossy().into_owned());
    env.insert("CODINGHUB_PROJECTS_FILE".into(), td.path().join("cfg/projects.json").to_string_lossy().into_owned());
    let repo_root = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).parent().unwrap().parent().unwrap();
    env.insert("CODINGHUB_DEPLOY_ROOT".into(), repo_root.to_string_lossy().into_owned());
    env
}

fn state_with(auth: bool, role: &str, env: BTreeMap<String, String>, rpc: Arc<MockRpc>) -> Arc<PortalState> {
    Arc::new(PortalState { auth: Arc::new(StaticAuth { authenticated: auth, role: role.into() }), rpc, env })
}

async fn call(state: Arc<PortalState>, method: Method, uri: &str, body: Option<Value>) -> (StatusCode, Value) {
    let b = Request::builder().method(method).uri(uri);
    let req = match body {
        Some(v) => b.header("content-type", "application/json").body(Body::from(v.to_string())).unwrap(),
        None => b.body(Body::empty()).unwrap(),
    };
    let resp = codinghub_portal::workspaces::routes().with_state(state).oneshot(req).await.unwrap();
    let st = resp.status();
    let bytes = resp.into_body().collect().await.unwrap().to_bytes();
    (st, serde_json::from_slice(&bytes).unwrap_or(Value::Null))
}

#[tokio::test]
async fn preflight_and_create_moves_nonempty_to_bak_and_rejects_ref_symlink() {
    let td = TempDir::new().unwrap();
    let env = base_env(&td);
    let rpc = MockRpc::new(|m, _| match m {
        "hc.list" => Ok(json!([])),
        _ => Ok(json!({ "ok": true })),
    });
    let st_admin = state_with(true, "admin", env.clone(), rpc.clone());

    // System dir forbidden in preflight
    let (st, j) = call(st_admin.clone(), Method::POST, "/_portal/api/workspaces/preflight", Some(json!({"dir": "/etc"}))).await;
    assert_eq!((st, j["code"].as_str()), (StatusCode::FORBIDDEN, Some("path_forbidden")));

    // Non-empty dir requires confirmBak, then moves contents to ref/bak-* and scaffolds project
    let dir = td.path().join("proj-a");
    fs::create_dir_all(&dir).unwrap();
    fs::write(dir.join("notes.txt"), "keep me").unwrap();
    let (st, j) = call(st_admin.clone(), Method::POST, "/_portal/api/workspaces", Some(json!({"dir": dir, "kind": "project"}))).await;
    assert_eq!((st, j["code"].as_str()), (StatusCode::CONFLICT, Some("bak_confirm_required")));

    let (st, j) = call(st_admin.clone(), Method::POST, "/_portal/api/workspaces", Some(json!({"dir": dir, "kind": "project", "confirmBak": true}))).await;
    assert_eq!(st, StatusCode::OK);
    let bak_rel = j["workspace"]["baks"][0].as_str().unwrap();
    assert!(dir.join(bak_rel).join("notes.txt").is_file());
    assert!(dir.join("ledger/roster.md").is_file());
    assert!(rpc.calls.lock().unwrap().iter().any(|(m, _, _)| m == "watchdog.tick"));

    // Symlink ref/ rejected with 403 invalid_ref_dir
    let bad = td.path().join("bad-ref");
    let ext = td.path().join("outside");
    fs::create_dir_all(&bad).unwrap();
    fs::create_dir_all(&ext).unwrap();
    fs::write(bad.join("a.txt"), "x").unwrap();
    symlink(&ext, bad.join("ref")).unwrap();
    let (st, j) = call(st_admin, Method::POST, "/_portal/api/workspaces", Some(json!({"dir": bad, "kind": "chat", "confirmBak": true}))).await;
    assert_eq!((st, j["code"].as_str()), (StatusCode::FORBIDDEN, Some("invalid_ref_dir")));
}

#[tokio::test]
async fn kind_switch_and_delete_preserve_rotate_flock_and_backup_custom_files() {
    let td = TempDir::new().unwrap();
    let env = base_env(&td);
    let rpc = MockRpc::new(|m, _| match m {
        "hc.list" => Ok(json!([{ "id": "t-1", "name": "t-1" }])),
        _ => Ok(json!({ "ok": true })),
    });
    let st_admin = state_with(true, "admin", env.clone(), rpc.clone());
    let st_watch = state_with(true, "watch", env.clone(), rpc.clone());

    let dir = td.path().join("proj-b");
    let (st, j) = call(st_admin.clone(), Method::POST, "/_portal/api/workspaces", Some(json!({"dir": dir, "kind": "project"}))).await;
    assert_eq!(st, StatusCode::OK);
    let id = j["workspace"]["id"].as_str().unwrap().to_string();

    // Watch role: GET allowed (200), PATCH forbidden (403)
    let (st, list) = call(st_watch.clone(), Method::GET, "/_portal/api/workspaces", None).await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(list["workspaces"].as_array().unwrap().len(), 1);
    let (st, j) = call(st_watch, Method::PATCH, &format!("/_portal/api/workspaces/{id}"), Some(json!({"name": "x"}))).await;
    assert_eq!((st, j["code"].as_str()), (StatusCode::FORBIDDEN, Some("forbidden_watch_role")));

    // Admin PATCH succeeds
    let (st, j) = call(st_admin.clone(), Method::PATCH, &format!("/_portal/api/workspaces/{id}"), Some(json!({"name": "Renamed", "pinned": true, "order": 7}))).await;
    assert_eq!((st, j["workspace"]["name"].as_str(), j["workspace"]["pinned"].as_bool()), (StatusCode::OK, Some("Renamed"), Some(true)));

    // Plant custom AGENTS.md, custom skill, dead .rotate.lock, and .rotate.flock
    fs::write(dir.join("AGENTS.md"), "# custom agents\n").unwrap();
    fs::create_dir_all(dir.join(".agents/skills/my-custom")).unwrap();
    fs::write(dir.join(".agents/skills/my-custom/SKILL.md"), "custom").unwrap();
    let handoff = dir.join("work/handoffs/leader");
    fs::create_dir_all(&handoff).unwrap();
    fs::write(handoff.join(".rotate.lock"), r#"{"pid":999999}"#).unwrap();
    fs::write(handoff.join(".rotate.flock"), "").unwrap();

    // project -> chat requires force, then backs up custom AGENTS.md + custom skill, clears .rotate.lock, KEEPS .rotate.flock
    let (st, j) = call(st_admin.clone(), Method::POST, &format!("/_portal/api/workspaces/{id}/kind"), Some(json!({"kind": "chat", "confirmBak": true}))).await;
    assert_eq!((st, j["code"].as_str()), (StatusCode::CONFLICT, Some("force_required")));
    let (st, j) = call(st_admin.clone(), Method::POST, &format!("/_portal/api/workspaces/{id}/kind"), Some(json!({"kind": "chat", "force": true, "confirmBak": true}))).await;
    assert_eq!((st, j["workspace"]["kind"].as_str()), (StatusCode::OK, Some("chat")));
    let bak = j["workspace"]["baks"][0].as_str().unwrap();
    assert!(dir.join(bak).join("AGENTS.md").is_file());
    assert!(dir.join(bak).join(".agents/skills/my-custom/SKILL.md").is_file());
    assert!(!handoff.join(".rotate.lock").exists());
    assert!(handoff.join(".rotate.flock").exists(), ".rotate.flock MUST NEVER be deleted");

    // chat -> project (swapOnly) + DELETE preserves .rotate.flock and unregisters
    let (st, _) = call(st_admin.clone(), Method::POST, &format!("/_portal/api/workspaces/{id}/kind"), Some(json!({"kind": "project", "confirmBak": true}))).await;
    assert_eq!(st, StatusCode::OK);
    fs::write(handoff.join(".rotate.lock"), r#"{"pid":999999}"#).unwrap();
    let (st, j) = call(st_admin, Method::DELETE, &format!("/_portal/api/workspaces/{id}"), None).await;
    assert_eq!((st, j["deleted"].as_bool()), (StatusCode::OK, Some(true)));
    assert!(!handoff.join(".rotate.lock").exists());
    assert!(handoff.join(".rotate.flock").exists(), ".rotate.flock MUST NEVER be deleted on DELETE");
}

#[tokio::test]
async fn seat_revive_and_rotate_cancel_c1517_mapping() {
    let td = TempDir::new().unwrap();
    let env = base_env(&td);
    let rpc = MockRpc::new(|m, p| match m {
        "seat.revive" if p["name"] == "fail" => Err(CoreRpcError { code: "".into(), message: "boom".into(), exit_code: Some(2), status: None }),
        "seat.revive" => Ok(json!({ "ok": true, "exitCode": 0, "stdout": "revived" })),
        "rotate.cancel" if p["name"] == "nolock" => Err(CoreRpcError { code: "ROTATE_STATE_MISMATCH".into(), message: "no lock".into(), exit_code: Some(5), status: None }),
        "rotate.cancel" if p["name"] == "rpcerr" => Err(CoreRpcError { code: "CORE_RPC_ERROR".into(), message: "rpc boom".into(), exit_code: None, status: None }),
        "rotate.cancel" if p["name"] == "timeout" => Err(CoreRpcError { code: "ETIMEDOUT".into(), message: "timed out".into(), exit_code: None, status: None }),
        "rotate.cancel" => Ok(json!({ "ok": true, "stdout": "cancelled" })),
        _ => Ok(json!({})),
    });
    let st_admin = state_with(true, "admin", env, rpc);
    let dir = td.path().join("proj-c");
    let (_, created) = call(st_admin.clone(), Method::POST, "/_portal/api/workspaces", Some(json!({"dir": dir, "kind": "project"}))).await;
    let id = created["workspace"]["id"].as_str().unwrap().to_string();

    let (st, j) = call(st_admin.clone(), Method::POST, "/_portal/api/seat/revive", Some(json!({"workspaceId": id, "name": "bad name!"}))).await;
    assert_eq!((st, j["code"].as_str()), (StatusCode::BAD_REQUEST, Some("invalid_name")));
    let (st, j) = call(st_admin.clone(), Method::POST, "/_portal/api/seat/revive", Some(json!({"workspaceId": id, "name": "leader"}))).await;
    assert_eq!((st, j["ok"].as_bool()), (StatusCode::OK, Some(true)));
    let (st, j) = call(st_admin.clone(), Method::POST, "/_portal/api/seat/revive", Some(json!({"workspaceId": id, "name": "fail"}))).await;
    assert_eq!((st, j["code"].as_str()), (StatusCode::BAD_GATEWAY, Some("revive_failed")));

    // C1517: non-zero exitCode on rotate.cancel -> 502 rotate_cancel_failed + exitCode
    let (st, j) = call(st_admin.clone(), Method::POST, "/_portal/api/rotate/cancel", Some(json!({"workspaceId": id, "name": "nolock"}))).await;
    assert_eq!((st, j["code"].as_str(), j["exitCode"].as_i64()), (StatusCode::BAD_GATEWAY, Some("rotate_cancel_failed"), Some(5)));
    // C1577: CORE_RPC_ERROR without exitCode -> 502 rotate_cancel_failed + exitCode 1
    let (st, j) = call(st_admin.clone(), Method::POST, "/_portal/api/rotate/cancel", Some(json!({"workspaceId": id, "name": "rpcerr"}))).await;
    assert_eq!(st, StatusCode::BAD_GATEWAY);
    assert_eq!(j["ok"], false);
    assert_eq!(j["code"], "rotate_cancel_failed");
    assert_eq!(j["exitCode"], 1);
    assert_eq!(j["error"], "rpc boom");
    assert_eq!(j["stderr"], "rpc boom");
    assert_eq!(j["stdout"], "");
    assert_eq!(j["workspaceId"], id);
    assert_eq!(j["name"], "rpcerr");
    // Transport/timeout error still maps through core_rpc_http_error
    let (st, j) = call(st_admin.clone(), Method::POST, "/_portal/api/rotate/cancel", Some(json!({"workspaceId": id, "name": "timeout"}))).await;
    assert_eq!((st, j["code"].as_str(), j["timeout"].as_bool()), (StatusCode::GATEWAY_TIMEOUT, Some("ETIMEDOUT"), Some(true)));
    let (st, j) = call(st_admin, Method::POST, "/_portal/api/rotate/cancel", Some(json!({"workspaceId": id, "name": "leader"}))).await;
    assert_eq!((st, j["ok"].as_bool()), (StatusCode::OK, Some(true)));
}

#[tokio::test]
async fn c1578_templates_resolved_from_deploy_root_without_manifest_dir() {
    let tmp = TempDir::new().unwrap();
    let deploy_root = tmp.path().join("deploy-no-src");
    let tpl_dir = deploy_root.join("initializer/templates");
    fs::create_dir_all(tpl_dir.join("work/stages/_template")).unwrap();
    fs::write(tpl_dir.join("work/stages/_template/contract.md"), "# template\n").unwrap();

    let mut env = BTreeMap::new();
    env.insert("HOME".into(), tmp.path().to_string_lossy().into_owned());
    env.insert("CODINGHUB_DEPLOY_ROOT".into(), deploy_root.to_string_lossy().into_owned());
    let state = Arc::new(PortalState {
        auth: Arc::new(StaticAuth { authenticated: true, role: "drive".into() }),
        rpc: MockRpc::new(|_, _| Ok(json!({"ok": true}))),
        env,
    });
    let resolved = codinghub_portal::workspaces::resolve_templates_dir_checked(&state).unwrap();
    assert_eq!(resolved, tpl_dir);

    let mut missing_env = BTreeMap::new();
    missing_env.insert("HOME".into(), tmp.path().to_string_lossy().into_owned());
    missing_env.insert("CODINGHUB_DEPLOY_ROOT".into(), tmp.path().join("missing-root").to_string_lossy().into_owned());
    let missing_state = Arc::new(PortalState {
        auth: Arc::new(StaticAuth { authenticated: true, role: "drive".into() }),
        rpc: MockRpc::new(|_, _| Ok(json!({"ok": true}))),
        env: missing_env,
    });
    let err = codinghub_portal::workspaces::resolve_templates_dir_checked(&missing_state).unwrap_err();
    assert!(err.contains("模板目录"));
    let (st, j) = call(missing_state, Method::POST, "/_portal/api/workspaces", Some(json!({ "dir": tmp.path().join("new-ws").to_string_lossy(), "name": "NewWs", "kind": "project" }))).await;
    assert_eq!(st, StatusCode::INTERNAL_SERVER_ERROR);
    assert_eq!(j["code"], "templates_missing");
}

#[tokio::test]
async fn t855r3_uds_core_rpc_sends_caller_pid_and_rotate_cancel_enforces_auth_and_project_isolation() {
    use codinghub_portal::UdsCoreRpcClient;
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
    use tokio::net::UnixListener;

    let td = TempDir::new().unwrap();
    let sock = td.path().join("core.sock");
    let listener = UnixListener::bind(&sock).unwrap();
    let srv = tokio::spawn(async move {
        let (stream, _) = listener.accept().await.unwrap();
        let (rd, mut wr) = stream.into_split();
        let mut line = String::new();
        BufReader::new(rd).read_line(&mut line).await.unwrap();
        let req: Value = serde_json::from_str(&line).unwrap();
        wr.write_all(b"{\"v\":1,\"id\":1,\"ok\":true,\"result\":{\"ok\":true}}\n").await.unwrap();
        wr.flush().await.unwrap();
        req
    });
    let client = UdsCoreRpcClient { socket_override: Some(sock) };
    let res = client.call("rotate.cancel", json!({ "name": "leader" }), 5_000).await.unwrap();
    assert_eq!(res["ok"], true);
    let captured = srv.await.unwrap();
    assert_eq!(
        captured["caller"]["pid"].as_u64(),
        Some(std::process::id() as u64),
        "UdsCoreRpcClient must pass live caller.pid so core verify_high_priv_caller accepts rotate.cancel: {captured}"
    );

    // Auth & 2-project isolation on /_portal/api/rotate/cancel
    let env = base_env(&td);
    let seen = Arc::new(std::sync::Mutex::new(Vec::<Value>::new()));
    let seen_c = Arc::clone(&seen);
    let rpc = MockRpc::new(move |m, p| {
        if m == "rotate.cancel" {
            seen_c.lock().unwrap().push(p.clone());
            return Ok(json!({ "ok": true, "stdout": "cancelled" }));
        }
        Ok(json!({}))
    });
    let st_drive = state_with(true, "drive", env.clone(), rpc.clone());
    let dir_a = td.path().join("proj-a");
    let dir_b = td.path().join("proj-b");
    let (_, ca) = call(st_drive.clone(), Method::POST, "/_portal/api/workspaces", Some(json!({"dir": dir_a, "kind": "project"}))).await;
    let (_, cb) = call(st_drive.clone(), Method::POST, "/_portal/api/workspaces", Some(json!({"dir": dir_b, "kind": "project"}))).await;
    let id_a = ca["workspace"]["id"].as_str().unwrap().to_string();
    let _id_b = cb["workspace"]["id"].as_str().unwrap().to_string();

    let st_unauth = state_with(false, "none", env.clone(), rpc.clone());
    let (st, _) = call(st_unauth, Method::POST, "/_portal/api/rotate/cancel", Some(json!({"workspaceId": id_a, "name": "leader"}))).await;
    assert_eq!(st, StatusCode::UNAUTHORIZED);

    let st_watch = state_with(true, "watch", env, rpc);
    let (st, _) = call(st_watch, Method::POST, "/_portal/api/rotate/cancel", Some(json!({"workspaceId": id_a, "name": "leader"}))).await;
    assert_eq!(st, StatusCode::FORBIDDEN);

    let (st, j) = call(st_drive, Method::POST, "/_portal/api/rotate/cancel", Some(json!({"workspaceId": id_a, "name": "leader"}))).await;
    assert_eq!((st, j["ok"].as_bool()), (StatusCode::OK, Some(true)));
    let calls = seen.lock().unwrap();
    assert_eq!(calls.len(), 1);
    assert_eq!(calls[0]["projectRoot"].as_str(), Some(dir_a.to_string_lossy().as_ref()));
    assert_ne!(calls[0]["projectRoot"].as_str(), Some(dir_b.to_string_lossy().as_ref()));
}

#[tokio::test]
async fn t855r3_c1690_real_core_no_test_mode_all_portal_methods_and_auth() {
    if std::env::var_os("HC_TERMINAL_ID").is_some() && std::env::var_os("CODINGHUB_C1690_DETACHED").is_none() {
        let exe = std::env::current_exe().expect("current_exe");
        let mut cmd = std::process::Command::new("systemd-run");
        if let Ok(rt) = std::env::var("XDG_RUNTIME_DIR") {
            cmd.env("DBUS_SESSION_BUS_ADDRESS", format!("unix:path={rt}/bus"));
        }
        let out = cmd
            .args(["--user", "--wait", "--pipe", "--collect", "--setenv=CODINGHUB_C1690_DETACHED=1", "env", "-u", "HC_TERMINAL_ID"])
            .arg(&exe)
            .args(["--exact", "t855r3_c1690_real_core_no_test_mode_all_portal_methods_and_auth", "--nocapture"])
            .output()
            .expect("systemd-run detached c1690");
        assert!(out.status.success(), "detached c1690 failed: stdout={} stderr={}", String::from_utf8_lossy(&out.stdout), String::from_utf8_lossy(&out.stderr));
        return;
    }
    use codinghub_core::herdr_adapter::HerdrAdapter;
    use codinghub_core::rpc_server::{CoreRpcServer, CoreServerConfig};
    use codinghub_core::seat_state::SeatStateManager;
    use codinghub_portal::UdsCoreRpcClient;
    use std::collections::HashMap;
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
    use tokio::net::UnixStream;

    let td = TempDir::new().unwrap();
    let env = base_env(&td);
    let sock = td.path().join("core.sock");

    let herdr = HerdrAdapter::new(td.path().join("herdr.sock"));
    herdr
        .set_snapshot_for_test(vec![json!({
            "address": "t-leader-a",
            "name": "leader",
            "state": "live",
            "labels": {
                "codinghub.role": "leader",
                "codinghub.lifecycle": "rotating_blocked"
            },
            "status": { "state": "idle", "app": "claude" }
        })])
        .await;
    let seat_state = SeatStateManager::new(Arc::clone(&herdr));
    seat_state.spawn_background();

    // Minimal fake hc binary so CoreTerminalIo sees rotating_blocked label on t-leader-a.
    let fake_hc = td.path().join("fake-hc");
    fs::write(
        &fake_hc,
        "#!/bin/sh\ncase \"$1\" in\n  get) echo '{\"address\":\"t-leader-a\",\"name\":\"leader\",\"state\":\"live\",\"labels\":{\"codinghub.role\":\"leader\",\"codinghub.lifecycle\":\"rotating_blocked\"}}' ;;\n  ls) echo '[]' ;;\n  *) echo '{}' ;;\nesac\n",
    )
    .unwrap();
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&fake_hc, fs::Permissions::from_mode(0o755)).unwrap();
    }

    // Real non-test mode: CODINGHUB_TEST explicitly "0" (never bypassed) and real /proc.
    let mut core_env: HashMap<String, String> = env.iter().map(|(k, v)| (k.clone(), v.clone())).collect();
    core_env.insert("CODINGHUB_TEST".into(), "0".into());
    core_env.insert("CODINGHUB_CORE_SOCK".into(), sock.to_string_lossy().into_owned());
    core_env.insert("HC_BIN".into(), fake_hc.to_string_lossy().into_owned());

    let server = CoreRpcServer::bind(CoreServerConfig {
        socket_path: sock.clone(),
        repo_root: td.path().to_path_buf(),
        env: core_env,
        herdr,
        seat_state,
        stream_heartbeat_ms: 5_000,
    })
    .await
    .expect("bind real CoreRpcServer");
    let shutdown = server.shutdown_handle();
    let srv_handle = tokio::spawn(async move { server.serve().await });

    let uds_rpc: Arc<dyn CoreRpcClient> = Arc::new(UdsCoreRpcClient { socket_override: Some(sock.clone()) });
    let make_state = |auth: bool, role: &str| {
        Arc::new(PortalState {
            auth: Arc::new(StaticAuth { authenticated: auth, role: role.into() }),
            rpc: Arc::clone(&uds_rpc),
            env: env.clone(),
        })
    };

    let st_drive = make_state(true, "drive");
    let dir_a = td.path().join("proj-a");
    let dir_b = td.path().join("proj-b");
    let (sa, ca) = call(st_drive.clone(), Method::POST, "/_portal/api/workspaces", Some(json!({"dir": dir_a, "kind": "project"}))).await;
    let (sb, cb) = call(st_drive.clone(), Method::POST, "/_portal/api/workspaces", Some(json!({"dir": dir_b, "kind": "project"}))).await;
    assert_eq!((sa, sb), (StatusCode::OK, StatusCode::OK));
    let id_a = ca["workspace"]["id"].as_str().unwrap().to_string();
    let _id_b = cb["workspace"]["id"].as_str().unwrap().to_string();

    for dir in [&dir_a, &dir_b] {
        fs::create_dir_all(dir.join("ledger")).unwrap();
        fs::write(
            dir.join("ledger/roster.md"),
            "# 名册\nmode: M\n\n## 成员\n| 名字 | 职位 | 引擎 | hc终端 | 原生会话id | 运行归属 | 状态 | 备注 |\n|---|---|---|---|---|---|---|---|\n| leader | leader | claude | t-leader-a | nid-L1 | local | 在线 | — |\n",
        )
        .unwrap();
        let handoff = dir.join("work/handoffs/leader");
        fs::create_dir_all(&handoff).unwrap();
        fs::write(handoff.join(".rotate.lock"), r#"{"pid":999999,"role":"leader","phase":"switching","blocked":true,"engine":"claude"}"#).unwrap();
    }
    let lock_a = dir_a.join("work/handoffs/leader/.rotate.lock");
    let lock_b = dir_b.join("work/handoffs/leader/.rotate.lock");

    // 1. Core verify_high_priv_caller is NOT relaxed: raw UDS request with empty caller: {} MUST be rejected.
    {
        let (rd, mut wr) = UnixStream::connect(&sock).await.unwrap().into_split();
        let raw = json!({
            "v": 1, "id": 99, "method": "rotate.cancel",
            "params": { "projectRoot": dir_a.to_string_lossy(), "name": "leader" },
            "caller": {}
        });
        let mut line = serde_json::to_string(&raw).unwrap();
        line.push('\n');
        wr.write_all(line.as_bytes()).await.unwrap();
        wr.flush().await.unwrap();
        let mut resp = String::new();
        BufReader::new(rd).read_line(&mut resp).await.unwrap();
        let v: Value = serde_json::from_str(&resp).unwrap();
        assert_eq!(v["ok"], false, "empty caller must be rejected by real core: {v}");
        assert_eq!(v["error"]["code"], "CALLER_UNVERIFIED", "unexpected error: {v}");
        assert_eq!(v["error"]["exitCode"], 4, "unexpected exitCode: {v}");
        assert!(
            v["error"]["message"].as_str().unwrap_or("").contains("需要存活的 caller.pid"),
            "expected PID rejection message: {v}"
        );
        assert!(lock_a.exists(), "rejected raw call must not delete proj-a lock");
    }

    // 2. Front-door auth negative tests (with live caller.pid wired in UdsCoreRpcClient):
    //    unauth -> 401 and watch -> 403 for BOTH /_portal/api/rotate/cancel and /_portal/api/seat/revive.
    for (auth, role, expected) in [
        (false, "none", StatusCode::UNAUTHORIZED),
        (true, "watch", StatusCode::FORBIDDEN),
    ] {
        let st_neg = make_state(auth, role);
        let (s1, _) = call(st_neg.clone(), Method::POST, "/_portal/api/rotate/cancel", Some(json!({"workspaceId": id_a, "name": "leader"}))).await;
        assert_eq!(s1, expected, "rotate/cancel auth check failed for role={role}");
        let (s2, _) = call(st_neg, Method::POST, "/_portal/api/seat/revive", Some(json!({"workspaceId": id_a, "name": "leader"}))).await;
        assert_eq!(s2, expected, "seat/revive auth check failed for role={role}");
    }
    assert!(lock_a.exists() && lock_b.exists(), "blocked auth requests must leave both locks untouched");

    // 3. All 4 portal UdsCoreRpcClient methods pass real core verify_high_priv_caller (NO CODINGHUB_TEST=1):
    // (a) rotate.cancel via HTTP route -> 200 ok, deletes proj-a lock, preserves proj-b lock.
    let (st, j) = call(st_drive.clone(), Method::POST, "/_portal/api/rotate/cancel", Some(json!({"workspaceId": id_a, "name": "leader"}))).await;
    assert_eq!((st, j["ok"].as_bool()), (StatusCode::OK, Some(true)), "real core rotate.cancel failed: {j}");
    assert!(!lock_a.exists(), "proj-a .rotate.lock must be deleted");
    assert!(lock_b.exists(), "proj-b .rotate.lock must remain isolated and untouched");

    // (b) seat.revive via HTTP route -> passes verify_high_priv_caller (reaches revive domain logic, never CALLER_UNVERIFIED).
    let (st_rev, j_rev) = call(st_drive, Method::POST, "/_portal/api/seat/revive", Some(json!({"workspaceId": id_a, "name": "leader"}))).await;
    assert_ne!(j_rev["code"].as_str(), Some("CALLER_UNVERIFIED"), "seat.revive must pass caller.pid check: {st_rev} {j_rev}");
    assert!(!j_rev["error"].as_str().unwrap_or("").contains("需要存活的 caller.pid"), "seat.revive must not fail PID check: {st_rev} {j_rev}");

    // (c) watchdog.tick (HIGH_PRIV_WRITE_METHODS, previously silently discarded) -> Ok.
    let tick_res = uds_rpc.call("watchdog.tick", json!({ "projectRoot": dir_a.to_string_lossy() }), 5_000).await;
    assert!(tick_res.is_ok(), "watchdog.tick via UdsCoreRpcClient must pass verify_high_priv_caller: {tick_res:?}");

    // (d) hc.list (read-only) -> Ok.
    let hc_res = uds_rpc.call("hc.list", json!({}), 5_000).await;
    assert!(hc_res.is_ok(), "hc.list via UdsCoreRpcClient must succeed: {hc_res:?}");

    let _ = shutdown.send(true);
    let _ = srv_handle.await;
}

async fn call_init_save(state: Arc<PortalState>, body: Value) -> (StatusCode, Value) {
    let req = Request::builder().method(Method::POST).uri("/_init/api/save")
        .header("content-type", "application/json").body(Body::from(body.to_string())).unwrap();
    let resp = codinghub_portal::init_api::routes().with_state(state).oneshot(req).await.unwrap();
    let st = resp.status();
    let bytes = resp.into_body().collect().await.unwrap().to_bytes();
    (st, serde_json::from_slice(&bytes).unwrap_or(Value::Null))
}

fn setup_init_project(td: &TempDir, name: &str, members_md: &str, seat_env_md: &str) -> (std::path::PathBuf, std::path::PathBuf) {
    let dir = td.path().join(name);
    fs::create_dir_all(dir.join("ledger")).unwrap();
    let roster_path = dir.join("ledger/roster.md");
    fs::write(&roster_path, format!(
        "# 团队名册\nmode: M\n\n## 成员\n| 名字 | 职位 | 引擎 | hc终端 | 原生会话id | 运行归属 | 状态 | 备注 |\n|---|---|---|---|---|---|---|---|\n{members_md}\n\n## 席位环境\n\n| 名字 | 引擎 | 原生会话id | 账号目录 | 实例目录 |\n|---|---|---|---|---|\n{seat_env_md}\n"
    )).unwrap();
    (dir, roster_path)
}

#[tokio::test]
async fn i619_rebind_codex_to_claude_sets_engine_question_mark_and_clears_seat_env() {
    let td = TempDir::new().unwrap();
    let (dir, roster_path) = setup_init_project(&td, "proj-i619-1",
        "| leader | leader | claude | t-lead | nid-L | local | 🟢 | lead-note |\n| sup | supervisor | codex | t-old | nid-old | local | 🟢 | 人工备注保留 |",
        "| sup | codex | nid-old | ~/.codex-acct | ~/.codex-inst |");
    let rpc = MockRpc::new(|m, _| match m {
        "hc.list" => Ok(json!([
            { "id": "t-lead", "name": "lead", "labels": { "agent_panel.agent": "claude" } },
            { "id": "t-new", "name": "sup-claude", "cwd": "/work/new-home", "labels": { "agent_panel.agent": "claude-code", "herdr.space": "sp-1" }, "status": { "state": "idle", "app": "claude-code" } }
        ])),
        _ => Ok(json!({ "ok": true })),
    });
    let (code, j) = call_init_save(state_with(true, "admin", base_env(&td), rpc.clone()), json!({
        "dir": dir, "mode": "M",
        "members": [{ "name": "leader", "position": "leader", "hcTerm": "t-lead" }, { "name": "sup", "position": "supervisor", "hcTerm": "t-new" }]
    })).await;
    assert_eq!(code, StatusCode::OK, "save failed: {j}");
    let sup = j["project"]["members"].as_array().unwrap().iter().find(|m| m["name"] == "sup").unwrap();
    assert_eq!((sup["engine"].as_str(), sup["nativeId"].as_str(), sup["home"].as_str(), sup["space"].as_str(), sup["note"].as_str()),
        (Some("claude"), Some("?"), Some("/work/new-home"), Some("sp-1"), Some("人工备注保留")));
    assert!(j["project"]["seatEnvs"].as_array().unwrap().is_empty(), "old SeatEnv must be removed: {j}");
    assert!(!fs::read_to_string(&roster_path).unwrap().contains(".codex-acct"), "roster.md must not retain old SeatEnv");
    assert!(rpc.calls.lock().unwrap().iter().any(|(m, _, _)| m == "seat.env"), "seat.env RPC should be triggered");
}

#[tokio::test]
async fn i619_offline_seat_with_idle_shell_remains_unchanged_on_other_setting_save() {
    let td = TempDir::new().unwrap();
    let (dir, roster_path) = setup_init_project(&td, "proj-i619-2",
        "| leader | leader | claude | t-lead | nid-L | local | 🟢 | lead-note |\n| offline | supervisor | codex | t-idle | nid-X | local | 🔴 | offline-note |",
        "| offline | codex | nid-X | ~/.codex-old | ~/.inst-old |");
    let rpc = MockRpc::new(|m, _| match m {
        "hc.list" => Ok(json!([{ "id": "t-idle", "name": "idle-shell", "cwd": "/tmp/nowhere", "status": { "state": "idle", "app": "bash" } }])),
        _ => Ok(json!({ "ok": true })),
    });
    let (code, j) = call_init_save(state_with(true, "admin", base_env(&td), rpc.clone()), json!({
        "dir": dir, "mode": "M", "fullAccess": true,
        "members": [{ "name": "leader", "position": "leader", "hcTerm": "t-lead" }, { "name": "offline", "position": "supervisor", "hcTerm": "t-idle" }]
    })).await;
    assert_eq!(code, StatusCode::OK, "save failed: {j}");
    let off = j["project"]["members"].as_array().unwrap().iter().find(|m| m["name"] == "offline").unwrap();
    assert_eq!((off["engine"].as_str(), off["nativeId"].as_str(), off["note"].as_str()), (Some("codex"), Some("nid-X"), Some("offline-note")));
    let se = j["project"]["seatEnvs"].as_array().unwrap();
    assert_eq!((se.len(), se[0]["name"].as_str(), se[0]["engine"].as_str(), se[0]["nativeId"].as_str()), (1, Some("offline"), Some("codex"), Some("nid-X")));
    assert!(fs::read_to_string(&roster_path).unwrap().contains(".codex-old"));
    assert!(!rpc.calls.lock().unwrap().iter().any(|(m, _, _)| m == "seat.env"));
}

#[tokio::test]
async fn i619_same_terminal_alias_id_vs_name_is_not_treated_as_change() {
    let td = TempDir::new().unwrap();
    let (dir, _) = setup_init_project(&td, "proj-i619-3",
        "| leader | leader | claude | t3rq | nid-keep | local | 🟢 | keep-note |",
        "| leader | claude | nid-keep | ~/.claude-acct | ~/.claude-inst |");
    let rpc = MockRpc::new(|m, _| match m {
        "hc.list" => Ok(json!([{ "id": "t3rq", "name": "leader-term-alias", "cwd": "/work/other", "labels": { "agent_panel.agent": "codex" }, "status": { "state": "idle", "app": "codex" } }])),
        _ => Ok(json!({ "ok": true })),
    });
    let (code, j) = call_init_save(state_with(true, "admin", base_env(&td), rpc.clone()), json!({
        "dir": dir, "mode": "M", "members": [{ "name": "leader", "position": "leader", "hcTerm": "leader-term-alias" }]
    })).await;
    assert_eq!(code, StatusCode::OK, "save failed: {j}");
    let m0 = &j["project"]["members"][0];
    assert_eq!((m0["engine"].as_str(), m0["nativeId"].as_str(), m0["note"].as_str()), (Some("claude"), Some("nid-keep"), Some("keep-note")));
    assert_eq!(j["project"]["seatEnvs"].as_array().unwrap().len(), 1);
    assert!(!rpc.calls.lock().unwrap().iter().any(|(m, _, _)| m == "seat.env"));
}

#[tokio::test]
async fn i619_missing_terminal_or_hc_list_failure_rejects_save_without_writing_roster() {
    let td = TempDir::new().unwrap();
    let env = base_env(&td);
    let (dir, roster_path) = setup_init_project(&td, "proj-i619-4",
        "| leader | leader | claude | t-old | nid-1 | local | 🟢 | n1 |",
        "| leader | claude | nid-1 | ~/.a | ~/.i |");
    let original = fs::read(&roster_path).unwrap();
    let rpc_err = MockRpc::new(|m, _| match m {
        "hc.list" => Err(CoreRpcError { code: "ECONNREFUSED".into(), message: "hc down".into(), exit_code: None, status: None }),
        _ => Ok(json!({ "ok": true })),
    });
    let (code, j) = call_init_save(state_with(true, "admin", env.clone(), rpc_err), json!({
        "dir": dir, "mode": "M", "members": [{ "name": "leader", "position": "leader", "hcTerm": "t-new" }]
    })).await;
    assert!(code == StatusCode::BAD_GATEWAY || code == StatusCode::BAD_REQUEST, "expected 400/502, got {code}: {j}");
    assert_eq!(fs::read(&roster_path).unwrap(), original, "roster.md must be byte-for-byte unchanged on RPC error");
    let rpc_miss = MockRpc::new(|m, _| match m {
        "hc.list" => Ok(json!([{ "id": "t-other", "name": "other" }])),
        _ => Ok(json!({ "ok": true })),
    });
    let (code, j) = call_init_save(state_with(true, "admin", env, rpc_miss), json!({
        "dir": dir, "mode": "M", "members": [{ "name": "leader", "position": "leader", "hcTerm": "t-missing" }]
    })).await;
    assert!(code == StatusCode::BAD_REQUEST || code == StatusCode::BAD_GATEWAY, "expected 400/502, got {code}: {j}");
    assert_eq!(fs::read(&roster_path).unwrap(), original, "roster.md must be byte-for-byte unchanged on missing term");
}

#[tokio::test]
async fn i619_two_seats_swap_terminals_resolve_new_engines_and_clear_old_seat_envs() {
    let td = TempDir::new().unwrap();
    let (dir, _) = setup_init_project(&td, "proj-i619-5",
        "| leader | leader | claude | t-a | nid-a | local | 🟢 | note-L |\n| sup | supervisor | codex | t-b | nid-b | local | 🟢 | note-S |",
        "| leader | claude | nid-a | ~/.ca | ~/.ci |\n| sup | codex | nid-b | ~/.xa | ~/.xi |");
    let rpc = MockRpc::new(|m, _| match m {
        "hc.list" => Ok(json!([
            { "id": "t-a", "name": "ta", "labels": { "agent_panel.agent": "claude" }, "status": { "app": "claude" } },
            { "id": "t-b", "name": "tb", "labels": { "agent_panel.agent": "codex" }, "status": { "app": "codex" } }
        ])),
        _ => Ok(json!({ "ok": true })),
    });
    let (code, j) = call_init_save(state_with(true, "admin", base_env(&td), rpc.clone()), json!({
        "dir": dir, "mode": "M",
        "members": [{ "name": "leader", "position": "leader", "hcTerm": "t-b" }, { "name": "sup", "position": "supervisor", "hcTerm": "t-a" }]
    })).await;
    assert_eq!(code, StatusCode::OK, "save failed: {j}");
    let members = j["project"]["members"].as_array().unwrap();
    let leader = members.iter().find(|m| m["name"] == "leader").unwrap();
    let sup = members.iter().find(|m| m["name"] == "sup").unwrap();
    assert_eq!((leader["engine"].as_str(), leader["nativeId"].as_str(), leader["note"].as_str()), (Some("codex"), Some("?"), Some("note-L")));
    assert_eq!((sup["engine"].as_str(), sup["nativeId"].as_str(), sup["note"].as_str()), (Some("claude"), Some("?"), Some("note-S")));
    assert!(j["project"]["seatEnvs"].as_array().unwrap().is_empty());
    assert!(rpc.calls.lock().unwrap().iter().any(|(m, _, _)| m == "seat.env"));
}

#[tokio::test]
async fn s215_i667_find_terminal_prefers_live_and_by_term_guard() {
    let td = TempDir::new().unwrap();
    let (dir, _) = setup_init_project(&td, "proj-s215-i667",
        "| leader | leader | claude | t-a | nid-a | local | 🟢 | note-L |\n| sup-old | supervisor | codex | t-b | nid-b | local | 🟢 | note-D |",
        "");
    // 1. Live terminal preferred over exited terminal sharing the same name/id.
    let rpc_live_pref = MockRpc::new(|m, _| match m {
        "hc.list" => Ok(json!([
            { "id": "t-dup", "name": "dup", "state": "exited", "labels": { "agent_panel.agent": "claude" } },
            { "id": "t-dup", "name": "dup", "state": "live", "labels": { "agent_panel.agent": "codex" } }
        ])),
        _ => Ok(json!({ "ok": true })),
    });
    let (code, j) = call_init_save(state_with(true, "admin", base_env(&td), rpc_live_pref), json!({
        "dir": dir, "mode": "M",
        "members": [{ "name": "leader", "position": "leader", "hcTerm": "t-dup" }, { "name": "sup-old", "position": "supervisor", "hcTerm": "t-b" }]
    })).await;
    assert_eq!(code, StatusCode::OK, "save failed: {j}");
    let leader = j["project"]["members"].as_array().unwrap().iter().find(|m| m["name"] == "leader").unwrap();
    assert_eq!(leader["engine"].as_str(), Some("codex"), "must resolve live terminal over exited duplicate: {leader}");

    // 2. Same-position single-seat in-place rename allows by_term fallback (preserves nativeId).
    let (dir2, _) = setup_init_project(&td, "proj-s215-i667-ren",
        "| leader | leader | claude | t-l | nid-l | local | 🟢 | note-L |\n| sup-old | supervisor | codex | t-b | nid-b | local | 🟢 | note-D |", "");
    let rpc_ren = MockRpc::new(|m, _| match m {
        "hc.list" => Ok(json!([{ "id": "t-b", "state": "live", "labels": { "agent_panel.agent": "codex" } }])),
        _ => Ok(json!({ "ok": true })),
    });
    let (code, j) = call_init_save(state_with(true, "admin", base_env(&td), rpc_ren), json!({
        "dir": dir2, "mode": "M",
        "members": [{ "name": "leader", "position": "leader", "hcTerm": "t-l" }, { "name": "sup-new", "position": "supervisor", "hcTerm": "t-b" }]
    })).await;
    assert_eq!(code, StatusCode::OK, "rename save failed: {j}");
    let sup_new = j["project"]["members"].as_array().unwrap().iter().find(|m| m["name"] == "sup-new").unwrap();
    assert_eq!(sup_new["nativeId"].as_str(), Some("nid-b"), "in-place rename should preserve nativeId: {sup_new}");

    // 3. Cross-position rename onto existing terminal must NOT reuse prev via by_term; resolves new term and sets nativeId="?".
    let (dir3, _) = setup_init_project(&td, "proj-s215-i667-cross",
        "| leader | leader | claude | t-l | nid-l | local | 🟢 | note-L |\n| sup-old | supervisor | codex | t-b | nid-b | local | 🟢 | note-D |", "");
    let rpc_cross = MockRpc::new(|m, _| match m {
        "hc.list" => Ok(json!([{ "id": "t-b", "state": "live", "labels": { "agent_panel.agent": "claude" } }])),
        _ => Ok(json!({ "ok": true })),
    });
    let (code, j) = call_init_save(state_with(true, "admin", base_env(&td), rpc_cross), json!({
        "dir": dir3, "mode": "M",
        "members": [{ "name": "leader", "position": "leader", "hcTerm": "t-l" }, { "name": "arch-new", "position": "architect", "hcTerm": "t-b" }]
    })).await;
    assert_eq!(code, StatusCode::OK, "cross-pos save failed: {j}");
    let m0 = j["project"]["members"].as_array().unwrap().iter().find(|m| m["name"] == "arch-new").unwrap();
    assert_eq!((m0["engine"].as_str(), m0["nativeId"].as_str()), (Some("claude"), Some("?")), "cross-position must reset prev and set nativeId=?: {m0}");
}
