use std::collections::HashMap;
use std::fs;
use std::path::PathBuf;
use std::time::{SystemTime, UNIX_EPOCH};

use ovis_claude_transcript::js_blank::{
    is_js_blank, is_js_whitespace, js_trim, js_trim_end, js_trim_start,
};
use ovis_claude_transcript::stubs::{
    ConversationPart, ConversationTurn, SkillEvidence, SkillStatus, SubagentDetail,
    TaskNotification, TaskStatus, TextPhase, TurnRole, base64_size, inline_image_type,
    omp_blob_digest, omp_blob_image_type,
};
use ovis_claude_transcript::transcript_records::{
    MAX_TURNS, OMO_TASK_RESULT_MAX, OmpTranscriptOptions, TranscriptParser, agent_task_result,
    claude_handback, claude_handback_pointer, claude_peer_id, claude_peer_notice,
    create_omp_transcript_parser, hc_notes, is_context_clear, parse_omp_transcript, pi_image_block,
    pi_message, pi_notice, pi_prompt_images, pi_results, pi_subagent_results, record, result_text,
    tool_summary, with_hc_notes,
};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

const PNG_B64: &str =
    "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAQAAAC1HAwCAAAAC0lEQVR42mNk+A8AAQUBAScY42YAAAAASUVORK5CYII=";
const PNG_BYTES: &[u8] = &[
    0x89, 0x50, 0x4e, 0x47, 0x0d, 0x0a, 0x1a, 0x0a, 0x00, 0x00, 0x00, 0x0d, 0x49, 0x48, 0x44, 0x52,
];

fn make_temp_dir(label: &str) -> PathBuf {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .expect("clock")
        .as_nanos();
    let dir = std::env::temp_dir().join(format!(
        "ovis-tr-test-{label}-{}-{nanos}",
        std::process::id()
    ));
    fs::create_dir_all(&dir).expect("create temp dir");
    dir
}

// ============================================================================
// Ported 1:1 from work/ovis/server/transcript-records.parser.property.test.ts
// Original test name:
// "an invisible wake-up never folds previously final answers into a new answer (#483)"
// ============================================================================
#[test]
fn an_invisible_wakeup_never_folds_previously_final_answers_into_a_new_answer_483() {
    // Deterministic property cases covering lengths 2..=8 with varied integer payloads.
    let mut seed: u64 = 0x9e37_79b9_7f4a_7c15;
    let mut next_i64 = || -> i64 {
        seed = seed
            .wrapping_mul(6364136223846793005)
            .wrapping_add(1442695040888963407);
        (seed >> 33) as i64 - (1i64 << 30)
    };

    for case in 0..50 {
        let len = 2 + (case % 7);
        let values: Vec<i64> = (0..len).map(|_| next_i64()).collect();
        let timestamp =
            |seconds: usize| -> String { format!("2026-10-05T22:00:{seconds:02}.000Z") };
        let answers: Vec<String> = values
            .iter()
            .enumerate()
            .map(|(i, v)| format!("answer {i}: {v}"))
            .collect();

        let mut lines = vec![json!({
            "type": "message",
            "timestamp": timestamp(0),
            "message": { "role": "user", "content": [{ "type": "text", "text": "Check the files" }] }
        })];
        for (i, answer) in answers.iter().enumerate() {
            lines.push(json!({
                "type": "message",
                "timestamp": timestamp(2 * i + 1),
                "message": {
                    "role": "assistant",
                    "content": [{ "type": "text", "text": answer }],
                    "stopReason": "stop"
                }
            }));
            lines.push(json!({
                "type": "custom_message",
                "customType": "senpi-monitor:notification",
                "display": false,
                "timestamp": timestamp(2 * i + 2),
                "content": "<system-reminder>READY</system-reminder>"
            }));
        }

        let input = lines
            .iter()
            .map(|v| serde_json::to_string(v).expect("json"))
            .collect::<Vec<_>>()
            .join("\n");
        let turns = parse_omp_transcript(&input, MAX_TURNS, OmpTranscriptOptions::default());

        let assistant_texts: Vec<Vec<String>> = turns
            .into_iter()
            .filter(|t| t.role == TurnRole::Assistant)
            .map(|t| {
                t.parts
                    .into_iter()
                    .filter_map(|p| match p {
                        ConversationPart::Text { text, .. } => Some(text),
                        _ => None,
                    })
                    .collect()
            })
            .collect();
        let expected: Vec<Vec<String>> = answers.into_iter().map(|a| vec![a]).collect();
        assert_eq!(assistant_texts, expected);
    }
}

