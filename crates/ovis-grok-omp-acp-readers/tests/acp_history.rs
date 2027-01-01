//! 1:1 port of Ovis `server/acp/history.test.ts`.

use ovis_grok_omp_acp_readers::acp::history::AcpHistory;
use ovis_grok_omp_acp_readers::error::ReaderError;
use ovis_grok_omp_acp_readers::protocol::{ConversationPage, ConversationPart, ToolEdit};
use serde_json::{Value, json};
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};

static COUNTER: AtomicU64 = AtomicU64::new(1);

struct ArchiveFixture {
    root: PathBuf,
    history: AcpHistory,
    seq: u64,
    malformed_rows: usize,
}

impl ArchiveFixture {
    fn new(tag: &str) -> Self {
        let id = COUNTER.fetch_add(1, Ordering::Relaxed);
        let root = std::env::temp_dir().join(format!(
            "ovis-acp-history-test-{tag}-{}-{id}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(&root).unwrap();
        let history = AcpHistory::new(&root);
        let mut fixture = Self {
            root,
            history,
            seq: 0,
            malformed_rows: 0,
        };
        fixture.row(
            "keeper",
            json!({ "method": "_keeper/session", "params": { "sessionId": "child" } }),
        );
        fixture
    }

    fn raw_row(&mut self, dir: &str, raw: &str) {
        self.seq += 1;
        let line = format!(
            "{}\n",
            json!({ "dir": dir, "seq": self.seq, "ts": 1000 + self.seq, "raw": raw })
        );
        let mut f = OpenOptions::new()
            .create(true)
            .append(true)
            .open(self.root.join("archive.jsonl"))
            .unwrap();
        f.write_all(line.as_bytes()).unwrap();
        if self.history.observe_raw_line(&line) {
            self.malformed_rows += 1;
        }
    }

    fn row(&mut self, dir: &str, message: Value) {
        self.raw_row(dir, &message.to_string());
    }

    fn update(&mut self, value: Value) {
        self.row(
            "from-agent",
            json!({ "method": "session/update", "params": { "sessionId": "child", "update": value } }),
        );
    }

    fn chunk(&mut self, session_update: &str, text: &str) {
        self.update(json!({
            "sessionUpdate": session_update,
            "content": { "type": "text", "text": text }
        }));
    }

    fn prompt(&mut self, text: &str) -> String {
        let id = format!("p{}", self.seq);
        self.row(
            "to-agent",
            json!({
                "id": id,
                "method": "session/prompt",
                "params": { "sessionId": "child", "prompt": [{ "type": "text", "text": text }] }
            }),
        );
        id
    }

    fn mode(&mut self, phase: &str) {
        self.row(
            "keeper",
            json!({ "method": "_keeper/mode", "params": { "mode": "acp", "phase": phase } }),
        );
    }
}

impl Drop for ArchiveFixture {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.root);
    }
}

#[test]
fn acp_marks_last_agent_text_final_only_after_matching_end_turn() {
    // Original: "marks the last agent text final only after the matching end_turn"
    let mut a = ArchiveFixture::new("end-turn");
    let id = a.prompt("Hello");
    a.chunk("agent_message_chunk", "Answer");
    a.row(
        "from-agent",
        json!({ "id": "unrelated", "result": { "stopReason": "end_turn" } }),
    );
    let running = a.history.page(&ConversationPage::default()).unwrap();
    assert_eq!(
        running.turns.last().unwrap().parts,
        vec![ConversationPart::Text {
            text: "Answer".to_string(),
            phase: None,
            failed: None,
        }]
    );
    a.row(
        "from-agent",
        json!({ "id": id, "result": { "stopReason": "end_turn" } }),
    );
    let done = a.history.page(&ConversationPage::default()).unwrap();
    assert_eq!(
        done.turns.last().unwrap().parts,
        vec![ConversationPart::Text {
            text: "Answer".to_string(),
            phase: Some("final_answer".to_string()),
            failed: None,
        }]
    );
    assert_ne!(done.version, running.version);
}

