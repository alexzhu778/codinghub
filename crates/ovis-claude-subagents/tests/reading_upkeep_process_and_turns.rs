mod common;

use std::collections::HashMap;
use std::fs;
use std::os::unix::fs::MetadataExt;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicI64, AtomicU32, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use common::{
    SESSION_ID, TempSession, append_str, at, at_ms, ids, json_line, lock_test, make_pane,
    now_const, set_mtime_ms, status_str,
};
use indexmap::IndexMap;
use ovis_claude_subagents::{
    ClaudeSubagentDeps, ClaudeSubagentStatus, EnsureStep, HerdrPane, PlainStat, ResolvedSession,
    TaskStatus, claude_subagent_state, claude_subagents, line_notifications, now_ms, read_lines,
    remember, subagent_details, task_notification,
};
use serde_json::{Value, json};

fn assistant_line(id: &str, pad: &str) -> String {
    json_line(&json!({
        "type": "assistant",
        "timestamp": at(1),
        "message": { "id": id, "model": "claude-opus-5", "content": [], "pad": pad }
    }))
}

fn agent_with_shape(
    s: &TempSession,
    id: &str,
    shape: &str,
    tool_use_id: Option<&str>,
    steps: &[(i64, u64)],
) -> PathBuf {
    let mut meta = serde_json::Map::new();
    meta.insert("agentType".into(), json!("reviewer"));
    meta.insert("description".into(), json!(format!("task {id}")));
    if let Some(tid) = tool_use_id {
        meta.insert("toolUseId".into(), json!(tid));
    }
    meta.insert("spawnDepth".into(), json!(1));
    meta.insert("requestShape".into(), json!(shape));
    fs::write(
        s.dir.join(format!("agent-{id}.meta.json")),
        serde_json::to_string(&Value::Object(meta)).unwrap(),
    )
    .unwrap();
    let file = s.dir.join(format!("agent-{id}.jsonl"));
    fs::write(&file, "").unwrap();
    for &(minute, output) in steps {
        s.work(id, minute, output, 1);
    }
    file
}

// =========================================================================
// claudeSubagents reading (lines 2157-2245)
// =========================================================================

// Original: "keeps a failed open or read unfinished instead of reporting the end of the file"
#[test]
fn reading_keeps_failed_open_or_read_unfinished() {
    let _g = lock_test();
    let s = TempSession::new();
    let parent_dir = s.path.parent().unwrap();
    for path in [parent_dir.join("missing.jsonl"), parent_dir.to_path_buf()] {
        let exact = fs::symlink_metadata(&path)
            .map(|m| format!("{}:{}", m.dev(), m.ino()))
            .unwrap_or_else(|_| "0:0".to_string());
        let stat = PlainStat {
            size: 10,
            mtime_ms: 0.0,
            exact: exact.clone(),
            id: exact,
        };
        let res = read_lines(
            &path,
            0,
            &stat,
            10,
            |_: &str, _: u64| panic!("no line should be read"),
            false,
        );
        assert_eq!(res.offset, 0);
        assert!(!res.skipping);
        assert!(res.more);
        assert!(res.failed);
    }
}

// Original: "waits for a share of the budget that fits a file's first line, and never jumps to the end of it"
#[test]
fn reading_waits_for_budget_share_for_first_line() {
    let _g = lock_test();
    let s = TempSession::new();
    let big = s.agent_opts("big", None, None, None, Some(&[]));
    let next = s.agent_opts("next", None, None, None, Some(&[]));
    let pad_1000 = "p".repeat(1000);
    let mut big_content = String::with_capacity(7_900 * 1150);
    for n in 0..7_900 {
        big_content.push_str(&assistant_line(&format!("b{n}"), &pad_1000));
    }
    fs::write(&big, big_content).unwrap();
    fs::write(&next, assistant_line("n1", &"q".repeat(400_000))).unwrap();
    set_mtime_ms(&big, now_ms() + 60_000);

    let turns = || {
        claude_subagents(&s.path, true, now_const(), None)
            .into_iter()
            .find(|t| t.id == "next")
            .and_then(|t| t.turns)
    };
    assert_eq!(turns(), None);
    assert_eq!(turns(), Some(1));
    let model = claude_subagents(&s.path, true, now_const(), None)
        .into_iter()
        .find(|t| t.id == "next")
        .and_then(|t| t.model);
    assert_eq!(model.as_deref(), Some("claude-opus-5"));
}

// Original: "skips a line longer than the whole budget, and not what follows it"
#[test]
fn reading_skips_over_budget_line_and_reads_following_lines() {
    let _g = lock_test();
    let s = TempSession::new();
    let file = s.agent_opts("a1", None, None, None, Some(&[]));
    let mut content = assistant_line("m0", &"x".repeat(9 * 1024 * 1024));
    content.push_str(&assistant_line("m1", ""));
    fs::write(&file, content).unwrap();
    let _ = claude_subagents(&s.path, true, now_const(), None);
    assert_eq!(
        claude_subagents(&s.path, true, now_const(), None)[0].turns,
        Some(1)
    );
    s.parent(&json!({
        "type": "user",
        "timestamp": at(2),
        "message": { "role": "user", "content": "i".repeat(9 * 1024 * 1024) }
    }));
    s.notify("a1", 3, None, None, None, None);
    assert_eq!(ids(&s.path, true), vec!["a1:completed"]);
}

// Original: "reads a synchronous agent's answer that quotes the tag, and an entry that holds an answer and a notice"
#[test]
fn reading_sync_agent_answer_quoting_tag_and_mixed_entry() {
    let _g = lock_test();
    let s = TempSession::new();
    for id in ["q", "batch", "bg"] {
        agent_with_shape(
            &s,
            id,
            if id == "bg" {
                "background"
            } else {
                "foreground"
            },
            Some(&format!("toolu_{id}")),
            &[(1, 10), (2, 20)],
        );
    }
    s.parent(&json!({
        "type": "assistant",
        "timestamp": at(1),
        "message": {
            "role": "assistant",
            "content": [
                { "type": "tool_use", "id": "toolu_q", "name": "Agent", "input": { "note": "<task-notification>" } },
                { "type": "tool_use", "id": "toolu_batch", "name": "Agent", "input": { "note": "<task-notification>" } }
            ]
        }
    }));
    let quoted = "<task-notification>\n<task-id>x</task-id>\n<status>completed</status>\n<summary>Agent \"x\" finished</summary>\n</task-notification>";
    s.parent(&json!({
        "type": "user",
        "timestamp": at(4),
        "message": {
            "role": "user",
            "content": [{ "type": "tool_result", "tool_use_id": "toolu_q", "content": format!("it said {quoted}") }]
        }
    }));
    s.parent(&json!({
        "type": "user",
        "timestamp": at(5),
        "message": {
            "role": "user",
            "content": [
                { "type": "tool_result", "tool_use_id": "toolu_batch", "content": "done" },
                { "type": "text", "text": quoted.replace("<task-id>x", "<task-id>bg").replace("\"x\"", "\"task bg\"") }
            ]
        }
    }));
    let mut got = ids(&s.path, true);
    got.sort();
    assert_eq!(got, vec!["batch:completed", "bg:completed", "q:completed"]);
}

