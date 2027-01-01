//! C1496 (`P2-C1` / `P2-C2`): Core-side session-disruption coverage.
//!
//! - `P2-C1` (`S2-104`, `S2-108`, `S2-109`, `S2-112`):
//!   Incremental herdr event chain (`created` / `status` / `labels` / `foreground`),
//!   same-name live-vs-dead selection, reconnect seq reset (events not dropped),
//!   and plain-shell foreground fallback (clearing stale engine/status so shells
//!   are never mistaken for live agent sessions).
//! - `P2-C2` (`S2-206`, `S2-155`):
//!   `SeatStateManager::subscribe` transitions (`working -> done -> idle`) with
//!   monotonic `seq`, `projectRoot` isolation, secret redaction, `pi` degraded
//!   error status preservation, plus `who::build_who_list` cross-engine model &
//!   live-terminal projection (including offline retention and nativeId scoping).

use codinghub_core::herdr_adapter::{
    HerdrAdapter, find_terminal_by_id, normalize_terminal, status_state_of,
};
use codinghub_core::seat_state::{SeatStateManager, SeatStateRecord, redact_secrets};
use codinghub_core::who::build_who_list;
use serde_json::{Value, json};
use std::collections::BTreeMap;
use std::fs;
use std::path::PathBuf;
use std::sync::Arc;
use tempfile::tempdir;
use tokio::time::{Duration, timeout};

fn sample_record(
    project_root: &str,
    seat: &str,
    terminal: &str,
    engine: &str,
    native_id: Option<&str>,
    state: &str,
) -> SeatStateRecord {
    SeatStateRecord {
        project_root: Some(project_root.to_string()),
        seat: Some(seat.to_string()),
        position: Some(seat.to_string()),
        terminal: Some(terminal.to_string()),
        terminal_name: Some(seat.to_string()),
        engine: Some(engine.to_string()),
        native_id: native_id.map(ToString::to_string),
        terminal_live: true,
        state: state.to_string(),
        reasons: vec![],
        foreground_busy: state == "working",
        mail_deliverable: state == "idle",
        blocked_reason: None,
        error_detail: None,
        unknown_reason: None,
        herdr_raw_state: Some(state.to_string()),
        herdr_record_ids: vec![],
        watch_armed: state == "idle",
        running_subclis: 0,
        running_native_subagents: 0,
        running_bg_commands: 0,
        unattributed_pids: vec![],
        state_since_ms: 1_000,
        last_stopped_at_ms: None,
        updated_at_ms: 1_000,
        probe_tier: "fast".to_string(),
        needs_decision: false,
        decision_count: 0,
        decision_question: None,
        has_transcript_evidence: true,
    }
}

