use std::collections::HashMap;
use std::path::Path;

use codinghub_webd::core_rpc::{
    extract_close_target_panes, find_active_non_rotating_seats_for_terminals, seat_close_conflict_json,
};
use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::UnixListener;

async fn spawn_fake_core(sock: &Path, active_entries: Value, lock_entries: Value) {
    let listener = UnixListener::bind(sock).unwrap();
    tokio::spawn(async move {
        while let Ok((stream, _)) = listener.accept().await {
            let active_entries = active_entries.clone();
            let lock_entries = lock_entries.clone();
            tokio::spawn(async move {
                let (r, mut w) = stream.into_split();
                let mut lines = BufReader::new(r).lines();
                if let Ok(Some(line)) = lines.next_line().await {
                    let req: Value = serde_json::from_str(&line).unwrap_or(Value::Null);
                    let id = req.get("id").cloned().unwrap_or(json!(1));
                    let method = req.get("method").and_then(Value::as_str).unwrap_or("");
                    let resp = match method {
                        "hc.list" => json!({
                            "v": 1, "id": id, "ok": true,
                            "result": [
                                { "address": "t-active", "terminal_id": "t-active", "name": "leader" },
                                { "address": "t-rotating", "terminal_id": "t-rotating", "name": "supervisor" }
                            ]
                        }),
                        "rotate.active" => json!({
                            "v": 1, "id": id, "ok": true,
                            "result": {
                                "active": active_entries,
                                "locks": lock_entries
                            }
                        }),
                        _ => json!({ "v": 1, "id": id, "ok": true, "result": {} }),
                    };
                    let _ = w.write_all(format!("{resp}\n").as_bytes()).await;
                }
            });
        }
    });
}

