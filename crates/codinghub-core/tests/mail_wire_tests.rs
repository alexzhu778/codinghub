//! Real-UDS integration tests for the native `codinghub-mail` wiring:
//! `coord.nextId` / `mail.send` / `mail.read` / `mail.inbox` /
//! `mail.admin.*` are served in-process (zero Node subprocess), the
//! `core.health` loop flags follow their env contract, and `schedule.*`
//! stays on the transitional bridge.

use serde_json::{Value, json};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::time::Duration;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::UnixStream;

use codinghub_core::gate::GateStateStore;
use codinghub_core::herdr_adapter::HerdrAdapter;
use codinghub_core::rpc_server::{CoreRpcServer, CoreServerConfig};
use codinghub_core::seat_state::SeatStateManager;

struct TestServer {
    _dir: tempfile::TempDir,
    proj: PathBuf,
    gate: std::sync::Arc<GateStateStore>,
    sock: PathBuf,
    shutdown: tokio::sync::watch::Sender<bool>,
    handle: tokio::task::JoinHandle<Result<(), codinghub_core::CoreRpcError>>,
}

impl TestServer {
    async fn start(test_mode: bool, env_extra: &[(&str, &str)]) -> Self {
        let dir = tempfile::tempdir().expect("tempdir");
        let proj = dir.path().join("demo-proj");
        std::fs::create_dir_all(proj.join("ledger")).expect("ledger dir");
        std::fs::write(
            proj.join("ledger/roster.md"),
            "# 名册\nmode: M\n\n## 成员\n| 名字 | 职位 | 引擎 | hc终端 | 原生会话id | 运行归属 | 状态 | 备注 |\n|---|---|---|---|---|---|---|---|\n| human | human | — | — | — | — | — | — |\n| leader | leader | claude | t-leader | nid-L1 | local | 在线 | — |\n| supervisor | supervisor | claude | t-sup | nid-S1 | local | 在线 | — |\n| verifier | verifier | codex | t-ver | nid-V1 | local | 在线 | — |\n",
        )
        .expect("roster");
        // Empty fake proc root: caller identity comes only from the RPC
        // caller block, never from ambient /proc env of the test runner.
        let fake_proc = dir.path().join("fake-proc");
        std::fs::create_dir_all(&fake_proc).expect("fake proc dir");
        // Isolated registry containing only the demo project (C1517 recall
        // scans registered projects; never the host registry).
        let projects_file = dir.path().join("projects.json");
        std::fs::write(
            &projects_file,
            json!({ "version": 3, "projects": [{ "dir": proj.to_string_lossy() }] }).to_string(),
        )
        .expect("projects registry");
        let sock = dir.path().join("core.sock");

        let herdr = HerdrAdapter::new(dir.path().join("herdr.sock"));
        herdr
            .set_snapshot_for_test(vec![
                json!({
                    "address": "t-leader",
                    "name": "leader",
                    "state": "live",
                    "status": { "state": "idle", "app": "claude" }
                }),
                json!({
                    "address": "t-sup",
                    "name": "supervisor",
                    "state": "live",
                    "status": { "state": "idle", "app": "claude" }
                }),
            ])
            .await;
        let seat_state = SeatStateManager::new(std::sync::Arc::clone(&herdr));
        seat_state.spawn_background();

        let mut env: HashMap<String, String> = HashMap::new();
        if test_mode {
            env.insert("CODINGHUB_TEST".to_string(), "1".to_string());
        }
        env.insert(
            "CODINGHUB_CORE_SOCK".to_string(),
            sock.to_string_lossy().into_owned(),
        );
        env.insert(
            "CODINGHUB_SUBCLI_PROC_ROOT".to_string(),
            fake_proc.to_string_lossy().into_owned(),
        );
        env.insert(
            "CODINGHUB_PROJECTS_FILE".to_string(),
            projects_file.to_string_lossy().into_owned(),
        );
        for (key, value) in env_extra {
            env.insert((*key).to_string(), (*value).to_string());
        }

        let server = CoreRpcServer::bind(CoreServerConfig {
            socket_path: sock.clone(),
            repo_root: dir.path().to_path_buf(),
            env,
            herdr,
            seat_state,
            stream_heartbeat_ms: 5_000,
        })
        .await
        .expect("bind test server");
        let shutdown = server.shutdown_handle();
        let gate = server.gate();
        let handle = tokio::spawn(async move { server.serve().await });
        Self {
            _dir: dir,
            proj,
            gate,
            sock,
            shutdown,
            handle,
        }
    }

    async fn stop(self) {
        let _ = self.shutdown.send(true);
        let _ = self.handle.await;
    }
}

async fn rpc(sock: &Path, req: &Value) -> Value {
    let mut stream = UnixStream::connect(sock).await.expect("connect core.sock");
    let mut line = serde_json::to_string(req).expect("serialize request");
    line.push('\n');
    stream
        .write_all(line.as_bytes())
        .await
        .expect("write request");
    stream.flush().await.expect("flush request");
    let mut reader = BufReader::new(stream);
    let mut resp_line = String::new();
    tokio::time::timeout(Duration::from_secs(15), reader.read_line(&mut resp_line))
        .await
        .expect("rpc timeout")
        .expect("read rpc response");
    serde_json::from_str(resp_line.trim()).expect("valid json response")
}

fn req(id: u32, method: &str, params: Value, caller: Value) -> Value {
    json!({ "v": 1, "id": id, "method": method, "params": params, "caller": caller })
}

fn human_caller(proj: &Path) -> Value {
    json!({ "cwd": proj.to_string_lossy() })
}

fn leader_caller(proj: &Path) -> Value {
    json!({
        "cwd": proj.to_string_lossy(),
        "hcTerminalId": "t-leader",
        "seat": "leader",
        "lang": "en"
    })
}

fn supervisor_caller(proj: &Path) -> Value {
    json!({
        "cwd": proj.to_string_lossy(),
        "hcTerminalId": "t-sup",
        "seat": "supervisor",
        "lang": "en"
    })
}

fn subcli_caller(proj: &Path) -> Value {
    json!({
        "cwd": proj.to_string_lossy(),
        "hcTerminalId": "t-leader",
        "seat": "leader",
        "subcliJob": "subcli-test-1",
        "lang": "en"
    })
}

fn proj_param(server: &TestServer, extra: Value) -> Value {
    let mut params = json!({ "projectRoot": server.proj.to_string_lossy() });
    if let (Some(base), Some(extra)) = (params.as_object_mut(), extra.as_object()) {
        for (key, value) in extra {
            base.insert(key.clone(), value.clone());
        }
    }
    params
}

