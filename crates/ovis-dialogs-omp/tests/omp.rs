use std::fs;

use ovis_dialogs_omp::core_compat::shared::{
    AnswerStep, InteractivePromptOption, ParsedPrompt, PromptKind, ReaderContext, RereadMode, key,
};
use ovis_dialogs_omp::omp::{
    OmpAnswerInput, omp_answer_keys, omp_prompt_tail_is_active, parse_omp_prompt, readers,
};
use regex::Regex;

fn fixture(name: &str) -> String {
    let path = format!(
        concat!(env!("CARGO_MANIFEST_DIR"), "/tests/fixtures/{}"),
        name
    );
    fs::read_to_string(&path).unwrap_or_else(|e| panic!("failed to read fixture {path}: {e}"))
}

fn screen(step: &str, width: &str) -> String {
    fixture(&format!("omp-handoff-18.8.7-{step}-{width}.txt"))
}

fn ask(name: &str) -> String {
    fixture(&format!("omp-ask-18.12.6-{name}.txt"))
}

fn preset(name: &str) -> String {
    fixture(&format!("omp-ask-18.14.0-{name}.txt"))
}

fn approval(name: &str) -> String {
    fixture(&format!("omp-approval-{name}.txt"))
}

fn shaped(name: &str) -> String {
    approval(&format!("18.13.2-shape-{name}"))
}

fn gap_ask(shape: &str) -> String {
    fixture(&format!("omp-ask-18.13.2-shape-{shape}.txt"))
}

#[derive(Debug, PartialEq, Eq)]
struct CardSummary {
    kind: PromptKind,
    title: String,
    question: String,
    options: Vec<InteractivePromptOption>,
    multi_select: bool,
}

fn card(screen_text: &str) -> Option<CardSummary> {
    let parsed = parse_omp_prompt(screen_text)?;
    let p = parsed.public_prompt();
    Some(CardSummary {
        kind: p.kind,
        title: p.title,
        question: p.question,
        options: p.options,
        multi_select: p.multi_select,
    })
}

fn labels(prompt: &Option<ParsedPrompt>) -> Option<Vec<String>> {
    prompt
        .as_ref()
        .map(|p| p.prompt.options.iter().map(|o| o.label.clone()).collect())
}

fn steps(prompt: &ParsedPrompt, index: usize) -> Vec<AnswerStep> {
    omp_answer_keys(
        prompt,
        &OmpAnswerInput {
            option_index: Some(index),
            ..Default::default()
        },
    )
    .expect("valid option_index answer")
}

fn key_step(k: &str) -> AnswerStep {
    AnswerStep::keys(vec![k.to_string()])
}

fn redraw(shown: &str, needle: &str, text: &str) -> String {
    shown
        .split('\n')
        .map(|line| {
            if !line.contains(needle) {
                return line.to_string();
            }
            let first = line.chars().next().unwrap_or(' ');
            let last = line.chars().next_back().unwrap_or(' ');
            let drawn = format!("{first} {text}");
            let line_len = line.chars().count();
            let drawn_len = drawn.chars().count();
            let pad = line_len.saturating_sub(1).saturating_sub(drawn_len).max(1);
            format!("{drawn}{}{last}", " ".repeat(pad))
        })
        .collect::<Vec<_>>()
        .join("\n")
}

fn hint_of(shown: &str) -> String {
    let line = shown
        .split('\n')
        .find(|l| l.contains(" approve \u{00b7} "))
        .expect("hint line present");
    let after_two: String = line.chars().skip(2).collect();
    let trimmed = after_two.trim();
    let stripped = trimmed
        .strip_suffix('\u{2502}')
        .or_else(|| trimmed.strip_suffix('|'))
        .unwrap_or(trimmed);
    stripped.trim().to_string()
}

fn status_row_re() -> Regex {
    Regex::new(r"\n ?(?:[⠋⠙⠹⠸⠼⠴⠦⠧⠇⠏] \S+|π) · ⬢ [^\n]*").expect("valid regex")
}

// ===========================================================================
// describe("omp Ask under omp's status row (#1644)")
// ===========================================================================

// Original: "keeps the card while the question waits above the status row"
#[test]
fn omp_ask_keeps_card_above_status_row() {
    let status_re = status_row_re();
    for name in ["single-120", "single-60", "multi-120", "submit-60"] {
        let shown = ask(name);
        assert!(status_re.is_match(&shown), "{name}");
        assert!(card(&shown).is_some(), "{name}");
        let without = status_re.replace(&shown, "");
        assert_eq!(card(&shown), card(&without), "{name}");
    }
    assert_eq!(
        card(&ask("single-120")).map(|c| c.question),
        Some("Which route should carry the fictional session?".to_string())
    );
    let multi = card(&ask("multi-120")).expect("multi-120 card");
    assert_eq!(multi.question, "Which synthetic targets should be checked?");
    assert!(multi.multi_select);
}

// Original: "reads a multi-select question whose hint a narrow pane clips inside the cancel label"
#[test]
fn omp_ask_reads_multi_select_narrow_clipped_cancel() {
    let status_re = status_row_re();
    let shown = ask("multi-60");
    assert!(shown.contains("␣ toggle · ⏎ next · ↑/↓ move · ⇥/←/→ question · ⎋ cance…"));
    let c = card(&shown).expect("multi-60 card");
    assert_eq!(c.question, "Which synthetic targets should be checked?");
    assert!(c.multi_select);
    let opt_labels: Vec<&str> = c.options.iter().map(|o| o.label.as_str()).collect();
    assert_eq!(opt_labels, vec!["Desktop", "Phone", "Tablet"]);
    let without = status_re.replace(&shown, "");
    assert_eq!(card(&shown), card(&without));
}

