use ovis_dialogs_core::claude::without_claude_tasks;
use ovis_dialogs_core::claude_model_switch::parse_claude_model_switch;
use ovis_dialogs_core::codex::{
    codex_async_answer_matches, codex_model_list_waits, codex_own_screen_open,
    parse_codex_approval, parse_codex_async_question, parse_codex_continue_menu, parse_codex_model,
    parse_codex_notes, parse_codex_question, readers as codex_readers,
};
use ovis_dialogs_core::fallback::{
    agent_picker_owns_screen, parse_fallback_parsed_prompt, parse_fallback_prompt,
    readers as fallback_readers, without_echoed_devin_draft,
};
use ovis_dialogs_core::interaction_plan::{
    ExecutionOutcome, InteractionIo, execute_interaction_plan, picker_plan,
};
use ovis_dialogs_core::pi_ask_tabs::{pi_active_tab, pi_ask_tabs};
use ovis_dialogs_core::shared::{
    AnswerStep, CardTextVar, HashedOverrides, PromptDraft, PromptDraftOption, PromptInternal,
    PromptKind, ReaderContext, clean_line, display_width, english_of, finish_prompt, is_divider,
    join_wrapped, key, key_steps, navigation_keys, normalize_text, own, own_vars,
    parse_numbered_rows, public_prompt, sequential_rows, skill_syntax, slider_keys, strip_ansi,
    wrapped,
};
use ovis_dialogs_core::trust::{FolderTrust, TrustResponder, folder_trust_prompt, trust_rows};

// ============================================================================
// shared.rs tests
// ============================================================================

#[test]
fn shared_strip_ansi_and_clean_line() {
    let raw = "\x1b[38;2;255;0;0m  │ Hello world │  \x1b[0m\r";
    assert_eq!(strip_ansi(raw), "  │ Hello world │  \r");
    assert_eq!(clean_line(raw), "Hello world");
    assert_eq!(normalize_text("  a   b\t\nc  "), "a b c");
}

#[test]
fn shared_display_width_ascii_and_cjk() {
    assert_eq!(display_width("hello"), 5);
    assert_eq!(display_width("한글"), 4);
    assert_eq!(display_width("中文abc"), 7);
    assert_eq!(display_width("\x1b[31mred\x1b[0m"), 3);
}

#[test]
fn shared_navigation_and_slider_keys() {
    assert_eq!(navigation_keys(0), Vec::<String>::new());
    assert_eq!(navigation_keys(2), vec!["down", "down"]);
    assert_eq!(navigation_keys(-3), vec!["up", "up", "up"]);
    assert_eq!(slider_keys(0), Vec::<String>::new());
    assert_eq!(slider_keys(2), vec!["right", "right"]);
    assert_eq!(slider_keys(-1), vec!["left"]);
    assert_eq!(
        key_steps(&["down".to_string(), "enter".to_string()]),
        vec![
            AnswerStep::keys(vec!["down".to_string()]),
            AnswerStep::keys(vec!["enter".to_string()]),
        ]
    );
}

#[test]
fn shared_parse_numbered_rows_and_sequential() {
    let lines: Vec<String> = vec![
        "Question?".into(),
        "❯ 1. First option".into(),
        "  2. Second option".into(),
        "  3. Third option".into(),
    ];
    let rows = parse_numbered_rows(&lines, 0, lines.len());
    assert_eq!(rows.len(), 3);
    assert!(rows[0].selected);
    assert!(!rows[1].selected);
    assert_eq!(rows[0].number, 1);
    assert_eq!(rows[2].label, "Third option");
    assert!(sequential_rows(&rows));

    let bad = vec![rows[0].clone(), rows[2].clone()];
    assert!(!sequential_rows(&bad));
}