#[tokio::test]
async fn core_health_loops_follow_disable_env_and_test_defaults() {
    // CODINGHUB_DISABLE_*=1 forces every loop off.
    let server = TestServer::start(
        true,
        &[
            ("CODINGHUB_DISABLE_DELIVERY", "1"),
            ("CODINGHUB_DISABLE_SCHEDULE", "1"),
            ("CODINGHUB_DISABLE_WATCHDOG", "1"),
        ],
    )
    .await;
    let health = rpc(
        &server.sock,
        &json!({ "v": 1, "id": 1, "method": "core.health", "params": {} }),
    )
    .await;
    assert_eq!(health["ok"], json!(true), "{health}");
    assert_eq!(
        health["result"]["loops"],
        json!({ "delivery": false, "schedule": false, "watchdog": false }),
        "{health}"
    );
    assert_eq!(
        health["result"]["loopEnv"],
        json!({
            "delivery": "CODINGHUB_DISABLE_DELIVERY",
            "schedule": "CODINGHUB_DISABLE_SCHEDULE",
            "watchdog": "CODINGHUB_DISABLE_WATCHDOG"
        }),
        "{health}"
    );
    server.stop().await;

    // Production default (no CODINGHUB_TEST=1): loops enabled.
    let server = TestServer::start(false, &[]).await;
    let health = rpc(
        &server.sock,
        &json!({ "v": 1, "id": 1, "method": "core.health", "params": {} }),
    )
    .await;
    assert_eq!(
        health["result"]["loops"],
        json!({ "delivery": true, "schedule": true, "watchdog": true }),
        "{health}"
    );
    server.stop().await;

    // Test-mode default (CODINGHUB_TEST=1, no disable vars): loops off.
    let server = TestServer::start(true, &[]).await;
    let health = rpc(
        &server.sock,
        &json!({ "v": 1, "id": 1, "method": "core.health", "params": {} }),
    )
    .await;
    assert_eq!(
        health["result"]["loops"],
        json!({ "delivery": false, "schedule": false, "watchdog": false }),
        "{health}"
    );
    server.stop().await;

    // Explicit "0" re-enables a single loop even in test mode.
    let server = TestServer::start(true, &[("CODINGHUB_DISABLE_DELIVERY", "0")]).await;
    let health = rpc(
        &server.sock,
        &json!({ "v": 1, "id": 1, "method": "core.health", "params": {} }),
    )
    .await;
    assert_eq!(
        health["result"]["loops"],
        json!({ "delivery": true, "schedule": false, "watchdog": false }),
        "{health}"
    );
    server.stop().await;
}

#[tokio::test]
async fn coord_next_id_allocates_monotonically_over_uds() {
    let server = TestServer::start(true, &[]).await;
    let first = rpc(
        &server.sock,
        &req(
            1,
            "coord.nextId",
            proj_param(&server, json!({})),
            leader_caller(&server.proj),
        ),
    )
    .await;
    assert_eq!(first["ok"], json!(true), "{first}");
    let first_id = first["result"]["coordId"]
        .as_str()
        .expect("coordId")
        .to_string();
    assert_eq!(first["result"]["owner"], json!("leader"), "{first}");

    let second = rpc(
        &server.sock,
        &req(
            2,
            "coord.nextId",
            proj_param(&server, json!({})),
            leader_caller(&server.proj),
        ),
    )
    .await;
    assert_eq!(second["ok"], json!(true), "{second}");
    let second_id = second["result"]["coordId"]
        .as_str()
        .expect("coordId")
        .to_string();

    let num = |id: &str| -> u64 {
        id.trim_start_matches('C')
            .parse::<u64>()
            .expect("numeric coord id")
    };
    assert!(
        num(&second_id) > num(&first_id),
        "{first_id} -> {second_id}"
    );

    // Subcli callers are rejected natively with SUBCLI_FORBIDDEN (exit 2).
    let denied = rpc(
        &server.sock,
        &req(
            3,
            "coord.nextId",
            proj_param(&server, json!({})),
            subcli_caller(&server.proj),
        ),
    )
    .await;
    assert_eq!(denied["ok"], json!(false), "{denied}");
    assert_eq!(
        denied["error"]["code"],
        json!("SUBCLI_FORBIDDEN"),
        "{denied}"
    );
    assert_eq!(denied["error"]["exitCode"], json!(2), "{denied}");
    server.stop().await;
}

#[tokio::test]
async fn mail_send_inbox_read_roundtrip_with_idempotency_replay() {
    let server = TestServer::start(true, &[]).await;
    std::fs::create_dir_all(server.proj.join("work/coordination")).unwrap();
    std::fs::write(
        server.proj.join("work/coordination/C100-query.md"),
        "# C100 query\nhello wire test\n",
    )
    .unwrap();
    let send_params = proj_param(
        &server,
        json!({
            "to": "supervisor",
            "type": "query",
            "id": "C100",
            "idempotencyKey": "wire-key-1"
        }),
    );
    let sent = rpc(
        &server.sock,
        &req(
            1,
            "mail.send",
            send_params.clone(),
            leader_caller(&server.proj),
        ),
    )
    .await;
    assert_eq!(sent["ok"], json!(true), "{sent}");
    let mail_id = sent["result"]["mailId"]
        .as_str()
        .expect("mailId")
        .to_string();
    assert!(!mail_id.is_empty(), "{sent}");
    assert!(
        sent["result"]["output"]
            .as_str()
            .expect("output")
            .contains(&mail_id),
        "{sent}"
    );

    // Idempotent replay: same key + payload returns the same letter.
    let replayed = rpc(
        &server.sock,
        &req(2, "mail.send", send_params, leader_caller(&server.proj)),
    )
    .await;
    assert_eq!(replayed["ok"], json!(true), "{replayed}");
    assert_eq!(replayed["result"]["mailId"], json!(&mail_id), "{replayed}");
    assert_eq!(replayed["result"]["replayed"], json!(true), "{replayed}");

    // Inbox peek (read-only): exactly one queued letter, no duplicate.
    let inbox = rpc(
        &server.sock,
        &req(
            3,
            "mail.inbox",
            proj_param(&server, json!({})),
            supervisor_caller(&server.proj),
        ),
    )
    .await;
    assert_eq!(inbox["ok"], json!(true), "{inbox}");
    assert_eq!(inbox["result"]["count"], json!(1), "{inbox}");
    assert!(inbox["result"].get("queue").is_none(), "C1453 #4: no duplicate queue field: {inbox}");
    assert_eq!(
        inbox["result"]["letters"][0]["id"],
        json!(&mail_id),
        "{inbox}"
    );

    // Read drains the mailbox and streams the signed body.
    let read = rpc(
        &server.sock,
        &req(
            4,
            "mail.read",
            proj_param(&server, json!({})),
            supervisor_caller(&server.proj),
        ),
    )
    .await;
    assert_eq!(read["ok"], json!(true), "{read}");
    assert_eq!(read["result"]["count"], json!(1), "{read}");
    let output = read["result"]["output"].as_str().expect("read output");
    assert!(output.contains("C100"), "{read}");
    assert!(output.contains(&mail_id), "{read}");

    let inbox_after = rpc(
        &server.sock,
        &req(
            5,
            "mail.inbox",
            proj_param(&server, json!({})),
            supervisor_caller(&server.proj),
        ),
    )
    .await;
    assert_eq!(inbox_after["ok"], json!(true), "{inbox_after}");
    assert_eq!(inbox_after["result"]["count"], json!(0), "{inbox_after}");
    server.stop().await;
}

#[tokio::test]
async fn mail_send_rejects_subcli_caller() {
    let server = TestServer::start(true, &[]).await;
    let denied = rpc(
        &server.sock,
        &req(
            1,
            "mail.send",
            proj_param(
                &server,
                json!({ "to": "supervisor", "freeText": ["blocked"] }),
            ),
            subcli_caller(&server.proj),
        ),
    )
    .await;
    assert_eq!(denied["ok"], json!(false), "{denied}");
    assert_eq!(
        denied["error"]["code"],
        json!("SUBCLI_FORBIDDEN"),
        "{denied}"
    );
    assert_eq!(denied["error"]["exitCode"], json!(2), "{denied}");
    server.stop().await;
}

