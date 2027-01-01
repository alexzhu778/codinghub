use ovis_claude_history_artifacts::claude_input::{
    CLAUDE_CLEAR_INPUT_KEYS, INPUT_BOX_SHOWN_CHARS, SUGGESTION_READ_MS, ScrollOffset,
    claude_box_rows, claude_clearable_draft, claude_grey_input, claude_held_is_grey,
    claude_input_box_content, claude_input_box_text, claude_input_draft, claude_input_empty,
    claude_restored_draft, claude_rewind_open, claude_send_anyway_box, folded_placeholder,
    history_end_shows_live, is_claude_held, parse_claude_suggestion, shown_input_box,
    viewport_shows_live,
};
use ovis_claude_history_artifacts::stubs::ClaudeInputPromptStub;

const RULE: &str = "────────────────────────";

fn box_screen(rows: &[&str]) -> String {
    format!("{RULE}\n{}\n{RULE}", rows.join("\n"))
}

#[test]
fn constants_match_ts_values() {
    assert_eq!(SUGGESTION_READ_MS, 1_500);
    assert_eq!(CLAUDE_CLEAR_INPUT_KEYS, ["ctrl+k", "ctrl+u"]);
    assert_eq!(INPUT_BOX_SHOWN_CHARS, 200);
}

#[test]
fn parse_claude_suggestion_handles_dim_cursor_tip_sgr_colors_and_ide_pill() {
    // Dim suggestion with inverse cursor on first char
    let ansi = box_screen(&["❯ \x1b[7mr\x1b[27m\x1b[2mun tests\x1b[22m"]);
    assert_eq!(parse_claude_suggestion(&ansi).as_deref(), Some("run tests"));

    // New-session tip is filtered out by parse_claude_suggestion, kept by claude_grey_input
    let tip = box_screen(&["❯ \x1b[2mTry \"how does main.rs work?\"\x1b[0m"]);
    assert_eq!(parse_claude_suggestion(&tip), None);
    assert_eq!(
        claude_grey_input(&tip).as_deref(),
        Some("Try \"how does main.rs work?\"")
    );

    // 24-bit color `38;2;r;g;b` must NOT trigger dim (the `2` is RGB mode, not dim!)
    let rgb_typed = box_screen(&["❯ \x1b[38;2;100;100;100mtyped text\x1b[0m"]);
    assert_eq!(parse_claude_suggestion(&rgb_typed), None);

    // Cursor over typed text (no dim after) -> None
    let cursor_only = box_screen(&["❯ \x1b[7ma\x1b[27m"]);
    assert_eq!(parse_claude_suggestion(&cursor_only), None);

    // IDE pill before dim suggestion is skipped
    let with_pill =
        box_screen(&["❯ \x1b[36m[⧉ 3 lines selected] \x1b[0m\x1b[2mrefactor this\x1b[0m"]);
    assert_eq!(
        parse_claude_suggestion(&with_pill).as_deref(),
        Some("refactor this")
    );

    // Multi-line input box -> None
    let multiline = box_screen(&["❯ \x1b[2mline1\x1b[0m", "\x1b[2mline2\x1b[0m"]);
    assert_eq!(parse_claude_suggestion(&multiline), None);
}

#[test]
fn claude_input_draft_and_empty_cover_all_box_states() {
    // No rule at all: draft=false, empty=false
    assert!(!claude_input_draft("plain output", None));
    assert!(!claude_input_empty("plain output", None));

    // Clipped box (only bottom rule): draft=true, empty=false
    let clipped = format!("❯ long draft\n{RULE}");
    assert!(claude_input_draft(&clipped, None));
    assert!(!claude_input_empty(&clipped, None));

    // Bash mode (`! ls`): not a `❯` input -> draft=true, empty=false
    let bash = box_screen(&["! ls -la"]);
    assert!(claude_input_draft(&bash, Some(&bash)));
    assert!(!claude_input_empty(&bash, Some(&bash)));

    // Empty box or only IDE pill -> draft=false, empty=true
    let empty = box_screen(&["❯ \u{00a0}"]);
    assert!(!claude_input_draft(&empty, None));
    assert!(claude_input_empty(&empty, None));
    let only_pill = box_screen(&["❯ [⧉ In src/lib.rs] "]);
    assert!(!claude_input_draft(&only_pill, None));
    assert!(claude_input_empty(&only_pill, None));

    // Unverified colors (None) with text -> draft=true
    let typed = box_screen(&["❯ hello"]);
    assert!(claude_input_draft(&typed, None));

    // Verified dim suggestion -> draft=false, empty=true
    let dim = box_screen(&["❯ \x1b[7mh\x1b[27m\x1b[2mello\x1b[0m"]);
    assert!(!claude_input_draft(&typed, Some(&dim)));
    assert!(claude_input_empty(&typed, Some(&dim)));

    // NO_COLOR tip (`Try "..."`) -> draft=false when colorless, draft=true when colored (non-dim)
    let tip_plain = box_screen(&["❯ Try \"explain this\""]);
    assert!(!claude_input_draft(&tip_plain, Some(&tip_plain)));
    let tip_colored = box_screen(&["❯ \x1b[32mTry \"explain this\"\x1b[0m"]);
    assert!(claude_input_draft(&tip_plain, Some(&tip_colored)));

    // Labeled rule (`──── my-session ─`) recognized as box boundary
    let labeled = format!("──── my-session ─\n❯ draft\n{RULE}");
    assert!(claude_input_draft(&labeled, Some(&labeled)));
}

