mod common;

use std::collections::{HashMap, HashSet};
use std::fs::{self, File, OpenOptions};
use std::io;
use std::os::unix::fs::{FileExt, OpenOptionsExt, PermissionsExt, symlink};
use std::os::unix::io::AsRawFd;
use std::os::unix::net::UnixListener;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use common::{
    SESSION_ID, TempSession, append_str, at, ids, json_line, lock_test, make_temp_dir, now_const,
    set_mtime_ms, status_str,
};
use ovis_claude_subagents::{
    BackgroundAgentDetailData, BackgroundAgentDetailResult, DETAIL_LIMITS, DetailEvent,
    DetailEventKind, DetailIoHooks, DetailKind, DetailRefusal, OmoTask, SubagentDetail,
    TaskNotification, TaskStatus, TerminalStatus, background_agent_detail, background_command,
    claude_subagent_state, claude_subagents, forget_subagents, plain, read_lines,
    set_detail_io_hooks, subagent_details, task_notification, valid_detail_id,
    whole_claude_subagents,
};
use serde_json::{Value, json};

fn own_entry(mut obj: serde_json::Map<String, Value>, id: &str) -> String {
    obj.insert("isSidechain".into(), json!(true));
    obj.insert("sessionId".into(), json!(SESSION_ID));
    obj.insert("agentId".into(), json!(id));
    json_line(&Value::Object(obj))
}

fn assistant_entry(minute: i64, content: Value, pad: Option<&str>) -> String {
    let mut obj = serde_json::Map::new();
    obj.insert("type".into(), json!("assistant"));
    obj.insert("timestamp".into(), json!(at(minute)));
    obj.insert(
        "message".into(),
        json!({
            "id": format!("m{minute}"),
            "model": "claude-opus-5",
            "content": content,
            "stop_reason": "tool_use"
        }),
    );
    if let Some(p) = pad {
        obj.insert("pad".into(), json!(p));
    }
    own_entry(obj, "a1")
}

fn detail_of(path: &Path, id: &str) -> BackgroundAgentDetailData {
    match background_agent_detail(path, id) {
        BackgroundAgentDetailResult::Detail { detail } => detail,
        BackgroundAgentDetailResult::Refusal { refusal } => {
            panic!("refused: {refusal:?}")
        }
    }
}

struct RecordingIo {
    opened: Mutex<HashMap<i32, PathBuf>>,
    spans: Mutex<Vec<(u64, u64)>>,
}

impl DetailIoHooks for RecordingIo {
    fn open_file(&self, path: &Path, flags: i32) -> io::Result<File> {
        let f = OpenOptions::new()
            .read(true)
            .custom_flags(flags)
            .open(path)?;
        self.opened
            .lock()
            .unwrap()
            .insert(f.as_raw_fd(), path.to_path_buf());
        Ok(f)
    }

    fn read_at(&self, file: &File, buf: &mut [u8], offset: u64) -> io::Result<usize> {
        let n = file.read_at(buf, offset)?;
        if let Some(p) = self.opened.lock().unwrap().get(&file.as_raw_fd())
            && p.to_string_lossy().ends_with(".jsonl")
        {
            self.spans.lock().unwrap().push((offset, offset + n as u64));
        }
        Ok(n)
    }
}

fn reading(path: &Path) -> (BackgroundAgentDetailData, Vec<(u64, u64)>, u64, u64) {
    let rec = Arc::new(RecordingIo {
        opened: Mutex::new(HashMap::new()),
        spans: Mutex::new(Vec::new()),
    });
    set_detail_io_hooks(Some(rec.clone()));
    let detail = detail_of(path, "a1");
    set_detail_io_hooks(None);
    let mut spans = rec.spans.lock().unwrap().clone();
    spans.sort_by_key(|s| s.0);
    let size = fs::metadata(
        path.parent()
            .unwrap()
            .join(SESSION_ID)
            .join("subagents")
            .join("agent-a1.jsonl"),
    )
    .unwrap()
    .len();
    let total: u64 = spans.iter().map(|(a, b)| b - a).sum();
    (detail, spans, size, total)
}

fn filled(head: &str, bytes: usize) -> String {
    let mut out = head.to_string();
    let mut index = 1i64;
    while out.len() < bytes {
        let bare = assistant_entry(
            index,
            json!([{ "type": "text", "text": format!("e{index}") }]),
            Some(""),
        )
        .len();
        let room = bytes
            .checked_sub(out.len() + bare)
            .expect("no room for a whole record");
        let pad_len = if room <= 8000 { room } else { 4000 };
        out.push_str(&assistant_entry(
            index,
            json!([{ "type": "text", "text": format!("e{index}") }]),
            Some(&"p".repeat(pad_len)),
        ));
        index += 1;
    }
    out
}

// ---------------------------------------------------------------------------
// describe("claudeSubagents") — 14 tests
// ---------------------------------------------------------------------------

// 1. lists a subagent nothing has ended as running, with what its transcript says
#[test]
fn claude_subagents_lists_running_with_transcript_counts() {
    let _g = lock_test();
    let s = TempSession::new();
    s.agent_opts(
        "a1",
        Some("Review the parser"),
        Some("reviewer"),
        None,
        Some(&[(1, 10), (2, 30)]),
    );
    assert_eq!(
        claude_subagents(&s.path, true, now_const(), None),
        vec![OmoTask {
            id: "a1".into(),
            title: "Review the parser".into(),
            category: Some("reviewer".into()),
            model: Some("claude-opus-5".into()),
            status: TaskStatus::Running,
            started_at: Some(at(1)),
            ended_at: None,
            turns: Some(2),
            tool_calls: Some(2),
            tokens: Some(137),
            detail_kind: Some(DetailKind::ClaudeSubagent),
        }]
    );
}

// 2. counts a notification once however many records carry it
#[test]
fn claude_subagents_counts_notification_once_across_carriers() {
    let _g = lock_test();
    let s = TempSession::new();
    s.agent("a1");
    s.notify("a1", 3, None, None, None, None);
    let tasks = claude_subagents(&s.path, true, now_const(), None);
    assert_eq!(tasks.len(), 1);
    assert_eq!(tasks[0].id, "a1");
    assert_eq!(tasks[0].status, TaskStatus::Completed);
    assert_eq!(tasks[0].ended_at, Some(at(3)));
}

// 3. reads the status a notification gives: failed, and stopped as cancelled
#[test]
fn claude_subagents_reads_failed_and_stopped_as_cancelled() {
    let _g = lock_test();
    let s = TempSession::new();
    s.agent("a1");
    s.agent("a2");
    s.notify("a1", 3, Some("failed"), None, None, None);
    s.notify(
        "a2",
        4,
        Some("killed"),
        None,
        Some("Agent \"task a2\" was stopped by Claude"),
        None,
    );
    assert_eq!(ids(&s.path, true), vec!["a2:cancelled", "a1:failed"]);
}

// 4. does not take a background command's notification for an agent's
#[test]
fn claude_subagents_ignores_background_command_notification_for_agent() {
    let _g = lock_test();
    let s = TempSession::new();
    s.agent("a1");
    s.notify(
        "a1",
        3,
        None,
        None,
        Some("Background command \"sleep\" completed (exit code 0)"),
        None,
    );
    assert_eq!(ids(&s.path, true), vec!["a1:running"]);
}

// 5. reads a subagent whose file has entries after its notification as running again
#[test]
fn claude_subagents_resumed_after_notification_is_running_again() {
    let _g = lock_test();
    let s = TempSession::new();
    s.agent("a1");
    s.notify("a1", 3, None, None, None, None);
    assert_eq!(ids(&s.path, true), vec!["a1:completed"]);
    s.work("a1", 5, 40, 1);
    assert_eq!(ids(&s.path, true), vec!["a1:running"]);
    s.notify("a1", 6, None, Some("toolu_resume"), None, None);
    let tasks = claude_subagents(&s.path, true, now_const(), None);
    assert_eq!(tasks.len(), 1);
    assert_eq!(tasks[0].id, "a1");
    assert_eq!(tasks[0].status, TaskStatus::Completed);
    assert_eq!(tasks[0].ended_at, Some(at(6)));
    assert_eq!(tasks[0].turns, Some(3));
}

