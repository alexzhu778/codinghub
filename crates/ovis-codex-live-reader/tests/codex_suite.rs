//! Port of all substantive behavioral test groups from `ovis/server/codex.test.ts`
//! exercised through the unified `ovis_codex_live_reader` facade.

use ovis_codex_live_reader::{
    Candidate, CodexLiveReader, CodexTurnEnd, ConversationPart, FirstExchangeCandidate, HerdrPane,
    PathStyle, ShortCandidate, StoreSnapshotGuard, ToolState, TurnRole, codex_call_failed,
    codex_history_tail, codex_home_in_ps_line, codex_last_turn_end, codex_peers_in,
    codex_rollout_path, codex_turn_end, create_codex_transcript_parser, footed_short_transcript,
    footed_tail_transcript, forget_all_codex_state, interactive_codex_rollout,
    match_codex_first_exchange, match_codex_transcript, match_short_codex_answers,
    parse_codex_transcript, patch_files, patch_text, resumed_thread,
    rollout_inside_store_with_style, rollout_thread, same_directory, stored_cwd_condition,
    stored_cwds, unanswered_codex_questions, without_verbatim_prefix,
};
use ovis_codex_rollout_parser::TranscriptParser;
use serde_json::json;
use std::collections::{HashMap, HashSet};
use std::fs;
use tempfile::tempdir;

fn match_tx(screen: &str, candidates: &[Candidate]) -> Option<String> {
    match_codex_transcript(
        screen,
        candidates,
        &HashSet::new(),
        &HashMap::new(),
        false,
        None,
    )
}

fn turn_text(turn: &ovis_codex_live_reader::ConversationTurn) -> String {
    turn.parts
        .iter()
        .filter_map(|p| match p {
            ConversationPart::Text { text, .. } => Some(text.as_str()),
            _ => None,
        })
        .collect::<Vec<_>>()
        .join("\n")
}

// =========================================================================
// 1. CODEX_HOME in a ps -E line
// =========================================================================

#[test]
fn codex_home_in_ps_line_takes_last_assignment_with_spaces() {
    assert_eq!(
        codex_home_in_ps_line(
            "codex CODEX_HOME=/first/home FOO=1 CODEX_HOME=/Users/alice/My Codex Home TERM=xterm"
        )
        .as_deref(),
        Some("/Users/alice/My Codex Home")
    );
    assert_eq!(codex_home_in_ps_line("codex TERM=xterm"), None);
}

// =========================================================================
// 2. Codex conversation records
// =========================================================================

#[test]
fn hides_memory_citations_and_preserves_quoted_and_fenced_markup() {
    let lines = [
        json!({
            "type": "event_msg",
            "payload": { "type": "user_message", "message": "Quote <oai-mem-citation>keep user</oai-mem-citation> please" }
        }),
        json!({
            "type": "event_msg",
            "payload": { "type": "agent_message", "message": "Answer\n<oai-mem-citation><citation_entries>secret</citation_entries></oai-mem-citation>" }
        }),
        json!({
            "type": "response_item",
            "payload": {
                "type": "message",
                "role": "assistant",
                "phase": "final_answer",
                "content": [{ "type": "output_text", "text": "Answer" }]
            }
        }),
    ]
    .iter()
    .map(ToString::to_string)
    .collect::<Vec<_>>()
    .join("\n");

    let turns = parse_codex_transcript(&lines, 100);
    assert_eq!(turns.len(), 2);
    assert!(turn_text(&turns[0]).contains("<oai-mem-citation>keep user</oai-mem-citation>"));
    assert_eq!(turn_text(&turns[1]), "Answer");

    // Inline code and fenced blocks preserve literal memory tags
    let fenced = json!({
        "type": "response_item",
        "payload": {
            "type": "message",
            "role": "assistant",
            "phase": "final_answer",
            "content": [{ "type": "output_text", "text": "Keep `<oai-mem-citation>inline</oai-mem-citation>` and:\n```xml\n<oai-mem-citation>block</oai-mem-citation>\n```" }]
        }
    })
    .to_string();
    let fturns = parse_codex_transcript(&fenced, 100);
    assert_eq!(fturns.len(), 1);
    assert!(turn_text(&fturns[0]).contains("<oai-mem-citation>inline</oai-mem-citation>"));
    assert!(turn_text(&fturns[0]).contains("<oai-mem-citation>block</oai-mem-citation>"));
}