// Original: "takes whichever of the answer and the notice is newest, and the acknowledgement of a launch for neither"
#[test]
fn reading_takes_newest_of_answer_and_notice_ignores_launch_ack() {
    let _g = lock_test();
    let s = TempSession::new();
    agent_with_shape(
        &s,
        "sync",
        "foreground",
        Some("toolu_sync"),
        &[(1, 10), (2, 20)],
    );
    agent_with_shape(
        &s,
        "noshape",
        "",
        Some("toolu_noshape"),
        &[(1, 10), (2, 20)],
    );
    s.parent(&json!({
        "type": "assistant",
        "timestamp": at(1),
        "message": {
            "role": "assistant",
            "content": [
                { "type": "tool_use", "id": "toolu_sync", "name": "Agent", "input": {} },
                { "type": "tool_use", "id": "toolu_noshape", "name": "Agent", "input": {} }
            ]
        }
    }));
    s.parent(&json!({
        "type": "user",
        "timestamp": at(1),
        "message": {
            "role": "user",
            "content": [{ "type": "tool_result", "tool_use_id": "toolu_noshape", "content": [{ "type": "text", "text": "Async agent launched successfully.\nagentId: noshape" }] }]
        }
    }));
    s.parent(&json!({
        "type": "user",
        "timestamp": at(3),
        "message": {
            "role": "user",
            "content": [{ "type": "tool_result", "tool_use_id": "toolu_sync", "content": "answer" }]
        }
    }));
    let mut got = ids(&s.path, true);
    got.sort();
    assert_eq!(got, vec!["noshape:running", "sync:completed"]);

    s.work("sync", 6, 5, 1);
    let mut got2 = ids(&s.path, true);
    got2.sort();
    assert_eq!(got2, vec!["noshape:running", "sync:running"]);

    s.notify("sync", 8, None, Some("toolu_resumed"), None, None);
    let sync_task = claude_subagents(&s.path, true, now_const(), None)
        .into_iter()
        .find(|t| t.id == "sync")
        .unwrap();
    assert_eq!(sync_task.status, TaskStatus::Completed);
    assert_eq!(sync_task.ended_at.as_deref(), Some(at(8).as_str()));
}

// Original: "reads an agent last written before the Claude process now in the pane started as lost"
#[test]
fn reading_agent_written_before_process_start_is_lost() {
    let _g = lock_test();
    let s = TempSession::new();
    s.agent_opts("old", None, None, None, Some(&[(1, 1), (7, 1)]));
    s.agent_opts("new", None, None, None, Some(&[(1, 1), (12, 1)]));
    let states = |since: Option<i64>| {
        let mut v: Vec<String> = claude_subagents(&s.path, true, now_const(), since)
            .into_iter()
            .map(|t| format!("{}:{}", t.id, status_str(t.status)))
            .collect();
        v.sort();
        v
    };
    assert_eq!(states(None), vec!["new:running", "old:running"]);
    assert_eq!(states(Some(at_ms(10))), vec!["new:running", "old:lost"]);
    let old_task = claude_subagents(&s.path, true, now_const(), Some(at_ms(10)))
        .into_iter()
        .find(|t| t.id == "old")
        .unwrap();
    assert_eq!(old_task.ended_at.as_deref(), Some(at(7).as_str()));
}

// Original: "never turns an id from a transcript into a path outside the folder"
#[test]
fn reading_never_turns_transcript_id_into_path_outside_folder() {
    let _g = lock_test();
    let s = TempSession::new();
    fs::write(
        s.path.parent().unwrap().join("secret.meta.json"),
        serde_json::to_string(&json!({ "description": "secret", "agentType": "x" })).unwrap(),
    )
    .unwrap();
    let details = subagent_details(&s.path, ["x/../../../secret", "..", "a/b"]);
    assert!(details.is_empty());

    let block = |id: &str| {
        format!(
            "<task-notification>\n<task-id>{id}</task-id>\n<status>completed</status>\n<summary>Agent \"x\" finished</summary>\n</task-notification>"
        )
    };
    assert!(task_notification(&block("x/../../../secret")).is_none());

    let result_line = serde_json::to_string(&json!({
        "type": "user",
        "message": { "role": "user", "content": [{ "type": "tool_result", "tool_use_id": "t", "content": block("fine") }] }
    }))
    .unwrap();
    assert!(line_notifications(&result_line).is_empty());

    let direct_line = serde_json::to_string(&json!({
        "type": "user",
        "message": { "role": "user", "content": block("fine") }
    }))
    .unwrap();
    assert_eq!(line_notifications(&direct_line).len(), 1);
}

// Original: "sees an agent added to the folder"
#[test]
fn reading_sees_agent_added_to_folder() {
    let _g = lock_test();
    let s = TempSession::new();
    s.agent("a1");
    assert_eq!(ids(&s.path, true), vec!["a1:running"]);
    s.agent("a2");
    let mut got = ids(&s.path, true);
    got.sort();
    assert_eq!(got, vec!["a1:running", "a2:running"]);
}

// =========================================================================
// ClaudeSubagentStatus upkeep (lines 2250-2410)
// =========================================================================

// Original: "looks up new panes from the newest snapshot after an in-flight refresh"
#[test]
fn upkeep_looks_up_new_panes_from_newest_snapshot_after_inflight_refresh() {
    let _g = lock_test();
    let one = TempSession::new();
    let latest = TempSession::new();
    latest.agent("a1");
    let looked = Arc::new(Mutex::new(Vec::<String>::new()));

    let mut deps = ClaudeSubagentDeps::new(
        Box::new(|_: &HerdrPane| None),
        Box::new(|_: &str, _: usize, _: usize, _: Option<i64>, _: bool| {}),
    );
    deps.now = Box::new(now_const);
    let mut status = ClaudeSubagentStatus::new(deps);

    let original = make_pane("p1", Some("claude"), "s1");
    let p2 = make_pane("p2", Some("claude"), "s2");
    let p3 = make_pane("p3", Some("claude"), "s3");

    let batch1 = status.begin_refresh(vec![original.clone()]).unwrap();
    looked.lock().unwrap().push(batch1[0].0.pane_id.clone());
    let tok1 = match &batch1[0].1 {
        EnsureStep::NeedsResolve(t) => t.clone(),
        other => panic!("expected NeedsResolve, got {other:?}"),
    };
    assert!(status.begin_refresh(vec![original.clone(), p2]).is_none());
    assert!(status.begin_refresh(vec![original, p3]).is_none());

    status.finish_resolve(
        &tok1,
        Some(ResolvedSession {
            path: one.path.to_string_lossy().into_owned(),
            started_at: None,
            pid: None,
        }),
    );
    let batch2 = status.finish_refresh_batch().unwrap();
    for (p, step) in batch2 {
        if let EnsureStep::NeedsResolve(tok) = step {
            looked.lock().unwrap().push(p.pane_id.clone());
            status.finish_resolve(
                &tok,
                Some(ResolvedSession {
                    path: latest.path.to_string_lossy().into_owned(),
                    started_at: None,
                    pid: None,
                }),
            );
        }
    }
    assert!(status.finish_refresh_batch().is_none());

    assert_eq!(*looked.lock().unwrap(), vec!["p1", "p3"]);
    assert!(status.session_of("p2").is_none());
    assert_eq!(
        status.session_of("p3").map(|s| s.path),
        Some(latest.path.to_string_lossy().into_owned())
    );
    assert_eq!(status.count_of("p3"), 1);
}

