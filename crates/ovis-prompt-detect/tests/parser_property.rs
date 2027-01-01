use ovis_prompt_detect::{parse_interactive_prompt, InteractivePrompt, PromptKind};

struct Lcg(u64);

impl Lcg {
    fn new(seed: u64) -> Self {
        Self(seed)
    }
    fn next_u64(&mut self) -> u64 {
        self.0 = self
            .0
            .wrapping_mul(6_364_136_223_846_793_005)
            .wrapping_add(1_442_695_040_888_963_407);
        self.0
    }
    fn range_usize(&mut self, min: usize, max: usize) -> usize {
        min + (self.next_u64() as usize) % (max - min + 1)
    }
    fn next_i32(&mut self) -> i32 {
        (self.next_u64() >> 32) as i32
    }
}

fn parse(agent: &str, screen: &str) -> Option<InteractivePrompt> {
    parse_interactive_prompt(agent, screen, None, false)
}

fn rule() -> String {
    "─".repeat(60)
}

fn claude_menu(value: usize, hint: &str, earlier: &str) -> String {
    let r = rule();
    [
        earlier,
        &r,
        " ☐ Setup",
        "",
        "│ Which setup?",
        "",
        &format!("❯ 1. Variant {value}"),
        "     Use the prepared script.",
        "  2. Manual setup",
        "  3. Type something.",
        &r,
        "  4. Chat about this",
        "",
        hint,
    ]
    .join("\n")
}

#[test]
fn unrelated_numbered_messages_above_claude_menu_cannot_supply_choices() {
    let mut rng = Lcg::new(517);
    for _ in 0..100 {
        let value = rng.range_usize(1, 99);
        let prior = rng.next_i32();
        let screen = claude_menu(
            value,
            "Enter to select · ↑/↓ to navigate · Esc to cancel",
            &format!("❯ 1. Prior request {prior}\n\n⏺ Already done.\n"),
        );
        let parsed = parse("claude", &screen).expect("should parse");
        let labels: Vec<&str> = parsed.options.iter().map(|o| o.label.as_str()).collect();
        assert_eq!(
            labels,
            vec![format!("Variant {value}"), "Manual setup".into()]
        );
    }
}

#[test]
fn wrap_in_claude_menu_navigation_hint_keeps_question_actionable() {
    let mut rng = Lcg::new(3422);
    let endings = [
        " · Esc to\ncancel",
        "\n· Esc to cancel",
        " · Esc\n  to cancel",
    ];
    for _ in 0..100 {
        let value = rng.range_usize(1, 99);
        let end = endings[rng.range_usize(0, endings.len() - 1)];
        let screen = claude_menu(
            value,
            &format!("Enter to select · ↑/↓ to navigate{end}"),
            "",
        );
        let parsed = parse("claude", &screen).expect("should parse");
        assert_eq!(parsed.kind, PromptKind::Question);
        let labels: Vec<&str> = parsed.options.iter().map(|o| o.label.as_str()).collect();
        assert_eq!(
            labels,
            vec![format!("Variant {value}"), "Manual setup".into()]
        );
    }
}

#[test]
fn aligned_claude_preview_panel_never_becomes_selectable_options() {
    let mut rng = Lcg::new(485);
    let r = rule();
    for _ in 0..100 {
        let value = rng.range_usize(1, 99);
        let column = rng.range_usize(24, 45);
        let row = |label: &str, preview: &str| {
            let char_len = label.chars().count();
            let pad = column.saturating_sub(char_len);
            format!("{label}{}{preview}", " ".repeat(pad))
        };
        let screen = [
            r.as_str(),
            "←  ☐ Layout  ☐ Features  ✔ Submit  →",
            "",
            "Which layout?",
            "",
            &row(&format!("❯ 1. Grid {value}"), "┌─────────────┐"),
            &row("  2. List │ wide", "│  A preview  │"),
            &row("", "│             │"),
            &row("", "└─────────────┘"),
            "",
            &row("", "Notes: press n to add notes"),
            "",
            r.as_str(),
            "  Chat about this",
            "",
            "Enter to select · ↑/↓ to navigate · n to add notes · Tab to switch questions · Esc to cancel",
        ]
        .join("\n");
        let parsed = parse("claude", &screen).expect("should parse");
        assert_eq!(parsed.options.len(), 2);
        assert_eq!(parsed.options[0].label, format!("Grid {value}"));
        assert_eq!(parsed.options[0].description, None);
        assert_eq!(parsed.options[1].label, "List │ wide");
        assert_eq!(parsed.options[1].description, None);
    }
}

#[test]
fn plan_stays_actionable_when_footer_wraps_inside_filename_extension() {
    let mut rng = Lcg::new(2737);
    let r = rule();
    let dash = "╌".repeat(60);
    for _ in 0..100 {
        let value = rng.range_usize(1, 99);
        let screen = [
            r.as_str(),
            "   Ready to code?",
            "",
            "   Here is Claude's plan:",
            dash.as_str(),
            &format!("   Plan: update file {value}"),
            "",
            "   1. Add a heading.",
            dash.as_str(),
            "",
            r.as_str(),
            "   Claude has written up a plan and is ready to execute. Would you like to proceed?",
            "",
            "   ❯ 1. Yes, and use auto mode",
            "     2. Yes, manually approve edits",
            "     3. Tell Claude what to change",
            "        shift+tab to approve with this feedback",
            "",
            &format!("   ctrl+g to edit in VS Code · ~/.claude/plans/plan-{value}.m"),
            "   d",
        ]
        .join("\n");
        let parsed = parse("claude", &screen).expect("should parse plan");
        assert_eq!(parsed.kind, PromptKind::Plan);
        assert!(parse("claude", &format!("{screen}\n⏺ Updated file")).is_none());
    }
}

#[test]
fn one_extension_status_row_under_pi_footer_leaves_dialog_options_intact() {
    let mut rng = Lcg::new(2639);
    let r = rule();
    for _ in 0..100 {
        let value = rng.range_usize(1, 99);
        let screen = [
            r.as_str(),
            "",
            " Which mode?",
            "",
            &format!(" → Mode {value}"),
            "   Leave unchanged",
            " ↑↓ navigate  enter select  escape/ctrl+c cancel",
            r.as_str(),
            r.as_str(),
            "/tmp/app",
            "0.0%/215k (auto)                      some-model • medium",
            &format!("worktree: main · usage {value}%"),
        ]
        .join("\n");
        let parsed = parse("pi", &screen).expect("should parse pi dialog");
        let labels: Vec<&str> = parsed.options.iter().map(|o| o.label.as_str()).collect();
        assert_eq!(
            labels,
            vec![format!("Mode {value}"), "Leave unchanged".into()]
        );
        assert!(parse("pi", &format!("{screen}\nSome later output\nMore output")).is_none());
    }
}