// Original: "shows no card for an old Ask panel with another, empty box between it and the status row"
#[test]
fn omp_ask_no_card_with_empty_box_before_status_row() {
    let status_re = status_row_re();
    let empty_box = "\n\u{256d}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{256e}\n\u{2502}        \u{2502}\n\u{2570}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{256f}";
    for name in ["single-120", "submit-60"] {
        let shown = ask(name);
        let row = status_re.find(&shown).expect("status row").as_str();
        let without = status_re.replace(&shown, "");
        let old = format!("{}{empty_box}", without.trim_end_matches('\n'));
        assert!(
            parse_omp_prompt(&format!("{old}{row}\n")).is_none(),
            "{name}"
        );
        assert!(
            parse_omp_prompt(&format!(
                "{old}\n \u{03c0} \u{00b7} \u{2b22} Ask fixture \u{00b7} \u{1f5d1} \u{2026}/home/fixture \u{00b7} \u{25eb} 5.7%/131K \u{27f2}\n"
            ))
            .is_none(),
            "{name} at rest"
        );
    }
}

// Original: "shows no card once the panel was answered and later output came above the status row"
#[test]
fn omp_ask_no_card_once_settled() {
    assert!(parse_omp_prompt(&ask("settled-60")).is_none());
}

// Original: "lets a status row pass only right under the panel's bottom border"
#[test]
fn omp_ask_status_row_only_right_under_bottom_border() {
    let status_re = status_row_re();
    let shown = ask("single-120");
    let moved = status_re.replace(&shown, "\n Fixture output after the panel.$0");
    assert_ne!(moved, shown);
    assert!(parse_omp_prompt(&moved).is_none());

    let border_before_status =
        Regex::new(r"\n\u{2570}\u{2500}+\u{256f}(\n ?(?:[\u{280b}\u{2819}\u{2839}\u{2838}\u{283c}\u{2834}\u{2826}\u{2827}\u{2807}\u{280f}] |\u{03c0} ))")
            .expect("valid regex");
    let unbordered = border_before_status.replace(&shown, "$1");
    assert_ne!(unbordered, shown);
    assert!(parse_omp_prompt(&unbordered).is_none());
}

// ===========================================================================
// describe("omp Ask in the Nerd Font symbol preset (#3282)")
// ===========================================================================

// Original: "reads each state as the unicode preset's, and answers it with the same keys"
#[test]
fn omp_ask_nerd_font_preset_matches_unicode() {
    for state in ["multi", "single", "review"] {
        let nerd_screen = preset(&format!("nerd-{state}"));
        let unicode_screen = preset(&format!("unicode-{state}"));
        let nerd = parse_omp_prompt(&nerd_screen).expect("nerd parsed");
        let unicode = parse_omp_prompt(&unicode_screen);
        assert!(unicode.is_some(), "{state}");
        assert_eq!(card(&nerd_screen), card(&unicode_screen), "{state}");
        assert!(omp_prompt_tail_is_active(&nerd, &nerd_screen), "{state}");
        assert!(
            !omp_prompt_tail_is_active(
                &nerd,
                &format!(
                    "{}\n Fixture output after the panel.\n",
                    nerd_screen.trim_end()
                )
            ),
            "{state}"
        );
    }

    let multi = |name: &str| {
        let p = parse_omp_prompt(&preset(name)).expect("multi parsed");
        omp_answer_keys(
            &p,
            &OmpAnswerInput {
                option_indices: Some(vec![0, 2]),
                ..Default::default()
            },
        )
        .expect("multi keys")
    };
    assert_eq!(multi("nerd-multi"), multi("unicode-multi"));

    let single = |name: &str| {
        let p = parse_omp_prompt(&preset(name)).expect("single parsed");
        steps(&p, 1)
    };
    assert_eq!(single("nerd-single"), single("unicode-single"));

    let submit = |name: &str| {
        let p = parse_omp_prompt(&preset(name)).expect("review parsed");
        steps(&p, 0)
    };
    assert_eq!(submit("nerd-review"), submit("unicode-review"));

    let nerd_multi = card(&preset("nerd-multi")).expect("nerd-multi card");
    assert_eq!(
        nerd_multi.question,
        "Which synthetic targets should be checked?"
    );
    assert!(nerd_multi.multi_select);
    let opt_labels: Vec<&str> = nerd_multi
        .options
        .iter()
        .map(|o| o.label.as_str())
        .collect();
    assert_eq!(opt_labels, vec!["Desktop", "Phone", "Tablet"]);
}

// ===========================================================================
// describe("omp tool approval (#2059)")
// ===========================================================================

// Original: "reads 18.10's panel, whose only keys are in its hint, as Approve and Deny on those keys"
#[test]
fn omp_approval_reads_18_10_panel() {
    for name in [
        "18.10.4-unicode-wide",
        "18.10.4-nerd-wide",
        "18.10.4-ascii-wide",
        "18.10.4-unicode-narrow",
    ] {
        let parsed = parse_omp_prompt(&approval(name)).expect(name);
        let p = parsed.public_prompt();
        assert_eq!(p.kind, PromptKind::Approval, "{name}");
        assert_eq!(p.title, "Allow tool: bash", "{name}");
        assert_eq!(p.question, "Allow tool: bash", "{name}");
        assert_eq!(p.body.as_deref(), Some("Command: ls -la"), "{name}");
        assert!(!p.multi_select, "{name}");
        assert_eq!(
            p.options,
            vec![
                InteractivePromptOption {
                    action: None,
                    label: "Approve".to_string(),
                    description: None,
                    recommended: None,
                },
                InteractivePromptOption {
                    action: None,
                    label: "Deny".to_string(),
                    description: None,
                    recommended: None,
                },
            ],
            "{name}"
        );
        let own_labels = p
            .own_text
            .as_ref()
            .and_then(|o| o.labels.as_ref())
            .expect(name);
        assert_eq!(own_labels.get("0").map(|c| c.key.as_str()), Some("Approve"));
        assert_eq!(own_labels.get("1").map(|c| c.key.as_str()), Some("Deny"));
        assert_eq!(steps(&parsed, 0), vec![key_step("ctrl+q")], "{name}");
        assert_eq!(steps(&parsed, 1), vec![key_step(key::ESCAPE)], "{name}");
    }
}

