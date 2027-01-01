use std::collections::HashMap;

use indexmap::IndexMap;
use ovis_dialogs_omp_form::omp_ask::OmpAskCall;
use ovis_opencode_core::opencode_prompt::OpenCodePermissionRequest;
use ovis_outcome::SlashCommand;
use ovis_pane_state::{HerdrPane, SessionSnapshot};
use ovis_prompt_detect::{
    claude_clearable_draft, claude_input_box_content, claude_input_draft, claude_input_empty,
    codex_questions_collapsed, is_supported_engine, parse_claude_suggestion, parse_fallback_prompt,
    parse_interactive_prompt, parse_omp_suggestion, parse_prompt_full, pi_lists_template,
    pi_runs_command, read_known_prompt, read_prompt, shown_prompt_text, validate_supported_engine,
    wait_status, waiting_card, waiting_kind_of, with_plan_file, InteractivePrompt, OmpLookups,
    OmpTranscriptResult, OpenCodePendingResult, OpenCodePromptState, PromptDetectError,
    PromptDetectHost, PromptKind, PromptTracker, ReadKnownOptions, SettleMode, WaitingCardOutcome,
    WaitingKind, SUPPORTED_ENGINES,
};

fn parse(agent: &str, screen: &str) -> Option<InteractivePrompt> {
    parse_interactive_prompt(agent, screen, None, false)
}

fn labels(prompt: &InteractivePrompt) -> Vec<&str> {
    prompt.options.iter().map(|o| o.label.as_str()).collect()
}

fn make_pane(pane_id: &str, agent: &str, status: &str) -> HerdrPane {
    serde_json::from_value(serde_json::json!({
        "pane_id": pane_id,
        "agent": agent,
        "agent_status": status,
        "cwd": "/work"
    }))
    .expect("valid HerdrPane json")
}

fn strip_ansi(ansi: &str) -> String {
    let mut out = String::with_capacity(ansi.len());
    let mut chars = ansi.chars().peekable();
    while let Some(c) = chars.next() {
        if c == '\u{1b}' && chars.peek() == Some(&'[') {
            chars.next();
            for ch in chars.by_ref() {
                if ('@'..='~').contains(&ch) {
                    break;
                }
            }
        } else {
            out.push(c);
        }
    }
    out
}

#[derive(Default)]
struct MockHost {
    panes: Vec<HerdrPane>,
    screens: HashMap<String, String>,
    omp_asks: Vec<OmpAskCall>,
    opencode_pending: OpenCodePendingResult,
    titles: HashMap<String, String>,
}

impl PromptDetectHost for MockHost {
    fn snapshot(&mut self) -> Result<SessionSnapshot, PromptDetectError> {
        Ok(SessionSnapshot {
            agents: Vec::new(),
            panes: self.panes.clone(),
        })
    }

    fn live_screen(&mut self, pane_id: &str) -> Result<String, PromptDetectError> {
        self.screens
            .get(pane_id)
            .cloned()
            .ok_or_else(|| PromptDetectError::PaneNotFound(pane_id.to_owned()))
    }

    fn opencode_pending(
        &mut self,
        _pane_id: &str,
        _session_id: &str,
    ) -> Result<OpenCodePendingResult, PromptDetectError> {
        Ok(self.opencode_pending.clone())
    }

    fn omp_transcript_asks(
        &mut self,
        _pane_id: &str,
        _cwd: &str,
    ) -> Result<OmpTranscriptResult, PromptDetectError> {
        if self.omp_asks.is_empty() {
            Ok(OmpTranscriptResult::ConversationNotStarted)
        } else {
            Ok(OmpTranscriptResult::Found {
                path: "/tmp/omp-session.jsonl".to_owned(),
                open: self.omp_asks.clone(),
            })
        }
    }

    fn terminal_title(&self, pane_id: &str) -> Option<&str> {
        self.titles.get(pane_id).map(String::as_str)
    }

    fn is_windows(&self) -> bool {
        true
    }
}