// 6. ends a synchronous call by its tool_result, and not a background one
#[test]
fn claude_subagents_ends_sync_call_by_tool_result_not_background() {
    let _g = lock_test();
    let s = TempSession::new();
    s.agent_opts(
        "sync",
        None,
        None,
        Some("toolu_sync"),
        Some(&[(1, 10), (2, 20)]),
    );
    s.agent_opts(
        "bad",
        None,
        None,
        Some("toolu_bad"),
        Some(&[(1, 10), (2, 20)]),
    );
    s.agent_opts(
        "bg",
        None,
        None,
        Some("toolu_bg"),
        Some(&[(1, 10), (2, 20)]),
    );
    s.parent(&json!({
        "type": "assistant",
        "timestamp": at(1),
        "message": {
            "role": "assistant",
            "content": [
                { "type": "tool_use", "id": "toolu_sync", "name": "Agent", "input": {} },
                { "type": "tool_use", "id": "toolu_bad", "name": "Agent", "input": {} },
                { "type": "tool_use", "id": "toolu_bg", "name": "Agent", "input": {} }
            ]
        }
    }));
    s.parent(&json!({
        "type": "user",
        "timestamp": at(1),
        "message": {
            "role": "user",
            "content": [{ "type": "tool_result", "tool_use_id": "toolu_bg", "content": "Async agent launched successfully" }]
        }
    }));
    let mut got = ids(&s.path, true);
    got.sort();
    assert_eq!(got, vec!["bad:running", "bg:running", "sync:running"]);
    s.parent(&json!({
        "type": "user",
        "timestamp": at(4),
        "message": { "role": "user", "content": [{ "type": "tool_result", "tool_use_id": "toolu_sync", "content": "answer" }] }
    }));
    s.parent(&json!({
        "type": "user",
        "timestamp": at(5),
        "message": { "role": "user", "content": [{ "type": "tool_result", "tool_use_id": "toolu_bad", "content": "boom", "is_error": true }] }
    }));
    let mut got2: Vec<String> = claude_subagents(&s.path, true, now_const(), None)
        .into_iter()
        .map(|t| {
            format!(
                "{}:{}:{}",
                t.id,
                status_str(t.status),
                t.ended_at.unwrap_or_else(|| "null".into())
            )
        })
        .collect();
    got2.sort();
    let mut exp = vec![
        format!("bad:failed:{}", at(5)),
        "bg:running:null".to_string(),
        format!("sync:completed:{}", at(4)),
    ];
    exp.sort();
    assert_eq!(got2, exp);
}

// 7. reads what is running as lost once the pane no longer runs Claude on the session
#[test]
fn claude_subagents_running_becomes_lost_when_not_live() {
    let _g = lock_test();
    let s = TempSession::new();
    s.agent_opts("a1", None, None, None, Some(&[(1, 10), (7, 10)]));
    s.agent("a2");
    s.notify("a2", 3, None, None, None, None);
    let got: Vec<(String, TaskStatus, Option<String>)> =
        claude_subagents(&s.path, false, now_const(), None)
            .into_iter()
            .map(|t| (t.id, t.status, t.ended_at))
            .collect();
    assert_eq!(
        got,
        vec![
            ("a1".into(), TaskStatus::Lost, Some(at(7))),
            ("a2".into(), TaskStatus::Completed, Some(at(3))),
        ]
    );
}

// 8. lists running first and at most ten that ended in the last day, newest first
#[test]
fn claude_subagents_lists_running_first_and_at_most_ten_ended_newest_first() {
    let _g = lock_test();
    let s = TempSession::new();
    for n in 0..12i64 {
        let id = format!("e{n}");
        s.agent_opts(&id, None, None, None, Some(&[(1, 1)]));
        s.notify(&id, 10 + n, None, None, None, None);
    }
    s.agent_opts("old", None, None, None, Some(&[(-2001, 1)]));
    s.notify("old", -2000, None, None, None, None);
    s.agent_opts("run", None, None, None, Some(&[(1, 1)]));
    let mut expected = vec!["run:running".to_string()];
    for n in 0..10 {
        expected.push(format!("e{}:completed", 11 - n));
    }
    assert_eq!(ids(&s.path, true), expected);
}

// 9. passes over a subagent whose file has been quiet for more than a day
#[test]
fn claude_subagents_passes_over_stale_subagent_over_a_day() {
    let _g = lock_test();
    let s = TempSession::new();
    let file = s.agent("stale");
    s.agent("fresh");
    set_mtime_ms(&file, now_const() - 25 * 60 * 60 * 1000);
    assert_eq!(ids(&s.path, true), vec!["fresh:running"]);
}

// 10. reads only what a file gained, and nothing of one that did not change
#[test]
fn claude_subagents_reads_incrementally_and_matches_cold_read() {
    let _g = lock_test();
    let s = TempSession::new();
    let file = s.agent("a1");
    assert_eq!(
        claude_subagents(&s.path, true, now_const(), None)[0].turns,
        Some(2)
    );
    append_str(&file, "{\"type\":\"assistant\",\"timestamp\":\"");
    assert_eq!(
        claude_subagents(&s.path, true, now_const(), None)[0].turns,
        Some(2)
    );
    append_str(
        &file,
        &format!(
            "{}\",\"message\":{{\"id\":\"m9\",\"content\":[]}}}}\n",
            at(9)
        ),
    );
    assert_eq!(
        claude_subagents(&s.path, true, now_const(), None)[0].turns,
        Some(3)
    );
    let warm = claude_subagents(&s.path, true, now_const(), None);
    forget_subagents();
    assert_eq!(claude_subagents(&s.path, true, now_const(), None), warm);
}

// 11. reads a large subagent file over several calls, a budget at a time
#[test]
fn claude_subagents_reads_large_file_over_several_calls() {
    let _g = lock_test();
    let s = TempSession::new();
    let file = s.agent_opts("big", None, None, None, Some(&[]));
    let base = json_line(&json!({
        "type": "assistant",
        "timestamp": at(1),
        "message": { "id": "x", "content": [], "padding": "p".repeat(1000) }
    }));
    let mut content = String::with_capacity(base.len() * 10_000);
    for n in 0..10_000 {
        content.push_str(&base.replace("\"id\":\"x\"", &format!("\"id\":\"m{n}\"")));
    }
    fs::write(&file, content).unwrap();
    let first = claude_subagents(&s.path, true, now_const(), None)[0].turns;
    assert_eq!(first, None);
    assert_eq!(
        claude_subagents(&s.path, true, now_const(), None)[0].turns,
        Some(10_000)
    );
}

// 12. reads a subagent file past one read's budget whole on a file thread, so its first answer has the counts
#[test]
fn claude_subagents_whole_reads_past_budget_on_first_answer() {
    let _g = lock_test();
    let s = TempSession::new();
    let file = s.agent_opts("big", None, None, None, Some(&[]));
    let base = json_line(&json!({
        "type": "assistant",
        "timestamp": at(1),
        "message": {
            "id": "x",
            "model": "claude-opus-5",
            "usage": { "input_tokens": 1, "output_tokens": 1 },
            "content": [{ "type": "tool_use", "id": "t", "name": "Read", "input": {} }],
            "padding": "p".repeat(1000)
        }
    }));
    let mut content = String::with_capacity(base.len() * 10_000);
    for n in 0..10_000 {
        content.push_str(&base.replace("\"id\":\"x\"", &format!("\"id\":\"m{n}\"")));
    }
    fs::write(&file, content).unwrap();
    let tasks = whole_claude_subagents(&s.path, true, now_const(), None, None, now_const, None);
    assert_eq!(tasks.len(), 1);
    assert_eq!(tasks[0].turns, Some(10_000));
    assert_eq!(tasks[0].tool_calls, Some(10_000));
    assert_eq!(tasks[0].tokens, Some(2));
    assert_eq!(tasks[0].model.as_deref(), Some("claude-opus-5"));
}

// 13. does not take an agent for running when the part of the transcript read starts after it went quiet
#[test]
fn claude_subagents_skips_agent_quiet_before_parent_window() {
    let _g = lock_test();
    let s = TempSession::new();
    s.agent_opts("quiet", None, None, None, Some(&[(1, 1)]));
    s.agent_opts("busy", None, None, None, Some(&[(1, 1)]));
    let filler = json_line(&json!({
        "type": "user",
        "timestamp": at(2),
        "message": { "role": "user", "content": "f".repeat(1000) }
    }));
    fs::write(&s.path, filler.repeat(17_000)).unwrap();
    s.parent(&json!({
        "type": "user",
        "timestamp": at(30),
        "message": { "role": "user", "content": "later" }
    }));
    s.work("busy", 31, 1, 1);
    s.notify("busy", 32, None, None, None, None);
    assert_eq!(ids(&s.path, true), vec!["busy:completed"]);
}

// 14. has nothing for a session with no subagents folder, or files that are not records
#[test]
fn claude_subagents_empty_for_missing_folder_or_invalid_records() {
    let _g = lock_test();
    let s = TempSession::new();
    assert_eq!(
        ids(&s.path.parent().unwrap().join("none.jsonl"), true),
        Vec::<String>::new()
    );
    fs::write(s.dir.join("agent-x.meta.json"), "{ torn").unwrap();
    fs::write(s.dir.join("agent-x.jsonl"), "not json\n").unwrap();
    assert_eq!(ids(&s.path, true), Vec::<String>::new());
}

