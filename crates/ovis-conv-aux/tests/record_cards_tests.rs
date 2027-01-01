use std::cell::Cell;

use ovis_conv_aux::ConvAuxError;
use ovis_conv_aux::conversation_monitor::NativeTranscript;
use ovis_conv_aux::record_cards::{
    RecordCardsHost, RecordOutcome, record_for, record_request, record_settled, with_agent_record,
    within,
};
use ovis_conversation_and_ledgers::conversation_shared::ConversationUnavailable;
use ovis_dialogs_core::shared::{
    InteractivePrompt, InteractivePromptOption, ParsedPrompt, PromptKind, RecordRequest,
};
use ovis_dialogs_registry_records::agy_record::AgyPendingStep;
use serde_json::json;

struct MockRecordHost {
    transcript: ovis_conv_aux::Result<NativeTranscript>,
    grok_held: Option<String>,
    tail: String,
    agy_steps: Vec<AgyPendingStep>,
}

impl RecordCardsHost for MockRecordHost {
    fn pane_transcript(&mut self, _pane_id: &str) -> ovis_conv_aux::Result<NativeTranscript> {
        match &self.transcript {
            Ok(t) => Ok(t.clone()),
            Err(_) => Err(ConvAuxError::from(ConversationUnavailable::new(
                "no_session_path",
                None,
                None,
                None,
            ))),
        }
    }
    fn grok_held_transcript(&mut self, _pane_id: &str) -> ovis_conv_aux::Result<Option<String>> {
        Ok(self.grok_held.clone())
    }
    fn record_tail(&mut self, _path: &str) -> ovis_conv_aux::Result<String> {
        Ok(self.tail.clone())
    }
    fn agy_pending_steps(&mut self, _path: &str) -> ovis_conv_aux::Result<Vec<AgyPendingStep>> {
        Ok(self.agy_steps.clone())
    }
}

fn grok_pending_jsonl() -> String {
    json!({
        "method": "session/update",
        "params": {
            "update": {
                "sessionUpdate": "tool_call",
                "toolCallId": "call_1",
                "title": "Bash",
                "rawInput": {"command": "echo hello"}
            }
        }
    })
    .to_string()
}

fn fallback_prompt() -> (ParsedPrompt, InteractivePrompt) {
    let prompt = InteractivePrompt {
        id: "card-1".to_string(),
        agent: "grok".to_string(),
        kind: PromptKind::Approval,
        title: "Approve".to_string(),
        question: "Run command?".to_string(),
        body: Some("echo hello".to_string()),
        options: vec![InteractivePromptOption {
            action: None,
            label: "Yes".to_string(),
            description: None,
            recommended: None,
        }],
        multi_select: false,
        text_format: None,
        optional: None,
        checks_with_text: None,
        drafts_saved: None,
        custom_option_index: None,
        queued: None,
        steps: None,
        answers: None,
        can_step_back: None,
        can_step_next: None,
        default_option_index: None,
        default_option_indices: None,
        default_custom_text: None,
        fallback: Some(true),
        plan_file: None,
        screen_words: None,
        option_preview: None,
        own_text: None,
    };
    let parsed = ParsedPrompt {
        prompt: prompt.clone(),
        result_text: None,
        catalog_changed: None,
        responder: "fallback-menu".to_string(),
        native_steps: None,
        pi_ask_form: None,
        pi_ask_typing: None,
        pi_ask_draft: None,
        pi_questionnaire_input: None,
        pi_questionnaire_input_rows: None,
        omp_call: None,
        claude_tabs: None,
        claude_model_switch: None,
        gjc_title_rows: None,
        gjc_title_width: None,
        gjc_call: None,
        claude_ultracode: None,
        omp_question_cut: None,
        approval_command: None,
        approval_held_only: None,
        approval_kind: None,
        menu_labels: vec!["Yes".to_string()],
        selected_index: 0,
        checked_option_indices: vec![],
        custom_menu_index: None,
        reject_with_escape_index: None,
        option_steps: None,
        row_key: None,
        gjc_menu_identity: None,
        custom_steps: None,
        custom_editor_matches: None,
        omp_form_choices: None,
        omp_form_step_rows: None,
        omp_form_position_unverified: None,
        omp_form_radio_group: None,
        open_code_permission: None,
        record: None,
        agy_question_id: None,
        multi_steps: None,
    };
    (parsed, prompt)
}

