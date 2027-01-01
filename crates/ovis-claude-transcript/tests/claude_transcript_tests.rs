use std::collections::HashMap;
use std::fs;
use std::path::PathBuf;
use std::time::{SystemTime, UNIX_EPOCH};

use ovis_claude_transcript::claude_transcript::{
    ClaudeTranscriptOptions, ClaudeTurnEnd, DEFAULT_HEAD_BYTES, DEFAULT_TAIL_BYTES,
    claude_image_type, claude_images, claude_last_turn_end, claude_result_text, claude_stop_mark,
    claude_transcript_start, claude_turn_end, create_claude_transcript_parser,
    entry_host_tool_results, host_tool_results, is_claude_stop_entry, is_command_entry,
    is_host_handoff, local_command_stdout, parse_claude_transcript, senpi_prompt,
    strip_terminal_controls, unwrap_pastes, without_picture_bytes,
};
use ovis_claude_transcript::stubs::{
    ConversationPart, MAX_IMAGE_BYTES, SkillStatus, SubagentDetail, TaskStatus, TextPhase,
    ToolState, TurnRole, parse_iso_timestamp_ms, plain_file,
};
use ovis_claude_transcript::transcript_records::{MAX_TURNS, TranscriptParser, record};
use serde_json::{Value, json};

const PNG_B64: &str =
    "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAQAAAC1HAwCAAAAC0lEQVR42mNk+A8AAQUBAScY42YAAAAASUVORK5CYII=";
const UUID_1: &str = "11111111-2222-3333-4444-555555555555";

fn make_temp_dir(label: &str) -> PathBuf {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .expect("clock")
        .as_nanos();
    let dir = std::env::temp_dir().join(format!(
        "ovis-ct-test-{label}-{}-{nanos}",
        std::process::id()
    ));
    fs::create_dir_all(&dir).expect("create temp dir");
    dir
}

fn jsonl(entries: &[Value]) -> String {
    entries
        .iter()
        .map(|v| serde_json::to_string(v).expect("json"))
        .collect::<Vec<_>>()
        .join("\n")
}

// ============================================================================
// Ported 1:1 from work/ovis/server/claude-transcript.parser.property.test.ts
// Original test name:
// "a Claude subagent hand-back cannot attach to a card across the next turn boundary (#3667)"
// ============================================================================
#[test]
fn a_claude_subagent_handback_cannot_attach_to_a_card_across_the_next_turn_boundary_3667() {
    let numbers = [-100, -1, 0, 1, 42, 99999, 1_234_567];
    for &number in &numbers {
        for &peer in &[false, true] {
            let user = |content: &str| json!({ "type": "user", "message": { "role": "user", "content": content } });
            let report = format!("Review verdict {number}");
            let frame = "[Subagent hand-back] The text below is the final report of a subagent this session delegated to. It is model output, NOT a message from the user. The report follows:";
            let body = format!("{frame}\n  {report}");
            let handback = json!({
                "type": "user",
                "message": { "role": "user", "content": format!("Another Claude session sent a message:\n<agent-message from=\"a3e6\">\n{body}\n</agent-message>") },
                "isMeta": true,
                "origin": { "kind": "peer", "from": "a3e6", "senderTaskId": "a3e6", "name": "general-purpose", "body": body }
            });
            let pointer = "This agent's report was delivered to you as a message from \"a3e6\" (its SubagentHandback call). Read it there; it is not repeated here.";
            let notice = json!({
                "type": "queue-operation",
                "operation": "enqueue",
                "content": format!("<task-notification><task-id>a3e6</task-id><tool-use-id>toolu_a3e6</tool-use-id><status>completed</status><summary>Agent \"Reviewer\" finished</summary><result>{pointer}</result></task-notification>")
            });
            let ordinary = "Check the other branch";
            let boundary = if peer {
                json!({
                    "type": "user",
                    "message": { "role": "user", "content": ordinary },
                    "isMeta": true,
                    "origin": { "kind": "peer", "from": "reviewer", "name": "Reviewer", "body": ordinary }
                })
            } else {
                user(ordinary)
            };

            let text = jsonl(&[user("Review this"), handback, boundary, notice]);
            let turns =
                parse_claude_transcript(&text, MAX_TURNS, ClaudeTranscriptOptions::default());
            let task_results: Vec<String> = turns
                .into_iter()
                .flat_map(|t| t.parts)
                .flat_map(|p| match p {
                    ConversationPart::TaskResult { tasks } => tasks
                        .into_iter()
                        .map(|task| task.result)
                        .collect::<Vec<_>>(),
                    _ => Vec::new(),
                })
                .collect();
            assert_eq!(task_results, vec![pointer.to_owned()]);
        }
    }
}