#[test]
fn acp_only_shows_messages_plans_and_approvals_for_keeper_session() {
    // Original: "only shows messages, plans and approvals for the keeper session"
    let mut a = ArchiveFixture::new("session-filter");
    let other = |a: &mut ArchiveFixture, session_update: &str| {
        a.row(
            "from-agent",
            json!({
                "method": "session/update",
                "params": {
                    "sessionId": "other",
                    "update": {
                        "sessionUpdate": session_update,
                        "content": { "type": "text", "text": "foreign" },
                        "entries": [{ "content": "foreign", "status": "pending" }]
                    }
                }
            }),
        );
    };
    a.prompt("Hello");
    other(&mut a, "agent_message_chunk");
    other(&mut a, "plan");
    a.row(
        "from-agent",
        json!({ "method": "session/request_permission", "id": "elsewhere", "params": { "sessionId": "other" } }),
    );
    a.chunk("agent_message_chunk", "Mine");
    assert_eq!(
        a.history
            .page(&ConversationPage::default())
            .unwrap()
            .turns
            .last()
            .unwrap()
            .parts,
        vec![ConversationPart::Text {
            text: "Mine".to_string(),
            phase: None,
            failed: None,
        }]
    );
    assert!(a.history.plan().is_none());
    a.mode("start");
    other(&mut a, "user_message_chunk");
    a.chunk("user_message_chunk", "Loaded");
    a.mode("ready");
    let parts: Vec<Vec<ConversationPart>> = a
        .history
        .page(&ConversationPage::default())
        .unwrap()
        .turns
        .into_iter()
        .map(|t| t.parts)
        .collect();
    assert_eq!(
        parts,
        vec![vec![ConversationPart::Text {
            text: "Loaded".to_string(),
            phase: None,
            failed: None,
        }]]
    );
}

#[test]
fn acp_retains_complete_transcript_after_failed_oversize_malformed_or_invalid_json_replay() {
    // Original: "retains a complete transcript after a ${issue} replay and later plan"
    for issue in ["failed", "oversize", "malformed", "invalid JSON"] {
        let mut a = ArchiveFixture::new(issue.replace(' ', "-").as_str());
        a.prompt("Original");
        a.chunk("agent_message_chunk", "Old answer");
        let before = a.history.page(&ConversationPage::default()).unwrap();
        a.mode("start");
        a.chunk("agent_message_chunk", "DISCARDED");
        match issue {
            "oversize" => a.row(
                "keeper",
                json!({ "method": "_keeper/oversize", "params": { "dir": "from-agent" } }),
            ),
            "malformed" => a.update(json!({ "sessionUpdate": Value::Null })),
            "invalid JSON" => a.raw_row("from-agent", "{\"broken\":\"☃\""),
            _ => {}
        }
        a.mode(if issue == "failed" { "failed" } else { "ready" });
        a.update(json!({ "sessionUpdate": "plan", "entries": [] }));
        let after = a.history.page(&ConversationPage::default()).unwrap();
        assert_eq!(after.history_id, before.history_id, "issue={issue}");
        let last_parts = &after.turns.last().unwrap().parts;
        assert_eq!(last_parts.len(), 2, "issue={issue}");
        assert_eq!(
            last_parts[0],
            ConversationPart::Text {
                text: "Old answer".to_string(),
                phase: None,
                failed: None,
            }
        );
        assert!(matches!(
            &last_parts[1],
            ConversationPart::Tool { name, .. } if name == "plan"
        ));
    }
}

