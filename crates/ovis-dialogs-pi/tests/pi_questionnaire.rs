use serde_json::{Value, json};

use ovis_dialogs_pi::answer_keys;
use ovis_dialogs_pi::core_compat::shared::{
    AnswerStep, InteractivePromptAnswer, InteractivePromptOption, ParsedPrompt, PromptAnswer,
    strip_ansi,
};
use ovis_dialogs_pi::parse_pi_screen;
use ovis_dialogs_pi::pi_questionnaire::{
    MAX_QUESTIONNAIRE_SCREEN_CHARS, PiQuestionnaire, is_pi_questionnaire_screen,
    parse_pi_questionnaire, pi_questionnaire_input_matches, pi_questionnaire_of,
};

fn fixture() -> Value {
    let raw = include_str!(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/tests/fixtures/pi-questionnaire.json"
    ));
    serde_json::from_str(raw).expect("valid pi-questionnaire.json")
}

fn single_source(fix: &Value) -> PiQuestionnaire {
    pi_questionnaire_of("single-call", &fix["single"]).expect("valid single")
}

fn multi_source(fix: &Value) -> PiQuestionnaire {
    pi_questionnaire_of("multi-call", &fix["multi"]).expect("valid multi")
}

fn screen<'a>(fix: &'a Value, name: &str) -> &'a str {
    fix["screens"][name].as_str().expect("screen string")
}

fn read(fix: &Value, name: &str, source: &PiQuestionnaire) -> ParsedPrompt {
    parse_pi_questionnaire(screen(fix, name), Some(source))
        .unwrap_or_else(|| panic!("expected parsed prompt for screen {name}"))
}

fn ans_option(idx: usize) -> PromptAnswer {
    PromptAnswer {
        pane_id: "p".to_string(),
        prompt_id: "id".to_string(),
        option_index: Some(idx),
        option_indices: None,
        custom_text: None,
        step_back: None,
        step_next: None,
        step_index: None,
        draft: None,
    }
}

fn ans_custom(text: &str) -> PromptAnswer {
    PromptAnswer {
        pane_id: "p".to_string(),
        prompt_id: "id".to_string(),
        option_index: None,
        option_indices: None,
        custom_text: Some(text.to_string()),
        step_back: None,
        step_next: None,
        step_index: None,
        draft: None,
    }
}

// 1. "installed questionnaire reads exact renderer fixtures, hard wraps and descriptions"
#[test]
fn installed_questionnaire_reads_exact_renderer_fixtures_hard_wraps_and_descriptions() {
    let fix = fixture();
    let single = single_source(&fix);
    let expected_prompt = fix["single"]["questions"][0]["prompt"].as_str().unwrap();
    let expected_options: Vec<InteractivePromptOption> = fix["single"]["questions"][0]["options"]
        .as_array()
        .unwrap()
        .iter()
        .map(|o| InteractivePromptOption {
            action: None,
            label: o["label"].as_str().unwrap().to_string(),
            description: o["description"].as_str().map(str::to_string),
            recommended: None,
        })
        .collect();

    for name in ["single", "single-narrow"] {
        let parsed = read(&fix, name, &single);
        assert_eq!(parsed.prompt.question, expected_prompt);
        assert_eq!(parsed.prompt.options, expected_options);
        assert_eq!(parsed.prompt.custom_option_index, Some(2));
        assert_eq!(parsed.selected_index, 0);
    }
    assert_eq!(
        read(&fix, "second", &single).prompt.id,
        read(&fix, "single", &single).prompt.id
    );
    assert_eq!(read(&fix, "second", &single).selected_index, 1);
    assert_eq!(read(&fix, "other", &single).selected_index, 2);
}

// 2. "allowOther false and custom-only questions preserve native cursor indices"
#[test]
fn allow_other_false_and_custom_only_questions_preserve_native_cursor_indices() {
    let fix = fixture();
    let mut q0 = fix["single"]["questions"][0].clone();
    q0["allowOther"] = json!(false);
    let no_other = pi_questionnaire_of("no-other", &json!({ "questions": [q0] })).unwrap();
    let parsed = read(&fix, "no-other", &no_other);
    assert_eq!(parsed.custom_menu_index, None);
    assert!(answer_keys(&parsed, &ans_custom("no")).is_err());

    let only_other = pi_questionnaire_of(
        "custom",
        &json!({ "questions": [{ "id": "custom", "prompt": "What should we call it?", "options": [] }] }),
    )
    .unwrap();
    let parsed_only = read(&fix, "only-other", &only_other);
    assert!(parsed_only.prompt.options.is_empty());
    assert_eq!(parsed_only.prompt.custom_option_index, Some(0));
}