#[test]
fn js_whitespace_excludes_u0085_nel() {
    assert!(!is_js_whitespace('\u{0085}'));
    assert!(is_js_whitespace('\u{00A0}'));
    assert!(is_js_whitespace('\u{FEFF}'));
    assert_eq!(js_trim("\u{0085}abc\u{0085}"), "\u{0085}abc\u{0085}");
    assert_eq!(js_trim_start(" \t\u{0085}a"), "\u{0085}a");
    assert_eq!(js_trim_end("a\u{0085} \n"), "a\u{0085}");
    assert!(!is_js_blank("\u{0085}"));
    assert!(is_js_blank(" \t\r\n\u{2000}\u{3000}"));
}

#[test]
fn is_context_clear_all_sources_and_guards() {
    let custom_clear = json!({ "type": "custom", "customType": "context_clear" });
    assert!(is_context_clear(&custom_clear, "omp-transcript"));
    assert!(is_context_clear(&custom_clear, "pi-transcript"));
    assert!(!is_context_clear(&custom_clear, "codex-transcript"));
    assert!(!is_context_clear(&custom_clear, "scrollback"));
    assert!(!is_context_clear(&custom_clear, "claude-transcript"));

    let claude_clear = json!({
        "type": "user",
        "message": {
            "role": "user",
            "content": "  <command-name> /clear </command-name> <command-message>clear</command-message><command-args> </command-args> "
        }
    });
    assert!(is_context_clear(&claude_clear, "claude-transcript"));

    // Minimal envelope without message/args
    let minimal = json!({
        "type": "user",
        "message": { "role": "user", "content": "<command-name>/clear</command-name>" }
    });
    assert!(is_context_clear(&minimal, "claude-transcript"));

    // U+0085 NEL is NOT JS whitespace, so must not match
    let with_nel = json!({
        "type": "user",
        "message": { "role": "user", "content": "\u{0085}<command-name>/clear</command-name>" }
    });
    assert!(!is_context_clear(&with_nel, "claude-transcript"));

    // Meta / compact summary / prose quoting / non-user rejected
    let meta = json!({
        "type": "user",
        "isMeta": true,
        "message": { "role": "user", "content": "<command-name>/clear</command-name>" }
    });
    assert!(!is_context_clear(&meta, "claude-transcript"));

    let compact = json!({
        "type": "user",
        "isCompactSummary": true,
        "message": { "role": "user", "content": "<command-name>/clear</command-name>" }
    });
    assert!(!is_context_clear(&compact, "claude-transcript"));

    let prose = json!({
        "type": "user",
        "message": { "role": "user", "content": "Run <command-name>/clear</command-name> now" }
    });
    assert!(!is_context_clear(&prose, "claude-transcript"));
}