#[test]
fn within_prefixes_request_id_with_record_and_nul() {
    let req = RecordRequest {
        id: "call_1".to_string(),
        command: "ls -la".to_string(),
    };
    let scoped = within("/tmp/grok.jsonl", Some(req)).expect("scoped");
    assert_eq!(scoped.id, "/tmp/grok.jsonl\0call_1");
    assert_eq!(scoped.command, "ls -la");
    assert_eq!(within("/tmp/grok.jsonl", None), None);
}

#[test]
fn record_for_supports_only_grok_and_agy() {
    assert!(record_for("grok").is_some());
    assert!(record_for("agy").is_some());
    assert!(record_for("claude").is_none());
    assert!(record_for("unknown").is_none());
}

#[test]
fn record_request_reads_grok_from_transcript_and_falls_back_to_held() {
    let mut host = MockRecordHost {
        transcript: Ok(NativeTranscript::File {
            source: "grok-transcript".to_string(),
            path: "/tmp/grok-1.jsonl".to_string(),
        }),
        grok_held: None,
        tail: grok_pending_jsonl(),
        agy_steps: vec![],
    };
    let req = record_request("p1", "grok", &mut host).expect("grok req");
    assert_eq!(req.id, "/tmp/grok-1.jsonl\0call_1");
    assert_eq!(req.command, "echo hello");

    // Fallback to held transcript when pane_transcript is unavailable
    let mut held_host = MockRecordHost {
        transcript: Err(ConvAuxError::FileBusy),
        grok_held: Some("/tmp/grok-held.jsonl".to_string()),
        tail: grok_pending_jsonl(),
        agy_steps: vec![],
    };
    let held_req = record_request("p1", "grok", &mut held_host).expect("held grok req");
    assert_eq!(held_req.id, "/tmp/grok-held.jsonl\0call_1");
}

#[test]
fn record_settled_distinguishes_closed_open_and_unread() {
    let now = Cell::new(0u64);
    let mut polls = 0usize;
    let outcome_closed = record_settled(
        "p1",
        "grok",
        "req-1",
        1000,
        |_, _| {
            polls += 1;
            if polls < 3 {
                Some(Some(RecordRequest {
                    id: "req-1".to_string(),
                    command: "ls".to_string(),
                }))
            } else {
                Some(None)
            }
        },
        || now.get(),
        |ms| now.set(now.get() + ms),
    );
    assert_eq!(outcome_closed, RecordOutcome::Closed);
    assert_eq!(polls, 3);

    now.set(0);
    let outcome_open = record_settled(
        "p1",
        "grok",
        "req-1",
        250,
        |_, _| {
            Some(Some(RecordRequest {
                id: "req-1".to_string(),
                command: "ls".to_string(),
            }))
        },
        || now.get(),
        |ms| now.set(now.get() + ms),
    );
    assert_eq!(outcome_open, RecordOutcome::Open);

    now.set(0);
    let outcome_unread = record_settled(
        "p1",
        "grok",
        "req-1",
        500,
        |_, _| None,
        || now.get(),
        |ms| now.set(now.get() + ms),
    );
    assert_eq!(outcome_unread, RecordOutcome::Unread);
}

#[test]
fn with_agent_record_passes_through_non_fallback_and_unknown_agents() {
    let (mut parsed, card) = fallback_prompt();
    let mut host = MockRecordHost {
        transcript: Ok(NativeTranscript::Agy {
            path: "/tmp/agy.pb".to_string(),
        }),
        grok_held: None,
        tail: String::new(),
        agy_steps: vec![],
    };

    // Unknown agent returns card unchanged
    assert_eq!(
        with_agent_record("p1", "claude", &parsed, &card, "screen", &mut host),
        Some(card.clone())
    );

    // Non-fallback responder returns card unchanged
    parsed.responder = "native-approval".to_string();
    assert_eq!(
        with_agent_record("p1", "grok", &parsed, &card, "screen", &mut host),
        Some(card)
    );
}
