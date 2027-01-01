use std::collections::HashSet;

use regex::Regex;

use ovis_dialogs_registry_records::agy_record::{AGY_RECORD, AgyPendingStep};
use ovis_dialogs_registry_records::core_compat::shared::{
    CardWords, HashedOverrides, ParsedPrompt, PromptDraft, PromptDraftOption, PromptInternal,
    PromptKind, RecordRequest, finish_prompt,
};
use ovis_dialogs_registry_records::grok_record::GROK_RECORD;
use ovis_dialogs_registry_records::live::{
    PaneReadRequest, PaneReadResponse, PaneReader, live_screen, live_screen_with, parse_prompt,
    prompt_tail_is_active,
};
use ovis_dialogs_registry_records::record::{
    AgentRecord, CommandSpan, DialogShape, OpenRequests, command_cut, command_rows, drawn_row,
    json_lines, pending_tool_call, with_record,
};

fn make_card(responder: &str, body: Option<&str>, question: &str) -> ParsedPrompt {
    finish_prompt(
        "grok",
        PromptDraft {
            kind: PromptKind::Approval,
            title: CardWords::from("Approval".to_string()),
            question: CardWords::from(question.to_string()),
            body: body.map(|b| CardWords::from(b.to_string())),
            options: vec![
                PromptDraftOption::new("Yes", None),
                PromptDraftOption::new("No", None),
            ],
            multi_select: false,
            custom_option_index: None,
            ..Default::default()
        },
        PromptInternal {
            responder: responder.to_string(),
            menu_labels: vec!["Yes".to_string(), "No".to_string()],
            selected_index: 0,
            ..Default::default()
        },
        HashedOverrides::default(),
    )
}

// ---------------------------------------------------------------------------
// record.rs boundary tests (6 tests)
// ---------------------------------------------------------------------------

#[test]
fn record_drawn_row_strips_box_drawing_and_js_whitespace_but_not_nel() {
    assert_eq!(drawn_row("  ┃ │ echo hi │ ┃  "), "echo hi");
    // U+0085 NEL is NOT JS whitespace and must remain untouched
    assert_eq!(
        drawn_row("\u{0085}echo hi\u{0085}"),
        "\u{0085}echo hi\u{0085}"
    );
}

#[test]
fn record_command_rows_matches_wrapped_and_tab_expanded_commands() {
    let rows: Vec<String> = vec![
        "Requesting permission for:".into(),
        "│ printf 'a' &&".into(),
        "│ echo    b".into(),
        "Run this command?".into(),
    ];
    let span = command_rows("printf 'a' && echo\tb", &rows, |_, _| true, 1, None);
    assert_eq!(span, Some(CommandSpan { start: 1, end: 2 }));
    // Word cut across rows without space
    let split_rows: Vec<String> = vec!["│ supercali".into(), "│ fragilistic".into()];
    assert_eq!(
        command_rows("supercalifragilistic", &split_rows, |_, _| true, 0, None),
        Some(CommandSpan { start: 0, end: 1 })
    );
}

#[test]
fn record_command_rows_respects_lead_and_rejects_partial_or_blank() {
    let lead = Regex::new(r"^\$ ").expect("regex");
    let rows: Vec<String> = vec!["  echo hi".into(), "  $ echo hi".into()];
    assert_eq!(
        command_rows("echo hi", &rows, |_, _| true, 0, Some(&lead)),
        Some(CommandSpan { start: 1, end: 1 })
    );
    assert_eq!(command_rows("   ", &rows, |_, _| true, 0, None), None);
    assert_eq!(command_rows("echo", &rows, |_, _| true, 0, None), None);
}