// ---------------------------------------------------------------------------
// describe("subagentDetails") — 1 test
// ---------------------------------------------------------------------------

// 15. answers for the agents asked about
#[test]
fn subagent_details_answers_for_requested_agents() {
    let _g = lock_test();
    let s = TempSession::new();
    s.agent_opts(
        "a1",
        Some("Review the parser"),
        Some("reviewer"),
        None,
        Some(&[(1, 10), (2, 30)]),
    );
    s.agent("a2");
    let got = subagent_details(&s.path, ["a1", "gone"]);
    let pairs: Vec<(String, SubagentDetail)> = got.into_iter().collect();
    assert_eq!(
        pairs,
        vec![(
            "a1".into(),
            SubagentDetail {
                title: Some("Review the parser".into()),
                agent: Some("reviewer".into()),
            }
        )]
    );
}

// ---------------------------------------------------------------------------
// describe("backgroundAgentDetail") — 18 tests
// ---------------------------------------------------------------------------

// 16. reads bounded running agent content
#[test]
fn background_agent_detail_reads_bounded_running_agent_content() {
    let _g = lock_test();
    let s = TempSession::new();
    let file = s.agent_opts(
        "a1",
        Some("Review the parser"),
        Some("reviewer"),
        None,
        Some(&[]),
    );
    let content = [
        own_entry(
            json!({
                "type": "user",
                "timestamp": at(1),
                "message": { "role": "user", "content": "Review src/parser.ts for off-by-one errors" }
            })
            .as_object()
            .unwrap()
            .clone(),
            "a1",
        ),
        assistant_entry(
            2,
            json!([
                { "type": "thinking", "thinking": "private", "signature": "x" },
                { "type": "text", "text": "Reading the parser first." },
                { "type": "tool_use", "id": "t1", "name": "Read", "input": { "file_path": "src/parser.ts" } }
            ]),
            None,
        ),
        own_entry(
            json!({
                "type": "user",
                "timestamp": at(2),
                "message": { "role": "user", "content": [{ "type": "tool_result", "tool_use_id": "t1", "content": "export function parse() {}" }] }
            })
            .as_object()
            .unwrap()
            .clone(),
            "a1",
        ),
        own_entry(
            json!({
                "type": "user",
                "timestamp": at(3),
                "message": { "role": "user", "content": "Also check the lexer" }
            })
            .as_object()
            .unwrap()
            .clone(),
            "a1",
        ),
        assistant_entry(
            3,
            json!([
                { "type": "text", "text": "The lexer is fine." },
                { "type": "tool_use", "id": "t2", "name": "Grep", "input": {} }
            ]),
            None,
        ),
    ]
    .join("");
    fs::write(&file, content).unwrap();
    assert_eq!(
        detail_of(&s.path, "a1"),
        BackgroundAgentDetailData {
            agent_id: "a1".into(),
            session_id: SESSION_ID.into(),
            title: Some("Review the parser".into()),
            agent: Some("reviewer".into()),
            prompt: Some("Review src/parser.ts for off-by-one errors".into()),
            events: vec![
                DetailEvent {
                    kind: DetailEventKind::Text,
                    text: "Reading the parser first.".into(),
                    at: Some(at(2)),
                },
                DetailEvent {
                    kind: DetailEventKind::Tool,
                    text: r#"Read {"file_path":"src/parser.ts"}"#.into(),
                    at: Some(at(2)),
                },
                DetailEvent {
                    kind: DetailEventKind::Text,
                    text: "The lexer is fine.".into(),
                    at: Some(at(3)),
                },
                DetailEvent {
                    kind: DetailEventKind::Tool,
                    text: "Grep {}".into(),
                    at: Some(at(3)),
                },
            ],
            truncated: false,
            incomplete: false,
            limits: DETAIL_LIMITS,
        }
    );
    s.bash("b1", 4, Some("Run the suite"), None);
    let kinds: Vec<(String, Option<DetailKind>)> =
        claude_subagents(&s.path, true, now_const(), None)
            .into_iter()
            .map(|t| (t.id, t.detail_kind))
            .collect();
    assert_eq!(
        kinds,
        vec![
            ("a1".into(), Some(DetailKind::ClaudeSubagent)),
            ("b1".into(), None),
        ]
    );
    s.agent_opts("a2", None, None, None, Some(&[]));
    let d2 = detail_of(&s.path, "a2");
    assert_eq!(d2.prompt, None);
    assert!(d2.events.is_empty());
    assert!(!d2.truncated);
    assert!(!d2.incomplete);
}

// 17. partial and oversized records report incomplete
#[test]
fn background_agent_detail_partial_and_oversized_records_report_incomplete() {
    let _g = lock_test();
    let s = TempSession::new();
    let file = s.agent_opts("a1", None, None, None, Some(&[]));
    let torn = assistant_entry(5, json!([{ "type": "text", "text": "torn" }]), None);
    let content = [
        own_entry(
            json!({ "type": "user", "timestamp": at(1), "message": { "role": "user", "content": "go" } })
                .as_object()
                .unwrap()
                .clone(),
            "a1",
        ),
        assistant_entry(2, json!([{ "type": "text", "text": "first" }]), None),
        assistant_entry(3, json!([{ "type": "text", "text": "x".repeat(70_000) }]), None),
        "not a record\n".to_string(),
        assistant_entry(4, json!([{ "type": "text", "text": "second" }]), None),
        torn[..torn.len() - 20].to_string(),
    ]
    .join("");
    fs::write(&file, content).unwrap();
    let d = detail_of(&s.path, "a1");
    assert_eq!(d.prompt.as_deref(), Some("go"));
    assert_eq!(
        d.events.iter().map(|e| e.text.as_str()).collect::<Vec<_>>(),
        vec!["first", "second"]
    );
    assert!(!d.truncated);
    assert!(d.incomplete);

    fs::write(s.dir.join("agent-a1.meta.json"), "{ torn").unwrap();
    assert_eq!(
        background_agent_detail(&s.path, "a1"),
        BackgroundAgentDetailResult::Refusal {
            refusal: DetailRefusal::NotFound
        }
    );
    fs::write(
        s.dir.join("agent-a1.meta.json"),
        serde_json::to_string(
            &json!({ "agentType": "reviewer", "description": "x".repeat(70_000) }),
        )
        .unwrap(),
    )
    .unwrap();
    assert_eq!(
        background_agent_detail(&s.path, "a1"),
        BackgroundAgentDetailResult::Refusal {
            refusal: DetailRefusal::NotFound
        }
    );
}