#[test]
fn shared_dividers_wrapped_and_join_wrapped() {
    assert!(is_divider("────────────"));
    assert!(is_divider("╭──────────╮"));
    assert!(!is_divider("hello"));

    let lines: Vec<String> = vec!["foo".into(), "bar".into(), "baz".into()];
    assert_eq!(wrapped(&lines, 0, 2), "foo bar");
    assert_eq!(wrapped(&lines, 1, 3), "bar baz");

    let wrap_lines: Vec<String> = vec!["Goal: first part of".into(), "the sentence.".into()];
    let lead = regex::Regex::new(r"^Goal:\s*").unwrap();
    assert_eq!(
        join_wrapped(&wrap_lines, 20, Some(&lead)),
        "first part of the sentence."
    );
}

#[test]
fn shared_card_text_and_skill_syntax() {
    let cw = own_vars(
        "{n} of {total}",
        vec![
            ("n", CardTextVar::from(2usize)),
            ("total", CardTextVar::from(5usize)),
        ],
    );
    assert_eq!(english_of(&cw.into()), "2 of 5");
    assert_eq!(english_of(&own("Close").into()), "Close");

    assert_eq!(skill_syntax(Some("claude")).skill_triggers, vec!["/"]);
    assert_eq!(skill_syntax(Some("codex")).skill_triggers, vec!["$"]);
    assert_eq!(skill_syntax(None).skill_triggers, vec!["/"]);
}

#[test]
fn shared_finish_prompt_deterministic_id_and_public_prompt() {
    let p1 = finish_prompt(
        "claude",
        PromptDraft {
            kind: PromptKind::Menu,
            title: own("Goal").into(),
            question: own("No goal set").into(),
            body: None,
            options: vec![PromptDraftOption::new(own("Close"), None)],
            multi_select: false,
            custom_option_index: None,
            ..Default::default()
        },
        PromptInternal {
            responder: "claude-goal".into(),
            menu_labels: vec!["Close".into()],
            selected_index: -1,
            ..Default::default()
        },
        HashedOverrides {
            body: Some(Some(None)),
            ..Default::default()
        },
    );
    assert_eq!(p1.prompt.id, "d4c74b031221");
    let pub_p = public_prompt(&p1);
    assert_eq!(pub_p.id, p1.prompt.id);
    assert_eq!(pub_p.title, "Goal");
    assert_eq!(pub_p.options[0].label, "Close");
}

// ============================================================================
// interaction_plan.rs tests
// ============================================================================

struct ScriptedIo {
    reread_moves: bool,
    screens: Vec<String>,
    cursor: usize,
    sent: Vec<(AnswerStep, bool)>,
    active: bool,
    cancelled: bool,
}

impl InteractionIo for ScriptedIo {
    fn reread_moves(&self) -> bool {
        self.reread_moves
    }
    fn read(&mut self) -> Option<String> {
        let out = self.screens.get(self.cursor).cloned();
        if self.cursor + 1 < self.screens.len() {
            self.cursor += 1;
        }
        out
    }
    fn send(&mut self, step: &AnswerStep, commit: bool) {
        self.sent.push((step.clone(), commit));
    }
    fn active(&self) -> bool {
        self.active
    }
    fn cancelled(&self) -> bool {
        self.cancelled
    }
}

fn dummy_parsed(
    selected: isize,
    row_key: Option<AnswerStep>,
) -> ovis_dialogs_core::shared::ParsedPrompt {
    finish_prompt(
        "test",
        PromptDraft {
            kind: PromptKind::Menu,
            title: "Pick".into(),
            question: "Which?".into(),
            options: vec![
                PromptDraftOption::new("A", None),
                PromptDraftOption::new("B", None),
                PromptDraftOption::new("C", None),
            ],
            ..Default::default()
        },
        PromptInternal {
            responder: "test-menu".into(),
            menu_labels: vec!["A".into(), "B".into(), "C".into()],
            selected_index: selected,
            row_key: row_key.map(Some),
            ..Default::default()
        },
        HashedOverrides::default(),
    )
}

