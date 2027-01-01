use serde_json::Value;

use ovis_dialogs_pi::answer_keys;
use ovis_dialogs_pi::core_compat::shared::{
    AnswerStep, OmoAsk, OmoAskOption, OmoAskQuestion, PromptAnswer,
};
use ovis_dialogs_pi::pi_ask::{parse_pi_ask, readers};

fn ask_fixture() -> Value {
    let raw = include_str!(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/tests/fixtures/pi-ask-2.13.9.json"
    ));
    serde_json::from_str(raw).expect("valid pi-ask-2.13.9.json")
}

fn nav_fixture() -> Value {
    let raw = include_str!(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/tests/fixtures/pi-ask-navigation.json"
    ));
    serde_json::from_str(raw).expect("valid pi-ask-navigation.json")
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

fn ans_multi(indices: Vec<usize>) -> PromptAnswer {
    PromptAnswer {
        pane_id: "p".to_string(),
        prompt_id: "id".to_string(),
        option_index: None,
        option_indices: Some(indices),
        custom_text: None,
        step_back: None,
        step_next: None,
        step_index: None,
        draft: None,
    }
}

fn ans_opt(index: usize) -> PromptAnswer {
    PromptAnswer {
        pane_id: "p".to_string(),
        prompt_id: "id".to_string(),
        option_index: Some(index),
        option_indices: None,
        custom_text: None,
        step_back: None,
        step_next: None,
        step_index: None,
        draft: None,
    }
}

#[test]
fn pi_ask_single_select_and_custom_steps() {
    let fix = ask_fixture();
    let single = parse_pi_ask(fix["single"].as_str().unwrap(), None).expect("parsed single");
    assert_eq!(single.responder, "pi-ask-question");
    assert!(!single.prompt.multi_select);
    assert_eq!(single.selected_index, 0);
    assert!(single.prompt.custom_option_index.is_some());

    let second =
        parse_pi_ask(fix["single-second"].as_str().unwrap(), None).expect("parsed single-second");
    assert_eq!(second.selected_index, 1);
    assert_eq!(single.prompt.id, second.prompt.id);

    // Custom steps navigate to Other, clear with ctrl+u, type text, press enter
    let steps = answer_keys(&single, &ans_custom("hello")).expect("custom steps");
    assert!(steps.contains(&AnswerStep::keys(vec!["ctrl+u".to_string()])));
    assert!(steps.contains(&AnswerStep::text("hello")));
    assert_eq!(
        steps.last(),
        Some(&AnswerStep::keys(vec!["enter".to_string()]))
    );

    // Newline in inline custom answer is rejected
    assert!(answer_keys(&single, &ans_custom("line1\nline2")).is_err());
}

#[test]
fn pi_ask_custom_typing_state_and_draft_capture() {
    let fix = ask_fixture();
    let empty = parse_pi_ask(fix["single-custom-empty"].as_str().unwrap(), None)
        .expect("parsed single-custom-empty");
    assert_eq!(empty.pi_ask_typing, Some(true));
    assert_eq!(empty.pi_ask_draft.as_deref(), Some(""));

    let draft = parse_pi_ask(fix["single-custom-draft"].as_str().unwrap(), None)
        .expect("parsed single-custom-draft");
    assert_eq!(draft.pi_ask_typing, Some(true));
    assert!(draft.pi_ask_draft.as_deref().is_some_and(|d| !d.is_empty()));
}

#[test]
fn pi_ask_multi_select_toggle_and_submit_keys() {
    let fix = ask_fixture();
    let multi = parse_pi_ask(fix["multi"].as_str().unwrap(), None).expect("parsed multi");
    assert!(multi.prompt.multi_select);
    assert_eq!(multi.prompt.custom_option_index, None);
    assert_eq!(multi.checked_option_indices, Vec::<usize>::new());

    let checked =
        parse_pi_ask(fix["multi-checked"].as_str().unwrap(), None).expect("parsed multi-checked");
    assert_eq!(checked.checked_option_indices.len(), 1);
    assert_ne!(multi.prompt.id, checked.prompt.id);

    let steps = answer_keys(&multi, &ans_multi(vec![0, 1])).expect("multi steps");
    assert_eq!(
        steps.last(),
        Some(&AnswerStep::keys(vec!["enter".to_string()]))
    );
    assert!(steps.contains(&AnswerStep::keys(vec!["space".to_string()])));

    // Multi with custom draft fails closed
    assert!(parse_pi_ask(fix["multi-custom-draft"].as_str().unwrap(), None).is_none());
}