// 3. "input mode is explicit, tied to the same question and cannot be answered as a menu"
#[test]
fn input_mode_is_explicit_tied_to_the_same_question_and_cannot_be_answered_as_a_menu() {
    let fix = fixture();
    let single = single_source(&fix);
    assert_eq!(
        read(&fix, "input-empty", &single)
            .pi_questionnaire_input
            .as_deref(),
        Some("")
    );
    assert_eq!(
        read(&fix, "input-text", &single)
            .pi_questionnaire_input
            .as_deref(),
        Some("custom response")
    );
    assert_eq!(
        read(&fix, "input-text-narrow", &single)
            .pi_questionnaire_input
            .as_deref(),
        Some("custom response")
    );
    assert_eq!(
        read(&fix, "input-empty", &single).prompt.id,
        read(&fix, "single", &single).prompt.id
    );
    let input_text = read(&fix, "input-text", &single);
    assert!(answer_keys(&input_text, &ans_option(0)).is_err());
    assert!(
        parse_pi_questionnaire(
            &screen(&fix, "input-empty").replace("Your answer:", "Another editor:"),
            Some(&single),
        )
        .is_none()
    );
}

// 4. "multi-question tabs read actual active styles, not answered status or assumed progress"
#[test]
fn multi_question_tabs_read_actual_active_styles_not_answered_status_or_assumed_progress() {
    let fix = fixture();
    let multi = multi_source(&fix);
    for name in [
        "multi-first",
        "multi-first-narrow",
        "multi-second",
        "multi-second-answered",
        "back-second",
    ] {
        let parsed = read(&fix, name, &multi);
        let expected_idx = if name.starts_with("multi-first") {
            0
        } else {
            1
        };
        let expected_title = if name.starts_with("multi-first") {
            "Scope"
        } else {
            "Verification"
        };
        assert_eq!(
            parsed.pi_ask_form.as_ref().map(|f| f.index),
            Some(expected_idx)
        );
        assert_eq!(parsed.prompt.title, expected_title);
        assert_eq!(parsed.prompt.steps.as_ref().map(Vec::len), Some(3));
        let prefixed = screen(&fix, name)
            .split('\n')
            .map(|line| format!("\x1b[0m{line}"))
            .collect::<Vec<_>>()
            .join("\n");
        let reparsed = parse_pi_questionnaire(&prefixed, Some(&multi));
        assert_eq!(
            reparsed.and_then(|p| p.pi_ask_form.map(|f| f.index)),
            parsed.pi_ask_form.map(|f| f.index)
        );
    }
    assert_eq!(
        read(&fix, "multi-second", &multi)
            .prompt
            .custom_option_index,
        None
    );
    assert!(
        parse_pi_questionnaire(&strip_ansi(screen(&fix, "multi-first")), Some(&multi)).is_none()
    );
}

// 5. "review has semantic summaries and incomplete forms can only cancel or navigate back"
#[test]
fn review_has_semantic_summaries_and_incomplete_forms_can_only_cancel_or_navigate_back() {
    let fix = fixture();
    let multi = multi_source(&fix);
    for name in ["review-empty", "review-missing"] {
        let parsed = read(&fix, name, &multi);
        let labels: Vec<&str> = parsed
            .prompt
            .options
            .iter()
            .map(|o| o.label.as_str())
            .collect();
        assert_eq!(labels, vec!["Cancel"]);
        assert_eq!(
            answer_keys(&parsed, &ans_option(0)).unwrap(),
            vec![AnswerStep::keys(vec!["esc".to_string()])]
        );
        assert_eq!(
            parsed
                .prompt
                .steps
                .as_ref()
                .and_then(|s| s.first())
                .and_then(|s| s.can_navigate),
            Some(true)
        );
        assert!(answer_keys(&parsed, &ans_option(1)).is_err());
    }
    for name in ["review", "review-narrow"] {
        let parsed = read(&fix, name, &multi);
        assert_eq!(
            parsed.prompt.answers,
            Some(vec![
                InteractivePromptAnswer {
                    question: Some("Scope".to_string()),
                    answer: Some("Small compatibility fix".to_string()),
                    note: None,
                },
                InteractivePromptAnswer {
                    question: Some("Verification".to_string()),
                    answer: Some("Focused tests".to_string()),
                    note: None,
                },
            ])
        );
        assert_eq!(
            answer_keys(&parsed, &ans_option(0)).unwrap(),
            vec![AnswerStep::keys(vec!["enter".to_string()])]
        );
        assert_eq!(
            answer_keys(&parsed, &ans_option(1)).unwrap(),
            vec![AnswerStep::keys(vec!["esc".to_string()])]
        );
    }
    assert!(
        parse_pi_questionnaire(
            &screen(&fix, "review").replace("Press Enter to submit", "Unanswered: Scope"),
            Some(&multi),
        )
        .is_none()
    );
}