// 18. head and tail budgets never overlap or exceed limits
#[test]
fn background_agent_detail_head_and_tail_budgets_never_overlap_or_exceed() {
    let _g = lock_test();
    let s = TempSession::new();
    let file = s.agent_opts("a1", None, None, None, Some(&[]));
    let prompt = own_entry(
        json!({ "type": "user", "timestamp": at(0), "message": { "role": "user", "content": "the dispatch" } })
            .as_object()
            .unwrap()
            .clone(),
        "a1",
    );
    let record = |idx: i64| {
        assistant_entry(
            idx,
            json!([{ "type": "text", "text": format!("e{idx}") }]),
            Some(&"p".repeat(4000)),
        )
    };
    let index_of = |ev: &DetailEvent| ev.text[1..].parse::<usize>().unwrap();
    let mut big = prompt.clone();
    for i in 1..=100 {
        big.push_str(&record(i));
    }
    fs::write(&file, big).unwrap();
    let large = detail_of(&s.path, "a1");
    assert_eq!(large.prompt.as_deref(), Some("the dispatch"));
    assert!(large.truncated);
    let indexes: Vec<usize> = large.events.iter().map(index_of).collect();
    let unique: HashSet<usize> = indexes.iter().copied().collect();
    assert_eq!(unique.len(), indexes.len());
    let mut sorted = indexes.clone();
    sorted.sort();
    assert_eq!(indexes, sorted);
    let gap = indexes
        .windows(2)
        .position(|w| w[1] != w[0] + 1)
        .map(|p| p + 1)
        .unwrap();
    assert!(gap > 0);
    assert_eq!(indexes[0], 1);
    assert_eq!(*indexes.last().unwrap(), 100);
    assert_eq!(indexes[..gap], (1..=gap).collect::<Vec<_>>());
    assert!(gap * 4096 <= 64 * 1024);
    assert!((100 - indexes[gap] + 1) * 4096 <= DETAIL_LIMITS.max_read_bytes - 64 * 1024);

    let (_d, spans, size, total) = reading(&s.path);
    assert!(size > DETAIL_LIMITS.max_read_bytes as u64);
    assert_eq!(total, DETAIL_LIMITS.max_read_bytes as u64);
    assert_eq!(spans[0].0, 0);
    assert_eq!(spans.last().unwrap().1, size);
    for w in spans.windows(2) {
        assert!(w[1].0 >= w[0].1);
    }

    fs::write(&file, filled(&prompt, DETAIL_LIMITS.max_read_bytes)).unwrap();
    let (at_d, _, at_sz, at_tot) = reading(&s.path);
    assert_eq!(
        (at_sz, at_tot, at_d.truncated),
        (
            DETAIL_LIMITS.max_read_bytes as u64,
            DETAIL_LIMITS.max_read_bytes as u64,
            false
        )
    );

    fs::write(&file, filled(&prompt, DETAIL_LIMITS.max_read_bytes + 1)).unwrap();
    let (over_d, _, over_sz, over_tot) = reading(&s.path);
    assert_eq!(
        (over_sz, over_tot, over_d.truncated),
        (
            (DETAIL_LIMITS.max_read_bytes + 1) as u64,
            DETAIL_LIMITS.max_read_bytes as u64,
            true
        )
    );
    assert_eq!(over_d.prompt.as_deref(), Some("the dispatch"));

    let mut forty = prompt.clone();
    for i in 1..=40 {
        forty.push_str(&record(i));
    }
    fs::write(&file, forty).unwrap();
    let whole = detail_of(&s.path, "a1");
    assert_eq!(
        whole.events.iter().map(index_of).collect::<Vec<_>>(),
        (1..=40).collect::<Vec<_>>()
    );
    assert!(!whole.truncated);
    assert!(!whole.incomplete);

    let mut two_hundred = prompt.clone();
    for i in 1..=200 {
        two_hundred.push_str(&assistant_entry(
            i,
            json!([{ "type": "text", "text": format!("e{i}") }]),
            None,
        ));
    }
    fs::write(&file, two_hundred).unwrap();
    let capped = detail_of(&s.path, "a1");
    assert_eq!(capped.events.len(), DETAIL_LIMITS.max_events);
    assert_eq!(
        capped.events.iter().map(index_of).collect::<Vec<_>>(),
        ((200 - DETAIL_LIMITS.max_events + 1)..=200).collect::<Vec<_>>()
    );
    assert!(capped.truncated);

    let mut big_text = prompt.clone();
    for i in 1..=10 {
        big_text.push_str(&assistant_entry(
            i,
            json!([{ "type": "text", "text": format!("{i}:{}", "t".repeat(20 * 1024)) }]),
            None,
        ));
    }
    fs::write(&file, big_text).unwrap();
    let budgeted = detail_of(&s.path, "a1");
    let total_bytes: usize = budgeted.events.iter().map(|e| e.text.len()).sum::<usize>()
        + budgeted.prompt.as_deref().map_or(0, str::len);
    assert!(total_bytes <= DETAIL_LIMITS.max_output_bytes);
    let prefixes: Vec<&str> = budgeted
        .events
        .iter()
        .map(|e| e.text.split(':').next().unwrap())
        .collect();
    assert_eq!(prefixes, vec!["5", "6", "7", "8", "9", "10"]);
    assert!(
        budgeted
            .events
            .iter()
            .all(|e| e.text.ends_with(&"t".repeat(20 * 1024)))
    );
    assert_eq!(budgeted.prompt.as_deref(), Some("the dispatch"));
    assert!(budgeted.truncated);
    assert!(!budgeted.incomplete);
}

// 19. rejects traversal and symlink escapes
#[test]
fn background_agent_detail_rejects_traversal_and_symlink_escapes() {
    let _g = lock_test();
    let s = TempSession::new();
    s.agent_opts("a1", Some("inside"), None, None, Some(&[(1, 10), (2, 20)]));
    let long_bad = "x".repeat(129);
    for id in [
        "",
        "..",
        "x/../../../secret",
        "a/b",
        "/etc/passwd",
        "a b",
        "a\0b",
        long_bad.as_str(),
    ] {
        assert!(!valid_detail_id(id), "expected invalid id: {id:?}");
        assert_eq!(
            background_agent_detail(&s.path, id),
            BackgroundAgentDetailResult::Refusal {
                refusal: DetailRefusal::Unavailable
            }
        );
    }
    assert!(valid_detail_id(&"x".repeat(128)));

    let outside = make_temp_dir("ovis-subagents-outside");
    fs::write(
        outside.join("agent-l1.meta.json"),
        serde_json::to_string(&json!({ "agentType": "x", "description": "outside" })).unwrap(),
    )
    .unwrap();
    fs::write(
        outside.join("agent-l1.jsonl"),
        json_line(&json!({ "type": "user", "message": { "content": "secret" } })),
    )
    .unwrap();
    symlink(
        outside.join("agent-l1.meta.json"),
        s.dir.join("agent-l1.meta.json"),
    )
    .unwrap();
    symlink(outside.join("agent-l1.jsonl"), s.dir.join("agent-l1.jsonl")).unwrap();
    assert_eq!(
        background_agent_detail(&s.path, "l1"),
        BackgroundAgentDetailResult::Refusal {
            refusal: DetailRefusal::NotFound
        }
    );

    symlink(
        s.dir.join("agent-a1.meta.json"),
        s.dir.join("agent-l2.meta.json"),
    )
    .unwrap();
    symlink(s.dir.join("agent-a1.jsonl"), s.dir.join("agent-l2.jsonl")).unwrap();
    assert_eq!(
        background_agent_detail(&s.path, "l2"),
        BackgroundAgentDetailResult::Refusal {
            refusal: DetailRefusal::NotFound
        }
    );
    assert_eq!(
        background_agent_detail(&s.path, "gone"),
        BackgroundAgentDetailResult::Refusal {
            refusal: DetailRefusal::NotFound
        }
    );

    let a1_file = s.dir.join("agent-a1.jsonl");
    fs::set_permissions(&a1_file, fs::Permissions::from_mode(0o000)).unwrap();
    let res = background_agent_detail(&s.path, "a1");
    fs::set_permissions(&a1_file, fs::Permissions::from_mode(0o644)).unwrap();
    assert_eq!(
        res,
        BackgroundAgentDetailResult::Refusal {
            refusal: DetailRefusal::Unavailable
        }
    );

    let other = TempSession::new();
    other.agent_opts("b1", Some("theirs"), None, None, Some(&[(1, 10)]));
    assert_eq!(
        background_agent_detail(&s.path, "b1"),
        BackgroundAgentDetailResult::Refusal {
            refusal: DetailRefusal::NotFound
        }
    );
    assert_eq!(
        detail_of(&other.path, "b1").title.as_deref(),
        Some("theirs")
    );

    let project = s.path.parent().unwrap();
    let linked_session = project.join("22222222-2222-4222-8222-222222222222");
    let linked_parent = project.join("22222222-2222-4222-8222-222222222222.jsonl");
    fs::write(
        &linked_parent,
        json_line(&json!({ "type": "user", "message": { "content": "go" } })),
    )
    .unwrap();
    fs::create_dir(&linked_session).unwrap();
    symlink(&other.dir, linked_session.join("subagents")).unwrap();
    assert_eq!(
        background_agent_detail(&linked_parent, "b1"),
        BackgroundAgentDetailResult::Refusal {
            refusal: DetailRefusal::Unavailable
        }
    );

    let linked_transcript = project.join("33333333-3333-4333-8333-333333333333.jsonl");
    symlink(&s.path, &linked_transcript).unwrap();
    assert_eq!(
        background_agent_detail(&linked_transcript, "a1"),
        BackgroundAgentDetailResult::Refusal {
            refusal: DetailRefusal::Unavailable
        }
    );

    let none_path = project.join("none.jsonl");
    assert_eq!(
        background_agent_detail(&none_path, "a1"),
        BackgroundAgentDetailResult::Refusal {
            refusal: DetailRefusal::Unavailable
        }
    );
    fs::write(&none_path, "").unwrap();
    assert_eq!(
        background_agent_detail(&none_path, "a1"),
        BackgroundAgentDetailResult::Refusal {
            refusal: DetailRefusal::NotFound
        }
    );

    let _ = fs::remove_dir_all(&outside);
}