// Original: "reads 18.13's menu, with Approve and Deny on their keys and the session row by moving to it"
#[test]
fn omp_approval_reads_18_13_menu() {
    for name in [
        "18.13.2-unicode-wide",
        "18.13.2-nerd-wide",
        "18.13.2-ascii-wide",
    ] {
        let parsed = parse_omp_prompt(&approval(name)).expect(name);
        assert_eq!(parsed.prompt.kind, PromptKind::Approval, "{name}");
        assert_eq!(parsed.prompt.title, "Allow tool: bash", "{name}");
        assert_eq!(
            parsed.prompt.body.as_deref(),
            Some("Command: ls -la"),
            "{name}"
        );
        assert_eq!(
            labels(&Some(parsed.clone())),
            Some(vec![
                "Approve".to_string(),
                "Approve bash for this session".to_string(),
                "Deny".to_string(),
            ]),
            "{name}"
        );
        assert_eq!(steps(&parsed, 0), vec![key_step("ctrl+q")], "{name}");
        assert_eq!(
            steps(&parsed, 1),
            vec![key_step(key::DOWN), key_step(key::ENTER)],
            "{name}"
        );
        assert_eq!(steps(&parsed, 2), vec![key_step(key::ESCAPE)], "{name}");
    }
}

// Original: "offers 18.13's grants, but not the toggle over them, which answers nothing"
#[test]
fn omp_approval_offers_18_13_grants_without_toggle() {
    let shown = approval("18.13.2-unicode-wide-grants");
    assert!(
        shown.contains("\u{2502} Path: notes/fixture.txt \u{00b7} Content: fictional \u{2026} ")
    );
    assert!(parse_omp_prompt(&shown).is_none());

    let whole = redraw(
        &shown,
        "\u{2502} Path: notes/fixture.txt ",
        "Path: notes/fixture.txt",
    );
    let parsed = parse_omp_prompt(&whole).expect("whole grants");
    assert_eq!(parsed.prompt.title, "Allow tool: write");
    let body_lines: Vec<&str> = parsed
        .prompt
        .body
        .as_deref()
        .unwrap_or("")
        .split('\n')
        .collect();
    assert_eq!(body_lines.len(), 3);
    assert_eq!(body_lines[0], "Reason: target not yet approved");
    assert_eq!(body_lines[1], "Path: notes/fixture.txt");
    assert!(
        Regex::new(r"^Folder: /fixture/.*/cwd/notes$")
            .expect("re")
            .is_match(body_lines[2])
    );
    let lbls = labels(&Some(parsed.clone())).expect("labels");
    assert_eq!(lbls.len(), 4);
    assert!(
        Regex::new(r"^Approve Directory: /fixture/.*/notes$")
            .expect("re")
            .is_match(&lbls[0])
    );
    assert_eq!(&lbls[1..], &["Approve File", "Approve Once", "Deny"]);
    assert_eq!(
        steps(&parsed, 0),
        vec![key_step(key::UP), key_step(key::UP), key_step(key::ENTER)]
    );
    assert_eq!(
        steps(&parsed, 1),
        vec![key_step(key::UP), key_step(key::ENTER)]
    );
    assert_eq!(steps(&parsed, 2), vec![key_step("ctrl+q")]);
    assert_eq!(steps(&parsed, 3), vec![key_step(key::ESCAPE)]);

    for box_glyph in ["\u{2611}", "\u{f14a}"] {
        let ticked = redraw(
            &whole,
            "Remember across sessions",
            &format!("  {box_glyph} Remember across sessions"),
        );
        assert_ne!(ticked, whole, "{box_glyph}");
        assert!(parse_omp_prompt(&ticked).is_none(), "{box_glyph}");
    }
}

// Original: "answers Deny by moving to it when a narrow pane cuts 18.13's hint after the approve keys, while the details cannot be scrolling"
#[test]
fn omp_approval_narrow_clipped_hint_and_scrolling_details() {
    let shown = approval("18.13.2-unicode-narrow");
    assert!(
        shown.contains("\u{2502} \u{2191}/\u{2193} choose \u{00b7} \u{23ce} select \u{00b7} Ctrl+\u{23ce}/Ctrl+Q approve \u{00b7} \u{238b} de\u{2026} \u{2502}")
    );
    let parsed = parse_omp_prompt(&shown).expect("narrow approval");
    assert_eq!(
        labels(&Some(parsed.clone())),
        Some(vec![
            "Approve".to_string(),
            "Approve bash for this session".to_string(),
            "Deny".to_string(),
        ])
    );
    assert_eq!(steps(&parsed, 0), vec![key_step("ctrl+q")]);
    assert_eq!(
        steps(&parsed, 1),
        vec![key_step(key::DOWN), key_step(key::ENTER)]
    );
    assert_eq!(
        steps(&parsed, 2),
        vec![
            key_step(key::DOWN),
            key_step(key::DOWN),
            key_step(key::ENTER)
        ]
    );

    let hint = hint_of(&shown);
    for drawn in [
        "\u{2191}/\u{2193} choose \u{00b7} \u{23ce} select \u{00b7} Ctrl+\u{23ce}/Ctr\u{2026}",
        "\u{2191}/\u{2193} choose \u{00b7} \u{23ce} select \u{00b7} \u{23ce} approve \u{00b7} \u{238b} de\u{2026}",
    ] {
        assert!(
            parse_omp_prompt(&redraw(&shown, &hint, drawn)).is_none(),
            "{drawn}"
        );
    }

    let command = shown
        .split('\n')
        .find(|line| line.contains("Command: ls -la"))
        .expect("command line");
    let tall = shown.replacen(command, &[command; 8].join("\n"), 1);
    let tall_parsed = parse_omp_prompt(&tall).expect("tall held-only card");
    assert_eq!(tall_parsed.approval_command, Some(None));
    assert_eq!(tall_parsed.approval_held_only, Some(true));
    assert_eq!(
        labels(&Some(tall_parsed)),
        Some(vec!["Approve".to_string(), "Deny".to_string()])
    );

    let seven = shown.replacen(command, &[command; 7].join("\n"), 1);
    assert!(parse_omp_prompt(&seven).is_some());
}