#[test]
fn record_open_requests_lifecycle_open_close_clear_and_ambiguous_multi() {
    let mut open = OpenRequests::new();
    assert_eq!(open.only(), None);
    open.open("c1", Some("ls -la".to_string()));
    assert_eq!(
        open.only(),
        Some(RecordRequest {
            id: "c1".to_string(),
            command: "ls -la".to_string()
        })
    );
    // Two open requests -> ambiguous -> None
    open.open("c2", Some("pwd".to_string()));
    assert_eq!(open.only(), None);
    // Close first -> second becomes only
    open.close(Some("c1"));
    assert_eq!(
        open.only(),
        Some(RecordRequest {
            id: "c2".to_string(),
            command: "pwd".to_string()
        })
    );
    // Re-opening same id with null command keeps entry as None
    open.open("c2", None);
    assert_eq!(open.only(), None);
    open.clear();
    assert_eq!(open.only(), None);
}

#[test]
fn record_pending_tool_call_and_json_lines_ignore_malformed_lines() {
    let log = [
        "half-written-first-line{",
        r#"{"type":"message","message":{"role":"assistant","content":[{"type":"toolCall","id":"t1","name":"bash","arguments":{"command":"echo one"}}]}}"#,
        r#"{"type":"message","message":{"role":"toolResult","toolCallId":"t1"}}"#,
        r#"{"type":"message","message":{"role":"assistant","content":[{"type":"toolCall","id":"t2","name":"bash","arguments":{"command":"echo two"}}]}}"#,
        "truncated-last-line",
    ]
    .join("\n");
    assert_eq!(json_lines(&log).len(), 3);
    let tools = HashSet::from(["bash"]);
    assert_eq!(
        pending_tool_call(&log, &tools),
        Some(RecordRequest {
            id: "t2".to_string(),
            command: "echo two".to_string()
        })
    );

    let cleared = format!(
        "{log}\n{}",
        r#"{"type":"message","message":{"role":"user","content":"stop"}}"#
    );
    assert_eq!(pending_tool_call(&cleared, &tools), None);
}

#[test]
fn record_with_record_replaces_wrapped_command_and_hashes_id() {
    let screen = "\
Requesting permission for:
   echo hello
   world

Run this command?";
    let card = make_card(
        "agy-approval",
        Some("echo hello\nworld"),
        "Run this command?",
    );
    let req = RecordRequest {
        id: "1:call_1".to_string(),
        command: "echo hello\tworld".to_string(),
    };
    let shape = AGY_RECORD.dialog_shape();
    let updated = with_record(&card, Some(&req), screen, &shape);
    assert_ne!(updated.prompt.id, card.prompt.id);
    assert_eq!(updated.prompt.body.as_deref(), Some("echo hello\tworld"));
    assert_eq!(updated.record, Some(req));
    // None request leaves card unchanged
    let unchanged = with_record(&card, None, screen, &shape);
    assert_eq!(unchanged.prompt.id, card.prompt.id);
    assert_eq!(unchanged.record, None);
}

// ---------------------------------------------------------------------------
// agy_record.rs boundary tests (6 tests)
// ---------------------------------------------------------------------------

fn encode_varint(mut n: u64, out: &mut Vec<u8>) {
    loop {
        let mut b = (n & 0x7f) as u8;
        n >>= 7;
        if n != 0 {
            b |= 0x80;
        }
        out.push(b);
        if n == 0 {
            break;
        }
    }
}

fn pb_bytes(field_num: u64, data: &[u8]) -> Vec<u8> {
    let mut out = Vec::new();
    encode_varint((field_num << 3) | 2, &mut out);
    encode_varint(data.len() as u64, &mut out);
    out.extend_from_slice(data);
    out
}

fn pb_varint(field_num: u64, value: u64) -> Vec<u8> {
    let mut out = Vec::new();
    encode_varint(field_num << 3, &mut out);
    encode_varint(value, &mut out);
    out
}

