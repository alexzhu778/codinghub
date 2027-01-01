use ovis_conversation_and_ledgers::claude_question::{
    HeldQuestion, held_question_answer, shows_held_question,
};
use ovis_conversation_and_ledgers::codex_queue::{
    QueueFront, QueuedQuestion, clean_line, codex_queued_prompt, normalize_text,
    queued_question_count, same_text, strip_ansi,
};
use ovis_conversation_and_ledgers::pending_requests::{
    BeginOutcome, EntryState, PendingInputErrorCode, PendingRequestBook,
};
use ovis_conversation_and_ledgers::protocol::{
    InteractivePrompt, InteractivePromptOption, PromptAnswer, PromptAnswerDraft, PromptKind,
    QueuedState,
};

// ======================= codex_queue tests (6 tests) =======================

#[test]
fn codex_queue_counts_collapsed_questions_with_ansi_and_box_borders() {
    let screen = "\x1b[36m│ • Queued follow-up inputs │\x1b[0m\n│ ? 2 questions · 8s │\n│ alt+↑ to answer │\n› Type a message\n";
    assert_eq!(queued_question_count(screen), 2);

    // Codex 0.164 Ultra reasoning prompt uses `»`
    let ultra = "Queued follow-up inputs\n? 1 question · 2s\nalt+↑ to answer\n» Ask anything\n";
    assert_eq!(queued_question_count(ultra), 1);
}

#[test]
fn codex_queue_returns_zero_when_blocked_by_pending_message_or_open_question_or_menu_row() {
    // Blocked by `↳ `
    let with_arrow =
        "Queued follow-up inputs\n↳ user draft\n? 2 questions · 8s\nalt+↑ to answer\n› Ask...\n";
    assert_eq!(queued_question_count(with_arrow), 0);

    // Blocked by "Messages to be submitted"
    let with_msgs = "Queued follow-up inputs\nMessages to be submitted\n? 2 questions\nalt+↑ to answer\n› Ask...\n";
    assert_eq!(queued_question_count(with_msgs), 0);

    // Blocked by open async question hint (enter ... submit ... skip / ctrl+])
    let with_open = "Queued follow-up inputs\n? 1 question\nalt+↑ to answer\n› Ask...\nenter to submit · esc to skip\n";
    assert_eq!(queued_question_count(with_open), 0);

    let with_ctrl = "Queued follow-up inputs\n? 1 question\nalt+↑ to answer\n› Ask...\nreturn submit · ctrl + ] dismiss\n";
    assert_eq!(queued_question_count(with_ctrl), 0);

    // Numbered menu row `› 1. Option` is NOT the main prompt
    let menu_row = "Queued follow-up inputs\n? 1 question\nalt+↑ to answer\n› 1. Approve\n";
    assert_eq!(queued_question_count(menu_row), 0);
}

#[test]
fn codex_queue_enforces_header_distance_and_count_window_boundaries() {
    // Header more than 16 lines from bottom -> 0
    let mut lines = vec![
        "Queued follow-up inputs".to_string(),
        "? 1 question".to_string(),
        "alt+↑ to answer".to_string(),
        "› Ask...".to_string(),
    ];
    for i in 0..13 {
        lines.push(format!("footer {i}"));
    }
    assert_eq!(lines.len(), 17);
    assert_eq!(queued_question_count(&lines.join("\n")), 0);

    // Exactly 16 lines from header -> allowed
    lines.pop();
    assert_eq!(lines.len(), 16);
    assert_eq!(queued_question_count(&lines.join("\n")), 1);

    // Count line at header + 8 (> header + 7) -> 0
    let mut far = vec!["Queued follow-up inputs".to_string()];
    for i in 0..7 {
        far.push(format!("filler {i}"));
    }
    far.push("? 1 question".to_string());
    far.push("alt+↑ to answer".to_string());
    far.push("› Ask...".to_string());
    assert_eq!(queued_question_count(&far.join("\n")), 0);
}

