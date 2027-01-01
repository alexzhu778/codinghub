use std::fs;

use ovis_dialogs_omp_form::core_compat::shared::{
    AnswerInput, CardText, CardTextVar, InteractivePromptAnswer, InteractivePromptOption,
    ParsedPrompt, PromptKind, answer_keys, key, public_prompt,
};
use ovis_dialogs_omp_form::omp_ask::{OmpAskCall, omp_form_prompt};
use ovis_dialogs_omp_form::omp_form::parse_omp_form;
use ovis_dialogs_omp_form::omp_form_html::{FormChoiceGroup, form_choice_groups};
use serde_json::{Value, json};

const FIXTURE_DIR: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/fixtures");

fn read_fixture(filename: &str) -> String {
    fs::read_to_string(format!("{FIXTURE_DIR}/{filename}")).expect("fixture file should exist")
}

fn form(name: &str) -> String {
    read_fixture(&format!("omp-form-19.1.0-{name}.txt"))
}

fn legacy_form(name: &str) -> String {
    read_fixture(&format!("omp-form-19.4.5-legacy-{name}.txt"))
}

fn scrolled_screen(name: &str) -> String {
    read_fixture(&format!("omp-form-19.1.1-{name}.txt"))
}

fn html_fixture(name: &str) -> String {
    read_fixture(&format!("omp-form-19.1.1-{name}.html"))
}

fn card(name: &str) -> ParsedPrompt {
    parse_omp_form(&form(name), false).unwrap_or_else(|| panic!("expected form {name} to parse"))
}

fn scrolled(name: &str) -> ParsedPrompt {
    parse_omp_form(&scrolled_screen(name), false)
        .unwrap_or_else(|| panic!("expected scrolled form {name} to parse"))
}

fn flatten_keys(parsed: &ParsedPrompt, answer: AnswerInput) -> Vec<String> {
    answer_keys(parsed, &answer)
        .expect("answer_keys should succeed")
        .into_iter()
        .flat_map(|step| match step.keys {
            Some(ks) => ks,
            None => step.text.into_iter().collect(),
        })
        .collect()
}

fn keys(name: &str, answer: AnswerInput) -> Vec<String> {
    flatten_keys(&card(name), answer)
}

fn paste(text: &str) -> String {
    format!("\x1b[200~{text}\x1b[201~")
}

fn call(id: &str, args: Value) -> OmpAskCall {
    OmpAskCall {
        id: id.to_string(),
        wait: true,
        args,
        tool: None,
    }
}

fn legacy_box(body: &[&str], title: &str, width: usize, scrolled: bool) -> String {
    let mut lines = Vec::new();
    let dashes = width.saturating_sub(title.chars().count() + 1).max(1);
    lines.push(format!("╭─ {title} {}╮", "─".repeat(dashes)));
    for (index, row) in body.iter().enumerate() {
        let target_w = if scrolled { width - 1 } else { width };
        let row_chars = row.chars().count();
        let pad = target_w.saturating_sub(row_chars);
        let bar = if scrolled {
            if index < 2 { "█" } else { "│" }
        } else {
            ""
        };
        lines.push(format!("│ {row}{}{bar} │", " ".repeat(pad)));
    }
    lines.push(format!("╰{}╯", "─".repeat(width + 2)));
    lines.join("\n")
}

fn opt(label: &str, description: Option<&str>) -> InteractivePromptOption {
    InteractivePromptOption {
        action: None,
        label: label.to_string(),
        description: description.map(str::to_string),
        recommended: None,
    }
}

fn bound_html(parsed: &ParsedPrompt, html: &str) -> ParsedPrompt {
    let res = omp_form_prompt(
        parsed,
        &[call("call-1", json!({ "html": html }))],
        "/s.jsonl",
    );
    res.prompt.expect("expected a choice card")
}

const SHIP: [&str; 3] = [
    "Implement, run the related tests, check it in the browser, commit, and push the branch to fork. No PR anywhere. Recommended because you said \"personal repo\".",
    "Do the same, then open a PR into tung-dnt/ovis main.",
    "Do the same, but commit locally only, with no push.",
];

// Test 1: "asks the field under the cursor, with the form's words before it"
#[test]
fn test_01_asks_the_field_under_the_cursor_with_the_forms_words_before_it() {
    let radio_parsed = card("radio-100");
    let radio = public_prompt(&radio_parsed);
    assert_eq!(radio.kind, PromptKind::Question);
    assert_eq!(radio.title, "Question");
    assert_eq!(
        radio.question,
        "Q1 · Session store Where should sessions persist?"
    );
    assert_eq!(
        radio.body.as_deref(),
        Some("Sessions live in memory and are lost on restart.")
    );
    assert!(!radio.multi_select);
    assert_eq!(radio.custom_option_index, Some(2));
    assert_eq!(radio.default_option_index, Some(0));
    assert_eq!(
        radio.options,
        vec![
            opt("SQLite: one file, no new service", None),
            opt("Redis: shared across instances", None),
        ]
    );
    assert_eq!(radio_parsed.responder, "omp-form");

    let sc = public_prompt(&card("scrolled-60"));
    assert_eq!(
        sc.question,
        "Transport Which route should carry the fictional session across a narrow terminal that wraps long lines?"
    );
    assert_eq!(
        sc.options,
        vec![
            opt(
                "Local socket that keeps the fictional session on this PC and wraps",
                None
            ),
            opt("Remote relay", None),
        ]
    );
}

// Test 2: "reads each symbol preset"
#[test]
fn test_02_reads_each_symbol_preset() {
    let radio100 = public_prompt(&card("radio-100"));
    let ascii_radio = public_prompt(&card("ascii-radio-80"));
    assert_eq!(ascii_radio.options, radio100.options);
    assert_eq!(ascii_radio.default_option_index, Some(0));
    assert_eq!(ascii_radio.custom_option_index, Some(2));

    let checkbox100 = public_prompt(&card("checkbox-100"));
    let nerd_checkbox = public_prompt(&card("nerd-checkbox-80"));
    assert_eq!(nerd_checkbox.options, checkbox100.options);
    assert_eq!(nerd_checkbox.default_option_indices, Some(vec![0]));

    let ascii_num = public_prompt(&card("ascii-number-80"));
    assert_eq!(ascii_num.question, "Session lifetime (days)");
    assert_eq!(ascii_num.default_custom_text.as_deref(), Some("30"));
}

// Test 3: "lists the form's fields as steps while all of them show, and moves with Tab"
#[test]
fn test_03_lists_the_forms_fields_as_steps_while_all_of_them_show_and_moves_with_tab() {
    let radio_parsed = card("radio-100");
    let radio = public_prompt(&radio_parsed);
    let step_tuples: Vec<(&str, bool, bool)> = radio
        .steps
        .as_ref()
        .expect("steps")
        .iter()
        .map(|s| (s.label.as_str(), s.answered, s.current))
        .collect();
    assert_eq!(
        step_tuples,
        vec![
            (
                "Q1 · Session store Where should sessions persist?",
                false,
                true
            ),
            ("Q2 · Targets", true, false),
            ("Q3 · Region", true, false),
            ("Session lifetime (days)", true, false),
            ("Notes", false, false),
            ("Ship it today", false, false),
            ("Submit", false, false),
        ]
    );
    assert_eq!(radio.can_step_next, Some(true));
    assert_eq!(radio.can_step_back, None);
    let ns = radio_parsed.native_steps.as_ref().expect("nativeSteps");
    assert_eq!(ns.index, 0);
    assert_eq!(ns.count, 7);
    assert_eq!(ns.next, key::TAB);
    assert_eq!(ns.previous, key::BACKTAB);

    let num = public_prompt(&card("number-100"));
    assert_eq!(
        num.steps
            .as_ref()
            .and_then(|ss| ss.iter().position(|s| s.current)),
        Some(3)
    );
    assert!(public_prompt(&card("scrolled-60")).steps.is_none());
}