// Original: "reads the keys as omp draws them on macOS, in keycaps or Nerd Font icons, and a binding of the user's own"
#[test]
fn omp_approval_18_10_macos_keycaps_nerd_and_custom_bindings() {
    let shown = approval("18.10.4-nerd-wide");
    let hint = hint_of(&shown);
    for (drawn, approve, deny) in [
        (
            "\u{f0634} \u{f0311}/\u{f0634} Q approve \u{00b7} \u{f12b7} deny",
            "ctrl+q",
            key::ESCAPE,
        ),
        (
            "\u{2303}\u{23ce}/\u{2303}Q approve \u{00b7} \u{238b} deny",
            "ctrl+q",
            key::ESCAPE,
        ),
        ("Ctrl+A approve \u{00b7} Ctrl+C deny", "ctrl+a", "ctrl+c"),
    ] {
        let parsed = parse_omp_prompt(&redraw(&shown, &hint, drawn)).expect(drawn);
        assert_eq!(steps(&parsed, 0), vec![key_step(approve)], "{drawn}");
        assert_eq!(steps(&parsed, 1), vec![key_step(deny)], "{drawn}");
    }

    for drawn in [
        "Ctrl+\u{23ce} approve \u{00b7} \u{238b} deny",
        "\u{2325}\u{21e7}A approve \u{00b7} Ctrl+C deny",
        "\u{23ce} approve \u{00b7} Ctrl+J deny",
        "Ctrl+Q/\u{23ce} approve \u{00b7} Ctrl+M deny",
        "Ctrl+Q approve \u{00b7} Ctrl+\u{23ce} deny",
        "Ctrl+Q approve \u{00b7} \u{21e7}\u{23ce} deny",
        "Ctrl+Q approve \u{00b7} Ctrl+I deny",
    ] {
        assert!(
            parse_omp_prompt(&redraw(&shown, &hint, drawn)).is_none(),
            "{drawn}"
        );
    }
}

// Original: "reads 18.13's hint as omp draws it on macOS in Nerd Font icons, and answers Approve by its row without a Ctrl+letter"
#[test]
fn omp_approval_18_13_macos_nerd_and_row_fallback() {
    let shown = approval("18.13.2-nerd-wide");
    let mac = parse_omp_prompt(&redraw(
        &shown,
        &hint_of(&shown),
        "\u{2191}/\u{2193} choose \u{00b7} \u{f0311} select \u{00b7} \u{f0634} \u{f0311}/\u{f0634} Q approve \u{00b7} \u{f12b7} deny \u{00b7} \u{f0634} O details \u{00b7} type to deny and steer",
    ))
    .expect("mac nerd approval");
    assert_eq!(
        labels(&Some(mac.clone())),
        Some(vec![
            "Approve".to_string(),
            "Approve bash for this session".to_string(),
            "Deny".to_string(),
        ])
    );
    assert_eq!(steps(&mac, 0), vec![key_step("ctrl+q")]);
    assert_eq!(
        steps(&mac, 1),
        vec![key_step(key::DOWN), key_step(key::ENTER)]
    );
    assert_eq!(steps(&mac, 2), vec![key_step(key::ESCAPE)]);

    let unicode_wide = approval("18.13.2-unicode-wide");
    let unicode_hint = hint_of(&unicode_wide);
    for approve in ["Ctrl+\u{23ce}", "Ctrl+M"] {
        let own_p = parse_omp_prompt(&redraw(
            &unicode_wide,
            &unicode_hint,
            &format!("\u{2191}/\u{2193} choose \u{00b7} \u{23ce} select \u{00b7} {approve} approve \u{00b7} \u{238b} deny \u{00b7} Ctrl+O details \u{00b7} type to deny and steer"),
        ))
        .expect(approve);
        assert_eq!(steps(&own_p, 0), vec![key_step(key::ENTER)], "{approve}");
        assert_eq!(steps(&own_p, 2), vec![key_step(key::ESCAPE)], "{approve}");
    }

    for deny in [
        "Ctrl+M",
        "Ctrl+J",
        "Ctrl+\u{23ce}",
        "\u{21e7}\u{23ce}",
        "Ctrl+I",
        "Ctrl+H",
    ] {
        let own_p = parse_omp_prompt(&redraw(
            &unicode_wide,
            &unicode_hint,
            &format!("\u{2191}/\u{2193} choose \u{00b7} \u{23ce} select \u{00b7} Ctrl+Q approve \u{00b7} {deny} deny \u{00b7} Ctrl+O details \u{00b7} type to deny and steer"),
        ))
        .expect(deny);
        assert_eq!(steps(&own_p, 0), vec![key_step("ctrl+q")], "{deny}");
        assert_eq!(
            steps(&own_p, 2),
            vec![
                key_step(key::DOWN),
                key_step(key::DOWN),
                key_step(key::ENTER)
            ],
            "{deny}"
        );
    }
}