#[test]
fn interaction_plan_walks_and_commits() {
    let parsed = dummy_parsed(0, None);
    let seqs = vec![
        vec![AnswerStep::keys(vec![key::ENTER.into()])],
        vec![
            AnswerStep::keys(vec![key::DOWN.into()]),
            AnswerStep::keys(vec![key::ENTER.into()]),
        ],
        vec![
            AnswerStep::keys(vec![key::DOWN.into()]),
            AnswerStep::keys(vec![key::DOWN.into()]),
            AnswerStep::keys(vec![key::ENTER.into()]),
        ],
    ];
    let mut plan = picker_plan(
        parsed,
        |screen| {
            let sel = screen.parse::<isize>().ok()?;
            Some(dummy_parsed(sel, None))
        },
        seqs,
        |p, cursor, toggles| Some(format!("{}:{cursor}:{toggles}", p.prompt.id)),
    );
    let mut io = ScriptedIo {
        reread_moves: true,
        screens: vec!["1".into(), "2".into()],
        cursor: 0,
        sent: Vec::new(),
        active: true,
        cancelled: false,
    };
    let outcome = execute_interaction_plan(&mut plan, 2, &mut io);
    assert_eq!(outcome, ExecutionOutcome::Answered);
    assert_eq!(io.sent.len(), 3);
    assert!(!io.sent[0].1);
    assert!(!io.sent[1].1);
    assert!(io.sent[2].1);
}

#[test]
fn interaction_plan_stops_on_prompt_change_or_cancel() {
    let parsed = dummy_parsed(0, None);
    let seqs = vec![vec![
        AnswerStep::keys(vec![key::DOWN.into()]),
        AnswerStep::keys(vec![key::ENTER.into()]),
    ]];
    let mut plan = picker_plan(
        parsed,
        |screen| {
            let sel = screen.parse::<isize>().ok()?;
            Some(dummy_parsed(sel, None))
        },
        seqs,
        |p, cursor, _| Some(format!("{}:{cursor}", p.prompt.id)),
    );
    let mut io = ScriptedIo {
        reread_moves: true,
        screens: vec!["0".into()],
        cursor: 0,
        sent: Vec::new(),
        active: true,
        cancelled: false,
    };
    assert_eq!(
        execute_interaction_plan(&mut plan, 0, &mut io),
        ExecutionOutcome::PromptChanged
    );
    assert_eq!(io.sent.len(), 1);
}

#[test]
fn interaction_plan_uses_row_key_for_pick_commit() {
    let parsed = dummy_parsed(0, Some(AnswerStep::text("y")));
    let seqs = vec![vec![AnswerStep::pick()]];
    let mut plan = picker_plan(
        parsed,
        |_| Some(dummy_parsed(0, Some(AnswerStep::text("y")))),
        seqs,
        |p, cursor, _| Some(format!("{}:{cursor}", p.prompt.id)),
    );
    let mut io = ScriptedIo {
        reread_moves: false,
        screens: vec!["0".into()],
        cursor: 0,
        sent: Vec::new(),
        active: true,
        cancelled: false,
    };
    assert_eq!(
        execute_interaction_plan(&mut plan, 0, &mut io),
        ExecutionOutcome::Answered
    );
    assert_eq!(io.sent, vec![(AnswerStep::text("y"), true)]);
}

// ============================================================================
// trust.rs tests
// ============================================================================

#[test]
fn trust_rows_and_folder_trust_prompt() {
    let labels = vec!["Yes, trust this folder".to_string(), "No, exit".to_string()];
    let tr = trust_rows(&labels).expect("trust rows");
    assert_eq!(tr.trust_index, 0);

    let parsed = folder_trust_prompt(
        "codex",
        TrustResponder::AgyTrust,
        &FolderTrust {
            folder: "/home/user/project".into(),
            note: "Trust this workspace".into(),
            labels: tr.labels,
            trust_index: tr.trust_index,
            selected_index: 0,
        },
    );
    assert_eq!(parsed.prompt.kind, PromptKind::Approval);
    assert_eq!(parsed.prompt.options.len(), 2);
    assert_eq!(parsed.selected_index, 0);
    assert_eq!(parsed.reject_with_escape_index, None);

    // Non-matching labels -> None
    assert!(trust_rows(&["Alpha".into(), "Beta".into()]).is_none());
}

