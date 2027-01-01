//! Boundary unit tests for `transcript_turns` (>= 8 tests), including
//! strict 9-engine pruning verification.

use std::str::FromStr;

use ovis_grok_omp_acp_readers::SupportedEngine;
use ovis_kimi_grok_stores::error::StoreError;
use ovis_kimi_grok_stores::transcript_turns::{
    ClaudeBranch, PromptChain, StreamSource, TurnOpen, claude_command_echo_record, claude_forks,
    follow_claude_branch, opens_turn, opens_turn_for_source, turn_starts, turn_starts_for_source,
};
use serde_json::json;

#[test]
fn turns_01_nine_engine_pruning_rejects_unsupported_sources() {
    let pruned = [
        "copilot-transcript",
        "letta-transcript",
        "muse-transcript",
        "gjc-transcript",
        "omo-transcript",
        "cmd-transcript",
        "hermes-transcript",
        "devin-transcript",
        "unknown-engine",
    ];
    for src in pruned {
        assert!(matches!(
            StreamSource::from_str(src),
            Err(StoreError::UnsupportedEngine(_))
        ));
        assert!(matches!(
            opens_turn_for_source(src, "{}", None),
            Err(StoreError::UnsupportedEngine(_))
        ));
        let mut chain = PromptChain::default();
        assert!(matches!(
            turn_starts_for_source(b"{}\n", src, &mut chain, None),
            Err(StoreError::UnsupportedEngine(_))
        ));
    }

    // All 7 retained stream sources map to 9-engine SupportedEngine variants.
    assert_eq!(StreamSource::AgyTranscript.engine(), SupportedEngine::Agy);
    assert_eq!(
        StreamSource::ClaudeTranscript.engine(),
        SupportedEngine::Claude
    );
    assert_eq!(
        StreamSource::CodexTranscript.engine(),
        SupportedEngine::Codex
    );
    assert_eq!(StreamSource::GrokTranscript.engine(), SupportedEngine::Grok);
    assert_eq!(StreamSource::KimiTranscript.engine(), SupportedEngine::Kimi);
    assert_eq!(StreamSource::OmpTranscript.engine(), SupportedEngine::Omp);
    assert_eq!(StreamSource::PiTranscript.engine(), SupportedEngine::Pi);
}

#[test]
fn turns_02_codex_and_kimi_turn_opening() {
    let codex_start = json!({"type": "event_msg", "payload": {"type": "task_started"}}).to_string();
    let codex_other =
        json!({"type": "event_msg", "payload": {"type": "task_complete"}}).to_string();
    assert_eq!(
        opens_turn(StreamSource::CodexTranscript, &codex_start, None),
        TurnOpen::Yes
    );
    assert_eq!(
        opens_turn(StreamSource::CodexTranscript, &codex_other, None),
        TurnOpen::No
    );

    let kimi_user =
        json!({"type": "context.append_message", "message": {"role": "user", "content": "hi"}})
            .to_string();
    let kimi_inj = json!({"type": "context.append_message", "message": {"role": "user", "origin": {"kind": "injection"}, "content": "sys"}}).to_string();
    assert_eq!(
        opens_turn(StreamSource::KimiTranscript, &kimi_user, None),
        TurnOpen::Yes
    );
    assert_eq!(
        opens_turn(StreamSource::KimiTranscript, &kimi_inj, None),
        TurnOpen::No
    );
}

#[test]
fn turns_03_claude_user_command_stop_and_meta_filtering() {
    let normal =
        json!({"type": "user", "message": {"role": "user", "content": "Fix the bug"}}).to_string();
    let meta =
        json!({"type": "user", "isMeta": true, "message": {"role": "user", "content": "meta"}})
            .to_string();
    let compact = json!({"type": "user", "isCompactSummary": true, "message": {"role": "user", "content": "summary"}}).to_string();
    let stop = json!({"type": "user", "message": {"role": "user", "content": [{"type": "text", "text": "[Request interrupted by user]"}]}}).to_string();
    let cmd = json!({"type": "user", "message": {"role": "user", "content": "<command-name>/clear</command-name>"}}).to_string();

    assert_eq!(
        opens_turn(StreamSource::ClaudeTranscript, &normal, None),
        TurnOpen::Yes
    );
    assert_eq!(
        opens_turn(StreamSource::ClaudeTranscript, &meta, None),
        TurnOpen::No
    );
    assert_eq!(
        opens_turn(StreamSource::ClaudeTranscript, &compact, None),
        TurnOpen::No
    );
    assert_eq!(
        opens_turn(StreamSource::ClaudeTranscript, &stop, None),
        TurnOpen::No
    );
    // Slash command echo is NOT a command entry to drop, so let's verify <local-command-stdout> IS dropped:
    let local_out = json!({"type": "user", "message": {"role": "user", "content": "<local-command-stdout>ok</local-command-stdout>"}}).to_string();
    assert_eq!(
        opens_turn(StreamSource::ClaudeTranscript, &local_out, None),
        TurnOpen::No
    );
    let _ = cmd;
}

