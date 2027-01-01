//! Unit & integration tests for 9-engine `answer_keys` key-plan generation
//! (ported from the `answerKeys` section of Ovis `server/prompt.test.ts`).

use ovis_dialogs_core::shared::{
    key, AnswerStep, InteractivePrompt, InteractivePromptOption, ParsedPrompt, PromptAnswer,
    PromptKind,
};
use ovis_prompt_answer::{
    answer_keys, parse_prompt_full, single_line_inline_editor, PromptAnswerError,
};

fn make_answer(
    option_index: Option<usize>,
    option_indices: Option<Vec<usize>>,
    custom_text: Option<&str>,
) -> PromptAnswer {
    PromptAnswer {
        pane_id: "p1".to_string(),
        prompt_id: "id1".to_string(),
        option_index,
        option_indices,
        custom_text: custom_text.map(ToString::to_string),
        ..PromptAnswer::default()
    }
}

fn flatten_keys(steps: &[AnswerStep]) -> Vec<&str> {
    steps
        .iter()
        .flat_map(|s| s.keys.iter().flatten().map(String::as_str))
        .collect()
}

fn claude_question_screen(multi: bool) -> String {
    let rule = "─".repeat(60);
    if multi {
        [
            rule.as_str(),
            " ☐ Features",
            "",
            "│ Which features should be enabled?",
            "",
            "❯ 1. [ ] Alpha",
            "  2. [ ] Beta",
            "  3. [ ] Gamma",
            "  4. Type something.",
            rule.as_str(),
            "  5. Chat about this",
            "",
            "Space to toggle · Enter to select · ↑/↓ to navigate · Esc to cancel",
        ]
        .join("\n")
    } else {
        [
            rule.as_str(),
            " ☐ Setup",
            "",
            "│ Which setup?",
            "",
            "❯ 1. Automated",
            "     Use the prepared script.",
            "  2. Manual",
            "  3. Type something.",
            rule.as_str(),
            "  4. Chat about this",
            "",
            "Enter to select · ↑/↓ to navigate · Esc to cancel",
        ]
        .join("\n")
    }
}

fn synthetic_parsed(responder: &str, multi_select: bool) -> ParsedPrompt {
    ParsedPrompt {
        prompt: InteractivePrompt {
            id: "raw-id".to_string(),
            agent: "claude".to_string(),
            kind: PromptKind::Question,
            title: "Question".to_string(),
            question: "Pick one".to_string(),
            body: None,
            options: vec![
                InteractivePromptOption {
                    action: None,
                    label: "First".to_string(),
                    description: None,
                    recommended: None,
                },
                InteractivePromptOption {
                    action: None,
                    label: "Second".to_string(),
                    description: None,
                    recommended: None,
                },
                InteractivePromptOption {
                    action: None,
                    label: "Third".to_string(),
                    description: None,
                    recommended: None,
                },
            ],
            multi_select,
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
            fallback: None,
            plan_file: None,
            screen_words: None,
            option_preview: None,
            own_text: None,
        },
        result_text: None,
        catalog_changed: None,
        responder: responder.to_string(),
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
        menu_labels: vec![
            "First".to_string(),
            "Second".to_string(),
            "Third".to_string(),
        ],
        selected_index: 0,
        checked_option_indices: Vec::new(),
        custom_menu_index: Some(3),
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
    }
}

#[test]
fn claude_single_select_option_and_custom_text() {
    let screen = claude_question_screen(false);
    let parsed = parse_prompt_full("claude", &screen, None, false).expect("parsed claude question");
    assert_eq!(parsed.responder, "claude-question");

    let steps0 = answer_keys(&parsed, &make_answer(Some(0), None, None)).expect("opt 0");
    assert_eq!(flatten_keys(&steps0), vec![key::ENTER]);

    let steps1 = answer_keys(&parsed, &make_answer(Some(1), None, None)).expect("opt 1");
    assert_eq!(flatten_keys(&steps1), vec![key::DOWN, key::ENTER]);

    let custom = answer_keys(
        &parsed,
        &make_answer(None, None, Some("  custom reply \u{00A0} ")),
    )
    .expect("custom");
    assert_eq!(
        custom,
        vec![
            AnswerStep::keys(vec![key::DOWN.to_string()]),
            AnswerStep::keys(vec![key::DOWN.to_string()]),
            AnswerStep::text("custom reply"),
            AnswerStep::keys(vec![key::ENTER.to_string()]),
        ]
    );
}

#[test]
fn claude_multi_select_toggles_and_right_arrow() {
    let mut parsed = synthetic_parsed("claude-question", true);
    parsed.checked_option_indices = vec![0];
    // Want [1, 2] -> untoggle 0 (Enter), move to 1 (Down, Enter), move to 2 (Down, Enter), finish (Right)
    let steps = answer_keys(&parsed, &make_answer(None, Some(vec![2, 1, 2]), None)).expect("multi");
    assert_eq!(
        flatten_keys(&steps),
        vec![
            key::ENTER,
            key::DOWN,
            key::ENTER,
            key::DOWN,
            key::ENTER,
            key::RIGHT
        ]
    );
}

#[test]
fn claude_multi_select_custom_text_uses_down_enter() {
    let parsed = synthetic_parsed("claude-question", true);
    let steps = answer_keys(&parsed, &make_answer(None, None, Some("hello"))).expect("custom");
    assert_eq!(
        steps,
        vec![
            AnswerStep::keys(vec![key::DOWN.to_string()]),
            AnswerStep::keys(vec![key::DOWN.to_string()]),
            AnswerStep::keys(vec![key::DOWN.to_string()]),
            AnswerStep::text("hello"),
            AnswerStep::keys(vec![key::DOWN.to_string()]),
            AnswerStep::keys(vec![key::ENTER.to_string()]),
        ]
    );
}