#[test]
fn pi_ask_rejects_notes_preview_and_overflow_screens() {
    let fix = ask_fixture();
    assert!(parse_pi_ask(fix["notes"].as_str().unwrap(), None).is_none());
    assert!(parse_pi_ask(fix["preview"].as_str().unwrap(), None).is_none());
    assert!(parse_pi_ask(fix["overflow"].as_str().unwrap(), None).is_none());
}

#[test]
fn pi_ask_tabs_review_complete_and_incomplete() {
    let fix = ask_fixture();
    // Plain-text tabs-first has no ANSI SGR styling -> steps present but non-navigable
    let tabs_first =
        parse_pi_ask(fix["tabs-first"].as_str().unwrap(), None).expect("parsed tabs-first");
    assert_eq!(tabs_first.pi_ask_form, None);
    assert!(tabs_first.prompt.steps.is_some());

    // Colored navigation fixture has active tab index 0 and can step next
    let nav = nav_fixture();
    let nav_first = parse_pi_ask(nav["first"].as_str().unwrap(), None).expect("parsed nav first");
    assert_eq!(nav_first.pi_ask_form.as_ref().map(|f| f.index), Some(0));
    assert_eq!(nav_first.prompt.can_step_back, Some(false));
    assert_eq!(nav_first.prompt.can_step_next, Some(true));

    let review = parse_pi_ask(fix["review"].as_str().unwrap(), None).expect("parsed review");
    assert_eq!(review.responder, "pi-ask-submit");
    assert_eq!(review.prompt.options.len(), 2);
    assert_eq!(review.prompt.options[0].label, "Submit answers");
    assert_eq!(review.prompt.options[1].label, "Cancel");
    assert_eq!(review.reject_with_escape_index, None);

    let incomplete = parse_pi_ask(nav["review-incomplete"].as_str().unwrap(), None)
        .expect("parsed review-incomplete");
    assert_eq!(incomplete.responder, "pi-ask-submit");
    assert_eq!(incomplete.prompt.options.len(), 1);
    assert_eq!(incomplete.prompt.options[0].label, "Cancel");
    assert_eq!(incomplete.reject_with_escape_index, Some(0));
    assert_eq!(
        answer_keys(&incomplete, &ans_opt(0)).unwrap(),
        vec![AnswerStep::keys(vec!["esc".to_string()])]
    );
}

#[test]
fn pi_ask_expected_omo_ask_verification_and_readers_dispatch() {
    let nav = nav_fixture();
    let first_screen = nav["first-answered"].as_str().unwrap();
    let base = parse_pi_ask(first_screen, None).expect("parsed first-answered without expected");

    let expected = OmoAsk {
        id: Some("call-42".to_string()),
        wait: None,
        questions: vec![
            OmoAskQuestion {
                id: None,
                header: base.prompt.steps.as_ref().unwrap()[0].label.clone(),
                question: base.prompt.question.clone(),
                multi_select: false,
                options: base
                    .prompt
                    .options
                    .iter()
                    .map(|o| OmoAskOption {
                        label: o.label.strip_suffix(" ✔").unwrap_or(&o.label).to_string(),
                        description: o.description.clone(),
                    })
                    .collect(),
            },
            OmoAskQuestion {
                id: None,
                header: base.prompt.steps.as_ref().unwrap()[1].label.clone(),
                question: "Second?".to_string(),
                multi_select: false,
                options: vec![],
            },
        ],
    };

    let bound = parse_pi_ask(first_screen, Some(&expected)).expect("bound to expected OmoAsk");
    assert!(bound.prompt.default_option_index.is_some());
    assert!(
        bound
            .pi_ask_form
            .as_ref()
            .unwrap()
            .identity
            .starts_with("call-42\0")
    );
    assert_ne!(bound.prompt.id, base.prompt.id);

    // Mismatched header fails closed
    let mut bad = expected.clone();
    bad.questions[0].header = "WrongHeader".to_string();
    assert!(parse_pi_ask(first_screen, Some(&bad)).is_none());

    // Readers dispatch by responder
    let r = readers();
    assert_eq!(r.len(), 2);
    assert!((r[0].parse_fn)(first_screen, &Default::default()).is_some());
    assert!((r[1].parse_fn)(first_screen, &Default::default()).is_none());
}