#[test]
fn supported_engines_enforce_retained_d083_allowlist() {
    assert_eq!(SUPPORTED_ENGINES.len(), 13);
    for engine in [
        "agy", "claude", "codex", "copilot", "devin", "gemini", "grok", "kimi", "muse", "omp",
        "opencode", "pi", "zcode",
    ] {
        assert!(is_supported_engine(engine), "{engine} must be supported");
        assert!(validate_supported_engine(engine).is_ok());
    }

    for pruned in [
        "omo", "omo-asks", "kiro", "cmd", "letta", "dsh", "gjc", "hermes",
    ] {
        assert!(!is_supported_engine(pruned), "{pruned} must be pruned");
        assert!(matches!(
            validate_supported_engine(pruned),
            Err(PromptDetectError::UnsupportedEngine(_))
        ));
    }
}

#[test]
fn invalidates_codex_approvals_when_command_changes_including_beyond_cap() {
    let screen = |command: &str, second_selected: bool| {
        format!(
            "\nWould you like to run the following command?\n{command}\n{} 1. Yes, proceed\n{} 2. No, cancel\nPress enter to confirm or esc to cancel\n",
            if second_selected { " " } else { "›" },
            if second_selected { "›" } else { " " }
        )
    };
    let first = parse("codex", &screen("echo first", false)).expect("codex approval should parse");
    let second =
        parse("codex", &screen("echo second", false)).expect("codex approval should parse");
    let moved = parse("codex", &screen("echo first", true)).expect("codex approval should parse");
    assert_ne!(second.id, first.id);
    assert_eq!(moved.id, first.id);

    let prefix = "x".repeat(12_010);
    let long_a = parse("codex", &screen(&format!("{prefix}a"), false)).expect("long a");
    let long_b = parse("codex", &screen(&format!("{prefix}b"), false)).expect("long b");
    assert_ne!(long_a.id, long_b.id);
}

#[test]
fn parses_claude_questions_approvals_and_plans() {
    let question_screen = r#"
☐ Dataset

Which evaluation dataset should we use?

❯ 1. LM-O
     Occlusion benchmark.
  2. YCB-V
     Household objects.
  3. T-LESS
     Texture-less objects.
  4. Type something.
────────────────────────────
  5. Chat about this

Enter to select · ↑/↓ to navigate · Esc to cancel
"#;
    let question = parse("claude", question_screen).expect("claude question");
    assert_eq!(question.agent, "claude");
    assert_eq!(question.kind, PromptKind::Question);
    assert_eq!(question.title, "Dataset");
    assert_eq!(question.question, "Which evaluation dataset should we use?");
    assert!(!question.multi_select);
    assert_eq!(question.custom_option_index, Some(3));
    assert_eq!(labels(&question), vec!["LM-O", "YCB-V", "T-LESS"]);
    assert_eq!(
        question.options[0].description.as_deref(),
        Some("Occlusion benchmark.")
    );
    assert_eq!(
        parse("claude", question_screen).expect("repeat").id,
        question.id
    );

    let approval_screen = r#"
Bash command

  curl -I https://example.com
  Fetch HTTP headers.

This command requires approval

Do you want to proceed?
❯ 1. Yes
  2. Yes, and don’t ask again for: curl *
  3. No

Esc to cancel · Tab to amend · ctrl+e to explain
"#;
    let approval = parse("claude", approval_screen).expect("claude approval");
    assert_eq!(approval.kind, PromptKind::Approval);
    assert_eq!(approval.title, "Fetch HTTP headers.");
    assert_eq!(
        labels(&approval),
        vec!["Yes", "Yes, and don’t ask again for: curl *", "No"]
    );

    let plan_screen = r#"
Ready to code?

Here is Claude's plan:
Add a heading to the README file.

Claude has written up a plan and is ready to execute. Would you like to proceed?

❯ 1. Yes, auto-accept edits
  2. Yes, manually approve edits
  3. No, refine with Ultraplan on Claude Code on the web
  4. Tell Claude what to change
     shift+tab to approve with this feedback
"#;
    let plan = parse("claude", plan_screen).expect("claude plan");
    assert_eq!(plan.kind, PromptKind::Plan);
    assert_eq!(plan.title, "Ready to code?");
    assert_eq!(plan.custom_option_index, Some(3));
    assert!(plan.body.as_deref().unwrap_or("").contains("Add a heading"));
}