// 6. "incomplete, stale, conflicting, unrelated or unsafe drawings fail closed"
#[test]
fn incomplete_stale_conflicting_unrelated_or_unsafe_drawings_fail_closed() {
    let fix = fixture();
    let single = single_source(&fix);
    let multi = multi_source(&fix);
    let plain = strip_ansi(screen(&fix, "single"));
    assert!(parse_pi_questionnaire(&plain, None).is_none());
    let modified_cases = [
        format!("{plain}\n> composer"),
        format!("{plain}\n/home/fixture\n> 12.0%/200k"),
        format!("{plain}\nnew output"),
        plain.replace("1. Small", "2. Small"),
        plain.replace("Reuse the existing", "Different description"),
        plain.replace("Which implementation", "Different prompt"),
        plain.replace("> 1.", "  1."),
        plain.replace("  2.", "> 2."),
        plain.split('\n').skip(1).collect::<Vec<_>>().join("\n"),
        plain.replace("3. Type something.", "3. Ordinary choice"),
    ];
    for modified in &modified_cases {
        assert!(
            parse_pi_questionnaire(modified, Some(&single)).is_none(),
            "expected None for modified screen"
        );
    }
    assert!(
        parse_pi_questionnaire(
            &format!("{plain}\n/home/fixture\n12.0%/200k some-model"),
            Some(&single),
        )
        .is_some()
    );
    assert!(
        parse_pi_questionnaire(
            &screen(&fix, "multi-first").replace(" Scope ", " Changed "),
            Some(&multi),
        )
        .is_none()
    );
    let mut other_q = fix["single"]["questions"][0].clone();
    other_q["prompt"] = json!("Other question");
    let other_source = pi_questionnaire_of("other", &json!({ "questions": [other_q] })).unwrap();
    assert!(parse_pi_questionnaire(&plain, Some(&other_source)).is_none());
    let new_call = pi_questionnaire_of("new-call", &fix["single"]).unwrap();
    assert_ne!(
        read(&fix, "single", &new_call).prompt.id,
        read(&fix, "single", &single).prompt.id
    );
}

// 7. "native source validation rejects ambiguous identifiers, tab labels and malformed options"
#[test]
fn native_source_validation_rejects_ambiguous_identifiers_tab_labels_and_malformed_options() {
    let fix = fixture();
    let q0 = &fix["single"]["questions"][0];
    assert!(pi_questionnaire_of("x", &json!({ "questions": [] })).is_none());
    assert!(pi_questionnaire_of("x", &json!({ "questions": [q0, q0] })).is_none());

    let patches = [
        json!({ "id": "\u{001b}" }),
        json!({ "allowOther": "yes" }),
        json!({ "options": [{ "label": "x" }] }),
        json!({ "options": [], "allowOther": false }),
    ];
    for patch in patches {
        let mut patched = q0.clone();
        if let (Some(base_obj), Some(patch_obj)) = (patched.as_object_mut(), patch.as_object()) {
            for (k, v) in patch_obj {
                base_obj.insert(k.clone(), v.clone());
            }
        }
        assert!(pi_questionnaire_of("x", &json!({ "questions": [patched] })).is_none());
    }
}