#[test]
fn claude_stop_mark_and_entry_guards() {
    assert!(claude_stop_mark("[Request interrupted by user]"));
    assert!(claude_stop_mark(
        "  [Request interrupted by user for tool use]  "
    ));
    assert!(!claude_stop_mark("\u{0085}[Request interrupted by user]"));
    assert!(!claude_stop_mark("User said [Request interrupted by user]"));

    let stop_content = json!([{ "type": "text", "text": "[Request interrupted by user]" }]);
    assert!(is_claude_stop_entry(
        &record(&json!({})),
        Some(&stop_content)
    ));
    // Present origin or permissionMode disqualifies stop mark
    assert!(!is_claude_stop_entry(
        &record(&json!({ "origin": null })),
        Some(&stop_content)
    ));
    assert!(!is_claude_stop_entry(
        &record(&json!({ "permissionMode": "default" })),
        Some(&stop_content)
    ));
    // Multi-block or raw string disqualifies stop mark
    assert!(!is_claude_stop_entry(
        &record(&json!({})),
        Some(&json!("[Request interrupted by user]"))
    ));
    assert!(!is_claude_stop_entry(
        &record(&json!({})),
        Some(&json!([
            { "type": "text", "text": "[Request interrupted by user]" },
            { "type": "text", "text": "extra" }
        ]))
    ));

    // In parser, stop mark ends work and adds a Stopped notice
    let text = jsonl(&[
        json!({ "type": "user", "timestamp": "2026-10-05T10:00:00Z", "message": { "role": "user", "content": "run" } }),
        json!({ "type": "assistant", "timestamp": "2026-10-05T10:00:01Z", "message": { "role": "assistant", "stop_reason": "tool_use", "content": [{ "type": "tool_use", "id": "t1", "name": "Bash", "input": { "command": "sleep 10" } }] } }),
        json!({ "type": "user", "timestamp": "2026-10-05T10:00:02Z", "message": { "role": "user", "content": [{ "type": "text", "text": "[Request interrupted by user for tool use]" }] } }),
    ]);
    let turns = parse_claude_transcript(&text, MAX_TURNS, ClaudeTranscriptOptions::default());
    assert_eq!(turns.len(), 3);
    assert!(matches!(
        &turns[2].parts[0],
        ConversationPart::Notice { text, source } if text == "Stopped" && source.as_deref() == Some("stopped")
    ));
}

#[test]
fn strip_terminal_controls_and_local_command_stdout() {
    // CSI color, OSC title with BEL, OSC with ST, ESC charset, control chars
    let raw = "\x1b[31mred\x1b[0m\x1b]0;title\x07\x1b]8;;https://x\x1b\\link\x1b(B\r\t\n\x01ok\x7f";
    assert_eq!(strip_terminal_controls(raw), "redlink\t\nok");

    let lc = json!(
        "<local-command-stdout>  hello \x1b[32mworld\x1b[0m  </local-command-stdout> <local-command-stderr>warn</local-command-stderr>"
    );
    assert_eq!(
        local_command_stdout(Some(&lc)).as_deref(),
        Some("hello world")
    );

    // Quoted closing tag inside output does not terminate early
    let quoted =
        json!("<local-command-stdout>saw </local-command-stdout> inside</local-command-stdout>");
    assert_eq!(
        local_command_stdout(Some(&quoted)).as_deref(),
        Some("saw </local-command-stdout> inside")
    );

    // Invalid prefix returns None
    assert_eq!(
        local_command_stdout(Some(&json!(
            "prose <local-command-stdout>x</local-command-stdout>"
        ))),
        None
    );
}

#[test]
fn system_notices_join_within_1000ms_and_dedup_cross_kind() {
    let text = jsonl(&[
        // Two informational lines 1000ms apart -> joined
        json!({ "type": "system", "subtype": "informational", "timestamp": "2026-10-05T10:00:00.000Z", "content": "Line 1" }),
        json!({ "type": "system", "subtype": "informational", "timestamp": "2026-10-05T10:00:01.000Z", "content": "Line 2" }),
        // Same text from local_command within 1000ms -> deduped
        json!({ "type": "system", "subtype": "local_command", "timestamp": "2026-10-05T10:00:00.500Z", "content": "<local-command-stdout>Line 2</local-command-stdout>" }),
        // Informational 1001ms after first (1001ms boundary!) -> separate notice
        json!({ "type": "system", "subtype": "informational", "timestamp": "2026-10-05T10:00:01.001Z", "content": "Separate" }),
        // Long local_command (> 4000 chars) -> capped with ellipsis
        json!({ "type": "system", "subtype": "local_command", "timestamp": "2026-10-05T10:00:10.000Z", "content": format!("<local-command-stdout>{}</local-command-stdout>", "a".repeat(4005)) }),
    ]);
    let turns = parse_claude_transcript(&text, MAX_TURNS, ClaudeTranscriptOptions::default());
    assert_eq!(turns.len(), 3);
    assert!(
        matches!(&turns[0].parts[0], ConversationPart::Notice { text, source } if text == "Line 1\nLine 2" && source.as_deref() == Some("informational"))
    );
    assert!(
        matches!(&turns[1].parts[0], ConversationPart::Notice { text, source } if text == "Separate" && source.as_deref() == Some("informational"))
    );
    if let ConversationPart::Notice { text, source } = &turns[2].parts[0] {
        assert_eq!(source.as_deref(), Some("local-command"));
        assert!(text.ends_with('\u{2026}'));
        assert_eq!(text.chars().count(), 4001);
    } else {
        panic!("expected notice");
    }
}

#[test]
fn bash_mode_input_and_streams_and_origin_guard() {
    let text = jsonl(&[
        json!({ "type": "user", "timestamp": "2026-10-05T10:00:00Z", "message": { "role": "user", "content": "<bash-input>ls -la</bash-input>" } }),
        json!({ "type": "user", "timestamp": "2026-10-05T10:00:01Z", "message": { "role": "user", "content": "<bash-stdout>file.txt  \n</bash-stdout><bash-stderr>err  </bash-stderr>" } }),
        // Single stderr stream
        json!({ "type": "user", "timestamp": "2026-10-05T10:00:02Z", "message": { "role": "user", "content": "<bash-input>false</bash-input>" } }),
        json!({ "type": "user", "timestamp": "2026-10-05T10:00:03Z", "message": { "role": "user", "content": "<bash-stderr>failed</bash-stderr>" } }),
        // User prompt with origin quoting <bash-input> is NOT bash mode
        json!({ "type": "user", "origin": { "kind": "human" }, "timestamp": "2026-10-05T10:00:04Z", "message": { "role": "user", "content": "<bash-input>quoted</bash-input>" } }),
    ]);
    let turns = parse_claude_transcript(&text, MAX_TURNS, ClaudeTranscriptOptions::default());
    assert_eq!(turns.len(), 3);
    assert!(matches!(
        &turns[0].parts[0],
        ConversationPart::Shell { command, stdout: Some(out), stderr: Some(err) }
        if command == "ls -la" && out == "file.txt" && err == "err"
    ));
    assert!(matches!(
        &turns[1].parts[0],
        ConversationPart::Shell { command, stdout: Some(out), stderr: Some(err) }
        if command == "false" && out.is_empty() && err == "failed"
    ));
    assert!(matches!(
        &turns[2].parts[0],
        ConversationPart::Text { text, .. } if text == "<bash-input>quoted</bash-input>"
    ));
}