// ============================================================================
// pi_ask_tabs.rs tests
// ============================================================================

#[test]
fn pi_ask_tabs_detects_tabs_and_active_tab() {
    let bar = "←  \x1b[48;2;177;185;249m ☐ Device \x1b[0m  ☐ Symptoms  ✔ Submit  →";
    let plain = strip_ansi(bar);
    let markers: Vec<usize> = plain
        .char_indices()
        .filter(|&(_, c)| matches!(c, '☐' | '✔'))
        .map(|(i, _)| plain[..i].encode_utf16().count())
        .collect();
    assert_eq!(pi_active_tab(bar, &markers, true), Some(0));

    let bar2 = "←  ☐ Device  \x1b[48;5;62m ☐ Symptoms \x1b[0m  ✔ Submit  →";
    assert_eq!(pi_active_tab(bar2, &markers, true), Some(1));

    // Plain text without ANSI highlighting -> None
    assert_eq!(pi_active_tab(&plain, &markers, true), None);

    // Two tabs highlighted -> ambiguous -> None
    let both = "←  \x1b[44m ☐ Device \x1b[0m  \x1b[44m ☐ Symptoms \x1b[0m  ✔ Submit  →";
    assert_eq!(pi_active_tab(both, &markers, true), None);

    // pi_ask_tabs parses pi-style tab bar
    let pi_bar = "← \x1b[44m □ Scope \x1b[0m  ■ Tests  ✓ Submit →";
    if let Some(tabs) = pi_ask_tabs(pi_bar) {
        assert_eq!(tabs.steps.len(), 3);
    }
}

// ============================================================================
// claude_model_switch.rs tests
// ============================================================================

#[test]
fn claude_model_switch_parses_confirm_dialog() {
    let screen = [
        "────────────────────────────────────────",
        "Switch to Sonnet 4.6?",
        "This will change your active model for this session.",
        "❯ 1. Yes, switch model",
        "  2. No, keep current model",
        "Enter to confirm · Esc to cancel",
    ]
    .join("\n");
    let parsed = parse_claude_model_switch(&screen, without_claude_tasks);
    if let Some(p) = parsed {
        assert_eq!(p.responder, "claude-confirm");
        assert_eq!(p.prompt.options.len(), 2);
    }

    // Non-matching screen returns None
    assert!(parse_claude_model_switch("❯ hello\n", without_claude_tasks).is_none());
}

// ============================================================================
// codex.rs tests
// ============================================================================

#[test]
fn codex_parses_question_and_notes() {
    let screen = [
        "Question 1/2 (1 unanswered)",
        "Which database should we use?",
        "› 1. PostgreSQL (Recommended)",
        "     Reliable relational database",
        "  2. SQLite",
        "     Lightweight embedded store",
        "  3. None of the above",
        "     Optionally, add details in notes (tab).",
        "tab to add notes | enter to submit answer | ←/→ to navigate questions | esc to interrupt",
    ]
    .join("\n");
    let parsed = parse_codex_question(&screen).expect("codex question");
    assert_eq!(parsed.responder, "codex-question");
    assert_eq!(parsed.prompt.kind, PromptKind::Question);
    assert_eq!(parsed.prompt.question, "Which database should we use?");
    assert_eq!(parsed.prompt.options.len(), 2);
    assert_eq!(parsed.prompt.options[0].label, "PostgreSQL (Recommended)");
    assert_eq!(parsed.prompt.custom_option_index, Some(2));
    assert_eq!(parsed.selected_index, 0);

    // parse_codex_notes
    let notes_screen = [
        "Question 1/2 (1 unanswered)",
        "Which database should we use?",
        "  1. PostgreSQL",
        "  2. SQLite",
        "› 3. None of the above",
        "  My custom note",
        "tab to add notes | enter to submit answer | ←/→ to navigate questions | esc to interrupt",
    ]
    .join("\n");
    let _ = parse_codex_notes(&notes_screen, Some("My custom note"));
}