// Original: "discards queued snapshots when the tracker stops"
#[test]
fn upkeep_discards_queued_snapshots_when_stopped() {
    let _g = lock_test();
    let s = TempSession::new();
    let deps = ClaudeSubagentDeps::new(
        Box::new(|_: &HerdrPane| None),
        Box::new(|_: &str, _: usize, _: usize, _: Option<i64>, _: bool| {}),
    );
    let mut status = ClaudeSubagentStatus::new(deps);
    let batch1 = status
        .begin_refresh(vec![make_pane("p1", Some("claude"), "s1")])
        .unwrap();
    let tok1 = match &batch1[0].1 {
        EnsureStep::NeedsResolve(t) => t.clone(),
        other => panic!("expected NeedsResolve, got {other:?}"),
    };
    assert!(
        status
            .begin_refresh(vec![make_pane("p2", Some("claude"), "s2")])
            .is_none()
    );
    status.stop();
    status.finish_resolve(
        &tok1,
        Some(ResolvedSession {
            path: s.path.to_string_lossy().into_owned(),
            started_at: None,
            pid: None,
        }),
    );
    assert!(status.finish_refresh_batch().is_none());
    assert!(status.session_of("p1").is_none());
    assert!(status.session_of("p2").is_none());
}

// Original: "does not let an older lookup overwrite a newer session"
#[test]
fn upkeep_older_lookup_does_not_overwrite_newer_session() {
    let _g = lock_test();
    let old = TempSession::new();
    let current = TempSession::new();
    let cur_path = current.path.to_string_lossy().into_owned();
    let deps = ClaudeSubagentDeps::new(
        Box::new(move |_: &HerdrPane| {
            Some(ResolvedSession {
                path: cur_path.clone(),
                started_at: None,
                pid: None,
            })
        }),
        Box::new(|_: &str, _: usize, _: usize, _: Option<i64>, _: bool| {}),
    );
    let mut status = ClaudeSubagentStatus::new(deps);
    let tok_old = match status.begin_ensure(&make_pane("p1", Some("claude"), "old")) {
        EnsureStep::NeedsResolve(t) => t,
        other => panic!("expected NeedsResolve, got {other:?}"),
    };
    status.ensure(&make_pane("p1", Some("claude"), "new"));
    status.finish_resolve(
        &tok_old,
        Some(ResolvedSession {
            path: old.path.to_string_lossy().into_owned(),
            started_at: None,
            pid: None,
        }),
    );
    assert_eq!(
        status.session_of("p1").map(|s| s.path),
        Some(current.path.to_string_lossy().into_owned())
    );
}

// Original: "does not restore Claude after the pane changed agent during a lookup"
#[test]
fn upkeep_does_not_restore_claude_after_agent_change_during_lookup() {
    let _g = lock_test();
    let s = TempSession::new();
    let deps = ClaudeSubagentDeps::new(
        Box::new(|_: &HerdrPane| None),
        Box::new(|_: &str, _: usize, _: usize, _: Option<i64>, _: bool| {}),
    );
    let mut status = ClaudeSubagentStatus::new(deps);
    let tok = match status.begin_ensure(&make_pane("p1", Some("claude"), "s1")) {
        EnsureStep::NeedsResolve(t) => t,
        other => panic!("expected NeedsResolve, got {other:?}"),
    };
    status.ensure(&make_pane("p1", Some("codex"), "s1"));
    status.finish_resolve(
        &tok,
        Some(ResolvedSession {
            path: s.path.to_string_lossy().into_owned(),
            started_at: None,
            pid: None,
        }),
    );
    assert!(status.session_of("p1").is_none());
}

// Original: "does not restore a closed pane when its snapshot lookup finishes"
#[test]
fn upkeep_does_not_restore_closed_pane_when_lookup_finishes() {
    let _g = lock_test();
    let s = TempSession::new();
    let deps = ClaudeSubagentDeps::new(
        Box::new(|_: &HerdrPane| None),
        Box::new(|_: &str, _: usize, _: usize, _: Option<i64>, _: bool| {}),
    );
    let mut status = ClaudeSubagentStatus::new(deps);
    let batch1 = status
        .begin_refresh(vec![make_pane("p1", Some("claude"), "s1")])
        .unwrap();
    let tok = match &batch1[0].1 {
        EnsureStep::NeedsResolve(t) => t.clone(),
        other => panic!("expected NeedsResolve, got {other:?}"),
    };
    assert!(status.begin_refresh(vec![]).is_none());
    status.finish_resolve(
        &tok,
        Some(ResolvedSession {
            path: s.path.to_string_lossy().into_owned(),
            started_at: None,
            pid: None,
        }),
    );
    let batch2 = status.finish_refresh_batch();
    assert!(batch2.is_none() || batch2.unwrap().is_empty());
    assert!(status.session_of("p1").is_none());
}

// Original: "does not finish a pending lookup after the tracker stops"
#[test]
fn upkeep_does_not_finish_pending_lookup_after_stop() {
    let _g = lock_test();
    let s = TempSession::new();
    let deps = ClaudeSubagentDeps::new(
        Box::new(|_: &HerdrPane| None),
        Box::new(|_: &str, _: usize, _: usize, _: Option<i64>, _: bool| {}),
    );
    let mut status = ClaudeSubagentStatus::new(deps);
    let tok = match status.begin_ensure(&make_pane("p1", Some("claude"), "s1")) {
        EnsureStep::NeedsResolve(t) => t,
        other => panic!("expected NeedsResolve, got {other:?}"),
    };
    status.stop();
    status.finish_resolve(
        &tok,
        Some(ResolvedSession {
            path: s.path.to_string_lossy().into_owned(),
            started_at: None,
            pid: None,
        }),
    );
    assert!(status.session_of("p1").is_none());
}