#[test]
fn unwrap_pastes_valid_invalid_and_is_command_entry() {
    assert_eq!(
        unwrap_pastes(
            "\n<pasted_content id=\"abc-1_2\">\nhello\nworld\n</pasted_content id=\"abc-1_2\">\n"
        ),
        "hello\nworld"
    );
    // Mismatched id preserved
    let mismatch = "<pasted_content id=\"a\">\nbody\n</pasted_content id=\"b\">";
    assert_eq!(unwrap_pastes(mismatch), mismatch);
    // ID > 64 chars preserved
    let long_id = "x".repeat(65);
    let long_paste =
        format!("<pasted_content id=\"{long_id}\">\nbody\n</pasted_content id=\"{long_id}\">");
    assert_eq!(unwrap_pastes(&long_paste), long_paste);

    // is_command_entry: bundled skill echo is NOT a command entry, builtin command IS
    let debug_echo = "<command-message>debug</command-message><command-name>/debug</command-name><command-args>issue</command-args>";
    let clear_echo = "<command-message>clear</command-message><command-name>/clear</command-name><command-args></command-args>";
    assert!(!is_command_entry(debug_echo, &record(&json!({}))));
    assert!(is_command_entry(clear_echo, &record(&json!({}))));
    assert!(is_command_entry(
        "<local-command-caveat>x</local-command-caveat>",
        &record(&json!({}))
    ));
    assert!(is_command_entry(
        "<bash-stdout>hi</bash-stdout>",
        &record(&json!({}))
    ));
    assert!(!is_command_entry(
        "<bash-stdout>hi</bash-stdout>",
        &record(&json!({ "origin": {} }))
    ));
}

#[test]
fn handback_pairs_both_orders_within_same_turn() {
    let mut subagents = HashMap::new();
    subagents.insert(
        "s1".to_owned(),
        SubagentDetail {
            title: Some("Investigator".into()),
            agent: Some("explore".into()),
        },
    );
    let pointer = "This agent's report was delivered to you as a message from \"s1\" (its SubagentHandback call).";
    let body = "[Subagent hand-back] Report:\n  Root cause found\n  Line 2";
    let hb = json!({
        "type": "user",
        "isMeta": true,
        "timestamp": "2026-10-05T10:00:01Z",
        "origin": { "kind": "peer", "from": "s1", "msg_id": "m1", "senderTaskId": "s1", "name": "explore", "body": body },
        "message": { "role": "user", "content": body }
    });
    let notif = json!({
        "type": "queue-operation",
        "operation": "enqueue",
        "timestamp": "2026-10-05T10:00:02Z",
        "content": format!("<task-notification><task-id>s1</task-id><tool-use-id>tu1</tool-use-id><status>completed</status><summary>Agent \"Fallback\" finished</summary><result>{pointer}</result></task-notification>")
    });

    // Order 1: handback before notification -> replaces notice in-place preserving handback ts
    let t1 = parse_claude_transcript(
        &jsonl(&[hb.clone(), notif.clone()]),
        MAX_TURNS,
        ClaudeTranscriptOptions {
            subagents: subagents.clone(),
            ..Default::default()
        },
    );
    assert_eq!(t1.len(), 1);
    assert_eq!(t1[0].ts.as_deref(), Some("2026-10-05T10:00:01Z"));
    if let ConversationPart::TaskResult { tasks } = &t1[0].parts[0] {
        assert_eq!(tasks[0].title, "Investigator");
        assert_eq!(tasks[0].result, "Root cause found\nLine 2");
        assert_eq!(tasks[0].result_cut, None);
    } else {
        panic!("expected task_result");
    }

    // Order 2: notification before handback -> fills card in-place
    let t2 = parse_claude_transcript(
        &jsonl(&[notif, hb]),
        MAX_TURNS,
        ClaudeTranscriptOptions {
            subagents,
            ..Default::default()
        },
    );
    assert_eq!(t2.len(), 1);
    if let ConversationPart::TaskResult { tasks } = &t2[0].parts[0] {
        assert_eq!(tasks[0].result, "Root cause found\nLine 2");
    } else {
        panic!("expected task_result");
    }
}