#[tokio::test]
async fn i548_close_guard_blocks_active_seat_exempts_rotating_and_formats_conflict() {
    let dir = tempfile::tempdir_in("/tmp").unwrap();
    let proj_dir = dir.path().join("proj");
    std::fs::create_dir_all(proj_dir.join("ledger")).unwrap();
    std::fs::write(
        proj_dir.join("ledger/roster.md"),
        r#"# Roster
| 名字 | 职位 | 引擎 | hc 终端 | 状态 |
|---|---|---|---|---|
| leader | leader | claude | t-active | active |
| supervisor | supervisor | agy | t-rotating | active |
"#,
    ).unwrap();
    let ws_file = dir.path().join("workspaces.json");
    std::fs::write(
        &ws_file,
        json!({ "workspaces": [{ "id": "ws-1", "dir": proj_dir.display().to_string() }] }).to_string(),
    ).unwrap();
    let proj_file = dir.path().join("projects.json");
    std::fs::write(&proj_file, json!({ "projects": [] }).to_string()).unwrap();

    let core_sock = dir.path().join("core.sock");
    spawn_fake_core(
        &core_sock,
        json!([{ "dir": proj_dir.display().to_string(), "role": "supervisor", "hcTerm": "t-rotating", "address": "t-rotating" }]),
        json!([]),
    ).await;

    let mut env = HashMap::new();
    env.insert("CODINGHUB_WORKSPACES_FILE".into(), ws_file.display().to_string());
    env.insert("CODINGHUB_PROJECTS_FILE".into(), proj_file.display().to_string());

    let snap = json!({
        "snapshot": {
            "workspaces": [
                { "workspace_id": "w1", "repo_root": "/repo" },
                { "workspace_id": "w2", "repo_root": "/repo" }
            ],
            "panes": [
                { "pane_id": "t-active", "tab_id": "tab-active", "workspace_id": "w1" },
                { "pane_id": "t-rotating", "tab_id": "tab-rot", "workspace_id": "w1" },
                { "pane_id": "t-plain", "tab_id": "tab-plain", "workspace_id": "w2" }
            ]
        }
    });

    // pane/close on active seat -> blocked with seat name.
    let p_targets = extract_close_target_panes("/api/pane/close", &json!({ "pane_id": "t-active" }), None);
    let p_hits = find_active_non_rotating_seats_for_terminals(&p_targets, &env, &core_sock).await;
    assert_eq!(p_hits.len(), 1);
    let payload = seat_close_conflict_json(&p_hits);
    assert_eq!(payload["error"]["code"], "seat_active_confirm_required");
    assert!(payload["error"]["message"].as_str().unwrap_or("").contains("leader"));
    assert!(payload["seats"].is_array());

    // tab/close on active seat -> blocked.
    let t_targets = extract_close_target_panes("/api/tab/close", &json!({ "tab_id": "tab-active" }), Some(&snap));
    assert_eq!(find_active_non_rotating_seats_for_terminals(&t_targets, &env, &core_sock).await.len(), 1);

    // tab/close and pane/close on rotating seat -> allowed (empty hits).
    let rt_targets = extract_close_target_panes("/api/tab/close", &json!({ "tab_id": "tab-rot" }), Some(&snap));
    assert!(find_active_non_rotating_seats_for_terminals(&rt_targets, &env, &core_sock).await.is_empty());

    // workspace/close on w1 -> blocked; w2 alone -> allowed; w2 with close_group -> blocked (same repo_root as w1).
    let w1_targets = extract_close_target_panes("/api/workspace/close", &json!({ "workspace_id": "w1" }), Some(&snap));
    assert_eq!(find_active_non_rotating_seats_for_terminals(&w1_targets, &env, &core_sock).await.len(), 1);
    let w2_targets = extract_close_target_panes("/api/workspace/close", &json!({ "workspace_id": "w2" }), Some(&snap));
    assert!(find_active_non_rotating_seats_for_terminals(&w2_targets, &env, &core_sock).await.is_empty());
    let w2_grp = extract_close_target_panes("/api/workspace/close", &json!({ "workspace_id": "w2", "close_group": true }), Some(&snap));
    assert_eq!(find_active_non_rotating_seats_for_terminals(&w2_grp, &env, &core_sock).await.len(), 1);

    // Cross-project rotating exemption MUST NOT leak: project B's supervisor is NOT rotating even though project A's supervisor is.
    let proj_b = dir.path().join("proj-b");
    std::fs::create_dir_all(proj_b.join("ledger")).unwrap();
    std::fs::write(
        proj_b.join("ledger/roster.md"),
        "| 名字 | 职位 | 引擎 | hc 终端 | 状态 |\n|---|---|---|---|---|\n| supervisor | supervisor | agy | t-sup-b | active |\n",
    ).unwrap();
    std::fs::write(
        &ws_file,
        json!({ "workspaces": [
            { "id": "ws-1", "dir": proj_dir.display().to_string() },
            { "id": "ws-b", "dir": proj_b.display().to_string() }
        ] }).to_string(),
    ).unwrap();
    let sup_b_targets = extract_close_target_panes("/api/pane/close", &json!({ "pane_id": "t-sup-b" }), None);
    let sup_b_hits = find_active_non_rotating_seats_for_terminals(&sup_b_targets, &env, &core_sock).await;
    assert_eq!(sup_b_hits.len(), 1, "cross-project rotating supervisor must NOT exempt project B supervisor");

    // Mail-delivery PTY lock in `locks` (with empty `active`) MUST NOT exempt an active seat.
    let lock_sock = dir.path().join("core-lock-only.sock");
    spawn_fake_core(
        &lock_sock,
        json!([]),
        json!([{ "hcTerm": "t-active", "address": "t-active", "name": "leader", "reason": "mail_delivering" }]),
    ).await;
    let locked_hits = find_active_non_rotating_seats_for_terminals(&p_targets, &env, &lock_sock).await;
    assert_eq!(locked_hits.len(), 1, "pty lock in rotate.active.locks must NOT exempt seat from 409");
}