// Original: "tells a drop to nothing when the pane moves to another session"
#[test]
fn upkeep_tells_drop_to_zero_when_pane_moves_to_another_session() {
    let _g = lock_test();
    let one = TempSession::new();
    one.agent_opts("a1", None, None, None, Some(&[(1, 1)]));
    let two = TempSession::new();
    let told = Arc::new(Mutex::new(Vec::<usize>::new()));
    let path_cell = Arc::new(Mutex::new(one.path.to_string_lossy().into_owned()));
    let told_c = Arc::clone(&told);
    let path_c = Arc::clone(&path_cell);
    let mut deps = ClaudeSubagentDeps::new(
        Box::new(move |_: &HerdrPane| {
            Some(ResolvedSession {
                path: path_c.lock().unwrap().clone(),
                started_at: None,
                pid: None,
            })
        }),
        Box::new(
            move |_: &str, running: usize, _: usize, _: Option<i64>, _: bool| {
                told_c.lock().unwrap().push(running);
            },
        ),
    );
    deps.now = Box::new(now_const);
    let mut status = ClaudeSubagentStatus::new(deps);
    status.refresh(&[make_pane("p1", Some("claude"), "s1")]);
    *path_cell.lock().unwrap() = two.path.to_string_lossy().into_owned();
    status.refresh(&[make_pane("p1", Some("claude"), "s2")]);
    assert_eq!(*told.lock().unwrap(), vec![1, 0]);
    assert_eq!(status.count_of("p1"), 0);
}

// Original: "sees an agent that ended resume by its own file, though nothing else of the session was written"
#[test]
fn upkeep_sees_ended_agent_resume_by_own_file() {
    let _g = lock_test();
    let s = TempSession::new();
    let file = s.agent_opts("a1", None, None, None, Some(&[(1, 1)]));
    s.notify("a1", 3, None, None, None, None);
    let now = now_ms();
    let old = now - 5000;
    for p in [&file, &s.path, &s.dir] {
        set_mtime_ms(p, old);
    }
    let told = Arc::new(Mutex::new(Vec::<usize>::new()));
    let told_c = Arc::clone(&told);
    let path = s.path.to_string_lossy().into_owned();
    let mut deps = ClaudeSubagentDeps::new(
        Box::new(move |_: &HerdrPane| {
            Some(ResolvedSession {
                path: path.clone(),
                started_at: Some(42),
                pid: None,
            })
        }),
        Box::new(
            move |_: &str, running: usize, _: usize, _: Option<i64>, _: bool| {
                told_c.lock().unwrap().push(running);
            },
        ),
    );
    deps.now = Box::new(move || now);
    let mut status = ClaudeSubagentStatus::new(deps);
    status.refresh(&[make_pane("p1", Some("claude"), "s1")]);
    let sess = status.session_of("p1").unwrap();
    assert_eq!(sess.path, s.path.to_string_lossy());
    assert!(sess.live);
    assert_eq!(sess.started_at, Some(42));
    status.poll(None);
    assert!(told.lock().unwrap().is_empty());
    s.work("a1", 5, 1, 1);
    set_mtime_ms(&file, old);
    status.poll(None);
    assert_eq!(*told.lock().unwrap(), vec![1]);
}

// Original: "sees a running agent end by its own file while the parent and folder stay quiet"
#[test]
fn upkeep_sees_running_agent_end_by_own_file_while_parent_quiet() {
    let _g = lock_test();
    let s = TempSession::new();
    let file = s.agent_opts("a1", None, None, None, Some(&[(1, 1)]));
    let now = now_ms();
    let old = now - 5000;
    for p in [&file, &s.path, &s.dir] {
        set_mtime_ms(p, old);
    }
    let told = Arc::new(Mutex::new(Vec::<usize>::new()));
    let told_c = Arc::clone(&told);
    let path = s.path.to_string_lossy().into_owned();
    let mut deps = ClaudeSubagentDeps::new(
        Box::new(move |_: &HerdrPane| {
            Some(ResolvedSession {
                path: path.clone(),
                started_at: None,
                pid: None,
            })
        }),
        Box::new(
            move |_: &str, running: usize, _: usize, _: Option<i64>, _: bool| {
                told_c.lock().unwrap().push(running);
            },
        ),
    );
    deps.now = Box::new(move || now);
    let mut status = ClaudeSubagentStatus::new(deps);
    status.refresh(&[make_pane("p1", Some("claude"), "s1")]);
    assert_eq!(*told.lock().unwrap(), vec![1]);
    append_str(
        &file,
        &json_line(&json!({
            "type": "assistant",
            "timestamp": at(3),
            "message": { "id": "end", "stop_reason": "end_turn", "content": [{ "type": "text", "text": "done" }] }
        })),
    );
    set_mtime_ms(&file, old);
    status.poll(None);
    assert_eq!(*told.lock().unwrap(), vec![1, 0]);
}

// Original: "does not read again while nothing it watches changed"
#[test]
fn upkeep_does_not_read_again_when_nothing_watched_changed() {
    let _g = lock_test();
    let s = TempSession::new();
    let file = s.agent_opts("a1", None, None, None, Some(&[(1, 1)]));
    let now = now_ms();
    let old = now - 5000;
    for p in [&file, &s.path, &s.dir] {
        set_mtime_ms(p, old);
    }
    let looked = Arc::new(AtomicUsize::new(0));
    let looked_c = Arc::clone(&looked);
    let path = s.path.to_string_lossy().into_owned();
    let mut deps = ClaudeSubagentDeps::new(
        Box::new(move |_: &HerdrPane| {
            Some(ResolvedSession {
                path: path.clone(),
                started_at: None,
                pid: None,
            })
        }),
        Box::new(
            move |_: &str, _: usize, _: usize, _: Option<i64>, _: bool| {
                looked_c.fetch_add(1, Ordering::SeqCst);
            },
        ),
    );
    deps.now = Box::new(move || now);
    let mut status = ClaudeSubagentStatus::new(deps);
    status.refresh(&[make_pane("p1", Some("claude"), "s1")]);
    assert_eq!(looked.load(Ordering::SeqCst), 1);
    status.poll(None);
    assert_eq!(looked.load(Ordering::SeqCst), 1);
}

// Original: "finds a pane's transcript on demand"
#[test]
fn upkeep_finds_pane_transcript_on_demand() {
    let _g = lock_test();
    let s = TempSession::new();
    let path = s.path.to_string_lossy().into_owned();
    let mut deps = ClaudeSubagentDeps::new(
        Box::new(move |_: &HerdrPane| {
            Some(ResolvedSession {
                path: path.clone(),
                started_at: None,
                pid: None,
            })
        }),
        Box::new(|_: &str, _: usize, _: usize, _: Option<i64>, _: bool| {}),
    );
    deps.now = Box::new(now_const);
    let mut status = ClaudeSubagentStatus::new(deps);
    assert!(status.session_of("p1").is_none());
    status.ensure(&make_pane("p1", Some("claude"), "s1"));
    assert_eq!(
        status.session_of("p1").map(|x| x.path),
        Some(s.path.to_string_lossy().into_owned())
    );
    status.ensure(&make_pane("p2", Some("codex"), "s1"));
    assert!(status.session_of("p2").is_none());
}