#[test]
fn turns_04_claude_command_echo_record_detection() {
    let sys_echo = json!({
        "type": "system",
        "subtype": "local_command",
        "content": "  <command-message>context</command-message> <command-name>/context</command-name>"
    });
    assert!(claude_command_echo_record(&sys_echo));

    let user_echo = json!({
        "type": "user",
        "isMeta": false,
        "message": {"content": "<command-name>/rewind</command-name>"}
    });
    assert!(claude_command_echo_record(&user_echo));

    let user_meta_echo = json!({
        "type": "user",
        "isMeta": true,
        "message": {"content": "<command-name>/rewind</command-name>"}
    });
    assert!(!claude_command_echo_record(&user_meta_echo));

    // U+0085 (NEL) is NOT JS whitespace, so leading \u{0085} must NOT match!
    let nel_echo = json!({
        "type": "system",
        "subtype": "local_command",
        "content": "\u{0085}<command-name>/context</command-name>"
    });
    assert!(!claude_command_echo_record(&nel_echo));
}

#[test]
fn turns_05_claude_branch_tracks_rewind_fork() {
    let lines = [
        json!({"type": "user", "uuid": "u1", "parentUuid": null, "message": {"role": "user", "content": "first"}}),
        json!({"type": "assistant", "uuid": "a1", "parentUuid": "u1", "message": {"role": "assistant", "content": "ans1"}}),
        json!({"type": "user", "uuid": "u2", "parentUuid": "a1", "message": {"role": "user", "content": "second"}}),
        json!({"type": "assistant", "uuid": "a2", "parentUuid": "u2", "message": {"role": "assistant", "content": "ans2"}}),
        // Rewind back to a1: u2..a2 is now an off-branch fork!
        json!({"type": "user", "uuid": "u3", "parentUuid": "a1", "message": {"role": "user", "content": "rewound"}}),
    ];

    let mut branch = ClaudeBranch::default();
    let mut offset = 0usize;
    let mut a1_end = 0usize;
    let mut u3_start = 0usize;

    for (idx, line_val) in lines.iter().enumerate() {
        let raw = format!("{}\n", line_val);
        let start = offset;
        let end = offset + raw.len();
        if idx == 1 {
            a1_end = end;
        }
        if idx == 4 {
            u3_start = start;
        }
        follow_claude_branch(&mut branch, &raw.as_bytes()[..raw.len() - 1], start, end, 0);
        offset = end;
    }

    assert_eq!(claude_forks(&branch), vec![(a1_end, u3_start)]);
}

#[test]
fn turns_06_claude_branch_echo_then_prompt_commits_fork() {
    let lines = [
        json!({"type": "user", "uuid": "u1", "parentUuid": null, "message": {"role": "user", "content": "first"}}),
        json!({"type": "assistant", "uuid": "a1", "parentUuid": "u1", "message": {"role": "assistant", "content": "ans1"}}),
        json!({"type": "user", "uuid": "u2", "parentUuid": "a1", "message": {"role": "user", "content": "second"}}),
        json!({"type": "assistant", "uuid": "a2", "parentUuid": "u2", "message": {"role": "assistant", "content": "ans2"}}),
        // After restore to a1, user runs /context (echo), then sends prompt u3
        json!({"type": "system", "subtype": "local_command", "uuid": "e1", "parentUuid": "a1", "content": "<command-name>/context</command-name>"}),
        json!({"type": "user", "uuid": "u3", "parentUuid": "e1", "message": {"role": "user", "content": "after echo"}}),
    ];

    let mut branch = ClaudeBranch::default();
    let mut offset = 0usize;
    let mut a1_end = 0usize;
    let mut e1_start = 0usize;

    for (idx, line_val) in lines.iter().enumerate() {
        let raw = format!("{}\n", line_val);
        let start = offset;
        let end = offset + raw.len();
        if idx == 1 {
            a1_end = end;
        }
        if idx == 4 {
            e1_start = start;
        }
        follow_claude_branch(&mut branch, &raw.as_bytes()[..raw.len() - 1], start, end, 0);
        if idx == 4 {
            // While chain ends at echo e1, claude_forks includes the pending echo range.
            assert_eq!(claude_forks(&branch), vec![(a1_end, e1_start)]);
        }
        offset = end;
    }

    // Once prompt u3 follows e1, echo range is committed into branch.forks.
    assert!(branch.echo.is_none());
    assert_eq!(branch.forks, vec![(a1_end, e1_start)]);
    assert_eq!(claude_forks(&branch), vec![(a1_end, e1_start)]);
}

