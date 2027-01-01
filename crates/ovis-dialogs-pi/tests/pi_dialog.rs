use ovis_dialogs_pi::core_compat::shared::{PromptKind, RereadMode};
use ovis_dialogs_pi::pi::{parse_pi_dialog, parse_pi_model, parse_pi_thinking, readers};
use ovis_dialogs_pi::pi_ask_user;

#[test]
fn pi_dialog_parses_menu_wrapped_options_and_countdown_id_stability() {
    let screen_9s = [
        "────────────────────────",
        " Init-deep (9s)",
        "",
        " → Use fast mode",
        " with extra wrapped detail",
        "   Use thorough mode",
        "",
        " ↑↓ navigate  enter select  escape/ctrl+c cancel",
    ]
    .join("\n");
    let screen_10s = screen_9s.replace("(9s)", "(10s)");

    let p9 = parse_pi_dialog(&screen_9s, false).expect("parsed 9s menu");
    let p10 = parse_pi_dialog(&screen_10s, false).expect("parsed 10s menu");
    assert_eq!(p9.responder, "pi-question");
    assert_eq!(p9.prompt.kind, PromptKind::Question);
    assert_eq!(p9.prompt.id, p10.prompt.id, "countdown must not change id");
    assert_eq!(p9.prompt.options.len(), 2);
    assert_eq!(
        p9.prompt.options[0].label,
        "Use fast mode with extra wrapped detail"
    );
    assert_eq!(p9.prompt.options[1].label, "Use thorough mode");
    assert_eq!(p9.selected_index, 0);
}

#[test]
fn pi_dialog_moved_flag_and_two_column_palette_rejection() {
    let moved_screen = [
        "────────────────────────",
        " Pick one",
        "",
        "   Alpha",
        " → Beta",
        "",
        " ↑↓ navigate  enter select  esc/ctrl+c cancel",
    ]
    .join("\n");
    assert!(parse_pi_dialog(&moved_screen, false).is_none());
    let moved = parse_pi_dialog(&moved_screen, true).expect("parsed moved menu");
    assert_eq!(moved.selected_index, 1);

    let two_col = [
        "────────────────────────",
        " Commands",
        "",
        " → /help   Show help",
        "   /quit   Exit",
        "",
        " ↑↓ navigate  enter select  escape/ctrl+c cancel",
    ]
    .join("\n");
    assert!(parse_pi_dialog(&two_col, false).is_none());
}

#[test]
fn pi_dialog_confirm_and_input_modes() {
    let confirm = [
        "────────────────────────",
        " Delete branch?",
        " This cannot be undone. (5s)",
        "",
        " → Yes",
        "   No",
        "",
        " ↑↓ navigate  enter select  escape/ctrl+c cancel",
    ]
    .join("\n");
    let p = parse_pi_dialog(&confirm, false).expect("parsed confirm");
    assert_eq!(p.responder, "pi-confirm");
    assert_eq!(p.prompt.kind, PromptKind::Approval);
    assert_eq!(p.prompt.title, "Delete branch?");
    assert_eq!(p.prompt.question, "This cannot be undone. (5s)");

    let input = [
        "────────────────────────",
        " Enter branch name",
        " Lowercase only",
        "",
        " > feature-1",
        "",
        " enter submit  escape/ctrl+c cancel",
    ]
    .join("\n");
    let pi = parse_pi_dialog(&input, false).expect("parsed input");
    assert_eq!(pi.responder, "pi-input");
    assert_eq!(pi.prompt.question, "Enter branch name");
    assert_eq!(pi.prompt.title, "Lowercase only");
    assert_eq!(pi.prompt.custom_option_index, Some(0));
    assert_eq!(pi.custom_menu_index, Some(0));
}

#[test]
fn pi_dialog_permission_fixture_and_omo_patterns_stripping() {
    let fixture = include_str!(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/tests/fixtures/pi-permission-1.4.0.txt"
    ));
    let parsed = parse_pi_dialog(fixture, false).expect("parsed permission fixture");
    assert_eq!(parsed.responder, "pi-question");
    assert_eq!(parsed.prompt.question, "Permission required: bash");
    assert!(parsed.approval_command.is_some());
    assert!(parsed.prompt.body.is_some());

    let omo_perm = [
        "────────────────────────",
        " Permission required: bash",
        "",
        " Description: run tests",
        " Command: $ cargo test",
        " --workspace",
        "",
        " Patterns:",
        " - cargo test*",
        "",
        " → Allow once",
        "   Allow always",
        "   Deny",
        "",
        " ↑↓ navigate  enter select  esc/ctrl+c cancel",
    ]
    .join("\n");
    let omo = parse_pi_dialog(&omo_perm, false).expect("parsed omo permission");
    assert_eq!(
        omo.approval_command,
        Some(Some("cargo test\n --workspace".to_string()))
    );
    assert_eq!(omo.prompt.body.as_deref(), Some("cargo test\n --workspace"));
}

#[test]
fn pi_model_selector_parses_current_and_default_marker() {
    let screen = [
        "────────────────────────",
        " >",
        " → ✓ claude-sonnet-4 [anthropic] · default",
        "   gpt-5 [openai]",
        "",
        " Enter to select · Ctrl+S to set as default · Escape/Ctrl+C to cancel",
    ]
    .join("\n");
    let parsed = parse_pi_model(&screen).expect("parsed pi model");
    assert_eq!(parsed.responder, "pi-model");
    assert_eq!(
        parsed.prompt.question,
        "Select model (currently claude-sonnet-4 [anthropic])"
    );
    assert_eq!(parsed.selected_index, 0);
    assert_eq!(parsed.prompt.options.len(), 2);
}

#[test]
fn pi_thinking_level_selector_and_readers_metadata() {
    let screen = [
        "────────────────────────",
        " Thinking Level",
        " >",
        "  ✓ low     Fast responses",
        "→   high    Deep reasoning · default",
        "    xhigh   Maximum effort",
        "",
        " Enter to select · Ctrl+S to set as default · Escape/Ctrl+C to cancel",
    ]
    .join("\n");
    let parsed = parse_pi_thinking(&screen).expect("parsed pi thinking");
    assert_eq!(parsed.responder, "pi-thinking");
    assert_eq!(
        parsed.prompt.question,
        "Select thinking level (currently low)"
    );
    assert_eq!(parsed.selected_index, 1);
    assert_eq!(parsed.prompt.options[0].label, "low");
    assert_eq!(
        parsed.prompt.options[0].description.as_deref(),
        Some("Fast responses")
    );
    assert_eq!(parsed.prompt.options[1].label, "high");

    // Duplicate level must fail closed
    let dup = screen.replace("xhigh", "low");
    assert!(parse_pi_thinking(&dup).is_none());

    // Reader registry metadata sanity
    let pi_readers = readers();
    assert_eq!(pi_readers.len(), 5);
    assert_eq!(pi_readers[0].id, "pi-thinking");
    assert_eq!(pi_readers[0].reread, RereadMode::BeforeCommit);
    let ask_user_readers = pi_ask_user::readers();
    assert_eq!(ask_user_readers.len(), 1);
    assert_eq!(ask_user_readers[0].id, "pi-ask-user");
    assert!((ask_user_readers[0].parse_fn)(&screen, &Default::default()).is_none());
}