#[test]
fn hides_injected_agents_envelopes_and_developer_messages_but_keeps_real_request() {
    let lines = [
        json!({
            "type": "response_item",
            "payload": {
                "type": "message",
                "role": "developer",
                "content": [{ "type": "input_text", "text": "developer prompt" }]
            }
        }),
        json!({
            "type": "response_item",
            "payload": {
                "type": "message",
                "role": "user",
                "content": [{ "type": "input_text", "text": "# AGENTS.md instructions\n<INSTRUCTIONS>rules</INSTRUCTIONS>" }]
            }
        }),
        json!({
            "type": "event_msg",
            "payload": { "type": "user_message", "message": "Real user question" }
        }),
    ]
    .iter()
    .map(ToString::to_string)
    .collect::<Vec<_>>()
    .join("\n");

    let turns = parse_codex_transcript(&lines, 100);
    assert_eq!(turns.len(), 1);
    assert_eq!(turns[0].role, TurnRole::User);
    assert_eq!(turn_text(&turns[0]), "Real user question");
}

#[test]
fn folds_tool_output_and_commentary_and_retains_reasoning() {
    let lines = [
        json!({ "type": "event_msg", "payload": { "type": "user_message", "message": "Check status" } }),
        json!({
            "type": "response_item",
            "payload": { "type": "reasoning", "summary": [{ "type": "summary_text", "text": "Thinking about repo" }], "encrypted_content": "opaque" }
        }),
        json!({
            "type": "response_item",
            "payload": { "type": "message", "role": "assistant", "phase": "commentary", "content": [{ "type": "output_text", "text": "Running command" }] }
        }),
        json!({
            "type": "response_item",
            "payload": { "type": "function_call", "name": "shell", "call_id": "c1", "arguments": "{\"cmd\":\"git status\"}" }
        }),
        json!({
            "type": "response_item",
            "payload": { "type": "function_call_output", "call_id": "c1", "output": "On branch main" }
        }),
        json!({
            "type": "response_item",
            "payload": { "type": "message", "role": "assistant", "phase": "final_answer", "content": [{ "type": "output_text", "text": "Clean working tree." }] }
        }),
    ]
    .iter()
    .map(ToString::to_string)
    .collect::<Vec<_>>()
    .join("\n");

    let turns = parse_codex_transcript(&lines, 100);
    assert_eq!(turns.len(), 2);
    let assistant = &turns[1];
    assert!(assistant.parts.iter().any(
        |p| matches!(p, ConversationPart::Thinking { text } if text.contains("Thinking about repo"))
    ));
    assert!(assistant.parts.iter().any(|p| matches!(p, ConversationPart::Tool(tool) if tool.call_id.as_deref() == Some("c1") && tool.state.is_none())));
    assert!(assistant.parts.iter().any(
        |p| matches!(p, ConversationPart::Text { text, .. } if text == "Clean working tree.")
    ));
}

#[test]
fn tolerates_malformed_and_partially_written_records() {
    let text = format!(
        "not json\n{}\n{{\"type\":\"response_item\",\"payload\":",
        json!({ "type": "event_msg", "payload": { "type": "user_message", "message": "Still parsed" } })
    );
    let turns = parse_codex_transcript(&text, 100);
    assert_eq!(turns.len(), 1);
    assert_eq!(turn_text(&turns[0]), "Still parsed");
}

// =========================================================================
// 3. Codex queued questions (request_user_input_async)
// =========================================================================

