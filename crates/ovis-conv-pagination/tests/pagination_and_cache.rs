//! Integration tests for pagination windows, cursors, `transcript_page`,
//! `agy_transcript_page`, cache budgets, and pane-scoped eviction.

use std::collections::HashSet;
use std::fs;
use std::io::Write as _;

use ovis_conv_pagination::{
    AgyActivity, AuthorizedIdentity, ConvPaginationError, ConversationMetadata, ConversationPage,
    ConversationTurn, LIVE_TURN_ENTRIES, StreamSource, TranscriptState, TurnRole,
    TurnWindowRequest, build_agy_projection, paginate_turns_window,
};
use serde_json::json;
use tempfile::TempDir;

fn write_omp_prompts(path: &std::path::Path, count: usize) {
    let mut f = fs::File::create(path).expect("create omp file");
    for i in 1..=count {
        writeln!(
            f,
            r#"{{"type":"message","message":{{"role":"user","content":"prompt-{i}"}}}}"#
        )
        .expect("write user");
        writeln!(
            f,
            r#"{{"type":"message","message":{{"role":"assistant","content":[{{"type":"text","text":"answer-{i}"}}]}}}}"#
        )
        .expect("write assistant");
    }
}

#[test]
fn cursor_pagination_walks_backward_with_before_since_and_from() {
    let dir = TempDir::new().expect("temp dir");
    let path = dir.path().join("omp.jsonl");
    write_omp_prompts(&path, 5);

    let mut state = TranscriptState::new();
    // Latest 2 prompts: prompt-4, prompt-5.
    let p_latest = state
        .transcript_page(
            StreamSource::OmpTranscript,
            &path,
            &ConversationPage {
                prompts: Some(2.0),
                ..ConversationPage::default()
            },
            None,
            None,
        )
        .expect("latest page");
    assert_eq!(p_latest.turns.len(), 4);
    assert_eq!(p_latest.turns[0].parts[0]["text"], "prompt-4");
    assert_eq!(p_latest.turns[3].parts[0]["text"], "answer-5");
    let c1 = p_latest.cursor.clone().expect("cursor after latest 2");

    // Walk backward 2 more prompts: prompt-2, prompt-3.
    let p_mid = state
        .transcript_page(
            StreamSource::OmpTranscript,
            &path,
            &ConversationPage {
                before: Some(c1.clone()),
                prompts: Some(2.0),
                ..ConversationPage::default()
            },
            None,
            None,
        )
        .expect("mid page");
    assert_eq!(p_mid.turns.len(), 4);
    assert_eq!(p_mid.turns[0].parts[0]["text"], "prompt-2");
    assert_eq!(p_mid.turns[3].parts[0]["text"], "answer-3");
    let c2 = p_mid.cursor.clone().expect("cursor after mid 2");

    // Walk backward remaining prompt: prompt-1, cursor becomes None at floor.
    let p_oldest = state
        .transcript_page(
            StreamSource::OmpTranscript,
            &path,
            &ConversationPage {
                before: Some(c2.clone()),
                prompts: Some(2.0),
                ..ConversationPage::default()
            },
            None,
            None,
        )
        .expect("oldest page");
    assert_eq!(p_oldest.turns.len(), 2);
    assert_eq!(p_oldest.turns[0].parts[0]["text"], "prompt-1");
    assert!(p_oldest.cursor.is_none());

    // `since` > `before` raises HistoryChanged.
    let err = state
        .transcript_page(
            StreamSource::OmpTranscript,
            &path,
            &ConversationPage {
                before: Some(c2.clone()),
                since: Some(c1.clone()),
                prompts: Some(2.0),
                ..ConversationPage::default()
            },
            None,
            None,
        )
        .expect_err("inverted since/before must fail");
    assert!(err.is_history_changed());

    // `from` holds start cursor when `from >= newest.start` (e.g. prompts=5 -> newest=0).
    let p_held = state
        .transcript_page(
            StreamSource::OmpTranscript,
            &path,
            &ConversationPage {
                from: Some(c1.clone()),
                prompts: Some(5.0),
                ..ConversationPage::default()
            },
            None,
            None,
        )
        .expect("held page");
    assert_eq!(p_held.turns.len(), 4);
    assert_eq!(p_held.turns[0].parts[0]["text"], "prompt-4");

    // When `from < newest.start` (prompts=1 -> newest=prompt-5), window advances to newest.start.
    let p_narrow = state
        .transcript_page(
            StreamSource::OmpTranscript,
            &path,
            &ConversationPage {
                from: Some(c1),
                prompts: Some(1.0),
                ..ConversationPage::default()
            },
            None,
            None,
        )
        .expect("narrow page");
    assert_eq!(p_narrow.turns.len(), 2);
    assert_eq!(p_narrow.turns[0].parts[0]["text"], "prompt-5");
}