// 8. "custom draft verification preserves every word across narrow editor wraps"
#[test]
fn custom_draft_verification_preserves_every_word_across_narrow_editor_wraps() {
    let fix = fixture();
    let single = single_source(&fix);
    let draft = "custom response with a longer sentence that wraps across multiple editor rows on a narrow pane";
    let parsed = read(&fix, "input-long-narrow", &single);
    assert!(pi_questionnaire_input_matches(&parsed, draft));
    assert!(!pi_questionnaire_input_matches(
        &parsed,
        &draft.replace("response", "response changed")
    ));
    assert!(!pi_questionnaire_input_matches(
        &parsed,
        &draft.replace("custom response", "customresponse")
    ));
    assert!(!pi_questionnaire_input_matches(
        &parsed,
        &format!("{draft} leftover")
    ));
}

// 9. "long tab labels, hard-wrapped CJK choices and custom summaries survive narrow review"
#[test]
fn long_tab_labels_hard_wrapped_cjk_choices_and_custom_summaries_survive_narrow_review() {
    let fix = fixture();
    let multi = multi_source(&fix);
    let source = pi_questionnaire_of("long-tabs", &fix["longTabs"]).unwrap();
    assert_eq!(
        read(&fix, "long-tabs-first", &source)
            .pi_ask_form
            .as_ref()
            .map(|f| f.index),
        Some(0)
    );
    let expected_answers: Vec<InteractivePromptAnswer> = fix["longTabs"]["questions"]
        .as_array()
        .unwrap()
        .iter()
        .map(|q| InteractivePromptAnswer {
            question: Some(q["label"].as_str().unwrap().to_string()),
            answer: Some(q["options"][0]["label"].as_str().unwrap().to_string()),
            note: None,
        })
        .collect();
    assert_eq!(
        read(&fix, "long-tabs-review", &source).prompt.answers,
        Some(expected_answers)
    );
    assert_eq!(
        read(&fix, "review-custom", &multi)
            .prompt
            .answers
            .as_ref()
            .and_then(|a| a.first()),
        Some(&InteractivePromptAnswer {
            question: Some("Scope".to_string()),
            answer: Some("(wrote) A custom scope".to_string()),
            note: None,
        })
    );
}

// 10. "review distinguishes exact whitespace-colliding labels and refuses ambiguous wraps"
#[test]
fn review_distinguishes_exact_whitespace_colliding_labels_and_refuses_ambiguous_wraps() {
    let fix = fixture();
    let mut qs = fix["multi"]["questions"].as_array().unwrap().clone();
    qs[0]["options"] = json!([
        { "value": "spaced", "label": "Save file" },
        { "value": "unspaced", "label": "Savefile" }
    ]);
    let source = pi_questionnaire_of("colliding", &json!({ "questions": qs })).unwrap();
    for label in ["Savefile", "Save file"] {
        let scr = screen(&fix, "review").replace("Small compatibility fix", label);
        let parsed = parse_pi_questionnaire(&scr, Some(&source));
        assert_eq!(
            parsed
                .as_ref()
                .and_then(|p| p.prompt.answers.as_ref())
                .and_then(|a| a.first())
                .and_then(|a| a.answer.as_deref()),
            Some(label)
        );
    }
    for label in ["Save\n file", "Sav\n efile"] {
        let scr = screen(&fix, "review").replace("Small compatibility fix", label);
        assert!(parse_pi_questionnaire(&scr, Some(&source)).is_none());
    }
    let mut dup = source.clone();
    dup.questions[0].options = vec![
        ovis_dialogs_pi::pi_questionnaire::QuestionnaireOption {
            value: "first".to_string(),
            label: "Savefile".to_string(),
            description: None,
        },
        ovis_dialogs_pi::pi_questionnaire::QuestionnaireOption {
            value: "second".to_string(),
            label: "Savefile".to_string(),
            description: None,
        },
    ];
    let scr = screen(&fix, "review").replace("Small compatibility fix", "Savefile");
    assert!(parse_pi_questionnaire(&scr, Some(&dup)).is_none());
}

// 11. "old questionnaire hints above a live native Pi menu do not suppress its card"
#[test]
fn old_questionnaire_hints_above_a_live_native_pi_menu_do_not_suppress_its_card() {
    let fix = fixture();
    let menu = "────────────────────────\n Choose a color\n\n → Red\n   Blue\n\n ↑↓ navigate  enter select  escape/ctrl+c cancel";
    for old_name in ["single", "multi-first-narrow", "input-empty"] {
        let old = screen(&fix, old_name);
        for footer in ["", "\n/home/fixture\n12.0%/200k some-model"] {
            let scr = format!("{old}\n{menu}{footer}");
            assert!(!is_pi_questionnaire_screen(&scr));
            let prompt = parse_pi_screen(&scr).expect("expected native Pi menu");
            assert_eq!(prompt.prompt.question, "Choose a color");
            let labels: Vec<&str> = prompt
                .prompt
                .options
                .iter()
                .map(|o| o.label.as_str())
                .collect();
            assert_eq!(labels, vec!["Red", "Blue"]);
        }
    }
}