// =========================================================================
// remember (lines 2412-2420)
// =========================================================================

// Original: "drops the oldest entry over the cap, one at a time, and a touched one is the newest"
#[test]
fn remember_drops_oldest_over_cap_and_touches_move_to_newest() {
    let mut map: IndexMap<String, i32> = IndexMap::new();
    for key in ["a", "b", "c"] {
        remember(&mut map, key.to_string(), 1, 3);
    }
    remember(&mut map, "a".to_string(), 2, 3);
    remember(&mut map, "d".to_string(), 1, 3);
    let keys: Vec<&str> = map.keys().map(String::as_str).collect();
    assert_eq!(keys, vec!["c", "a", "d"]);
    assert_eq!(map.get("a"), Some(&2));
}

// =========================================================================
// claudeSubagents reading, upkeep (lines 2425-2486)
// =========================================================================

// Original: "reads the line after a skipped over-budget line from its start"
#[test]
fn reading_upkeep_reads_line_after_skipped_over_budget_line_from_start() {
    let _g = lock_test();
    let s = TempSession::new();
    s.agent_opts("a1", None, None, None, Some(&[(1, 1)]));
    assert_eq!(ids(&s.path, true), vec!["a1:running"]);
    s.parent(&json!({
        "type": "user",
        "timestamp": at(2),
        "message": { "role": "user", "content": "i".repeat(10 * 1024 * 1024) }
    }));
    let block = format!(
        "<task-notification>\n<task-id>a1</task-id>\n<status>completed</status>\n<summary>Agent \"task a1\" finished</summary>\n<result>{}</result>\n</task-notification>",
        "r".repeat(7 * 1024 * 1024)
    );
    s.parent(&json!({
        "type": "queue-operation",
        "operation": "enqueue",
        "timestamp": at(3),
        "content": block
    }));
    let _ = ids(&s.path, true);
    assert_eq!(ids(&s.path, true), vec!["a1:completed"]);
}

// Original: "gives a file that waited for budget the whole of it next time, though others are newer and large"
#[test]
fn reading_upkeep_gives_waiting_file_full_budget_next_time() {
    let _g = lock_test();
    let s = TempSession::new();
    let big = s.agent_opts("big", None, None, None, Some(&[]));
    let next = s.agent_opts("next", None, None, None, Some(&[]));
    let pad_1000 = "p".repeat(1000);
    let mut big_content = String::with_capacity(20_000 * 1150);
    for n in 0..20_000 {
        big_content.push_str(&assistant_line(&format!("b{n}"), &pad_1000));
    }
    fs::write(&big, big_content).unwrap();
    fs::write(&next, assistant_line("n1", &"q".repeat(400_000))).unwrap();
    set_mtime_ms(&big, now_ms() + 60_000);

    let turns = || {
        claude_subagents(&s.path, true, now_const(), None)
            .into_iter()
            .find(|t| t.id == "next")
            .and_then(|t| t.turns)
    };
    assert_eq!(turns(), None);
    assert_eq!(turns(), Some(1));
}

// Original: "keeps what an agent was read as while the transcript is read in parts"
#[test]
fn reading_upkeep_keeps_agent_state_while_parent_read_in_parts() {
    let _g = lock_test();
    let s = TempSession::new();
    s.agent_opts("a1", None, None, None, Some(&[(1, 1)]));
    s.agent_opts("a2", None, None, None, Some(&[(1, 1)]));
    s.notify("a2", 3, None, None, None, None);
    let mut initial = ids(&s.path, true);
    initial.sort();
    assert_eq!(initial, vec!["a1:running", "a2:completed"]);
    let line = json_line(&json!({
        "type": "user",
        "timestamp": at(4),
        "message": { "role": "user", "content": "f".repeat(1000) }
    }));
    append_str(&s.path, &line.repeat(30_000));
    let state = claude_subagent_state(&s.path, true, now_const(), None, None);
    assert!(!state.settled);
    let mut got: Vec<String> = state
        .tasks
        .into_iter()
        .map(|t| format!("{}:{}", t.id, status_str(t.status)))
        .collect();
    got.sort();
    assert_eq!(got, vec!["a1:running", "a2:completed"]);
}

// Original: "is not settled while a meta file is torn"
#[test]
fn reading_upkeep_not_settled_while_meta_file_is_torn() {
    let _g = lock_test();
    let s = TempSession::new();
    s.agent("a1");
    let meta = s.dir.join("agent-a1.meta.json");
    let whole = serde_json::to_string(&json!({
        "agentType": "reviewer",
        "description": "x",
        "toolUseId": "toolu_a1"
    }))
    .unwrap();
    fs::write(&meta, &whole[..20]).unwrap();
    assert!(!claude_subagent_state(&s.path, true, now_const(), None, None).settled);
    fs::write(&meta, &whole).unwrap();
    assert!(claude_subagent_state(&s.path, true, now_const(), None, None).settled);
}

// Original: "calls an agent lost by the process start only when it was quiet a minute before it"
#[test]
fn reading_upkeep_agent_lost_by_process_start_only_after_slack() {
    let _g = lock_test();
    let s = TempSession::new();
    s.agent_opts("a1", None, None, None, Some(&[(1, 1), (7, 1)]));
    let state = |since: i64| claude_subagents(&s.path, true, now_const(), Some(since))[0].status;
    assert_eq!(state(at_ms(7) + 30_000), TaskStatus::Running);
    assert_eq!(state(at_ms(7) + 90_000), TaskStatus::Lost);
}

// Original: "answers within the time it is given"
// Note: In Rust, lookup timeouts are handled by the caller's async/sync driver;
// here we verify that an unresolved/failing resolve callback completes immediately without blocking.
#[test]
fn reading_upkeep_answers_within_given_time() {
    let _g = lock_test();
    let started = std::time::Instant::now();
    let deps = ClaudeSubagentDeps::new(
        Box::new(|_: &HerdrPane| None),
        Box::new(|_: &str, _: usize, _: usize, _: Option<i64>, _: bool| {}),
    );
    let mut status = ClaudeSubagentStatus::new(deps);
    status.refresh(&[make_pane("p1", Some("claude"), "s1")]);
    assert!(started.elapsed().as_millis() < 500);
    assert!(status.session_of("p1").is_none());
}

// =========================================================================
// ClaudeSubagentStatus process (lines 2491-2548)
// =========================================================================