#[test]
fn parses_omp_single_multi_approval_and_descriptions() {
    let single = parse(
        "omp",
        r#"
╭─ Ask ───────────────────╮
│ Which target?           │
├─────────────────────────┤
│❯ ○ Jetson Orin         │
│  ○ RK3588               │
│  ○ Other (type your own)│
├─────────────────────────┤
│ Enter select · n note · ↑/↓ move · Esc cancel
╰─────────────────────────╯
"#,
    )
    .expect("omp single");
    assert_eq!(single.kind, PromptKind::Question);
    assert_eq!(single.question, "Which target?");
    assert_eq!(single.custom_option_index, Some(2));
    assert_eq!(labels(&single), vec!["Jetson Orin", "RK3588"]);

    let multi = parse(
        "omp",
        r#"
╭─ Ask ───────────────────╮
│ Which checks?           │
├─────────────────────────┤
│❯ ☐ Lint                │
│  ☐ Tests                │
│  ☐ Build                │
│  ☐ Other (type your own)│
├─────────────────────────┤
│ Space/Enter toggle · n note · ↑/↓ move · Tab/←/→ · Esc cancel
╰─────────────────────────╯
"#,
    )
    .expect("omp multi");
    assert_eq!(multi.kind, PromptKind::Question);
    assert_eq!(multi.title, "Multiple choice");
    assert!(multi.multi_select);
    assert_eq!(multi.custom_option_index, None);

    let approval = parse(
        "omp",
        r#"
╭─ Permission ────────────╮
│ Allow tool: bash        │
│ curl -I example.com     │
│❯ Approve               │
│  Deny                  │
╰─────────────────────────╯
"#,
    )
    .expect("omp approval");
    assert_eq!(approval.kind, PromptKind::Approval);
    assert_eq!(labels(&approval), vec!["Approve", "Deny"]);

    let desc = parse(
        "omp",
        r#"
╭─ Ask ───────────────────────────╮
│ Which deployment target?       │
├────────────────────────────────┤
│❯ ○ ARM server                   │
│      Runs on the lab machine     │
│  ○ x86 runner                   │
│      ○ supports the hosted runner│
│      for Linux builds            │
│  ○ Other (type your own)        │
├────────────────────────────────┤
│ ⏎ select · n note · ↑/↓ move · ⎋ cancel │
╰────────────────────────────────╯
"#,
    )
    .expect("omp descriptions");
    assert_eq!(desc.options.len(), 2);
    assert_eq!(
        desc.options[0].description.as_deref(),
        Some("Runs on the lab machine")
    );
    assert_eq!(
        desc.options[1].description.as_deref(),
        Some("○ supports the hosted runner for Linux builds")
    );
}

#[test]
fn detects_codex_collapsed_question_queue() {
    let collapsed = "\n• WAITING\n• Queued follow-up inputs\n  ? 2 questions · 8s\n    alt+↑ to answer\n› Ask Codex to do anything\n  GPT-6-Sol xhigh · ~/lab · Context 97% left\n";
    assert!(codex_questions_collapsed(collapsed));
    assert!(!codex_questions_collapsed("› Ask Codex to do anything\n"));
}