// 20. counts and titles nothing through a subagents or session folder that is a link to another session's (#3348)
#[test]
fn background_agent_detail_counts_and_titles_nothing_through_linked_folders() {
    let _g = lock_test();
    let s = TempSession::new();
    s.agent("a1");
    assert_eq!(
        claude_subagent_state(&s.path, true, now_const(), None, None).running,
        1
    );
    let project = s.path.parent().unwrap();
    let s2_dir = project.join("22222222-2222-4222-8222-222222222222");
    fs::create_dir(&s2_dir).unwrap();
    let via_subagents = project.join("22222222-2222-4222-8222-222222222222.jsonl");
    fs::write(
        &via_subagents,
        json_line(&json!({ "type": "user", "timestamp": at(0), "message": { "role": "user", "content": "go" } })),
    )
    .unwrap();
    symlink(&s.dir, s2_dir.join("subagents")).unwrap();

    let via_session = project.join("33333333-3333-4333-8333-333333333333.jsonl");
    fs::write(
        &via_session,
        json_line(&json!({ "type": "user", "timestamp": at(0), "message": { "role": "user", "content": "go" } })),
    )
    .unwrap();
    symlink(
        project.join(SESSION_ID),
        project.join("33333333-3333-4333-8333-333333333333"),
    )
    .unwrap();

    for parent in [&via_subagents, &via_session] {
        let st = claude_subagent_state(parent, true, now_const(), None, None);
        assert!(st.tasks.is_empty());
        assert_eq!(st.running, 0);
        assert!(subagent_details(parent, ["a1"]).is_empty());
    }
}

struct SwapOnOpen {
    #[allow(clippy::type_complexity)]
    predicate: Box<dyn Fn(&Path, usize) -> bool + Send + Sync>,
    action: Box<dyn Fn() + Send + Sync>,
    opens: AtomicUsize,
    acted: AtomicBool,
}

impl DetailIoHooks for SwapOnOpen {
    fn open_file(&self, path: &Path, flags: i32) -> io::Result<File> {
        let idx = self.opens.fetch_add(1, Ordering::Relaxed);
        if !self.acted.load(Ordering::Relaxed) && (self.predicate)(path, idx) {
            self.acted.store(true, Ordering::Relaxed);
            (self.action)();
        }
        OpenOptions::new().read(true).custom_flags(flags).open(path)
    }

    fn read_at(&self, file: &File, buf: &mut [u8], offset: u64) -> io::Result<usize> {
        file.read_at(buf, offset)
    }
}

// 21. lists and titles nothing of a folder swapped for a link to another session's while it is opened (#3348)
#[test]
fn background_agent_detail_lists_and_titles_nothing_of_swapped_folder() {
    let _g = lock_test();
    let s = TempSession::new();
    let project = s.path.parent().unwrap();
    let session_dir = project.join(SESSION_ID);
    let subagents = s.dir.clone();
    s.agent_opts("a1", Some("inside"), None, None, Some(&[(1, 10)]));

    let outside = make_temp_dir("ovis-subagents-swap");
    let outside_session = outside.join(SESSION_ID);
    let outside_sub = outside_session.join("subagents");
    fs::create_dir_all(&outside_sub).unwrap();
    for id in ["a1", "o1"] {
        fs::write(
            outside_sub.join(format!("agent-{id}.meta.json")),
            serde_json::to_string(&json!({ "agentType": "x", "description": "outside title", "toolUseId": format!("toolu_{id}") })).unwrap(),
        )
        .unwrap();
        fs::write(
            outside_sub.join(format!("agent-{id}.jsonl")),
            own_entry(
                json!({ "type": "user", "timestamp": at(1), "message": { "role": "user", "content": "outside" } })
                    .as_object()
                    .unwrap()
                    .clone(),
                id,
            ),
        )
        .unwrap();
    }

    let restore = || {
        for folder in [&subagents, &session_dir] {
            if fs::symlink_metadata(folder)
                .map(|m| m.file_type().is_symlink())
                .unwrap_or(false)
            {
                let _ = fs::remove_file(folder);
                let moved = PathBuf::from(format!("{}.moved", folder.display()));
                let _ = fs::rename(&moved, folder);
            }
        }
    };

    for (folder, target) in [
        (subagents.clone(), outside_sub.clone()),
        (session_dir.clone(), outside_session.clone()),
    ] {
        for read_kind in ["list", "titles"] {
            forget_subagents();
            let f_clone = folder.clone();
            let t_clone = target.clone();
            let hook = Arc::new(SwapOnOpen {
                predicate: Box::new(|_, idx| idx == 0),
                action: Box::new(move || {
                    let moved = PathBuf::from(format!("{}.moved", f_clone.display()));
                    fs::rename(&f_clone, &moved).unwrap();
                    symlink(&t_clone, &f_clone).unwrap();
                }),
                opens: AtomicUsize::new(0),
                acted: AtomicBool::new(false),
            });
            set_detail_io_hooks(Some(hook.clone()));
            let out = if read_kind == "list" {
                serde_json::to_string(
                    &claude_subagent_state(&s.path, true, now_const(), None, None).tasks,
                )
                .unwrap()
            } else {
                serde_json::to_string(&subagent_details(&s.path, ["a1", "o1"])).unwrap()
            };
            set_detail_io_hooks(None);
            restore();
            assert!(hook.acted.load(Ordering::Relaxed));
            assert!(!out.contains("outside"));
            assert!(!out.contains("o1"));
        }
    }

    forget_subagents();
    let titles: Vec<String> = claude_subagent_state(&s.path, true, now_const(), None, None)
        .tasks
        .into_iter()
        .map(|t| t.title)
        .collect();
    assert_eq!(titles, vec!["inside"]);
    let _ = fs::remove_dir_all(&outside);
}

// 22. counts nothing of a session folder moved and replaced with a link to it once its listing is kept (#3348)
#[test]
fn background_agent_detail_counts_nothing_of_moved_session_folder_replaced_with_link() {
    let _g = lock_test();
    let s = TempSession::new();
    let session_dir = s.path.parent().unwrap().join(SESSION_ID);
    s.agent("a1");
    assert_eq!(
        claude_subagent_state(&s.path, true, now_const(), None, None).running,
        1
    );
    let moved = PathBuf::from(format!("{}.moved", session_dir.display()));
    fs::rename(&session_dir, &moved).unwrap();
    symlink(&moved, &session_dir).unwrap();
    let st = claude_subagent_state(&s.path, true, now_const(), None, None);
    assert!(st.tasks.is_empty());
    assert_eq!(st.running, 0);
}

// 23. reads no meta file swapped for a FIFO/special file before its open, and does not wait on it
#[test]
fn background_agent_detail_reads_no_meta_swapped_for_special_file() {
    let _g = lock_test();
    let s = TempSession::new();
    let meta = s.dir.join("agent-a1.meta.json");
    for read_kind in ["titles", "list"] {
        forget_subagents();
        let _ = fs::remove_file(&meta);
        s.agent("a1");
        let meta_clone = meta.clone();
        let listener_holder: Arc<Mutex<Option<UnixListener>>> = Arc::new(Mutex::new(None));
        let lh_clone = Arc::clone(&listener_holder);
        let hook = Arc::new(SwapOnOpen {
            predicate: Box::new(|p, _| p.to_string_lossy().ends_with("agent-a1.meta.json")),
            action: Box::new(move || {
                let _ = fs::remove_file(&meta_clone);
                let sock = UnixListener::bind(&meta_clone).unwrap();
                *lh_clone.lock().unwrap() = Some(sock);
            }),
            opens: AtomicUsize::new(0),
            acted: AtomicBool::new(false),
        });
        set_detail_io_hooks(Some(hook.clone()));
        let empty = if read_kind == "list" {
            claude_subagent_state(&s.path, true, now_const(), None, None)
                .tasks
                .is_empty()
        } else {
            subagent_details(&s.path, ["a1"]).is_empty()
        };
        set_detail_io_hooks(None);
        drop(listener_holder);
        let _ = fs::remove_file(&meta);
        assert!(hook.acted.load(Ordering::Relaxed));
        assert!(empty);
    }
}

// 24. reads no transcript swapped for a FIFO/special file before its open, and does not wait on it (#3363)
#[test]
fn background_agent_detail_reads_no_transcript_swapped_for_special_file() {
    let _g = lock_test();
    let s = TempSession::new();
    let file = s.agent("a1");
    let file_clone = file.clone();
    let listener_holder: Arc<Mutex<Option<UnixListener>>> = Arc::new(Mutex::new(None));
    let lh_clone = Arc::clone(&listener_holder);
    let hook = Arc::new(SwapOnOpen {
        predicate: Box::new(|p, _| p.to_string_lossy().ends_with("agent-a1.jsonl")),
        action: Box::new(move || {
            let _ = fs::remove_file(&file_clone);
            let sock = UnixListener::bind(&file_clone).unwrap();
            *lh_clone.lock().unwrap() = Some(sock);
        }),
        opens: AtomicUsize::new(0),
        acted: AtomicBool::new(false),
    });
    set_detail_io_hooks(Some(hook.clone()));
    let tasks = claude_subagent_state(&s.path, true, now_const(), None, None).tasks;
    set_detail_io_hooks(None);
    drop(listener_holder);
    assert!(hook.acted.load(Ordering::Relaxed));
    assert!(tasks.is_empty());
}