fn make_agy_payload(call_id: Option<&str>, cmd: Option<&str>) -> Vec<u8> {
    let mut payload = Vec::new();
    if let Some(cid) = call_id {
        let f1 = pb_bytes(1, cid.as_bytes());
        let f4 = pb_bytes(4, &f1);
        payload.extend(pb_bytes(5, &f4));
    }
    if let Some(c) = cmd {
        let mut entry = Vec::new();
        entry.extend(pb_bytes(1, b"command"));
        entry.extend(pb_bytes(2, c.as_bytes()));
        let f1 = pb_bytes(1, &entry);
        let f21 = pb_bytes(21, &f1);
        payload.extend(pb_bytes(56, &f21));
    }
    payload
}

#[test]
fn agy_record_extracts_single_pending_step_with_call_id_and_command() {
    let step = AgyPendingStep {
        idx: 7,
        payload: make_agy_payload(Some("call_abc"), Some("touch am-short.flag")),
    };
    assert_eq!(
        AGY_RECORD.pending(&[step]),
        Some(RecordRequest {
            id: "7:call_abc".to_string(),
            command: "touch am-short.flag".to_string(),
        })
    );
}

#[test]
fn agy_record_handles_missing_call_id_and_wire_types_0_1_5() {
    let mut payload = pb_varint(2, 12345);
    // wire type 1 (64-bit fixed)
    encode_varint((3 << 3) | 1, &mut payload);
    payload.extend_from_slice(&[0u8; 8]);
    // wire type 5 (32-bit fixed)
    encode_varint((4 << 3) | 5, &mut payload);
    payload.extend_from_slice(&[0u8; 4]);
    payload.extend(make_agy_payload(None, Some("ls -la")));

    let step = AgyPendingStep { idx: 3, payload };
    assert_eq!(
        AGY_RECORD.pending(&[step]),
        Some(RecordRequest {
            id: "3:".to_string(),
            command: "ls -la".to_string(),
        })
    );
}

#[test]
fn agy_record_returns_none_for_multiple_pending_steps() {
    let s1 = AgyPendingStep {
        idx: 1,
        payload: make_agy_payload(Some("c1"), Some("echo 1")),
    };
    let s2 = AgyPendingStep {
        idx: 2,
        payload: make_agy_payload(Some("c2"), Some("echo 2")),
    };
    assert_eq!(AGY_RECORD.pending(&[s1, s2]), None);
}

#[test]
fn agy_record_returns_none_on_invalid_utf8_or_corrupt_protobuf() {
    let mut bad_entry = Vec::new();
    bad_entry.extend(pb_bytes(1, b"command"));
    bad_entry.extend(pb_bytes(2, &[0xff, 0xfe]));
    let bad_utf8 = AgyPendingStep {
        idx: 5,
        payload: pb_bytes(56, &pb_bytes(21, &pb_bytes(1, &bad_entry))),
    };
    assert_eq!(AGY_RECORD.pending(&[bad_utf8]), None);

    let corrupt = AgyPendingStep {
        idx: 6,
        payload: vec![0x80, 0x80], // unterminated varint
    };
    assert_eq!(AGY_RECORD.pending(&[corrupt]), None);
}

#[test]
fn agy_record_command_cut_detects_hidden_lines_only_after_dialog_header() {
    let shape = AGY_RECORD.dialog_shape();
    let cut_screen = "Requesting permission for:\n   echo a\n⋯ (3 lines hidden)\nRun this command?";
    assert!(command_cut(cut_screen, &shape));

    let uncut_screen =
        "⋯ (3 lines hidden)\nRequesting permission for:\n   echo a\nRun this command?";
    assert!(!command_cut(uncut_screen, &shape));
}

#[test]
fn agy_record_returns_none_when_key_is_not_command() {
    let mut entry = Vec::new();
    entry.extend(pb_bytes(1, b"path"));
    entry.extend(pb_bytes(2, b"/tmp/foo"));
    let payload = pb_bytes(56, &pb_bytes(21, &pb_bytes(1, &entry)));
    assert_eq!(
        AGY_RECORD.pending(&[AgyPendingStep { idx: 9, payload }]),
        None
    );
}