#[tokio::test]
async fn p2_c1_herdr_incremental_events_seq_reset_and_shell_filter() {
    let herdr = HerdrAdapter::new(PathBuf::from("/tmp/ch185-c1496-no-herdr.sock"));
    let mut notices = herdr.subscribe_events();

    // S2-104: snapshot holds both a dead terminal and a live terminal sharing the same name;
    // lookup must prefer the live record.
    herdr
        .apply_snapshot(&json!({
            "seq": 10,
            "terminals": [
                {
                    "address": "t-dead",
                    "name": "leader",
                    "state": "exited",
                    "agent": "claude",
                    "status": { "state": "idle" }
                },
                {
                    "address": "t-live",
                    "name": "leader",
                    "state": "live",
                    "agent": "claude",
                    "status": { "state": "working" }
                }
            ]
        }))
        .await;
    let snap = herdr.list_snapshot().await;
    let chosen = find_terminal_by_id(&snap, "leader").expect("should resolve leader");
    assert_eq!(chosen.address.as_deref(), Some("t-live"));
    assert_eq!(chosen.state.as_deref(), Some("live"));

    // S2-104: stale seq <= 10 is ignored.
    assert_eq!(
        herdr
            .apply_event(&json!({
                "seq": 10,
                "type": "status",
                "terminal": "t-live",
                "data": { "status": { "state": "blocked" } }
            }))
            .await,
        None,
        "stale seq must be ignored"
    );
    let unchanged = herdr.get_snapshot("t-live").await.unwrap();
    assert_eq!(status_state_of(&unchanged).as_deref(), Some("working"));

    // S2-104: reconnect snapshot resets seq back to 1; subsequent seq=2 event MUST apply.
    herdr
        .apply_snapshot(&json!({
            "seq": 1,
            "terminals": [
                {
                    "address": "t-live",
                    "name": "leader",
                    "state": "live",
                    "agent": "claude",
                    "status": { "state": "working" }
                }
            ]
        }))
        .await;
    assert_eq!(
        herdr
            .apply_event(&json!({
                "seq": 2,
                "type": "status",
                "terminal": "t-live",
                "data": { "status": { "state": "idle" } }
            }))
            .await
            .as_deref(),
        Some("t-live"),
        "post-reconnect seq=2 event must NOT be dropped after seq reset"
    );
    let after_reset = herdr.get_snapshot("t-live").await.unwrap();
    assert_eq!(status_state_of(&after_reset).as_deref(), Some("idle"));

    // S2-108: incremental event chain (`created` -> `status` -> `labels` -> `foreground`)
    // immediately surfaces a new live agent session.
    assert_eq!(
        herdr
            .apply_event(&json!({
                "seq": 3,
                "type": "created",
                "data": {
                    "address": "t-sup",
                    "name": "supervisor",
                    "state": "live",
                    "pid": 4242
                }
            }))
            .await
            .as_deref(),
        Some("t-sup")
    );
    let _ = herdr
        .apply_event(&json!({
            "seq": 4,
            "type": "status",
            "terminal": "t-sup",
            "data": { "status": { "state": "working", "app": "codex" } }
        }))
        .await;
    let _ = herdr
        .apply_event(&json!({
            "seq": 5,
            "type": "labels",
            "terminal": "t-sup",
            "data": { "labels": { "codinghub.role": "supervisor", "codinghub.project": "/tmp/p1" } }
        }))
        .await;
    let _ = herdr
        .apply_event(&json!({
            "seq": 6,
            "type": "foreground",
            "terminal": "t-sup",
            "data": { "foreground": { "name": "codex", "argv": ["codex", "--full-auto"], "pid": 4243 } }
        }))
        .await;

    let sup = herdr.get_snapshot("t-sup").await.expect("new terminal present");
    assert_eq!(sup.state.as_deref(), Some("live"));
    assert_eq!(sup.raw.get("agent").and_then(Value::as_str), Some("codex"));
    assert_eq!(status_state_of(&sup).as_deref(), Some("working"));
    assert_eq!(
        sup.labels.get("codinghub.role").and_then(Value::as_str),
        Some("supervisor")
    );

    // S2-109 & S2-112: foreground-only transition back to an interactive plain shell
    // must downgrade engine to the shell name and clear stale agent status (no fake-live agent).
    assert_eq!(
        herdr
            .apply_event(&json!({
                "seq": 7,
                "type": "foreground",
                "terminal": "t-sup",
                "data": { "foreground": { "name": "bash", "argv": ["-bash"], "pid": 4242 } }
            }))
            .await
            .as_deref(),
        Some("t-sup")
    );
    let shell_term = herdr.get_snapshot("t-sup").await.unwrap();
    assert_eq!(
        shell_term.raw.get("agent").and_then(Value::as_str),
        Some("bash")
    );
    assert_eq!(
        status_state_of(&shell_term),
        None,
        "plain shell must clear stale agent status"
    );

    // Verify `apply_event` stays safe when dropping subscriber / stopping adapter.
    let _ = notices.try_recv();
    drop(notices);
    herdr.stop();
}