#[test]
fn unanswered_codex_questions_tracks_appends_and_replies() {
    let dir = tempdir().expect("tempdir");
    let rollout = dir.path().join("q.jsonl");
    let q_line = json!({
        "type": "response_item",
        "payload": {
            "type": "function_call",
            "name": "request_user_input_async",
            "call_id": "call_a",
            "arguments": serde_json::to_string(&json!({
                "questions": [{
                    "title": "Which dataset?",
                    "options": ["LM-O", "YCB-V"]
                }]
            })).expect("json")
        }
    });
    fs::write(&rollout, format!("{q_line}\n")).expect("write");
    let pending = unanswered_codex_questions(&rollout).expect("scan1");
    assert_eq!(pending.len(), 1);
    assert_eq!(pending[0].title, "Which dataset?");
    assert_eq!(pending[0].options, vec!["LM-O", "YCB-V"]);

    let reply_payload = serde_json::to_string(&json!([{
        "answer": "LM-O",
        "question": "Which dataset?",
        "questionItemId": serde_json::to_string(&json!(["request_user_input_async", "call_a", 0])).expect("qid")
    }])).expect("reply json");
    let reply_line = json!({
        "type": "response_item",
        "payload": {
            "type": "message",
            "role": "user",
            "content": [{ "type": "input_text", "text": format!("<send_user_message_question_reply>\n{reply_payload}\n</send_user_message_question_reply>") }]
        }
    });
    let mut text = fs::read_to_string(&rollout).expect("read");
    text.push_str(&format!("{reply_line}\n"));
    fs::write(&rollout, text).expect("append");
    let after = unanswered_codex_questions(&rollout).expect("scan2");
    assert!(after.is_empty());
    forget_all_codex_state();
}

// =========================================================================
// 4. Codex rollout resolution, store boundaries, Windows paths & pagination
// =========================================================================

#[test]
fn resumed_thread_and_rollout_thread_and_store_boundaries() {
    let uuid = "01a0c7a1-56d9-7e20-9f08-f7a2d973bc01";
    assert_eq!(
        resumed_thread(&[vec!["codex", "resume", uuid]]).as_deref(),
        Some(uuid)
    );
    assert_eq!(resumed_thread(&[vec!["codex", "resume", "--last"]]), None);

    assert_eq!(
        rollout_thread(&format!("rollout-2026-12-13T10-00-00-{uuid}.jsonl")).as_deref(),
        Some(uuid)
    );
    assert_eq!(rollout_thread("other.jsonl"), None);

    let dir = tempdir().expect("tempdir");
    let home = dir.path().join("home");
    let sessions = home.join("sessions/2026/12/13");
    fs::create_dir_all(&sessions).expect("mkdir");
    let inside = sessions.join(format!("rollout-2026-12-13T10-00-00-{uuid}.jsonl"));
    fs::write(
        &inside,
        json!({ "type": "session_meta", "payload": { "source": "cli", "thread_source": "user" } })
            .to_string()
            + "\n",
    )
    .expect("write");
    let outside = dir.path().join("outside.jsonl");
    fs::write(&outside, "{}\n").expect("write");

    assert!(codex_rollout_path(&inside, &home).expect("ok").is_some());
    assert!(codex_rollout_path(&outside, &home).expect("ok").is_none());
    assert!(
        codex_rollout_path(&home.join("sessions/../outside.jsonl"), &home)
            .expect("ok")
            .is_none()
    );

    assert!(interactive_codex_rollout(
        &json!({ "id": uuid, "source": "cli" }),
        &format!("rollout-2026-12-13T10-00-00-{uuid}.jsonl")
    ));
    assert!(!interactive_codex_rollout(
        &json!({ "id": uuid, "source": "exec" }),
        &format!("rollout-2026-12-13T10-00-00-{uuid}.jsonl")
    ));
}