#[test]
fn parses_claude_suggestions_and_draft_detection() {
    let rule = format!(
        "\u{1b}[0m\u{1b}[38;2;136;136;136m{}\u{1b}[0m",
        "─".repeat(60)
    );
    let screen = |input: &str, below: &str| {
        [
            "\u{1b}[0m\u{1b}[38;2;255;255;255m● \u{1b}[0m표본 수집이 끝나면 알림이 오도록 걸어 두었습니다.",
            "",
            "\u{1b}[0m\u{1b}[38;2;153;153;153m✻ Worked for 2m 14s · done 오후 4:16\u{1b}[0m",
            &rule,
            input,
            below,
            "  \u{1b}[0m\u{1b}[38;5;6m[Opus 5.5 (1M context)]\u{1b}[0m",
            "  \u{1b}[0m\u{1b}[38;2;255;107;128m⏵⏵ bypass permissions on\u{1b}[0m",
        ]
        .join("\r\n")
    };

    assert_eq!(
        parse_claude_suggestion(&screen(
            "❯\u{00a0}\u{1b}[0m\u{1b}[2m아직 진행중이야?\u{1b}[0m",
            &rule
        )),
        Some("아직 진행중이야?".to_owned())
    );
    assert_eq!(
        parse_claude_suggestion(&screen(
            "❯ \u{1b}[2;38;5;8mrun the tests again\u{1b}[0m",
            &rule
        )),
        Some("run the tests again".to_owned())
    );
    assert_eq!(
        parse_claude_suggestion(&screen(
            "❯ \u{1b}[7mr\u{1b}[27m\u{1b}[2mun the tests\u{1b}[22m",
            &rule
        )),
        Some("run the tests".to_owned())
    );
    assert_eq!(
        parse_claude_suggestion(&screen("❯\u{00a0}아직 진행중이야?", &rule)),
        None
    );
    assert_eq!(
        parse_claude_suggestion(&screen(
            "❯ \u{1b}[2mTry \"how does <filepath> work?\"\u{1b}[0m",
            &rule
        )),
        None
    );
    assert_eq!(
        parse_claude_suggestion(&screen(
            "❯ \u{1b}[38;2;153;153;153mnot a suggestion\u{1b}[0m",
            &rule
        )),
        None
    );

    let draft_check = |ansi: &str| claude_input_draft(&strip_ansi(ansi), Some(ansi));
    assert!(draft_check(&screen("❯\u{00a0}아직 진행중이야?", &rule)));
    assert!(draft_check(&screen("❯ \u{1b}[7mr\u{1b}[27mun", &rule)));
    assert!(draft_check(&screen(
        "❯ \u{1b}[2m[Pasted text #1 +12 lines]\u{1b}[0m",
        &rule
    )));
    assert!(!draft_check(&screen(
        "❯\u{00a0}\u{1b}[0m\u{1b}[2m아직 진행중이야?\u{1b}[0m",
        &rule
    )));
    assert!(!draft_check(&screen("❯\u{00a0}", &rule)));

    // NO_COLOR tip is not a draft
    let plain_rule = "─".repeat(60);
    let tip = [
        "",
        plain_rule.as_str(),
        "❯ Try \"how does <filepath> work?\"",
        plain_rule.as_str(),
        "  ⏵⏵ auto mode on",
    ]
    .join("\r\n");
    assert!(!claude_input_draft(&strip_ansi(&tip), Some(&tip)));
    assert!(claude_input_empty(&strip_ansi(&tip), Some(&tip)));
    assert_eq!(claude_clearable_draft(&strip_ansi(&tip), Some(&tip)), None);
    assert_eq!(
        claude_input_box_content(&format!("{plain_rule}\n❯ hello world\n{plain_rule}\n")),
        Some("❯ hello world".to_owned())
    );
}

#[test]
fn parses_omp_suggestions_correctly() {
    let rule = "─".repeat(40);
    let ansi = [
        rule.as_str(),
        "❯ \u{1b}[38;2;108;112;134mcheck the build log\u{1b}[0m",
        rule.as_str(),
    ]
    .join("\n");
    assert_eq!(
        parse_omp_suggestion(&ansi),
        Some("check the build log".to_owned())
    );
    assert_eq!(
        parse_omp_suggestion(&format!("{rule}\n❯ normal typed text\n{rule}")),
        None
    );
}

#[test]
fn parses_fallback_prompt_numbered_and_unnumbered() {
    let numbered = parse_fallback_prompt(
        "claude",
        r#"
 Apply these 3 file changes?
 src/a.ts, src/b.ts, src/c.ts

 › 1. Apply all
   2. Review each
   3. Discard

 ↵ choose · esc back
"#,
    );
    assert_eq!(numbered.kind, PromptKind::Menu);
    assert_eq!(numbered.fallback, Some(true));
    assert_eq!(numbered.question, "src/a.ts, src/b.ts, src/c.ts");
    assert_eq!(
        numbered.body.as_deref(),
        Some("Apply these 3 file changes?")
    );
    assert_eq!(
        labels(&numbered),
        vec!["Apply all", "Review each", "Discard", "Enter", "Esc"]
    );

    let line_prompt = parse_fallback_prompt(
        "codex",
        "Pick a profile:\n1. Work\n2. Home\n\nEnter a number >\n",
    );
    assert_eq!(line_prompt.kind, PromptKind::Menu);
    assert_eq!(line_prompt.fallback, Some(true));
    assert_eq!(labels(&line_prompt), vec!["Work", "Home", "Enter", "Esc"]);
}