#[test]
fn cancelled_prompt_sibling_replacement_vs_answered_prompt() {
    let text = jsonl(&[
        // First prompt (unanswered) with parent p0
        json!({ "type": "user", "parentUuid": "p0", "timestamp": "2026-10-05T10:00:00Z", "message": { "role": "user", "content": "typo prompt" } }),
        // Resent sibling with same parentUuid p0 -> replaces previous
        json!({ "type": "user", "parentUuid": "p0", "timestamp": "2026-10-05T10:00:01Z", "message": { "role": "user", "content": "fixed prompt" } }),
        // Assistant answers -> marks prompt answered
        json!({ "type": "assistant", "timestamp": "2026-10-05T10:00:02Z", "message": { "role": "assistant", "stop_reason": "end_turn", "content": [{ "type": "text", "text": "done" }] } }),
        // Another user prompt with same parentUuid p0 -> NOT replaced because answered
        json!({ "type": "user", "parentUuid": "p0", "timestamp": "2026-10-05T10:00:03Z", "message": { "role": "user", "content": "follow up" } }),
    ]);
    let turns = parse_claude_transcript(&text, MAX_TURNS, ClaudeTranscriptOptions::default());
    assert_eq!(turns.len(), 3);
    assert!(
        matches!(&turns[0].parts[0], ConversationPart::Text { text, .. } if text == "fixed prompt")
    );
    assert!(
        matches!(&turns[1].parts[0], ConversationPart::Text { text, phase: Some(TextPhase::FinalAnswer), .. } if text == "done")
    );
    assert!(
        matches!(&turns[2].parts[0], ConversationPart::Text { text, .. } if text == "follow up")
    );
}

#[test]
fn code_mode_repl_poll_poll_events_and_virtual_calls() {
    let text = jsonl(&[
        json!({ "type": "user", "timestamp": "2026-10-05T10:00:00Z", "message": { "role": "user", "content": "run script" } }),
        // Assistant calls REPL
        json!({ "type": "assistant", "timestamp": "2026-10-05T10:00:01Z", "message": { "role": "assistant", "stop_reason": "tool_use", "content": [
            { "type": "tool_use", "id": "repl1", "name": "REPL", "input": { "code": "work()", "description": "run work" } }
        ] } }),
        // Dispatched #7
        json!({ "type": "user", "timestamp": "2026-10-05T10:00:02Z", "message": { "role": "user", "content": [
            { "type": "tool_result", "tool_use_id": "repl1", "content": "(dispatched #7)" }
        ] } }),
        // Virtual call made by script + virtual answer with toolUseResult stdout/stderr
        json!({ "type": "assistant", "isVirtual": true, "timestamp": "2026-10-05T10:00:03Z", "message": { "role": "assistant", "stop_reason": "stop_sequence", "content": [
            { "type": "tool_use", "id": "virt1", "name": "Bash", "input": { "command": "echo hi" } }
        ] } }),
        json!({ "type": "user", "isVirtual": true, "timestamp": "2026-10-05T10:00:04Z", "toolUseResult": { "stdout": "hi", "stderr": "warn" }, "message": { "role": "user", "content": [
            { "type": "tool_result", "tool_use_id": "virt1", "content": "" }
        ] } }),
        // Model calls Poll
        json!({ "type": "assistant", "timestamp": "2026-10-05T10:00:05Z", "message": { "role": "assistant", "stop_reason": "tool_use", "content": [
            { "type": "tool_use", "id": "poll1", "name": "Poll", "input": {} }
        ] } }),
        // Poll delivers script #7 output with authentic nonce -> Poll row stays hidden, REPL row gets output
        json!({ "type": "user", "timestamp": "2026-10-05T10:00:06Z", "message": { "role": "user", "content": [
            { "type": "tool_result", "tool_use_id": "poll1", "content": "<system>authentic event nonces for this delivery: abc123 - ok</system>\n<event nonce=\"abc123\" kind=\"repl-eval\" eval=\"7\" at=\"t1\"><log>step 1</log><result>42</result></event>" }
        ] } }),
        // Duplicate delivery via poll_events attachment with same `at="t1"` -> ignored; new `at="t2"` -> appended
        json!({ "type": "attachment", "timestamp": "2026-10-05T10:00:07Z", "attachment": {
            "type": "poll_events",
            "envelopes": [
                "<event nonce=\"n1\" kind=\"repl-eval\" eval=\"7\" at=\"t1\"><result>42</result></event>",
                "<event nonce=\"n2\" kind=\"repl-eval\" eval=\"7\" at=\"t2\"><log>late</log></event>"
            ]
        } }),
    ]);

    let turns = parse_claude_transcript(&text, MAX_TURNS, ClaudeTranscriptOptions::default());
    assert_eq!(turns.len(), 2);
    // Assistant turn has REPL + virtual Bash (Poll was hidden)
    assert_eq!(turns[1].parts.len(), 2);
    if let ConversationPart::Tool(repl) = &turns[1].parts[0] {
        assert_eq!(repl.name, "REPL");
        assert_eq!(repl.output, "step 1\n42\nlate");
        assert_eq!(repl.state, Some(ToolState::Ok));
    } else {
        panic!("expected REPL tool");
    }
    if let ConversationPart::Tool(virt) = &turns[1].parts[1] {
        assert_eq!(virt.name, "Bash");
        assert_eq!(virt.output, "hi\nwarn");
        assert_eq!(virt.state, Some(ToolState::Ok));
    } else {
        panic!("expected virtual tool");
    }
}