#[test]
fn codex_queued_prompt_builds_prompt_and_matches_front_override() {
    let screen = "Queued follow-up inputs\n? 2 questions · 4s\nalt+↑ to answer\n› Ask...\n";
    let unanswered = vec![
        QueuedQuestion {
            key: "q1".into(),
            title: "Older skipped?".into(),
            options: vec!["A".into()],
        },
        QueuedQuestion {
            key: "q2".into(),
            title: "First  active\tquestion?".into(),
            options: vec!["Yes".into(), "No".into()],
        },
        QueuedQuestion {
            key: "q3".into(),
            title: "Second active question?".into(),
            options: vec!["Alpha".into(), "Beta".into()],
        },
    ];

    let prompt = codex_queued_prompt(screen, &unanswered, None).expect("prompt");
    assert_eq!(prompt.agent, "codex");
    assert_eq!(prompt.kind, PromptKind::Question);
    assert_eq!(prompt.title, "Question 1 of 2");
    assert_eq!(prompt.question, "First active question?");
    assert_eq!(prompt.options.len(), 2);
    assert_eq!(prompt.custom_option_index, Some(2));
    assert_eq!(prompt.queued, Some(QueuedState::Collapsed));
    assert_eq!(prompt.id.len(), 12);

    // Front override selects q3 explicitly
    let front = QueueFront {
        question: "Second active question?".into(),
        options: vec!["Alpha".into(), "Beta".into()],
    };
    let overridden = codex_queued_prompt(screen, &unanswered, Some(&front)).expect("front prompt");
    assert_eq!(overridden.question, "Second active question?");
    assert_ne!(overridden.id, prompt.id);
}

#[test]
fn codex_queued_prompt_rejects_short_unanswered_or_blank_title() {
    let screen = "Queued follow-up inputs\n? 2 questions\nalt+↑ to answer\n› Ask...\n";
    let only_one = vec![QueuedQuestion {
        key: "q1".into(),
        title: "Only one".into(),
        options: vec!["Yes".into()],
    }];
    assert!(codex_queued_prompt(screen, &only_one, None).is_none());

    // Blank title (including JS whitespace, excluding U+0085)
    let screen1 = "Queued follow-up inputs\n? 1 question\nalt+↑ to answer\n› Ask...\n";
    let blank_q = vec![QueuedQuestion {
        key: "q1".into(),
        title: " \t\u{00A0} ".into(),
        options: vec!["Yes".into()],
    }];
    assert!(codex_queued_prompt(screen1, &blank_q, None).is_none());

    // Single question has title "Question" (no "1 of N")
    let nel_q = vec![QueuedQuestion {
        key: "q1".into(),
        title: "\u{0085}".into(), // U+0085 is NOT JS whitespace!
        options: vec![],
    }];
    let p = codex_queued_prompt(screen1, &nel_q, None).expect("NEL is not blank in JS");
    assert_eq!(p.title, "Question");
    assert_eq!(p.custom_option_index, Some(0));
}

#[test]
fn codex_queue_text_helpers_strip_ansi_clean_normalize_and_same_text() {
    assert_eq!(strip_ansi("\x1b[1;31mhi\x1b[0m"), "hi");
    assert_eq!(clean_line("  │  hello  │  "), "hello");
    assert_eq!(normalize_text("  a \t\n b\u{00A0}c  "), "a b c");

    assert!(same_text("Pick a color!", "pick a color"));
    let long_prefix = "123456789012345678901234…"; // 24 comparable chars + ellipsis
    assert!(same_text(long_prefix, "12345678901234567890123456789"));
    let short_prefix = "12345678901234567890123…"; // 23 comparable chars (< 24)
    assert!(!same_text(short_prefix, "12345678901234567890123456789"));
}

// ======================= pending_requests tests (6 tests) =======================

#[test]
fn pending_request_book_deduplicates_matching_fingerprint_and_rejects_mismatch() {
    let mut book: PendingRequestBook<i32> = PendingRequestBook::new();
    let mut calls = 0;
    let r1 = book.run(1, "fp-a", || {
        calls += 1;
        Ok(42)
    });
    assert_eq!(r1, Ok(&EntryState::Resolved(42)));
    assert_eq!(calls, 1);

    // Same id + same fingerprint returns cached receipt without re-running task
    let r2 = book.run(1, "fp-a", || {
        calls += 1;
        Ok(99)
    });
    assert_eq!(r2, Ok(&EntryState::Resolved(42)));
    assert_eq!(calls, 1);

    // Same id + different fingerprint -> InvalidSubmitId
    let err = book.get(1, "fp-b").unwrap_err();
    assert_eq!(err.code, PendingInputErrorCode::InvalidSubmitId);
}

#[test]
fn pending_request_book_evicts_oldest_resolved_and_retires_ids() {
    let mut book: PendingRequestBook<&'static str> = PendingRequestBook::with_options(|_| false, 2);
    assert!(book.run(10, "a", || Ok("v1")).is_ok());
    assert!(book.run(20, "b", || Ok("v2")).is_ok());
    assert_eq!(book.size(), 2);

    // Adding id=30 evicts id=10 and sets retired_through=10
    assert!(book.run(30, "c", || Ok("v3")).is_ok());
    assert_eq!(book.size(), 2);
    assert!(!book.has(10));
    assert!(book.has(20));
    assert!(book.has(30));
    assert_eq!(book.retired_through(), 10);

    // Reusing retired id 10 or older id 5 fails with RetiredSubmitId
    assert_eq!(
        book.get(10, "a").unwrap_err().code,
        PendingInputErrorCode::RetiredSubmitId
    );
    assert_eq!(
        book.get(5, "x").unwrap_err().code,
        PendingInputErrorCode::RetiredSubmitId
    );
    // Non-retired unknown id 11 returns Ok(None)
    assert_eq!(book.get(11, "x"), Ok(None));
}