#[tokio::test]
async fn mail_admin_authorization_allows_leader_and_human_rejects_subcli() {
    let server = TestServer::start(true, &[]).await;
    std::fs::create_dir_all(server.proj.join("work/coordination")).unwrap();
    std::fs::write(
        server.proj.join("work/coordination/C101-query.md"),
        "# C101 query\nadmin me\n",
    )
    .unwrap();
    let sent = rpc(
        &server.sock,
        &req(
            1,
            "mail.send",
            proj_param(
                &server,
                json!({ "to": "supervisor", "type": "query", "id": "C101" }),
            ),
            leader_caller(&server.proj),
        ),
    )
    .await;
    assert_eq!(sent["ok"], json!(true), "{sent}");
    let mail_id = sent["result"]["mailId"]
        .as_str()
        .expect("mailId")
        .to_string();

    let listed = rpc(
        &server.sock,
        &req(
            2,
            "mail.admin.list",
            proj_param(&server, json!({})),
            leader_caller(&server.proj),
        ),
    )
    .await;
    assert_eq!(listed["ok"], json!(true), "{listed}");
    assert_eq!(listed["result"]["caller"], json!("leader"), "{listed}");
    assert!(
        listed["result"]["count"].as_u64().unwrap_or(0) >= 1,
        "{listed}"
    );

    let human_listed = rpc(
        &server.sock,
        &req(
            3,
            "mail.admin.list",
            proj_param(&server, json!({})),
            human_caller(&server.proj),
        ),
    )
    .await;
    assert_eq!(human_listed["ok"], json!(true), "{human_listed}");
    assert_eq!(
        human_listed["result"]["caller"],
        json!("human"),
        "{human_listed}"
    );

    let supervisor_denied = rpc(
        &server.sock,
        &req(
            4,
            "mail.admin.list",
            proj_param(&server, json!({})),
            supervisor_caller(&server.proj),
        ),
    )
    .await;
    assert_eq!(supervisor_denied["ok"], json!(false), "{supervisor_denied}");
    assert_eq!(
        supervisor_denied["error"]["code"],
        json!("ROLE_FORBIDDEN"),
        "{supervisor_denied}"
    );
    assert_eq!(
        supervisor_denied["error"]["exitCode"],
        json!(2),
        "{supervisor_denied}"
    );

    let subcli_denied = rpc(
        &server.sock,
        &req(
            5,
            "mail.admin.list",
            proj_param(&server, json!({})),
            subcli_caller(&server.proj),
        ),
    )
    .await;
    assert_eq!(subcli_denied["ok"], json!(false), "{subcli_denied}");
    assert_eq!(
        subcli_denied["error"]["code"],
        json!("SUBCLI_FORBIDDEN"),
        "{subcli_denied}"
    );
    assert_eq!(
        subcli_denied["error"]["exitCode"],
        json!(2),
        "{subcli_denied}"
    );

    // recall (leader) -> dead; retry on dead is refused; requeue -> queued.
    let recalled = rpc(
        &server.sock,
        &req(
            6,
            "mail.admin.recall",
            proj_param(&server, json!({ "id": &mail_id })),
            leader_caller(&server.proj),
        ),
    )
    .await;
    assert_eq!(recalled["ok"], json!(true), "{recalled}");
    assert_eq!(recalled["result"]["ok"], json!(true), "{recalled}");
    assert_eq!(recalled["result"]["state"], json!("dead"), "{recalled}");

    let retry_dead = rpc(
        &server.sock,
        &req(
            7,
            "mail.admin.retry",
            proj_param(&server, json!({ "id": &mail_id, "role": "supervisor" })),
            leader_caller(&server.proj),
        ),
    )
    .await;
    assert_eq!(retry_dead["ok"], json!(true), "{retry_dead}");
    assert_eq!(retry_dead["result"]["ok"], json!(false), "{retry_dead}");
    assert_eq!(
        retry_dead["result"]["error"],
        json!("dead_use_requeue"),
        "{retry_dead}"
    );

    let requeued = rpc(
        &server.sock,
        &req(
            8,
            "mail.admin.requeue",
            proj_param(&server, json!({ "id": &mail_id, "role": "supervisor" })),
            human_caller(&server.proj),
        ),
    )
    .await;
    assert_eq!(requeued["ok"], json!(true), "{requeued}");
    assert_eq!(requeued["result"]["ok"], json!(true), "{requeued}");
    assert_eq!(requeued["result"]["state"], json!("queued"), "{requeued}");

    let retried = rpc(
        &server.sock,
        &req(
            9,
            "mail.admin.retry",
            proj_param(&server, json!({ "mailId": &mail_id, "role": "supervisor" })),
            leader_caller(&server.proj),
        ),
    )
    .await;
    assert_eq!(retried["ok"], json!(true), "{retried}");
    assert_eq!(retried["result"]["ok"], json!(true), "{retried}");
    assert_eq!(retried["result"]["state"], json!("queued"), "{retried}");

    let subcli_recall = rpc(
        &server.sock,
        &req(
            10,
            "mail.admin.recall",
            proj_param(&server, json!({ "id": &mail_id, "role": "supervisor" })),
            subcli_caller(&server.proj),
        ),
    )
    .await;
    assert_eq!(subcli_recall["ok"], json!(false), "{subcli_recall}");
    assert_eq!(
        subcli_recall["error"]["code"],
        json!("SUBCLI_FORBIDDEN"),
        "{subcli_recall}"
    );
    assert_eq!(
        subcli_recall["error"]["exitCode"],
        json!(2),
        "{subcli_recall}"
    );
    server.stop().await;
}