#[test]
fn claude_clearable_draft_handles_single_row_pill_multiline_and_folded() {
    let live = box_screen(&["❯ fix the bug"]);
    assert_eq!(claude_clearable_draft(&live, None), None);
    assert_eq!(
        claude_clearable_draft(&live, Some(&live)).as_deref(),
        Some("fix the bug")
    );

    // IDE pill stripped
    let pill_live = box_screen(&["❯ [⧉ In main.rs] fix it"]);
    assert_eq!(
        claude_clearable_draft(&pill_live, Some(&pill_live)).as_deref(),
        Some("fix it")
    );

    // Multi-row draft -> None
    let multi = box_screen(&["❯ row one", "row two"]);
    assert_eq!(claude_clearable_draft(&multi, Some(&multi)), None);

    // Folded placeholder -> None
    let pasted = box_screen(&["❯ [Pasted text #1 +5 lines]"]);
    assert_eq!(claude_clearable_draft(&pasted, Some(&pasted)), None);

    // Grey suggestion is not a draft -> None
    let dim = box_screen(&["❯ \x1b[2msuggested\x1b[0m"]);
    let plain_dim = box_screen(&["❯ suggested"]);
    assert_eq!(claude_clearable_draft(&plain_dim, Some(&dim)), None);
}

#[test]
fn folded_placeholder_and_send_anyway_box_handle_wrapped_and_partial_placeholders() {
    assert!(folded_placeholder("[Pasted text #1 +12 lines]", true));
    assert!(folded_placeholder("[Pasted\ntext #1\n+1 line]", true));
    assert!(folded_placeholder("[Pasted text #2]", true));
    assert!(folded_placeholder("[Image #3]", true));
    assert!(folded_placeholder(
        "[...Truncated text #1 +40 lines...]",
        true
    ));

    // Partial placeholder: whole=false matches, whole=true does NOT
    assert!(folded_placeholder("[Image #1", false));
    assert!(!folded_placeholder("[Image #1", true));
    assert!(folded_placeholder("[Truncated text #1", false));
    assert!(!folded_placeholder("[Truncated text #1", true));

    // claude_send_anyway_box returns exact box text for folded placeholders so send_anyway can match char-for-char
    let folded_screen = box_screen(&["❯ [Image #1]"]);
    assert_eq!(
        claude_send_anyway_box(&folded_screen).as_deref(),
        Some("❯ [Image #1]")
    );
    let pasted_screen = box_screen(&["❯ [Pasted text #1 +11 lines]"]);
    assert_eq!(
        claude_send_anyway_box(&pasted_screen).as_deref(),
        Some("❯ [Pasted text #1 +11 lines]")
    );
    let partial_screen = box_screen(&["❯ [Image #1"]);
    assert_eq!(
        claude_send_anyway_box(&partial_screen).as_deref(),
        Some("❯ [Image #1")
    );
}

#[test]
fn claude_rewind_open_detects_panel_without_box_below() {
    let open = "header\n▔▔▔▔▔▔▔▔\nRewind\n\n1. Turn one\n\nEsc to cancel";
    assert!(claude_rewind_open(open));

    // Box drawn below rewind panel -> false
    let with_box = format!("{open}\n{RULE}\n❯ \n{RULE}");
    assert!(!claude_rewind_open(&with_box));

    // Fewer than 3 blocks -> false
    let short = "▔▔▔▔▔▔▔▔\nRewind\n\nOnly two blocks";
    assert!(!claude_rewind_open(short));

    // Different title -> false
    let other = "▔▔▔▔▔▔▔▔\nOther\n\nBlock 2\n\nBlock 3";
    assert!(!claude_rewind_open(other));
}