// 25. reads no transcript replaced before its open: a link, even to itself, or another file (#3363)
#[test]
fn background_agent_detail_reads_no_transcript_replaced_before_open() {
    let _g = lock_test();
    let s = TempSession::new();
    let outside = make_temp_dir("ovis-subagents-link");
    let elsewhere = outside.join("agent-a1.jsonl");
    let ended = own_entry(
        json!({
            "type": "assistant",
            "timestamp": at(30),
            "message": { "id": "m30", "model": "outside-model", "stop_reason": "end_turn", "content": [] }
        })
        .as_object()
        .unwrap()
        .clone(),
        "a1",
    );
    fs::write(&elsewhere, &ended).unwrap();

    for (case_idx, nth) in [(0usize, 1usize), (1, 1), (2, 1), (3, 2)] {
        forget_subagents();
        let file = s.dir.join("agent-a1.jsonl");
        let aside = PathBuf::from(format!("{}.aside", file.display()));
        let _ = fs::remove_file(&file);
        let _ = fs::remove_file(&aside);
        s.agent("a1");

        let seen = Arc::new(AtomicUsize::new(0));
        let seen_c = Arc::clone(&seen);
        let f_c = file.clone();
        let e_c = elsewhere.clone();
        let ended_c = ended.clone();
        let hook = Arc::new(SwapOnOpen {
            predicate: Box::new(move |p, _| {
                if p.to_string_lossy().ends_with("/agent-a1.jsonl") {
                    seen_c.fetch_add(1, Ordering::Relaxed) + 1 == nth
                } else {
                    false
                }
            }),
            action: Box::new(move || match case_idx {
                0 | 3 => {
                    fs::remove_file(&f_c).unwrap();
                    symlink(&e_c, &f_c).unwrap();
                }
                1 => {
                    let a = PathBuf::from(format!("{}.aside", f_c.display()));
                    fs::rename(&f_c, &a).unwrap();
                    symlink(&a, &f_c).unwrap();
                }
                _ => {
                    let newf = PathBuf::from(format!("{}.new", f_c.display()));
                    fs::write(&newf, &ended_c).unwrap();
                    fs::rename(&newf, &f_c).unwrap();
                }
            }),
            opens: AtomicUsize::new(0),
            acted: AtomicBool::new(false),
        });
        set_detail_io_hooks(Some(hook.clone()));
        let tasks = claude_subagent_state(&s.path, true, now_const(), None, None).tasks;
        set_detail_io_hooks(None);
        let said = serde_json::to_string(&tasks).unwrap();
        assert!(hook.acted.load(Ordering::Relaxed));
        assert!(!said.contains(&at(30)));
        if nth == 1 {
            assert!(tasks.is_empty());
        } else {
            assert_eq!(
                tasks.iter().map(|t| t.status).collect::<Vec<_>>(),
                vec![TaskStatus::Running]
            );
        }
    }
    let _ = fs::remove_dir_all(&outside);
}

// 26. reads nothing of a folder swapped for a link to another session's after its listing (#3363)
#[test]
fn background_agent_detail_reads_nothing_of_folder_swapped_after_listing() {
    let _g = lock_test();
    let s = TempSession::new();
    let session_dir = s.path.parent().unwrap().join(SESSION_ID);
    let subagents = s.dir.clone();
    let outside = make_temp_dir("ovis-subagents-after");
    let outside_session = outside.join(SESSION_ID);
    let outside_sub = outside_session.join("subagents");
    fs::create_dir_all(&outside_sub).unwrap();
    fs::write(
        outside_sub.join("agent-a1.meta.json"),
        serde_json::to_string(
            &json!({ "agentType": "x", "description": "outside title", "toolUseId": "toolu_a1" }),
        )
        .unwrap(),
    )
    .unwrap();
    fs::write(
        outside_sub.join("agent-a1.jsonl"),
        own_entry(
            json!({
                "type": "assistant",
                "timestamp": at(30),
                "message": { "id": "m30", "model": "outside-model", "stop_reason": "end_turn", "content": [] }
            })
            .as_object()
            .unwrap()
            .clone(),
            "a1",
        ),
    )
    .unwrap();
    s.agent_opts("a1", Some("inside"), None, None, Some(&[(1, 10)]));

    let restore = || {
        for folder in [&subagents, &session_dir] {
            if fs::symlink_metadata(folder)
                .map(|m| m.file_type().is_symlink())
                .unwrap_or(false)
            {
                let _ = fs::remove_file(folder);
                let moved = PathBuf::from(format!("{}.moved", folder.display()));
                let _ = fs::rename(&moved, folder);
            }
        }
    };

    for (folder, target) in [
        (subagents.clone(), outside_sub.clone()),
        (session_dir.clone(), outside_session.clone()),
    ] {
        forget_subagents();
        let f_c = folder.clone();
        let t_c = target.clone();
        let hook = Arc::new(SwapOnOpen {
            predicate: Box::new(|p, _| p.to_string_lossy().ends_with("/agent-a1.jsonl")),
            action: Box::new(move || {
                let moved = PathBuf::from(format!("{}.moved", f_c.display()));
                fs::rename(&f_c, &moved).unwrap();
                symlink(&t_c, &f_c).unwrap();
            }),
            opens: AtomicUsize::new(0),
            acted: AtomicBool::new(false),
        });
        set_detail_io_hooks(Some(hook.clone()));
        let tasks = claude_subagent_state(&s.path, true, now_const(), None, None).tasks;
        set_detail_io_hooks(None);
        restore();
        let said = serde_json::to_string(&tasks).unwrap();
        assert!(hook.acted.load(Ordering::Relaxed));
        assert!(!said.contains("outside"));
        assert!(!said.contains(&at(30)));
    }
    forget_subagents();
    let titles: Vec<String> = claude_subagent_state(&s.path, true, now_const(), None, None)
        .tasks
        .into_iter()
        .map(|t| t.title)
        .collect();
    assert_eq!(titles, vec!["inside"]);
    let _ = fs::remove_dir_all(&outside);
}

// 27. reads no file whose identity is the one looked at only once rounded to a number (#3363)
#[test]
fn background_agent_detail_reads_no_file_with_mismatched_exact_identity() {
    let _g = lock_test();
    let s = TempSession::new();
    let file = s.agent("a1");
    let mut seen = plain(&file, None).unwrap();
    // Simulate BigInt/64-bit inode mismatch (2^53 + 1 vs 2^53)
    seen.exact = format!("0:{}", (1u64 << 53) + 1);
    let read = read_lines(&file, 0, &seen, seen.size as usize, |_, _| {}, false);
    assert_eq!(read.offset, 0);
    assert!(!read.skipping);
    assert!(read.more);
    assert!(read.failed);
}

// 28. lists afresh after a folder swapped while it was read by its path, and skips none of its agents as old (#3363)
#[test]
fn background_agent_detail_lists_afresh_after_folder_swap_and_restoration() {
    let _g = lock_test();
    let s = TempSession::new();
    let subagents = s.dir.clone();
    s.agent_opts("a1", Some("inside"), None, None, Some(&[(1, 10)]));
    let outside = make_temp_dir("ovis-subagents-stale");
    let outside_sub = outside.join("subagents");
    fs::create_dir(&outside_sub).unwrap();
    fs::write(
        outside_sub.join("agent-a1.meta.json"),
        serde_json::to_string(
            &json!({ "agentType": "x", "description": "outside title", "toolUseId": "toolu_a1" }),
        )
        .unwrap(),
    )
    .unwrap();
    let old = outside_sub.join("agent-a1.jsonl");
    fs::write(
        &old,
        own_entry(
            json!({ "type": "user", "timestamp": at(1), "message": { "role": "user", "content": "outside" } })
                .as_object()
                .unwrap()
                .clone(),
            "a1",
        ),
    )
    .unwrap();
    set_mtime_ms(&old, now_const() - 48 * 60 * 60 * 1000);

    let sub_c = subagents.clone();
    let out_c = outside_sub.clone();
    let hook = Arc::new(SwapOnOpen {
        predicate: Box::new(|p, _| p.to_string_lossy().ends_with("agent-a1.jsonl")),
        action: Box::new(move || {
            let moved = PathBuf::from(format!("{}.moved", sub_c.display()));
            fs::rename(&sub_c, &moved).unwrap();
            symlink(&out_c, &sub_c).unwrap();
        }),
        opens: AtomicUsize::new(0),
        acted: AtomicBool::new(false),
    });
    set_detail_io_hooks(Some(hook.clone()));
    let first: Vec<String> = claude_subagent_state(&s.path, true, now_const(), None, None)
        .tasks
        .into_iter()
        .map(|t| t.title)
        .collect();
    set_detail_io_hooks(None);
    fs::remove_file(&subagents).unwrap();
    fs::rename(
        PathBuf::from(format!("{}.moved", subagents.display())),
        &subagents,
    )
    .unwrap();
    let next: Vec<String> = claude_subagent_state(&s.path, true, now_const(), None, None)
        .tasks
        .into_iter()
        .map(|t| t.title)
        .collect();
    assert!(hook.acted.load(Ordering::Relaxed));
    assert!(first.is_empty());
    assert_eq!(next, vec!["inside"]);
    let _ = fs::remove_dir_all(&outside);
}

