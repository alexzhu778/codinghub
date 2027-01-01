use std::collections::HashSet;

use ovis_dialogs_registry_records::agy::{
    AgyCardPending, agy_approval_left_to_terminal, agy_approval_waits, agy_card_pending,
    agy_custom_editor_matches, agy_same_question, agy_write_in_waits, parse_agy_approval,
    parse_agy_question, parse_agy_trust,
};
use ovis_dialogs_registry_records::core_compat::shared::PromptKind;
use ovis_dialogs_registry_records::live::parse_prompt;

#[test]
fn agy_parses_single_question_fixture_1_5_19() {
    let screen = include_str!(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/tests/fixtures/agy-1.5.19-ask.txt"
    ));
    let prompt = parse_agy_question(screen).expect("should parse agy 1.5.19 ask");
    assert_eq!(prompt.responder, "agy-question");
    assert_eq!(prompt.prompt.kind, PromptKind::Question);
    assert_eq!(prompt.prompt.question, "Where would you like to deploy?");
    assert!(!prompt.prompt.multi_select);
    assert_eq!(prompt.prompt.custom_option_index, Some(2));
    assert_eq!(prompt.prompt.options.len(), 2);
    assert_eq!(prompt.prompt.options[0].label, "(Recommended) Staging");
    assert_eq!(prompt.prompt.options[1].label, "Production");
    assert_eq!(prompt.selected_index, 0);
    assert_eq!(agy_card_pending(screen), Some(AgyCardPending::Ask));
}

#[test]
fn agy_parses_multi_select_question_and_same_question_identity() {
    let screen = include_str!(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/tests/fixtures/agy-1.5.6-ask-multi.txt"
    ));
    let prompt = parse_agy_question(screen).expect("should parse multi-select ask");
    assert!(prompt.prompt.multi_select);
    assert_eq!(prompt.prompt.checks_with_text, Some(true));
    assert!(prompt.multi_steps.is_some());
    assert!(agy_same_question(Some(&prompt), &prompt));
    assert!(!agy_same_question(None, &prompt));

    let single_screen = include_str!(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/tests/fixtures/agy-1.5.19-ask.txt"
    ));
    let single = parse_agy_question(single_screen).expect("single ask");
    assert!(!agy_same_question(Some(&single), &prompt));
}

#[test]
fn agy_write_in_empty_and_long_editor_matching() {
    let base_screen = include_str!(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/tests/fixtures/agy-1.5.19-ask.txt"
    ));
    let expected = parse_agy_question(base_screen).expect("base ask");
    let empty_writein = include_str!(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/tests/fixtures/agy-1.5.19-writein-empty.txt"
    ));
    let long_writein = include_str!(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/tests/fixtures/agy-1.5.19-writein-long.txt"
    ));

    assert!(agy_write_in_waits(empty_writein));
    assert!(agy_write_in_waits(long_writein));
    assert!(parse_agy_question(empty_writein).is_none());

    let empty_checked = HashSet::new();
    assert!(agy_custom_editor_matches(
        empty_writein,
        &expected,
        &empty_checked,
        "",
        false
    ));
    assert!(!agy_custom_editor_matches(
        empty_writein,
        &expected,
        &empty_checked,
        "non-empty",
        false
    ));
}

#[test]
fn agy_parses_edit_file_approval_and_strips_shift_tab_tip() {
    let screen = include_str!(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/tests/fixtures/agy-1.5.19-edit-file.txt"
    ));
    assert!(agy_approval_waits(screen));
    assert!(!agy_approval_left_to_terminal(screen));
    let prompt = parse_agy_approval(screen).expect("should parse edit file approval");
    assert_eq!(prompt.responder, "agy-approval");
    assert_eq!(prompt.prompt.title, "Pending edit");
    assert_eq!(prompt.prompt.question, "Accept this file edit?");
    let body = prompt.prompt.body.as_deref().expect("body present");
    assert!(body.contains("/home/user/project/notes.txt"));
    assert!(!body.contains("shift+tab to auto-approve file edits"));
    assert_eq!(prompt.prompt.options.len(), 2);
}

#[test]
fn agy_parses_command_review_and_create_file_approvals() {
    let cmd_screen = include_str!(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/tests/fixtures/agy-1.5.19-command-review.txt"
    ));
    let cmd_prompt = parse_agy_approval(cmd_screen).expect("command review approval");
    assert_eq!(cmd_prompt.responder, "agy-approval");
    assert!(agy_approval_waits(cmd_screen));

    let create_screen = include_str!(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/tests/fixtures/agy-1.5.19-create-file.txt"
    ));
    let create_prompt = parse_agy_approval(create_screen).expect("create file approval");
    assert_eq!(create_prompt.prompt.title, "Create file");
    assert_eq!(
        create_prompt.prompt.question,
        "Allow creation of this file?"
    );
}

#[test]
fn agy_approval_left_to_terminal_when_hidden_lines_present() {
    let hidden_screen = "\
Command
────────────────────────────────────────

Requesting permission for:
   echo line1
⋯ (4 lines hidden)

Run this command?
> 1. Yes, run command
  2. No, cancel

  ↑/↓ Navigate · tab Amend · ctrl+g edit/expand command
esc to cancel                                                      Gemini 4 Neon · xhigh";
    assert!(agy_approval_waits(hidden_screen));
    assert!(agy_approval_left_to_terminal(hidden_screen));
    assert!(parse_agy_approval(hidden_screen).is_none());
}

#[test]
fn agy_parses_folder_trust_and_rejects_color_scheme_picker() {
    let trust_screen = include_str!(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/tests/fixtures/agy-1.5.20-trust.txt"
    ));
    let trust = parse_agy_trust(trust_screen).expect("should parse folder trust");
    assert_eq!(trust.responder, "agy-trust");
    assert_eq!(trust.prompt.kind, PromptKind::Approval);
    assert_eq!(trust.prompt.title, "Folder access");
    assert_eq!(trust.prompt.question, "Trust this folder?");
    assert_eq!(trust.selected_index, 0);
    assert!(
        trust
            .prompt
            .body
            .as_deref()
            .expect("body")
            .contains("/home/user/projects/new-app")
    );

    let color_scheme = include_str!(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/tests/fixtures/agy-1.5.20-color-scheme.txt"
    ));
    assert!(parse_agy_trust(color_scheme).is_none());
    assert!(parse_prompt("agy", color_scheme, None, false).is_none());
}

#[test]
fn agy_card_pending_detects_input_box_with_status_row() {
    let box_screen = "\
Some prior answer
────────────────────────────────────────
> 
────────────────────────────────────────
● 1 task running
? for shortcuts          Gemini 3.8 Flash · high";
    assert_eq!(agy_card_pending(box_screen), Some(AgyCardPending::Box));

    let stale_screen = format!("{box_screen}\nextra shell output");
    assert_eq!(agy_card_pending(&stale_screen), None);
}