#[test]
fn paginate_turns_window_supports_before_after_and_byte_budget() {
    let mut turns = Vec::new();
    for i in 1..=4 {
        turns.push(ConversationTurn {
            role: TurnRole::User,
            parts: vec![json!({"kind": "text", "text": format!("u-{i}")})],
            ts: None,
            end_ts: None,
            text_rows: None,
        });
        turns.push(ConversationTurn {
            role: TurnRole::Assistant,
            parts: vec![json!({"kind": "text", "text": format!("a-{i}")})],
            ts: None,
            end_ts: None,
            text_rows: None,
        });
    }

    let w1 = paginate_turns_window(
        "omp-transcript",
        &turns,
        "hist-1",
        ConversationMetadata::default(),
        "digest-1",
        &TurnWindowRequest {
            prompts: Some(2.0),
            ..TurnWindowRequest::default()
        },
    )
    .expect("w1");
    assert_eq!(w1.total_turns, 8);
    assert_eq!(w1.start_index, 4);
    assert_eq!(w1.end_index, 8);
    assert!(w1.has_earlier);
    assert!(!w1.has_later);
    let prev = w1.prev_cursor.clone().expect("prev cursor");

    // Step backward with `before`.
    let w0 = paginate_turns_window(
        "omp-transcript",
        &turns,
        "hist-1",
        ConversationMetadata::default(),
        "digest-1",
        &TurnWindowRequest {
            before: Some(prev),
            prompts: Some(2.0),
            ..TurnWindowRequest::default()
        },
    )
    .expect("w0");
    assert_eq!(w0.start_index, 0);
    assert_eq!(w0.end_index, 4);
    assert!(!w0.has_earlier);
    assert!(w0.has_later);
    let next = w0.next_cursor.clone().expect("next cursor");

    // Step forward with `after`.
    let w_fwd = paginate_turns_window(
        "omp-transcript",
        &turns,
        "hist-1",
        ConversationMetadata::default(),
        "digest-1",
        &TurnWindowRequest {
            after: Some(next),
            prompts: Some(1.0),
            ..TurnWindowRequest::default()
        },
    )
    .expect("w_fwd");
    assert_eq!(w_fwd.start_index, 4);
    assert_eq!(w_fwd.end_index, 6);
    assert!(w_fwd.has_earlier);
    assert!(w_fwd.has_later);

    // Byte budget cap trims older turns from the front while keeping at least 1 turn.
    let w_capped = paginate_turns_window(
        "omp-transcript",
        &turns,
        "hist-1",
        ConversationMetadata::default(),
        "digest-1",
        &TurnWindowRequest {
            prompts: Some(4.0),
            max_bytes: Some(80),
            ..TurnWindowRequest::default()
        },
    )
    .expect("w_capped");
    assert_eq!(w_capped.conversation.turns.len(), 1);
    assert!(w_capped.has_earlier);
}

