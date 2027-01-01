use regex::Regex;

use ovis_pane_state::start_screen::{
    agy_start_screen_unused, codex_start_screen_unused, opencode_start_screen_unused,
    reads_start_screen, start_screen_metadata, ScreenMetadata,
};

const AGY: &str = concat!(
    "❯ agy\n",
    "\n",
    "       ▄▀▀▄         Antigravity CLI 1.4.4\n",
    "      ▀▀▀▀▀▀        user@example.test (Demo plan    )\n",
    "     ▀▀▀▀▀▀▀▀       Gemini 3.8 Flash (High)\n",
    "    ▄▀▀     ▀▀▄      /tmp/test-project\n",
    "   ▄▀▀       ▀▀▄\n",
    "\n",
    " ⚠ Warning\n",
    "  ⎿   \"Gemini 3.1 Pro (Low)\" is no longer available. Using \"Gemini 3.8 Flash (High)\".\n",
    "\n",
    " ────────────────────────────────────────\n",
    " >\n",
    " ────────────────────────────────────────\n",
    " ? for shortcuts   Gemini 3.8 Flash · high",
);

const CLAUDE: &str = concat!(
    " ▐▛███▛█   Claude Code v2.1.296\n",
    "▝▜██████▀  Haiku 5.5 · Claude Max\n",
    " ▝▝   ▝▝   ~/workspace/test-project\n",
    "────────────────────────────────────────\n",
    "❯ Try \"fix lint errors\"\n",
    "────────────────────────────────────────\n",
    "  ⏵⏵ auto mode on (shift+tab to cycle) · ← for agents",
);

const CODEX: &str = concat!(
    "  >_ OpenAI Codex (v0.162.1)\n",
    "     /tmp/test-project\n",
    "  permissions: YOLO mode\n",
    "  /model - choose what model and reasoning effort to use\n",
    "› Ask Codex to do anything\n",
    "  GPT-6-Luna medium fast · /tmp/test-project\n",
    "  ← for agents · ? for shortcuts",
);

fn pi_screen() -> String {
    let rule = "\u{2500}".repeat(80);
    format!(
        "{rule}\n\n{rule}\n~/code/project (main)\n0.0%/262k (auto)                                    zorro-davidau-3.8-flash-next \u{2022} xhigh"
    )
}

fn meta(model: Option<&str>, reasoning_effort: Option<&str>) -> ScreenMetadata {
    ScreenMetadata {
        model: model.map(str::to_string),
        reasoning_effort: reasoning_effort.map(str::to_string),
    }
}

#[test]
// Original: "reads Claude Code's model under its title, as the id its transcript records"
fn reads_claude_codes_model_under_its_title() {
    assert_eq!(
        start_screen_metadata("claude-transcript", CLAUDE),
        meta(Some("claude-haiku-5-5"), None)
    );
    assert_eq!(
        start_screen_metadata(
            "claude-transcript",
            &CLAUDE.replacen("Haiku 5.5", "Sonnet 5", 1)
        ),
        meta(Some("claude-sonnet-5"), None)
    );
}

#[test]
// Original: "names no Claude model it cannot give an id for certain"
fn names_no_claude_model_it_cannot_give_id_for_certain() {
    assert_eq!(
        start_screen_metadata(
            "claude-transcript",
            &CLAUDE.replacen("Haiku 5.5", "Opus 5.5 (1M context)", 1)
        )
        .model,
        None
    );
    assert_eq!(
        start_screen_metadata(
            "claude-transcript",
            &CLAUDE.replacen("Haiku 5.5", "Default", 1)
        )
        .model,
        None
    );
    assert_eq!(
        start_screen_metadata(
            "claude-transcript",
            "Accessing workspace\nIs this a project you created or one you trust?"
        )
        .model,
        None
    );
}

#[test]
// Original: "reads Codex's model and effort from the line under its composer"
fn reads_codexs_model_and_effort_from_line_under_composer() {
    assert_eq!(
        start_screen_metadata("codex-transcript", CODEX),
        meta(Some("gpt-6-luna"), Some("medium"))
    );
    assert_eq!(
        start_screen_metadata(
            "codex-transcript",
            &CODEX.replacen("GPT-6-Luna medium fast", "GPT-5.6 xhigh", 1)
        ),
        meta(Some("gpt-5.6"), Some("xhigh"))
    );
}

