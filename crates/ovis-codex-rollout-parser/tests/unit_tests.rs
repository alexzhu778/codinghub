//! Thorough self-contained unit tests for `ovis-codex-rollout-parser`.

use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::Path;

use ovis_codex_rollout_parser::{
    CodexRolloutError, CodexTurnEnd, ConversationPart, FileIdentity, HerdrPane, PathStyle,
    QueuedQuestion, SkillStatus, TextPhase, ToolState, TranscriptParser, TurnRole, chain_complete,
    codex_call_failed, codex_history_limits, codex_history_segments, codex_history_tail,
    codex_home_in_ps_line, codex_last_turn_end, codex_output_text, codex_peers_in,
    codex_rollout_path, codex_turn_end, compressed_rollout, create_codex_transcript_parser,
    default_codex_home_with, directory_key, forget_all_codex_state, forget_codex_state_for,
    forget_history_chain, forget_history_chains, interactive_codex_rollout, last_finished_answer,
    limit_codex_history_for_tests, parse_codex_transcript, patch_files, patch_text, read_range,
    rollout_inside_store_with_style, rollout_thread, same_directory, stored_cwd_condition,
    turn_under_way, unanswered_codex_questions, without_memory_citations, without_verbatim_prefix,
};
use ovis_conversation_and_ledgers::conversation_shared::read_bound;
use ovis_pane_state::AgentStatus;
use serde_json::json;
use tempfile::TempDir;