#[test]
fn agy_transcript_page_overlays_model_effort_activity_and_checks_authorization() {
    let dir = TempDir::new().expect("temp dir");
    let path = dir.path().join("agy-ledger.jsonl");
    let lines = [
        json!({
            "step_index": 0,
            "type": "USER_INPUT",
            "status": "DONE",
            "content": "<USER_REQUEST>\nfix bug\n</USER_REQUEST>",
            "model": "gemini-2.5-pro",
            "reasoning_effort": "high"
        }),
        json!({
            "step_index": 1,
            "type": "PLANNER_RESPONSE",
            "status": "DONE",
            "content": "Bug fixed."
        }),
    ];
    let body = format!(
        "{}\n",
        lines
            .iter()
            .map(|v| serde_json::to_string(v).expect("json"))
            .collect::<Vec<_>>()
            .join("\n")
    );
    fs::write(&path, body).expect("write agy ledger");

    let catalog: HashSet<u64> = [0, 1].into_iter().collect();
    let proj = build_agy_projection(&path, Some(&catalog), None).expect("build projection");
    assert_eq!(proj.activity, AgyActivity::Idle);
    assert_eq!(proj.model.as_deref(), Some("gemini-2.5-pro"));
    assert_eq!(proj.reasoning_effort.as_deref(), Some("high"));

    let mut state = TranscriptState::new();
    let page = state
        .agy_transcript_page(&path, &proj, &ConversationPage::default(), None, None)
        .expect("agy page");
    assert_eq!(page.source, "agy-transcript");
    assert_eq!(page.activity.as_deref(), Some("idle"));
    assert_eq!(page.metadata.model.as_deref(), Some("gemini-2.5-pro"));
    assert_eq!(page.metadata.reasoning_effort.as_deref(), Some("high"));
    assert_eq!(page.turns.len(), 2);

    // Mismatched authorized (dev, ino) returns ConversationReadPending.
    let err = state
        .agy_transcript_page(
            &path,
            &proj,
            &ConversationPage::default(),
            None,
            Some(AuthorizedIdentity { dev: 0, ino: 0 }),
        )
        .expect_err("wrong auth must be pending");
    assert!(matches!(err, ConvPaginationError::ConversationReadPending));
}

#[test]
fn live_turn_cache_and_pi_page_cache_respect_budgets_and_pane_forget() {
    let dir = TempDir::new().expect("temp dir");
    let mut state = TranscriptState::new();

    // Populate more than LIVE_TURN_ENTRIES OMP files and verify budget eviction.
    let mut paths = Vec::new();
    for i in 0..(LIVE_TURN_ENTRIES + 3) {
        let p = dir.path().join(format!("omp-{i}.jsonl"));
        write_omp_prompts(&p, 1);
        let _ = state
            .transcript_page(
                StreamSource::OmpTranscript,
                &p,
                &ConversationPage::default(),
                None,
                None,
            )
            .expect("read omp");
        paths.push(p);
    }
    let usage = state.live_turn_cache_usage();
    assert!(usage.within_budget);
    assert_eq!(usage.paths.len(), LIVE_TURN_ENTRIES);

    // Populate 6 Pi files and verify Pi page cache caps at 4 entries and stays within budget.
    for i in 0..6 {
        let p = dir.path().join(format!("pi-{i}.jsonl"));
        let lines = [
            json!({"type": "session", "id": format!("s-{i}"), "timestamp": "2026-01-01T00:00:00Z"}),
            json!({"type": "message", "id": "m1", "parentId": null, "message": {"role": "user", "content": format!("pi-{i}")}}),
            json!({"type": "message", "id": "m2", "parentId": "m1", "message": {"role": "assistant", "content": [{"type": "text", "text": "ok"}]}}),
        ];
        let body = format!(
            "{}\n",
            lines
                .iter()
                .map(|v| serde_json::to_string(v).expect("json"))
                .collect::<Vec<_>>()
                .join("\n")
        );
        fs::write(&p, body).expect("write pi");
        let _ = state
            .transcript_page(
                StreamSource::PiTranscript,
                &p,
                &ConversationPage::default(),
                None,
                Some(None),
            )
            .expect("read pi");
    }
    let pi_usage = state.pi_page_cache_usage();
    assert!(pi_usage.within_budget);
    assert!(pi_usage.pages <= 4);
    assert!(pi_usage.settled <= 4);

    // Pane-scoped forget keeps paths shared by another pane and evicts exclusive paths.
    let shared_path = paths[LIVE_TURN_ENTRIES + 1].to_string_lossy().to_string();
    let exclusive_path = paths[LIVE_TURN_ENTRIES + 2].to_string_lossy().to_string();
    state.remember_pane_read("pane-a", &shared_path);
    state.remember_pane_read("pane-a", &exclusive_path);
    state.remember_pane_read("pane-b", &shared_path);

    let seq_before = state.forget_sequence();
    state.forget_pane_transcript_state("pane-a");
    assert!(state.forgotten_since("pane-a", seq_before));
    assert!(!state.forgotten_since("pane-b", seq_before));

    let after_usage = state.live_turn_cache_usage();
    assert!(!after_usage.paths.contains(&exclusive_path));
    assert!(after_usage.paths.contains(&shared_path));
}