#[test]
fn windows_verbatim_paths_cwd_matching_and_peers() {
    assert_eq!(
        without_verbatim_prefix(r"\\?\C:\Users\dev\repo"),
        r"C:\Users\dev\repo"
    );
    assert_eq!(
        stored_cwds(r"C:\Repo"),
        [r"C:\Repo".to_string(), r"\\?\C:\Repo".to_string()]
    );
    assert!(same_directory(r"d:\work\app", r"\\?\D:\work\app"));
    assert!(!same_directory(r"C:\Repo\A", r"C:\Repo\B"));

    assert!(rollout_inside_store_with_style(
        r"\\?\C:\Users\dev\.codex",
        r"C:\Users\dev\.codex\sessions\2026\rollout.jsonl",
        PathStyle::Windows,
    ));
    assert!(rollout_inside_store_with_style(
        r"C:\Users\dev\.codex",
        r"\\?\C:\Users\dev\.codex\sessions\2026\rollout.jsonl",
        PathStyle::Windows,
    ));
    assert!(!rollout_inside_store_with_style(
        r"C:\Users\dev\.codex",
        r"C:\Users\dev\other\rollout.jsonl",
        PathStyle::Windows,
    ));

    let cond = stored_cwd_condition(r"C:\Repo");
    assert!(cond.params.iter().any(|p| p == r"C:\Repo"));
    assert!(cond.params.iter().any(|p| p == r"c:\Repo"));

    let panes: Vec<HerdrPane> = vec![
        serde_json::from_value(json!({ "pane_id": "p1", "agent": "codex", "agent_status": "idle", "cwd": r"C:\Repo" })).expect("p1"),
        serde_json::from_value(json!({ "pane_id": "p2", "agent": "codex", "agent_status": "idle", "cwd": r"\\?\c:\Repo" })).expect("p2"),
        serde_json::from_value(json!({ "pane_id": "p3", "agent": "claude", "agent_status": "idle", "cwd": r"C:\Repo" })).expect("p3"),
    ];
    let peers = codex_peers_in(&panes, "p1", r"C:\Repo");
    assert_eq!(peers.len(), 1);
    assert_eq!(peers[0].pane_id, "p2");
}

#[test]
fn paginated_rollout_history_tail_follows_parent_without_discarded_turns() {
    let dir = tempdir().expect("tempdir");
    let home = dir.path();
    let sessions = home.join("sessions/2026/12/13");
    fs::create_dir_all(&sessions).expect("mkdir");
    let parent_id = "01a0c7a1-56d9-7e20-9f08-f7a2d973bc10";
    let child_id = "01a0c7a1-56d9-7e20-9f08-f7a2d973bc11";
    let parent = sessions.join(format!("rollout-2026-12-13T10-00-00-{parent_id}.jsonl"));
    let child = sessions.join(format!("rollout-2026-12-13T10-01-00-{child_id}.jsonl"));

    let p_line1 = json!({ "type": "session_meta", "payload": { "id": parent_id, "source": "cli", "thread_source": "user" } }).to_string();
    let p_line2 = json!({ "type": "event_msg", "payload": { "type": "agent_message", "message": "Kept parent turn" } }).to_string();
    let cut_offset = p_line1.len() + 1 + p_line2.len() + 1;
    let p_line3 = json!({ "type": "event_msg", "payload": { "type": "agent_message", "message": "Discarded after backtrack" } }).to_string();
    fs::write(&parent, format!("{p_line1}\n{p_line2}\n{p_line3}\n")).expect("write parent");

    let c_line1 = json!({
        "type": "session_meta",
        "payload": {
            "id": child_id,
            "source": "cli",
            "thread_source": "user",
            "history_base": {
                "thread_id": parent_id,
                "end_ordinal_exclusive": 2,
                "end_byte_offset": cut_offset
            }
        }
    })
    .to_string();
    let c_line2 = json!({ "type": "event_msg", "payload": { "type": "agent_message", "message": "New child turn" } }).to_string();
    fs::write(&child, format!("{c_line1}\n{c_line2}\n")).expect("write child");

    let tail = codex_history_tail(&child, 1024 * 1024, Some(home)).expect("tail");
    assert!(tail.contains("Kept parent turn"));
    assert!(tail.contains("New child turn"));
    assert!(!tail.contains("Discarded after backtrack"));
    forget_all_codex_state();
}