// Test 4: "picks a radio option with Enter, which moves on, and types its Other answer"
#[test]
fn test_04_picks_a_radio_option_with_enter_and_types_its_other_answer() {
    assert_eq!(
        keys(
            "radio-100",
            AnswerInput {
                option_index: Some(1),
                ..Default::default()
            }
        ),
        vec![key::DOWN, key::ENTER]
    );
    assert_eq!(
        keys(
            "radio-100",
            AnswerInput {
                custom_text: Some("MySQL 8".to_string()),
                ..Default::default()
            }
        ),
        vec![
            key::DOWN.to_string(),
            key::DOWN.to_string(),
            "ctrl+k".to_string(),
            "ctrl+u".to_string(),
            paste("MySQL 8"),
            key::ENTER.to_string(),
        ]
    );
    let typed = public_prompt(&card("other-typed-100"));
    assert_eq!(typed.default_custom_text.as_deref(), Some("xyz"));
    assert_eq!(typed.default_option_index, None);
}

// Test 5: "ticks checkboxes with Space and leaves the group with Enter"
#[test]
fn test_05_ticks_checkboxes_with_space_and_leaves_the_group_with_enter() {
    let checkbox = public_prompt(&card("checkbox-100"));
    assert_eq!(checkbox.title, "Multiple choice");
    assert_eq!(checkbox.question, "Q2 · Targets");
    assert!(checkbox.multi_select);
    assert_eq!(checkbox.checks_with_text, Some(true));
    assert_eq!(checkbox.custom_option_index, Some(3));
    assert_eq!(checkbox.default_option_indices, Some(vec![0]));

    assert_eq!(
        keys(
            "checkbox-100",
            AnswerInput {
                option_indices: Some(vec![1, 2]),
                ..Default::default()
            }
        ),
        vec![
            key::SPACE,
            key::DOWN,
            key::SPACE,
            key::DOWN,
            key::SPACE,
            key::ENTER
        ]
    );
    assert_eq!(
        keys(
            "checkbox-100",
            AnswerInput {
                option_indices: Some(vec![0]),
                custom_text: Some("Watch".to_string()),
                ..Default::default()
            }
        ),
        vec![
            key::DOWN.to_string(),
            key::DOWN.to_string(),
            key::DOWN.to_string(),
            "ctrl+k".to_string(),
            "ctrl+u".to_string(),
            paste("Watch"),
            key::ENTER.to_string(),
        ]
    );

    let lone = public_prompt(&card("lone-100"));
    assert_eq!(lone.question, "Ship it today");
    assert!(lone.multi_select);
    assert_eq!(lone.options, vec![opt("Ship it today", None)]);
    assert_eq!(lone.custom_option_index, None);
    assert_eq!(
        keys(
            "lone-100",
            AnswerInput {
                option_indices: Some(vec![0]),
                ..Default::default()
            }
        ),
        vec![key::SPACE, key::ENTER]
    );

    let cb_other = public_prompt(&card("checkbox-other-100"));
    assert_eq!(cb_other.default_option_indices, Some(vec![0]));
    assert_eq!(cb_other.default_custom_text.as_deref(), Some("Watch"));
    assert_eq!(
        keys(
            "checkbox-other-100",
            AnswerInput {
                option_indices: Some(vec![1]),
                ..Default::default()
            }
        ),
        vec![
            key::UP,
            key::UP,
            key::UP,
            key::SPACE,
            key::DOWN,
            key::SPACE,
            key::DOWN,
            key::DOWN,
            "ctrl+k",
            "ctrl+u",
            key::ENTER,
        ]
    );
}

// Test 6: "keeps a dropdown's value with Enter or opens its list, whose card picks any option"
#[test]
fn test_06_keeps_a_dropdowns_value_with_enter_or_opens_its_list() {
    let dd = public_prompt(&card("dropdown-100"));
    assert_eq!(dd.question, "Q3 · Region");
    assert_eq!(
        dd.options,
        vec![
            opt("United States", Some("2/2")),
            opt("Show all choices", None),
        ]
    );
    assert_eq!(
        keys(
            "dropdown-100",
            AnswerInput {
                option_index: Some(0),
                ..Default::default()
            }
        ),
        vec![key::ENTER]
    );
    assert_eq!(
        keys(
            "dropdown-100",
            AnswerInput {
                option_index: Some(1),
                ..Default::default()
            }
        ),
        vec![key::SPACE]
    );

    let open = public_prompt(&card("dropdown-open-60"));
    assert_eq!(open.question, "Region");
    assert_eq!(open.default_option_index, Some(0));
    assert_eq!(
        open.options,
        vec![
            opt("Europe", None),
            opt("United States", None),
            opt("Asia Pacific", None),
        ]
    );
    assert_eq!(
        keys(
            "dropdown-open-60",
            AnswerInput {
                option_index: Some(2),
                ..Default::default()
            }
        ),
        vec![key::DOWN, key::DOWN, key::ENTER]
    );

    let wide =
        form("dropdown-open-60").replace("│ ❯ Europe        ✓ │  ", "│ ❯ 東京          ✓ │ x");
    let wide_parsed = parse_omp_form(&wide, false).expect("wide dropdown should parse");
    let labels: Vec<&str> = wide_parsed
        .prompt
        .options
        .iter()
        .map(|o| o.label.as_str())
        .collect();
    assert_eq!(labels, vec!["東京", "United States", "Asia Pacific"]);
}

// Test 7: "replaces a text field's value with the typed answer"
#[test]
fn test_07_replaces_a_text_fields_value_with_the_typed_answer() {
    let num = public_prompt(&card("number-100"));
    assert_eq!(num.question, "Session lifetime (days)");
    assert_eq!(num.body.as_deref(), Some("≥ 1"));
    assert_eq!(num.options, vec![opt("Type your answer", None)]);
    assert_eq!(num.custom_option_index, Some(0));
    assert_eq!(num.default_custom_text.as_deref(), Some("30"));

    assert_eq!(
        keys(
            "number-100",
            AnswerInput {
                custom_text: Some("7\n".to_string()),
                ..Default::default()
            }
        ),
        vec![
            "ctrl+k".to_string(),
            "ctrl+u".to_string(),
            paste("7"),
            key::ENTER.to_string()
        ]
    );
    assert_eq!(
        keys(
            "required-60",
            AnswerInput {
                custom_text: Some("acme\nlabs".to_string()),
                ..Default::default()
            }
        ),
        vec![
            "ctrl+k".to_string(),
            "ctrl+u".to_string(),
            paste("acme labs"),
            key::ENTER.to_string()
        ]
    );
    assert_eq!(
        keys(
            "textarea-100",
            AnswerInput {
                custom_text: Some("line 1\r\nline 2".to_string()),
                ..Default::default()
            }
        ),
        vec![
            "ctrl+k".to_string(),
            "ctrl+u".to_string(),
            paste("line 1\nline 2"),
            key::ENTER.to_string()
        ]
    );

    assert_eq!(
        public_prompt(&card("required-60")).default_custom_text,
        None
    );
    let errs = public_prompt(&card("errors-60"));
    assert_eq!(errs.question, "Project name");
    assert_eq!(errs.body.as_deref(), Some("Required"));
}