#[test]
fn turns_07_claude_turn_starts_deduplicates_cancelled_sibling_prompt() {
    let rows = [
        json!({"type": "user", "uuid": "u1", "parentUuid": "root", "message": {"role": "user", "content": "first try"}}),
        // Cancelled before assistant reply -> re-sent with same parentUuid "root"
        json!({"type": "user", "uuid": "u2", "parentUuid": "root", "message": {"role": "user", "content": "second try"}}),
        json!({"type": "assistant", "uuid": "a1", "parentUuid": "u2", "message": {"role": "assistant", "content": "ok"}}),
        json!({"type": "user", "uuid": "u3", "parentUuid": "a1", "message": {"role": "user", "content": "next turn"}}),
    ];
    let text = rows
        .iter()
        .map(|r| r.to_string())
        .collect::<Vec<_>>()
        .join("\n")
        + "\n";
    let mut chain = PromptChain::default();
    let starts = turn_starts(
        text.as_bytes(),
        StreamSource::ClaudeTranscript,
        &mut chain,
        None,
    );
    // u2 is deduplicated because chain.answered is false and parent == "root"; u1 and u3 open turns.
    assert_eq!(starts.len(), 2);
    assert_eq!(starts[0], 0);
    assert!(
        std::str::from_utf8(&text.as_bytes()[starts[1]..])
            .unwrap()
            .contains("next turn")
    );
}

#[test]
fn turns_08_pi_and_omp_user_text_and_empty_content() {
    let pi_text = json!({
        "type": "message",
        "id": "m1",
        "message": {"role": "user", "content": [{"type": "text", "text": "hello pi"}]}
    })
    .to_string();
    let pi_empty = json!({
        "type": "message",
        "id": "m2",
        "message": {"role": "user", "content": [{"type": "text", "text": ""}]}
    })
    .to_string();
    let pi_assist = json!({
        "type": "message",
        "id": "m3",
        "message": {"role": "assistant", "content": [{"type": "text", "text": "reply"}]}
    })
    .to_string();

    assert_eq!(
        opens_turn(StreamSource::PiTranscript, &pi_text, None),
        TurnOpen::Yes
    );
    assert_eq!(
        opens_turn(StreamSource::OmpTranscript, &pi_text, None),
        TurnOpen::Yes
    );
    assert_eq!(
        opens_turn(StreamSource::PiTranscript, &pi_empty, None),
        TurnOpen::No
    );
    assert_eq!(
        opens_turn(StreamSource::PiTranscript, &pi_assist, None),
        TurnOpen::No
    );
}

#[test]
fn turns_09_claude_branch_sidechain_ignored_and_logical_parent_followed() {
    let lines = [
        json!({"type": "user", "uuid": "u1", "parentUuid": null, "message": {"role": "user", "content": "one"}}),
        json!({"type": "assistant", "uuid": "a1", "parentUuid": "u1", "message": {"role": "assistant", "content": "ans1"}}),
        // Sidechain entry does not move branch.last
        json!({"type": "user", "uuid": "s1", "parentUuid": "u1", "isSidechain": true, "message": {"role": "user", "content": "side"}}),
        // Compaction boundary with parentUuid: null and logicalParentUuid: "a1" continues cleanly without forking
        json!({"type": "system", "uuid": "c1", "parentUuid": null, "logicalParentUuid": "a1"}),
        json!({"type": "user", "uuid": "u2", "parentUuid": "c1", "message": {"role": "user", "content": "two"}}),
    ];
    let mut branch = ClaudeBranch::default();
    let mut offset = 0usize;
    for line_val in &lines {
        let raw = format!("{}\n", line_val);
        follow_claude_branch(
            &mut branch,
            &raw.as_bytes()[..raw.len() - 1],
            offset,
            offset + raw.len(),
            0,
        );
        offset += raw.len();
    }
    assert!(claude_forks(&branch).is_empty());
    assert_eq!(branch.last.as_deref(), Some("u2"));
}

#[test]
fn turns_10_invalid_json_and_non_object_lines_return_no() {
    assert_eq!(
        opens_turn(StreamSource::KimiTranscript, "not json", None),
        TurnOpen::No
    );
    assert_eq!(
        opens_turn(StreamSource::ClaudeTranscript, "null", None),
        TurnOpen::No
    );
    assert_eq!(
        opens_turn(StreamSource::CodexTranscript, "123", None),
        TurnOpen::No
    );
    assert_eq!(
        opens_turn(StreamSource::PiTranscript, "[]", None),
        TurnOpen::No
    );
}