#[test]
// Original: "reads the model a custom provider names in Codex's footer, as written (#3263)"
fn reads_model_custom_provider_names_in_codexs_footer() {
    for (footer, model, effort) in [
        (
            "DeepSeek4.1flash(OpenCode) low fast",
            "DeepSeek4.1flash(OpenCode)",
            "low",
        ),
        ("gpt-6.1-terra high", "gpt-6.1-terra", "high"),
        ("opus5.5(AG) medium", "opus5.5(AG)", "medium"),
        ("qwen3-coder:30b xhigh", "qwen3-coder:30b", "xhigh"),
    ] {
        let screen = CODEX.replacen("GPT-6-Luna medium fast", footer, 1);
        assert_eq!(
            start_screen_metadata("codex-transcript", &screen),
            meta(Some(model), Some(effort))
        );
        assert!(codex_start_screen_unused(&screen));
    }
    assert_eq!(
        start_screen_metadata(
            "codex-transcript",
            &CODEX.replacen("GPT-6-Luna medium fast", "DeepSeek4.1flash(OpenCode)", 1)
        ),
        meta(None, None)
    );
    assert_eq!(
        start_screen_metadata(
            "codex-transcript",
            &CODEX.replacen("GPT-6-Luna medium fast", "some words high", 1)
        ),
        meta(None, None)
    );
    assert!(!codex_start_screen_unused(
        &CODEX
            .replacen(
                "GPT-6-Luna medium fast",
                "DeepSeek4.1flash(OpenCode) low",
                1
            )
            .replacen("  \u{2190} for agents \u{00b7} ? for shortcuts", "", 1)
    ));
}

#[test]
// Original: "reads Codex's start screen at Ultra reasoning effort, where the composer's mark is » (Codex 0.164 on)"
fn reads_codexs_start_screen_at_ultra_reasoning_effort() {
    let ultra = CODEX
        .replacen(
            "› Ask Codex to do anything",
            "» Ask Codex to do anything",
            1,
        )
        .replacen("GPT-6-Luna medium fast", "GPT-6-Sol ultra", 1);
    assert_eq!(
        start_screen_metadata("codex-transcript", &ultra),
        meta(Some("gpt-6-sol"), Some("ultra"))
    );
    assert!(codex_start_screen_unused(&ultra));
    assert!(codex_start_screen_unused(&ultra.replacen(
        "» Ask Codex to do anything",
        "» fix the\n  build",
        1
    )));
    assert!(!codex_start_screen_unused(&ultra.replacen(
        "» Ask",
        "› hello\n\n• Hi! What should we work on?\n\n» Ask",
        1
    )));
}

#[test]
// Original: "reads nothing of a Codex screen without its header or its status line"
fn reads_nothing_of_codex_screen_without_header_or_status_line() {
    assert_eq!(
        start_screen_metadata(
            "codex-transcript",
            "  GPT-6-Luna medium fast · /tmp/test-project"
        ),
        meta(None, None)
    );
    assert_eq!(
        start_screen_metadata(
            "codex-transcript",
            "  >_ OpenAI Codex (v0.162.1)\n  Trust this folder?\n› 1. Trust and continue"
        ),
        meta(None, None)
    );
}

#[test]
// Original: "takes the model only from the live footer, never from a quoted picker, a draft or a popup"
fn takes_model_only_from_live_footer_never_from_quoted_picker_draft_or_popup() {
    let header = "  >_ OpenAI Codex (v0.162.1)";
    let quoted = CODEX.replacen(
        header,
        &format!("{header}\n• Run /model. You will see:\n  Select Model\n  1. gpt-evil (current)"),
        1,
    );
    assert_eq!(
        start_screen_metadata("codex-transcript", &quoted),
        meta(Some("gpt-6-luna"), Some("medium"))
    );
    let draft = CODEX.replacen(
        "› Ask Codex to do anything",
        "› note\n  Select Model\n  1. gpt-typed (current)",
        1,
    );
    assert_eq!(
        start_screen_metadata("codex-transcript", &draft),
        meta(Some("gpt-6-luna"), Some("medium"))
    );
    let picker = [
        header,
        "  Select Model and Effort",
        "› 1. GPT-6.1-Sol (default) (current)",
        "  2. GPT-6-Astra",
        "  Press enter to select · esc to go back",
    ]
    .join("\n");
    assert_eq!(
        start_screen_metadata("codex-transcript", &picker),
        meta(None, None)
    );
    assert_eq!(
        start_screen_metadata(
            "codex-transcript",
            &format!("{header}\n  GPT-6-Sol high · /tmp/project")
        ),
        meta(None, None)
    );
}