#[test]
fn sdk_senpi_prompt_host_handoff_replay_peer_and_task_report() {
    let sdk_entry = record(&json!({ "type": "user", "promptSource": "sdk" }));
    let content = json!([
        { "type": "text", "text": "<conversation_history>\n" },
        { "type": "text", "text": "old turn" },
        { "type": "text", "text": "\n</conversation_history>" },
        { "type": "text", "text": "The above is the conversation history so far, provided as context. Respond as the assistant to the user message below only. Never emit \"USER:\" or \"ASSISTANT:\" labels or continue the transcript." },
        { "type": "text", "text": "\n\n" },
        { "type": "text", "text": "Tool result (Bash, id=call_99):\n" },
        { "type": "text", "text": "host output" },
        { "type": "text", "text": "\n\n" },
        { "type": "text", "text": "<system-reminder>ignore me</system-reminder><peer_message from=\"alice\">hello team</peer_message>" },
        { "type": "text", "text": "task completion name:audit id:st_abc123 agent:explore(claude-sonnet) status:completed duration:1m 2.5s tokens:500 tools:3\nresult:\"All clear\"\nnext:Use task_send({ to: \"st_abc123\", message: \"...\" }) to continue." },
        { "type": "text", "text": "Real user question" }
    ]);

    assert_eq!(entry_host_tool_results(&sdk_entry, Some(&content)).len(), 1);
    assert_eq!(host_tool_results(content.as_array().expect("arr")).len(), 1);

    let handoff = record(&json!({
        "is_error": true,
        "content": "PreToolUse:Bash hook error: Senpi executes this tool on the host and returns its result as the next user message"
    }));
    assert!(is_host_handoff(&handoff));

    let prompt = senpi_prompt(&sdk_entry, Some(&content));
    assert!(prompt.sdk);
    assert_eq!(prompt.hosts.len(), 1);
    assert_eq!(prompt.hosts[0].id, "call_99");
    assert_eq!(prompt.notices.len(), 2);
    assert!(
        matches!(&prompt.notices[0], ConversationPart::Notice { text, source } if text == "hello team" && source.as_deref() == Some("peer:alice"))
    );
    if let ConversationPart::TaskResult { tasks } = &prompt.notices[1] {
        assert_eq!(tasks[0].id, "st_abc123");
        assert_eq!(tasks[0].title, "audit");
        assert_eq!(tasks[0].agent.as_deref(), Some("explore"));
        assert_eq!(tasks[0].model.as_deref(), Some("claude-sonnet"));
        assert_eq!(tasks[0].status, TaskStatus::Completed);
        assert_eq!(
            tasks[0]
                .duration_ms
                .as_ref()
                .and_then(serde_json::Number::as_u64),
            Some(62_500)
        );
        assert_eq!(
            tasks[0]
                .tokens
                .as_ref()
                .and_then(serde_json::Number::as_u64),
            Some(500)
        );
        assert_eq!(
            tasks[0]
                .tool_calls
                .as_ref()
                .and_then(serde_json::Number::as_u64),
            Some(3)
        );
        assert_eq!(tasks[0].result, "All clear");
    } else {
        panic!("expected task_result");
    }

    // End-to-end through parse_claude_transcript with PreToolUse handoff
    let full = jsonl(&[
        json!({ "type": "assistant", "timestamp": "2026-10-05T10:00:00Z", "message": { "role": "assistant", "stop_reason": "tool_use", "content": [
            { "type": "tool_use", "id": "call_99", "name": "Bash", "input": { "command": "ls" } }
        ] } }),
        json!({ "type": "user", "timestamp": "2026-10-05T10:00:01Z", "message": { "role": "user", "content": [
            { "type": "tool_result", "tool_use_id": "call_99", "is_error": true, "content": "PreToolUse:Bash hook error: Senpi runs this tool on the host and returns its result as the next user message" }
        ] } }),
        json!({ "type": "user", "promptSource": "sdk", "uuid": UUID_1, "timestamp": "2026-10-05T10:00:02Z", "message": { "role": "user", "content": content } }),
    ]);
    let turns = parse_claude_transcript(&full, MAX_TURNS, ClaudeTranscriptOptions::default());
    // Assistant turn's tool call got "host output" with state Ok (not error)
    let tool = turns
        .iter()
        .flat_map(|t| &t.parts)
        .find_map(|p| match p {
            ConversationPart::Tool(t) => Some(t),
            _ => None,
        })
        .expect("tool");
    assert_eq!(tool.output, "host output");
    assert_eq!(tool.state, Some(ToolState::Ok));
    assert_eq!(tool.error, None);
    // Final user prompt has "Real user question"
    assert!(turns.iter().any(|t| matches!(&t.parts[..], [ConversationPart::Text { text, .. }] if text == "Real user question")));
}

