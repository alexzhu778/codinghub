use serde_json::{json, Value};
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::{UnixListener, UnixStream};

fn core_bin() -> PathBuf {
    PathBuf::from(env!("CARGO_BIN_EXE_codinghub-core"))
}

fn repo_root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .and_then(|p| p.parent())
        .expect("repo root")
        .to_path_buf()
}

async fn rpc_call(sock: &std::path::Path, req: &Value) -> Value {
    let mut stream = UnixStream::connect(sock).await.expect("connect core.sock");
    let mut line = serde_json::to_string(req).unwrap();
    line.push('\n');
    stream.write_all(line.as_bytes()).await.unwrap();
    stream.flush().await.unwrap();

    let mut reader = BufReader::new(stream);
    let mut resp_line = String::new();
    tokio::time::timeout(Duration::from_secs(5), reader.read_line(&mut resp_line))
        .await
        .expect("rpc timeout")
        .expect("read rpc response");
    serde_json::from_str(resp_line.trim()).expect("valid json response")
}

async fn spawn_mock_herdr(
    sock_path: PathBuf,
    fail_list: Arc<AtomicBool>,
) -> tokio::task::JoinHandle<()> {
    let listener = UnixListener::bind(&sock_path).expect("bind mock herdr sock");
    tokio::spawn(async move {
        loop {
            let Ok((stream, _)) = listener.accept().await else {
                break;
            };
            let fail_flag = Arc::clone(&fail_list);
            tokio::spawn(async move {
                let (reader, mut writer) = stream.into_split();
                let mut lines = BufReader::new(reader).lines();
                while let Ok(Some(line)) = lines.next_line().await {
                    let trimmed = line.trim();
                    if trimmed.is_empty() {
                        continue;
                    }
                    let Ok(req) = serde_json::from_str::<Value>(trimmed) else {
                        continue;
                    };
                    let id = req.get("id").cloned().unwrap_or(json!(1));
                    let method = req.get("method").and_then(|v| v.as_str()).unwrap_or("");
                    match method {
                        "terminal.list" => {
                            let resp = if fail_flag.load(Ordering::Relaxed) {
                                json!({
                                    "id": id,
                                    "error": { "code": "HERDR_DOWN", "message": "injected failure" }
                                })
                            } else {
                                json!({
                                    "id": id,
                                    "result": {
                                        "terminals": [
                                            {
                                                "address": "t-leader",
                                                "name": "leader",
                                                "state": "live",
                                                "pid": std::process::id(),
                                                "status": { "state": "idle", "app": "claude" },
                                                "labels": {
                                                    "codinghub.seat": "leader",
                                                    "codinghub.engine": "claude"
                                                }
                                            }
                                        ]
                                    }
                                })
                            };
                            let mut s = serde_json::to_string(&resp).unwrap();
                            s.push('\n');
                            let _ = writer.write_all(s.as_bytes()).await;
                        }
                        "terminal.get" => {
                            let resp = json!({
                                "id": id,
                                "result": {
                                    "address": "t-leader",
                                    "name": "leader",
                                    "state": "live",
                                    "pid": std::process::id(),
                                    "status": { "state": "idle", "app": "claude" },
                                    "labels": {
                                        "codinghub.seat": "leader",
                                        "codinghub.engine": "claude"
                                    }
                                }
                            });
                            let mut s = serde_json::to_string(&resp).unwrap();
                            s.push('\n');
                            let _ = writer.write_all(s.as_bytes()).await;
                        }
                        "events.subscribe" => {
                            let resp = json!({ "id": id, "result": { "subscribed": true } });
                            let mut s = serde_json::to_string(&resp).unwrap();
                            s.push('\n');
                            let _ = writer.write_all(s.as_bytes()).await;
                            // Hold stream open until client disconnects.
                            tokio::time::sleep(Duration::from_secs(30)).await;
                            break;
                        }
                        _ => {
                            let resp = json!({
                                "id": id,
                                "error": { "code": "UNKNOWN_METHOD", "message": method }
                            });
                            let mut s = serde_json::to_string(&resp).unwrap();
                            s.push('\n');
                            let _ = writer.write_all(s.as_bytes()).await;
                        }
                    }
                }
            });
        }
    })
}

#[test]
fn test_mode_unset_socket_fails_fast() {
    let out = Command::new(core_bin())
        .env("CODINGHUB_TEST", "1")
        .env_remove("CODINGHUB_CORE_SOCK")
        .output()
        .expect("spawn codinghub-core");
    assert_eq!(out.status.code(), Some(3));
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("E_CORE_SOCK_TEST_UNSET"),
        "expected E_CORE_SOCK_TEST_UNSET in stderr, got: {stderr}"
    );
}