#[test]
// Original: "tells a Codex start screen with nothing said yet from one with a conversation"
fn tells_codex_start_screen_unused_from_one_with_conversation() {
    let header = "  >_ OpenAI Codex (v0.162.1)";
    assert!(codex_start_screen_unused(CODEX));
    assert!(codex_start_screen_unused(&CODEX.replacen(
        "\u{203a} Ask Codex to do anything",
        "\u{203a} fix the\n  build",
        1
    )));
    let said = |cells: &str| {
        CODEX.replacen(
            "\u{203a} Ask Codex to do anything",
            &format!("{cells}\n\n\u{203a} Ask Codex to do anything"),
            1,
        )
    };
    assert!(!codex_start_screen_unused(&said(
        "\u{203a} hello\n\n\u{2022} Hi! What should we work on?"
    )));
    assert!(!codex_start_screen_unused(&said("\u{203a} hello")));
    assert!(!codex_start_screen_unused(&said(
        "\u{25a0} stream disconnected before completion"
    )));
    assert!(!codex_start_screen_unused(&CODEX.replacen(
        header,
        &format!("{header}\n\u{2022} Explored\n  \u{2514} Read app.ts"),
        1
    )));
    assert!(!codex_start_screen_unused(&CODEX.replacen(header, "", 1)));
    assert!(!codex_start_screen_unused(&CODEX.replacen(
        "  \u{2190} for agents \u{00b7} ? for shortcuts",
        "",
        1
    )));
    assert!(!codex_start_screen_unused(
        &[
            header,
            "  Select Model and Effort",
            "\u{203a} 1. GPT-6.1-Sol (default) (current)",
        ]
        .join("\n")
    ));
    assert!(!codex_start_screen_unused(&format!(
        "\u{203a} hello\n\n\u{2022} Hi there\n\n{CODEX}"
    )));
    assert!(!codex_start_screen_unused(&CODEX.replacen(
        header,
        "  the tail of an answer\n\u{2022} OpenAI Codex (v0.163.0)",
        1
    )));
    assert!(codex_start_screen_unused(&CODEX.replacen(
        header,
        "\u{2502} >_ OpenAI Codex (v0.163.0) \u{2502}",
        1
    )));
}

#[test]
// Original: "tells an Agy start screen with nothing said yet from one with a conversation or an open panel"
fn tells_agy_start_screen_unused_from_one_with_conversation_or_open_panel() {
    assert!(agy_start_screen_unused(AGY));
    let narrow = [
        "❯ agy",
        "       ▄▀▀▄",
        "      ▀▀▀▀▀▀",
        "   Antigravity CLI 1.4.4",
        "   user@example.test (Demo plan    )",
        "   Gemini 3.8 Flash (High)",
        "   /tmp/test-project",
        " ────────────────────────────────────────",
        " > fix the",
        "   build",
        " ────────────────────────────────────────",
        " ? for shortcuts   Gemini 3.8 Flash · high",
    ]
    .join("\n");
    assert!(agy_start_screen_unused(&narrow));
    let said = |cells: &str| {
        AGY.replacen(
            " ────────────────────────────────────────\n >",
            &format!("{cells}\n\n ────────────────────────────────────────\n >"),
            1,
        )
    };
    assert!(!agy_start_screen_unused(&said(
        " > hello\n\n ✦ Hi! How can I help?"
    )));
    assert!(!agy_start_screen_unused(&said(
        " > /model\n  ⎿   Exited /model command"
    )));
    assert!(!agy_start_screen_unused(&said(" ● Read(README.md)")));
    assert!(!agy_start_screen_unused(&format!("{AGY}\n Switch Model")));
    assert!(!agy_start_screen_unused(&AGY.replacen(
        " ? for shortcuts   Gemini 3.8 Flash · high",
        " Code Search:\n ? for shortcuts   Gemini 3.8 Flash · high",
        1
    )));
    assert!(!agy_start_screen_unused(&AGY.replacen(
        "       ▄▀▀▄         Antigravity CLI 1.4.4",
        "",
        1
    )));
    assert!(!agy_start_screen_unused(&format!(
        " > hello\n\n ✦ Hi there\n\n{AGY}"
    )));
}