#[test]
fn parse_transcript_dedup_phases_tools_skills_and_errors() {
    let png_b64 = "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAQAAAC1HAwCAAAAC0lEQVR42mNk+A8AAQUBAScY42YAAAAASUVORK5CYII=";
    let data_url = format!("data:image/png;base64,{png_b64}");

    let lines = [
        // Context-only user message is suppressed
        json!({
            "type": "event_msg",
            "timestamp": "2026-01-01T00:00:00.000Z",
            "payload": {
                "type": "user_message",
                "message": "<environment_context>cwd=/repo</environment_context>"
            }
        }),
        // Real user message from event_msg + duplicate from response_item within 1s
        json!({
            "type": "event_msg",
            "timestamp": "2026-01-01T00:00:01.000Z",
            "payload": {
                "type": "user_message",
                "message": "Check this screenshot",
                "images": [data_url]
            }
        }),
        json!({
            "type": "response_item",
            "timestamp": "2026-01-01T00:00:01.500Z",
            "payload": {
                "type": "message",
                "role": "user",
                "content": [
                    { "type": "input_text", "text": "<image name=[Image #1]>" },
                    { "type": "input_image", "image_url": data_url },
                    { "type": "input_text", "text": "</image>" },
                    { "type": "input_text", "text": "Check this screenshot" }
                ]
            }
        }),
        // task_started + reasoning + function_call (read_file on SKILL.md) + output
        json!({
            "type": "event_msg",
            "timestamp": "2026-01-01T00:00:02.000Z",
            "payload": { "type": "task_started", "turn_id": "t1" }
        }),
        json!({
            "type": "response_item",
            "timestamp": "2026-01-01T00:00:02.100Z",
            "payload": {
                "type": "reasoning",
                "summary": [{ "type": "summary_text", "text": "Thinking through steps" }]
            }
        }),
        json!({
            "type": "response_item",
            "timestamp": "2026-01-01T00:00:02.200Z",
            "payload": {
                "type": "function_call",
                "name": "read_file",
                "call_id": "call_1",
                "arguments": "{\"file_path\":\"/skills/my-skill/SKILL.md\"}"
            }
        }),
        json!({
            "type": "response_item",
            "timestamp": "2026-01-01T00:00:02.300Z",
            "payload": {
                "type": "function_call_output",
                "call_id": "call_1",
                "output": [
                    { "type": "output_text", "text": "loaded skill" },
                    { "type": "input_image", "image_url": data_url }
                ]
            }
        }),
        // Assistant message with memory citation + duplicate with phase
        json!({
            "type": "event_msg",
            "timestamp": "2026-01-01T00:00:03.000Z",
            "payload": {
                "type": "agent_message",
                "message": "Done!<oai-mem-citation>secret</oai-mem-citation>  "
            }
        }),
        json!({
            "type": "response_item",
            "timestamp": "2026-01-01T00:00:03.200Z",
            "payload": {
                "type": "message",
                "role": "assistant",
                "phase": "final_answer",
                "content": [{ "type": "output_text", "text": "Done!" }]
            }
        }),
        // task_complete with error
        json!({
            "type": "event_msg",
            "timestamp": "2026-01-01T00:00:04.000Z",
            "payload": {
                "type": "task_complete",
                "turn_id": "t1",
                "error": { "message": "rate limit" }
            }
        }),
        // turn_aborted interrupted notice
        json!({
            "type": "event_msg",
            "timestamp": "2026-01-01T00:00:05.000Z",
            "payload": {
                "type": "turn_aborted",
                "turn_id": "t1",
                "reason": "interrupted"
            }
        }),
    ];

    let text = lines
        .iter()
        .map(ToString::to_string)
        .collect::<Vec<_>>()
        .join("\n");
    let turns = parse_codex_transcript(&text, 100);
    assert_eq!(turns.len(), 3);

    // Turn 0: user turn with 1 image + 1 text (deduplicated)
    assert_eq!(turns[0].role, TurnRole::User);
    assert_eq!(turns[0].parts.len(), 2);
    assert!(matches!(turns[0].parts[0], ConversationPart::Image { .. }));
    assert!(matches!(
        &turns[0].parts[1],
        ConversationPart::Text { text, .. } if text == "Check this screenshot"
    ));

    // Turn 1: assistant turn with thinking, tool (loaded skill + image), text (final_answer), error text
    assert_eq!(turns[1].role, TurnRole::Assistant);
    assert_eq!(turns[1].parts.len(), 4);
    assert!(matches!(
        &turns[1].parts[0],
        ConversationPart::Thinking { text } if text == "Thinking through steps"
    ));
    if let ConversationPart::Tool(tool) = &turns[1].parts[1] {
        assert_eq!(tool.name, "read_file");
        assert_eq!(tool.state, None);
        assert_eq!(
            tool.skill.as_ref().map(|s| s.status),
            Some(SkillStatus::Loaded)
        );
        assert_eq!(tool.images.as_ref().map(Vec::len), Some(1));
    } else {
        panic!("expected tool part");
    }
    assert!(matches!(
        &turns[1].parts[2],
        ConversationPart::Text {
            text,
            phase: Some(TextPhase::FinalAnswer),
            failed: None
        } if text == "Done!"
    ));
    assert!(matches!(
        &turns[1].parts[3],
        ConversationPart::Text {
            text,
            failed: Some(true),
            ..
        } if text == "Error: rate limit"
    ));

    // Turn 2: Stopped notice
    assert_eq!(turns[2].role, TurnRole::User);
    assert_eq!(
        turns[2].parts,
        vec![ConversationPart::Notice {
            text: "Stopped".to_string(),
            source: Some("stopped".to_string()),
        }]
    );
}

#[test]
fn streaming_parser_snapshot_tail_does_not_mutate_state() {
    let mut parser = create_codex_transcript_parser(None);
    let l1 = json!({
        "type": "event_msg",
        "timestamp": "2026-01-01T00:00:00Z",
        "payload": { "type": "user_message", "message": "Hello" }
    })
    .to_string();
    let tail = json!({
        "type": "event_msg",
        "timestamp": "2026-01-01T00:00:01Z",
        "payload": { "type": "agent_message", "message": "Preview" }
    })
    .to_string();

    parser.write(&l1);
    assert_eq!(parser.snapshot("").len(), 1);
    let preview = parser.snapshot(&tail);
    assert_eq!(preview.len(), 2);
    // Original parser state remains unchanged after previewing tail
    assert_eq!(parser.snapshot("").len(), 1);
}