#[tokio::test]
async fn p2_c2_seat_state_subscribe_transitions_and_who_model_projection() {
    let herdr = HerdrAdapter::new(PathBuf::from("/tmp/ch185-c1496-no-herdr-2.sock"));
    let manager = SeatStateManager::new(Arc::clone(&herdr));
    let mut rx = manager.subscribe();

    // S2-206: working -> done -> idle sequence produces monotonic seq frames.
    manager
        .upsert_record(
            "t-a1".to_string(),
            sample_record("/tmp/proj-a", "leader", "t-a1", "claude", Some("sess-a1"), "working"),
            "seat.changed",
        )
        .await;
    let f1 = timeout(Duration::from_secs(2), rx.recv()).await.unwrap().unwrap();
    assert_eq!(f1.curr_state, "working");

    manager
        .upsert_record(
            "t-a1".to_string(),
            sample_record("/tmp/proj-a", "leader", "t-a1", "claude", Some("sess-a1"), "done"),
            "seat.changed",
        )
        .await;
    let f2 = timeout(Duration::from_secs(2), rx.recv()).await.unwrap().unwrap();
    assert_eq!(f2.prev_state.as_deref(), Some("working"));
    assert_eq!(f2.curr_state, "done");
    assert!(f2.seq > f1.seq, "seq must strictly increase");

    manager
        .upsert_record(
            "t-a1".to_string(),
            sample_record("/tmp/proj-a", "leader", "t-a1", "claude", Some("sess-a1"), "idle"),
            "seat.changed",
        )
        .await;
    let f3 = timeout(Duration::from_secs(2), rx.recv()).await.unwrap().unwrap();
    assert_eq!(f3.prev_state.as_deref(), Some("done"));
    assert_eq!(f3.curr_state, "idle");
    assert!(f3.seq > f2.seq, "seq must strictly increase");

    // S2-206: second project + degraded pi record; projectRoot filtering isolates strictly.
    let mut pi_rec =
        sample_record("/tmp/proj-b", "supervisor", "t-b1", "pi", Some("sess-b1"), "error");
    pi_rec.error_detail = Some(redact_secrets(
        "Authorization: Bearer sk-secret-token-1234567890",
    ));
    pi_rec.probe_tier = "degraded".to_string();
    manager
        .upsert_record("t-b1".to_string(), pi_rec, "seat.changed")
        .await;
    let f4 = timeout(Duration::from_secs(2), rx.recv()).await.unwrap().unwrap();
    assert_eq!(f4.record.probe_tier, "degraded");
    assert!(
        !f4.record
            .error_detail
            .as_deref()
            .unwrap_or("")
            .contains("sk-secret-token-1234567890"),
        "secret must be redacted from seat error_detail"
    );

    let proj_a_list = manager.list_states(Some("/tmp/proj-a")).await;
    let proj_a_seats = proj_a_list["seats"].as_array().unwrap();
    assert_eq!(proj_a_seats.len(), 1);
    assert_eq!(proj_a_seats[0]["terminal"], json!("t-a1"));

    let proj_b_list = manager.list_states(Some("/tmp/proj-b")).await;
    let proj_b_seats = proj_b_list["seats"].as_array().unwrap();
    assert_eq!(proj_b_seats.len(), 1);
    assert_eq!(proj_b_seats[0]["terminal"], json!("t-b1"));
    assert_eq!(proj_b_seats[0]["probeTier"], json!("degraded"));

    // S2-155: cross-engine `who::build_who_list` projects live terminals across
    // claude/pi/codex, preserves runtime model snapshots for matching nativeId,
    // and drops stale runtime snapshots when nativeId changes.
    let tmp = tempdir().unwrap();
    let proj = tmp.path();
    let empty_proc = tmp.path().join("empty-proc");
    fs::create_dir_all(proj.join("ledger")).unwrap();
    fs::create_dir_all(proj.join("work/runtime")).unwrap();
    fs::create_dir_all(&empty_proc).unwrap();
    fs::write(
        proj.join("ledger/roster.md"),
        [
            "# roster",
            "模式：M",
            "full_access: true",
            "verifier_mode: leader",
            "",
            "| 名字 | 职位 | 引擎 | hc 终端 | 原生会话 id |",
            "|---|---|---|---|---|",
            "| leader | leader | claude | t-a1 | sess-a1 |",
            "| supervisor | supervisor | pi | t-b1 | sess-b1 |",
            "| architect | architect | codex | t-off | sess-c-new |",
            "",
        ]
        .join("\n"),
    )
    .unwrap();
    fs::write(
        proj.join("work/runtime/seat-runtime.json"),
        serde_json::to_string_pretty(&json!({
            "version": 1,
            "seats": {
                "leader": { "nativeId": "sess-a1", "model": "claude-opus-4-6", "updatedAt": 1700000000000i64 },
                "supervisor": { "nativeId": "sess-b1", "model": "pi-pro", "updatedAt": 1700000000100i64 },
                "architect": { "nativeId": "sess-c-old", "model": "gpt-5-old", "updatedAt": 1700000000200i64 }
            }
        }))
        .unwrap(),
    )
    .unwrap();

    let live_terms = vec![
        normalize_terminal(&json!({
            "address": "t-a1",
            "name": "leader",
            "state": "live",
            "agent": "claude",
            "status": { "state": "idle" }
        })),
        normalize_terminal(&json!({
            "address": "t-b1",
            "name": "supervisor",
            "state": "live",
            "agent": "pi",
            "status": { "state": "working" }
        })),
        normalize_terminal(&json!({
            "address": "t-off",
            "name": "codex-old",
            "state": "exited",
            "agent": "codex",
            "status": { "state": "idle" }
        })),
    ];
    let catalog = BTreeMap::new();
    let who = build_who_list(proj, "herdr", &live_terms, &empty_proc, &catalog, None)
        .expect("build_who_list ok");
    let leader_view = who.members.iter().find(|m| m.role == "leader").unwrap();
    let sup_view = who.members.iter().find(|m| m.role == "supervisor").unwrap();
    let arch_view = who.members.iter().find(|m| m.role == "architect").unwrap();
    assert_eq!(
        leader_view.runtime.as_ref().and_then(|v| v.get("model")).and_then(Value::as_str),
        Some("claude-opus-4-6"),
        "matching nativeId keeps cached model"
    );
    assert_eq!(
        sup_view.runtime.as_ref().and_then(|v| v.get("model")).and_then(Value::as_str),
        Some("pi-pro"),
        "matching pi nativeId keeps cached model"
    );
    assert!(
        arch_view.runtime.is_none(),
        "changed nativeId (sess-c-old -> sess-c-new) must invalidate stale cached model"
    );
    assert!(who.live_by_term.contains_key("t-a1"));
    assert!(who.live_by_term.contains_key("t-b1"));
    let t_off = who.live_by_term.get("t-off").expect("exited terminal stays visible as offline");
    assert_eq!(t_off["effectiveState"], json!("offline"));
    assert_eq!(t_off["state"], json!("exited"));

    // Clean shutdown: dropping manager/herdr leaves no hanging receiver tasks.
    drop(rx);
    herdr.stop();
}