#[test]
fn pending_request_book_never_evicts_unresolved_entries_and_enforces_limit() {
    let mut book: PendingRequestBook<i32> = PendingRequestBook::with_options(|_| false, 2);
    assert_eq!(book.begin(1, "a"), Ok(BeginOutcome::Started));
    assert_eq!(book.begin(2, "b"), Ok(BeginOutcome::Started));
    assert_eq!(book.begin(1, "a"), Ok(BeginOutcome::Existing));

    // Both entries are still Pending -> cannot evict -> PendingLimit
    let err = book.begin(3, "c").unwrap_err();
    assert_eq!(err.code, PendingInputErrorCode::PendingLimit);

    // Resolve id=2 (even though id=1 is older, id=2 is resolved so id=2 gets evicted!)
    assert!(book.resolve_ok(2, 200));
    assert_eq!(book.begin(3, "c"), Ok(BeginOutcome::Started));
    assert!(book.has(1));
    assert!(!book.has(2));
    assert!(book.has(3));
    assert_eq!(book.retired_through(), 2);
}

#[test]
fn pending_request_book_respects_pinned_predicate() {
    let mut book: PendingRequestBook<bool> = PendingRequestBook::with_options(|&v| v, 2);
    assert!(book.run(1, "a", || Ok(true)).is_ok()); // pinned!
    assert!(book.run(2, "b", || Ok(false)).is_ok()); // unpinned

    // Evicts 2 (unpinned), keeps 1 (pinned)
    assert!(book.run(3, "c", || Ok(true)).is_ok());
    assert!(book.has(1));
    assert!(!book.has(2));
    assert!(book.has(3));

    // Now both 1 and 3 are pinned -> PendingLimit
    assert_eq!(
        book.run(4, "d", || Ok(false)).unwrap_err().code,
        PendingInputErrorCode::PendingLimit
    );
}

#[test]
fn pending_request_book_rejected_entries_are_resolved_and_evictable() {
    let mut book: PendingRequestBook<i32, String> = PendingRequestBook::with_options(|_| true, 1);
    let res = book.run(1, "a", || Err("boom".to_string()));
    assert_eq!(res, Ok(&EntryState::Rejected("boom".to_string())));

    // Even with pinned=|_| true, a Rejected entry has value() == None so it is NOT pinned and can be evicted
    assert!(book.run(2, "b", || Ok(7)).is_ok());
    assert!(!book.has(1));
    assert!(book.has(2));
    assert_eq!(book.retired_through(), 1);
}

#[test]
fn pending_request_book_retired_through_starts_at_minus_one() {
    let mut book: PendingRequestBook<i32> = PendingRequestBook::new();
    assert!(book.is_empty());
    assert_eq!(book.retired_through(), -1);
    assert_eq!(book.get(0, "fp"), Ok(None));
    assert_eq!(
        book.get(-1, "fp").unwrap_err().code,
        PendingInputErrorCode::RetiredSubmitId
    );
    assert!(!book.resolve_ok(999, 1));
    assert!(!book.resolve_err(999, "no".into()));
}

// ======================= claude_question tests (6 tests) =======================

fn make_card(
    multi_select: bool,
    labels: &[&str],
    custom_option_index: Option<usize>,
) -> InteractivePrompt {
    InteractivePrompt {
        id: "p1".into(),
        agent: "claude".into(),
        kind: PromptKind::Question,
        title: "Question".into(),
        question: "Pick one".into(),
        body: None,
        options: labels
            .iter()
            .map(|l| InteractivePromptOption {
                action: None,
                label: (*l).to_string(),
                description: None,
                recommended: None,
            })
            .collect(),
        multi_select,
        text_format: None,
        optional: None,
        checks_with_text: None,
        drafts_saved: None,
        custom_option_index,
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
        own_text: None,
        screen_words: None,
        option_preview: None,
    }
}