// Original: "recovers incomplete process boundaries, throttles failures, and keeps the known transcript"
#[test]
fn process_recovers_incomplete_boundaries_throttles_failures_and_keeps_transcript() {
    let _g = lock_test();
    for identity in ["missing-pid", "missing-start", "resolver-only"] {
        let s = TempSession::new();
        s.agent_opts("orphan", None, None, None, Some(&[(1, 1)]));
        let now = Arc::new(AtomicI64::new(now_const()));
        let attempts = Arc::new(AtomicUsize::new(0));
        let recovered = Arc::new(AtomicBool::new(false));
        let now_c = Arc::clone(&now);
        let att_c = Arc::clone(&attempts);
        let rec_c = Arc::clone(&recovered);
        let path = s.path.to_string_lossy().into_owned();
        let id_kind = identity;

        let mut deps = ClaudeSubagentDeps::new(
            Box::new(move |_: &HerdrPane| {
                let n = att_c.fetch_add(1, Ordering::SeqCst) + 1;
                if rec_c.load(Ordering::SeqCst) {
                    return Some(ResolvedSession {
                        path: path.clone(),
                        pid: Some(123),
                        started_at: Some(now_const()),
                    });
                }
                if n > 1 {
                    return None;
                }
                Some(ResolvedSession {
                    path: path.clone(),
                    pid: if id_kind == "missing-start" {
                        Some(123)
                    } else {
                        None
                    },
                    started_at: None,
                })
            }),
            Box::new(|_: &str, _: usize, _: usize, _: Option<i64>, _: bool| {}),
        );
        if identity != "resolver-only" {
            deps.pid = Some(Box::new(|_: &HerdrPane| Some(123)));
        }
        deps.now = Box::new(move || now_c.load(Ordering::SeqCst));
        deps.refresh_ms = 1000;
        let mut status = ClaudeSubagentStatus::new(deps);
        let p = make_pane("p1", Some("claude"), "s1");

        status.refresh(std::slice::from_ref(&p));
        assert_eq!(status.count_of("p1"), 1, "identity={identity}");

        now.fetch_add(999, Ordering::SeqCst);
        status.refresh(std::slice::from_ref(&p));
        assert_eq!(attempts.load(Ordering::SeqCst), 1, "identity={identity}");

        now.fetch_add(1, Ordering::SeqCst);
        status.refresh(std::slice::from_ref(&p));
        assert_eq!(attempts.load(Ordering::SeqCst), 2, "identity={identity}");
        assert_eq!(
            status.session_of("p1").map(|x| x.path),
            Some(s.path.to_string_lossy().into_owned())
        );
        assert_eq!(status.count_of("p1"), 1);

        recovered.store(true, Ordering::SeqCst);
        status.refresh(std::slice::from_ref(&p));
        assert_eq!(attempts.load(Ordering::SeqCst), 2);

        now.fetch_add(1000, Ordering::SeqCst);
        status.refresh(std::slice::from_ref(&p));
        assert_eq!(
            status.session_of("p1").and_then(|x| x.started_at),
            Some(now_const())
        );
        assert_eq!(status.count_of("p1"), 0);

        now.fetch_add(1000, Ordering::SeqCst);
        status.refresh(std::slice::from_ref(&p));
        assert_eq!(attempts.load(Ordering::SeqCst), 3);
    }
}

// Original: "looks the session up again when the pane's Claude process is another one"
#[test]
fn process_looks_up_session_again_when_pid_changes() {
    let _g = lock_test();
    let s = TempSession::new();
    let pid = Arc::new(AtomicU32::new(100));
    let at_clock = Arc::new(AtomicI64::new(0));
    let calls = Arc::new(AtomicUsize::new(0));
    let pid_r = Arc::clone(&pid);
    let pid_p = Arc::clone(&pid);
    let clock_c = Arc::clone(&at_clock);
    let calls_c = Arc::clone(&calls);
    let path = s.path.to_string_lossy().into_owned();
    let starts = [1000_i64, 2000_i64];

    let mut deps = ClaudeSubagentDeps::new(
        Box::new(move |_: &HerdrPane| {
            let idx = calls_c.fetch_add(1, Ordering::SeqCst);
            Some(ResolvedSession {
                path: path.clone(),
                started_at: starts.get(idx).copied(),
                pid: Some(pid_r.load(Ordering::SeqCst)),
            })
        }),
        Box::new(|_: &str, _: usize, _: usize, _: Option<i64>, _: bool| {}),
    );
    deps.pid = Some(Box::new(move |_: &HerdrPane| {
        Some(pid_p.load(Ordering::SeqCst))
    }));
    deps.now = Box::new(move || clock_c.load(Ordering::SeqCst));
    deps.refresh_ms = 1000;
    let mut status = ClaudeSubagentStatus::new(deps);
    let p = make_pane("p1", Some("claude"), "s1");

    status.refresh(std::slice::from_ref(&p));
    assert_eq!(
        status.session_of("p1").and_then(|x| x.started_at),
        Some(1000)
    );

    at_clock.store(1000, Ordering::SeqCst);
    status.refresh(std::slice::from_ref(&p));
    assert_eq!(calls.load(Ordering::SeqCst), 1);

    pid.store(200, Ordering::SeqCst);
    at_clock.store(2000, Ordering::SeqCst);
    status.refresh(std::slice::from_ref(&p));
    assert_eq!(calls.load(Ordering::SeqCst), 2);
    assert_eq!(
        status.session_of("p1").and_then(|x| x.started_at),
        Some(2000)
    );
}

// =========================================================================
// claudeSubagents, an agent's own turn (lines 2550-2691)
// =========================================================================

fn sidechain_entry(file: &std::path::Path, mut val: Value) {
    val.as_object_mut()
        .unwrap()
        .insert("isSidechain".into(), json!(true));
    append_str(file, &json_line(&val));
}

fn sidechain_assistant(file: &std::path::Path, minute: i64, stop: Option<&str>, kind: &str) {
    sidechain_entry(
        file,
        json!({
            "type": "assistant",
            "timestamp": at(minute),
            "message": {
                "id": format!("m{minute}{kind}"),
                "model": "claude-haiku-4-5",
                "stop_reason": stop,
                "content": [{ "type": kind, "text": "x" }]
            }
        }),
    );
}

fn make_teammate(s: &TempSession, id: &str) -> PathBuf {
    fs::write(
        s.dir.join(format!("agent-{id}.meta.json")),
        serde_json::to_string(&json!({
            "agentType": "local-harness-map",
            "name": "local-harness-map",
            "spawnDepth": 0,
            "requestShape": "background",
            "taskKind": "in_process_teammate",
            "teamName": "session-1"
        }))
        .unwrap(),
    )
    .unwrap();
    let file = s.dir.join(format!("agent-{id}.jsonl"));
    fs::write(&file, "").unwrap();
    sidechain_entry(
        &file,
        json!({
            "type": "user",
            "timestamp": at(1),
            "message": { "role": "user", "content": "map it" }
        }),
    );
    file
}