// Original: "leaves to the terminal a panel it cannot read in full or a key it cannot send"
#[test]
fn omp_approval_rejects_unreadable_or_unsendable() {
    let old = approval("18.10.4-unicode-wide");
    let current = approval("18.13.2-unicode-wide");
    for (shown, drawn) in [
        (&old, "\u{2318}\u{23ce} approve \u{00b7} \u{238b} deny"),
        (&old, "Ctrl+PgDn approve \u{00b7} \u{238b} deny"),
        (
            &old,
            "Ctrl+\u{23ce}/Ctrl+Q approve \u{00b7} \u{238b} deny \u{00b7} \u{2191}/\u{2193} scroll",
        ),
        (
            &old,
            "Ctrl+\u{23ce}/Ctrl+Q approve \u{00b7} \u{238b} d\u{2026}",
        ),
        (&old, "Ctrl+Q approve \u{00b7} Ctrl+Q deny"),
        (
            &current,
            "\u{23ce} deny and send \u{00b7} Ctrl+\u{23ce}/Ctrl+Q approve \u{00b7} \u{238b} deny \u{00b7} Ctrl+O details",
        ),
        (
            &current,
            "\u{2191}/\u{2193} choose \u{00b7} \u{23ce} select \u{00b7} Ctrl+\u{23ce}/Ctrl+Q approve \u{00b7} \u{238b} deny \u{00b7} Ctrl+O details \u{00b7} PgUp/PgDn scroll \u{00b7} type to deny and steer",
        ),
        (
            &current,
            "j/k choose \u{00b7} \u{23ce} select \u{00b7} Ctrl+\u{23ce}/Ctrl+Q approve \u{00b7} \u{238b} deny",
        ),
        (
            &current,
            "\u{2191}/\u{2193} choose \u{00b7} \u{23ce} select \u{00b7} \u{23ce} approve \u{00b7} \u{238b} deny",
        ),
        (
            &current,
            "\u{2191}/\u{2193} choose \u{00b7} \u{23ce} select \u{00b7} Ctrl+Q approve \u{00b7} \u{2193} deny",
        ),
        (
            &current,
            "\u{2191}/\u{2193} choose \u{00b7} Ctrl+M select \u{00b7} Ctrl+Q approve \u{00b7} \u{238b} deny",
        ),
    ] {
        assert!(
            parse_omp_prompt(&redraw(shown, &hint_of(shown), drawn)).is_none(),
            "{drawn}"
        );
    }

    assert!(parse_omp_prompt(&redraw(&current, "\u{2502}   Deny ", "  Reject")).is_none());
    assert!(
        parse_omp_prompt(&redraw(&current, "\u{2502} \u{276f} Approve ", "  Approve")).is_none()
    );
    for later in [
        " Fixture output after the panel.",
        "\u{03c0} Fixture output after the panel.",
        "x 1s unrelated output",
    ] {
        assert!(
            parse_omp_prompt(&format!("{}\n{later}\n", old.trim_end())).is_none(),
            "{later}"
        );
        assert!(
            parse_omp_prompt(&format!("{}\n{later}\n", current.trim_end())).is_none(),
            "{later}"
        );
    }
}

// Original: "shows no card for a call omp cuts or summarizes, which another call could draw the same"
#[test]
fn omp_approval_cut_or_summarized_calls() {
    let long_x = format!("Command: {}\u{2026}", "x".repeat(60));
    for name in ["18.10.4-unicode-wide", "18.13.2-unicode-wide"] {
        let shown = approval(name);
        for detail in [
            "Command: echo harmless \u{2026}",
            "Command: echo harmless \u{2026} +1 line in the tool call",
            "Content: 40 lines in the tool call",
            "Command: echo [\u{2026}120ch elided\u{2026}]",
            long_x.as_str(),
            "Pattern: foo() \u{00b7} Replacement: bar() \u{00b7} +1 more op \u{00b7} Paths: src/app.ts",
            "+2 more ops",
        ] {
            let parsed = parse_omp_prompt(&redraw(&shown, "\u{2502} Command: ls -la ", detail));
            if name.starts_with("18.13") && detail.starts_with("Command: ") {
                let p =
                    parsed.unwrap_or_else(|| panic!("expected held-only card for {name} {detail}"));
                assert_eq!(p.approval_command, Some(None), "{name} {detail}");
                assert_eq!(p.approval_held_only, Some(true), "{name} {detail}");
            } else {
                assert!(parsed.is_none(), "{name} {detail}");
            }
        }
        let other = parse_omp_prompt(&redraw(
            &shown,
            "\u{2502} Command: ls -la ",
            "Command: rm -r notes",
        ))
        .expect(name);
        assert_eq!(
            other.prompt.body.as_deref(),
            Some("Command: rm -r notes"),
            "{name}"
        );
        assert_ne!(
            other.prompt.id,
            parse_omp_prompt(&shown).expect(name).prompt.id,
            "{name}"
        );
    }
}

// Original: "keeps one card while omp redraws the transcript above the panel"
#[test]
fn omp_approval_keeps_same_id_when_transcript_ticks() {
    let shown = approval("18.13.2-unicode-wide");
    let box_re = Regex::new(r"^\u{2570}\u{2500}+\u{256f}$").expect("re");
    let box_line = shown
        .split('\n')
        .find(|line| box_re.is_match(line))
        .expect("box line");
    let ticked = shown.replacen(
        box_line,
        &format!(
            "\u{2570}\u{2500}\u{2500}\u{2500} elapsed 3.0s {}\u{256f}",
            "\u{2500}".repeat(box_line.chars().count() - 19)
        ),
        1,
    );
    assert_ne!(ticked, shown);
    let id = parse_omp_prompt(&shown).expect("shown").prompt.id;
    assert_eq!(parse_omp_prompt(&ticked).expect("ticked").prompt.id, id);
}

// Original: "keeps one card while the countdown in the title ticks"
#[test]
fn omp_approval_keeps_same_id_when_countdown_ticks() {
    let shown = approval("18.10.4-unicode-wide");
    let re = Regex::new(r"Allow tool: bash \u{2500}{7}").expect("re");
    let ticked = |seconds: u32| {
        re.replace(&shown, format!("Allow tool: bash ({seconds}s) \u{2500}"))
            .into_owned()
    };
    assert_ne!(ticked(29), shown);
    let p29 = parse_omp_prompt(&ticked(29)).expect("29s");
    assert_eq!(p29.prompt.title, "Allow tool: bash");
    let p28 = parse_omp_prompt(&ticked(28)).expect("28s");
    assert_eq!(p28.prompt.id, p29.prompt.id);
}