#[test]
fn matches_long_and_short_answers_and_local_file_links() {
    let long_ans = "The implementation preserves request metadata and trace identifiers while masking sensitive values. Read [report](/repo/docs/report.md) for details.";
    let cand = Candidate {
        path: "own".into(),
        text: json!({
            "type": "response_item",
            "payload": { "type": "message", "role": "assistant", "phase": "final_answer", "content": [{ "type": "output_text", "text": long_ans }] }
        })
        .to_string(),
    };
    let screen = "› Explain\n\n• The implementation preserves request metadata and trace identifiers\n  while masking sensitive values. Read report (docs/report.md) for details.\n\n› Ask Codex to do anything";
    assert_eq!(match_tx(screen, &[cand]).as_deref(), Some("own"));

    // Short answers matched in order under their prompts
    let short_text = [
        json!({ "type": "event_msg", "payload": { "type": "user_message", "message": "First question about alpha" } }),
        json!({ "type": "event_msg", "payload": { "type": "agent_message", "message": "Alpha reply with thirty five distinct chars here." } }),
        json!({ "type": "event_msg", "payload": { "type": "user_message", "message": "Second question about beta" } }),
        json!({ "type": "event_msg", "payload": { "type": "agent_message", "message": "Beta reply with thirty five distinct chars now." } }),
    ]
    .iter()
    .map(ToString::to_string)
    .collect::<Vec<_>>()
    .join("\n");
    let short_screen = [
        "OpenAI Codex (v0.174.0)",
        "› First question about alpha",
        "• Alpha reply with thirty five distinct chars here.",
        "› Second question about beta",
        "• Beta reply with thirty five distinct chars now.",
        "› Ask Codex to do anything",
    ]
    .join("\n");
    assert_eq!(
        match_short_codex_answers(
            &short_screen,
            &[ShortCandidate {
                path: "s1".into(),
                text: short_text,
                cut: false,
            }]
        )
        .as_deref(),
        Some("s1")
    );
}

// =========================================================================
// 5. Codex submitted first exchange
// =========================================================================

#[test]
fn submitted_first_exchange_and_ultra_composer_and_footer() {
    let rollout = [
        json!({ "type": "event_msg", "payload": { "type": "user_message", "message": "Reply with only 42." } }),
        json!({ "type": "event_msg", "payload": { "type": "agent_message", "message": "42" } }),
    ]
    .iter()
    .map(ToString::to_string)
    .collect::<Vec<_>>()
    .join("\n");
    let cand = FirstExchangeCandidate {
        path: "f1".into(),
        text: rollout,
        first_user_message: Some("Reply with only 42.".into()),
        created_at_ms: Some(2000.0),
    };
    let screen_ultra = [
        "OpenAI Codex (v0.174.0)",
        "› Reply with only 42.",
        "• 42",
        "» Ask Codex to do anything",
    ]
    .join("\n");
    assert_eq!(
        match_codex_first_exchange(
            &screen_ultra,
            std::slice::from_ref(&cand),
            1000.0,
            &HashSet::new()
        )
        .as_deref(),
        Some("f1")
    );
    // Rejects pre-start timestamps
    assert_eq!(
        match_codex_first_exchange(&screen_ultra, &[cand], 3000.0, &HashSet::new()),
        None
    );
}

// =========================================================================
// 6. Failed tool calls, patches, and native call_id / state
// =========================================================================