#[tokio::test]
async fn schedule_list_stays_on_transitional_bridge() {
    let server = TestServer::start(true, &[]).await;
    let health = rpc(
        &server.sock,
        &json!({ "v": 1, "id": 1, "method": "core.health", "params": {} }),
    )
    .await;
    assert_eq!(health["ok"], json!(true), "{health}");
    let methods = health["result"]["methods"].as_array().expect("methods");
    assert!(methods.iter().any(|m| m == "schedule.list"), "{health}");
    assert!(methods.iter().any(|m| m == "mail.inbox"), "{health}");
    assert!(
        methods.iter().any(|m| m == "mail.admin.requeue"),
        "{health}"
    );

    assert_eq!(
        health["result"]["loopsRunning"],
        json!({ "delivery": false, "schedule": false, "watchdog": false }),
        "{health}"
    );
    assert_eq!(
        health["result"]["loopsLastRunMs"],
        json!({ "delivery": null, "schedule": null, "watchdog": null }),
        "{health}"
    );
    // C1453 #1: English caller.lang messages on mail.read
    let mut en_human = human_caller(&server.proj);
    en_human["lang"] = json!("en");
    let miss_role = rpc(
        &server.sock,
        &req(3, "mail.read", proj_param(&server, json!({})), en_human.clone()),
    )
    .await;
    assert_eq!(
        miss_role["error"]["message"],
        json!("Host call to mail.read requires role"),
        "{miss_role}"
    );
    let bad_role = rpc(
        &server.sock,
        &req(
            4,
            "mail.read",
            proj_param(&server, json!({ "role": "ghost" })),
            en_human.clone(),
        ),
    )
    .await;
    assert_eq!(
        bad_role["error"]["message"],
        json!("Role is not a non-human member in project roster: ghost"),
        "{bad_role}"
    );
    let empty_en = rpc(
        &server.sock,
        &req(
            5,
            "mail.read",
            proj_param(&server, json!({ "role": "supervisor" })),
            en_human,
        ),
    )
    .await;
    assert_eq!(empty_en["ok"], json!(true), "{empty_en}");
    assert!(
        empty_en["result"]["output"]
            .as_str()
            .unwrap_or("")
            .contains("has no unread mail"),
        "{empty_en}"
    );

    // C1472: `schedule.*` is now native inside codinghub-core (transitional bridge deleted).
    let scheduled = rpc(
        &server.sock,
        &req(
            2,
            "schedule.list",
            proj_param(&server, json!({})),
            leader_caller(&server.proj),
        ),
    )
    .await;
    assert_eq!(scheduled["ok"], json!(true), "{scheduled}");
    assert_eq!(scheduled["result"]["tasks"], json!([]), "{scheduled}");

    // External spoof of `watchdogInternal` must be rejected with ROLE_FORBIDDEN.
    let spoof = rpc(
        &server.sock,
        &req(
            6,
            "rotate.exec",
            proj_param(&server, json!({ "role": "supervisor", "watchdogInternal": true })),
            leader_caller(&server.proj),
        ),
    )
    .await;
    assert_eq!(spoof["ok"], json!(false), "{spoof}");
    assert_eq!(spoof["error"]["code"], json!("ROLE_FORBIDDEN"), "{spoof}");

    // C1478: 4 non-frozen lifecycle methods must be gone (UNKNOWN_METHOD).
    for removed in ["watchdog.registry", "seatRuntime.poll", "rotate.trigger", "rotate.cancelHttp"] {
        let res = rpc(
            &server.sock,
            &req(7, removed, proj_param(&server, json!({})), leader_caller(&server.proj)),
        )
        .await;
        assert_eq!(res["ok"], json!(false), "{removed}: {res}");
        assert_eq!(res["error"]["code"], json!("UNKNOWN_METHOD"), "{removed}: {res}");
    }

    // C1478: mail.admin.dead & mail.admin.clearStash work natively (and reject subcli).
    std::fs::create_dir_all(server.proj.join("work/coordination")).unwrap();
    std::fs::write(server.proj.join("work/coordination/C1478-query.md"), "# C1478\n").unwrap();
    let sent = rpc(
        &server.sock,
        &req(
            8,
            "mail.send",
            proj_param(&server, json!({ "to": "supervisor", "type": "query", "id": "C1478" })),
            leader_caller(&server.proj),
        ),
    )
    .await;
    assert_eq!(sent["ok"], json!(true), "{sent}");
    let mail_id = sent["result"]["mailId"].as_str().expect("mailId").to_string();
    let dead_sub = rpc(
        &server.sock,
        &req(
            9,
            "mail.admin.dead",
            proj_param(&server, json!({ "id": mail_id })),
            subcli_caller(&server.proj),
        ),
    )
    .await;
    assert_eq!(dead_sub["error"]["code"], json!("SUBCLI_FORBIDDEN"), "{dead_sub}");
    let dead_ok = rpc(
        &server.sock,
        &req(
            10,
            "mail.admin.dead",
            proj_param(&server, json!({ "id": mail_id, "reason": "c1478_test" })),
            leader_caller(&server.proj),
        ),
    )
    .await;
    assert_eq!(dead_ok["ok"], json!(true), "{dead_ok}");
    assert_eq!(dead_ok["result"]["state"], json!("dead"), "{dead_ok}");

    let stash_dir = server.proj.join("work/mail/supervisor/.stash");
    std::fs::create_dir_all(&stash_dir).unwrap();
    std::fs::write(stash_dir.join("s-c1478.md"), "draft to clear").unwrap();
    std::fs::write(
        stash_dir.join("s-c1478.json"),
        json!({ "v": 1, "stashId": "s-c1478", "role": "supervisor", "term": "t-sup", "createdAt": 1700000000001_i64, "state": "card", "chars": 14, "sha256": "abc" }).to_string(),
    )
    .unwrap();
    let cleared = rpc(
        &server.sock,
        &req(
            11,
            "mail.admin.clearStash",
            proj_param(&server, json!({ "stashId": "s-c1478" })),
            leader_caller(&server.proj),
        ),
    )
    .await;
    assert_eq!(cleared["ok"], json!(true), "{cleared}");
    assert_eq!(cleared["result"]["deleted"], json!(true), "{cleared}");
    assert!(!stash_dir.join("s-c1478.json").exists());

    server.stop().await;
}

#[tokio::test]
async fn mail_state_returns_stashes_and_stuck_cards_and_watch_redacts_text() {
    let server = TestServer::start(true, &[]).await;
    // Seed a `card` stash, a `manual_clear` stash, an `escalated` letter, and stuck reminder ledger.
    let stash_dir = server.proj.join("work/mail/supervisor/.stash");
    std::fs::create_dir_all(&stash_dir).unwrap();
    std::fs::write(stash_dir.join("s-card.md"), "secret draft text").unwrap();
    std::fs::write(
        stash_dir.join("s-card.json"),
        json!({
            "v": 1, "stashId": "s-card", "role": "supervisor", "term": "t-sup",
            "createdAt": 1700000000001_i64, "state": "card", "chars": 17, "sha256": "abc"
        })
        .to_string(),
    )
    .unwrap();
    std::fs::write(stash_dir.join("s-mc.md"), "manual draft").unwrap();
    std::fs::write(
        stash_dir.join("s-mc.json"),
        json!({
            "v": 1, "stashId": "s-mc", "role": "supervisor", "term": "t-sup",
            "createdAt": 1700000000002_i64, "state": "manual_clear", "chars": 12, "sha256": "def"
        })
        .to_string(),
    )
    .unwrap();
    let qdir = server.proj.join("work/mail/supervisor/queue");
    std::fs::create_dir_all(&qdir).unwrap();
    std::fs::write(
        qdir.join("1700000000003-aaa111-leader.json"),
        json!({
            "v": 1, "id": "1700000000003-aaa111-leader", "from": "leader", "to": "supervisor",
            "state": "escalated", "holdReason": "timeout", "holdSince": 1700000000003_i64,
            "targetTerm": "t-sup"
        })
        .to_string(),
    )
    .unwrap();
    let status_dir = server.proj.join("work/status");
    std::fs::create_dir_all(&status_dir).unwrap();
    std::fs::write(
        status_dir.join("mail-stuck.json"),
        json!({
            "reminders": [{ "event": "escalated", "at": 1700000009999_i64, "ids": ["1700000000003-aaa111-leader"] }]
        })
        .to_string(),
    )
    .unwrap();

    let full = rpc(
        &server.sock,
        &req(1, "mail.state", proj_param(&server, json!({})), human_caller(&server.proj)),
    )
    .await;
    assert_eq!(full["ok"], json!(true), "{full}");
    let pane = &full["result"]["panes"]["t-sup"];
    assert_eq!(pane["manualClear"], json!(true), "{full}");
    assert_eq!(pane["manualClearStashIds"], json!(["s-mc"]), "{full}");
    assert_eq!(pane["cards"][0]["stashId"], json!("s-card"), "{full}");
    assert_eq!(pane["cards"][0]["text"], json!("secret draft text"), "{full}");
    assert_eq!(pane["stuckCards"][0]["id"], json!("1700000000003-aaa111-leader"), "{full}");
    assert_eq!(pane["stuckCards"][0]["reason"], json!("timeout"), "{full}");
    assert_eq!(pane["stuckCards"][0]["remindedAt"], json!(1700000009999_i64), "{full}");

    let watched = rpc(
        &server.sock,
        &req(
            2,
            "mail.state",
            proj_param(&server, json!({ "watch": true })),
            human_caller(&server.proj),
        ),
    )
    .await;
    assert_eq!(watched["ok"], json!(true), "{watched}");
    assert!(
        watched["result"]["panes"]["t-sup"]["cards"][0].get("text").is_none(),
        "watch role must not receive draft card text: {watched}"
    );

    // C1465 §3: leader may read draft text; non-host/non-leader callers (e.g. subcli)
    // are forced into redacted read-only mode even without watch=true.
    let leader = rpc(
        &server.sock,
        &req(3, "mail.state", proj_param(&server, json!({})), leader_caller(&server.proj)),
    )
    .await;
    assert_eq!(leader["ok"], json!(true), "{leader}");
    assert_eq!(
        leader["result"]["panes"]["t-sup"]["cards"][0]["text"],
        json!("secret draft text"),
        "{leader}"
    );

    let subcli = rpc(
        &server.sock,
        &req(4, "mail.state", proj_param(&server, json!({})), subcli_caller(&server.proj)),
    )
    .await;
    assert_eq!(subcli["ok"], json!(true), "{subcli}");
    assert!(
        subcli["result"]["panes"]["t-sup"]["cards"][0].get("text").is_none(),
        "non-host/non-leader caller must not receive draft card text: {subcli}"
    );
    server.stop().await;
}