// 12. "active questionnaire hints remain reserved when the drawing is malformed or clipped"
#[test]
fn active_questionnaire_hints_remain_reserved_when_the_drawing_is_malformed_or_clipped() {
    let fix = fixture();
    for name in [
        "single-narrow",
        "multi-first-narrow",
        "input-empty",
        "review-narrow",
    ] {
        let clipped = screen(&fix, name)
            .split('\n')
            .skip(1)
            .collect::<Vec<_>>()
            .join("\n");
        for footer in ["", "\n/home/fixture\n12.0%/200k some-model"] {
            let scr = format!("{clipped}{footer}");
            assert!(is_pi_questionnaire_screen(&scr));
            assert!(parse_pi_screen(&scr).is_none());
        }
    }
    assert!(is_pi_questionnaire_screen(
        "↑↓ navigate • Enter select • Esc"
    ));
    assert!(!is_pi_questionnaire_screen(&format!(
        "{}\nUnrelated newer output",
        screen(&fix, "single")
    )));
}

// 13. "questionnaire parser rejects oversized adversarial input before reading source or scanning suffixes"
#[test]
fn questionnaire_parser_rejects_oversized_adversarial_input_before_reading_source_or_scanning_suffixes()
 {
    let fix = fixture();
    let multi = multi_source(&fix);
    let repeat_count = MAX_QUESTIONNAIRE_SCREEN_CHARS.div_ceil(24);
    let padding = "malformed review summary\n".repeat(repeat_count);
    let oversized = screen(&fix, "review").replace("Press Enter to submit", &padding);
    assert!(oversized.len() > MAX_QUESTIONNAIRE_SCREEN_CHARS);
    assert!(parse_pi_questionnaire(&oversized, Some(&multi)).is_none());
    assert!(is_pi_questionnaire_screen(&oversized));
    assert!(parse_pi_screen(&oversized).is_none());
    assert!(
        parse_pi_questionnaire(
            &screen(&fix, "review").replace("Press Enter to submit", &"x\n".repeat(600)),
            Some(&multi),
        )
        .is_none()
    );
    let bounded_pad = format!("{}\n", "x".repeat(80)).repeat(400);
    let bounded = screen(&fix, "review").replace("Press Enter to submit", &bounded_pad);
    assert!(bounded.len() < MAX_QUESTIONNAIRE_SCREEN_CHARS);
    assert!(parse_pi_questionnaire(&bounded, Some(&multi)).is_none());
}

// 14. "an extension's status line under pi's footer keeps the questionnaire's card"
#[test]
fn an_extensions_status_line_under_pis_footer_keeps_the_questionnaires_card() {
    let fix = fixture();
    let single = single_source(&fix);
    let footer = "\n/home/fixture\n12.0%/200k some-model";
    let status = "\nworktree: main · usage 12%";
    for name in ["single", "single-narrow"] {
        let base = screen(&fix, name);
        let scr = format!("{base}{footer}{status}");
        assert!(is_pi_questionnaire_screen(&scr));
        let got = parse_pi_questionnaire(&scr, Some(&single)).expect("parsed with status");
        let expected = read(&fix, name, &single);
        assert_eq!(got.prompt.id, expected.prompt.id);
        assert_eq!(got.prompt.question, expected.prompt.question);
        assert_eq!(got.prompt.options, expected.prompt.options);
        assert_eq!(got.selected_index, expected.selected_index);

        assert!(parse_pi_questionnaire(&format!("{base}{status}"), Some(&single)).is_none());
        for prompt_line in ["\n❯ a new message", "\nuser@host:~/app$"] {
            assert!(
                parse_pi_questionnaire(&format!("{base}{footer}{prompt_line}"), Some(&single))
                    .is_none()
            );
        }
        assert!(
            parse_pi_questionnaire(&format!("{scr}\nSome later output"), Some(&single)).is_none()
        );
    }
}