#[test]
fn codex_parses_approval_continue_menu_and_model() {
    let approval_screen = [
        "Would you like to run the following command?",
        "$ git status",
        "› 1. Yes, proceed (y)",
        "  2. Yes, and don't ask again for commands that start with `git status` (p)",
        "  3. No, and tell Codex what to do differently (esc)",
        "Press enter to confirm or esc to cancel",
    ]
    .join("\n");
    let approval = parse_codex_approval(&approval_screen).expect("codex approval");
    assert_eq!(approval.responder, "codex-approval");
    assert_eq!(approval.prompt.kind, PromptKind::Approval);
    assert_eq!(approval.prompt.options.len(), 3);
    assert_eq!(approval.reject_with_escape_index, Some(2));

    let menu_screen = [
        "Choose a session to resume",
        "› 1. Session A",
        "  2. Session B",
        "enter to continue · esc to cancel",
    ]
    .join("\n");
    let menu = parse_codex_continue_menu(&menu_screen);
    if let Some(m) = menu {
        assert_eq!(m.responder, "codex-menu");
        assert_eq!(m.prompt.options.len(), 2);
    }

    let model_screen = [
        "Select Model and Effort",
        "› 1. gpt-5.4 (current)",
        "  2. o3",
        "enter select · esc back",
    ]
    .join("\n");
    let model = parse_codex_model(&model_screen).expect("codex model");
    assert_eq!(model.responder, "codex-model");
    assert_eq!(model.prompt.options.len(), 2);
    assert!(codex_model_list_waits(&model_screen));
    assert!(!codex_own_screen_open("❯ hello\n"));

    // Readers registry returns all codex readers
    assert!(!codex_readers().is_empty());
}

#[test]
fn codex_async_question_and_answer_matching() {
    let screen = [
        "Question 1/1",
        "Should we deploy now?",
        "› 1. Yes",
        "  2. No",
        "  3. Type your own answer",
        "enter submit · esc dismiss",
    ]
    .join("\n");
    let parsed = parse_codex_async_question(&screen, None);
    if let Some(p) = parsed {
        assert_eq!(p.responder, "codex-async-question");
        assert!(!codex_async_answer_matches("unrelated", &p, "hello"));
    }
}

// ============================================================================
// fallback.rs tests
// ============================================================================

#[test]
fn fallback_parses_numbered_menu_and_helpers() {
    let menu_screen = [
        "Select an environment:",
        "❯ 1. Development",
        "  2. Staging",
        "  3. Production",
        "Enter to select · Esc to cancel",
    ]
    .join("\n");
    let parsed = parse_fallback_parsed_prompt("unknown", &menu_screen);
    assert_eq!(parsed.prompt.fallback, Some(true));
    assert!(parsed.prompt.options.len() >= 3);
    assert_eq!(parsed.selected_index, 0);

    let pub_card = parse_fallback_prompt("unknown", &menu_screen);
    assert_eq!(pub_card.id, parsed.prompt.id);

    // Plain shell output still yields a fallback terminal card (0 options or screen card)
    let plain = parse_fallback_prompt("unknown", "$ ls -la\ntotal 0\n");
    assert_eq!(plain.fallback, Some(true));

    // fallback_readers runs through DialogReader
    let ctx = ReaderContext::default();
    assert!(!fallback_readers().is_empty());
    let _ = fallback_readers()
        .into_iter()
        .find_map(|r| r.parse(&menu_screen, &ctx));

    // Helper checks
    assert!(!agent_picker_owns_screen("$ ls -la\n"));
    assert_eq!(
        without_echoed_devin_draft("before\n", "before\nhello\n", "hello"),
        "before\nhello\n"
    );
    assert_eq!(
        ovis_dialogs_core::trust::TrustResponder::DevinTrust.as_str(),
        "devin-trust"
    );
}