#[tokio::test]
async fn mail_system_now_guards_subcli_body_and_runs_three_prechecks() {
    let server = TestServer::start(true, &[]).await;
    let subcli = rpc(
        &server.sock,
        &req(
            1,
            "mail.systemNow",
            proj_param(&server, json!({ "role": "supervisor", "id": "m-1" })),
            subcli_caller(&server.proj),
        ),
    )
    .await;
    assert_eq!(subcli["ok"], json!(false), "{subcli}");
    assert_eq!(subcli["error"]["code"], json!("SUBCLI_FORBIDDEN"), "{subcli}");
    assert_eq!(subcli["error"]["exitCode"], json!(2), "{subcli}");

    let with_body = rpc(
        &server.sock,
        &req(
            2,
            "mail.systemNow",
            proj_param(&server, json!({ "role": "supervisor", "id": "m-1", "body": "nope" })),
            human_caller(&server.proj),
        ),
    )
    .await;
    assert_eq!(with_body["ok"], json!(false), "{with_body}");
    assert_eq!(with_body["error"]["code"], json!("INVALID_PARAMS"), "{with_body}");

    // Precheck 1: missing letter -> NOT_FOUND (unknown_id)
    let missing = rpc(
        &server.sock,
        &req(
            3,
            "mail.systemNow",
            proj_param(&server, json!({ "role": "supervisor", "id": "1700000000099-123456-human" })),
            human_caller(&server.proj),
        ),
    )
    .await;
    assert_eq!(missing["ok"], json!(false), "{missing}");
    assert_eq!(missing["error"]["code"], json!("NOT_FOUND"), "{missing}");
    assert!(
        missing["error"]["message"].as_str().unwrap_or("").contains("unknown_id"),
        "{missing}"
    );

    // Prepare a real non-passable queued letter (from: "leader", not human/rotate) for prechecks 2 & 3
    let qdir = server.proj.join("work/mail/supervisor/queue");
    std::fs::create_dir_all(&qdir).unwrap();
    let letter_id = "1700000000099-123456-leader";
    std::fs::write(
        qdir.join(format!("{letter_id}.json")),
        json!({
            "v": 1, "id": letter_id, "from": "leader", "to": "supervisor",
            "state": "queued", "type": "query", "signed": "[from: leader] test"
        })
        .to_string(),
    )
    .unwrap();

    // Precheck 2: rotating lock present -> hold
    let handoffs = server.proj.join("work/handoffs/supervisor");
    std::fs::create_dir_all(&handoffs).unwrap();
    std::fs::write(
        handoffs.join(".rotate.lock"),
        json!({
            "role": "supervisor", "phase": "switching",
            "pid": std::process::id(), "startedAt": codinghub_core::now_ms()
        })
        .to_string(),
    )
    .unwrap();
    let held = rpc(
        &server.sock,
        &req(
            4,
            "mail.systemNow",
            proj_param(&server, json!({ "role": "supervisor", "id": letter_id, "awaitMs": 200 })),
            human_caller(&server.proj),
        ),
    )
    .await;
    assert_eq!(held["ok"], json!(true), "{held}");
    assert_eq!(held["result"]["ok"], json!(false), "{held}");
    assert_eq!(held["result"]["state"], json!("hold"), "{held}");
    assert_eq!(held["result"]["code"], json!("hold"), "{held}");
    let _ = std::fs::remove_file(handoffs.join(".rotate.lock"));

    // Precheck 3: active deliver lock -> busy
    let lock_path = server.proj.join("work/mail/supervisor/.deliver.lock");
    std::fs::write(
        &lock_path,
        json!({
            "pid": std::process::id(),
            "at": codinghub_core::now_ms(),
            "token": "t-busy"
        })
        .to_string(),
    )
    .unwrap();
    let busy = rpc(
        &server.sock,
        &req(
            5,
            "mail.systemNow",
            proj_param(&server, json!({ "role": "supervisor", "id": letter_id, "awaitMs": 200 })),
            human_caller(&server.proj),
        ),
    )
    .await;
    assert_eq!(busy["ok"], json!(true), "{busy}");
    assert_eq!(busy["result"]["ok"], json!(false), "{busy}");
    assert_eq!(busy["result"]["state"], json!("busy"), "{busy}");
    assert_eq!(busy["result"]["code"], json!("busy"), "{busy}");
    let _ = std::fs::remove_file(&lock_path);

    server.stop().await;
}

#[tokio::test]
async fn gate_list_report_and_subscribe_and_mail_admin_copied_manual_send() {
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
    let server = TestServer::start(true, &[]).await;

    // 1) Subscribe to gate.events.subscribe
    let stream = tokio::net::UnixStream::connect(&server.sock).await.unwrap();
    let (r, mut w) = stream.into_split();
    let mut reader = BufReader::new(r);
    let sub_req = json!({
        "v": 1, "id": 10, "method": "gate.events.subscribe", "params": {}
    });
    w.write_all(format!("{sub_req}\n").as_bytes()).await.unwrap();
    w.flush().await.unwrap();
    let mut line = String::new();
    reader.read_line(&mut line).await.unwrap();
    let init: Value = serde_json::from_str(&line).unwrap();
    assert_eq!(init["ok"], json!(true), "{init}");
    assert_eq!(init["result"]["subscribed"], json!(true), "{init}");

    // 2) Report human typing via RPC
    let rep = rpc(
        &server.sock,
        &req(11, "gate.reportHumanInput", json!({ "pane_id": "t-p1" }), human_caller(&server.proj)),
    )
    .await;
    assert_eq!(rep["ok"], json!(true), "{rep}");
    assert_eq!(rep["result"]["pane_id"], json!("t-p1"), "{rep}");

    // 3) List gate snapshot reflects lastTypedAt
    let gl = rpc(
        &server.sock,
        &req(12, "gate.list", json!({}), human_caller(&server.proj)),
    )
    .await;
    assert_eq!(gl["ok"], json!(true), "{gl}");
    assert!(gl["result"]["panes"]["t-p1"]["lastTypedAt"].is_i64(), "{gl}");

    // 4) mail.admin.copied stamps copiedAt on a real two-piece stash set (.json + .md)
    let stash_dir = server.proj.join("work/mail/supervisor/.stash");
    std::fs::create_dir_all(server.proj.join("work/mail/supervisor/queue")).unwrap();
    std::fs::create_dir_all(&stash_dir).unwrap();
    std::fs::write(
        stash_dir.join("s-copy.json"),
        json!({ "stashId": "s-copy", "role": "supervisor", "state": "card", "createdAt": 1 }).to_string(),
    )
    .unwrap();
    std::fs::write(stash_dir.join("s-copy.md"), "hi draft").unwrap();
    let cp = rpc(
        &server.sock,
        &req(13, "mail.admin.copied", proj_param(&server, json!({ "stash_id": "s-copy" })), human_caller(&server.proj)),
    )
    .await;
    assert_eq!(cp["ok"], json!(true), "{cp}");
    assert_eq!(cp["result"]["ok"], json!(true), "{cp}");
    assert_eq!(cp["result"]["role"], json!("supervisor"), "{cp}");
    let updated: Value = serde_json::from_str(&std::fs::read_to_string(stash_dir.join("s-copy.json")).unwrap()).unwrap();
    assert!(updated["copiedAt"].as_i64().unwrap_or(0) > 0, "{updated}");

    // 5) mail.admin.manualSend with unknown pane returns no_route
    let ms = rpc(
        &server.sock,
        &req(14, "mail.admin.manualSend", proj_param(&server, json!({ "pane_id": "no-such-pane" })), human_caller(&server.proj)),
    )
    .await;
    assert_eq!(ms["ok"], json!(true), "{ms}");
    assert_eq!(ms["result"]["ok"], json!(false), "{ms}");
    assert_eq!(ms["result"]["error"], json!("no_route"), "{ms}");

    drop(w);
    drop(reader);
    server.stop().await;
}