#[test]
fn standalone_subcommands_claude_statusline_and_engines_mail_inject() {
    let dir = tempfile::tempdir().unwrap();
    let home = dir.path().join("home");
    std::fs::create_dir_all(&home).unwrap();
    let hook = dir.path().join("hook.sh");
    std::fs::write(&hook, "#!/bin/sh\necho ok\n").unwrap();

    // 1st install -> changed: true, alreadyInstalled: false
    let install1 = Command::new(core_bin())
        .args([
            "claude-statusline",
            "install",
            "--json",
            "--home",
            home.to_str().unwrap(),
            "--hook",
            hook.to_str().unwrap(),
        ])
        .output()
        .expect("run claude-statusline install 1");
    assert!(install1.status.success(), "stderr: {}", String::from_utf8_lossy(&install1.stderr));
    let j1: Value = serde_json::from_slice(&install1.stdout).unwrap();
    assert_eq!(j1["ok"], json!(true));
    assert_eq!(j1["changed"], json!(true));
    assert_eq!(j1["alreadyInstalled"], json!(false));

    // 2nd install -> idempotent: changed: false, alreadyInstalled: true
    let install2 = Command::new(core_bin())
        .args([
            "claude-statusline",
            "install",
            "--json",
            "--home",
            home.to_str().unwrap(),
            "--hook",
            hook.to_str().unwrap(),
        ])
        .output()
        .expect("run claude-statusline install 2");
    assert!(install2.status.success());
    let j2: Value = serde_json::from_slice(&install2.stdout).unwrap();
    assert_eq!(j2["changed"], json!(false));
    assert_eq!(j2["alreadyInstalled"], json!(true));

    // uninstall -> ok: true, installed: false
    let uninst = Command::new(core_bin())
        .args([
            "claude-statusline",
            "uninstall",
            "--json",
            "--home",
            home.to_str().unwrap(),
            "--hook",
            hook.to_str().unwrap(),
        ])
        .output()
        .expect("run claude-statusline uninstall");
    assert!(uninst.status.success());
    let ju: Value = serde_json::from_slice(&uninst.stdout).unwrap();
    assert_eq!(ju["installed"], json!(false));

    // engines-mail-inject
    let inject = Command::new(core_bin())
        .env("CODINGHUB_REPO_ROOT", repo_root())
        .args([
            "engines-mail-inject",
            "claude",
            "panel",
            "--seat",
            "leader",
        ])
        .output()
        .expect("run engines-mail-inject");
    assert!(inject.status.success(), "stderr: {}", String::from_utf8_lossy(&inject.stderr));
    let jp: Value = serde_json::from_slice(&inject.stdout).unwrap();
    assert_eq!(jp["engine"], json!("claude"));
    assert!(jp.get("argv").and_then(|v| v.as_array()).is_some());
    assert_eq!(jp["launchPath"], json!("panel"));
}