#[test]
fn omp_multi_select_uses_space_and_tab_enter() {
    let mut parsed = synthetic_parsed("omp-question", true);
    parsed.selected_index = 1;
    parsed.checked_option_indices = vec![1];
    // Desired [0, 2]: toggle 0 (Up, Space), toggle 1 (Down, Space), toggle 2 (Down, Space), Tab, Enter
    let steps =
        answer_keys(&parsed, &make_answer(None, Some(vec![0, 2]), None)).expect("omp multi");
    assert_eq!(
        flatten_keys(&steps),
        vec![
            key::UP,
            key::SPACE,
            key::DOWN,
            key::SPACE,
            key::DOWN,
            key::SPACE,
            key::TAB,
            key::ENTER
        ]
    );
}

#[test]
fn codex_question_custom_text_inserts_tab_and_no_leading_enter() {
    let mut parsed = synthetic_parsed("codex-question", false);
    parsed.custom_menu_index = Some(2);
    let steps = answer_keys(&parsed, &make_answer(None, None, Some("note text"))).expect("codex");
    assert_eq!(
        steps,
        vec![
            AnswerStep::keys(vec![key::DOWN.to_string()]),
            AnswerStep::keys(vec![key::DOWN.to_string()]),
            AnswerStep::keys(vec![key::TAB.to_string()]),
            AnswerStep::text("note text"),
            AnswerStep::keys(vec![key::ENTER.to_string()]),
        ]
    );
}

#[test]
fn pi_input_clears_line_with_ctrl_k_and_ctrl_u() {
    let mut parsed = synthetic_parsed("pi-input", false);
    parsed.custom_menu_index = Some(0);
    let steps = answer_keys(&parsed, &make_answer(None, None, Some("value"))).expect("pi-input");
    assert_eq!(
        steps,
        vec![
            AnswerStep::keys(vec!["ctrl+k".to_string()]),
            AnswerStep::keys(vec!["ctrl+u".to_string()]),
            AnswerStep::text("value"),
            AnswerStep::keys(vec![key::ENTER.to_string()]),
        ]
    );
}

#[test]
fn single_line_inline_editor_rejects_control_chars_before_trim() {
    assert!(single_line_inline_editor("pi-ask-question"));
    assert!(single_line_inline_editor("pi-questionnaire-question"));
    assert!(!single_line_inline_editor("claude-question"));

    let parsed = synthetic_parsed("pi-ask-question", false);
    let err = answer_keys(&parsed, &make_answer(None, None, Some("ok\n"))).unwrap_err();
    assert!(matches!(err, PromptAnswerError::InvalidAnswer(_)));
    assert!(err
        .to_string()
        .contains("one line without control characters"));

    let err_esc = answer_keys(&parsed, &make_answer(None, None, Some("\u{001b}x"))).unwrap_err();
    assert!(matches!(err_esc, PromptAnswerError::InvalidAnswer(_)));
}

#[test]
fn agy_question_allows_crlf_and_lf_but_rejects_bare_cr_and_ctrl() {
    let parsed = synthetic_parsed("agy-question", false);
    assert!(answer_keys(&parsed, &make_answer(None, None, Some("a\nb"))).is_ok());
    assert!(answer_keys(&parsed, &make_answer(None, None, Some("a\r\nb"))).is_ok());

    let err_cr = answer_keys(&parsed, &make_answer(None, None, Some("a\rb"))).unwrap_err();
    assert!(matches!(err_cr, PromptAnswerError::InvalidAnswer(_)));
    assert!(err_cr
        .to_string()
        .contains("unsupported control characters"));

    let err_esc = answer_keys(&parsed, &make_answer(None, None, Some("a\u{001b}b"))).unwrap_err();
    assert!(matches!(err_esc, PromptAnswerError::InvalidAnswer(_)));
}

#[test]
fn reject_with_escape_index_sends_escape() {
    let mut parsed = synthetic_parsed("claude-approval", false);
    parsed.reject_with_escape_index = Some(2);
    let steps = answer_keys(&parsed, &make_answer(Some(2), None, None)).expect("esc");
    assert_eq!(flatten_keys(&steps), vec![key::ESCAPE]);
}

#[test]
fn terminal_owned_pi_questionnaire_draft_is_rejected() {
    let mut parsed = synthetic_parsed("pi-questionnaire-question", false);
    parsed.pi_questionnaire_input = Some("typing...".to_string());
    let err = answer_keys(&parsed, &make_answer(Some(0), None, None)).unwrap_err();
    assert!(matches!(err, PromptAnswerError::InvalidAnswer(_)));
    assert!(err
        .to_string()
        .contains("terminal-owned questionnaire draft"));
}

#[test]
fn invalid_supplied_counts_and_ranges_rejected() {
    let parsed = synthetic_parsed("claude-question", false);
    // Neither supplied
    assert!(matches!(
        answer_keys(&parsed, &make_answer(None, None, None)),
        Err(PromptAnswerError::InvalidAnswer(_))
    ));
    // Both option_index and custom_text supplied
    assert!(matches!(
        answer_keys(&parsed, &make_answer(Some(0), None, Some("hi"))),
        Err(PromptAnswerError::InvalidAnswer(_))
    ));
    // Out-of-bounds option_index
    assert!(matches!(
        answer_keys(&parsed, &make_answer(Some(9), None, None)),
        Err(PromptAnswerError::InvalidAnswer(_))
    ));
    // Whitespace-only custom text (including JS NBSP)
    assert!(matches!(
        answer_keys(
            &parsed,
            &make_answer(None, None, Some(" \t\u{00A0}\u{FEFF} "))
        ),
        Err(PromptAnswerError::InvalidAnswer(_))
    ));
}