#[test]
fn s214_i658_blocked_reason_extracts_status_msg_sanitizes_and_falls_back() {
    use codinghub_core::seat_state::proc_scan::ProcSnapshot;
    use codinghub_core::seat_state::{MemberMatch, evaluate_terminal_state};
    use std::collections::HashMap;

    let tmp = tempdir().unwrap();
    let proc_snap = ProcSnapshot::default();
    let env = HashMap::new();
    let catalog = BTreeMap::new();
    let rm = codinghub_core::registry::RosterMember {
        role: "sup".into(),
        name: "sup".into(),
        position: "supervisor".into(),
        engine: Some("agy".into()),
        hc_term: Some("t-agy-1".into()),
        native_id: Some("sess-1".into()),
        home: None,
        space: None,
        runtime: "local".into(),
        status: Some("在岗".into()),
        note: String::new(),
    };
    let mm = MemberMatch::Matched(rm);

    // 1) status.msg with newline + secret -> single-line, redacted, preserves "Trust this folder?"
    let t1 = normalize_terminal(&json!({
        "address": "t-agy-1",
        "name": "sup",
        "state": "live",
        "agent": "agy",
        "status": { "state": "blocked", "msg": "Trust this folder?\nPress Enter sk-1234567890abcdefghijklmno" }
    }));
    let (rec1, _) = evaluate_terminal_state(&t1, Some("/p"), &mm, &[], tmp.path(), &proc_snap, tmp.path(), &env, &catalog, None, None, None, 10_000);
    assert_eq!(rec1.state, "blocked");
    let br1 = rec1.blocked_reason.as_deref().unwrap_or("");
    assert!(br1.contains("Trust this folder?"), "expected Trust this folder?, got: {br1}");
    assert!(!br1.contains('\n'), "newline must be collapsed: {br1}");
    assert!(!br1.contains("sk-1234567890"), "secret must be redacted: {br1}");

    // 2) status.message / detail / reason fallback keys
    for (key, val) in [("message", "Approve command?"), ("detail", "Need confirmation"), ("reason", "Dir trust prompt")] {
        let mut st = serde_json::Map::new();
        st.insert("state".into(), json!("blocked"));
        st.insert(key.into(), json!(val));
        let t = normalize_terminal(&json!({ "address": "t-agy-2", "name": "sup", "state": "live", "agent": "agy", "status": Value::Object(st) }));
        let (rec, _) = evaluate_terminal_state(&t, Some("/p"), &mm, &[], tmp.path(), &proc_snap, tmp.path(), &env, &catalog, None, None, None, 10_000);
        assert_eq!(rec.blocked_reason.as_deref(), Some(val), "key={key}");
    }

    // 3) empty / whitespace-only status.msg -> fallback to "herdr_blocked"
    let t_empty = normalize_terminal(&json!({
        "address": "t-agy-3",
        "name": "sup",
        "state": "live",
        "agent": "agy",
        "status": { "state": "blocked", "msg": "  \n\t  " }
    }));
    let (rec_empty, _) = evaluate_terminal_state(&t_empty, Some("/p"), &mm, &[], tmp.path(), &proc_snap, tmp.path(), &env, &catalog, None, None, None, 10_000);
    assert_eq!(rec_empty.blocked_reason.as_deref(), Some("herdr_blocked"));
}

#[test]
fn s214_i667_find_transcript_path_rejects_question_mark() {
    use codinghub_core::seat_state::inspectors::find_transcript_path;
    let tmp = tempdir().unwrap();
    let proj = tmp.path().join("projects").join("p1");
    fs::create_dir_all(&proj).unwrap();
    fs::write(proj.join("?.jsonl"), "{}").unwrap();
    fs::write(proj.join("real-sid.jsonl"), "{}").unwrap();
    assert_eq!(find_transcript_path("claude", "?", tmp.path(), &[]), None);
    assert!(find_transcript_path("claude", "real-sid", tmp.path(), &[]).is_some());
}