// ---------------------------------------------------------------------------
// grok_record.rs boundary tests (6 tests)
// ---------------------------------------------------------------------------

#[test]
fn grok_record_extracts_single_open_tool_call_command() {
    let text = r#"{"params":{"update":{"sessionUpdate":"tool_call","toolCallId":"tc_1","rawInput":{"command":": fixture; touch am-short.flag"}}}}"#;
    assert_eq!(
        GROK_RECORD.pending(text),
        Some(RecordRequest {
            id: "tc_1".to_string(),
            command: ": fixture; touch am-short.flag".to_string(),
        })
    );
}

#[test]
fn grok_record_closes_on_tool_call_update_with_status() {
    let text = [
        r#"{"params":{"update":{"sessionUpdate":"tool_call","toolCallId":"tc_1","rawInput":{"command":"echo hi"}}}}"#,
        r#"{"params":{"update":{"sessionUpdate":"tool_call_update","toolCallId":"tc_1","status":"completed"}}}"#,
    ]
    .join("\n");
    assert_eq!(GROK_RECORD.pending(&text), None);
}

#[test]
fn grok_record_keeps_open_when_update_has_no_status() {
    let text = [
        r#"{"params":{"update":{"sessionUpdate":"tool_call","toolCallId":"tc_1","rawInput":{"command":"echo hi"}}}}"#,
        r#"{"params":{"update":{"sessionUpdate":"tool_call_update","toolCallId":"tc_1","progress":50}}}"#,
    ]
    .join("\n");
    assert_eq!(
        GROK_RECORD.pending(&text),
        Some(RecordRequest {
            id: "tc_1".to_string(),
            command: "echo hi".to_string(),
        })
    );
}

#[test]
fn grok_record_clears_on_user_message_chunk() {
    let text = [
        r#"{"params":{"update":{"sessionUpdate":"tool_call","toolCallId":"tc_1","rawInput":{"command":"rm -rf /tmp/x"}}}}"#,
        r#"{"params":{"update":{"sessionUpdate":"user_message_chunk","text":"never mind"}}}"#,
    ]
    .join("\n");
    assert_eq!(GROK_RECORD.pending(&text), None);
}

#[test]
fn grok_record_returns_none_for_non_shell_or_multiple_open_calls() {
    let non_shell = r#"{"params":{"update":{"sessionUpdate":"tool_call","toolCallId":"tc_1","rawInput":{"path":"/a"}}}}"#;
    assert_eq!(GROK_RECORD.pending(non_shell), None);

    let two_open = [
        r#"{"params":{"update":{"sessionUpdate":"tool_call","toolCallId":"tc_1","rawInput":{"command":"echo 1"}}}}"#,
        r#"{"params":{"update":{"sessionUpdate":"tool_call","toolCallId":"tc_2","rawInput":{"command":"echo 2"}}}}"#,
    ]
    .join("\n");
    assert_eq!(GROK_RECORD.pending(&two_open), None);
}

#[test]
fn grok_record_with_record_strips_wrap_mark_and_matches_scope_after_row() {
    let screen = "\
┃  ›  Run the file contents as one shell command
┃  │ : fixture;·
┃  ┆ touch am-short.flag
┃  ← widen scope · e edit pattern
┃
┃  3 (●) Yes, proceed";
    let card = make_card(
        "fallback-menu",
        Some("┃  │ : fixture;·\n┃  ┆ touch am-short.flag"),
        "Run the file contents as one shell command",
    );
    let req = RecordRequest {
        id: "tc_wrap".to_string(),
        command: ": fixture; touch am-short.flag".to_string(),
    };
    let updated = with_record(&card, Some(&req), screen, &GROK_RECORD.dialog_shape());
    assert_eq!(
        updated.prompt.body.as_deref(),
        Some(": fixture; touch am-short.flag")
    );
    assert_eq!(updated.record, Some(req));
}

// ---------------------------------------------------------------------------
// live.rs boundary tests (6 tests)
// ---------------------------------------------------------------------------