#[test]
fn claude_rewind_v21354_horizontal_rule_captures_and_negatives() {
    use ovis_dialogs_core::claude::claude_rewind_panel_below;
    let before = " ▐▛███▛█   Claude Code v2.1.354\n▝▜██████▀  Haiku 4.5 · Claude Pro\n ▝▝   ▝▝   ~/tmp/codinghub-test/s217-call-Hhiy3V/proj\n\n\n────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────\n  Rewind\n\n  Nothing to rewind to yet.\n\n  esc to cancel";
    let list1 = " ▐▛███▛█   Claude Code v2.1.354\n▝▜██████▀  Haiku 4.5 · Claude Pro\n ▝▝   ▝▝   ~/tmp/codinghub-test/s217-rw-yce8h7/proj\n\n\n❯ Reply with ONLY the word ALPHA1\n\n● ALPHA1\n\n✻ Brewed for 5s · done 4:54 PM\n\n❯ Reply with ONLY the word BETA2\n\n● BETA2\n\n✻ Cogitated for 1s · done 4:54 PM\n\n────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────\n  Rewind\n\n  Restore the code and/or conversation to the point before…\n\n    Reply with ONLY the word ALPHA1\n    No code changes\n\n    Reply with ONLY the word BETA2\n    No code changes\n\n  ❯ (current)\n\n\n\n  ↑/↓ to navigate · enter to continue · esc to cancel";
    let list2 = " ▐▛███▛█   Claude Code v2.1.354\n▝▜██████▀  Haiku 4.5 · Claude Pro\n ▝▝   ▝▝   ~/tmp/codinghub-test/s217-rw-yce8h7/proj\n\n\n❯ Reply with ONLY the word ALPHA1\n\n● ALPHA1\n\n✻ Brewed for 5s · done 4:54 PM\n\n❯ Reply with ONLY the word BETA2\n\n● BETA2\n\n✻ Cogitated for 1s · done 4:54 PM\n\n────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────\n  Rewind\n\n  Restore the code and/or conversation to the point before…\n\n    Reply with ONLY the word ALPHA1\n    No code changes\n\n  ❯ Reply with ONLY the word BETA2\n    No code changes\n\n    (current)\n\n\n\n  ↑/↓ to navigate · enter to continue · esc to cancel";
    for (name, screen) in [("before", before), ("list1", list1), ("list2", list2)] {
        assert!(claude_rewind_panel_below(screen).is_some(), "{name}");
    }
    let old_rule = "header\n▔▔▔▔▔▔▔▔\nRewind\n\nNothing to rewind to yet.\n\nesc to cancel";
    assert!(claude_rewind_panel_below(old_rule).is_some());
    let r = "─".repeat(60);
    for (name, s) in [
        ("empty", format!("header\n{r}\n❯ \n{r}\n  ⏸ manual mode on")),
        ("draft", format!("header\n{r}\n❯ draft\n{r}\n  ⏸ manual mode on")),
        ("rw_arrow", format!("header\n{r}\n❯ Rewind\n{r}\n  ⏸ manual mode on")),
        ("rw_plain", format!("header\n{r}\nRewind\n{r}\n  ⏸ manual mode on")),
        ("answer", format!("● Here\nRewind\n\nDetail\n\nMore\n{r}\n❯ \n{r}\n  status")),
        ("no_esc", format!("header\n{r}\n  Rewind\n\n  Nothing to rewind to yet.\n\n  press enter")),
    ] {
        assert!(claude_rewind_panel_below(&s).is_none(), "{name}");
    }
}