fn write_shutdown(file: &std::path::Path, success: bool, message: &str, request_id: &str) {
    let result = json!({ "success": success, "message": message, "request_id": request_id });
    sidechain_entry(
        file,
        json!({
            "type": "user",
            "timestamp": at(5),
            "message": {
                "role": "user",
                "content": format!(
                    "<teammate-message teammate_id=\"team-lead\">{}</teammate-message>",
                    serde_json::to_string(&json!({ "type": "shutdown_request", "request_id": request_id })).unwrap()
                )
            }
        }),
    );
    sidechain_assistant(file, 6, Some("tool_use"), "tool_use");
    sidechain_entry(
        file,
        json!({
            "type": "user",
            "timestamp": at(7),
            "message": {
                "role": "user",
                "content": [{
                    "type": "tool_result",
                    "tool_use_id": "toolu_shutdown",
                    "content": [{ "type": "text", "text": serde_json::to_string(&result).unwrap() }]
                }]
            },
            "toolUseResult": result
        }),
    );
}

fn write_task_stop(s: &TempSession, minute: i64, asked: &str, answered: &str) {
    s.parent(&json!({
        "type": "assistant",
        "timestamp": at(minute),
        "message": {
            "role": "assistant",
            "content": [{
                "type": "tool_use",
                "id": format!("toolu_stop_{minute}"),
                "name": "TaskStop",
                "input": { "task_id": asked }
            }]
        }
    }));
    s.parent(&json!({
        "type": "user",
        "timestamp": at(minute),
        "message": {
            "role": "user",
            "content": [{
                "type": "tool_result",
                "tool_use_id": format!("toolu_stop_{minute}"),
                "content": "{}"
            }]
        },
        "toolUseResult": {
            "message": format!("Successfully stopped task: {answered} (map it)"),
            "task_id": answered,
            "task_type": "in_process_teammate",
            "command": "map it"
        }
    }));
}

// Original: "reads a teammate whose last turn ended as completed, at that entry's time, and titles it by its name"
#[test]
fn own_turn_teammate_ended_turn_completed_and_titled_by_name() {
    let _g = lock_test();
    let s = TempSession::new();
    let file = make_teammate(&s, "alocal-harness-map-f7b05717a4a23081");
    sidechain_assistant(&file, 2, None, "thinking");
    sidechain_assistant(&file, 3, Some("end_turn"), "text");
    sidechain_entry(
        &file,
        json!({ "type": "attachment", "timestamp": at(4), "attachment": { "type": "queued_command" } }),
    );
    let tasks = claude_subagents(&s.path, true, now_const(), None);
    assert_eq!(tasks.len(), 1);
    assert_eq!(tasks[0].id, "alocal-harness-map-f7b05717a4a23081");
    assert_eq!(tasks[0].title, "local-harness-map");
    assert_eq!(tasks[0].category.as_deref(), Some("local-harness-map"));
    assert_eq!(tasks[0].status, TaskStatus::Completed);
    assert_eq!(tasks[0].ended_at.as_deref(), Some(at(3).as_str()));
}

// Original: "reads one still streaming or calling a tool as running, and one sent a message after its end as running again"
#[test]
fn own_turn_streaming_or_calling_running_and_woken_running_again() {
    let _g = lock_test();
    let s = TempSession::new();
    let streaming = make_teammate(&s, "streaming");
    sidechain_assistant(&streaming, 2, None, "text");
    let calling = make_teammate(&s, "calling");
    sidechain_assistant(&calling, 2, Some("tool_use"), "tool_use");
    let woken = make_teammate(&s, "woken");
    sidechain_assistant(&woken, 2, Some("end_turn"), "text");

    let mut got = ids(&s.path, true);
    got.sort();
    assert_eq!(
        got,
        vec!["calling:running", "streaming:running", "woken:completed"]
    );

    sidechain_entry(
        &woken,
        json!({ "type": "user", "timestamp": at(5), "message": { "role": "user", "content": "one more thing" } }),
    );
    let mut got2 = ids(&s.path, true);
    got2.sort();
    assert_eq!(
        got2,
        vec!["calling:running", "streaming:running", "woken:running"]
    );

    sidechain_assistant(&woken, 6, Some("end_turn"), "text");
    let w = claude_subagents(&s.path, true, now_const(), None)
        .into_iter()
        .find(|t| t.id == "woken")
        .unwrap();
    assert_eq!(w.status, TaskStatus::Completed);
    assert_eq!(w.ended_at.as_deref(), Some(at(6).as_str()));
}

// Original: "reads a teammate that approved its lead's shutdown request as completed, at that answer's time"
#[test]
fn own_turn_teammate_approved_shutdown_completed_at_answer_time() {
    let _g = lock_test();
    let s = TempSession::new();
    let file = make_teammate(&s, "draft-t1");
    sidechain_assistant(&file, 3, Some("end_turn"), "text");
    write_shutdown(
        &file,
        true,
        "Shutdown approved. Sent confirmation to team-lead. Agent draft-t1 is now exiting.",
        "shutdown-1791642615398@draft-t1",
    );
    let tasks = claude_subagents(&s.path, true, now_const(), None);
    assert_eq!(tasks.len(), 1);
    assert_eq!(tasks[0].id, "draft-t1");
    assert_eq!(tasks[0].status, TaskStatus::Completed);
    assert_eq!(tasks[0].ended_at.as_deref(), Some(at(7).as_str()));
}

// Original: "reads a teammate stopped by its name as cancelled, with the commands it left running"
#[test]
fn own_turn_teammate_stopped_by_name_cancels_it_and_its_commands() {
    let _g = lock_test();
    let s = TempSession::new();
    let file = make_teammate(&s, "alocal-harness-map-f7b05717a4a23081");
    s.bash("bsh", 2, Some("Run the IME probe"), Some(&file));
    sidechain_assistant(&file, 3, Some("tool_use"), "tool_use");
    write_task_stop(&s, 4, "local-harness-map", "t9glutltm");
    let summary: Vec<String> = claude_subagents(&s.path, true, now_const(), None)
        .into_iter()
        .map(|t| {
            format!(
                "{}:{}:{}",
                t.id,
                status_str(t.status),
                t.ended_at.as_deref().map_or("-", |e| &e[14..16])
            )
        })
        .collect();
    assert_eq!(
        summary,
        vec![
            "alocal-harness-map-f7b05717a4a23081:cancelled:04",
            "bsh:cancelled:04"
        ]
    );
}

// Original: "reads a teammate stopped by its id as cancelled, and one sent a message after the stop, or spawned after it, as running"
#[test]
fn own_turn_teammate_stopped_by_id_and_woken_after_stop() {
    let _g = lock_test();
    let s = TempSession::new();
    let by_id = make_teammate(&s, "by-id");
    sidechain_assistant(&by_id, 2, Some("tool_use"), "tool_use");
    write_task_stop(&s, 3, "by-id", "t1");
    let woken = make_teammate(&s, "woken-after-stop");
    sidechain_assistant(&woken, 2, Some("tool_use"), "tool_use");
    write_task_stop(&s, 3, "local-harness-map", "t2");
    sidechain_entry(
        &woken,
        json!({ "type": "user", "timestamp": at(5), "message": { "role": "user", "content": "go on" } }),
    );
    let mut got = ids(&s.path, true);
    got.sort();
    assert_eq!(got, vec!["by-id:cancelled", "woken-after-stop:running"]);
}