struct MockPaneReader {
    expected_pane: String,
    text: String,
}

impl PaneReader for MockPaneReader {
    type Error = String;
    fn pane_read(&self, req: PaneReadRequest) -> Result<PaneReadResponse, Self::Error> {
        if req.pane_id != self.expected_pane {
            return Err(format!("unexpected pane {}", req.pane_id));
        }
        assert_eq!(req.source, "detection");
        assert_eq!(req.format, "text");
        Ok(PaneReadResponse {
            text: self.text.clone(),
        })
    }
}

#[test]
fn live_screen_injects_pane_reader_trait_and_propagates_errors() {
    let reader = MockPaneReader {
        expected_pane: "pane-42".to_string(),
        text: "hello screen".to_string(),
    };
    assert_eq!(live_screen("pane-42", &reader).expect("ok"), "hello screen");
    assert!(live_screen("pane-other", &reader).is_err());
}

#[test]
fn live_screen_with_closure_passes_detection_text_request() {
    let res: Result<String, ()> = live_screen_with("p-9", |req| {
        assert_eq!(req.pane_id, "p-9");
        assert_eq!(req.source, "detection");
        assert_eq!(req.format, "text");
        Ok(PaneReadResponse {
            text: "closure output".to_string(),
        })
    });
    assert_eq!(res.expect("ok"), "closure output");
}

#[test]
fn live_parse_prompt_blocks_pi_questionnaire_screen() {
    let pi_screen =
        "Question?\n──────────\n↑↓ navigate • Enter select • Esc cancel\n~/app\n1.2%/200k";
    assert!(parse_prompt("pi", pi_screen, None, false).is_none());
}

#[test]
fn live_prompt_tail_is_active_handles_omp_status_row_and_pi_footer() {
    let omp_prompt = make_card("omp-question", None, "Pick one");
    let omp_screen = "\
╭────────────────────────────────────────╮
│ Pick one                               │
│ enter select · ↑/↓ move · esc cancel   │
╰────────────────────────────────────────╯
⠋ 1s · ⬢ Ask fixture · 🗑 …/home/fixture";
    assert!(prompt_tail_is_active(&omp_prompt, omp_screen));

    let pi_prompt = make_card("pi-question", None, "Pick one");
    let pi_screen = "\
Pick one
↑↓ navigate  enter select  esc/ctrl+c cancel
~/work/app
0.5%/200k";
    assert!(prompt_tail_is_active(&pi_prompt, pi_screen));
}

#[test]
fn live_prompt_tail_is_active_handles_claude_plan_wrapped_path() {
    let plan_prompt = make_card("claude-plan", None, "Approve plan?");
    let screen_active = "Plan body\nctrl+g to edit in VS Code · ~/.claude/plans/my-plan.\nmd";
    assert!(prompt_tail_is_active(&plan_prompt, screen_active));

    let screen_stale =
        "ctrl+g to edit in VS Code · ~/.claude/plans/my-plan.md\n⏺ Updated README.md";
    assert!(!prompt_tail_is_active(&plan_prompt, screen_stale));
}

#[test]
fn live_parse_prompt_routes_agy_and_opencode_end_to_end() {
    let agy_screen = include_str!(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/tests/fixtures/agy-1.5.19-ask.txt"
    ));
    let agy_parsed = parse_prompt("agy", agy_screen, None, false).expect("agy parsed");
    assert_eq!(agy_parsed.responder, "agy-question");

    let oc_screen = include_str!(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/tests/fixtures/opencode-question-1.2.27-single-wide.txt"
    ));
    let oc_parsed = parse_prompt("opencode", oc_screen, None, false).expect("oc parsed");
    assert_eq!(oc_parsed.responder, "opencode-v1-question");

    // Verify DialogShape default has all None
    let empty_shape = DialogShape::default();
    assert!(!command_cut(agy_screen, &empty_shape));
}