#[test]
fn acp_counts_malformed_archive_rows_without_losing_later_prompts_live_and_on_restore() {
    // Original: "counts malformed archive rows without losing later prompts, live and on restore"
    let mut a = ArchiveFixture::new("malformed-count");
    for kind in [json!({}), json!([]), json!(1), Value::Null] {
        a.update(json!({ "sessionUpdate": kind }));
        a.row("from-agent", json!({ "method": kind }));
    }
    a.raw_row("from-agent", "{\"broken\":\"☃\"");
    a.raw_row("from-agent", "[]");
    a.prompt("Hello");
    a.chunk("agent_message_chunk", "Still here");

    // Restore from archive.jsonl
    let mut restored = AcpHistory::new(&a.root);
    let mut restored_malformed = 0usize;
    let raw = fs::read_to_string(a.root.join("archive.jsonl")).unwrap();
    for line in raw.split_inclusive('\n') {
        if restored.observe_raw_line(line) {
            restored_malformed += 1;
        }
    }

    assert_eq!(a.malformed_rows, 10);
    assert_eq!(restored_malformed, 10);
    for reader in [&a.history, &restored] {
        let parts: Vec<Vec<ConversationPart>> = reader
            .page(&ConversationPage::default())
            .unwrap()
            .turns
            .into_iter()
            .map(|t| t.parts)
            .collect();
        assert_eq!(
            parts,
            vec![
                vec![ConversationPart::Text {
                    text: "Hello".to_string(),
                    phase: None,
                    failed: None,
                }],
                vec![ConversationPart::Text {
                    text: "Still here".to_string(),
                    phase: None,
                    failed: None,
                }],
            ]
        );
    }
}

#[test]
fn acp_pages_prompts_once_folds_tool_updates_and_replaces_history_only_on_complete_replay() {
    // Original: "pages prompts once, folds tool updates and replaces the visible history only on a complete replay"
    let mut a = ArchiveFixture::new("paging-replay");
    a.prompt("First");
    a.chunk("user_message_chunk", "First");
    a.chunk("agent_message_chunk", "One");
    a.prompt("Edit");
    a.chunk("agent_thought_chunk", "Check the note");
    a.update(json!({
        "sessionUpdate": "tool_call",
        "toolCallId": "t1",
        "kind": "edit",
        "title": "Change note"
    }));
    a.update(json!({
        "sessionUpdate": "tool_call_update",
        "toolCallId": "t1",
        "status": "completed",
        "content": [{ "type": "diff", "path": "note.txt", "oldText": "A", "newText": "B" }]
    }));
    a.row(
        "from-agent",
        json!({ "method": "session/request_permission", "id": "agent-1", "params": { "toolCall": { "title": "Only on the card" } } }),
    );
    a.chunk("agent_message_chunk", "Done");
    a.update(json!({
        "sessionUpdate": "plan",
        "entries": [{ "content": "Check note", "status": "completed", "priority": "medium" }]
    }));

    let last = a
        .history
        .page(&ConversationPage {
            prompts: Some(1),
            ..ConversationPage::default()
        })
        .unwrap();
    assert_eq!(last.turns.len(), 2);
    assert_eq!(last.turns[0].role, "user");
    assert_eq!(
        last.turns[0].parts,
        vec![ConversationPart::Text {
            text: "Edit".to_string(),
            phase: None,
            failed: None,
        }]
    );
    assert_eq!(last.turns[1].role, "assistant");
    assert_eq!(last.turns[1].parts.len(), 4);
    assert_eq!(
        last.turns[1].parts[0],
        ConversationPart::Thinking {
            text: "Check the note".to_string(),
        }
    );
    match &last.turns[1].parts[1] {
        ConversationPart::Tool {
            summary,
            state,
            edits,
            output,
            ..
        } => {
            assert_eq!(summary, "Change note");
            assert_eq!(state.as_deref(), Some("ok"));
            assert_eq!(
                edits.as_deref(),
                Some(
                    &[ToolEdit {
                        path: "note.txt".to_string(),
                        before: "A".to_string(),
                        after: "B".to_string(),
                    }][..]
                )
            );
            assert_eq!(output, "--- note.txt\nA\n+++ note.txt\nB");
        }
        other => panic!("expected tool, got {other:?}"),
    }
    assert_eq!(
        last.turns[1].parts[2],
        ConversationPart::Text {
            text: "Done".to_string(),
            phase: None,
            failed: None,
        }
    );
    assert!(matches!(
        &last.turns[1].parts[3],
        ConversationPart::Tool { name, .. } if name == "plan"
    ));
    let plan = a.history.plan().expect("expected plan");
    assert_eq!(plan.len(), 1);
    assert_eq!(plan[0].label, "Check note");
    assert_eq!(plan[0].status, "completed");

    let cursor = last.cursor.clone().expect("expected cursor for older page");
    let older = a
        .history
        .page(&ConversationPage {
            before: Some(cursor.clone()),
            ..ConversationPage::default()
        })
        .unwrap();
    assert_eq!(
        older.turns.into_iter().map(|t| t.parts).collect::<Vec<_>>(),
        vec![
            vec![ConversationPart::Text {
                text: "First".to_string(),
                phase: None,
                failed: None,
            }],
            vec![ConversationPart::Text {
                text: "One".to_string(),
                phase: None,
                failed: None,
            }],
        ]
    );

    // Failed replay keeps previous history
    a.mode("start");
    a.chunk("user_message_chunk", "Discarded replay");
    a.mode("failed");
    assert_eq!(
        a.history
            .page(&ConversationPage {
                prompts: Some(1),
                ..ConversationPage::default()
            })
            .unwrap()
            .turns,
        last.turns
    );

    // Complete replay replaces visible history and invalidates old cursor
    a.mode("start");
    a.chunk("user_message_chunk", "From the TUI");
    a.chunk("agent_message_chunk", "Reply");
    assert_eq!(
        a.history
            .page(&ConversationPage::default())
            .unwrap()
            .history_id,
        last.history_id
    );
    a.mode("ready");
    let replaced = a.history.page(&ConversationPage::default()).unwrap();
    assert_eq!(
        replaced
            .turns
            .into_iter()
            .map(|t| t.parts)
            .collect::<Vec<_>>(),
        vec![
            vec![ConversationPart::Text {
                text: "From the TUI".to_string(),
                phase: None,
                failed: None,
            }],
            vec![ConversationPart::Text {
                text: "Reply".to_string(),
                phase: None,
                failed: None,
            }],
        ]
    );
    assert!(a.history.plan().is_none());
    assert!(matches!(
        a.history.page(&ConversationPage {
            before: Some(cursor),
            ..ConversationPage::default()
        }),
        Err(ReaderError::HistoryChanged)
    ));
}