// ---- C1517 / D-C1516-1: mail.admin.recall by stash_id / ambiguous / gate ----

fn write_wire_stash(
    proj: &Path,
    role: &str,
    stash_id: &str,
    state: &str,
    term: Option<&str>,
    mail_id: Option<&str>,
) {
    let dir = proj.join("work/mail").join(role).join(".stash");
    std::fs::create_dir_all(&dir).expect("stash dir");
    std::fs::write(dir.join(format!("{stash_id}.md")), "wire draft").expect("stash md");
    std::fs::write(
        dir.join(format!("{stash_id}.json")),
        json!({
            "v": 1, "stashId": stash_id, "role": role, "term": term, "engine": Value::Null,
            "createdAt": 1700000000000i64, "state": state, "mailId": mail_id,
            "chars": 10, "sha256": "x"
        })
        .to_string(),
    )
    .expect("stash json");
}

fn read_wire_letter(proj: &Path, role: &str, sub: &str, id: &str) -> Value {
    let path = proj
        .join("work/mail")
        .join(role)
        .join(sub)
        .join(format!("{id}.json"));
    serde_json::from_str(&std::fs::read_to_string(&path).expect("letter file"))
        .expect("letter json")
}

async fn send_wire_letter(server: &TestServer, coord_id: &str, signed: &str) -> String {
    let coord_dir = server.proj.join("work/coordination");
    std::fs::create_dir_all(&coord_dir).expect("coordination dir");
    std::fs::write(
        coord_dir.join(format!("{coord_id}-query.md")),
        format!("# {coord_id} query\n{signed}\n"),
    )
    .expect("query file");
    let sent = rpc(
        &server.sock,
        &req(
            90,
            "mail.send",
            proj_param(
                server,
                json!({ "to": "supervisor", "type": "query", "id": coord_id, "signed": signed }),
            ),
            leader_caller(&server.proj),
        ),
    )
    .await;
    assert_eq!(sent["ok"], json!(true), "{sent}");
    sent["result"]["mailId"]
        .as_str()
        .expect("mailId")
        .to_string()
}

async fn wire_gate_phase(server: &TestServer, pane: &str) -> Value {
    let listed = rpc(
        &server.sock,
        &req(91, "gate.list", json!({}), human_caller(&server.proj)),
    )
    .await;
    assert_eq!(listed["ok"], json!(true), "{listed}");
    listed["result"]["panes"][pane]["phase"].clone()
}

#[tokio::test]
async fn recall_by_stash_id_recalls_mail_and_clears_manual_clear_gate() {
    let server = TestServer::start(true, &[]).await;
    let mail_id = send_wire_letter(&server, "C9201", "C1517 stash recall target").await;
    write_wire_stash(
        &server.proj,
        "supervisor",
        "wire-recall-stash-1",
        "manual_clear",
        Some("t-sup"),
        Some(&mail_id),
    );
    server.gate.set_phase("t-sup", "manual_clear", 0);

    let recalled = rpc(
        &server.sock,
        &req(
            1,
            "mail.admin.recall",
            proj_param(&server, json!({ "stash_id": "wire-recall-stash-1" })),
            leader_caller(&server.proj),
        ),
    )
    .await;
    assert_eq!(recalled["ok"], json!(true), "{recalled}");
    assert_eq!(recalled["result"]["ok"], json!(true), "{recalled}");
    assert_eq!(recalled["result"]["id"], json!(mail_id), "{recalled}");
    assert_eq!(recalled["result"]["role"], json!("supervisor"), "{recalled}");
    assert_eq!(recalled["result"]["deadReason"], json!("recalled"), "{recalled}");
    assert_eq!(recalled["result"]["stashesDeleted"], json!(1), "{recalled}");
    assert_eq!(recalled["result"]["idempotent"], json!(false), "{recalled}");

    let dead = read_wire_letter(&server.proj, "supervisor", "dead", &mail_id);
    assert_eq!(dead["state"], json!("dead"), "{dead}");
    assert_eq!(dead["deadReason"], json!("recalled"), "{dead}");
    let stash_dir = server.proj.join("work/mail/supervisor/.stash");
    assert!(!stash_dir.join("wire-recall-stash-1.md").exists(), "bound stash md deleted");
    assert!(!stash_dir.join("wire-recall-stash-1.json").exists(), "bound stash json deleted");
    assert_eq!(wire_gate_phase(&server, "t-sup").await, json!(""), "manual-clear gate cleared");

    // Repeating by the same stash now reports stash_not_found.
    let again = rpc(
        &server.sock,
        &req(
            2,
            "mail.admin.recall",
            proj_param(&server, json!({ "stash_id": "wire-recall-stash-1" })),
            leader_caller(&server.proj),
        ),
    )
    .await;
    assert_eq!(again["result"]["ok"], json!(false), "{again}");
    assert_eq!(again["result"]["error"], json!("stash_not_found"), "{again}");
    assert_eq!(again["result"]["code"], json!("stash_not_found"), "{again}");
    server.stop().await;
}

#[tokio::test]
async fn recall_stash_without_mail_and_unknown_targets() {
    let server = TestServer::start(true, &[]).await;
    write_wire_stash(
        &server.proj,
        "supervisor",
        "wire-stash-unbound",
        "manual_clear",
        Some("t-sup"),
        None,
    );
    let unbound = rpc(
        &server.sock,
        &req(
            1,
            "mail.admin.recall",
            proj_param(&server, json!({ "stash_id": "wire-stash-unbound" })),
            leader_caller(&server.proj),
        ),
    )
    .await;
    assert_eq!(unbound["ok"], json!(true), "{unbound}");
    assert_eq!(unbound["result"]["ok"], json!(false), "{unbound}");
    assert_eq!(unbound["result"]["error"], json!("stash_without_mail"), "{unbound}");
    assert_eq!(unbound["result"]["code"], json!("stash_without_mail"), "{unbound}");
    assert_eq!(unbound["result"]["role"], json!("supervisor"), "{unbound}");

    let missing_stash = rpc(
        &server.sock,
        &req(
            2,
            "mail.admin.recall",
            json!({ "stash_id": "wire-stash-nope" }),
            leader_caller(&server.proj),
        ),
    )
    .await;
    assert_eq!(missing_stash["result"]["error"], json!("stash_not_found"), "{missing_stash}");
    assert_eq!(missing_stash["result"]["code"], json!("stash_not_found"), "{missing_stash}");

    let missing_id = rpc(
        &server.sock,
        &req(
            3,
            "mail.admin.recall",
            json!({ "id": "1798123456789-999999-nope" }),
            leader_caller(&server.proj),
        ),
    )
    .await;
    assert_eq!(missing_id["result"]["error"], json!("not_found"), "{missing_id}");
    assert_eq!(missing_id["result"]["code"], json!("not_found"), "{missing_id}");
    server.stop().await;
}