#[tokio::test]
async fn real_daemon_uds_e2e_rpc_and_fault_injection() {
    let dir = tempfile::tempdir().unwrap();
    let core_sock = dir.path().join("core.sock");
    let herdr_sock = dir.path().join("herdr.sock");
    let proj_dir = dir.path().join("demo-proj");
    std::fs::create_dir_all(proj_dir.join("ledger")).unwrap();
    std::fs::create_dir_all(proj_dir.join("work/runtime")).unwrap();
    std::fs::write(
        proj_dir.join("ledger/roster.md"),
        "# 名册\nmode: M\n\n## 成员\n| 名字 | 职位 | 引擎 | hc终端 | 原生会话id | 运行归属 | 状态 | 备注 |\n|---|---|---|---|---|---|---|---|\n| human | human | — | — | — | — | — | — |\n| leader | leader | claude | t-leader | nid-L1 | local | 在线 | — |\n| verifier | verifier | codex | t-ver | nid-V1 | local | 在线 | — |\n",
    )
    .unwrap();
    std::fs::write(
        proj_dir.join("ledger/decisions.md"),
        "# Decisions\n\n| 编号 | 标题 |\n|---|---|\n| D-133 | Decision Badge |\n| D-136 | Core Service |\n",
    )
    .unwrap();
    std::fs::write(
        proj_dir.join("work/runtime/seat-runtime.json"),
        r#"{"members":{"leader":{"model":"opus","effort":"high","readAt":"2026-12-23","nativeId":"nid-L1"},"verifier":{"model":"gpt","nativeId":"stale"}}}"#,
    )
    .unwrap();
    let projects_file = dir.path().join("projects.json");
    std::fs::write(
        &projects_file,
        serde_json::to_string(&json!({
            "version": 2,
            "projects": [{ "dir": proj_dir.to_string_lossy() }]
        }))
        .unwrap(),
    )
    .unwrap();

    let fail_herdr = Arc::new(AtomicBool::new(false));
    let mock_handle = spawn_mock_herdr(herdr_sock.clone(), Arc::clone(&fail_herdr)).await;

    let empty_proc = dir.path().join("empty-proc");
    std::fs::create_dir_all(&empty_proc).unwrap();
    let mut daemon = Command::new(core_bin())
        .env("CODINGHUB_TEST", "1")
        .env("CODINGHUB_CORE_SOCK", &core_sock)
        .env("HC_SOCKET", &herdr_sock)
        .env("CODINGHUB_PROJECTS_FILE", &projects_file)
        .env("CODINGHUB_SUBCLI_PROC_ROOT", &empty_proc)
        .env("CODINGHUB_REPO_ROOT", repo_root())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn codinghub-core daemon");

    // Wait for daemon socket to become connectable
    let mut ready = false;
    for _ in 0..50 {
        if UnixStream::connect(&core_sock).await.is_ok() {
            ready = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    assert!(ready, "codinghub-core daemon did not start within 5s");

    // 1) core.health: assert exact method list (all 21 baseline + exact 5 Stage 185 mail methods)
    let health = rpc_call(&core_sock, &json!({"v":1,"id":1,"method":"core.health","params":{}})).await;
    assert_eq!(health["ok"], json!(true));
    let mut got_methods: Vec<String> = health["result"]["methods"]
        .as_array()
        .unwrap()
        .iter()
        .map(|v| v.as_str().unwrap().to_string())
        .collect();
    let mut want_methods: Vec<String> = codinghub_rpc_types::CORE_RPC_METHODS
        .iter()
        .map(|s| (*s).to_string())
        .collect();
    got_methods.sort();
    want_methods.sort();
    assert_eq!(got_methods, want_methods, "core.health methods must match codinghub_rpc_types::CORE_RPC_METHODS exactly (69/69)");
    assert_eq!(health["result"]["herdr"].as_object().unwrap().len(), 5);

    // 2) hc.list (fresh: true succeeds, then fails when herdr faults)
    let list_ok = rpc_call(&core_sock, &json!({"v":1,"id":2,"method":"hc.list","params":{"fresh":true}})).await;
    assert_eq!(list_ok["ok"], json!(true));
    assert_eq!(list_ok["result"]["fromCache"], json!(false));
    assert_eq!(list_ok["result"]["terminals"][0]["address"], json!("t-leader"));

    fail_herdr.store(true, Ordering::Relaxed);
    let list_err = rpc_call(&core_sock, &json!({"v":1,"id":3,"method":"hc.list","params":{"fresh":true}})).await;
    assert_eq!(list_err["ok"], json!(false));
    assert_eq!(list_err["error"]["code"], json!("CORE_UNAVAILABLE"));
    fail_herdr.store(false, Ordering::Relaxed);

    // 3) project.resolve (explicit + hcTerm alias + unresolved PROJECT_NOT_FOUND)
    let resolved = rpc_call(
        &core_sock,
        &json!({
            "v": 1,
            "id": 4,
            "method": "project.resolve",
            "params": { "projectRoot": proj_dir.to_string_lossy() },
            "caller": { "hcTerm": "t-ver" }
        }),
    )
    .await;
    assert_eq!(resolved["ok"], json!(true));
    assert_eq!(resolved["result"]["via"], json!("explicit"));
    assert_eq!(resolved["result"]["caller"]["name"], json!("verifier"));
    assert_eq!(resolved["result"]["caller"]["position"], json!("verifier"));
    assert_eq!(resolved["result"]["caller"]["inHc"], json!(true));

    let unresolved = rpc_call(&core_sock, &json!({"v":1,"id":5,"method":"project.resolve","params":{}})).await;
    assert_eq!(unresolved["ok"], json!(false));
    assert_eq!(unresolved["error"]["code"], json!("PROJECT_NOT_FOUND"));
    assert_eq!(unresolved["error"]["exitCode"], json!(3));

    // 4) who.list
    let who = rpc_call(
        &core_sock,
        &json!({"v":1,"id":6,"method":"who.list","params":{"projectRoot":proj_dir.to_string_lossy()}}),
    )
    .await;
    assert_eq!(who["ok"], json!(true));
    assert_eq!(who["result"]["via"], json!("explicit"));
    let members = who["result"]["members"].as_array().unwrap();
    let leader_m = members.iter().find(|m| m["name"] == "leader").unwrap();
    assert_eq!(leader_m["runtime"]["model"], json!("opus"));
    let verifier_m = members.iter().find(|m| m["name"] == "verifier").unwrap();
    assert!(verifier_m["runtime"].is_null());

    // 5) ledger.read (latest + mutual exclusion + NO_MATCH)
    let lr_latest = rpc_call(
        &core_sock,
        &json!({"v":1,"id":7,"method":"ledger.read","params":{"projectRoot":proj_dir.to_string_lossy(),"category":"decisions","latest":1}}),
    )
    .await;
    assert_eq!(lr_latest["ok"], json!(true));
    assert!(lr_latest["result"]["output"].as_str().unwrap().contains("D-136"));

    let lr_conflict = rpc_call(
        &core_sock,
        &json!({"v":1,"id":8,"method":"ledger.read","params":{"projectRoot":proj_dir.to_string_lossy(),"category":"decisions","selector":"D-133","latest":1}}),
    )
    .await;
    assert_eq!(lr_conflict["ok"], json!(false));
    assert_eq!(lr_conflict["error"]["code"], json!("INVALID_PARAMS"));
    assert_eq!(lr_conflict["error"]["exitCode"], json!(2));

    // 6) Protocol faults: v != 1, UNKNOWN_METHOD, >1 MiB line
    let bad_v = rpc_call(&core_sock, &json!({"v":99,"id":9,"method":"core.health","params":{}})).await;
    assert_eq!(bad_v["error"]["code"], json!("PROTOCOL_UNSUPPORTED"));
    assert_eq!(bad_v["error"]["exitCode"], json!(3));

    let bad_m = rpc_call(&core_sock, &json!({"v":1,"id":10,"method":"nope.method","params":{}})).await;
    assert_eq!(bad_m["error"]["code"], json!("UNKNOWN_METHOD"));
    assert_eq!(bad_m["error"]["exitCode"], json!(2));

    {
        let mut s = UnixStream::connect(&core_sock).await.unwrap();
        let big = format!("{{\"v\":1,\"id\":11,\"method\":\"core.health\",\"params\":{{\"pad\":\"{}\"}}}}\n", "a".repeat(1024 * 1024 + 128));
        let _ = s.write_all(big.as_bytes()).await;
        let mut r = BufReader::new(s);
        let mut out = String::new();
        r.read_line(&mut out).await.unwrap();
        let j: Value = serde_json::from_str(out.trim()).unwrap();
        assert_eq!(j["error"]["code"], json!("INVALID_PARAMS"));
    }

    // 7) seat.events.subscribe: 64 active + 65th TOO_MANY_SUBSCRIBERS
    let mut subs = Vec::with_capacity(64);
    for i in 0..64 {
        let mut s = UnixStream::connect(&core_sock).await.unwrap();
        s.write_all(
            format!("{{\"v\":1,\"id\":{},\"method\":\"seat.events.subscribe\",\"params\":{{}}}}\n", 100 + i)
                .as_bytes(),
        )
        .await
        .unwrap();
        let mut r = BufReader::new(s);
        let mut line = String::new();
        r.read_line(&mut line).await.unwrap();
        let j: Value = serde_json::from_str(line.trim()).unwrap();
        assert_eq!(j["ok"], json!(true));
        if i == 0 {
            assert!(j["result"].get("subscribed").is_none());
            assert!(j["result"].get("seats").is_some());
        }
        subs.push(r);
    }
    let sub65 = rpc_call(&core_sock, &json!({"v":1,"id":200,"method":"seat.events.subscribe","params":{}})).await;
    assert_eq!(sub65["ok"], json!(false));
    assert_eq!(sub65["error"]["code"], json!("TOO_MANY_SUBSCRIBERS"));
    assert_eq!(sub65["error"]["exitCode"], json!(3));
    drop(subs);

    // 8) SIGTERM clean shutdown & socket unlink
    unsafe {
        libc::kill(daemon.id() as libc::pid_t, libc::SIGTERM);
    }
    let mut exited = false;
    for _ in 0..50 {
        if let Some(status) = daemon.try_wait().unwrap() {
            assert!(status.success(), "daemon should exit cleanly on SIGTERM: {status}");
            exited = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    assert!(exited, "daemon did not exit within 5s after SIGTERM");
    assert!(!core_sock.exists(), "core.sock must be unlinked on SIGTERM");

    mock_handle.abort();
}
