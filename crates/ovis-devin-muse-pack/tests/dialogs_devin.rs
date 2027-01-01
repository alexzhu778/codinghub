//! Unit tests for `dialogs_devin` (`server/dialogs/devin.ts`).

use std::fs;
use std::path::Path;

use ovis_devin_muse_pack::{devin_dialog_readers, parse_devin_trust};
use ovis_dialogs_core::shared::{ListMode, PromptKind, ReaderContext, RereadMode};

fn read_fixture(name: &str) -> String {
    let path = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests")
        .join("fixtures")
        .join(name);
    fs::read_to_string(path).expect("read fixture")
}

#[test]
fn parses_recorded_devin_3000_12_43_trust_fixture() {
    let screen = read_fixture("devin-3000.12.43-trust.txt");
    let parsed = parse_devin_trust(&screen).expect("parsed trust prompt");
    assert_eq!(parsed.responder, "devin-trust");
    assert_eq!(parsed.prompt.kind, PromptKind::Approval);
    assert_eq!(parsed.prompt.title, "Folder access");
    assert_eq!(parsed.prompt.question, "Trust this folder?");
    assert_eq!(parsed.selected_index, 0);
    assert_eq!(parsed.menu_labels, vec!["Yes, trust", "No, exit"]);
    assert_eq!(parsed.prompt.options.len(), 2);
    assert_eq!(parsed.prompt.options[0].label, "Trust this folder");
    assert_eq!(parsed.prompt.options[1].label, "Cancel (exit)");
    assert!(
        parsed
            .prompt
            .body
            .as_deref()
            .unwrap_or("")
            .starts_with("~/scratch/devin\nFor security,")
    );
}

#[test]
fn rejects_devin_composer_screen_fixture() {
    let screen = read_fixture("devin-3000.12.43-composer.txt");
    assert!(parse_devin_trust(&screen).is_none());
}

#[test]
fn parses_two_line_wrapped_hint_and_ansi_escape_codes() {
    let screen = "\x1b[33m✱ Do you trust this folder?\x1b[0m\n  Only trust folders you know.\n\n  /home/user/proj\n\n  1 Yes, trust\n  \x1b[32m❯ 2 No, exit\x1b[0m\n\n  ↑↓ select · ↵ con\n  firm · esc cancel\n";
    let parsed = parse_devin_trust(screen).expect("wrapped hint");
    assert_eq!(parsed.selected_index, 1);
    assert_eq!(parsed.prompt.default_option_index, Some(1));
    assert_eq!(parsed.menu_labels, vec!["Yes, trust", "No, exit"]);
}

#[test]
fn parses_reversed_quit_and_trust_rows() {
    let screen = "Do you trust the authors?\nDetails here.\n\n/tmp/dir\n\n› 1 No, exit\n  2 Yes, trust\n\n↑↓ select · ↵ confirm · esc cancel\n";
    let parsed = parse_devin_trust(screen).expect("reversed rows");
    assert_eq!(parsed.selected_index, 0);
    assert_eq!(parsed.prompt.options[0].label, "Cancel (exit)");
    assert_eq!(parsed.prompt.options[1].label, "Trust this folder");
}

#[test]
fn rejects_prompt_when_zero_or_two_rows_marked_or_missing_note() {
    let unmarked = "Do you trust this?\nNote.\n\n/tmp/a\n\n1 Yes, trust\n2 No, exit\n\n↑↓ select · ↵ confirm · esc cancel\n";
    assert!(parse_devin_trust(unmarked).is_none());

    let double_marked = "Do you trust this?\nNote.\n\n/tmp/a\n\n❯ 1 Yes, trust\n❯ 2 No, exit\n\n↑↓ select · ↵ confirm · esc cancel\n";
    assert!(parse_devin_trust(double_marked).is_none());

    let no_note = "Do you trust this?\n\n/tmp/a\n\n❯ 1 Yes, trust\n  2 No, exit\n\n↑↓ select · ↵ confirm · esc cancel\n";
    assert!(parse_devin_trust(no_note).is_none());
}

#[test]
fn dialog_reader_registration_matches_devin_metadata() {
    let readers = devin_dialog_readers();
    assert_eq!(readers.len(), 1);
    let r = &readers[0];
    assert_eq!(r.id, "devin-trust");
    assert_eq!(r.agents, vec!["devin"]);
    assert_eq!(r.priority, 10);
    assert_eq!(r.reread, RereadMode::BeforeCommit);
    assert_eq!(r.list, ListMode::None);
    let screen = read_fixture("devin-3000.12.43-trust.txt");
    let ctx = ReaderContext::default();
    assert!(r.parse(&screen, &ctx).is_some());
}