#[tokio::test]
async fn recall_by_id_ambiguous_across_registered_projects() {
    let server = TestServer::start(true, &[]).await;
    let mail_id = send_wire_letter(&server, "C9202", "C1517 ambiguous letter").await;

    let proj_b = server._dir.path().join("demo-proj-b");
    std::fs::create_dir_all(proj_b.join("ledger")).expect("proj-b ledger");
    std::fs::write(
        proj_b.join("ledger/roster.md"),
        "# 名册\nmode: M\n\n## 成员\n| 名字 | 职位 | 引擎 | hc终端 | 原生会话id | 运行归属 | 状态 | 备注 |\n|---|---|---|---|---|---|---|---|\n| human | human | — | — | — | — | — | — |\n| leader | leader | claude | t-leader | nid-L1 | local | 在线 | — |\n| supervisor | supervisor | claude | t-sup | nid-S1 | local | 在线 | — |\n| verifier | verifier | codex | t-ver | nid-V1 | local | 在线 | — |\n",
    )
    .expect("proj-b roster");
    let queue_b = proj_b.join("work/mail/supervisor/queue");
    std::fs::create_dir_all(&queue_b).expect("proj-b queue");
    std::fs::write(
        queue_b.join(format!("{mail_id}.json")),
        json!({ "id": mail_id, "from": "leader", "to": "supervisor", "state": "queued" }).to_string(),
    )
    .expect("proj-b letter");
    std::fs::write(
        server._dir.path().join("projects.json"),
        json!({
            "version": 3,
            "projects": [
                { "dir": server.proj.to_string_lossy() },
                { "dir": proj_b.to_string_lossy() }
            ]
        })
        .to_string(),
    )
    .expect("two-project registry");

    let recalled = rpc(
        &server.sock,
        &req(
            1,
            "mail.admin.recall",
            json!({ "id": mail_id }),
            leader_caller(&server.proj),
        ),
    )
    .await;
    assert_eq!(recalled["ok"], json!(true), "{recalled}");
    assert_eq!(recalled["result"]["ok"], json!(false), "{recalled}");
    assert_eq!(recalled["result"]["error"], json!("ambiguous_id"), "{recalled}");
    assert_eq!(recalled["result"]["code"], json!("ambiguous_id"), "{recalled}");
    // Neither copy may be recalled (no first-pick).
    assert_eq!(
        read_wire_letter(&server.proj, "supervisor", "queue", &mail_id)["state"],
        json!("queued")
    );
    assert_eq!(read_wire_letter(&proj_b, "supervisor", "queue", &mail_id)["state"], json!("queued"));
    server.stop().await;
}

#[tokio::test]
async fn recall_keeps_gate_while_other_blockers_remain_then_clears() {
    let server = TestServer::start(true, &[]).await;
    let mail_a = send_wire_letter(&server, "C9203", "C1517 gate blocker A").await;
    let mail_b = send_wire_letter(&server, "C9204", "C1517 gate blocker B").await;
    write_wire_stash(
        &server.proj,
        "supervisor",
        "wire-block-stash",
        "manual_clear",
        Some("t-sup"),
        Some(&mail_b),
    );
    server.gate.set_phase("t-sup", "manual_clear", 0);

    // Recalling A leaves B's manual_clear stash + queued letter: gate stays.
    let recalled_a = rpc(
        &server.sock,
        &req(
            1,
            "mail.admin.recall",
            proj_param(&server, json!({ "id": &mail_a })),
            leader_caller(&server.proj),
        ),
    )
    .await;
    assert_eq!(recalled_a["result"]["ok"], json!(true), "{recalled_a}");
    assert_eq!(wire_gate_phase(&server, "t-sup").await, json!("manual_clear"));

    // With B's stash gone, its queued letter alone still blocks clearing.
    let stash_dir = server.proj.join("work/mail/supervisor/.stash");
    std::fs::remove_file(stash_dir.join("wire-block-stash.md")).expect("remove block stash md");
    std::fs::remove_file(stash_dir.join("wire-block-stash.json")).expect("remove block stash json");
    let mail_c = send_wire_letter(&server, "C9205", "C1517 gate blocker C").await;
    let recalled_c = rpc(
        &server.sock,
        &req(
            2,
            "mail.admin.recall",
            proj_param(&server, json!({ "id": &mail_c })),
            leader_caller(&server.proj),
        ),
    )
    .await;
    assert_eq!(recalled_c["result"]["ok"], json!(true), "{recalled_c}");
    assert_eq!(wire_gate_phase(&server, "t-sup").await, json!("manual_clear"));

    // Recalling the last queued letter finally clears the gate.
    let recalled_b = rpc(
        &server.sock,
        &req(
            3,
            "mail.admin.recall",
            proj_param(&server, json!({ "id": &mail_b })),
            leader_caller(&server.proj),
        ),
    )
    .await;
    assert_eq!(recalled_b["result"]["ok"], json!(true), "{recalled_b}");
    assert_eq!(wire_gate_phase(&server, "t-sup").await, json!(""));
    server.stop().await;
}