#[test]
fn claude_rewind_open_v21354_captures_and_negatives() {
    let before = r#" ▐▛███▛█   Claude Code v2.1.354
▝▜██████▀  Haiku 4.5 · Claude Pro
 ▝▝   ▝▝   ~/tmp/codinghub-test/s217-call-Hhiy3V/proj


────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────
  Rewind

  Nothing to rewind to yet.

  esc to cancel"#;
    let list1 = r#" ▐▛███▛█   Claude Code v2.1.354
▝▜██████▀  Haiku 4.5 · Claude Pro
 ▝▝   ▝▝   ~/tmp/codinghub-test/s217-rw-yce8h7/proj


❯ Reply with ONLY the word ALPHA1

● ALPHA1

✻ Brewed for 5s · done 4:54 PM

❯ Reply with ONLY the word BETA2

● BETA2

✻ Cogitated for 1s · done 4:54 PM

────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────
  Rewind

  Restore the code and/or conversation to the point before…

    Reply with ONLY the word ALPHA1
    No code changes

    Reply with ONLY the word BETA2
    No code changes

  ❯ (current)



  ↑/↓ to navigate · enter to continue · esc to cancel"#;
    let list2 = r#" ▐▛███▛█   Claude Code v2.1.354
▝▜██████▀  Haiku 4.5 · Claude Pro
 ▝▝   ▝▝   ~/tmp/codinghub-test/s217-rw-yce8h7/proj


❯ Reply with ONLY the word ALPHA1

● ALPHA1

✻ Brewed for 5s · done 4:54 PM

❯ Reply with ONLY the word BETA2

● BETA2

✻ Cogitated for 1s · done 4:54 PM

────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────
  Rewind

  Restore the code and/or conversation to the point before…

    Reply with ONLY the word ALPHA1
    No code changes

  ❯ Reply with ONLY the word BETA2
    No code changes

    (current)



  ↑/↓ to navigate · enter to continue · esc to cancel"#;

    for (name, screen) in [
        ("item4-rewind-before.txt", before),
        ("item4-rewind-list.txt", list1),
        ("item4-rewind-list2.txt", list2),
    ] {
        let below = ovis_dialogs_core::claude::claude_rewind_panel_below(screen)
            .unwrap_or_else(|| panic!("expected panel below for {name}"));
        assert_eq!(
            claude_input_box_content(&below),
            None,
            "arrow row inside {name} must not look like an input box"
        );
        assert!(claude_rewind_open(screen), "expected rewind open for {name}");
    }

    // Negative cases with ─ rules
    let empty_box = format!("header\n{RULE}\n❯ \n{RULE}\n  ⏸ manual mode on");
    let draft_box = format!("header\n{RULE}\n❯ draft\n{RULE}\n  ⏸ manual mode on");
    let rewind_arrow_box = format!("header\n{RULE}\n❯ Rewind\n{RULE}\n  ⏸ manual mode on");
    let rewind_plain_box = format!("header\n{RULE}\nRewind\n{RULE}\n  ⏸ manual mode on");
    let answer_with_rewind = format!("● reply\nRewind\n\nBody\n\nFooter\n{RULE}\n❯ \n{RULE}");
    for (name, screen) in [
        ("empty_box", empty_box),
        ("draft_box", draft_box),
        ("rewind_arrow_box", rewind_arrow_box),
        ("rewind_plain_box", rewind_plain_box),
        ("answer_with_rewind", answer_with_rewind),
    ] {
        assert!(!claude_rewind_open(&screen), "negative case {name} must be false");
    }
}

#[test]
fn shown_input_box_and_box_text_enforce_200_char_boundary() {
    let exact = "a".repeat(INPUT_BOX_SHOWN_CHARS);
    assert_eq!(shown_input_box(&exact), exact);

    let over = "a".repeat(INPUT_BOX_SHOWN_CHARS + 1);
    assert_eq!(shown_input_box(&over), format!("{exact}…"));

    let screen = box_screen(&["❯ hello"]);
    assert_eq!(claude_input_box_text(&screen), "❯ hello");
    assert_eq!(claude_input_box_text("no box"), "");
    assert_eq!(claude_input_box_content("no box"), None);
}