#[test]
fn hc_notes_nesting_sources_and_rejections() {
    // Single hc note
    let n1 = hc_notes("  <hc>t3 exited (signal 1)</hc>  ").expect("single hc");
    assert_eq!(n1.len(), 1);
    assert_eq!(n1[0].text, "t3 exited (signal 1)");
    assert_eq!(n1[0].source.as_deref(), Some("hc"));

    // Single peer note with nested <hc> quoted inside body
    let n2 = hc_notes(r#"<hc from="t7 review">saw <hc>inner</hc> ok</hc>"#).expect("nested");
    assert_eq!(n2.len(), 1);
    assert_eq!(n2[0].text, "saw <hc>inner</hc> ok");
    assert_eq!(n2[0].source.as_deref(), Some("peer:t7 review"));

    // Multiple hc notes allowed when all are source "hc"
    let n3 = hc_notes("<hc>one</hc>\n<hc>two</hc>").expect("multi hc");
    assert_eq!(n3.len(), 2);
    assert_eq!(n3[0].text, "one");
    assert_eq!(n3[1].text, "two");

    // Multiple notes where one names a sender -> rejected
    assert!(hc_notes(r#"<hc from="t1">one</hc><hc>two</hc>"#).is_none());
    // Empty body -> rejected
    assert!(hc_notes("<hc>   </hc>").is_none());
    // Unclosed or unmatched -> rejected
    assert!(hc_notes("<hc>unclosed").is_none());
    assert!(hc_notes("</hc>").is_none());
    // Leading/trailing non-blank or U+0085 NEL -> rejected
    assert!(hc_notes("prefix <hc>hi</hc>").is_none());
    assert!(hc_notes("<hc>hi</hc> suffix").is_none());
    assert!(hc_notes("\u{0085}<hc>hi</hc>").is_none());

    // with_hc_notes expands user single-text turn and preserves non-matching turns
    let turns = vec![
        ConversationTurn {
            role: TurnRole::User,
            ts: Some("2026-10-05T00:00:00Z".into()),
            end_ts: None,
            parts: vec![ConversationPart::Text {
                text: "<hc>a</hc>\n<hc>b</hc>".into(),
                phase: None,
                failed: None,
            }],
        },
        ConversationTurn {
            role: TurnRole::Assistant,
            ts: None,
            end_ts: None,
            parts: vec![ConversationPart::Text {
                text: "<hc>not user</hc>".into(),
                phase: None,
                failed: None,
            }],
        },
    ];
    let expanded = with_hc_notes(turns);
    assert_eq!(expanded.len(), 3);
    assert!(
        matches!(&expanded[0].parts[0], ConversationPart::Notice { text, source } if text == "a" && source.as_deref() == Some("hc"))
    );
    assert!(
        matches!(&expanded[1].parts[0], ConversationPart::Notice { text, source } if text == "b" && source.as_deref() == Some("hc"))
    );
    assert!(
        matches!(&expanded[2].parts[0], ConversationPart::Text { text, .. } if text == "<hc>not user</hc>")
    );
}

#[test]
fn claude_peer_notice_handback_and_peer_id() {
    // Meta user entry with cross-session-message fallback
    let meta_entry = json!({
        "type": "user",
        "isMeta": true,
        "origin": { "kind": "peer", "from": "sessA", "msg_id": "m1" },
        "message": {
            "content": "<cross-session-message from-name=\"reviewer\">\nLooks good!\n</cross-session-message>"
        }
    });
    let notice = claude_peer_notice(&meta_entry).expect("peer notice");
    assert_eq!(notice.text, "Looks good!");
    assert_eq!(notice.source.as_deref(), Some("peer:reviewer"));
    assert_eq!(claude_peer_id(&meta_entry).as_deref(), Some("sessA|m1"));

    // Queued attachment entry with explicit body & name
    let att_entry = json!({
        "type": "attachment",
        "attachment": {
            "type": "queued_command",
            "origin": {
                "kind": "peer",
                "from": "sub1",
                "msg_id": "m2",
                "senderTaskId": "t42",
                "name": "worker",
                "body": "[Subagent hand-back] header\n\n  \n  line 1\n  line 2   "
            }
        }
    });
    let att_notice = claude_peer_notice(&att_entry).expect("att notice");
    assert_eq!(att_notice.source.as_deref(), Some("peer:worker"));
    let hb = claude_handback(&att_entry).expect("handback");
    assert_eq!(hb.task_id, "t42");
    assert_eq!(hb.report, "line 1\nline 2");
    assert_eq!(claude_peer_id(&att_entry).as_deref(), Some("sub1|m2"));

    // Handback length boundary: exactly 16_000 allowed, 16_001 rejected
    let max_body = format!(
        "[Subagent hand-back] h\n  {}",
        "a".repeat(OMO_TASK_RESULT_MAX)
    );
    let ok_hb = json!({
        "type": "user",
        "isMeta": true,
        "origin": { "kind": "peer", "senderTaskId": "t1", "body": max_body }
    });
    assert!(claude_handback(&ok_hb).is_some());

    let over_body = format!(
        "[Subagent hand-back] h\n  {}",
        "a".repeat(OMO_TASK_RESULT_MAX + 1)
    );
    let bad_hb = json!({
        "type": "user",
        "isMeta": true,
        "origin": { "kind": "peer", "senderTaskId": "t1", "body": over_body }
    });
    assert!(claude_handback(&bad_hb).is_none());

    // Pointer regex
    assert_eq!(
        claude_handback_pointer(
            r#"This agent's report was delivered to you as a message from "a3e6" (its SubagentHandback call)."#
        )
        .as_deref(),
        Some("a3e6")
    );
    assert!(claude_handback_pointer("ordinary text").is_none());
}

#[test]
fn pi_message_normalization_and_results_with_blobs() {
    let tmp = make_temp_dir("blobs");
    let mut hasher = Sha256::new();
    hasher.update(PNG_BYTES);
    let good_digest = format!("{:x}", hasher.finalize());
    fs::write(tmp.join(&good_digest), PNG_BYTES).expect("write good blob");

    let bad_digest = "0".repeat(64);
    fs::write(tmp.join(&bad_digest), b"not matching hash").expect("write bad blob");

    assert_eq!(
        omp_blob_digest(
            Some("image/png"),
            Some(&format!("blob:sha256:{good_digest}"))
        )
        .as_deref(),
        Some(good_digest.as_str())
    );
    assert_eq!(
        omp_blob_image_type(
            &tmp,
            Some("image/png"),
            Some(&format!("blob:sha256:{good_digest}"))
        ),
        Some("image/png")
    );
    assert_eq!(
        omp_blob_image_type(
            &tmp,
            Some("image/png"),
            Some(&format!("blob:sha256:{bad_digest}"))
        ),
        None
    );

    // pi_message normalizes aliases & respects display: false
    let hidden = json!({ "type": "message", "display": false, "message": { "role": "user", "content": "x" } });
    assert!(pi_message(&hidden).is_none());

    let call_entry = json!({
        "type": "message",
        "message": {
            "role": "assistant",
            "content": [
                { "type": "toolCall", "toolName": "bash", "callId": "c1", "toolInput": { "command": "ls" } },
                { "type": "toolResult", "callId": "c1", "output": [
                    { "type": "text", "text": "ok" },
                    { "type": "image", "mimeType": "image/png", "data": format!("blob:sha256:{bad_digest}") },
                    { "type": "image", "mimeType": "image/png", "data": format!("blob:sha256:{good_digest}") },
                    { "type": "image", "media_type": "image/png", "data": PNG_B64 }
                ], "isError": true }
            ]
        }
    });
    let msg = pi_message(&call_entry).expect("normalized");
    let res = pi_results(&msg, Some(&tmp));
    assert_eq!(res.len(), 1);
    assert_eq!(res[0].id, "c1");
    assert_eq!(res[0].text, "ok");
    assert!(res[0].error);
    // Missing/corrupt blob holds its slot as None so index 1 stays good_digest!
    assert_eq!(
        res[0].images,
        vec![None, Some("image/png".into()), Some("image/png".into())]
    );

    // pi_image_block fetches inline image from normalized message
    let inline_blk = pi_image_block(&msg, "c1", 0).expect("inline image");
    assert_eq!(inline_blk.media_type, "image/png");
    assert_eq!(inline_blk.data, PNG_B64);
    assert!(pi_image_block(&msg, "missing", 0).is_none());

    // pi_prompt_images
    let user_entry = json!({
        "type": "message",
        "id": "msg-1",
        "message": {
            "role": "user",
            "content": [
                { "type": "image", "mimeType": "image/png", "data": PNG_B64 }
            ]
        }
    });
    let u_msg = pi_message(&user_entry).expect("user msg");
    let imgs = pi_prompt_images(&user_entry, &u_msg, Some(&tmp));
    assert_eq!(imgs.len(), 1);
    assert_eq!(imgs[0].ref_id, "pi-prompt:msg-1:0");
    assert_eq!(imgs[0].media_type, "image/png");

    let _ = fs::remove_dir_all(&tmp);
}

#[test]
fn pi_notice_filters_irc_and_harness_digest() {
    let irc_default = json!({
        "type": "custom_message",
        "customType": "irc:incoming",
        "content": "hello"
    });
    assert!(pi_notice(&irc_default).is_none());

    let irc_agent = json!({
        "type": "custom_message",
        "customType": "irc:relay",
        "attribution": "agent",
        "content": "hello"
    });
    assert!(pi_notice(&irc_agent).is_none());

    let irc_user = json!({
        "type": "custom_message",
        "customType": "irc:incoming",
        "attribution": "user",
        "content": "<system-notice>  hello world  </system-notice>"
    });
    let n = pi_notice(&irc_user).expect("user irc notice");
    assert_eq!(n.text, "hello world");
    assert_eq!(n.source.as_deref(), Some("irc:incoming"));

    let digest = json!({
        "type": "custom_message",
        "customType": "harness_digest",
        "display": true,
        "content": "digest"
    });
    assert!(pi_notice(&digest).is_none());

    let empty = json!({
        "type": "custom_message",
        "content": "<system-notice>   </system-notice>"
    });
    assert!(pi_notice(&empty).is_none());
}

#[test]
fn pi_subagent_results_single_multi_and_truncation() {
    let mut titles = HashMap::new();
    titles.insert("r1".to_owned(), "Audit auth".to_owned());

    let multi = json!({
        "type": "custom_message",
        "customType": "subagent-notify",
        "display": false,
        "content": "1. scout\nFound 2 bugs\n2. fixer\nPatched\n\nParent action: summarize",
        "details": {
            "runs": [
                { "runId": "r1", "agent": "scout", "status": "completed", "durationMs": 500 },
                { "runId": "r2", "agent": "fixer", "status": "paused", "durationMs": 250 },
                { "runId": "r3", "agent": "bad", "status": "errored" }
            ]
        }
    });
    // Missing "3. bad" in content -> grouped_texts returns empty so results are ""
    let res = pi_subagent_results(&multi, &titles).expect("multi runs");
    assert_eq!(res.len(), 3);
    assert_eq!(res[0].title, "Audit auth");
    assert_eq!(res[0].status, TaskStatus::Completed);
    assert_eq!(res[1].status, TaskStatus::Cancelled);
    assert_eq!(res[2].status, TaskStatus::Failed);
    assert_eq!(res[0].result, "");

    // Exact 2-run match populates grouped texts
    let two = json!({
        "type": "custom_message",
        "customType": "subagent-notify",
        "display": false,
        "content": "1. scout\nFound 2 bugs\n2. fixer\nPatched\n\nParent action: summarize",
        "details": {
            "runs": [
                { "runId": "r1", "agent": "scout", "status": "completed", "durationMs": 500 },
                { "runId": "r2", "agent": "fixer", "status": "stopped", "durationMs": 250 }
            ]
        }
    });
    let res2 = pi_subagent_results(&two, &titles).expect("two runs");
    assert_eq!(res2[0].result, "1. scout\nFound 2 bugs");
    assert_eq!(res2[1].result, "2. fixer\nPatched");

    // Single run truncation boundary (> 16_000)
    let long_out = "z".repeat(OMO_TASK_RESULT_MAX + 5);
    let single = json!({
        "type": "custom_message",
        "customType": "subagent-notify",
        "content": long_out,
        "details": { "runs": [{ "agent": "solo", "status": "completed" }] }
    });
    let res3 = pi_subagent_results(&single, &titles).expect("single run");
    assert_eq!(res3[0].id, "0");
    assert_eq!(res3[0].result.len(), OMO_TASK_RESULT_MAX);
    assert_eq!(res3[0].result_cut, Some(true));
}

#[test]
fn agent_task_result_title_precedence_and_cut() {
    let notice = TaskNotification {
        task_id: "t9".into(),
        tool_use_id: Some("tu9".into()),
        status: TaskStatus::Completed,
        summary: r#"Agent "Reviewer" finished"#.into(),
        result: "r".repeat(OMO_TASK_RESULT_MAX + 1),
        agent: true,
    };
    let with_detail = agent_task_result(
        &notice,
        Some(&SubagentDetail {
            title: Some("Custom Title".into()),
            agent: Some("explore".into()),
        }),
    );
    assert_eq!(with_detail.title, "Custom Title");
    assert_eq!(with_detail.agent.as_deref(), Some("explore"));
    assert_eq!(with_detail.result_cut, Some(true));
    assert_eq!(with_detail.result.len(), OMO_TASK_RESULT_MAX);

    let without_detail = agent_task_result(&notice, None);
    assert_eq!(without_detail.title, "Reviewer");
    assert_eq!(without_detail.agent, None);
}

#[test]
fn tool_summary_all_branches_and_120_char_cap() {
    // task batch
    let batch = record(&json!({
        "tasks": [
            { "task_summary": "First task" },
            { "description": "Second task" }
        ]
    }));
    assert_eq!(
        tool_summary("task", &batch),
        "First task \u{00b7} Second task"
    );

    // subagent label vs task
    assert_eq!(
        tool_summary("subagent", &record(&json!({ "label": "Scan" }))),
        "Scan"
    );
    assert_eq!(
        tool_summary("subagent", &record(&json!({ "task": "Check logs" }))),
        "Check logs"
    );

    // AskUserQuestion / ask_user / ask_question
    let ask_q = record(&json!({
        "questions": [
            { "question": "Q1?", "options": [{ "label": "A" }] },
            { "question": "Q2?", "options": [{ "label": "B" }] }
        ]
    }));
    assert_eq!(tool_summary("AskUserQuestion", &ask_q), "Q1? \u{00b7} Q2?");
    assert_eq!(
        tool_summary("ask_user", &record(&json!({ "question": "Proceed?" }))),
        "Proceed?"
    );

    // code+summary vs command+description vs fallback keys vs tool name
    assert_eq!(
        tool_summary("eval", &record(&json!({ "code": "1+1", "summary": "Add" }))),
        "Add"
    );
    assert_eq!(
        tool_summary(
            "Bash",
            &record(&json!({ "command": "ls", "description": "List files" }))
        ),
        "List files"
    );
    assert_eq!(
        tool_summary("Read", &record(&json!({ "file_path": "/a/b.rs" }))),
        "/a/b.rs"
    );
    assert_eq!(
        tool_summary("Glob", &record(&json!({ "pattern": "**/*.rs" }))),
        "**/*.rs"
    );
    assert_eq!(
        tool_summary("CustomTool", &record(&json!({}))),
        "CustomTool"
    );

    // 120-char cap
    let long_cmd = "a".repeat(150);
    assert_eq!(
        tool_summary("Bash", &record(&json!({ "command": long_cmd }))).len(),
        120
    );
}

#[test]
fn omp_parser_streaming_snapshot_isolation_compaction_skills_errors_and_truncation() {
    let mut parser = create_omp_transcript_parser(OmpTranscriptOptions {
        images: true,
        blobs: None,
        call_ids: true,
        task_titles: None,
    });

    // Chunk 1: skill-prompt, user skill invocation, assistant tool call + thinking + error
    let skill_prompt = json!({
        "type": "custom_message",
        "customType": "skill-prompt",
        "display": true,
        "timestamp": "2026-10-05T10:00:00Z",
        "details": { "name": "review", "args": "PR 1", "path": "/skills/review/SKILL.md" }
    });
    let legacy_skill = json!({
        "type": "message",
        "timestamp": "2026-10-05T10:00:01Z",
        "message": {
            "role": "user",
            "content": "<skill name=\"lint\" location=\"/skills/lint/SKILL.md\">\nbody\n</skill>\n\ncheck src"
        }
    });
    let tool_call = json!({
        "type": "message",
        "timestamp": "2026-10-05T10:00:02Z",
        "message": {
            "role": "assistant",
            "stopReason": "toolUse",
            "content": [
                { "type": "thinking", "thinking": "Plan step" },
                { "type": "toolCall", "id": "tc1", "name": "bash", "arguments": { "command": "cat big" }, "intent": "Read big file" }
            ]
        }
    });
    let chunk1 = format!(
        "{}\n{}\n{}\n{{torn line",
        serde_json::to_string(&skill_prompt).expect("json"),
        serde_json::to_string(&legacy_skill).expect("json"),
        serde_json::to_string(&tool_call).expect("json"),
    );
    parser.write(&chunk1);

    // Snapshot with preview tail must NOT mutate parser state
    let tail = serde_json::to_string(&json!({
        "type": "message",
        "timestamp": "2026-10-05T10:00:03Z",
        "message": { "role": "toolResult", "toolCallId": "tc1", "content": "preview output" }
    }))
    .expect("json");
    let snap_with_tail = parser.snapshot(&tail);
    let snap_clean = parser.snapshot("");
    assert_eq!(snap_with_tail.len(), 3);
    assert_eq!(snap_clean.len(), 3);
    // Preview had tool output, clean snapshot still has empty output
    if let ConversationPart::Tool(t) = &snap_with_tail[2].parts[1] {
        assert_eq!(t.output, "preview output");
    } else {
        panic!("expected tool");
    }
    if let ConversationPart::Tool(t) = &snap_clean[2].parts[1] {
        assert_eq!(t.output, "");
    } else {
        panic!("expected tool");
    }

    // Chunk 2: truncated toolResult (> 4000 chars), assistant error, compaction
    let big_out = "x".repeat(4005);
    let tool_res = json!({
        "type": "message",
        "timestamp": "2026-10-05T10:00:04Z",
        "message": {
            "role": "toolResult",
            "toolCallId": "tc1",
            "isError": true,
            "content": [{ "type": "text", "text": big_out }, { "type": "image", "mimeType": "image/png", "data": PNG_B64 }]
        }
    });
    let err_msg = json!({
        "type": "message",
        "timestamp": "2026-10-05T10:00:05Z",
        "message": { "role": "assistant", "stopReason": "error", "errorMessage": "429 overloaded", "content": [] }
    });
    let compact = json!({
        "type": "compaction",
        "timestamp": "2026-10-05T10:00:06Z",
        "summary": "Session compacted",
        "tokensBefore": 12000,
        "tokensAfter": 2000,
        "details": { "structuralYield": { "savedTokens": 10000 } }
    });
    let chunk2 = format!(
        "{}\n{}\n{}",
        serde_json::to_string(&tool_res).expect("json"),
        serde_json::to_string(&err_msg).expect("json"),
        serde_json::to_string(&compact).expect("json"),
    );
    parser.write(&chunk2);
    let turns = parser.snapshot("");
    assert_eq!(turns.len(), 4);

    // Check skill-prompt turn
    assert!(
        matches!(&turns[0].parts[0], ConversationPart::Text { text, .. } if text == "/skill:review PR 1")
    );
    assert!(
        matches!(&turns[0].parts[1], ConversationPart::Skill { skill } if skill.name == "review" && skill.evidence == SkillEvidence::Instructions && skill.status == SkillStatus::Loaded)
    );

    // Check legacy skill turn
    assert!(
        matches!(&turns[1].parts[0], ConversationPart::Text { text, .. } if text == "check src")
    );
    assert!(
        matches!(&turns[1].parts[1], ConversationPart::Skill { skill } if skill.name == "lint")
    );

    // Check tool truncation, error, image, and failed message
    if let ConversationPart::Tool(t) = &turns[2].parts[1] {
        assert_eq!(t.summary, "Read big file");
        assert_eq!(t.call_id.as_deref(), Some("tc1"));
        assert_eq!(t.error, Some(true));
        assert_eq!(t.output_ref.as_deref(), Some("tc1"));
        assert_eq!(t.output_size, Some(4005));
        assert!(t.output.ends_with("\n\u{2026} trimmed"));
        assert_eq!(t.images.as_ref().map(Vec::len), Some(1));
    } else {
        panic!("expected tool");
    }
    assert!(matches!(
        &turns[2].parts[2],
        ConversationPart::Text { text, failed: Some(true), .. } if text == "Error: 429 overloaded"
    ));

    // Check compaction tokens
    assert!(matches!(
        &turns[3].parts[0],
        ConversationPart::Compact {
            text,
            tokens_before: Some(12000),
            tokens_after: Some(2000),
            tokens_saved: Some(10000),
        } if text == "Session compacted"
    ));

    // Context clear resets all prior turns
    parser.write(
        &serde_json::to_string(&json!({ "type": "custom", "customType": "context_clear" }))
            .expect("json"),
    );
    assert!(parser.snapshot("").is_empty());
}

#[test]
fn omp_parser_max_turns_and_inline_image_helpers() {
    assert_eq!(base64_size("AAAA"), 3);
    assert_eq!(base64_size("AAA="), 2);
    assert_eq!(base64_size("AA=="), 1);
    assert_eq!(
        inline_image_type(Some("image/png"), Some(PNG_B64)),
        Some("image/png")
    );
    assert_eq!(
        inline_image_type(Some("image/svg+xml"), Some(PNG_B64)),
        None
    );
    assert_eq!(result_text(Some(&json!("hello"))), "hello");
    assert_eq!(
        result_text(Some(&json!([{ "text": "a" }, { "text": "b" }]))),
        "ab"
    );
    assert_eq!(result_text(Some(&Value::Null)), "");

    let mut lines = Vec::new();
    for i in 0..5 {
        lines.push(
            serde_json::to_string(&json!({
                "type": "message",
                "message": { "role": "user", "content": format!("u{i}") }
            }))
            .expect("json"),
        );
        lines.push(
            serde_json::to_string(&json!({
                "type": "message",
                "message": { "role": "assistant", "stopReason": "stop", "content": [{ "type": "text", "text": format!("a{i}") }] }
            }))
            .expect("json"),
        );
    }
    let all = parse_omp_transcript(&lines.join("\n"), 3, OmpTranscriptOptions::default());
    assert_eq!(all.len(), 3);
    assert!(matches!(
        &all[2].parts[0],
        ConversationPart::Text { text, phase: Some(TextPhase::FinalAnswer), .. } if text == "a4"
    ));
}

#[test]
fn omp_chained_skill_invocation_prompt_and_empty_request_fallback() {
    let chained = concat!(
        "The user explicitly invoked the \"alpha\" skill. Follow the instructions in <skill-instruction> as binding for this request, while respecting higher-priority instructions.\n\n",
        "<skill-instruction name=\"alpha\" location=\"/s/alpha/SKILL.md\">\nA\n</skill-instruction>\n\n",
        "The user explicitly invoked the \"beta\" skill. Follow the instructions in <skill-instruction> as binding for this request, while respecting higher-priority instructions.\n\n",
        "<skill-instruction name=\"beta\" location=\"/s/beta/SKILL.md\">\nB\n</skill-instruction>"
    );
    let line = serde_json::to_string(&json!({
        "type": "message",
        "timestamp": "2026-10-05T10:00:00Z",
        "message": { "role": "user", "content": chained }
    }))
    .expect("json");
    let turns = parse_omp_transcript(&line, MAX_TURNS, OmpTranscriptOptions::default());
    assert_eq!(turns.len(), 1);
    assert_eq!(turns[0].parts.len(), 3);
    assert!(
        matches!(&turns[0].parts[0], ConversationPart::Text { text, .. } if text == "/skill:alpha /skill:beta")
    );
    assert!(
        matches!(&turns[0].parts[1], ConversationPart::Skill { skill } if skill.name == "alpha")
    );
    assert!(
        matches!(&turns[0].parts[2], ConversationPart::Skill { skill } if skill.name == "beta")
    );

    // With explicit <user-request>
    let with_req = format!("{chained}\n\n<user-request>\n  do the thing  \n</user-request>");
    let line2 = serde_json::to_string(&json!({
        "type": "message",
        "message": { "role": "user", "content": with_req }
    }))
    .expect("json");
    let turns2 = parse_omp_transcript(&line2, MAX_TURNS, OmpTranscriptOptions::default());
    assert!(
        matches!(&turns2[0].parts[0], ConversationPart::Text { text, .. } if text == "do the thing")
    );
}

#[test]
fn omp_inline_tool_result_and_subagent_title_tracking() {
    let assistant_inline = json!({
        "type": "message",
        "timestamp": "2026-10-05T10:00:00Z",
        "message": {
            "role": "assistant",
            "stopReason": "toolUse",
            "details": { "runId": "run_42" },
            "content": [
                { "type": "toolCall", "id": "c_sub", "name": "subagent", "arguments": { "label": "Deep Audit" } },
                { "type": "toolResult", "toolCallId": "c_sub", "content": "launched" }
            ]
        }
    });
    let notify = json!({
        "type": "custom_message",
        "customType": "subagent-notify",
        "display": false,
        "timestamp": "2026-10-05T10:00:05Z",
        "content": "Audit finished cleanly\n\nParent action: report",
        "details": { "runs": [{ "runId": "run_42", "agent": "auditor", "status": "completed", "durationMs": 4200 }] }
    });
    let input = format!(
        "{}\n{}",
        serde_json::to_string(&assistant_inline).expect("json"),
        serde_json::to_string(&notify).expect("json"),
    );
    let turns = parse_omp_transcript(&input, MAX_TURNS, OmpTranscriptOptions::default());
    assert_eq!(turns.len(), 2);
    if let ConversationPart::Tool(t) = &turns[0].parts[0] {
        assert_eq!(t.output, "launched");
        assert_eq!(t.summary, "Deep Audit");
    } else {
        panic!("expected tool");
    }
    if let ConversationPart::TaskResult { tasks } = &turns[1].parts[0] {
        assert_eq!(tasks[0].title, "Deep Audit");
        assert_eq!(tasks[0].result, "Audit finished cleanly");
    } else {
        panic!("expected task_result");
    }
}

#[test]
fn omp_user_image_only_turn_and_non_object_json_lines() {
    let input = [
        "123",
        "\"just a string\"",
        "[1, 2, 3]",
        "null",
        &serde_json::to_string(&json!({
            "type": "message",
            "id": "img_only",
            "message": {
                "role": "user",
                "content": [{ "type": "image", "mimeType": "image/png", "data": PNG_B64 }]
            }
        }))
        .expect("json"),
        &serde_json::to_string(&json!({
            "type": "message",
            "id": "empty_user",
            "message": { "role": "user", "content": [] }
        }))
        .expect("json"),
    ]
    .join("\n");

    let turns = parse_omp_transcript(
        &input,
        MAX_TURNS,
        OmpTranscriptOptions {
            images: true,
            ..Default::default()
        },
    );
    assert_eq!(turns.len(), 1);
    assert_eq!(turns[0].parts.len(), 1);
    assert!(matches!(
        &turns[0].parts[0],
        ConversationPart::Image { media_type, ref_id } if media_type == "image/png" && ref_id == "pi-prompt:img_only:0"
    ));
}

#[test]
fn omp_compaction_zero_and_positive_token_boundaries() {
    let input = [
        serde_json::to_string(&json!({
            "type": "compaction",
            "summary": "Zero tokens ignored",
            "tokensBefore": 0,
            "tokensAfter": -5,
            "details": { "structuralYield": { "savedTokens": 0 } }
        }))
        .expect("json"),
        serde_json::to_string(&json!({
            "type": "compaction",
            "summary": "Positive tokens kept",
            "tokensBefore": 1,
            "tokensAfter": 2,
            "details": { "structuralYield": { "savedTokens": 3 } }
        }))
        .expect("json"),
        serde_json::to_string(&json!({
            "type": "compaction",
            "summary": "   "
        }))
        .expect("json"),
    ]
    .join("\n");

    let turns = parse_omp_transcript(&input, MAX_TURNS, OmpTranscriptOptions::default());
    assert_eq!(turns.len(), 2);
    assert!(matches!(
        &turns[0].parts[0],
        ConversationPart::Compact {
            text,
            tokens_before: None,
            tokens_after: None,
            tokens_saved: None,
        } if text == "Zero tokens ignored"
    ));
    assert!(matches!(
        &turns[1].parts[0],
        ConversationPart::Compact {
            text,
            tokens_before: Some(1),
            tokens_after: Some(2),
            tokens_saved: Some(3),
        } if text == "Positive tokens kept"
    ));
}