// Test 8: "reviews the answers on Submit and submits with Enter"
#[test]
fn test_08_reviews_the_answers_on_submit_and_submits_with_enter() {
    let submit = public_prompt(&card("submit-60"));
    assert_eq!(submit.kind, PromptKind::Menu);
    assert_eq!(submit.title, "Review answers");
    assert_eq!(submit.question, "Submit these answers?");
    assert_eq!(submit.options, vec![opt("Submit", None)]);
    assert_eq!(
        submit.answers,
        Some(vec![
            InteractivePromptAnswer {
                question: Some(
                    "Which route should carry the fictional session across a narrow terminal that wraps long lines?".to_string()
                ),
                answer: Some("Other: MySQL…".to_string()),
                note: None,
            },
            InteractivePromptAnswer {
                question: Some("Targets".to_string()),
                answer: None,
                note: None,
            },
            InteractivePromptAnswer {
                question: Some("Region".to_string()),
                answer: Some("United States".to_string()),
                note: None,
            },
            InteractivePromptAnswer {
                question: Some("Project name".to_string()),
                answer: Some("acme".to_string()),
                note: None,
            },
        ])
    );
    let last_step = submit
        .steps
        .as_ref()
        .and_then(|s| s.last())
        .expect("last step");
    assert_eq!(last_step.label, "Submit");
    assert!(last_step.current);
    assert_eq!(submit.can_step_next, None);
    assert_eq!(
        keys(
            "submit-60",
            AnswerInput {
                option_index: Some(0),
                ..Default::default()
            }
        ),
        vec![key::ENTER]
    );

    let submit46 = public_prompt(&card("submit-46"));
    assert_eq!(
        submit46.answers.as_ref().and_then(|a| a.first()),
        Some(&InteractivePromptAnswer {
            question: Some("Where should sessions persist?".to_string()),
            answer: Some("…".to_string()),
            note: None,
        })
    );
}