#[test]
fn acp_applies_nullable_tool_updates_during_replay_without_clearing_kind_or_status() {
    // Original: "applies nullable tool updates during replay without clearing the earlier kind or status"
    let mut a = ArchiveFixture::new("nullable-replay");
    a.mode("start");
    a.chunk("user_message_chunk", "Edit the note");
    a.update(json!({
        "sessionUpdate": "tool_call",
        "toolCallId": "t1",
        "kind": "edit",
        "title": "Change note",
        "status": "in_progress"
    }));
    a.update(json!({
        "sessionUpdate": "tool_call_update",
        "toolCallId": "t1",
        "kind": Value::Null,
        "status": "completed"
    }));
    a.update(json!({
        "sessionUpdate": "tool_call_update",
        "toolCallId": "t1",
        "status": Value::Null,
        "content": [{ "type": "diff", "path": "note.txt", "oldText": "A", "newText": "B" }]
    }));
    a.mode("ready");
    let page = a.history.page(&ConversationPage::default()).unwrap();
    match &page.turns.last().unwrap().parts[0] {
        ConversationPart::Tool {
            name, state, edits, ..
        } => {
            assert_eq!(name, "edit");
            assert_eq!(state.as_deref(), Some("ok"));
            assert_eq!(
                edits.as_deref(),
                Some(
                    &[ToolEdit {
                        path: "note.txt".to_string(),
                        before: "A".to_string(),
                        after: "B".to_string(),
                    }][..]
                )
            );
        }
        other => panic!("expected tool, got {other:?}"),
    }
}