// Original: "keeps the card live while the panel ends the screen, and not once output follows it"
#[test]
fn omp_approval_live_tail_checks() {
    for name in [
        "18.10.4-unicode-wide",
        "18.13.2-unicode-wide",
        "18.13.2-ascii-wide",
        "18.13.2-unicode-narrow",
    ] {
        let shown = approval(name);
        let parsed = parse_omp_prompt(&shown).expect(name);
        assert!(omp_prompt_tail_is_active(&parsed, &shown), "{name}");
        assert!(
            !omp_prompt_tail_is_active(
                &parsed,
                &format!("{}\n Fixture output after the panel.\n", shown.trim_end())
            ),
            "{name}"
        );
    }
}

// ===========================================================================
// describe("omp tool approval over each composer shape")
// ===========================================================================

const SHAPES: &[&str] = &["box", "claude", "pi", "borderless", "rule", "field", "rail"];

// Original: "reads the panel over the composer omp mounts under it, in every built-in shape and status-line preset"
#[test]
fn omp_approval_reads_panel_over_every_composer_shape() {
    let mut names: Vec<&str> = SHAPES.to_vec();
    names.extend([
        "band-minimal",
        "box-minimal",
        "box-ascii",
        "claude-ascii",
        "box-narrow",
    ]);
    for name in names {
        let shown = shaped(name);
        let parsed = parse_omp_prompt(&shown).expect(name);
        assert_eq!(parsed.prompt.kind, PromptKind::Approval, "{name}");
        assert_eq!(parsed.prompt.title, "Allow tool: bash", "{name}");
        assert_eq!(
            parsed.prompt.body.as_deref(),
            Some("Command: ls -la"),
            "{name}"
        );
        assert_eq!(
            labels(&Some(parsed.clone())),
            Some(vec![
                "Approve".to_string(),
                "Approve bash for this session".to_string(),
                "Deny".to_string(),
            ]),
            "{name}"
        );
        assert_eq!(steps(&parsed, 0), vec![key_step("ctrl+q")], "{name}");
        assert_eq!(
            steps(&parsed, 1),
            vec![key_step(key::DOWN), key_step(key::ENTER)],
            "{name}"
        );
        let expected_deny = if name == "box-narrow" {
            vec![
                key_step(key::DOWN),
                key_step(key::DOWN),
                key_step(key::ENTER),
            ]
        } else {
            vec![key_step(key::ESCAPE)]
        };
        assert_eq!(steps(&parsed, 2), expected_deny, "{name}");
        assert!(omp_prompt_tail_is_active(&parsed, &shown), "{name}");
        assert!(
            !omp_prompt_tail_is_active(
                &parsed,
                &format!("{}\n Fixture output after the panel.\n", shown.trim_end())
            ),
            "{name}"
        );
    }
}

// Original: "reads the box and field composers as omp draws them with IME-safe cursor layout"
#[test]
fn omp_approval_ime_safe_box_and_field() {
    let box_s = shaped("box");
    let row_re = Regex::new(r"^\u{2570}\u{2500} +\u{2500}\u{256f}$").expect("re");
    let row = box_s
        .split('\n')
        .find(|l| row_re.is_match(l))
        .expect("box row");
    let ime_box = box_s.replacen(
        row,
        &format!(
            "\u{2502}\n\u{2570}{}\u{256f}",
            "\u{2500}".repeat(row.chars().count() - 2)
        ),
        1,
    );

    let field_s = shaped("field");
    let cap_re = Regex::new(r"^\u{2590} +\u{258c}$").expect("re");
    let cap = field_s
        .split('\n')
        .find(|l| cap_re.is_match(l))
        .expect("field cap");
    let ime_field = field_s.replacen(cap, "\u{2590}", 1);

    for (name, shown) in [("box", ime_box), ("field", ime_field)] {
        assert_ne!(shown, shaped(name), "{name}");
        assert_eq!(
            labels(&parse_omp_prompt(&shown)),
            Some(vec![
                "Approve".to_string(),
                "Approve bash for this session".to_string(),
                "Deny".to_string(),
            ]),
            "{name}"
        );
    }
}

// Original: "reads the empty prompt with omp's own cursor in it, and the composer with no status segments"
#[test]
fn omp_approval_empty_prompt_cursor_and_statusless() {
    let cases: &[(&str, &str, &str)] = &[
        (
            "band-minimal",
            r"\n\u{2570}\u{2500}(\n?)$",
            "\n\u{2570}\u{2500} \u{258f}$1",
        ),
        (
            "box",
            r"\n\u{2570}\u{2500}   ",
            "\n\u{2570}\u{2500} \u{258f} ",
        ),
        ("box-ascii", r"\n\+-   ", "\n+- | "),
        ("claude", r"\n\u{276f}\n", "\n\u{276f} \u{258f}\n"),
        ("claude-ascii", r"\n\u{276f}\n", "\n\u{276f} |\n"),
        ("rule", r"\n\u{276f}\n", "\n\u{276f} \u{258f}\n"),
        ("borderless", r"\n\u{276f}\n", "\n\u{276f} \u{258f}\n"),
        ("pi", r"(\n\u{2500}+)\n\n(\u{2500}+\n)", "$1\n \u{258f}\n$2"),
        ("field", r"\n\u{2590}  ", "\n\u{2590} \u{258f}"),
        ("rail", r"\n\u{258e}\n", "\n\u{258e} \u{258f}\n"),
    ];
    let expected = Some(vec![
        "Approve".to_string(),
        "Approve bash for this session".to_string(),
        "Deny".to_string(),
    ]);
    for &(name, pat, rep) in cases {
        let orig = shaped(name);
        let re = Regex::new(pat).expect("re");
        let shown = re.replace(&orig, rep).into_owned();
        assert_ne!(shown, orig, "{name}");
        assert_eq!(labels(&parse_omp_prompt(&shown)), expected, "{name}");
    }

    let tail_re = Regex::new(r"\n\n?[^\n]*$").expect("re");
    let statusless = |name: &str| {
        let orig = shaped(name);
        tail_re.replace(orig.trim_end(), "\n").into_owned()
    };
    for name in ["claude", "rule", "pi", "field", "rail"] {
        assert_eq!(
            labels(&parse_omp_prompt(&statusless(name))),
            expected,
            "{name}"
        );
    }
    let band_re = Regex::new(r"\n[^\n]*(\n\u{2570}\u{2500}\n?)$").expect("re");
    let band_minimal = shaped("band-minimal");
    let band_empty_status = band_re.replace(&band_minimal, "\n$1").into_owned();
    assert_eq!(labels(&parse_omp_prompt(&band_empty_status)), expected);
    assert!(parse_omp_prompt(&statusless("borderless")).is_none());

    for row in [
        format!("{}\u{25c0} \u{2b22} Shape fixture", "\u{2500}".repeat(100)),
        format!("{}< [M] Shape fixture", "-".repeat(100)),
    ] {
        let shown = band_re
            .replace(&band_minimal, format!("\n{row}$1"))
            .into_owned();
        assert_eq!(labels(&parse_omp_prompt(&shown)), expected, "{row}");
    }
}