// Test 9: "answers only under the session's one open form call"
#[test]
fn test_09_answers_only_under_the_sessions_one_open_form_call() {
    let radio = card("radio-100");
    let form_call = vec![call("call-1", json!({ "html": "<form></form>" }))];
    let bound = omp_form_prompt(&radio, &form_call, "/s.jsonl");
    assert!(!bound.unverified);
    let bound_prompt = bound.prompt.expect("expected complete radio card");
    assert_eq!(
        bound_prompt.omp_call.as_deref(),
        Some(r#"["/s.jsonl","call-1"]"#)
    );
    assert_eq!(bound_prompt.prompt.id, radio.prompt.id);

    assert!(omp_form_prompt(&radio, &[], "/s.jsonl").unverified);
    assert!(
        omp_form_prompt(
            &radio,
            &[
                form_call[0].clone(),
                call("call-2", json!({ "html": "<form></form>" }))
            ],
            "/s.jsonl"
        )
        .unverified
    );
    assert!(
        omp_form_prompt(
            &radio,
            &[call("call-1", json!({ "questions": [] }))],
            "/s.jsonl"
        )
        .unverified
    );
    assert!(omp_form_prompt(&radio, &form_call, "").unverified);
}

// Test 10: "binds omp 19.4 legacy questions to clean labels, descriptions, and the open call"
#[test]
fn test_10_binds_omp_19_4_legacy_questions_to_clean_labels_descriptions_and_open_call() {
    let screen = read_fixture("omp-form-19.4.0-legacy-questions.txt");
    let prompt = parse_omp_form(&screen, false).expect("OMP 19.4 legacy form should parse");
    let questions = json!([
        {
            "id": "route",
            "header": "Transport",
            "question": "Which route should carry the fictional session?",
            "options": [
                { "label": "Local socket", "description": "Keeps the session on this PC." },
                { "label": "Remote relay", "description": "Uses the fictional remote endpoint." }
            ]
        },
        {
            "id": "targets",
            "header": "Targets",
            "question": "Which synthetic targets should be checked?",
            "multi": true,
            "options": [
                { "label": "Desktop", "description": "Wide terminal layout." },
                { "label": "Phone", "description": "Narrow terminal layout." },
                { "label": "Tablet", "description": "Medium terminal layout." }
            ]
        },
        {
            "id": "note",
            "header": "Notes",
            "question": "Add a fictional note for the report.",
            "options": [
                { "label": "Use the suggested note", "description": "Keeps the synthetic report brief." },
                { "label": "Use the fallback note", "description": "Keeps a different synthetic report brief." }
            ]
        },
        {
            "id": "wrap",
            "header": "Narrow view",
            "question": "Which fictional answer should remain readable when this question wraps across a narrow terminal?",
            "options": [
                {
                    "label": "A fictional answer that wraps across the narrow native terminal",
                    "description": "A synthetic description that also wraps at narrow terminal widths."
                }
            ]
        }
    ]);
    let open = vec![call("call-1", json!({ "questions": questions }))];
    let bound = omp_form_prompt(&prompt, &open, "/s.jsonl");
    assert!(!bound.unverified);
    let bp = bound.prompt.expect("bound prompt");
    assert_eq!(
        bp.prompt.options,
        vec![
            opt("Local socket", Some("Keeps the session on this PC.")),
            opt("Remote relay", Some("Uses the fictional remote endpoint.")),
        ]
    );
    assert_ne!(bp.prompt.id, prompt.prompt.id);
    assert_eq!(bp.omp_call.as_deref(), Some(r#"["/s.jsonl","call-1"]"#));
    assert_eq!(
        flatten_keys(
            &bp,
            AnswerInput {
                option_index: Some(1),
                ..Default::default()
            }
        ),
        vec![key::DOWN, key::ENTER]
    );

    // Sibling mismatch
    let mut sibling = questions.clone();
    sibling[2]["question"] = json!("Which database should the report use?");
    assert!(
        omp_form_prompt(
            &prompt,
            &[call("call-1", json!({ "questions": sibling }))],
            "/s.jsonl"
        )
        .unverified
    );

    // Two options drawn alike
    let mut alike_q = questions.clone();
    alike_q[0]["options"] = json!([
        { "label": "Local socket — Keeps the session on this PC." },
        { "label": "Local socket", "description": "Keeps the session on this PC." }
    ]);
    assert!(
        omp_form_prompt(
            &prompt,
            &[call("call-1", json!({ "questions": alike_q }))],
            "/s.jsonl"
        )
        .unverified
    );

    // No open call or two calls
    assert!(omp_form_prompt(&prompt, &[], "/s.jsonl").unverified);
    assert!(
        omp_form_prompt(
            &prompt,
            &[
                open[0].clone(),
                call("call-2", json!({ "questions": questions }))
            ],
            "/s.jsonl"
        )
        .unverified
    );

    // Mismatched question
    let mut mismatched = questions.clone();
    mismatched[0]["question"] = json!("Which other route should carry the session?");
    assert!(
        omp_form_prompt(
            &prompt,
            &[call("call-1", json!({ "questions": mismatched }))],
            "/s.jsonl"
        )
        .unverified
    );

    // Clipped row
    let clipped_screen = screen.replace(
        "Keeps the session on this PC.",
        "Keeps the session on this P…",
    );
    let clipped = parse_omp_form(&clipped_screen, false).expect("clipped should parse");
    assert!(omp_form_prompt(&clipped, &open, "/s.jsonl").unverified);
}

// Test 11: "authorizes a legacy optionless text field only when its question matches"
#[test]
fn test_11_authorizes_a_legacy_optionless_text_field_only_when_its_question_matches() {
    let prompt = card("textarea-100");
    let questions = json!([
        { "question": "Where should sessions persist?", "options": [{ "label": "SQLite" }, { "label": "Redis" }] },
        { "question": "Q2 · Targets", "multi": true, "options": [{ "label": "Desktop" }] },
        { "question": "Q3 · Region", "options": [{ "label": "United States" }] },
        { "question": "Session lifetime (days)", "options": [{ "label": "30" }] },
        { "question": "Notes", "options": [] },
        { "question": "Ship it today", "options": [{ "label": "Ship it today" }] }
    ]);
    let open = vec![call("call-1", json!({ "questions": questions }))];
    let bound = omp_form_prompt(&prompt, &open, "/s.jsonl");
    assert!(!bound.unverified);
    assert_eq!(
        bound.prompt.as_ref().and_then(|p| p.omp_call.as_deref()),
        Some(r#"["/s.jsonl","call-1"]"#)
    );

    let mut mismatched = questions.clone();
    mismatched[4]["question"] = json!("Details");
    assert!(
        omp_form_prompt(
            &prompt,
            &[call("call-1", json!({ "questions": mismatched }))],
            "/s.jsonl"
        )
        .unverified
    );

    let mut with_options = questions.clone();
    with_options[4]["options"] = json!([{ "label": "Yes" }, { "label": "No" }]);
    assert!(
        omp_form_prompt(
            &prompt,
            &[call("call-1", json!({ "questions": with_options }))],
            "/s.jsonl"
        )
        .unverified
    );

    let mut dropdown_q = questions.clone();
    dropdown_q[2] = json!({ "question": "Q3 · Region", "options": [] });
    assert!(
        omp_form_prompt(
            &card("dropdown-100"),
            &[call("call-1", json!({ "questions": dropdown_q }))],
            "/s.jsonl"
        )
        .unverified
    );
}

// Test 12: "submits a legacy form only when every field it lists carries the call's questions"
#[test]
fn test_12_submits_a_legacy_form_only_when_every_field_it_lists_carries_the_calls_questions() {
    let submit = card("submit-60");
    let questions = json!([
        { "question": "Which route should carry the fictional session across a narrow terminal that wraps long lines?", "options": [{ "label": "Local" }, { "label": "Remote" }] },
        { "question": "Targets", "multi": true, "options": [{ "label": "Desktop" }, { "label": "Phone" }] },
        { "question": "Region", "options": [{ "label": "Europe" }, { "label": "United States" }] },
        { "question": "Project name", "options": [] }
    ]);
    let open = vec![call("call-1", json!({ "questions": questions }))];
    assert!(!omp_form_prompt(&submit, &open, "/s.jsonl").unverified);

    let unrelated = json!([
        { "question": "Unrelated question 1", "options": [{ "label": "Local" }, { "label": "Remote" }] },
        { "question": "Unrelated question 2", "multi": true, "options": [{ "label": "Desktop" }, { "label": "Phone" }] },
        { "question": "Unrelated question 3", "options": [{ "label": "Europe" }, { "label": "United States" }] },
        { "question": "Unrelated question 4", "options": [] }
    ]);
    assert!(
        omp_form_prompt(
            &submit,
            &[call("call-1", json!({ "questions": unrelated }))],
            "/s.jsonl"
        )
        .unverified
    );
}

// Test 13: "restores legacy checkbox choices without treating em-dash display text as HTML semantics"
#[test]
fn test_13_restores_legacy_checkbox_choices_without_treating_em_dash_display_text_as_html() {
    let screen = form("checkbox-100")
        .replace("Q2 · Targets", "Which synthetic targets should be checked?")
        .replace("Desktop", "Desktop — Wide terminal layout.")
        .replace("Phone", "Phone — Narrow terminal layout.")
        .replace("Tablet", "Tablet — Medium terminal layout.");
    let prompt = parse_omp_form(&screen, false).expect("legacy checkbox form should parse");
    let questions = json!([
        { "question": "Where should sessions persist?", "options": [{ "label": "SQLite" }, { "label": "Redis" }] },
        {
            "question": "Which synthetic targets should be checked?",
            "multi": true,
            "options": [
                { "label": "Desktop", "description": "Wide terminal layout." },
                { "label": "Phone", "description": "Narrow terminal layout." },
                { "label": "Tablet", "description": "Medium terminal layout." }
            ]
        },
        { "question": "Q3 · Region", "options": [{ "label": "Europe" }, { "label": "United States" }] },
        { "question": "Session lifetime (days)", "options": [] },
        { "question": "Notes", "options": [] },
        { "question": "Ship it today", "options": [{ "label": "Ship it today" }] }
    ]);
    let bound = omp_form_prompt(
        &prompt,
        &[call("call-1", json!({ "questions": questions }))],
        "/s.jsonl",
    );
    assert_eq!(
        bound.prompt.expect("bound").prompt.options,
        vec![
            opt("Desktop", Some("Wide terminal layout.")),
            opt("Phone", Some("Narrow terminal layout.")),
            opt("Tablet", Some("Medium terminal layout.")),
        ]
    );
}

// Test 14: "does not invent descriptions for authored HTML labels containing an em dash"
#[test]
fn test_14_does_not_invent_descriptions_for_authored_html_labels_containing_em_dash() {
    let screen = read_fixture("omp-form-19.4.0-legacy-questions.txt");
    let prompt = parse_omp_form(&screen, false).expect("OMP 19.4 form should parse");
    let html = concat!(
        "<form><fieldset><legend>Which route should carry the fictional session?</legend>",
        "<label><input type=\"radio\" name=\"route\" value=\"x\"> Local socket — Keeps the session on this PC.</label>",
        "<label><input type=\"radio\" name=\"route\" value=\"y\"> Remote relay — Uses the fictional remote endpoint.</label>",
        "</fieldset></form>"
    );
    let bound = omp_form_prompt(
        &prompt,
        &[call("call-1", json!({ "html": html }))],
        "/s.jsonl",
    );
    assert!(!bound.unverified);
    assert_eq!(
        bound.prompt.expect("bound").prompt.options,
        vec![
            opt("Local socket — Keeps the session on this PC.", None),
            opt("Remote relay — Uses the fictional remote endpoint.", None),
        ]
    );
}

// Test 15: "verifies one-question legacy ask forms and rejects ambiguous or incomplete screens"
#[test]
fn test_15_verifies_one_question_legacy_ask_forms_and_rejects_ambiguous_or_incomplete() {
    let radio_parsed =
        parse_omp_form(&legacy_form("one-radio-80"), false).expect("one-radio-80 should parse");
    let radio = public_prompt(&radio_parsed);
    let step_info: Vec<(&str, bool, Option<bool>)> = radio
        .steps
        .as_ref()
        .expect("steps")
        .iter()
        .map(|s| (s.label.as_str(), s.current, s.can_navigate))
        .collect();
    assert_eq!(
        step_info,
        vec![
            ("Which route?", true, Some(false)),
            ("Submit", false, Some(true))
        ]
    );
    assert_eq!(radio.can_step_next, Some(true));
    assert_eq!(radio.can_step_back, None);
    let ns = radio_parsed.native_steps.as_ref().expect("nativeSteps");
    assert_eq!((ns.index, ns.count), (0, 2));
    assert_eq!(ns.next, key::TAB);
    assert_eq!(ns.previous, key::BACKTAB);

    let questions = json!([{
        "question": "Which route?",
        "options": [
            { "label": "Local", "description": "Keeps the session on this PC." },
            { "label": "Remote", "description": "Uses the remote endpoint." }
        ]
    }]);
    let open = vec![call("call-1", json!({ "questions": questions }))];
    let bound = omp_form_prompt(&radio_parsed, &open, "/s.jsonl");
    assert!(!bound.unverified);
    let bp = bound.prompt.expect("bound prompt");
    assert_ne!(bp.prompt.id, radio.id);
    assert_eq!(
        bp.prompt.options,
        vec![
            opt("Local", Some("Keeps the session on this PC.")),
            opt("Remote", Some("Uses the remote endpoint.")),
        ]
    );
    assert_eq!(bp.prompt.custom_option_index, Some(2));
    assert_eq!(bp.omp_call.as_deref(), Some(r#"["/s.jsonl","call-1"]"#));
    assert_eq!(
        flatten_keys(
            &bp,
            AnswerInput {
                option_index: Some(1),
                ..Default::default()
            }
        ),
        vec![key::DOWN, key::ENTER]
    );
    assert_eq!(
        flatten_keys(
            &bp,
            AnswerInput {
                custom_text: Some("Custom".to_string()),
                ..Default::default()
            }
        ),
        vec![
            key::DOWN.to_string(),
            key::DOWN.to_string(),
            "ctrl+k".to_string(),
            "ctrl+u".to_string(),
            paste("Custom"),
            key::ENTER.to_string(),
        ]
    );

    let submit_parsed = parse_omp_form(&legacy_form("one-radio-submit-80"), false)
        .expect("one-radio-submit-80 should parse");
    let submit = public_prompt(&submit_parsed);
    assert_eq!(submit.can_step_back, Some(true));
    assert_eq!(submit.can_step_next, None);
    assert!(!omp_form_prompt(&submit_parsed, &open, "/s.jsonl").unverified);
    assert_eq!(
        flatten_keys(
            &submit_parsed,
            AnswerInput {
                option_index: Some(0),
                ..Default::default()
            }
        ),
        vec![key::ENTER]
    );

    let multi = parse_omp_form(&legacy_form("one-checkbox-80"), false)
        .expect("one-checkbox-80 should parse");
    let multi_bound = omp_form_prompt(
        &multi,
        &[call(
            "call-1",
            json!({
                "questions": [{
                    "question": "Which targets?",
                    "multi": true,
                    "options": [{ "label": "Desktop" }, { "label": "Phone" }]
                }]
            }),
        )],
        "/s.jsonl",
    );
    assert!(!multi_bound.unverified);
    assert_eq!(
        flatten_keys(
            &multi_bound.prompt.expect("multi_bound"),
            AnswerInput {
                option_indices: Some(vec![1]),
                ..Default::default()
            }
        ),
        vec![key::DOWN, key::SPACE, key::ENTER]
    );

    let solo =
        parse_omp_form(&legacy_form("one-solo-80"), false).expect("one-solo-80 should parse");
    let solo_bound = omp_form_prompt(
        &solo,
        &[call(
            "call-1",
            json!({ "questions": [{ "question": "Confirm?", "options": [{ "label": "Continue" }] }] }),
        )],
        "/s.jsonl",
    );
    assert!(!solo_bound.unverified);
    assert_eq!(
        solo_bound.prompt.expect("solo").prompt.custom_option_index,
        None
    );

    // Fail-closed cases
    let mut diff_q = questions.clone();
    diff_q[0]["question"] = json!("Different?");
    assert!(
        omp_form_prompt(
            &radio_parsed,
            &[call("call-1", json!({ "questions": diff_q }))],
            "/s.jsonl"
        )
        .unverified
    );
    assert!(
        omp_form_prompt(
            &submit_parsed,
            &[call("call-1", json!({ "questions": diff_q }))],
            "/s.jsonl"
        )
        .unverified
    );
    assert!(
        omp_form_prompt(
            &radio_parsed,
            &[call("call-1", json!({ "questions": [questions[0], { "question": "Second?", "options": [{ "label": "A" }] }] }))],
            "/s.jsonl"
        )
        .unverified
    );
    assert!(omp_form_prompt(&radio_parsed, &[], "/s.jsonl").unverified);
    assert!(
        omp_form_prompt(
            &radio_parsed,
            &[
                open[0].clone(),
                call("call-2", json!({ "questions": questions }))
            ],
            "/s.jsonl"
        )
        .unverified
    );

    let scrolled_one = parse_omp_form(
        &legacy_box(
            &[
                "Which route?",
                "❯ ○ Local — Keeps the session on this PC.",
                "  ○ Remote — Uses the remote endpoint.",
                "  ○ Other: type your own",
                "",
                "  Submit",
            ],
            "Ask",
            64,
            true,
        ),
        false,
    )
    .expect("scrolled_one");
    assert!(scrolled_one.prompt.steps.is_none());
    assert!(omp_form_prompt(&scrolled_one, &open, "/s.jsonl").unverified);

    let no_submit = parse_omp_form(
        &legacy_box(
            &[
                "Which route?",
                "❯ ○ Local — Keeps the session on this PC.",
                "  ○ Remote — Uses the remote endpoint.",
                "  ○ Other: type your own",
            ],
            "Ask",
            64,
            false,
        ),
        false,
    )
    .expect("no_submit");
    assert!(no_submit.prompt.steps.is_none());
    assert!(omp_form_prompt(&no_submit, &open, "/s.jsonl").unverified);

    let stray_submit_above = parse_omp_form(
        &legacy_box(
            &[
                "  Submit",
                "",
                "Which route?",
                "❯ ○ Local — Keeps the session on this PC.",
                "  ○ Remote — Uses the remote endpoint.",
                "  ○ Other: type your own",
            ],
            "Ask",
            64,
            false,
        ),
        false,
    )
    .expect("stray_submit_above");
    assert!(stray_submit_above.prompt.steps.is_none());
    assert!(omp_form_prompt(&stray_submit_above, &open, "/s.jsonl").unverified);
}

// Test 16: "verifies legacy textareas whose id omp draws as the field label and rejects mismatches"
#[test]
fn test_16_verifies_legacy_textareas_whose_id_omp_draws_as_the_field_label() {
    let textarea_screen = |label: &str, caption: Option<&str>| -> String {
        let mut rows = Vec::new();
        if let Some(c) = caption {
            rows.push(c.to_string());
        }
        rows.push(format!("❯ {label}"));
        rows.push("  │ ".to_string());
        rows.push("  │".to_string());
        rows.push("  │".to_string());
        rows.push("  │".to_string());
        rows.push(String::new());
        rows.push("  Submit".to_string());
        let refs: Vec<&str> = rows.iter().map(String::as_str).collect();
        legacy_box(&refs, "Ask", 64, false)
    };

    let prompt =
        parse_omp_form(&legacy_form("textarea-id-80"), false).expect("textarea-id-80 should parse");
    assert_eq!(prompt.prompt.question, "release note");
    assert_eq!(prompt.prompt.body.as_deref(), Some("Add release notes?"));
    let open = vec![call(
        "call-1",
        json!({ "questions": [{ "id": "release_note", "question": "Add release notes?", "options": [] }] }),
    )];
    let bound = omp_form_prompt(&prompt, &open, "/s.jsonl");
    assert!(!bound.unverified);
    let bp = bound.prompt.expect("bound textarea");
    assert_eq!(bp.omp_call.as_deref(), Some(r#"["/s.jsonl","call-1"]"#));
    assert_eq!(
        flatten_keys(
            &bp,
            AnswerInput {
                custom_text: Some("line 1\nline 2".to_string()),
                ..Default::default()
            }
        ),
        vec![
            "ctrl+k".to_string(),
            "ctrl+u".to_string(),
            paste("line 1\nline 2"),
            key::ENTER.to_string()
        ]
    );

    let dashed = parse_omp_form(&legacy_form("textarea-dashed-80"), false).expect("dashed");
    assert!(
        !omp_form_prompt(
            &dashed,
            &[call("call-1", json!({ "questions": [{ "id": "release__note--v2", "question": "Add release notes?", "options": [] }] }))],
            "/s.jsonl"
        )
        .unverified
    );

    let unnamed = parse_omp_form(&legacy_form("textarea-unnamed-80"), false).expect("unnamed");
    assert!(
        !omp_form_prompt(
            &unnamed,
            &[call(
                "call-1",
                json!({ "questions": [{ "question": "Add release notes?", "options": [] }] })
            )],
            "/s.jsonl"
        )
        .unverified
    );

    let multi_open = vec![call(
        "call-1",
        json!({
            "questions": [
                { "id": "route", "question": "Which route?", "options": [{ "label": "Local" }, { "label": "Remote" }] },
                { "id": "release_note", "question": "Add release notes?", "options": [] }
            ]
        }),
    )];
    let on_choice =
        parse_omp_form(&legacy_form("multi-textarea-choice-80"), false).expect("on_choice");
    assert!(!omp_form_prompt(&on_choice, &multi_open, "/s.jsonl").unverified);

    let on_textarea =
        parse_omp_form(&legacy_form("multi-textarea-open-80"), false).expect("on_textarea");
    assert_eq!(on_textarea.prompt.question, "release note");
    assert_eq!(
        on_textarea.prompt.body.as_deref(),
        Some("Add release notes?")
    );
    assert!(!omp_form_prompt(&on_textarea, &multi_open, "/s.jsonl").unverified);

    let on_submit =
        parse_omp_form(&legacy_form("multi-textarea-submit-80"), false).expect("on_submit");
    assert!(!omp_form_prompt(&on_submit, &multi_open, "/s.jsonl").unverified);

    // Fail-closed cases
    assert!(
        omp_form_prompt(
            &prompt,
            &[call("call-1", json!({ "questions": [{ "id": "release_note", "question": "Add changelog entry?", "options": [] }] }))],
            "/s.jsonl"
        )
        .unverified
    );
    assert!(
        omp_form_prompt(
            &prompt,
            &[call("call-1", json!({ "questions": [{ "id": "commit_note", "question": "Add release notes?", "options": [] }] }))],
            "/s.jsonl"
        )
        .unverified
    );
    let no_legend =
        parse_omp_form(&textarea_screen("release note", None), false).expect("no_legend");
    assert!(omp_form_prompt(&no_legend, &open, "/s.jsonl").unverified);

    let wrong_folded_textarea = parse_omp_form(
        &legacy_box(
            &[
                "Which route?",
                "❯ ○ Local",
                "  ○ Remote",
                "  ○ Other: type your own",
                "",
                "○ unrelated",
                "  type your answer",
                "",
                "  Submit",
            ],
            "Ask · 0 of 2 answered",
            64,
            false,
        ),
        false,
    )
    .expect("wrong_folded_textarea");
    assert!(omp_form_prompt(&wrong_folded_textarea, &multi_open, "/s.jsonl").unverified);

    let choice_drawn_as_id = parse_omp_form(
        &legacy_box(
            &[
                "✓ route",
                "   ✓ Local   Remote",
                "",
                "Add release notes?",
                "❯ release note",
                "  │ ",
                "  │",
                "  │",
                "  │",
                "",
                "  Submit",
            ],
            "Ask · 1 of 2 answered",
            64,
            false,
        ),
        false,
    )
    .expect("choice_drawn_as_id");
    assert!(omp_form_prompt(&choice_drawn_as_id, &multi_open, "/s.jsonl").unverified);
}

// Test 17: "reconciles legacy options whose label starts with Other: as fixed choices"
#[test]
fn test_17_reconciles_legacy_options_whose_label_starts_with_other_as_fixed_choices() {
    let radio = parse_omp_form(&legacy_form("other-radio-80"), false).expect("other-radio-80");
    let open = vec![call(
        "call-1",
        json!({
            "questions": [{
                "question": "Which route?",
                "options": [
                    { "label": "Local", "description": "Keeps the session here." },
                    { "label": "Remote", "description": "Uses the relay." },
                    { "label": "Other: manual setup", "description": "Configure by hand." }
                ]
            }]
        }),
    )];
    let bound = omp_form_prompt(&radio, &open, "/s.jsonl");
    assert!(!bound.unverified);
    let bp = bound.prompt.expect("bound");
    let pub_bp = public_prompt(&bp);
    assert_eq!(
        pub_bp.options,
        vec![
            opt("Local", Some("Keeps the session here.")),
            opt("Remote", Some("Uses the relay.")),
            opt("Other: manual setup", Some("Configure by hand.")),
        ]
    );
    assert_eq!(pub_bp.custom_option_index, None);
    assert_eq!(pub_bp.default_option_index, Some(2));
    assert_eq!(pub_bp.default_custom_text, None);
    assert_eq!(
        flatten_keys(
            &bp,
            AnswerInput {
                option_index: Some(2),
                ..Default::default()
            }
        ),
        vec![key::DOWN, key::DOWN, key::ENTER]
    );

    let focused_other = parse_omp_form(&legacy_form("other-radio-focused-80"), false)
        .expect("other-radio-focused-80");
    let focused_bound = omp_form_prompt(&focused_other, &open, "/s.jsonl");
    assert!(!focused_bound.unverified);
    let fbp = focused_bound.prompt.expect("fbp");
    assert_eq!(
        flatten_keys(
            &fbp,
            AnswerInput {
                option_index: Some(2),
                ..Default::default()
            }
        ),
        vec![key::ENTER]
    );
    assert_eq!(
        flatten_keys(
            &fbp,
            AnswerInput {
                option_index: Some(0),
                ..Default::default()
            }
        ),
        vec![key::UP, key::UP, key::ENTER]
    );

    let checkbox = parse_omp_form(&legacy_form("other-checkbox-first-checked-80"), false)
        .expect("other-checkbox-first-checked-80");
    let checkbox_bound = omp_form_prompt(
        &checkbox,
        &[call(
            "call-1",
            json!({
                "questions": [{
                    "question": "Which routes?",
                    "multi": true,
                    "options": [{ "label": "Local" }, { "label": "Remote" }, { "label": "Other: manual setup" }]
                }]
            }),
        )],
        "/s.jsonl",
    );
    assert!(!checkbox_bound.unverified);
    let cbp = checkbox_bound.prompt.expect("cbp");
    assert_eq!(cbp.prompt.custom_option_index, None);
    assert_eq!(cbp.prompt.default_option_indices, Some(vec![2]));
    assert_eq!(
        flatten_keys(
            &cbp,
            AnswerInput {
                option_indices: Some(vec![1]),
                ..Default::default()
            }
        ),
        vec![key::DOWN, key::SPACE, key::DOWN, key::SPACE, key::ENTER]
    );

    // Fail-closed
    assert!(
        omp_form_prompt(
            &radio,
            &[call(
                "call-1",
                json!({
                    "questions": [{
                        "question": "Which route?",
                        "options": [
                            { "label": "Local", "description": "Keeps the session here." },
                            { "label": "Remote", "description": "Uses the relay." },
                            { "label": "Other: different", "description": "Configure by hand." }
                        ]
                    }]
                })
            )],
            "/s.jsonl"
        )
        .unverified
    );

    let unexpected_extra_other = parse_omp_form(
        &legacy_box(
            &[
                "Which route?",
                "❯ ○ Other manual",
                "  ○ Local",
                "  ○ Remote",
                "  ○ Other: type your own",
                "",
                "  Submit",
            ],
            "Ask",
            64,
            false,
        ),
        false,
    )
    .expect("unexpected_extra_other");
    assert!(
        omp_form_prompt(
            &unexpected_extra_other,
            &[call("call-1", json!({
                "questions": [{
                    "question": "Which route?",
                    "options": [{ "label": "Other manual" }, { "label": "Local" }, { "label": "Remote" }]
                }]
            }))],
            "/s.jsonl"
        )
        .unverified
    );

    let missing_other = parse_omp_form(
        &legacy_box(
            &["Which route?", "❯ ○ Local", "  ○ Remote", "", "  Submit"],
            "Ask",
            64,
            false,
        ),
        false,
    )
    .expect("missing_other");
    assert!(
        omp_form_prompt(
            &missing_other,
            &[call(
                "call-1",
                json!({
                    "questions": [{
                        "question": "Which route?",
                        "options": [{ "label": "Local" }, { "label": "Remote" }]
                    }]
                })
            )],
            "/s.jsonl"
        )
        .unverified
    );
}

// Test 18: "verifies long unbroken legacy option labels that wrap mid-word while keeping unwrapped spaces strict"
#[test]
fn test_18_verifies_long_unbroken_legacy_option_labels_that_wrap_mid_word() {
    let url = "https://example.com/very-long-unbroken-route-identifier";
    let wrapped_screen = legacy_form("wrap-46");
    let prompt = parse_omp_form(&wrapped_screen, false).expect("wrap-46");
    let open = vec![call(
        "call-1",
        json!({
            "questions": [{
                "question": "Which route?",
                "options": [
                    { "label": url, "description": "Keeps the session on this PC." },
                    { "label": "Remote", "description": "https://relay.example.com/unbroken-endpoint-id" }
                ]
            }]
        }),
    )];
    let bound = omp_form_prompt(&prompt, &open, "/s.jsonl");
    assert!(!bound.unverified);
    assert_eq!(
        bound.prompt.expect("bound").prompt.options,
        vec![
            opt(url, Some("Keeps the session on this PC.")),
            opt(
                "Remote",
                Some("https://relay.example.com/unbroken-endpoint-id")
            ),
        ]
    );

    let wrapped_other =
        parse_omp_form(&legacy_form("wrap-other-46"), false).expect("wrap-other-46");
    let wrapped_other_bound = omp_form_prompt(
        &wrapped_other,
        &[call(
            "call-1",
            json!({
                "questions": [{
                    "question": "Which route?",
                    "options": [{ "label": "Local" }, { "label": "Remote" }, { "label": format!("Other: {url}") }]
                }]
            }),
        )],
        "/s.jsonl",
    );
    assert!(!wrapped_other_bound.unverified);
    let wob = wrapped_other_bound.prompt.expect("wob");
    assert_eq!(wob.prompt.custom_option_index, None);
    assert_eq!(wob.prompt.options[2].label, format!("Other: {url}"));

    let caption_open = vec![call(
        "call-1",
        json!({
            "questions": [{
                "question": format!("Inspect {url}?"),
                "options": [{ "label": "Yes" }, { "label": "No" }]
            }]
        }),
    )];
    let wrapped_caption =
        parse_omp_form(&legacy_form("wrap-caption-46"), false).expect("wrap-caption-46");
    let wrapped_caption_bound = omp_form_prompt(&wrapped_caption, &caption_open, "/s.jsonl");
    assert!(!wrapped_caption_bound.unverified);
    let wcb = wrapped_caption_bound.prompt.expect("wcb");
    assert_eq!(wcb.prompt.question, format!("Inspect {url}?"));
    assert_eq!(
        wcb.prompt.steps.as_ref().expect("steps")[0].label,
        format!("Inspect {url}?")
    );

    let wrapped_caption_submit_screen = legacy_form("wrap-caption-submit-46");
    let wrapped_caption_submit =
        parse_omp_form(&wrapped_caption_submit_screen, false).expect("wrap-caption-submit-46");
    let wcsb = omp_form_prompt(&wrapped_caption_submit, &caption_open, "/s.jsonl");
    assert!(!wcsb.unverified);
    let wcsbp = wcsb.prompt.expect("wcsbp");
    assert_eq!(
        wcsbp.prompt.answers.as_ref().expect("answers")[0]
            .question
            .as_deref(),
        Some(format!("Inspect {url}?").as_str())
    );
    assert_eq!(
        wcsbp.prompt.steps.as_ref().expect("steps")[0].label,
        format!("Inspect {url}?")
    );

    let clipped_caption_submit = parse_omp_form(
        &wrapped_caption_submit_screen.replace("oute-identifier?", "oute-identifie…?"),
        false,
    )
    .expect("clipped_caption_submit");
    assert!(omp_form_prompt(&clipped_caption_submit, &caption_open, "/s.jsonl").unverified);

    // Fail-closed cases
    let single_line_missing_space = parse_omp_form(
        &legacy_box(
            &[
                "Which route?",
                "❯ ○ Use localsocket",
                "  ○ Remote relay",
                "  ○ Other: type your own",
                "",
                "  Submit",
            ],
            "Ask",
            64,
            false,
        ),
        false,
    )
    .expect("single_line_missing_space");
    assert!(
        omp_form_prompt(
            &single_line_missing_space,
            &[call(
                "call-1",
                json!({
                    "questions": [{
                        "question": "Which route?",
                        "options": [{ "label": "Use local socket" }, { "label": "Remote relay" }]
                    }]
                })
            )],
            "/s.jsonl"
        )
        .unverified
    );

    assert!(
        omp_form_prompt(
            &prompt,
            &[call("call-1", json!({
                "questions": [{
                    "question": "Which route?",
                    "options": [
                        { "label": "https://example.com/very-long-unbroken-other-identifier", "description": "Keeps the session on this PC." },
                        { "label": "Remote", "description": "https://relay.example.com/unbroken-endpoint-id" }
                    ]
                }]
            }))],
            "/s.jsonl"
        )
        .unverified
    );

    let clipped_wrap = parse_omp_form(
        &wrapped_screen.replace("route-identifier", "route-identifie…"),
        false,
    )
    .expect("clipped_wrap");
    assert!(omp_form_prompt(&clipped_wrap, &open, "/s.jsonl").unverified);

    let colliding = parse_omp_form(
        &legacy_box(
            &[
                "Which route?",
                "❯ ○ foo",
                "    bar",
                "  ○ foobar",
                "  ○ Other: type your own",
                "",
                "  Submit",
            ],
            "Ask",
            64,
            false,
        ),
        false,
    )
    .expect("colliding");
    assert!(
        omp_form_prompt(
            &colliding,
            &[call(
                "call-1",
                json!({
                    "questions": [{
                        "question": "Which route?",
                        "options": [{ "label": "foo bar" }, { "label": "foobar" }]
                    }]
                })
            )],
            "/s.jsonl"
        )
        .unverified
    );
}

// Test 19: "reads no card while the form does not hold the keys, or once it is answered"
#[test]
fn test_19_reads_no_card_while_the_form_does_not_hold_the_keys_or_once_answered() {
    assert!(parse_omp_form(&form("note-open-100"), false).is_none());
    assert!(parse_omp_form(&form("settled-60"), false).is_none());
    let tail = format!("{}\n{}", form("radio-100"), "output\n".repeat(12));
    assert!(parse_omp_form(&tail, false).is_none());
}

// Test 20: "says more options are in the terminal rather than offering the rows that show as the whole group"
#[test]
fn test_20_says_more_options_are_in_the_terminal_rather_than_offering_shown_rows() {
    let first_parsed = scrolled("cut-46");
    let first = public_prompt(&first_parsed);
    assert_eq!(
        first.question,
        "Q2 · How far should I go?. More options are listed in the terminal."
    );
    assert_eq!(first.options, vec![opt(SHIP[0], None)]);
    assert_eq!(first.custom_option_index, None);
    assert_eq!(first.default_option_index, Some(0));
    let q_own = first
        .own_text
        .as_ref()
        .and_then(|o| o.question.as_ref())
        .expect("own_text.question");
    assert_eq!(
        q_own,
        &CardText {
            key: "{question}. More options are listed in the terminal.".to_string(),
            vars: Some(indexmap::indexmap! {
                "question".to_string() => CardTextVar::Str("Q2 · How far should I go?".to_string())
            }),
        }
    );
    assert_eq!(
        flatten_keys(
            &first_parsed,
            AnswerInput {
                option_index: Some(0),
                ..Default::default()
            }
        ),
        vec![key::ENTER]
    );

    let cut_top = public_prompt(&scrolled("cut-top-46"));
    assert_eq!(
        cut_top.question,
        "Choose an option. More options are listed in the terminal."
    );
    assert_eq!(
        cut_top.options,
        vec![
            opt("United States, where the fictional billing runs", None),
            opt("Asia Pacific, nearest the fictional support desk", None),
            opt("South America & the fictional archive \"cold\" tier", None),
        ]
    );
    assert_eq!(cut_top.custom_option_index, None);

    let other_parsed = scrolled("cut-other-46");
    let other = public_prompt(&other_parsed);
    assert_eq!(other.question, "Q2 · How far should I go?");
    assert_eq!(
        other.options,
        SHIP.iter().map(|s| opt(s, None)).collect::<Vec<_>>()
    );
    assert_eq!(other.custom_option_index, Some(3));
    assert_eq!(
        flatten_keys(
            &other_parsed,
            AnswerInput {
                custom_text: Some("later".to_string()),
                ..Default::default()
            }
        ),
        vec![
            "ctrl+k".to_string(),
            "ctrl+u".to_string(),
            paste("later"),
            key::ENTER.to_string()
        ]
    );
}

// Test 21: "makes a cut radio group whole from its call's HTML with a different id for the new option indexes"
#[test]
fn test_21_makes_a_cut_radio_group_whole_from_its_calls_html_with_different_id() {
    let first = scrolled("cut-46");
    let whole_parsed = bound_html(&first, &html_fixture("cut"));
    let whole = public_prompt(&whole_parsed);
    assert_ne!(whole.id, first.prompt.id);
    assert_eq!(whole.question, "Q2 · How far should I go?");
    assert_eq!(
        whole.options,
        SHIP.iter().map(|s| opt(s, None)).collect::<Vec<_>>()
    );
    assert_eq!(whole.custom_option_index, Some(3));
    assert_eq!(whole.default_option_index, Some(0));
    assert!(
        whole
            .own_text
            .as_ref()
            .and_then(|o| o.question.as_ref())
            .is_none()
    );
    assert_eq!(
        flatten_keys(
            &whole_parsed,
            AnswerInput {
                option_index: Some(2),
                ..Default::default()
            }
        ),
        vec![key::DOWN, key::DOWN, key::ENTER]
    );
    assert_eq!(
        flatten_keys(
            &whole_parsed,
            AnswerInput {
                custom_text: Some("later".to_string()),
                ..Default::default()
            }
        ),
        vec![
            key::DOWN.to_string(),
            key::DOWN.to_string(),
            key::DOWN.to_string(),
            "ctrl+k".to_string(),
            "ctrl+u".to_string(),
            paste("later"),
            key::ENTER.to_string(),
        ]
    );

    let down_bound = bound_html(&scrolled("cut-down-46"), &html_fixture("cut"));
    assert_eq!(
        flatten_keys(
            &down_bound,
            AnswerInput {
                option_index: Some(0),
                ..Default::default()
            }
        ),
        vec![key::UP, key::ENTER]
    );

    let top_parsed = bound_html(&scrolled("cut-top-46"), &html_fixture("cut-top"));
    let top = public_prompt(&top_parsed);
    assert_eq!(top.question, "Choose an option");
    assert_eq!(top.custom_option_index, Some(5));
    let top_labels: Vec<&str> = top.options.iter().map(|o| o.label.as_str()).collect();
    assert_eq!(
        top_labels,
        vec![
            "Europe, close to most of the fictional team and its data",
            "United States, where the fictional billing runs",
            "Asia Pacific, nearest the fictional support desk",
            "South America & the fictional archive \"cold\" tier",
            "Africa, for the fictional disaster-recovery copy",
        ]
    );
    assert_eq!(
        flatten_keys(
            &top_parsed,
            AnswerInput {
                option_index: Some(0),
                ..Default::default()
            }
        ),
        vec![key::UP, key::UP, key::UP, key::ENTER]
    );
}

// Test 22: "leaves a bottom-clipped label to the terminal even if it exactly matches another group's option"
#[test]
fn test_22_leaves_a_bottom_clipped_label_to_the_terminal_even_if_matching_another_group() {
    let screen = scrolled_screen("cut-46")
        .split('\n')
        .filter(|row| !row.contains("said \"personal repo\"."))
        .collect::<Vec<_>>()
        .join("\n");
    let prompt = parse_omp_form(&screen, false).expect("visible Q2 rows should parse");
    let prefix = SHIP[0].replace(" said \"personal repo\".", "");
    let overlapping = html_fixture("cut").replace("No. Leave the running build as it is.", &prefix);
    let live = omp_form_prompt(
        &prompt,
        &[call("call-1", json!({ "html": overlapping }))],
        "/s.jsonl",
    );
    assert!(live.prompt.is_none());
}

// Test 23: "keeps the cut card when the call's HTML does not place the shown rows in exactly one group"
#[test]
fn test_23_keeps_the_cut_card_when_html_does_not_place_shown_rows_in_one_group() {
    let first = scrolled("cut-46");
    assert_eq!(
        bound_html(&first, &html_fixture("cut-top"))
            .prompt
            .options
            .len(),
        1
    );

    let cut_html = html_fixture("cut");
    let ship_start = cut_html
        .find("<label><input type=\"radio\" name=\"ship\"")
        .expect("ship start");
    let ship_end = cut_html[ship_start..]
        .find("</fieldset>")
        .expect("ship end")
        + ship_start
        + "</fieldset>".len();
    let ship_chunk = cut_html[ship_start..ship_end].replace("name=\"ship\"", "name=\"again\"");
    let twice = format!("{cut_html}<form><fieldset><legend>Again</legend>{ship_chunk}</form>");
    assert_eq!(bound_html(&first, &twice).prompt.options.len(), 1);

    let disabled = cut_html.replace("value=\"local-only\"", "value=\"local-only\" disabled");
    assert_eq!(bound_html(&first, &disabled).prompt.options.len(), 1);
}

// Test 24: "labels each option as omp does"
#[test]
fn test_24_labels_each_option_as_omp_does() {
    let html = concat!(
        "<label for=\"a1\">Named by for</label><input type=\"radio\" name=\"a\" id=\"a1\">",
        "<input type=\"radio\" name=\"a\" aria-label=\"Named by aria\">",
        "<input type=\"radio\" name=\"a\" value=\"by-value\">",
        "<label><input type=\"radio\" name=\"b\"> A <img alt=\"pic\"> &amp; <code>code</code><select><option>not this</option></select></label>",
        "<label><input type=\"radio\" name=\"b\"> Other place</label>",
        "<label><input type=\"checkbox\" name=\"c\" disabled> Lone</label>"
    );
    assert_eq!(
        form_choice_groups(html),
        vec![
            FormChoiceGroup {
                multi: false,
                labels: vec![
                    "Named by for".to_string(),
                    "Named by aria".to_string(),
                    "by-value".to_string()
                ],
                disabled: false,
                other: true,
            },
            FormChoiceGroup {
                multi: false,
                labels: vec!["A pic & code".to_string(), "Other place".to_string()],
                disabled: false,
                other: false,
            },
            FormChoiceGroup {
                multi: true,
                labels: vec!["Lone".to_string()],
                disabled: true,
                other: false,
            },
        ]
    );
}