#[test]
fn memory_citations_preserved_in_code_spans_and_fences() {
    let input = "Hello <oai-mem-citation>drop</oai-mem-citation> world `<oai-mem-citation>keep</oai-mem-citation>`\n```\n<oai-mem-citation>fence</oai-mem-citation>\n```\nEnd <oai-mem-citation>unclosed";
    let expected = "Hello  world `<oai-mem-citation>keep</oai-mem-citation>`\n```\n<oai-mem-citation>fence</oai-mem-citation>\n```\nEnd";
    assert_eq!(without_memory_citations(input), expected);
    assert_eq!(
        without_memory_citations("ans -한😀<oai-mem-citation>hidden</oai-mem-citation>  "),
        "ans -한😀"
    );
}

#[test]
fn codex_call_failed_and_utf8_slicing_safety() {
    assert!(!codex_call_failed("Script completed\nExit code: 1"));
    assert!(codex_call_failed("Script failed with error"));
    assert!(codex_call_failed(
        "apply_patch verification failed: mismatch"
    ));
    assert!(codex_call_failed("Process exited with code 2"));
    assert!(!codex_call_failed("Process exited with code 0"));
    assert!(codex_call_failed(r#"{"exit_code": 127}"#));
    assert!(!codex_call_failed(r#"{"exit_code": 0}"#));

    // Multi-byte UTF-8 (emoji = 2 UTF-16 units) straddling the 2000 UTF-16 unit boundary
    let prefix = "😀".repeat(999) + "a"; // 1999 UTF-16 units
    let with_emoji_after = format!("{prefix}😀\nExit code: 1");
    assert!(!codex_call_failed(&with_emoji_after));

    // Tool summary 120 UTF-16 unit slicing on multi-byte characters
    let long_cmd = "🚀".repeat(80);
    let call_line = json!({
        "type": "response_item",
        "payload": {
            "type": "function_call",
            "name": "shell",
            "call_id": "c1",
            "arguments": json!({ "cmd": long_cmd }).to_string()
        }
    })
    .to_string();
    let turns = parse_codex_transcript(&call_line, 10);
    if let ConversationPart::Tool(tool) = &turns[0].parts[0] {
        assert_eq!(tool.summary.encode_utf16().count(), 120);
        assert_eq!(tool.state, Some(ToolState::Pending));
    } else {
        panic!("expected tool");
    }
}

#[test]
fn patch_text_and_patch_files_extract_edits() {
    let raw = "*** Begin Patch\n*** Update File: src/lib.rs\n*** Add File: src/new.rs\n*** Update File: src/lib.rs\n*** End Patch";
    assert_eq!(patch_text(raw).as_deref(), Some(raw));
    assert_eq!(patch_files(raw), vec!["src/lib.rs", "src/new.rs"]);

    let script = r#"tools.apply_patch("*** Begin Patch\n*** Delete File: old.txt\n*** End Patch")"#;
    let extracted = patch_text(script).expect("extracted");
    assert_eq!(patch_files(&extracted), vec!["old.txt"]);
}

#[test]
fn unanswered_codex_questions_incremental_and_reset() {
    let dir = TempDir::new().expect("tempdir");
    let path = dir.path().join("rollout.jsonl");
    forget_all_codex_state();

    let ask_line = json!({
        "type": "response_item",
        "payload": {
            "type": "function_call",
            "name": "request_user_input_async",
            "call_id": "call_q1",
            "arguments": json!({
                "questions": [
                    { "title": "Pick env", "options": ["dev", { "label": "prod" }] },
                    { "question": "Confirm?", "options": [] }
                ]
            }).to_string()
        }
    })
    .to_string();
    fs::write(&path, format!("{ask_line}\n")).expect("write ask");

    let pending = unanswered_codex_questions(&path).expect("scan 1");
    assert_eq!(
        pending,
        vec![
            QueuedQuestion {
                key: "call_q1:0".to_string(),
                title: "Pick env".to_string(),
                options: vec!["dev".to_string(), "prod".to_string()],
            },
            QueuedQuestion {
                key: "call_q1:1".to_string(),
                title: "Confirm?".to_string(),
                options: vec![],
            },
        ]
    );

    // Append answer for index 0
    let reply_body = json!([{
        "questionItemId": "[\"request_user_input_async\",\"call_q1\",0]",
        "answer": "dev"
    }])
    .to_string();
    let answer_line = json!({
        "type": "response_item",
        "payload": {
            "type": "message",
            "role": "user",
            "content": format!("<send_user_message_question_reply>{reply_body}</send_user_message_question_reply>")
        }
    })
    .to_string();
    {
        let mut f = OpenOptions::new().append(true).open(&path).expect("append");
        writeln!(f, "{answer_line}").expect("write answer");
    }

    let remaining = unanswered_codex_questions(&path).expect("scan 2");
    assert_eq!(remaining.len(), 1);
    assert_eq!(remaining[0].key, "call_q1:1");

    forget_codex_state_for(&path);
    let rescanned = unanswered_codex_questions(&path).expect("scan 3");
    assert_eq!(rescanned, remaining);
}

#[test]
fn history_segments_tail_and_cache_invalidation() {
    let dir = TempDir::new().expect("tempdir");
    let home = dir.path();
    let day = home.join("sessions/2026/12/13");
    fs::create_dir_all(&day).expect("mkdir");
    forget_all_codex_state();

    let thread_id = "11111111-2222-3333-4444-555555555555";
    let seg1_path = day.join(format!("rollout-2026-12-13T10-00-00-{thread_id}.jsonl"));
    let seg1_line1 = format!(
        "{}\n",
        json!({ "type": "session_meta", "payload": { "id": thread_id, "source": "cli" } })
    );
    let seg1_line2 = format!(
        "{}\n",
        json!({ "type": "event_msg", "payload": { "type": "user_message", "message": "first" } })
    );
    let seg1_discarded = format!(
        "{}\n",
        json!({ "type": "event_msg", "payload": { "type": "user_message", "message": "discarded" } })
    );
    let cut_offset = (seg1_line1.len() + seg1_line2.len()) as u64;
    fs::write(
        &seg1_path,
        format!("{seg1_line1}{seg1_line2}{seg1_discarded}"),
    )
    .expect("write seg1");

    let seg2_id = "aaaaaaaa-bbbb-cccc-dddd-eeeeeeeeeeee";
    let seg2_path = day.join(format!(
        "rollout-2026-12-13T10-05-00-{thread_id}_{seg2_id}.jsonl"
    ));
    let seg2_line1 = format!(
        "{}\n",
        json!({
            "type": "session_meta",
            "payload": {
                "id": thread_id,
                "source": "cli",
                "history_base": {
                    "thread_id": thread_id,
                    "end_ordinal_exclusive": 2,
                    "end_byte_offset": cut_offset
                }
            }
        })
    );
    let seg2_line2 = format!(
        "{}\n",
        json!({ "type": "event_msg", "payload": { "type": "user_message", "message": "second" } })
    );
    fs::write(&seg2_path, format!("{seg2_line1}{seg2_line2}")).expect("write seg2");

    let segments = codex_history_segments(&seg2_path, Some(home)).expect("segments");
    assert_eq!(segments.len(), 2);
    assert_eq!(
        segments[0].path,
        fs::canonicalize(&seg1_path).expect("canon")
    );
    assert_eq!(segments[0].end, cut_offset);
    assert_eq!(segments[1].path, seg2_path);
    assert!(chain_complete(&seg2_path, Some(home)).expect("complete"));

    let tail = codex_history_tail(&seg2_path, 4096, Some(home)).expect("tail");
    assert!(tail.contains("\"first\""));
    assert!(tail.contains("\"second\""));
    assert!(!tail.contains("\"discarded\""));

    forget_history_chain(&seg2_path);
    forget_history_chains();
    limit_codex_history_for_tests(1024, None);
    assert_eq!(codex_history_limits(), (1024, 2048));
    limit_codex_history_for_tests(128 * 1024 * 1024, None);
}

#[test]
fn turn_end_and_last_turn_end_and_turn_under_way() {
    let running = concat!(
        r#"{"type":"event_msg","payload":{"type":"task_started","turn_id":"t1"}}"#,
        "\n",
        r#"{"type":"event_msg","payload":{"type":"task_complete","turn_id":"sub1","root_turn_id":"t1"}}"#,
        "\n"
    );
    assert_eq!(codex_turn_end(running), Some(CodexTurnEnd::Running));
    assert_eq!(turn_under_way(running), Some(false));

    let failed = format!(
        "{running}{}\n",
        json!({
            "type": "event_msg",
            "payload": { "type": "task_complete", "turn_id": "t1", "error": { "message": "quota" } }
        })
    );
    assert_eq!(codex_turn_end(&failed), Some(CodexTurnEnd::Failed));

    let answered = format!(
        "{running}{}\n",
        json!({
            "type": "event_msg",
            "payload": { "type": "task_complete", "turn_id": "t1", "last_agent_message": "ok" }
        })
    );
    assert_eq!(codex_turn_end(&answered), Some(CodexTurnEnd::Answered));
    assert_eq!(last_finished_answer(&answered).as_deref(), Some("ok"));

    let dir = TempDir::new().expect("tempdir");
    let file = dir.path().join("turn.jsonl");
    fs::write(&file, &answered).expect("write");
    assert_eq!(
        codex_last_turn_end(&file, Some(1024)).expect("last turn end"),
        Some(CodexTurnEnd::Answered)
    );
}

#[cfg(unix)]
#[test]
fn symlink_and_nofollow_and_read_bound_safety() {
    use std::os::unix::fs::symlink;

    let dir = TempDir::new().expect("tempdir");
    let home = dir.path().join("codex");
    let sessions = home.join("sessions");
    fs::create_dir_all(&sessions).expect("mkdir");

    // 1. Symlink inside sessions pointing outside store must be rejected by codex_rollout_path
    let outside = dir.path().join("outside.jsonl");
    let id = "79daef08-fe95-4436-a212-123456789abc";
    fs::write(
        &outside,
        format!(
            "{}\n",
            json!({ "type": "session_meta", "payload": { "id": id, "source": "cli" } })
        ),
    )
    .expect("write outside");
    let link = sessions.join(format!("rollout-2026-11-04T10-15-00-{id}.jsonl"));
    symlink(&outside, &link).expect("symlink");
    assert_eq!(codex_rollout_path(&link, &home).expect("check"), None);

    // 2. Symlink .zst inside sessions must be rejected by compressed_rollout (O_NOFOLLOW + lstat)
    let outside_zst = dir.path().join("real.jsonl.zst");
    fs::write(&outside_zst, [0x28u8, 0xb5, 0x2f, 0xfd, 0x00]).expect("write zst");
    let link_zst = sessions.join("a.jsonl.zst");
    symlink(&outside_zst, &link_zst).expect("symlink zst");
    assert!(!compressed_rollout(&sessions.join("a.jsonl"), &home));

    // Real regular .zst inside sessions with ZSTD magic is accepted
    let real_zst = sessions.join("b.jsonl.zst");
    fs::write(&real_zst, [0x28u8, 0xb5, 0x2f, 0xfd, 0x01]).expect("write real zst");
    assert!(compressed_rollout(&sessions.join("b.jsonl"), &home));

    // 3. read_range honors read_bound and returns Pending if inode mismatches
    let f1 = dir.path().join("f1.jsonl");
    let f2 = dir.path().join("f2.jsonl");
    fs::write(&f1, "line1\nline2\n").expect("write f1");
    fs::write(&f2, "other\n").expect("write f2");
    let f2_id = FileIdentity::from_metadata(&fs::metadata(&f2).expect("meta"));
    let err = read_bound(&[(f1.clone(), f2_id)], || read_range(&f1, 0, 12))
        .expect_err("must fail with Pending");
    assert!(matches!(err, CodexRolloutError::Pending));

    // 4. UTF-8 mid-character slicing in read_range never panics
    let utf8_file = dir.path().join("utf8.jsonl");
    fs::write(&utf8_file, "😀hello\nworld\n").expect("write utf8");
    let slice = read_range(&utf8_file, 2, 18).expect("read_range");
    assert_eq!(slice, "world\n");
}

#[test]
fn path_helpers_and_peers_and_output_text() {
    assert_eq!(
        default_codex_home_with(Some("/custom/codex"), Some(Path::new("/home/u"))),
        Path::new("/custom/codex")
    );
    assert_eq!(
        default_codex_home_with(Some(""), Some(Path::new("/home/u"))),
        Path::new("/home/u/.codex")
    );

    assert_eq!(
        codex_home_in_ps_line("codex --flag CODEX_HOME=/tmp/my home PATH=/usr/bin"),
        Some("/tmp/my home".to_string())
    );
    assert_eq!(
        codex_home_in_ps_line("CODEX_HOME=/first CODEX_HOME=/second/path"),
        Some("/second/path".to_string())
    );
    assert_eq!(codex_home_in_ps_line("FOOCODEX_HOME=/nope"), None);

    assert_eq!(
        rollout_thread(
            "/a/b/rollout-2026-11-04T10-15-00-79DAEF08-FE95-4436-A212-123456789ABC.jsonl"
        ),
        Some("79daef08-fe95-4436-a212-123456789abc".to_string())
    );
    assert_eq!(rollout_thread("/a/b/other.jsonl"), None);

    assert!(interactive_codex_rollout(
        &json!({ "id": "79DAEF08-FE95-4436-A212-123456789ABC", "source": "cli" }),
        "rollout-2026-11-04T10-15-00-79daef08-fe95-4436-a212-123456789abc.jsonl"
    ));
    assert!(!interactive_codex_rollout(
        &json!({ "id": null, "source": "cli" }),
        "custom.jsonl"
    ));
    assert!(!interactive_codex_rollout(
        &json!({ "parent_thread_id": "p1", "source": "cli" }),
        "custom.jsonl"
    ));

    assert_eq!(without_verbatim_prefix(r"\\?\D:\work"), r"D:\work");
    assert_eq!(
        without_verbatim_prefix(r"\\?\UNC\host\share\dir"),
        r"\\host\share\dir"
    );
    assert_eq!(
        without_verbatim_prefix(r"\\?\Volume{abc}\dir"),
        r"\\?\Volume{abc}\dir"
    );
    assert_eq!(directory_key(r"\\?\d:\work"), r"D:\work");
    assert!(same_directory(r"d:\work", r"\\?\D:\work"));

    let cond = stored_cwd_condition("/home/user/repo");
    assert_eq!(cond.where_clause, "cwd IN (?)");
    assert_eq!(cond.params, vec!["/home/user/repo"]);

    assert!(rollout_inside_store_with_style(
        r"\\?\c:\codex\sessions",
        r"C:\codex\sessions\2026\a.jsonl",
        PathStyle::Windows
    ));
    assert!(!rollout_inside_store_with_style(
        r"C:\codex\sessions",
        r"C:\codex\sessions\..\outside.jsonl",
        PathStyle::Windows
    ));

    let panes = vec![
        HerdrPane {
            pane_id: "p1".to_string(),
            workspace_id: "w1".to_string(),
            tab_id: "t1".to_string(),
            focused: true,
            cwd: Some(r"d:\work".to_string()),
            foreground_cwd: None,
            agent: Some("codex".to_string()),
            agent_status: AgentStatus::Idle,
            agent_session: None,
            agent_kind: None,
            agent_message: None,
        },
        HerdrPane {
            pane_id: "p2".to_string(),
            workspace_id: "w1".to_string(),
            tab_id: "t1".to_string(),
            focused: false,
            cwd: Some(r"\\?\D:\work".to_string()),
            foreground_cwd: None,
            agent: Some("codex".to_string()),
            agent_status: AgentStatus::Idle,
            agent_session: None,
            agent_kind: None,
            agent_message: None,
        },
        HerdrPane {
            pane_id: "p3".to_string(),
            workspace_id: "w1".to_string(),
            tab_id: "t1".to_string(),
            focused: false,
            cwd: Some(r"D:\work".to_string()),
            foreground_cwd: None,
            agent: Some("claude".to_string()),
            agent_status: AgentStatus::Idle,
            agent_session: None,
            agent_kind: None,
            agent_message: None,
        },
    ];
    let peers = codex_peers_in(&panes, "p1", r"D:\work");
    assert_eq!(peers.len(), 1);
    assert_eq!(peers[0].pane_id, "p2");

    assert_eq!(
        codex_output_text(&json!([
            { "type": "output_text", "text": "hello" },
            { "type": "input_image", "image_url": "x" },
            { "type": "text", "text": "world" }
        ])),
        "hello\nworld"
    );
}