#[test]
fn failed_tool_calls_patches_and_native_call_ids() {
    assert!(codex_call_failed("Process exited with code 1\nerror"));
    assert!(!codex_call_failed("Process exited with code 0\nok"));

    let patch = "*** Begin Patch\n*** Update File: src/lib.rs\n@@\n-old\n+new\n*** Add File: src/new.rs\n+hello\n*** End Patch";
    let files = patch_files(patch);
    assert_eq!(files, vec!["src/lib.rs", "src/new.rs"]);
    assert!(patch_text(patch).expect("patch").contains("src/lib.rs"));

    let pending_line = json!({
        "type": "response_item",
        "payload": { "type": "function_call", "name": "shell", "call_id": "call_pending", "arguments": "{}" }
    })
    .to_string();
    let turns = parse_codex_transcript(&pending_line, 100);
    assert_eq!(turns.len(), 1);
    assert!(turns[0].parts.iter().any(|p| matches!(
        p,
        ConversationPart::Tool(tool) if tool.call_id.as_deref() == Some("call_pending") && tool.state == Some(ToolState::Pending)
    )));
}

// =========================================================================
// 7. Incremental Codex records
// =========================================================================

#[test]
fn incremental_parser_and_live_reader_preserve_earlier_snapshots() {
    let mut parser = create_codex_transcript_parser(None);
    let l1 = json!({ "type": "event_msg", "payload": { "type": "user_message", "message": "Hi" } })
        .to_string();
    parser.write(&format!("{l1}\n"));
    let s1 = parser.snapshot("");
    assert_eq!(s1.len(), 1);

    let l2 = json!({ "type": "event_msg", "payload": { "type": "agent_message", "message": "Hello<oai-mem-citation>x</oai-mem-citation> world" } }).to_string();
    parser.write(&format!("{l2}\n"));
    let s2 = parser.snapshot("");
    assert_eq!(s1.len(), 1);
    assert_eq!(s2.len(), 2);
    assert_eq!(turn_text(&s2[1]), "Hello world");

    // Also verify CodexLiveReader::read_incremental_transcript on a real file
    let dir = tempdir().expect("tempdir");
    let file = dir.path().join("inc.jsonl");
    fs::write(&file, format!("{l1}\n")).expect("write");
    let mut reader = CodexLiveReader::new();
    let r1 = reader
        .read_incremental_transcript(&file.to_string_lossy(), 50)
        .expect("r1");
    assert_eq!(r1.len(), 1);
    fs::write(&file, format!("{l1}\n{l2}\n")).expect("write2");
    let r2 = reader
        .read_incremental_transcript(&file.to_string_lossy(), 50)
        .expect("r2");
    assert_eq!(r2.len(), 2);
}

// =========================================================================
// 8. Store snapshot guard (#2444)
// =========================================================================

#[test]
fn store_snapshot_guard_detects_concurrent_writes() {
    let dir = tempdir().expect("tempdir");
    let db = dir.path().join("state_5.sqlite");
    fs::write(&db, b"initial").expect("write");
    let guard = StoreSnapshotGuard::open(dir.path()).expect("open guard");
    assert!(guard.settled().is_ok());
    fs::write(&db, b"modified content").expect("modify");
    assert!(guard.settled().is_err());
}

// =========================================================================
// 9. Footed short (#3262 case 2) & footed tail (#3262 case 1)
// =========================================================================