#[test]
// Original: "tells OpenCode's home screen, which shows no session, from a session's screen or one drawn over"
fn tells_opencode_home_screen_from_session_screen_or_drawn_over() {
    let home = include_str!("fixtures/opencode-home-2.2.2-wide.txt");
    let narrow = include_str!("fixtures/opencode-home-2.2.2-narrow.txt");
    let session = include_str!("fixtures/opencode-session-2.2.2.txt");
    let autocomplete = include_str!("fixtures/opencode-autocomplete-2.0.32-skill-wide.txt");

    assert!(opencode_start_screen_unused(home));
    assert!(opencode_start_screen_unused(narrow));
    assert!(opencode_start_screen_unused(&home.replacen(
        "Ask anything\u{2026} \"Fix broken tests\"",
        "fix the build",
        1
    )));
    assert!(opencode_start_screen_unused(&home.replacen(
        "/update to install v2.3.0",
        "",
        1
    )));
    assert!(!opencode_start_screen_unused(session));
    assert!(!opencode_start_screen_unused(autocomplete));
    assert!(!opencode_start_screen_unused(&format!("hello\n{home}")));
    assert!(!opencode_start_screen_unused(&home.replacen(
        "2.2.2",
        "\u{250c} Sessions \u{2510}",
        1
    )));
    let bottom_re = Regex::new("\u{2579}\u{2580}+").expect("valid regex");
    assert!(!opencode_start_screen_unused(&bottom_re.replace(home, "")));
    let bar_re = Regex::new("(?m)^ *\u{2503}.*$").expect("valid regex");
    assert!(!opencode_start_screen_unused(&bar_re.replace_all(home, "")));
}

#[test]
// Original: "reads Antigravity's status row with the background tasks marker 1.5.24 appends"
fn reads_antigravity_status_row_with_background_tasks_marker() {
    let tasks = AGY.replacen(
        "? for shortcuts   Gemini 3.8 Flash · high",
        "esc to cancel          auto · Gemini 4 Neon · high · 1 task(s) · /tasks",
        1,
    );
    assert_eq!(
        start_screen_metadata("agy-transcript", &tasks),
        meta(Some("Gemini 4 Neon"), Some("high"))
    );
    let three = AGY.replacen(
        "Gemini 3.8 Flash · high",
        "Gemini 3.8 Flash · high · 3 task(s) · /tasks",
        1,
    );
    assert_eq!(
        start_screen_metadata("agy-transcript", &three),
        meta(Some("Gemini 3.8 Flash"), Some("high"))
    );
    let crlf = AGY.replacen(
        "? for shortcuts   Gemini 3.8 Flash · high",
        "esc to cancel          auto · Gemini 4 Neon · high · 1 task(s) · /tasks\r",
        1,
    );
    assert_eq!(
        start_screen_metadata("agy-transcript", &crlf),
        meta(Some("Gemini 4 Neon"), Some("high"))
    );
}