// 29. an unreadable dispatch is no prompt, and no later instruction is taken for it
#[test]
fn background_agent_detail_unreadable_dispatch_is_no_prompt() {
    let _g = lock_test();
    let s = TempSession::new();
    let file = s.agent_opts("a1", None, None, None, Some(&[]));
    let later = own_entry(
        json!({ "type": "user", "timestamp": at(3), "message": { "role": "user", "content": "a later instruction" } })
            .as_object()
            .unwrap()
            .clone(),
        "a1",
    );
    let oversized = own_entry(
        json!({ "type": "user", "timestamp": at(1), "message": { "role": "user", "content": "x".repeat(70_000) } })
            .as_object()
            .unwrap()
            .clone(),
        "a1",
    );
    for first in [
        oversized,
        "{ torn dispatch\n".to_string(),
        "[1]\n".to_string(),
    ] {
        fs::write(
            &file,
            format!(
                "{first}{}{later}",
                assistant_entry(2, json!([{ "type": "text", "text": "working" }]), None)
            ),
        )
        .unwrap();
        let d = detail_of(&s.path, "a1");
        assert_eq!(d.prompt, None);
        assert_eq!(
            d.events.iter().map(|e| e.text.as_str()).collect::<Vec<_>>(),
            vec!["working"]
        );
        assert!(d.incomplete);
    }

    let meta_user = own_entry(
        json!({ "type": "user", "isMeta": true, "timestamp": at(0), "message": { "role": "user", "content": "caveat" } })
            .as_object()
            .unwrap()
            .clone(),
        "a1",
    );
    let real_dispatch = own_entry(
        json!({ "type": "user", "timestamp": at(1), "message": { "role": "user", "content": "the dispatch" } })
            .as_object()
            .unwrap()
            .clone(),
        "a1",
    );
    fs::write(&file, format!("{meta_user}{real_dispatch}{later}")).unwrap();
    let d2 = detail_of(&s.path, "a1");
    assert_eq!(d2.prompt.as_deref(), Some("the dispatch"));
    assert!(!d2.incomplete);

    let huge = own_entry(
        json!({ "type": "user", "timestamp": at(1), "message": { "role": "user", "content": "y".repeat(300_000) } })
            .as_object()
            .unwrap()
            .clone(),
        "a1",
    );
    fs::write(&file, format!("{huge}{later}")).unwrap();
    let d3 = detail_of(&s.path, "a1");
    assert_eq!(d3.prompt, None);
    assert!(d3.events.is_empty());
    assert!(d3.incomplete);
    assert!(d3.truncated);
}

// 30. answers only a file that is this session's agent's own
#[test]
fn background_agent_detail_answers_only_own_session_agent_file() {
    let _g = lock_test();
    let s = TempSession::new();
    let file = s.agent_opts("a1", None, None, None, Some(&[]));
    let dispatch = json!({ "type": "user", "timestamp": at(1), "message": { "role": "user", "content": "secret dispatch" } });
    let cases = [
        json_line(
            &json!({ "isSidechain": true, "sessionId": "22222222-2222-4222-8222-222222222222", "agentId": "a1", "type": "user", "timestamp": at(1), "message": { "role": "user", "content": "secret dispatch" } }),
        ),
        json_line(
            &json!({ "isSidechain": true, "sessionId": SESSION_ID, "agentId": "b9", "type": "user", "timestamp": at(1), "message": { "role": "user", "content": "secret dispatch" } }),
        ),
        json_line(
            &json!({ "isSidechain": false, "sessionId": SESSION_ID, "agentId": "a1", "type": "user", "timestamp": at(1), "message": { "role": "user", "content": "secret dispatch" } }),
        ),
        json_line(&dispatch),
        format!(
            "{}{}",
            own_entry(dispatch.as_object().unwrap().clone(), "a1"),
            json_line(
                &json!({ "isSidechain": true, "sessionId": SESSION_ID, "agentId": "b9", "type": "attachment", "timestamp": at(3) })
            )
        ),
    ];
    for records in cases {
        fs::write(
            &file,
            format!(
                "{records}{}",
                assistant_entry(2, json!([{ "type": "text", "text": "secret prose" }]), None)
            ),
        )
        .unwrap();
        assert_eq!(
            background_agent_detail(&s.path, "a1"),
            BackgroundAgentDetailResult::Refusal {
                refusal: DetailRefusal::NotFound
            }
        );
    }
    fs::write(
        &file,
        own_entry(dispatch.as_object().unwrap().clone(), "a1"),
    )
    .unwrap();
    assert_eq!(
        detail_of(&s.path, "a1").prompt.as_deref(),
        Some("secret dispatch")
    );
    fs::write(
        s.dir.join("agent-a1.meta.json"),
        serde_json::to_string(&json!({ "description": "no type", "toolUseId": "toolu_a1" }))
            .unwrap(),
    )
    .unwrap();
    assert_eq!(
        background_agent_detail(&s.path, "a1"),
        BackgroundAgentDetailResult::Refusal {
            refusal: DetailRefusal::NotFound
        }
    );
    s.bash("b1", 4, Some("Run the suite"), None);
    s.agent_opts("b1", None, None, None, Some(&[]));
    assert!(background_command(&s.path, "b1"));
    assert!(!background_command(&s.path, "a1"));
}

// 31. refuses a folder swapped for a link between the look and the open
#[test]
fn background_agent_detail_refuses_folder_swapped_between_look_and_open() {
    let _g = lock_test();
    let s = TempSession::new();
    let project = s.path.parent().unwrap();
    let session_dir = project.join(SESSION_ID);
    let subagents = s.dir.clone();
    let file = s.agent_opts("a1", Some("inside"), None, None, Some(&[]));
    fs::write(
        &file,
        own_entry(
            json!({ "type": "user", "timestamp": at(1), "message": { "role": "user", "content": "inside dispatch" } })
                .as_object()
                .unwrap()
                .clone(),
            "a1",
        ),
    )
    .unwrap();

    let outside = make_temp_dir("ovis-subagents-swap2");
    let outside_session = outside.join(SESSION_ID);
    let outside_sub = outside_session.join("subagents");
    fs::create_dir_all(&outside_sub).unwrap();
    fs::write(
        outside_sub.join("agent-a1.meta.json"),
        serde_json::to_string(&json!({ "agentType": "x", "description": "outside title" }))
            .unwrap(),
    )
    .unwrap();
    fs::write(
        outside_sub.join("agent-a1.jsonl"),
        own_entry(
            json!({ "type": "user", "timestamp": at(1), "message": { "role": "user", "content": "outside secret" } })
                .as_object()
                .unwrap()
                .clone(),
            "a1",
        ),
    )
    .unwrap();

    let restore = || {
        for folder in [&subagents, &session_dir] {
            if fs::symlink_metadata(folder)
                .map(|m| m.file_type().is_symlink())
                .unwrap_or(false)
            {
                let _ = fs::remove_file(folder);
                let moved = PathBuf::from(format!("{}.moved", folder.display()));
                let _ = fs::rename(&moved, folder);
            }
        }
    };

    assert_eq!(
        detail_of(&s.path, "a1").prompt.as_deref(),
        Some("inside dispatch")
    );

    let swaps: Vec<(bool, PathBuf, PathBuf)> = vec![
        (true, subagents.clone(), outside_sub.clone()),
        (true, session_dir.clone(), outside_session.clone()),
        (false, subagents.clone(), outside_sub.clone()),
        (false, session_dir.clone(), outside_session.clone()),
    ];
    for (first_open, folder, target) in swaps {
        let f_c = folder.clone();
        let t_c = target.clone();
        let hook = Arc::new(SwapOnOpen {
            predicate: Box::new(move |p, idx| {
                if first_open {
                    idx == 0
                } else {
                    p.to_string_lossy().ends_with("agent-a1.jsonl")
                }
            }),
            action: Box::new(move || {
                let moved = PathBuf::from(format!("{}.moved", f_c.display()));
                fs::rename(&f_c, &moved).unwrap();
                symlink(&t_c, &f_c).unwrap();
            }),
            opens: AtomicUsize::new(0),
            acted: AtomicBool::new(false),
        });
        set_detail_io_hooks(Some(hook.clone()));
        let read = background_agent_detail(&s.path, "a1");
        set_detail_io_hooks(None);
        restore();
        assert!(hook.acted.load(Ordering::Relaxed));
        assert!(matches!(read, BackgroundAgentDetailResult::Refusal { .. }));
        assert!(!serde_json::to_string(&read).unwrap().contains("outside"));
    }
    assert_eq!(
        detail_of(&s.path, "a1").prompt.as_deref(),
        Some("inside dispatch")
    );
    let _ = fs::remove_dir_all(&outside);
}