#[test]
fn pi_runs_command_and_template_detection_match_semantics() {
    let builtins: Vec<SlashCommand> = serde_json::from_value(serde_json::json!([
        { "name": "model", "description": "Switch model", "source": "builtin", "forms": [{ "match": "other", "interaction": "none" }] },
        { "name": "thinking", "description": "Thinking level", "source": "builtin", "forms": [{ "match": "other", "interaction": "none" }] },
        { "name": "compact", "description": "Compact", "source": "builtin", "forms": [{ "match": "other", "interaction": "none" }] },
        { "name": "new", "description": "New session", "source": "builtin", "forms": [{ "match": "bare", "interaction": "none" }] },
        { "name": "settings", "description": "Settings", "source": "builtin", "forms": [{ "match": "bare", "interaction": "none" }] },
        { "name": "debug", "description": "Debug", "source": "builtin", "forms": [{ "match": "bare", "interaction": "none" }] },
        { "name": "arminsayshi", "description": "Hi", "source": "builtin", "forms": [{ "match": "bare", "interaction": "none" }] },
        { "name": "dementedelves", "description": "Elves", "source": "builtin", "forms": [{ "match": "bare", "interaction": "none" }] }
    ]))
    .expect("valid pi builtins");

    assert!(pi_runs_command("/model", &builtins));
    assert!(pi_runs_command("  /thinking high", &builtins));
    assert!(!pi_runs_command("/Model", &builtins));
    assert!(!pi_runs_command("/not-a-pi-command", &builtins));
    assert!(!pi_runs_command(
        "/home/me/file.png what is this",
        &builtins
    ));
    assert!(!pi_runs_command("switch with /model", &builtins));
    assert!(pi_runs_command("/debug", &builtins));
    assert!(pi_runs_command("/arminsayshi", &builtins));
    assert!(pi_runs_command("/dementedelves", &builtins));
    assert!(!pi_runs_command("/debug this", &builtins));

    assert!(pi_runs_command("/compact focus on the parser", &builtins));
    assert!(pi_runs_command("/model sonnet ", &builtins));
    assert!(pi_runs_command("/model\tsonnet", &builtins));
    assert!(!pi_runs_command("/new please", &builtins));
    assert!(!pi_runs_command("/settings foo", &builtins));
    assert!(!pi_runs_command("/model\nwhich one is best?", &builtins));

    assert!(pi_runs_command("!git status", &builtins));
    assert!(pi_runs_command(" !! ls", &builtins));
    assert!(!pi_runs_command("!", &builtins));
    assert!(!pi_runs_command("!!", &builtins));
    assert!(!pi_runs_command("wow!", &builtins));

    let cmds: Vec<SlashCommand> = serde_json::from_value(serde_json::json!([
        { "name": "skill:commit", "description": "Commit", "source": "skill" },
        { "name": "review", "description": "Review", "source": "user" }
    ]))
    .expect("valid SlashCommand json");
    assert!(!pi_runs_command("/skill:commit and push", &cmds));
    assert!(!pi_runs_command("/review", &cmds));
    assert!(!pi_runs_command("/review\nthe parser", &cmds));
    assert!(pi_lists_template("/review\nthe parser", Some(&cmds)));
    assert!(!pi_lists_template("/skill:commit and push", Some(&cmds)));
    assert!(!pi_lists_template("/commit", Some(&cmds)));
}

#[test]
fn waiting_kind_wait_status_and_plan_file_binding() {
    let approval_parsed = parse_prompt_full(
        "claude",
        r#"
Bash command

  curl -I https://example.com
  Fetch HTTP headers.

This command requires approval

Do you want to proceed?
❯ 1. Yes
  2. Yes, and don’t ask again for: curl *
  3. No

Esc to cancel · Tab to amend · ctrl+e to explain
"#,
        None,
        false,
    )
    .expect("claude approval");
    assert_eq!(
        waiting_kind_of(&approval_parsed),
        Some(WaitingKind::Permission)
    );

    let question_parsed = parse_prompt_full(
        "claude",
        r#"
☐ Dataset

Which dataset?

❯ 1. LM-O
  2. YCB-V
  3. Type something.
────────────────────────────
  4. Chat about this

Enter to select · ↑/↓ to navigate · Esc to cancel
"#,
        None,
        false,
    )
    .expect("claude question");
    assert_eq!(
        waiting_kind_of(&question_parsed),
        Some(WaitingKind::Question)
    );

    assert_eq!(wait_status("claude", "idle", None), "idle");
    assert_eq!(wait_status("claude", "blocked", None), "blocked");

    let plan_parsed = parse_prompt_full(
        "claude",
        r#"
Ready to code?

Here is Claude's plan:
Short summary

Claude has written up a plan and is ready to execute. Would you like to proceed?

❯ 1. Yes, auto-accept edits
  2. Yes, manually approve edits
  3. Tell Claude what to change
     shift+tab to approve with this feedback
"#,
        None,
        false,
    )
    .expect("claude plan");
    let augmented = with_plan_file(
        plan_parsed.prompt.clone(),
        &plan_parsed,
        "# Full Plan\n\n1. Step one\n2. Step two\n",
        "/tmp/plan.md",
    );
    assert!(augmented
        .body
        .as_deref()
        .unwrap_or("")
        .contains("# Full Plan"));
}