// Original: "reads the boxed composer with a user's own status line"
#[test]
fn omp_approval_boxed_composer_live() {
    let shown = approval("18.13.2-box-live");
    assert!(
        Regex::new(r"\n\u{256d}\u{2500}\u{2500} .* \u{2500}\u{2500}\u{256e}\n\u{2570}\u{2500} +\u{2500}\u{256f}\n")
            .expect("re")
            .is_match(&shown)
    );
    let parsed = parse_omp_prompt(&shown).expect("box-live");
    assert_eq!(parsed.prompt.kind, PromptKind::Approval);
    assert_eq!(parsed.prompt.title, "Allow tool: bash");
    assert_eq!(parsed.prompt.body.as_deref(), Some("Command: ls -la ."));
    assert_eq!(
        labels(&Some(parsed)),
        Some(vec![
            "Approve".to_string(),
            "Approve bash for this session".to_string(),
            "Deny".to_string(),
        ])
    );
}

// Original: "leaves to the terminal a draft in the composer, output under it, and a composer omp does not ship"
#[test]
fn omp_approval_rejects_draft_output_and_unknown_composer() {
    let box_s = shaped("box");
    let prompt_re = Regex::new(r"^\u{2570}\u{2500} +\u{2500}\u{256f}$").expect("re");
    let prompt_line = box_s
        .split('\n')
        .find(|l| prompt_re.is_match(l))
        .expect("box prompt");
    let after_five: String = prompt_line.chars().skip(5).collect();
    assert!(
        parse_omp_prompt(&box_s.replacen(
            prompt_line,
            &format!("\u{2570}\u{2500} ls{after_five}"),
            1
        ))
        .is_none()
    );
    let multi_line = format!(
        "\u{2502}  first line{}\u{2502}\n{prompt_line}",
        " ".repeat(prompt_line.chars().count() - 14)
    );
    assert!(parse_omp_prompt(&box_s.replacen(prompt_line, &multi_line, 1)).is_none());

    for &(name, pat, draft) in &[
        (
            "band-minimal",
            r"\n\u{2570}\u{2500}\n?$",
            "\n\u{2570}\u{2500} ls\n",
        ),
        ("claude", r"\n\u{276f}\n", "\n\u{276f} ls\n"),
        ("rule", r"\n\u{276f}\n", "\n\u{276f} ls\n"),
        ("borderless", r"\n\u{276f}\n", "\n\u{276f} ls\n"),
        ("pi", r"(\n\u{2500}+)\n\n(\u{2500}+\n)", "$1\n ls\n$2"),
        (
            "field",
            r"\n\u{2590}( +)\u{258c}\n",
            "\n\u{2590} ls$1\u{258c}\n",
        ),
        ("rail", r"\n\u{258e}\n", "\n\u{258e} ls\n"),
    ] {
        let shown = shaped(name);
        let drafted = Regex::new(pat)
            .expect("re")
            .replace(&shown, draft)
            .into_owned();
        assert_ne!(drafted, shown, "{name}");
        assert!(parse_omp_prompt(&drafted).is_none(), "{name}");
    }

    let mut all_shapes: Vec<&str> = SHAPES.to_vec();
    all_shapes.push("band-minimal");
    for name in all_shapes {
        let with_output = format!(
            "{}\n Fixture output after the composer.\n",
            shaped(name).trim_end()
        );
        assert!(parse_omp_prompt(&with_output).is_none(), "{name}");
    }

    let box_frame_re =
        Regex::new(r"\n\u{256d}.*\u{256e}\n\u{2570}\u{2500} +\u{2500}\u{256f}").expect("re");
    for rows in [
        "\u{2503} \u{2b22} Shape fixture\n\u{2503}",
        "\u{256d}custom-extension\u{256e}\n\u{2570}\u{2500}   \u{2500}\u{256f}",
        "+not a frame\u{256e}\n\u{2570}\u{2500}   \u{2500}\u{256f}",
    ] {
        let other = box_frame_re
            .replace(&box_s, format!("\n{rows}"))
            .into_owned();
        assert_ne!(other, box_s, "{rows}");
        assert!(parse_omp_prompt(&other).is_none(), "{rows}");
    }

    let box_lines: Vec<&str> = box_s.trim_end().split('\n').collect();
    let panel = box_lines[..box_lines.len() - 2].join("\n");
    for tail in [
        "\u{276f}\nThis is later command output",
        "fixture@host:~/repo\n\u{2570}\u{2500}",
        "-rw-r--r-- 1 fixture fixture 0 notes\n\u{2570}\u{2500}",
        "-rw-r--r--\n\u{276f}",
        "-\n\u{276f}\n-",
        "-\n\n-",
    ] {
        assert!(
            parse_omp_prompt(&format!("{panel}\n{tail}\n")).is_none(),
            "{tail}"
        );
    }
}