// Original: "reads a teammate stopped by its id, sent a message, then stopped by its name as cancelled at the second stop"
#[test]
fn own_turn_teammate_restopped_by_name_cancelled_at_second_stop() {
    let _g = lock_test();
    let s = TempSession::new();
    let file = make_teammate(&s, "restopped");
    sidechain_assistant(&file, 2, Some("tool_use"), "tool_use");
    write_task_stop(&s, 3, "restopped", "t1");
    sidechain_entry(
        &file,
        json!({ "type": "user", "timestamp": at(5), "message": { "role": "user", "content": "go on" } }),
    );
    write_task_stop(&s, 6, "local-harness-map", "t2");
    let summary: Vec<String> = claude_subagents(&s.path, true, now_const(), None)
        .into_iter()
        .map(|t| {
            format!(
                "{}:{}:{}",
                t.id,
                status_str(t.status),
                t.ended_at.as_deref().map_or("-", |e| &e[14..16])
            )
        })
        .collect();
    assert_eq!(summary, vec!["restopped:cancelled:06"]);
}

// Original: "does not stop a teammate by a failed TaskStop"
#[test]
fn own_turn_failed_task_stop_does_not_stop_teammate() {
    let _g = lock_test();
    let s = TempSession::new();
    let file = make_teammate(&s, "kept");
    sidechain_assistant(&file, 2, Some("tool_use"), "tool_use");
    s.parent(&json!({
        "type": "assistant",
        "timestamp": at(3),
        "message": { "role": "assistant", "content": [{ "type": "tool_use", "id": "toolu_failed", "name": "TaskStop", "input": { "task_id": "local-harness-map" } }] }
    }));
    s.parent(&json!({
        "type": "user",
        "timestamp": at(3),
        "message": { "role": "user", "content": [{ "type": "tool_result", "tool_use_id": "toolu_failed", "is_error": true, "content": "No task found" }] },
        "toolUseResult": { "task_id": "kept" }
    }));
    assert_eq!(ids(&s.path, true), vec!["kept:running"]);
}

// Original: "does not stop a teammate under a stopped name before its file is read"
#[test]
fn own_turn_does_not_stop_teammate_under_stopped_name_before_file_read() {
    let _g = lock_test();
    let s = TempSession::new();
    let old = make_teammate(&s, "old-holder");
    sidechain_assistant(&old, 2, Some("tool_use"), "tool_use");
    write_task_stop(&s, 3, "local-harness-map", "t1");
    let fresh = make_teammate(&s, "fresh-holder");
    fs::write(&fresh, "").unwrap();
    let fresh_entries: Vec<String> = ids(&s.path, true)
        .into_iter()
        .filter(|t| t.starts_with("fresh-holder"))
        .collect();
    assert!(!fresh_entries.contains(&"fresh-holder:cancelled".to_string()));
}

// Original: "reads a teammate whose shutdown answer is no approval as still running"
#[test]
fn own_turn_teammate_rejected_shutdown_stays_running() {
    let _g = lock_test();
    let s = TempSession::new();
    let file = make_teammate(&s, "draft-t2");
    sidechain_assistant(&file, 3, Some("end_turn"), "text");
    write_shutdown(&file, false, "Shutdown rejected", "shutdown-2@x");
    assert_eq!(ids(&s.path, true), vec!["draft-t2:running"]);
}

// Original: "reads a teammate sent a message after its approved shutdown as running again"
#[test]
fn own_turn_teammate_messaged_after_approved_shutdown_runs_again() {
    let _g = lock_test();
    let s = TempSession::new();
    let file = make_teammate(&s, "draft-t3");
    sidechain_assistant(&file, 3, Some("end_turn"), "text");
    write_shutdown(
        &file,
        true,
        "Shutdown approved. Sent confirmation to team-lead. Agent draft-t3 is now exiting.",
        "shutdown-3@draft-t3",
    );
    sidechain_entry(
        &file,
        json!({ "type": "user", "timestamp": at(9), "message": { "role": "user", "content": "one more thing" } }),
    );
    assert_eq!(ids(&s.path, true), vec!["draft-t3:running"]);
}

// Original: "takes a background agent that ended its turn as done before its notification is written, and the newest word among them"
#[test]
fn own_turn_background_agent_end_turn_then_failed_notice() {
    let _g = lock_test();
    let s = TempSession::new();
    let file = s.agent_opts("bg", None, None, None, Some(&[(1, 1)]));
    sidechain_assistant(&file, 2, Some("end_turn"), "text");
    let t1 = &claude_subagents(&s.path, true, now_const(), None)[0];
    assert_eq!(t1.id, "bg");
    assert_eq!(t1.status, TaskStatus::Completed);
    assert_eq!(t1.ended_at.as_deref(), Some(at(2).as_str()));

    s.notify("bg", 3, Some("failed"), None, None, None);
    let t2 = &claude_subagents(&s.path, true, now_const(), None)[0];
    assert_eq!(t2.id, "bg");
    assert_eq!(t2.status, TaskStatus::Failed);
    assert_eq!(t2.ended_at.as_deref(), Some(at(3).as_str()));
}

// Original: "titles by description, then name, then agent type, then id"
#[test]
fn own_turn_titles_by_description_name_agent_type_then_id() {
    let _g = lock_test();
    let s = TempSession::new();
    let dir = s.path.parent().unwrap().join(SESSION_ID).join("subagents");
    let titles = [
        (
            "d",
            json!({ "description": "D", "name": "N", "agentType": "T" }),
        ),
        ("n", json!({ "name": "N", "agentType": "T" })),
        ("t", json!({ "agentType": "T" })),
        ("i", json!({})),
    ];
    for (id, meta) in titles {
        fs::write(
            dir.join(format!("agent-{id}.meta.json")),
            serde_json::to_string(&meta).unwrap(),
        )
        .unwrap();
        fs::write(
            dir.join(format!("agent-{id}.jsonl")),
            json_line(&json!({ "type": "user", "timestamp": at(1), "message": { "role": "user", "content": "x" } })),
        )
        .unwrap();
    }
    let map: HashMap<String, String> = claude_subagents(&s.path, true, now_const(), None)
        .into_iter()
        .map(|t| (t.id, t.title))
        .collect();
    assert_eq!(map.get("d").map(String::as_str), Some("D"));
    assert_eq!(map.get("n").map(String::as_str), Some("N"));
    assert_eq!(map.get("t").map(String::as_str), Some("T"));
    assert_eq!(map.get("i").map(String::as_str), Some("i"));
}