#[test]
fn host_driven_read_prompt_shown_prompt_text_and_waiting_card() {
    let pi_pane = make_pane("w-pi:p1", "pi", "idle");
    let claude_pane = make_pane("cl-1", "claude", "waiting");
    let oc_pane = make_pane("oc-1", "opencode", "waiting");
    let omp_pane = make_pane("omp-1", "omp", "waiting");

    let rule = "─".repeat(60);
    let claude_screen = format!(
        "{rule}\n ☐ Choice\n\nPick one?\n\n❯ 1. Alpha\n  2. Beta\n  3. Type something.\n{rule}\n  4. Chat about this\n\nEnter to select · ↑/↓ to navigate · Esc to cancel\n"
    );
    let omp_screen = r#"
╭─ Ask ───────────────────╮
│ Which target? (see README.md) │
├─────────────────────────┤
│❯ ○ Jetson Orin         │
│  ○ RK3588               │
│  ○ Other (type your own)│
├─────────────────────────┤
│ Enter select · n note · ↑/↓ move · Esc cancel
╰─────────────────────────╯
"#
    .to_owned();

    let mut host = MockHost {
        panes: vec![
            pi_pane.clone(),
            claude_pane.clone(),
            oc_pane.clone(),
            omp_pane.clone(),
        ],
        screens: HashMap::from([
            ("cl-1".to_owned(), claude_screen),
            ("omp-1".to_owned(), omp_screen),
            (
                "oc-1".to_owned(),
                "opencode session ses_12345678\n".to_owned(),
            ),
        ]),
        omp_asks: vec![OmpAskCall {
            id: "call-1".to_owned(),
            tool: Some("ask".to_owned()),
            args: serde_json::json!({
                "questions": [{
                    "id": "q-1",
                    "question": "Which target? (see `README.md`)",
                    "options": [{"label": "Jetson Orin"}, {"label": "RK3588"}],
                    "multi": false,
                    "recommended": 0
                }]
            }),
            wait: false,
        }],
        opencode_pending: OpenCodePendingResult {
            service_version: Some("2.1.0".to_owned()),
            forms: Some(Vec::new()),
            permissions: Some(vec![OpenCodePermissionRequest {
                id: "perm-1".to_owned(),
                session_id: "ses_12345678".to_owned(),
                action: "bash".to_owned(),
                resources: vec!["cargo test".to_owned()],
                save: vec!["cargo test".to_owned()],
                metadata: None,
                source: None,
                resolved_command: Some("cargo test".to_owned()),
            }]),
        },
        titles: HashMap::new(),
    };

    let mut tracker = PromptTracker::new("run-test-1");
    let mut oc_state = OpenCodePromptState::new();
    let answers_oc_state = OpenCodePromptState::new();
    let mut omp_lookups: OmpLookups = IndexMap::new();

    // Pi pane returns Ok(None) (inconclusive) for shown_prompt_text
    let pi_shown = shown_prompt_text(
        &mut host,
        &mut tracker,
        &mut oc_state,
        &answers_oc_state,
        &mut omp_lookups,
        &pi_pane,
        None,
        1_000,
    )
    .expect("pi shown");
    assert_eq!(pi_shown, None);

    // Claude read_prompt + waiting_card
    let cl_read = read_prompt(
        &mut host,
        &mut tracker,
        &mut oc_state,
        "cl-1",
        &ReadKnownOptions::default(),
        1_000,
    )
    .expect("claude read");
    let cl_stamped = cl_read.stamped.expect("claude stamped prompt");
    assert_eq!(cl_stamped.parsed.prompt.kind, PromptKind::Question);
    assert_eq!(labels(&cl_stamped.parsed.prompt), vec!["Alpha", "Beta"]);

    let wc = waiting_card(
        &mut host,
        &mut tracker,
        &mut oc_state,
        &mut omp_lookups,
        &claude_pane,
        None,
        1_050,
    );
    match wc {
        WaitingCardOutcome::Waiting(info) => {
            assert_eq!(info.kind, WaitingKind::Question);
            assert!(info.asking.is_some());
        }
        other => panic!("expected Waiting, got {other:?}"),
    }

    // OMP markdown enrichment via read_known_prompt
    let omp_known = read_known_prompt(
        &mut host,
        &mut tracker,
        &mut oc_state,
        Some(&mut omp_lookups),
        "omp-1",
        &omp_pane,
        "omp",
        &ReadKnownOptions {
            codex_home: None,
            markdown: true,
            settle: SettleMode::None,
        },
        2_000,
    )
    .expect("omp known");
    let omp_parsed = omp_known.parsed.expect("omp parsed");
    assert_eq!(omp_parsed.prompt.kind, PromptKind::Question);
    assert!(omp_parsed.prompt.question.contains("`README.md`"));
}