// ===========================================================================
// describe("omp Ask over a status bar with a gap (#1644)")
// ===========================================================================

// Original: "keeps the card while the question waits above the gap and the status row"
#[test]
fn omp_ask_keeps_card_above_gap_and_status_row() {
    let gap_re = Regex::new(
        r"\u{256f}\n\n ?(?:[\u{280b}\u{2819}\u{2839}\u{2838}\u{283c}\u{2834}\u{2826}\u{2827}\u{2807}\u{280f}] \S+|\u{03c0}) \u{00b7} ",
    )
    .expect("re");
    for shape in ["rule", "field", "rail"] {
        let shown = gap_ask(shape);
        assert!(gap_re.is_match(&shown), "{shape}");
        let c = card(&shown).expect(shape);
        assert_eq!(
            c.question, "Which route should carry the fictional session?",
            "{shape}"
        );
        let opt_labels: Vec<&str> = c.options.iter().map(|o| o.label.as_str()).collect();
        assert_eq!(opt_labels, vec!["Local socket", "Remote relay"], "{shape}");
    }
}

// Original: "shows no card once output came between the panel and the status row"
#[test]
fn omp_ask_no_card_when_output_between_panel_and_status_row() {
    for shape in ["rule", "field", "rail"] {
        let shown = gap_ask(shape);
        let at = shown.rfind("\u{256f}\n\n").expect("gap") + "\u{256f}\n".len();
        let gapped = |rows: &str| format!("{}{rows}{}", &shown[..at], &shown[at + 1..]);
        assert_eq!(gapped("\n"), shown, "{shape}");
        assert!(
            parse_omp_prompt(&gapped(" Fixture output after the panel.\n")).is_none(),
            "{shape}"
        );
        assert!(parse_omp_prompt(&gapped("\n\n")).is_none(), "{shape}");
    }
}

// ===========================================================================
// describe("omp /handoff")
// ===========================================================================

// Original: "reads the generating status, with and without focus instructions, as a card that cancels with Esc"
#[test]
fn omp_handoff_reads_generating_status() {
    for width in ["wide", "narrow"] {
        for step in ["generating", "generating-args"] {
            let parsed =
                parse_omp_prompt(&screen(step, width)).unwrap_or_else(|| panic!("{step} {width}"));
            let p = parsed.public_prompt();
            assert_eq!(p.agent, "omp", "{step} {width}");
            assert_eq!(p.kind, PromptKind::Menu, "{step} {width}");
            assert_eq!(p.question, "Generating handoff…", "{step} {width}");
            assert_eq!(
                p.options,
                vec![InteractivePromptOption {
                    action: None,
                    label: "Cancel".to_string(),
                    description: None,
                    recommended: None,
                }],
                "{step} {width}"
            );
            assert!(!p.multi_select, "{step} {width}");
            assert_eq!(p.custom_option_index, None, "{step} {width}");
            let own = p.own_text.as_ref().expect("own_text");
            assert_eq!(own.title.as_ref().map(|t| t.key.as_str()), Some("Handoff"));
            assert_eq!(
                own.labels
                    .as_ref()
                    .and_then(|l| l.get("0"))
                    .map(|c| c.key.as_str()),
                Some("Cancel")
            );
            assert_eq!(
                steps(&parsed, 0),
                vec![key_step(key::ESCAPE)],
                "{step} {width}"
            );
        }
    }
}

// Original: "is answered by the omp-handoff reader, which reads the screen again before Esc"
#[test]
fn omp_handoff_reader_metadata() {
    let reader = readers()
        .into_iter()
        .find(|r| r.id == "omp-handoff")
        .expect("omp-handoff reader");
    assert_eq!(reader.reread, RereadMode::BeforeCommit);
    let ctx = ReaderContext {
        agent: "omp".to_string(),
        omo_ask: None,
        omo_trusted: true,
        omo_open: Vec::new(),
        sent: None,
        working: false,
    };
    let parsed = reader
        .parse(&screen("generating", "wide"), &ctx)
        .expect("handoff parsed");
    assert_eq!(parsed.responder, "omp-handoff");
}

// Original: "keeps one card while the spinner turns"
#[test]
fn omp_handoff_keeps_one_card_while_spinner_turns() {
    let shown = screen("generating", "wide");
    let turned = shown.replacen("⠙ Generating", "⠹ Generating", 1);
    assert_ne!(turned, shown);
    let p_turned = parse_omp_prompt(&turned).expect("turned");
    let p_shown = parse_omp_prompt(&shown).expect("shown");
    assert_eq!(p_turned.prompt.id, p_shown.prompt.id);
}

// Original: "shows no card before, after or without a handoff being written"
#[test]
fn omp_handoff_no_card_for_empty_cancelled_done() {
    for width in ["wide", "narrow"] {
        for step in ["empty", "cancelled", "done"] {
            assert!(
                parse_omp_prompt(&screen(step, width)).is_none(),
                "{step} {width}"
            );
        }
    }
}

// Original: "ignores the status line once anything but omp's status bar and editor follows it"
#[test]
fn omp_handoff_ignores_status_line_when_other_output_follows() {
    let shown = screen("generating", "wide");
    let re = Regex::new(r"(Generating handoff… \(⎋ to cancel\)\n)").expect("re");
    let moved = re
        .replace(&shown, "$1 Fixture answer for the handoff recording.\n")
        .into_owned();
    assert_ne!(moved, shown);
    assert!(parse_omp_prompt(&moved).is_none());
}