#[tokio::test]
async fn c1547_subcli_spawn_and_run_idempotency_both_paths() {
    let dir = tempfile::tempdir().expect("tempdir");
    let fake_hc = dir.path().join("fake-hc.sh");
    let fake_cli = dir.path().join("fake-opencode");
    let rt_dir = dir.path().join("rt");
    std::fs::create_dir_all(&rt_dir).expect("rt dir");
    std::fs::write(&fake_cli, "#!/bin/sh\nexit 0\n").expect("fake cli");
    std::fs::write(
        &fake_hc,
        r##"#!/bin/sh
cmd="$1"; shift
if [ "$cmd" = "run" ]; then
  job=""; cwd=""; prev=""
  for a in "$@"; do
    if [ "$prev" = "--label" ]; then case "$a" in job=*) job="${a#job=}";; esac; fi
    if [ "$prev" = "--cwd" ]; then cwd="$a"; fi
    prev="$a"
  done
  proj="${cwd%/repo}"
  (sleep 0.25; [ -n "$job" ] && [ -n "$proj" ] && d="$proj/work/subcli/jobs/$job" && \
    printf '%s\n' "# done" > "$d/result.md" && \
    sed -i 's/"status": *"[^"]*"/"status": "done"/' "$d/meta.json" 2>/dev/null || true) >/dev/null 2>&1 &
  printf '{"address":"t-sub","name":"t-sub"}\n'
  exit 0
fi
if [ "$cmd" = "get" ]; then printf '{"address":"t-sub","name":"t-sub","state":"exited"}\n'; exit 0; fi
printf '{"ok":true}\n'
"##,
    )
    .expect("fake hc");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&fake_hc, std::fs::Permissions::from_mode(0o755)).unwrap();
        std::fs::set_permissions(&fake_cli, std::fs::Permissions::from_mode(0o755)).unwrap();
    }
    let hc_s = fake_hc.to_string_lossy().into_owned();
    let rt_s = rt_dir.to_string_lossy().into_owned();
    let path_env = format!("{}:{}", dir.path().display(), std::env::var("PATH").unwrap_or_default());
    let server = TestServer::start(
        true,
        &[
            ("CODINGHUB_SUBCLI_BACKEND", "herdr"),
            ("HC_BIN", &hc_s),
            ("XDG_RUNTIME_DIR", &rt_s),
            ("PATH", &path_env),
            ("CODINGHUB_SUBCLI_OPENCODE_BIN", &fake_cli.to_string_lossy()),
        ],
    )
    .await;
    // Add subcli row for supervisor + two read task files (Stage 196 forbids non-solo leader spawn).
    let mut roster = std::fs::read_to_string(server.proj.join("ledger/roster.md")).unwrap();
    roster.push_str("\n## subcli\nmax_running: 6\n\n| 名字 | 父级名字 | 父级终端 | CLI | 模型 | 思考 | 状态 | 备注 |\n|---|---|---|---|---|---|---|---|\n| sub1 | supervisor | t-sup | opencode | fake-model |  | 🟢 |  |\n");
    std::fs::write(server.proj.join("ledger/roster.md"), roster).unwrap();
    std::fs::create_dir_all(server._dir.path().join("config")).unwrap();
    std::fs::copy(
        Path::new(env!("CARGO_MANIFEST_DIR")).join("../../config/subcli-policy.toml"),
        server._dir.path().join("config/subcli-policy.toml"),
    )
    .unwrap();
    std::fs::create_dir_all(server.proj.join("repo")).unwrap();
    let t1 = server.proj.join("t1.md");
    let t2 = server.proj.join("t2.md");
    let tw = server.proj.join("tw.md");
    std::fs::write(&t1, "---\ntitle: t1\nrole: read\n---\nhello 1\n").unwrap();
    std::fs::write(&t2, "---\ntitle: t2\nrole: read\n---\nhello 2\n").unwrap();
    std::fs::write(&tw, "---\ntitle: tw\nrole: write\n---\nhello write\n").unwrap();
    let jobs_count = || {
        std::fs::read_dir(server.proj.join("work/subcli/jobs"))
            .map(|d| d.filter_map(Result::ok).count())
            .unwrap_or(0)
    };
    let sup_caller = json!({
        "cwd": server.proj.to_string_lossy(),
        "hcTerminalId": "t-sup",
        "seat": "supervisor"
    });
    // 0) Stage 196 non-solo leader spawn must be rejected with ROLE_FORBIDDEN / exitCode 4.
    let r_leader = rpc(&server.sock, &json!({
        "v": 1, "id": 100, "method": "subcli.spawn", "idempotencyKey": "k-leader-denied",
        "params": { "projectRoot": server.proj.to_string_lossy(), "taskFile": tw.to_string_lossy() },
        "caller": leader_caller(&server.proj)
    })).await;
    assert_eq!(r_leader["ok"], json!(false), "{r_leader}");
    assert_eq!(r_leader["error"]["code"], json!("ROLE_FORBIDDEN"));
    assert_eq!(r_leader["error"]["exitCode"], json!(4));
    let spawn_req = |id: u32, key: &str, task: &Path| {
        json!({
            "v": 1, "id": id, "method": "subcli.spawn", "idempotencyKey": key,
            "params": { "projectRoot": server.proj.to_string_lossy(), "taskFile": task.to_string_lossy() },
            "caller": sup_caller.clone()
        })
    };
    // 1) Sequential same key -> 1 job, 2nd replayed.
    let r1 = rpc(&server.sock, &spawn_req(1, "k-seq", &t1)).await;
    assert_eq!(r1["ok"], json!(true), "{r1}");
    assert_eq!(r1["result"]["replayed"], json!(false), "{r1}");
    let r2 = rpc(&server.sock, &spawn_req(2, "k-seq", &t1)).await;
    assert_eq!(r2["result"]["replayed"], json!(true), "{r2}");
    assert_eq!(r1["result"]["job"], r2["result"]["job"]);
    assert_eq!(jobs_count(), 1);
    // 2) Auth before cache: verifier with supervisor's cached key must be rejected.
    let ver_req = json!({
        "v": 1, "id": 3, "method": "subcli.spawn", "idempotencyKey": "k-seq",
        "params": { "projectRoot": server.proj.to_string_lossy(), "taskFile": t1.to_string_lossy() },
        "caller": { "cwd": server.proj.to_string_lossy(), "hcTerminalId": "t-ver", "seat": "verifier" }
    });
    let r_ver = rpc(&server.sock, &ver_req).await;
    assert_eq!(r_ver["ok"], json!(false), "{r_ver}");
    assert_eq!(r_ver["error"]["code"], json!("FORBIDDEN_VERIFIER_SUBCLI"));
    // 3) Same key different params -> IDEMPOTENCY_CONFLICT (exitCode 2).
    let r_conf = rpc(&server.sock, &spawn_req(4, "k-seq", &t2)).await;
    assert_eq!(r_conf["ok"], json!(false), "{r_conf}");
    assert_eq!(r_conf["error"]["code"], json!("IDEMPOTENCY_CONFLICT"));
    assert_eq!(r_conf["error"]["exitCode"], json!(2));
    // 4) Cross-path reuse: ops.exec with same key & same params replays native subcli.spawn!
    let ops_same = json!({
        "v": 1, "id": 5, "method": "ops.exec",
        "params": { "op": "subcli", "args": ["spawn", "--task", t1.to_string_lossy()], "projectRoot": server.proj.to_string_lossy(), "idempotencyKey": "k-seq" },
        "caller": sup_caller.clone()
    });
    let r_ops = rpc(&server.sock, &ops_same).await;
    assert_eq!(r_ops["result"]["replayed"], json!(true), "{r_ops}");
    assert!(r_ops["result"]["stdout"].as_str().unwrap_or("").contains(r1["result"]["job"].as_str().unwrap()));
    // 5) Concurrent native subcli.spawn with same key -> only 1 new job.
    let (q6, q7) = (spawn_req(6, "k-conc", &t1), spawn_req(7, "k-conc", &t1));
    let (c1, c2) = tokio::join!(rpc(&server.sock, &q6), rpc(&server.sock, &q7));
    assert_eq!(c1["result"]["job"], c2["result"]["job"], "{c1} vs {c2}");
    assert!(c1["result"]["replayed"] == json!(true) || c2["result"]["replayed"] == json!(true));
    assert_eq!(jobs_count(), 2);
    // 6) Concurrent subcli.run + first caller (ops.exec timeoutMs=50) times out, second still gets result!
    let ops_run_short = json!({
        "v": 1, "id": 8, "method": "ops.exec",
        "params": { "op": "subcli", "args": ["run", "--task", t1.to_string_lossy()], "projectRoot": server.proj.to_string_lossy(), "idempotencyKey": "k-run-to", "timeoutMs": 50 },
        "caller": sup_caller.clone()
    });
    let native_run = json!({
        "v": 1, "id": 9, "method": "subcli.run", "idempotencyKey": "k-run-to",
        "params": { "projectRoot": server.proj.to_string_lossy(), "taskFile": t1.to_string_lossy() },
        "caller": sup_caller.clone()
    });
    let (to_res, ok_res) = tokio::join!(
        rpc(&server.sock, &ops_run_short),
        async {
            tokio::time::sleep(Duration::from_millis(15)).await;
            rpc(&server.sock, &native_run).await
        }
    );
    assert_eq!(to_res["result"]["timedOut"], json!(true), "{to_res}");
    assert_eq!(ok_res["ok"], json!(true), "{ok_res}");
    assert_eq!(ok_res["result"]["status"], json!("done"), "{ok_res}");
    assert_eq!(jobs_count(), 3);
    // 7) C1551: top-level idempotencyKey is NOT merged into non-subcli methods (e.g. mail.send).
    std::fs::create_dir_all(server.proj.join("work/coordination")).unwrap();
    std::fs::write(server.proj.join("work/coordination/C9901-query.md"), "# q1\n").unwrap();
    std::fs::write(server.proj.join("work/coordination/C9902-query.md"), "# q2\n").unwrap();
    let mail_top_req = |id: u32, cid: &str| {
        json!({
            "v": 1, "id": id, "method": "mail.send", "idempotencyKey": "top-only-ignored",
            "params": { "projectRoot": server.proj.to_string_lossy(), "to": "supervisor", "type": "query", "id": cid },
            "caller": leader_caller(&server.proj)
        })
    };
    let (m1, m2) = (rpc(&server.sock, &mail_top_req(10, "C9901")).await, rpc(&server.sock, &mail_top_req(11, "C9902")).await);
    assert_eq!(m1["ok"], json!(true), "{m1}");
    assert_eq!(m2["ok"], json!(true), "{m2}");
    assert_ne!(m1["result"]["mailId"], m2["result"]["mailId"]);
    assert_ne!(m2["result"]["replayed"], json!(true));
    server.stop().await;
}