#[test]
fn stage194_a_claude_approval_reversed_footer_and_id_stability() {
    // Verbatim screen capture from work/probes/i498/ui/results-c1342/report.json:4170
    let rule = "─".repeat(200);
    let dash = "╌".repeat(200);
    let base_card = format!(
        "{rule}\n Bash command\n Run rm -f on a nonexistent path and echo marker\n\n{dash}\n rm -f /tmp/c1342_perm_nonexistent && echo PERM_OK\n{dash}\n\n Do you want to proceed?\n ❯ 1. Yes\n   2. Yes, and always allow access to /tmp from this project\n   3. Yes, and switch to auto mode · auto mode handles these prompts for you\n   4. No\n\n tab to amend · esc to cancel\n"
    );
    let screen1 = format!("{}{base_card}", "\n".repeat(24));
    let p1 = ovis_dialogs_registry_records::live::parse_prompt("claude", &screen1, None, true)
        .expect("reversed-footer claude approval must be recognized");
    assert_eq!(p1.responder, "claude-approval");
    assert_eq!(p1.prompt.kind, PromptKind::Approval);

    // Adding 5 lines of background scrolling output above the divider must keep prompt.id identical.
    let screen2 = format!(
        "{}bg-line-1 (12s)\nbg-line-2\nbg-line-3\nbg-line-4\nbg-line-5 (17s)\n{base_card}",
        "\n".repeat(19)
    );
    let p2 = ovis_dialogs_registry_records::live::parse_prompt("claude", &screen2, None, true)
        .expect("claude approval with background scroll must still parse");
    assert_eq!(p2.responder, "claude-approval");
    assert_eq!(p1.prompt.id, p2.prompt.id, "background output above divider must not change prompt.id");

    // Negative counterexample 1: command changed -> prompt.id MUST change.
    let screen_diff_cmd = screen1.replace(
        "rm -f /tmp/c1342_perm_nonexistent && echo PERM_OK",
        "rm -rf /tmp/other",
    );
    let p_cmd = ovis_dialogs_registry_records::live::parse_prompt("claude", &screen_diff_cmd, None, true)
        .expect("diff cmd approval");
    assert_ne!(p1.prompt.id, p_cmd.prompt.id, "command change must change prompt.id");

    // Negative counterexample 2: option changed -> prompt.id MUST change.
    let screen_diff_opt = screen1.replace("4. No", "4. Deny and stop");
    let p_opt = ovis_dialogs_registry_records::live::parse_prompt("claude", &screen_diff_opt, None, true)
        .expect("diff opt approval");
    assert_ne!(p1.prompt.id, p_opt.prompt.id, "option change must change prompt.id");

    // Negative counterexample 3: dialog/question changed -> prompt.id MUST change.
    let screen_diff_box = screen1
        .replace("Bash command", "Edit file")
        .replace("Do you want to proceed?", "Do you want to overwrite this file?");
    let p_box = ovis_dialogs_registry_records::live::parse_prompt("claude", &screen_diff_box, None, true)
        .expect("diff box approval");
    assert_ne!(p1.prompt.id, p_box.prompt.id, "dialog change must change prompt.id");
}