#[test]
fn claude_restored_draft_matches_wrapped_words_and_split_words() {
    // Wrap between words (space dropped at line break)
    let live = box_screen(&["❯ hello world", "from rust"]);
    assert_eq!(
        claude_restored_draft(&live, Some(&live), Some("hello world from rust")).as_deref(),
        Some("hello world from rust")
    );
    // Wrap inside word (no space)
    let split_word = box_screen(&["❯ supercali", "fragilistic"]);
    assert_eq!(
        claude_restored_draft(&split_word, Some(&split_word), Some("supercalifragilistic"))
            .as_deref(),
        Some("supercalifragilistic")
    );
    // Edited text does not match
    assert_eq!(
        claude_restored_draft(&live, Some(&live), Some("hello world from ts")),
        None
    );
    // Blank or None sent -> None
    assert_eq!(claude_restored_draft(&live, Some(&live), Some("   ")), None);
    assert_eq!(claude_restored_draft(&live, Some(&live), None), None);
}

#[test]
fn viewport_shows_live_claude_box_rows_and_history_end_shows_live() {
    let live = format!("top1\n{RULE}\n❯ hi\n{RULE}\nfooter");
    let colors = format!("top2\n\x1b[32m{RULE}\x1b[0m\n❯ hi\n{RULE}\nfooter");

    // claude_box_rows counts from top rule to bottom of screen (4 rows: top rule, prompt, bottom rule, footer)
    assert_eq!(claude_box_rows(&live), Some(4));
    assert_eq!(claude_box_rows("no rules"), None);
    assert_eq!(claude_box_rows(&format!("❯ clipped\n{RULE}")), None);

    // With scroll offsets both 0 and live == before -> true
    assert!(viewport_shows_live(
        Some(ScrollOffset {
            offset_from_bottom: 0
        }),
        Some(ScrollOffset {
            offset_from_bottom: 0
        }),
        &colors,
        &live,
        &live,
        None,
    ));
    // Non-zero scroll offset -> false
    assert!(!viewport_shows_live(
        Some(ScrollOffset {
            offset_from_bottom: 1
        }),
        Some(ScrollOffset {
            offset_from_bottom: 0
        }),
        &colors,
        &live,
        &live,
        None,
    ));
    // Without scroll offsets: whole screen differs (top1 vs top2), but bottom 4 rows match!
    assert!(!viewport_shows_live(
        None, None, &colors, &live, &live, None
    ));
    assert!(viewport_shows_live(
        None,
        None,
        &colors,
        &live,
        &live,
        Some(4)
    ));
    // live != before -> false
    assert!(!viewport_shows_live(
        None,
        None,
        &colors,
        "changed",
        &live,
        Some(4)
    ));

    // history_end_shows_live
    let same_colored = format!("top1\n\x1b[32m{RULE}\x1b[0m\n❯ hi\n{RULE}\nfooter");
    assert!(history_end_shows_live(
        &same_colored,
        &same_colored,
        &[&live, &live]
    ));
    // colorless -> false
    assert!(!history_end_shows_live(&live, &live, &[&live]));
    // colors != colors_after -> false
    assert!(!history_end_shows_live(&same_colored, &colors, &[&live]));
    // empty lives -> false
    assert!(!history_end_shows_live(&same_colored, &same_colored, &[]));
}

#[test]
fn is_claude_held_and_claude_held_is_grey_and_js_whitespace_nel() {
    let held = ClaudeInputPromptStub {
        body: Some("run   the\ntests".to_owned()),
        responder: Some("claude-held".to_owned()),
    };
    let other = ClaudeInputPromptStub {
        body: Some("run the tests".to_owned()),
        responder: Some("claude-menu".to_owned()),
    };
    assert!(is_claude_held(&held));
    assert!(!is_claude_held(&other));

    let grey_ansi = box_screen(&["❯ \x1b[2mrun the tests\x1b[0m"]);
    assert!(claude_held_is_grey(&held, Some(&grey_ansi)));
    assert!(!claude_held_is_grey(&other, Some(&grey_ansi)));
    assert!(!claude_held_is_grey(&held, None));

    // U+0085 NEL is NOT JS whitespace: a box containing only `❯ \u{0085}` is NOT empty!
    let nel_box = box_screen(&["❯ \u{0085}"]);
    assert!(claude_input_draft(&nel_box, None));
    assert!(!claude_input_empty(&nel_box, None));
}