#[test]
fn footed_short_and_footed_tail_transcript_matching() {
    let short_rollout = [
        json!({ "type": "event_msg", "payload": { "type": "item_completed", "turn_id": "t1", "item": { "type": "UserMessage", "content": [{ "text": "Reply with OK" }] } } }),
        json!({ "type": "response_item", "payload": { "type": "message", "role": "assistant", "phase": "final_answer", "content": [{ "type": "output_text", "text": "OK." }] } }),
        json!({ "type": "event_msg", "payload": { "type": "task_complete", "turn_id": "t1", "last_agent_message": "OK." } }),
    ]
    .iter()
    .map(ToString::to_string)
    .collect::<Vec<_>>()
    .join("\n");
    let short_screen = [
        "  >_ OpenAI Codex (v0.164.0)",
        "     /repo",
        "",
        "› Reply with OK",
        "",
        "• OK.",
        "",
        "  Worked for 2s • 7:05 PM",
        "",
        "› Ask Codex to do anything",
        "",
        "  GPT-6-Luna low · /repo · Reply with one word",
        "  ← for agents · ? for shortcuts",
    ]
    .join("\n");
    let mut owners = HashSet::new();
    owners.insert("r_short".to_string());
    assert_eq!(
        footed_short_transcript(
            &short_screen,
            &[Candidate {
                path: "r_short".into(),
                text: short_rollout
            }],
            &owners,
            |_| true,
        )
        .as_deref(),
        Some("r_short")
    );

    let code_ans = "Here is the implementation:\n\n```rust\nfn answer_value() -> i32 { 42 }\n```\n\nThe function returns forty-two cleanly and deterministically for every call.";
    let tail_rollout = [
        json!({ "type": "event_msg", "payload": { "type": "item_completed", "turn_id": "t2", "item": { "type": "UserMessage", "content": [{ "text": "Write fn" }] } } }),
        json!({ "type": "response_item", "payload": { "type": "message", "role": "assistant", "phase": "final_answer", "content": [{ "type": "output_text", "text": code_ans }] } }),
        json!({ "type": "event_msg", "payload": { "type": "task_complete", "turn_id": "t2", "last_agent_message": code_ans } }),
    ]
    .iter()
    .map(ToString::to_string)
    .collect::<Vec<_>>()
    .join("\n");
    let tail_screen = [
        "  >_ OpenAI Codex (v0.164.0)",
        "     /repo",
        "",
        "› Write fn",
        "",
        "• Here is the implementation:",
        "",
        "  fn answer_value() -> i32 { 42 }",
        "",
        "  The function returns forty-two cleanly and deterministically for every call.",
        "",
        "  Worked for 5s • 7:05 PM",
        "",
        "› Ask Codex to do anything",
        "",
        "  GPT-6-Luna low · /repo · Write fn",
        "  ← for agents · ? for shortcuts",
    ]
    .join("\n");
    let mut tail_owners = HashSet::new();
    tail_owners.insert("r_tail".to_string());
    assert_eq!(
        footed_tail_transcript(
            &tail_screen,
            &[Candidate {
                path: "r_tail".into(),
                text: tail_rollout
            }],
            &tail_owners,
            |_| true,
            Vec::new,
        )
        .as_deref(),
        Some("r_tail")
    );
}

// =========================================================================
// 10. A Codex turn that ended in an error
// =========================================================================

#[test]
fn codex_turn_end_and_last_turn_end_detect_failed_answered_running() {
    let failed = format!(
        "{}\n{}",
        json!({ "type": "event_msg", "payload": { "type": "task_started", "turn_id": "t1" } }),
        json!({ "type": "event_msg", "payload": { "type": "task_complete", "turn_id": "t1", "last_agent_message": null, "error": { "message": "rate limit" } } }),
    );
    assert_eq!(codex_turn_end(&failed), Some(CodexTurnEnd::Failed));

    let answered = json!({
        "type": "event_msg",
        "payload": { "type": "task_complete", "turn_id": "t1", "last_agent_message": "Done" }
    })
    .to_string();
    assert_eq!(codex_turn_end(&answered), Some(CodexTurnEnd::Answered));

    let running = json!({
        "type": "event_msg",
        "payload": { "type": "task_started", "turn_id": "t2" }
    })
    .to_string();
    assert_eq!(codex_turn_end(&running), Some(CodexTurnEnd::Running));

    let dir = tempdir().expect("tempdir");
    let path = dir.path().join("end.jsonl");
    fs::write(&path, format!("{failed}\n")).expect("write");
    assert_eq!(
        codex_last_turn_end(&path, None).expect("last turn end"),
        Some(CodexTurnEnd::Failed)
    );
}