#[test]
// Original: "reads Antigravity's status row, the display name and effort, not the banner"
fn reads_antigravity_status_row_not_banner() {
    assert_eq!(
        start_screen_metadata("agy-transcript", AGY),
        meta(Some("Gemini 3.8 Flash"), Some("high"))
    );
    let working = AGY.replacen(
        "? for shortcuts   Gemini 3.8 Flash · high",
        "esc to cancel          Gemini 3.8 Flash · high",
        1,
    );
    assert_eq!(
        start_screen_metadata("agy-transcript", &working),
        meta(Some("Gemini 3.8 Flash"), Some("high"))
    );
    let panel = AGY.replacen(
        "? for shortcuts   Gemini 3.8 Flash · high",
        "                 Gemini 3.8 Flash · high",
        1,
    );
    assert_eq!(
        start_screen_metadata("agy-transcript", &panel),
        meta(Some("Gemini 3.8 Flash"), Some("high"))
    );
    let mode = AGY.replacen(
        "Gemini 3.8 Flash · high",
        "auto · Gemini 4 Hydrogen · medium",
        1,
    );
    assert_eq!(
        start_screen_metadata("agy-transcript", &mode),
        meta(Some("Gemini 4 Hydrogen"), Some("medium"))
    );
    let hyphenated = AGY.replacen(
        "Gemini 3.8 Flash · high",
        "accept-edits · Gemini 4 Neon · medium",
        1,
    );
    assert_eq!(
        start_screen_metadata("agy-transcript", &hyphenated),
        meta(Some("Gemini 4 Neon"), Some("medium"))
    );
    let two_words = AGY.replacen(
        "Gemini 3.8 Flash · high",
        "test cases · Release notes · high",
        1,
    );
    assert_eq!(
        start_screen_metadata("agy-transcript", &two_words),
        meta(None, None)
    );
    assert_eq!(
        start_screen_metadata(
            "agy-transcript",
            &AGY.replacen(
                "? for shortcuts   Gemini 3.8 Flash · high",
                "? for shortcuts",
                1
            )
        ),
        meta(None, None)
    );
    assert_eq!(
        start_screen_metadata(
            "agy-transcript",
            &AGY.replacen(
                "? for shortcuts   Gemini 3.8 Flash · high",
                "Switch Model\n> Gemini 3.1 Pro (Low)",
                1
            )
        ),
        meta(None, None)
    );
}

#[test]
// Original: "reads Pi's model id and thinking level from its footer's stats row"
fn reads_pis_model_id_and_thinking_level_from_footers_stats_row() {
    let pi = pi_screen();
    assert_eq!(
        start_screen_metadata("pi-transcript", &pi),
        meta(Some("zorro-davidau-3.8-flash-next"), Some("xhigh"))
    );
    assert_eq!(
        start_screen_metadata(
            "pi-transcript",
            &pi.replacen("zorro", "(openrouter) zorro", 1)
        ),
        meta(Some("zorro-davidau-3.8-flash-next"), Some("xhigh"))
    );
    assert_eq!(
        start_screen_metadata(
            "pi-transcript",
            &pi.replacen("\u{2022} xhigh", "\u{2022} thinking off", 1)
        ),
        meta(Some("zorro-davidau-3.8-flash-next"), Some("off"))
    );
    assert_eq!(
        start_screen_metadata("pi-transcript", &pi.replacen(" \u{2022} xhigh", "", 1)),
        meta(Some("zorro-davidau-3.8-flash-next"), None)
    );
    assert_eq!(
        start_screen_metadata(
            "pi-transcript",
            &pi.replacen("0.0%/262k (auto)", "?/1.0M", 1)
        ),
        meta(Some("zorro-davidau-3.8-flash-next"), Some("xhigh"))
    );
}

#[test]
// Original: "names no Pi model without one, or from a line that is not its footer"
fn names_no_pi_model_without_one_or_from_non_footer() {
    let pi = pi_screen();
    assert_eq!(
        start_screen_metadata(
            "pi-transcript",
            &pi.replacen("zorro-davidau-3.8-flash-next \u{2022} xhigh", "no-model", 1)
        ),
        meta(None, None)
    );
    assert_eq!(
        start_screen_metadata(
            "pi-transcript",
            "about 50% of the 262k window is used by model-x"
        ),
        meta(None, None)
    );
    assert_eq!(
        start_screen_metadata(
            "pi-transcript",
            "~\n0.0%/262k (auto)  claude-sonnet-4-5-2025"
        ),
        meta(None, None)
    );
}

#[test]
// Original: "reads only the agents whose screen it knows"
fn reads_only_agents_whose_screen_it_knows() {
    assert!(reads_start_screen("codex-transcript"));
    assert!(!reads_start_screen("opencode-transcript"));
    assert_eq!(
        start_screen_metadata("omo-transcript", CODEX),
        meta(None, None)
    );
    assert_eq!(
        start_screen_metadata("claude-transcript", CODEX),
        meta(None, None)
    );
}