struct ActOnRead {
    target_suffix: String,
    opened: Mutex<HashMap<i32, PathBuf>>,
    acted: AtomicBool,
    action: Box<dyn Fn() -> io::Result<()> + Send + Sync>,
}

impl DetailIoHooks for ActOnRead {
    fn open_file(&self, path: &Path, flags: i32) -> io::Result<File> {
        let f = OpenOptions::new()
            .read(true)
            .custom_flags(flags)
            .open(path)?;
        self.opened
            .lock()
            .unwrap()
            .insert(f.as_raw_fd(), path.to_path_buf());
        Ok(f)
    }

    fn read_at(&self, file: &File, buf: &mut [u8], offset: u64) -> io::Result<usize> {
        let matches = self
            .opened
            .lock()
            .unwrap()
            .get(&file.as_raw_fd())
            .is_some_and(|p| p.to_string_lossy().ends_with(&self.target_suffix));
        if matches && !self.acted.swap(true, Ordering::Relaxed) {
            (self.action)()?;
        }
        file.read_at(buf, offset)
    }
}

// 32. refuses a file moved or replaced while it is read, and a read that fails, as unavailable
#[test]
fn background_agent_detail_refuses_file_moved_replaced_or_read_error() {
    let _g = lock_test();
    let s = TempSession::new();
    let file = s.agent_opts("a1", Some("inside"), None, None, Some(&[]));
    let meta = s.dir.join("agent-a1.meta.json");
    fs::write(
        &file,
        own_entry(
            json!({ "type": "user", "timestamp": at(1), "message": { "role": "user", "content": "inside dispatch" } })
                .as_object()
                .unwrap()
                .clone(),
            "a1",
        ),
    )
    .unwrap();
    let outside = make_temp_dir("ovis-subagents-moved");

    let run_during = |suffix: &str, act: Box<dyn Fn() -> io::Result<()> + Send + Sync>| {
        let hook = Arc::new(ActOnRead {
            target_suffix: suffix.to_string(),
            opened: Mutex::new(HashMap::new()),
            acted: AtomicBool::new(false),
            action: act,
        });
        set_detail_io_hooks(Some(hook.clone()));
        let res = background_agent_detail(&s.path, "a1");
        set_detail_io_hooks(None);
        (hook.acted.load(Ordering::Relaxed), res)
    };

    let f_c = file.clone();
    let o_c = outside.clone();
    let (acted, res) = run_during(
        "agent-a1.jsonl",
        Box::new(move || {
            fs::rename(&f_c, o_c.join("agent-a1.jsonl.moved"))?;
            fs::write(
                &f_c,
                own_entry(
                    json!({ "type": "user", "timestamp": at(1), "message": { "role": "user", "content": "moved" } })
                        .as_object()
                        .unwrap()
                        .clone(),
                    "a1",
                ),
            )?;
            Ok(())
        }),
    );
    assert!(acted);
    assert_eq!(
        res,
        BackgroundAgentDetailResult::Refusal {
            refusal: DetailRefusal::Unavailable
        }
    );
    fs::rename(outside.join("agent-a1.jsonl.moved"), &file).unwrap();

    let m_c = meta.clone();
    let o_c2 = outside.clone();
    let (acted2, res2) = run_during(
        "agent-a1.meta.json",
        Box::new(move || {
            fs::rename(&m_c, o_c2.join("agent-a1.meta.json.moved"))?;
            fs::write(
                &m_c,
                serde_json::to_string(&json!({ "agentType": "x" })).unwrap(),
            )?;
            Ok(())
        }),
    );
    assert!(acted2);
    assert_eq!(
        res2,
        BackgroundAgentDetailResult::Refusal {
            refusal: DetailRefusal::Unavailable
        }
    );
    fs::rename(outside.join("agent-a1.meta.json.moved"), &meta).unwrap();

    for suffix in ["agent-a1.meta.json", "agent-a1.jsonl"] {
        let (a, r) = run_during(
            suffix,
            Box::new(|| Err(io::Error::other("EIO: i/o error, read"))),
        );
        assert!(a);
        assert_eq!(
            r,
            BackgroundAgentDetailResult::Refusal {
                refusal: DetailRefusal::Unavailable
            }
        );
    }

    for folder in [s.dir.parent().unwrap().to_path_buf(), s.dir.clone()] {
        fs::set_permissions(&folder, fs::Permissions::from_mode(0o000)).unwrap();
        let r = background_agent_detail(&s.path, "a1");
        fs::set_permissions(&folder, fs::Permissions::from_mode(0o755)).unwrap();
        assert_eq!(
            r,
            BackgroundAgentDetailResult::Refusal {
                refusal: DetailRefusal::Unavailable
            }
        );
    }

    let claimed = outside.join("claimed.jsonl");
    fs::write(
        &claimed,
        own_entry(
            json!({ "type": "user", "timestamp": at(1), "message": { "role": "user", "content": "linked secret" } })
                .as_object()
                .unwrap()
                .clone(),
            "a1",
        ),
    )
    .unwrap();
    let real_file = PathBuf::from(format!("{}.real", file.display()));
    fs::rename(&file, &real_file).unwrap();
    symlink(&claimed, &file).unwrap();
    let r_link = background_agent_detail(&s.path, "a1");
    fs::remove_file(&file).unwrap();
    fs::rename(&real_file, &file).unwrap();
    assert_eq!(
        r_link,
        BackgroundAgentDetailResult::Refusal {
            refusal: DetailRefusal::NotFound
        }
    );
    assert_eq!(
        detail_of(&s.path, "a1").prompt.as_deref(),
        Some("inside dispatch")
    );
    let _ = fs::remove_dir_all(&outside);
}

// 33. metadata-only details stay unchanged
#[test]
fn background_agent_detail_metadata_only_details_stay_unchanged() {
    let _g = lock_test();
    let s = TempSession::new();
    s.agent_opts(
        "a1",
        Some("Review the parser"),
        Some("reviewer"),
        None,
        Some(&[(1, 10), (2, 30)]),
    );
    let before = subagent_details(&s.path, ["a1"]);
    assert_eq!(
        before
            .iter()
            .map(|(k, v)| (k.as_str(), v.clone()))
            .collect::<Vec<_>>(),
        vec![(
            "a1",
            SubagentDetail {
                title: Some("Review the parser".into()),
                agent: Some("reviewer".into()),
            }
        )]
    );
    let detail = detail_of(&s.path, "a1");
    assert!(!detail.events.is_empty());
    assert_eq!(subagent_details(&s.path, ["a1"]), before);
    let task_val =
        serde_json::to_value(&claude_subagents(&s.path, true, now_const(), None)[0]).unwrap();
    let mut keys: Vec<String> = task_val.as_object().unwrap().keys().cloned().collect();
    keys.sort();
    assert_eq!(
        keys,
        vec![
            "category",
            "detail_kind",
            "ended_at",
            "id",
            "model",
            "started_at",
            "status",
            "title",
            "tokens",
            "tool_calls",
            "turns"
        ]
    );
}

// ---------------------------------------------------------------------------
// describe("taskNotification") — 2 tests
// ---------------------------------------------------------------------------

// 34. does not report a truncated envelope as completed
#[test]
fn task_notification_rejects_truncated_envelope() {
    assert_eq!(
        task_notification(
            r#"<task-notification><task-id>a1</task-id><status>completed</status><summary>Agent "review" finished</summary>"#
        ),
        None
    );
}

// 35. reads a block, its result to the last closing tag
#[test]
fn task_notification_reads_block_and_result_to_last_closing_tag() {
    assert_eq!(
        task_notification(
            "<task-notification>\n<task-id>a</task-id>\n<status>stopped</status>\n<summary>Agent \"x\" was stopped by Claude</summary>\n<result>see </result> here</result>\n</task-notification>"
        ),
        Some(TaskNotification {
            task_id: "a".into(),
            tool_use_id: None,
            status: TerminalStatus::Cancelled,
            summary: r#"Agent "x" was stopped by Claude"#.into(),
            result: "see </result> here".into(),
            agent: true,
        })
    );
    assert_eq!(task_notification("hello"), None);
}