#[test]
fn shows_held_question_requires_single_select_and_exact_option_order() {
    let q = HeldQuestion {
        text: "Pick one".into(),
        options: vec!["Yes".into(), "No".into()],
        descriptions: None,
        multiple: None,
    };
    assert!(shows_held_question(
        &make_card(false, &["Yes", "No"], None),
        &q
    ));
    assert!(!shows_held_question(
        &make_card(true, &["Yes", "No"], None),
        &q
    ));
    assert!(!shows_held_question(
        &make_card(false, &["No", "Yes"], None),
        &q
    ));
    assert!(!shows_held_question(&make_card(false, &["Yes"], None), &q));
}

#[test]
fn held_question_answer_resolves_valid_option_index_and_rejects_invalid_numbers() {
    let card = make_card(false, &["Allow", "Deny"], Some(2));
    let ans = |idx: usize| PromptAnswer {
        pane_id: "p".into(),
        prompt_id: "id".into(),
        option_index: Some(idx),
        ..PromptAnswer::default()
    };

    assert_eq!(held_question_answer(&card, &ans(0)), Some("Allow".into()));
    assert_eq!(held_question_answer(&card, &ans(1)), Some("Deny".into()));
    assert_eq!(held_question_answer(&card, &ans(2)), None);
    assert_eq!(held_question_answer(&card, &ans(99)), None);
}

#[test]
fn held_question_answer_handles_custom_text_and_preserves_untrimmed_content() {
    let card_with_custom = make_card(false, &["Allow"], Some(1));
    let card_no_custom = make_card(false, &["Allow"], None);

    let custom = |s: &str| PromptAnswer {
        pane_id: "p".into(),
        prompt_id: "id".into(),
        custom_text: Some(s.to_string()),
        ..PromptAnswer::default()
    };

    // Preserves leading/trailing spaces verbatim when non-blank
    assert_eq!(
        held_question_answer(&card_with_custom, &custom("  custom reply  ")),
        Some("  custom reply  ".into())
    );
    // Rejects JS whitespace-only custom text
    assert_eq!(
        held_question_answer(&card_with_custom, &custom(" \t\u{00A0}\n")),
        None
    );
    // U+0085 NEL is NOT JS whitespace, so it is accepted!
    assert_eq!(
        held_question_answer(&card_with_custom, &custom("\u{0085}")),
        Some("\u{0085}".into())
    );
    // Card without custom_option_index rejects custom text
    assert_eq!(
        held_question_answer(&card_no_custom, &custom("hello")),
        None
    );
}

#[test]
fn held_question_answer_rejects_navigation_draft_and_multi_select_fields() {
    let card = make_card(false, &["Allow"], Some(1));
    let base = PromptAnswer {
        pane_id: "p".into(),
        prompt_id: "id".into(),
        option_index: Some(0),
        ..PromptAnswer::default()
    };

    assert!(
        held_question_answer(
            &card,
            &PromptAnswer {
                step_back: Some(false),
                ..base.clone()
            }
        )
        .is_none()
    );
    assert!(
        held_question_answer(
            &card,
            &PromptAnswer {
                step_next: Some(false),
                ..base.clone()
            }
        )
        .is_none()
    );
    assert!(
        held_question_answer(
            &card,
            &PromptAnswer {
                step_index: Some(0),
                ..base.clone()
            }
        )
        .is_none()
    );
    assert!(
        held_question_answer(
            &card,
            &PromptAnswer {
                option_indices: Some(vec![]),
                ..base.clone()
            }
        )
        .is_none()
    );
    assert!(
        held_question_answer(
            &card,
            &PromptAnswer {
                draft: Some(PromptAnswerDraft {
                    option_indices: vec![],
                    custom_text: String::new(),
                }),
                ..base
            }
        )
        .is_none()
    );
}

#[test]
fn held_question_answer_rejects_both_or_neither_option_and_custom() {
    let card = make_card(false, &["Allow"], Some(1));
    let neither = PromptAnswer {
        pane_id: "p".into(),
        prompt_id: "id".into(),
        ..PromptAnswer::default()
    };
    assert!(held_question_answer(&card, &neither).is_none());

    let both = PromptAnswer {
        pane_id: "p".into(),
        prompt_id: "id".into(),
        option_index: Some(0),
        custom_text: Some("hi".into()),
        ..PromptAnswer::default()
    };
    assert!(held_question_answer(&card, &both).is_none());
}

#[test]
fn shows_held_question_handles_empty_options_list() {
    let empty_q = HeldQuestion {
        text: "Freeform?".into(),
        options: vec![],
        descriptions: None,
        multiple: None,
    };
    assert!(shows_held_question(
        &make_card(false, &[], Some(0)),
        &empty_q
    ));
    assert!(!shows_held_question(
        &make_card(true, &[], Some(0)),
        &empty_q
    ));
}