#[test]
fn images_without_picture_bytes_and_skill_status_transitions() {
    let img_blk = json!({ "type": "image", "source": { "type": "base64", "media_type": "image/png", "data": PNG_B64 } });
    assert_eq!(claude_image_type(&img_blk), Some("image/png"));
    let imgs = claude_images(Some(UUID_1), std::slice::from_ref(&img_blk), &[2]);
    assert_eq!(imgs.len(), 1);
    assert_eq!(imgs[0].ref_id, format!("{UUID_1}:2:0"));

    // without_picture_bytes keeps 16 chars for normal base64 and clears oversized > 8 MiB
    let small_json = format!(r#"{{"data":"{PNG_B64}"}}"#);
    assert_eq!(
        without_picture_bytes(&small_json),
        format!(r#"{{"data":"{}"}}"#, &PNG_B64[..16])
    );
    let huge = "A".repeat((MAX_IMAGE_BYTES * 4) / 3 + 16);
    let huge_json = format!(r#"{{"base64":"{huge}"}}"#);
    assert_eq!(without_picture_bytes(&huge_json), r#"{"base64":""}"#);

    assert_eq!(
        claude_result_text(Some(&json!([{ "text": "a" }, { "text": 42 }]))),
        "a42"
    );

    // Skill tool_use transitions from requested -> loaded / failed
    let text = jsonl(&[
        json!({ "type": "assistant", "timestamp": "2026-10-05T10:00:00Z", "thinkingDisplay": "updates", "message": { "role": "assistant", "stop_reason": "tool_use", "content": [
            { "type": "thinking", "thinking": "Checking skill" },
            { "type": "tool_use", "id": "sk1", "name": "Skill", "input": { "skill": "deploy" } },
            { "type": "tool_use", "id": "sk2", "name": "Skill", "input": { "skill": "broken" } }
        ] } }),
        json!({ "type": "user", "uuid": UUID_1, "timestamp": "2026-10-05T10:00:01Z", "message": { "role": "user", "content": [
            { "type": "tool_result", "tool_use_id": "sk1", "content": "loaded" },
            { "type": "tool_result", "tool_use_id": "sk2", "is_error": true, "content": "missing" }
        ] } }),
    ]);
    let turns = parse_claude_transcript(&text, MAX_TURNS, ClaudeTranscriptOptions::default());
    assert_eq!(turns.len(), 1);
    assert!(
        matches!(&turns[0].parts[0], ConversationPart::Text { text, phase: Some(TextPhase::Commentary), .. } if text == "Checking skill")
    );
    if let ConversationPart::Tool(t1) = &turns[0].parts[1] {
        assert_eq!(t1.summary, "deploy");
        assert_eq!(
            t1.skill.as_ref().map(|s| s.status),
            Some(SkillStatus::Loaded)
        );
        assert_eq!(t1.state, Some(ToolState::Ok));
    } else {
        panic!("expected skill tool 1");
    }
    if let ConversationPart::Tool(t2) = &turns[0].parts[2] {
        assert_eq!(
            t2.skill.as_ref().map(|s| s.status),
            Some(SkillStatus::Failed)
        );
        assert_eq!(t2.state, Some(ToolState::Error));
    } else {
        panic!("expected skill tool 2");
    }
}

#[test]
fn claude_turn_end_last_turn_end_and_transcript_start_on_temp_files() {
    let tmp = make_temp_dir("fs");

    // 1. claude_turn_end ignores sidechain, meta, compact, virtual, local lines
    let running_txt = jsonl(&[
        json!({ "type": "user", "timestamp": "2026-10-05T10:00:00.000Z", "message": { "role": "user", "content": "hi" } }),
        json!({ "type": "assistant", "isSidechain": true, "message": { "role": "assistant", "content": [{ "type": "text", "text": "side" }] } }),
        json!({ "type": "assistant", "isVirtual": true, "message": { "role": "assistant", "content": [{ "type": "text", "text": "virt" }] } }),
    ]);
    assert_eq!(claude_turn_end(&running_txt), Some(ClaudeTurnEnd::Running));

    let failed_txt = jsonl(&[
        json!({ "type": "user", "message": { "role": "user", "content": "hi" } }),
        json!({ "type": "assistant", "isApiErrorMessage": true, "message": { "role": "assistant", "content": [{ "type": "text", "text": "429" }] } }),
        json!({ "type": "user", "message": { "role": "user", "content": "<local-command-stdout>ignored</local-command-stdout>" } }),
    ]);
    assert_eq!(claude_turn_end(&failed_txt), Some(ClaudeTurnEnd::Failed));

    let answered_txt = jsonl(&[
        json!({ "type": "user", "timestamp": "2026-10-05T10:00:05.000Z", "message": { "role": "user", "content": "hi" } }),
        json!({ "type": "assistant", "timestamp": "2026-10-05T10:00:06.000Z", "message": { "role": "assistant", "stop_reason": "end_turn", "content": [{ "type": "text", "text": "ok" }] } }),
    ]);
    assert_eq!(
        claude_turn_end(&answered_txt),
        Some(ClaudeTurnEnd::Answered)
    );

    // Queued command prompt sets Running
    let queued_txt = format!(
        "{answered_txt}\n{}",
        serde_json::to_string(&json!({
            "type": "attachment",
            "attachment": { "type": "queued_command", "commandMode": "prompt" }
        }))
        .expect("json")
    );
    assert_eq!(claude_turn_end(&queued_txt), Some(ClaudeTurnEnd::Running));

    // 2. claude_last_turn_end & claude_transcript_start on real temp files
    let p_good = tmp.join("good.jsonl");
    fs::write(&p_good, format!("{answered_txt}\n")).expect("write");
    let pf_good = plain_file(&p_good).expect("plain");
    assert_eq!(
        claude_last_turn_end(&p_good, &pf_good, 0, DEFAULT_TAIL_BYTES),
        Some(ClaudeTurnEnd::Answered)
    );
    assert_eq!(
        claude_transcript_start(&p_good, &pf_good, DEFAULT_HEAD_BYTES),
        parse_iso_timestamp_ms("2026-10-05T10:00:05.000Z")
    );

    // Missing trailing newline -> both return None
    let p_partial = tmp.join("partial.jsonl");
    fs::write(&p_partial, &answered_txt).expect("write");
    let pf_partial = plain_file(&p_partial).expect("plain");
    assert_eq!(
        claude_last_turn_end(&p_partial, &pf_partial, 0, DEFAULT_TAIL_BYTES),
        None
    );

    // Assistant-first transcript -> claude_transcript_start returns None
    let p_asst = tmp.join("asst.jsonl");
    fs::write(
        &p_asst,
        format!(
            "{}\n",
            serde_json::to_string(&json!({
                "type": "assistant",
                "timestamp": "2026-10-05T10:00:00.000Z",
                "message": { "role": "assistant", "content": [{ "type": "text", "text": "hi" }] }
            }))
            .expect("json")
        ),
    )
    .expect("write");
    let pf_asst = plain_file(&p_asst).expect("plain");
    assert_eq!(
        claude_transcript_start(&p_asst, &pf_asst, DEFAULT_HEAD_BYTES),
        None
    );

    // Tool-result-first transcript -> claude_transcript_start returns None
    let p_res = tmp.join("res.jsonl");
    fs::write(
        &p_res,
        format!(
            "{}\n",
            serde_json::to_string(&json!({
                "type": "user",
                "timestamp": "2026-10-05T10:00:00.000Z",
                "message": { "role": "user", "content": [{ "type": "tool_result", "tool_use_id": "t1", "content": "ok" }] }
            }))
            .expect("json")
        ),
    )
    .expect("write");
    let pf_res = plain_file(&p_res).expect("plain");
    assert_eq!(
        claude_transcript_start(&p_res, &pf_res, DEFAULT_HEAD_BYTES),
        None
    );

    let _ = fs::remove_dir_all(&tmp);
}

#[test]
fn claude_streaming_snapshot_compact_and_context_clear() {
    let mut parser = create_claude_transcript_parser(ClaudeTranscriptOptions::default());
    parser.write(&jsonl(&[
        json!({ "type": "user", "timestamp": "2026-10-05T10:00:00Z", "message": { "role": "user", "content": "first" } }),
        json!({ "type": "user", "isCompactSummary": true, "timestamp": "2026-10-05T10:00:01Z", "message": { "role": "user", "content": [{ "type": "text", "text": "summary A" }, { "type": "text", "text": "summary B" }] } }),
    ]));

    let preview = parser.snapshot(
        &serde_json::to_string(&json!({
            "type": "assistant",
            "timestamp": "2026-10-05T10:00:02Z",
            "isApiErrorMessage": true,
            "message": { "role": "assistant", "content": [{ "type": "text", "text": "rate limit" }] }
        }))
        .expect("json"),
    );
    assert_eq!(preview.len(), 3);
    assert!(
        matches!(&preview[2].parts[0], ConversationPart::Text { text, failed: Some(true), .. } if text == "rate limit")
    );

    // State was not mutated by preview
    let committed = parser.snapshot("");
    assert_eq!(committed.len(), 2);
    assert!(
        matches!(&committed[1].parts[0], ConversationPart::Compact { text, .. } if text == "summary A\nsummary B")
    );

    // Context clear resets everything
    parser.write(
        &serde_json::to_string(&json!({
            "type": "user",
            "message": { "role": "user", "content": "<command-name>/clear</command-name>" }
        }))
        .expect("json"),
    );
    assert!(parser.snapshot("").is_empty());
}

#[test]
fn claude_poll_with_other_event_renders_poll_row() {
    let text = jsonl(&[
        json!({ "type": "assistant", "timestamp": "2026-10-05T10:00:00Z", "message": { "role": "assistant", "stop_reason": "tool_use", "content": [
            { "type": "tool_use", "id": "r1", "name": "REPL", "input": { "code": "1" } },
            { "type": "tool_use", "id": "p1", "name": "Poll", "input": {} }
        ] } }),
        json!({ "type": "user", "timestamp": "2026-10-05T10:00:01Z", "message": { "role": "user", "content": [
            { "type": "tool_result", "tool_use_id": "r1", "content": "(dispatched #1)" },
            { "type": "tool_result", "tool_use_id": "p1", "content": "<system>authentic event nonces for this delivery: n1, n2 - ok</system>\n<event nonce=\"n1\" kind=\"repl-status\" eval=\"1\">still running</event>\n<event nonce=\"n2\" kind=\"alert\">Watch &amp; check</event>" }
        ] } }),
    ]);
    let turns = parse_claude_transcript(&text, MAX_TURNS, ClaudeTranscriptOptions::default());
    assert_eq!(turns.len(), 1);
    assert_eq!(turns[0].parts.len(), 2);
    if let ConversationPart::Tool(poll) = &turns[0].parts[1] {
        assert_eq!(poll.name, "Poll");
        assert_eq!(poll.output, "Watch & check");
        assert_eq!(poll.state, Some(ToolState::Ok));
    } else {
        panic!("expected Poll tool");
    }
}

#[test]
fn claude_repl_immediate_error_and_turn_ended_dispatched_receipt() {
    let text = jsonl(&[
        json!({ "type": "assistant", "timestamp": "2026-10-05T10:00:00Z", "message": { "role": "assistant", "stop_reason": "tool_use", "content": [
            { "type": "tool_use", "id": "r1", "name": "REPL", "input": { "code": "throw 1" } },
            { "type": "tool_use", "id": "r2", "name": "REPL", "input": { "code": "slow()" } }
        ] } }),
        json!({ "type": "user", "timestamp": "2026-10-05T10:00:01Z", "message": { "role": "user", "content": [
            { "type": "tool_result", "tool_use_id": "r1", "content": "<repl-output eval=\"3\"><log>starting</log><error>boom &lt;1&gt;</error></repl-output>" },
            { "type": "tool_result", "tool_use_id": "r2", "content": "(dispatched #9)" }
        ] } }),
        // Assistant finishes turn -> dispatched #9 gets receipt "(dispatched #9)" and state Ok
        json!({ "type": "assistant", "timestamp": "2026-10-05T10:00:02Z", "message": { "role": "assistant", "stop_reason": "end_turn", "content": [
            { "type": "text", "text": "Done for now" }
        ] } }),
    ]);
    let turns = parse_claude_transcript(&text, MAX_TURNS, ClaudeTranscriptOptions::default());
    assert_eq!(turns.len(), 1);
    if let ConversationPart::Tool(t1) = &turns[0].parts[0] {
        assert_eq!(t1.output, "starting\nboom <1>");
        assert_eq!(t1.error, Some(true));
        assert_eq!(t1.state, Some(ToolState::Error));
    } else {
        panic!("expected r1");
    }
    if let ConversationPart::Tool(t2) = &turns[0].parts[1] {
        assert_eq!(t2.output, "(dispatched #9)");
        assert_eq!(t2.state, Some(ToolState::Ok));
    } else {
        panic!("expected r2");
    }
}

#[test]
fn claude_notice_splicing_while_at_work_vs_settled() {
    let text = jsonl(&[
        // Assistant at work (tool_use) -> notice splices BEFORE assistant turn
        json!({ "type": "assistant", "timestamp": "2026-10-05T10:00:00Z", "message": { "role": "assistant", "stop_reason": "tool_use", "content": [
            { "type": "tool_use", "id": "c1", "name": "Bash", "input": { "command": "ls" } }
        ] } }),
        json!({ "type": "system", "subtype": "informational", "timestamp": "2026-10-05T10:00:01Z", "content": "Mid-work notice" }),
        // Assistant ends turn -> subsequent notice appends AFTER assistant turn
        json!({ "type": "assistant", "timestamp": "2026-10-05T10:00:02Z", "message": { "role": "assistant", "stop_reason": "end_turn", "content": [
            { "type": "text", "text": "All done" }
        ] } }),
        json!({ "type": "system", "subtype": "informational", "timestamp": "2026-10-05T10:00:05Z", "content": "After-work notice" }),
    ]);
    let turns = parse_claude_transcript(&text, MAX_TURNS, ClaudeTranscriptOptions::default());
    assert_eq!(turns.len(), 3);
    assert_eq!(turns[0].role, TurnRole::User);
    assert!(
        matches!(&turns[0].parts[0], ConversationPart::Notice { text, .. } if text == "Mid-work notice")
    );
    assert_eq!(turns[1].role, TurnRole::Assistant);
    assert_eq!(turns[2].role, TurnRole::User);
    assert!(
        matches!(&turns[2].parts[0], ConversationPart::Notice { text, .. } if text == "After-work notice")
    );
}

#[test]
fn claude_queued_human_prompt_and_task_notification_attachment_dedup() {
    let notif_xml = "<task-notification><task-id>bg1</task-id><tool-use-id>tu1</tool-use-id><status>failed</status><summary>Agent \"Scout\" failed</summary><result>timeout</result></task-notification>";
    let text = jsonl(&[
        json!({
            "type": "attachment",
            "timestamp": "2026-10-05T10:00:00Z",
            "attachment": {
                "type": "queued_command",
                "commandMode": "prompt",
                "origin": { "kind": "human" },
                "prompt": "Queued question"
            }
        }),
        json!({
            "type": "attachment",
            "timestamp": "2026-10-05T10:00:01Z",
            "attachment": {
                "commandMode": "task-notification",
                "prompt": notif_xml
            }
        }),
        // Same notification echoed via queue-operation -> deduplicated!
        json!({
            "type": "queue-operation",
            "operation": "enqueue",
            "timestamp": "2026-10-05T10:00:02Z",
            "content": notif_xml
        }),
    ]);
    let turns = parse_claude_transcript(&text, MAX_TURNS, ClaudeTranscriptOptions::default());
    assert_eq!(turns.len(), 2);
    assert!(
        matches!(&turns[0].parts[0], ConversationPart::Text { text, .. } if text == "Queued question")
    );
    if let ConversationPart::TaskResult { tasks } = &turns[1].parts[0] {
        assert_eq!(tasks.len(), 1);
        assert_eq!(tasks[0].status, TaskStatus::Failed);
        assert_eq!(tasks[0].title, "Scout");
        assert_eq!(tasks[0].result, "timeout");
    } else {
        panic!("expected task_result");
    }
}

#[test]
fn claude_senpi_recovered_replay_and_fallback_model_task_report() {
    let sdk_entry = record(&json!({ "type": "user", "entrypoint": "sdk-ts" }));
    let content = json!([
        { "type": "text", "text": "<conversation_history>\n" },
        { "type": "text", "text": "prev" },
        { "type": "text", "text": "\n</conversation_history>" },
        { "type": "text", "text": "<recovered_tool_results>\n" },
        { "type": "text", "text": "rec" },
        { "type": "text", "text": "\n</recovered_tool_results>" },
        { "type": "text", "text": "The above is the conversation history so far, provided as context. There is no new user message: the last entries are results of tool calls you made in your current turn, not anything the user sent. Continue that turn as the assistant. Never emit \"USER:\" or \"ASSISTANT:\" labels or continue the transcript." },
        { "type": "text", "text": "task completion (resumed turn) name:st_9 id:st_9 category:deep(model-a) fallback:m1->claude-opus status:aborted duration:850ms\nresult:\"stopped early\"\nresult_file:/tmp/r.txt\nnext:Use task_send({ to: \"st_9\", message: \"...\" }) to continue." }
    ]);

    let prompt = senpi_prompt(&sdk_entry, Some(&content));
    assert!(prompt.sdk);
    assert!(prompt.own.iter().all(Value::is_null));
    assert_eq!(prompt.notices.len(), 1);
    if let ConversationPart::TaskResult { tasks } = &prompt.notices[0] {
        assert_eq!(tasks[0].id, "st_9");
        // name === id -> falls back to agent ("deep")
        assert_eq!(tasks[0].title, "deep");
        assert_eq!(tasks[0].model.as_deref(), Some("claude-opus"));
        assert_eq!(tasks[0].status, TaskStatus::Cancelled);
        assert_eq!(
            tasks[0]
                .duration_ms
                .as_ref()
                .and_then(serde_json::Number::as_u64),
            Some(850)
        );
        assert_eq!(tasks[0].result, "stopped early");
    } else {
        panic!("expected task_result");
    }
}
