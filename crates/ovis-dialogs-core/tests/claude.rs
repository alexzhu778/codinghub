use std::fs;
use std::path::PathBuf;

use indexmap::IndexMap;
use ovis_dialogs_core::claude::{
    claude_effort_list_waits, claude_model_list_waits, claude_rewind_panel_below, readers,
    without_claude_side_panel, without_claude_tasks, without_claude_tasks_with,
};
use ovis_dialogs_core::interaction_plan::{
    ExecutionOutcome, InteractionIo, execute_interaction_plan,
};
use ovis_dialogs_core::shared::{
    AnswerStep, CardText, InteractivePrompt, InteractivePromptAnswer, InteractivePromptOption,
    OptionPreview, OwnText, ParsedPrompt, PromptKind, ReaderContext, clean_line, is_divider, key,
    key_steps, navigation_keys, public_prompt, strip_ansi,
};
use regex::Regex;

fn fixtures_dir() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures")
}

fn read_fixture(name: &str) -> String {
    let path = fixtures_dir().join(name);
    fs::read_to_string(&path)
        .unwrap_or_else(|e| panic!("failed to read fixture {}: {e}", path.display()))
}

fn fixture(state: &str, width: usize) -> String {
    read_fixture(&format!("claude-goal-2.1.304-{state}-{width}.txt"))
}

fn rewind(state: &str, width: usize) -> String {
    let canonical = if state == "confirm-apple-summarize-from-esc" {
        "confirm-apple-restore-esc"
    } else {
        state
    };
    read_fixture(&format!("claude-rewind-2.1.304-{canonical}-{width}.txt"))
}

fn effort(state: &str, width: usize) -> String {
    read_fixture(&format!("claude-effort-2.1.311-{state}-{width}.txt"))
}

fn panel(state: &str) -> String {
    read_fixture(&format!("claude-diff-panel-2.1.303-{state}-180.txt"))
}

fn asked(width: usize) -> String {
    read_fixture(&format!("claude-question-words-2.1.311-{width}.txt"))
}

fn tabs_panel(state: &str) -> String {
    read_fixture(&format!("claude-tabs-2.1.312-{state}-120.ansi"))
}

fn ks(k: &str) -> AnswerStep {
    AnswerStep::keys(vec![k.to_string()])
}

fn card_text(k: &str) -> CardText {
    CardText {
        key: k.to_string(),
        vars: None,
    }
}

struct MockIo {
    reread_moves: bool,
    shown: String,
    sent: Vec<AnswerStep>,
}

impl InteractionIo for MockIo {
    fn reread_moves(&self) -> bool {
        self.reread_moves
    }
    fn read(&mut self) -> Option<String> {
        Some(self.shown.clone())
    }
    fn send(&mut self, step: &AnswerStep, _commit: bool) {
        self.sent.push(step.clone());
    }
    fn active(&self) -> bool {
        true
    }
    fn cancelled(&self) -> bool {
        false
    }
}

fn claude_input_box_present(screen: &str) -> bool {
    let stripped = strip_ansi(screen);
    let lines: Vec<String> = stripped.split('\n').map(clean_line).collect();
    let rule_re = Regex::new(r"^─{8,}$").unwrap();
    for i in 1..lines.len().saturating_sub(1) {
        if (lines[i].starts_with('❯') || lines[i].starts_with('›'))
            && rule_re.is_match(&lines[i - 1])
            && lines[i + 1..].iter().any(|l| rule_re.is_match(l))
        {
            return true;
        }
    }
    false
}

fn claude_rewind_open(screen: &str) -> bool {
    let Some(below) = claude_rewind_panel_below(screen) else {
        return false;
    };
    !claude_input_box_present(&below)
}

fn prompt_tail_is_active(prompt: &ParsedPrompt, screen: &str) -> bool {
    let stripped = strip_ansi(screen);
    let clean_lines: Vec<String> = stripped.split('\n').map(clean_line).collect();
    let visible: Vec<String> = clean_lines
        .iter()
        .filter(|l| !l.is_empty() && !is_divider(l))
        .cloned()
        .collect();
    let submit_tail_re = Regex::new(r"(?i)^(?:[›>❯]\s*)?\d+\.\s+Cancel$").unwrap();
    let shown = if prompt.responder == "claude-submit" {
        without_claude_tasks_with(visible, |lines, end| {
            end > 0 && submit_tail_re.is_match(&lines[end - 1])
        })
    } else if prompt.responder.starts_with("claude-") {
        without_claude_tasks(visible)
    } else {
        visible
    };
    let last = shown.last().map(String::as_str).unwrap_or("");
    let ends = |re: &Regex| -> bool {
        [1usize, 2, 3].into_iter().any(|span| {
            let start = shown.len().saturating_sub(span);
            let joined = shown[start..].join(" ");
            if !re.is_match(&joined) {
                return false;
            }
            if span == 1 {
                return true;
            }
            let prev = shown[start..shown.len().saturating_sub(1)].join(" ");
            !re.is_match(&prev)
        })
    };

    match prompt.responder.as_str() {
        "claude-question" => ends(
            &Regex::new(r"(?i)enter to select.*esc to cancel|space to select.*enter to confirm")
                .unwrap(),
        ),
        "claude-submit" => submit_tail_re.is_match(last),
        "claude-approval" => ends(
            &Regex::new(
                r"(?i)esc to cancel.*(?:tab|ctrl\+e)|ctrl\+e to explain|^esc to cancel(?:\s*·\s*ctrl\+x ctrl\+k twice to stop background agents)?$|^(?:❯\s*)?\d+\.\s+No, and tell Claude what to do differently \(esc\)$",
            )
            .unwrap(),
        ),
        "claude-confirm" => {
            ends(&Regex::new(r"(?i)^enter to confirm\s*·\s*esc to cancel$").unwrap())
        }
        "claude-held" => true,
        "claude-goal" => ends(&Regex::new(r"(?i)esc to dismiss$").unwrap()),
        "claude-model" => claude_model_list_waits(screen),
        "claude-effort" => ends(&Regex::new(ovis_dialogs_core::claude::CLAUDE_EFFORT_HINT_PATTERN).unwrap()),
        "claude-plan" => true,
        _ => true,
    }
}

fn parse_claude_parsed(screen: &str) -> Option<ParsedPrompt> {
    let cropped = without_claude_side_panel(screen);
    let ctx = ReaderContext::default();
    for reader in readers() {
        if let Some(parsed) = reader.parse(&cropped, &ctx) {
            if prompt_tail_is_active(&parsed, &cropped) {
                return Some(parsed);
            }
            return None;
        }
    }
    None
}

fn parse_claude(screen: &str) -> Option<InteractivePrompt> {
    parse_claude_parsed(screen).map(|p| public_prompt(&p))
}

fn claude_waits(screen: &str) -> bool {
    let cropped = without_claude_side_panel(screen);
    claude_model_list_waits(&cropped) || claude_effort_list_waits(&cropped)
}

#[derive(Default)]
struct AnswerInput<'a> {
    option_index: Option<usize>,
    custom_text: Option<&'a str>,
}

fn answer_keys(parsed: &ParsedPrompt, answer: AnswerInput<'_>) -> Result<Vec<AnswerStep>, String> {
    if let Some(raw) = answer.custom_text {
        let text = raw.trim();
        let Some(custom_idx) = parsed.custom_menu_index else {
            return Err("This prompt does not accept a custom answer.".into());
        };
        if text.is_empty() || (parsed.prompt.multi_select && parsed.responder != "claude-question")
        {
            return Err("This prompt does not accept a custom answer.".into());
        }
        if parsed.prompt.multi_select {
            let mut steps = key_steps(&navigation_keys(
                custom_idx as isize - parsed.selected_index,
            ));
            steps.push(AnswerStep::text(text));
            steps.extend(key_steps(&[key::DOWN.to_string(), key::ENTER.to_string()]));
            return Ok(steps);
        }
        let mut nav = navigation_keys(custom_idx as isize - parsed.selected_index);
        if parsed.responder != "claude-question" && parsed.responder != "claude-plan" {
            nav.push(key::ENTER.to_string());
        }
        let mut steps = key_steps(&nav);
        steps.push(AnswerStep::text(text));
        steps.extend(key_steps(&[key::ENTER.to_string()]));
        return Ok(steps);
    }

    let Some(index) = answer.option_index else {
        return Err("A valid option index is required.".into());
    };
    if index >= parsed.prompt.options.len()
        || parsed.prompt.custom_option_index == Some(index)
        || parsed.prompt.multi_select
    {
        return Err("A valid option index is required.".into());
    }
    if let Some(option_steps) = &parsed.option_steps {
        return Ok(option_steps[index].clone());
    }
    if parsed.reject_with_escape_index == Some(index as isize) {
        return Ok(key_steps(&[key::ESCAPE.to_string()]));
    }
    let mut keys = navigation_keys(index as isize - parsed.selected_index);
    keys.push(key::ENTER.to_string());
    Ok(key_steps(&keys))
}

const LEVELS: &[&str] = &["low", "medium", "high", "xhigh", "max"];

fn labels(prompt: Option<&InteractivePrompt>) -> Option<Vec<&str>> {
    prompt.map(|p| p.options.iter().map(|o| o.label.as_str()).collect())
}

fn with_above(screen: &str, lines: &[&str]) -> String {
    let rows: Vec<&str> = screen.split('\n').collect();
    let start = rows
        .iter()
        .position(|r| r.starts_with("● The file"))
        .expect("start row");
    let rule_re = Regex::new(r"^─{8,}$").unwrap();
    let rule = rows
        .iter()
        .enumerate()
        .skip(start + 1)
        .find(|(_, r)| rule_re.is_match(r))
        .map(|(i, _)| i)
        .expect("rule row");
    let mut out = Vec::new();
    out.extend_from_slice(&rows[..start]);
    out.extend_from_slice(lines);
    out.extend_from_slice(&rows[rule..]);
    out.join("\n")
}

// ============================================================================
// Claude Code's terminal rewind (4 tests)
// ============================================================================

// test 1: "does not block sends for a quoted panel above Claude's input box"
#[test]
fn claude_rewind_does_not_block_quoted_panel_above_input_box() {
    let screen = format!(
        "{}\n{}",
        rewind("confirm-apple-restore", 40),
        rewind("closed", 40)
    );
    assert!(!claude_rewind_open(&screen));
}

// test 2: "holds sends when an earlier input box is above the live rewind panel"
#[test]
fn claude_rewind_holds_sends_when_earlier_input_box_above_live_panel() {
    let screen = format!(
        "{}\n{}",
        rewind("closed", 40),
        rewind("confirm-apple-summarize-from", 40)
    );
    assert!(claude_rewind_open(&screen));
}

// test 3: "protects terminal rewind fields without offering cards at 40/120 columns"
#[test]
fn claude_rewind_protects_terminal_rewind_fields_without_cards() {
    for width in [40, 120] {
        for state in [
            "confirm-apple-restore",
            "confirm-apple-summarize-from",
            "confirm-apple-summarize-up-to",
            "confirm-apple-never-mind",
            "confirm-apple-restore-esc",
            "confirm-apple-summarize-from-esc",
            "confirm-long-610",
        ] {
            let screen = rewind(state, width);
            assert!(
                claude_rewind_open(&screen),
                "expected rewind open for {state} @ {width}"
            );
            assert!(
                parse_claude(&screen).is_none(),
                "expected no card for {state} @ {width}"
            );
        }
        assert!(!claude_rewind_open(&rewind("confirm-apple-esc-esc", width)));
    }
}

// test 4: "protects the rewind's message list, the screen it opens on, without offering a card"
#[test]
fn claude_rewind_protects_message_list_without_card() {
    let screen = rewind("select-banana", 40);
    assert!(claude_rewind_open(&screen));
    assert!(parse_claude(&screen).is_none());
}

// ============================================================================
// Claude Code's /effort with Ultracode (#2232) (11 tests)
// ============================================================================

// test 5: "offers the switch beside the slider, 70 columns or more, as a row that turns it the other way"
#[test]
fn claude_effort_offers_switch_beside_slider_70_or_more() {
    let mut expected_on = LEVELS.to_vec();
    expected_on.push("Turn Ultracode on");
    for (state, width) in [("off", 120), ("off-max", 120)] {
        let prompt = parse_claude(&effort(state, width)).expect(state);
        assert_eq!(labels(Some(&prompt)).unwrap(), expected_on, "{state}");
        let own = prompt.own_text.as_ref().expect("own_text");
        assert_eq!(
            own.labels.as_ref().and_then(|m| m.get("5")),
            Some(&card_text("Turn Ultracode on")),
            "{state}"
        );
        assert_eq!(
            own.descriptions.as_ref().and_then(|m| m.get("5")),
            Some(&card_text("Keeps the effort level, for this session only")),
            "{state}"
        );
    }

    let mut expected_off = LEVELS.to_vec();
    expected_off.push("Turn Ultracode off");
    for (state, width) in [("on", 120), ("on-max", 120), ("on", 70)] {
        let prompt = parse_claude(&effort(state, width)).expect(state);
        assert_eq!(
            labels(Some(&prompt)).unwrap(),
            expected_off,
            "{state} {width}"
        );
    }
}

// test 6: "reads the slider of a pane under 70 columns, where the switch has two lines of its own under it"
#[test]
fn claude_effort_reads_slider_under_70_columns() {
    let mut expected_on = LEVELS.to_vec();
    expected_on.push("Turn Ultracode on");
    assert_eq!(
        labels(parse_claude(&effort("off", 60)).as_ref()).unwrap(),
        expected_on
    );
    let mut expected_off = LEVELS.to_vec();
    expected_off.push("Turn Ultracode off");
    for (state, width) in [("on", 69), ("on", 60), ("on-max", 60)] {
        assert_eq!(
            labels(parse_claude(&effort(state, width)).as_ref()).unwrap(),
            expected_off,
            "{state} {width}"
        );
    }
}

// test 7: "is one card for each state of the switch, wherever ▲ is and at any width"
#[test]
fn claude_effort_one_card_per_switch_state() {
    let id = |state: &str, width: usize| parse_claude(&effort(state, width)).map(|p| p.id);
    let off = id("off", 120).expect("off id");
    let on = id("on", 120).expect("on id");
    assert_ne!(on, off);
    for (state, width) in [("off-max", 120), ("off", 60)] {
        assert_eq!(
            id(state, width).as_deref(),
            Some(off.as_str()),
            "{state} {width}"
        );
    }
    for (state, width) in [
        ("on-max", 120),
        ("on", 70),
        ("on", 69),
        ("on", 60),
        ("on-max", 60),
    ] {
        assert_eq!(
            id(state, width).as_deref(),
            Some(on.as_str()),
            "{state} {width}"
        );
    }
}

// test 8: "moves ▲ from the level it is over, and turns the switch with Tab, then s"
#[test]
fn claude_effort_moves_cursor_and_toggles_switch() {
    let at_xhigh = parse_claude_parsed(&effort("on", 60)).unwrap();
    assert_eq!(
        answer_keys(
            &at_xhigh,
            AnswerInput {
                option_index: Some(1),
                ..Default::default()
            }
        )
        .unwrap(),
        vec![ks("left"), ks("left"), AnswerStep::text("s")]
    );
    assert_eq!(
        answer_keys(
            &at_xhigh,
            AnswerInput {
                option_index: Some(3),
                ..Default::default()
            }
        )
        .unwrap(),
        vec![AnswerStep::text("s")]
    );
    assert_eq!(
        answer_keys(
            &at_xhigh,
            AnswerInput {
                option_index: Some(5),
                ..Default::default()
            }
        )
        .unwrap(),
        vec![ks("tab"), AnswerStep::text("s")]
    );

    let at_max = parse_claude_parsed(&effort("on-max", 60)).unwrap();
    assert_eq!(
        answer_keys(
            &at_max,
            AnswerInput {
                option_index: Some(3),
                ..Default::default()
            }
        )
        .unwrap(),
        vec![ks("left"), AnswerStep::text("s")]
    );
    assert_eq!(
        answer_keys(
            &at_max,
            AnswerInput {
                option_index: Some(5),
                ..Default::default()
            }
        )
        .unwrap(),
        vec![ks("tab"), AnswerStep::text("s")]
    );
}

// test 9: "offers the levels alone for a model without Ultracode, which draws no switch"
#[test]
fn claude_effort_levels_alone_without_ultracode() {
    for width in [120, 60] {
        let parsed = parse_claude_parsed(&effort("none", width)).unwrap();
        assert_eq!(labels(Some(&parsed.prompt)).unwrap(), LEVELS, "{width}");
        assert!(
            answer_keys(
                &parsed,
                AnswerInput {
                    option_index: Some(5),
                    ..Default::default()
                }
            )
            .is_err()
        );
    }
}

// test 10: "reads the slider at max for a model without Ultracode, max's description right under the names"
#[test]
fn claude_effort_reads_slider_at_max_without_ultracode() {
    let none = effort("none", 120);
    let off_max = effort("off-max", 120);
    let description = off_max
        .split('\n')
        .find(|line| line.contains("May use excessive tokens"))
        .unwrap();
    let at_max = none
        .replace(
            &format!("{}▲{}", "─".repeat(30), "─".repeat(11)),
            &format!("{}▲─", "─".repeat(40)),
        )
        .replace("max\n\n", &format!("max\n{description}\n\n"));
    assert_ne!(at_max, none);
    let parsed = parse_claude_parsed(&at_max).unwrap();
    assert_eq!(labels(Some(&parsed.prompt)).unwrap(), LEVELS);
    assert_eq!(parsed.prompt.id, parse_claude(&none).unwrap().id);
    assert_eq!(
        answer_keys(
            &parsed,
            AnswerInput {
                option_index: Some(3),
                ..Default::default()
            }
        )
        .unwrap(),
        vec![ks("left"), AnswerStep::text("s")]
    );
    assert_eq!(parsed.claude_ultracode, Some(None));

    let wrapped = none
        .replace(
            &format!("{}▲", "─".repeat(30)),
            &format!("{}▲{}", "─".repeat(20), "─".repeat(10)),
        )
        .replace(
            "high     xhigh      max",
            &format!("high\n{}xhigh      max", " ".repeat(39)),
        );
    let unwrapped = wrapped.replace(&format!("high\n{}xhigh", " ".repeat(39)), "high     xhigh");
    assert_eq!(parse_claude(&unwrapped).unwrap().id, parsed.prompt.id);
    assert!(parse_claude(&wrapped).is_none());
    assert!(claude_waits(&wrapped));
}

// test 11: "offers the levels alone where the user unbound the switch's key, and Claude draws its state alone"
#[test]
fn claude_effort_levels_alone_when_switch_key_unbound() {
    let unbound = [
        (
            effort("off", 120).replace("      Tab to toggle", ""),
            Some(Some(false)),
        ),
        (
            effort("off", 60).replace("                       Tab to toggle\n", ""),
            Some(Some(false)),
        ),
        (
            effort("on", 120).replace("      Tab to toggle", ""),
            Some(Some(true)),
        ),
    ];
    for (screen, drawn) in unbound {
        assert!(!screen.contains("to toggle"));
        let parsed = parse_claude_parsed(&screen).unwrap();
        assert_eq!(labels(Some(&parsed.prompt)).unwrap(), LEVELS);
        assert_eq!(
            answer_keys(
                &parsed,
                AnswerInput {
                    option_index: Some(1),
                    ..Default::default()
                }
            )
            .unwrap(),
            vec![ks("left"), ks("left"), AnswerStep::text("s")]
        );
        assert!(
            answer_keys(
                &parsed,
                AnswerInput {
                    option_index: Some(5),
                    ..Default::default()
                }
            )
            .is_err()
        );
        assert_eq!(parsed.claude_ultracode, drawn);
    }
}

// test 12: "sends no level's s where the unbound switch shows another state than the card was read from"
#[test]
fn claude_effort_sends_no_s_when_unbound_switch_changed() {
    let reader = readers()
        .into_iter()
        .find(|r| r.id == "claude-effort")
        .unwrap();
    let off = effort("off", 120).replace("      Tab to toggle", "");
    let on = effort("on", 120).replace("      Tab to toggle", "");
    let off_parsed = parse_claude_parsed(&off).unwrap();
    for (shown, expected) in [
        (&off, ExecutionOutcome::Answered),
        (&on, ExecutionOutcome::PromptChanged),
    ] {
        let mut plan = reader.interaction(&off_parsed).unwrap();
        let mut io = MockIo {
            reread_moves: true,
            shown: shown.clone(),
            sent: Vec::new(),
        };
        let outcome = execute_interaction_plan(&mut plan, 3, &mut io);
        assert_eq!(outcome, expected);
        assert_eq!(
            io.sent,
            if expected == ExecutionOutcome::Answered {
                vec![AnswerStep::text("s")]
            } else {
                vec![]
            }
        );
    }
}

// test 13: "keeps the switch's drawn state for the answer's last look, out of the card it sends"
#[test]
fn claude_effort_keeps_ultracode_state_out_of_public_card() {
    for (state, width, drawn) in [
        ("on", 120, Some(Some(true))),
        ("off", 60, Some(Some(false))),
        ("none", 120, Some(None)),
    ] {
        let parsed = parse_claude_parsed(&effort(state, width)).unwrap();
        assert_eq!(parsed.claude_ultracode, drawn, "{state} {width}");
        let json = serde_json::to_value(public_prompt(&parsed)).unwrap();
        assert!(json.get("claudeUltracode").is_none());
        assert!(json.get("claude_ultracode").is_none());
    }
}

// test 14: "offers no card once s applied the switch, and holds nothing"
#[test]
fn claude_effort_no_card_once_applied() {
    let set = effort("set", 120);
    assert!(parse_claude(&set).is_none());
    assert!(!claude_waits(&set));
}

// test 15: "sends the switch's s only once the slider shows it flipped at the same level"
#[test]
fn claude_effort_sends_s_only_once_flipped_at_same_level() {
    let reader = readers()
        .into_iter()
        .find(|r| r.id == "claude-effort")
        .unwrap();
    let off_parsed = parse_claude_parsed(&effort("off", 60)).unwrap();
    for (shown, expected) in [
        (effort("on", 60), ExecutionOutcome::Answered),
        (effort("off", 60), ExecutionOutcome::PromptChanged),
        (effort("on-max", 60), ExecutionOutcome::PromptChanged),
    ] {
        let mut plan = reader.interaction(&off_parsed).unwrap();
        let mut io = MockIo {
            reread_moves: true,
            shown,
            sent: Vec::new(),
        };
        let outcome = execute_interaction_plan(&mut plan, 5, &mut io);
        assert_eq!(outcome, expected);
        assert_eq!(
            io.sent,
            if expected == ExecutionOutcome::Answered {
                vec![ks("tab"), AnswerStep::text("s")]
            } else {
                vec![ks("tab")]
            }
        );
    }
}

// ============================================================================
// Claude Code's bare /goal (7 tests)
// ============================================================================

// test 16: "reads the goal dialog with a goal at 40/120 columns"
#[test]
fn claude_goal_reads_active_dialog() {
    let body_re = Regex::new(r"^running \d+s · 0 tokens$").unwrap();
    for width in [40, 120] {
        let parsed = parse_claude_parsed(&fixture("active", width)).unwrap();
        let prompt = &parsed.prompt;
        assert_eq!(prompt.title, "Goal active");
        assert_eq!(
            prompt.question,
            "the file hello.txt exists in the project directory"
        );
        assert!(body_re.is_match(prompt.body.as_deref().unwrap_or("")));
        assert_eq!(labels(Some(prompt)).unwrap(), vec!["Close"]);
        assert_eq!(
            answer_keys(
                &parsed,
                AnswerInput {
                    option_index: Some(0),
                    ..Default::default()
                }
            )
            .unwrap(),
            vec![ks("esc")]
        );
        let mut lbls = IndexMap::new();
        lbls.insert("0".to_string(), card_text("Close"));
        let expected_own = OwnText {
            title: Some(card_text("Goal active")),
            labels: Some(lbls),
            ..Default::default()
        };
        assert_eq!(prompt.own_text, Some(expected_own));
    }
}

// test 17: "reads the goal dialog without a goal at 40/120 columns"
#[test]
fn claude_goal_reads_empty_dialog() {
    for width in [40, 120] {
        let parsed = parse_claude_parsed(&fixture("none", width)).unwrap();
        let prompt = &parsed.prompt;
        assert_eq!(prompt.title, "Goal");
        assert_eq!(prompt.question, "No goal set");
        assert_eq!(prompt.body, None);
        assert_eq!(labels(Some(prompt)).unwrap(), vec!["Close"]);
        assert_eq!(
            answer_keys(
                &parsed,
                AnswerInput {
                    option_index: Some(0),
                    ..Default::default()
                }
            )
            .unwrap(),
            vec![ks("esc")]
        );
        let mut lbls = IndexMap::new();
        lbls.insert("0".to_string(), card_text("Close"));
        let expected_own = OwnText {
            title: Some(card_text("Goal")),
            question: Some(card_text("No goal set")),
            labels: Some(lbls),
            ..Default::default()
        };
        assert_eq!(prompt.own_text, Some(expected_own));
    }
}

// test 18: "a card for the same goal keeps its identity while the elapsed time ticks"
#[test]
fn claude_goal_keeps_id_while_elapsed_time_ticks() {
    let shown = fixture("active", 120);
    let re = Regex::new(r"running \d+s").unwrap();
    let later = re.replace(&shown, "running 4m 12s").into_owned();
    assert_ne!(later, shown);
    assert_eq!(
        parse_claude(&later).unwrap().id,
        parse_claude(&shown).unwrap().id
    );
}

// test 19: "keeps the id an earlier bridge gave the card, so an answer to a card read before an update still lands (#1482)"
#[test]
fn claude_goal_keeps_exact_sha256_id() {
    assert_eq!(
        parse_claude(&fixture("none", 120)).unwrap().id,
        "d4c74b031221"
    );
}

// test 20: "a different goal is a different card"
#[test]
fn claude_goal_different_goal_is_different_card() {
    let shown = fixture("active", 120);
    assert_ne!(
        parse_claude(&shown.replace("hello.txt", "other.txt"))
            .unwrap()
            .id,
        parse_claude(&shown).unwrap().id
    );
}

// test 21: "a running row that is not the recorded shape gets no card"
#[test]
fn claude_goal_unrecorded_running_row_gets_no_card() {
    let shown = fixture("active", 120);
    let re = Regex::new(r"running \d+s · 0 tokens").unwrap();
    for row in [
        "running a new unrecorded status",
        "running 25s",
        "running 25s · 0 tokens left",
        "running soon · 0 tokens",
    ] {
        let modified = re.replace(&shown, row);
        assert!(parse_claude(&modified).is_none(), "{row}");
    }
    let valid = re.replace(&shown, "running 1h 2m 3s · 1,204 tokens");
    assert_eq!(parse_claude(&valid).unwrap().title, "Goal active");
}

// test 22: "a layout the dialog does not draw gets no card"
#[test]
fn claude_goal_invalid_layout_gets_no_card() {
    let shown = fixture("active", 120);
    assert!(parse_claude(&shown.replace("◎ Goal active", "◎ Goal achieved")).is_none());
    assert!(
        parse_claude(&shown.replace("Esc to dismiss", "Esc to dismiss\n\n   Clear goal")).is_none()
    );
    assert!(parse_claude(&format!("{shown}\n❯ hello")).is_none());
    assert!(parse_claude(&fixture("none", 120).replace("No goal set", "Goal paused")).is_none());
}

// ============================================================================
// Claude's question beside its fullscreen diff panel (8 tests)
// ============================================================================

// test 23: "reads one question with long Korean descriptions, the panel's text left out"
#[test]
fn claude_diff_panel_one_korean_question() {
    let parsed = parse_claude_parsed(&panel("one-korean")).unwrap();
    let prompt = &parsed.prompt;
    assert_eq!(prompt.kind, PromptKind::Question);
    assert_eq!(prompt.title, "메뉴");
    assert_eq!(prompt.question, "사이드바 메뉴를 어떻게 처리할까요?");
    assert_eq!(prompt.custom_option_index, Some(3));
    assert_eq!(prompt.options.len(), 3);
    assert_eq!(prompt.options[0].label, "항상 펼쳐 두기");
    assert_eq!(
        prompt.options[0].description.as_deref(),
        Some(
            "사이드바를 화면 왼쪽에 고정해서 늘 펼쳐 둡니다. 메뉴 항목을 한눈에 볼 수 있어 찾기 쉽지만, 본문 영역이 그만큼 좁아집니다."
        )
    );
    assert_eq!(prompt.options[1].label, "접이식으로 만들기");
    assert_eq!(prompt.options[2].label, "상단 메뉴로 옮기기");
    assert_eq!(
        answer_keys(
            &parsed,
            AnswerInput {
                option_index: Some(2),
                ..Default::default()
            }
        )
        .unwrap(),
        vec![ks("down"), ks("down"), ks("enter")]
    );
    assert_eq!(
        answer_keys(
            &parsed,
            AnswerInput {
                custom_text: Some("직접 입력"),
                ..Default::default()
            }
        )
        .unwrap(),
        vec![
            ks("down"),
            ks("down"),
            ks("down"),
            AnswerStep::text("직접 입력"),
            ks("enter"),
        ]
    );
}

// test 24: "reads each of two questions and the review, with the panel's changes on screen"
#[test]
fn claude_diff_panel_two_questions_and_review() {
    let first = parse_claude_parsed(&panel("two-first")).unwrap();
    assert_eq!(first.prompt.kind, PromptKind::Question);
    assert_eq!(first.prompt.title, "Scope · 1 of 2");
    assert_eq!(first.prompt.question, "How far should the change go?");
    assert_eq!(first.prompt.custom_option_index, Some(3));
    assert_eq!(
        labels(Some(&first.prompt)).unwrap(),
        vec!["Only a.txt", "All modified files", "Whole repository"]
    );
    assert_eq!(
        answer_keys(
            &first,
            AnswerInput {
                option_index: Some(0),
                ..Default::default()
            }
        )
        .unwrap(),
        vec![ks("enter")]
    );

    let second = parse_claude_parsed(&panel("two-second")).unwrap();
    assert_eq!(second.prompt.kind, PromptKind::Question);
    assert_eq!(second.prompt.title, "Tests · 2 of 2");
    assert_eq!(second.prompt.question, "Add a regression test?");
    assert_eq!(second.prompt.custom_option_index, Some(2));
    assert_eq!(labels(Some(&second.prompt)).unwrap(), vec!["Add", "Skip"]);
    assert_eq!(
        answer_keys(
            &second,
            AnswerInput {
                option_index: Some(1),
                ..Default::default()
            }
        )
        .unwrap(),
        vec![ks("down"), ks("enter")]
    );

    let review = parse_claude(&panel("two-review")).unwrap();
    assert_eq!(review.kind, PromptKind::Menu);
    assert_eq!(review.title, "Review your answers");
    assert_eq!(review.question, "Ready to submit your answers?");
    assert_eq!(
        review.answers,
        Some(vec![
            InteractivePromptAnswer {
                question: Some("How far should the change go?".into()),
                answer: Some("Only a.txt".into()),
                note: None,
            },
            InteractivePromptAnswer {
                question: Some("Add a regression test?".into()),
                answer: Some("Skip".into()),
                note: None,
            },
        ])
    );
    assert_eq!(
        labels(Some(&review)).unwrap(),
        vec!["Submit answers", "Cancel"]
    );
}

// test 25: "reads short English options"
#[test]
fn claude_diff_panel_short_english_options() {
    let prompt = parse_claude(&panel("english")).unwrap();
    assert_eq!(prompt.kind, PromptKind::Question);
    assert_eq!(prompt.title, "Color");
    assert_eq!(prompt.question, "Which color?");
    assert_eq!(prompt.custom_option_index, Some(3));
    assert_eq!(
        prompt.options,
        vec![
            InteractivePromptOption {
                action: None,
                label: "Red".into(),
                description: Some("A warm, bold color.".into()),
                recommended: None,
            },
            InteractivePromptOption {
                action: None,
                label: "Green".into(),
                description: Some("A calm, natural color.".into()),
                recommended: None,
            },
            InteractivePromptOption {
                action: None,
                label: "Blue".into(),
                description: Some("A cool, steady color.".into()),
                recommended: None,
            },
        ]
    );
}

// test 26: "keeps a plan's table whole when no panel is beside it"
#[test]
fn claude_diff_panel_keeps_plan_table_whole() {
    let mut lines: Vec<String> = (0..8)
        .map(|row| format!("{:<40}│ preserve requirement {row}", format!("Task {row}")))
        .collect();
    lines.extend([
        "Claude has written up a plan and is ready to execute. Would you like to proceed?".into(),
        "❯ 1. Yes".into(),
        "  2. No".into(),
        "  3. Tell Claude what to change".into(),
        "ctrl+g to edit".into(),
    ]);
    let prompt = parse_claude(&lines.join("\n")).unwrap();
    let json = serde_json::to_string(&prompt).unwrap();
    for row in 0..8 {
        assert!(
            json.contains(&format!("preserve requirement {row}")),
            "row {row}"
        );
    }
}

// test 27: "finds the panel's edge past a table divider that stops above the question"
#[test]
fn claude_diff_panel_finds_edge_past_table_divider() {
    let src = panel("english");
    let mut lines: Vec<String> = src.split('\n').map(String::from).collect();
    for (row, line) in lines.iter_mut().enumerate().take(8) {
        *line = format!(
            "{:<40}{:<59}│",
            format!("Task {row}"),
            "│ preserve requirement"
        );
    }
    let prompt = parse_claude(&lines.join("\n")).unwrap();
    assert_eq!(prompt.kind, PromptKind::Question);
    assert_eq!(prompt.title, "Color");
    assert_eq!(prompt.question, "Which color?");
    assert_eq!(labels(Some(&prompt)).unwrap(), vec!["Red", "Green", "Blue"]);
}

// test 28: "reads a command's approval beside the panel drawn without its edge (#2730)"
#[test]
fn claude_diff_panel_edgeless_bash_approval() {
    for version in ["2.1.318", "2.1.319"] {
        let screen = read_fixture(&format!(
            "claude-diff-panel-{version}-borderless-bash-196.txt"
        ));
        let prompt = parse_claude(&screen).expect(version);
        assert_eq!(prompt.title, "Bash command", "{version}");
        assert_eq!(prompt.question, "Do you want to proceed?", "{version}");
        assert!(
            prompt
                .body
                .as_deref()
                .unwrap_or("")
                .contains("git status --short > status.txt"),
            "{version}"
        );
        assert_eq!(
            labels(Some(&prompt)).unwrap(),
            vec![
                "Yes",
                "Yes, and always allow access to /home/user/demo/repo from this project",
                "Yes, and switch to auto mode · auto mode handles these prompts for you",
                "No",
            ],
            "{version}"
        );
        let json = serde_json::to_string(&prompt).unwrap();
        assert!(!json.contains("No changes this session"), "{version}");
        assert!(!json.contains("edited before this session"), "{version}");
        assert!(!json.contains('✕'), "{version}");
    }
}

// test 29: "cuts no row of a menu whose rule spans the pane"
#[test]
fn claude_diff_panel_cuts_no_row_when_rule_spans_pane() {
    let screen = [
        format!("{:<150}✕", "Claude Code"),
        "─".repeat(60),
        "Text wider than that rule ".repeat(6),
        "─".repeat(160),
        " Bash command".into(),
        " git status".into(),
        " Do you want to proceed?".into(),
        " ❯ 1. Yes".into(),
        "   2. No".into(),
        "".into(),
        " Esc to cancel · Tab to amend".into(),
    ]
    .join("\n");
    assert_eq!(without_claude_side_panel(&screen), screen);
}

// test 30: "an answered question beside the panel is not read as open"
#[test]
fn claude_diff_panel_answered_question_not_open() {
    let hint = "Enter to select · ↑/↓ to navigate · Esc to cancel";
    let pad_len = hint.chars().count();
    let replacement = format!("{:<width$}", "● Done.", width = pad_len);
    assert!(parse_claude(&panel("english").replace(hint, &replacement)).is_none());
}

// ============================================================================
// Claude's words over its question (#2088) (17 tests)
// ============================================================================

// test 31: "reads the words over the question at 119 columns, the pane's wrapping joined back"
#[test]
fn claude_words_over_question_119_cols() {
    let prompt = parse_claude(&asked(120)).unwrap();
    assert_eq!(prompt.kind, PromptKind::Question);
    assert_eq!(prompt.title, "Fix");
    assert_eq!(prompt.question, "Which fix do you want?");
    assert_eq!(
        prompt.screen_words.as_deref(),
        Some(
            "The file a.txt has a made-up bug: its last line is missing a trailing newline, so the file doesn't end cleanly. I haven't opened or changed the file.\n\nThere are two ways to fix it. Patch adds the missing newline to the end of the last line, a minimal edit. Rewrite regenerates the whole file from scratch, which is heavier and riskier."
        )
    );
}

// test 32: "reads the words over the question at 40 columns"
#[test]
fn claude_words_over_question_40_cols() {
    assert_eq!(
        parse_claude(&asked(40)).unwrap().screen_words.as_deref(),
        Some(
            "The file a.txt has a made-up bug: its last line is missing a trailing newline, so the final line doesn't end properly. It's a contrived example, so I haven't checked or changed anything yet.\n\nThere are two ways to fix it. You can patch the file by adding the missing newline, or rewrite the file from scratch. Which one do you want?"
        )
    );
}

// test 33: "keeps the card's id whatever the words are: they are not part of the question"
#[test]
fn claude_words_do_not_affect_card_id() {
    let quiet = parse_claude(&with_above(&asked(40), &[])).unwrap();
    assert_eq!(quiet.screen_words, None);
    assert_eq!(parse_claude(&asked(40)).unwrap().id, quiet.id);
}

// test 34: "reads no words when the user's prompt is right over the question"
#[test]
fn claude_words_none_when_user_prompt_right_over_question() {
    let prompt = parse_claude(&panel("english")).unwrap();
    assert_eq!(prompt.title, "Color");
    assert_eq!(prompt.screen_words, None);
}

// test 35: "reads no words when a tool's output is right over the question"
#[test]
fn claude_words_none_when_tool_output_over_question() {
    let prompt = parse_claude(&with_above(
        &asked(120),
        &["● Read(a.txt)", "  ⎿  Read 3 lines", ""],
    ))
    .unwrap();
    assert_eq!(prompt.title, "Fix");
    assert_eq!(prompt.screen_words, None);
}

// test 36: "reads no words whose start is above the screen's top: they read as the user's wrapped prompt does"
#[test]
fn claude_words_none_when_start_above_screen_top() {
    let src = asked(40);
    let rows: Vec<&str> = src.split('\n').collect();
    let idx = rows
        .iter()
        .position(|r| r.starts_with("● The file"))
        .unwrap();
    let cut = rows[idx + 1..].join("\n");
    let prompt = parse_claude(&cut).unwrap();
    assert_eq!(prompt.title, "Fix");
    assert_eq!(prompt.screen_words, None);
}

// test 37: "reads no words over a collapsed group of tool calls, its bullet drawn or not (live 2.1.311, 43 columns)"
#[test]
fn claude_words_none_over_collapsed_tool_group() {
    let tools = read_fixture("claude-question-tools-2.1.311-43.txt");
    for screen in [
        tools.clone(),
        tools.replace(
            "  Read 2 files (ctrl+o to expand)",
            "● Read 2 files (ctrl+o to expand)",
        ),
    ] {
        let prompt = parse_claude(&screen).unwrap();
        assert_eq!(prompt.title, "File");
        assert_eq!(prompt.question, "Which file should I fix?");
        assert_eq!(prompt.screen_words, None);
    }
    let wrapped_tools = with_above(
        &asked(40),
        &[
            "● Searched for 2 patterns, read 1 file (ctrl+o",
            "  to expand)",
            "",
        ],
    );
    assert_eq!(parse_claude(&wrapped_tools).unwrap().screen_words, None);
}

// test 38: "reads no words over a plugin's MCP call"
#[test]
fn claude_words_none_over_mcp_call() {
    let screen = with_above(&asked(40), &["● plugin/thing - do (MCP)(x: 1)", ""]);
    assert_eq!(parse_claude(&screen).unwrap().screen_words, None);
}

// test 39: "reads no words of an earlier turn over a rule that is not the question's own"
#[test]
fn claude_words_none_over_earlier_turn_rule() {
    let src = asked(40);
    let rows: Vec<&str> = src.split('\n').collect();
    let start = rows
        .iter()
        .position(|r| r.starts_with("● The file"))
        .unwrap();
    let rule_re = Regex::new(r"^─{8,}$").unwrap();
    let rule = rows
        .iter()
        .enumerate()
        .skip(start + 1)
        .find(|(_, r)| rule_re.is_match(r))
        .map(|(i, _)| i)
        .unwrap();
    let divider = "─".repeat(40);
    let mut out: Vec<&str> = Vec::new();
    out.extend_from_slice(&rows[..start]);
    out.push("● Earlier task: Rewrite is safest.");
    out.push(&divider);
    out.push("❯ New task: use Patch.");
    out.push("");
    out.extend_from_slice(&rows[rule + 1..]);
    let prompt = parse_claude(&out.join("\n")).unwrap();
    assert_eq!(prompt.title, "Fix");
    assert_eq!(prompt.screen_words, None);
}

// test 40: "keeps the breaks of a command, a path or a URL: joining them could change what they say"
#[test]
fn claude_words_keeps_breaks_of_command_path_or_url() {
    let s1 = with_above(
        &asked(40),
        &[
            "● Use this shell snippet:",
            "  # Safety: do not remove saved backups.",
            "  rm -rf backups",
            "",
        ],
    );
    assert_eq!(
        parse_claude(&s1).unwrap().screen_words.as_deref(),
        Some("Use this shell snippet:\n# Safety: do not remove saved backups.\nrm -rf backups")
    );
    let s2 = with_above(
        &asked(40),
        &[
            "● See https://example.com/docs/very/long",
            "  /path/to/the/page for the details.",
            "",
        ],
    );
    assert_eq!(
        parse_claude(&s2).unwrap().screen_words.as_deref(),
        Some("See https://example.com/docs/very/long\n/path/to/the/page for the details.")
    );
}

// test 41: "keeps two commands on their lines"
#[test]
fn claude_words_keeps_two_commands_on_their_lines() {
    let screen = with_above(
        &asked(40),
        &[
            "● Run these:",
            "  git log --oneline --decorate --graph",
            "  git status",
            "",
        ],
    );
    assert_eq!(
        parse_claude(&screen).unwrap().screen_words.as_deref(),
        Some("Run these:\ngit log --oneline --decorate --graph\ngit status")
    );
}

// test 42: "keeps commands without options on their lines, though the first one fills the pane"
#[test]
fn claude_words_keeps_commands_without_options() {
    let screen = with_above(
        &asked(40),
        &[
            "● Merge and push:",
            "",
            "  git merge experimental-feature-branch",
            "  git push",
            "",
        ],
    );
    assert_eq!(
        parse_claude(&screen).unwrap().screen_words.as_deref(),
        Some("Merge and push:\n\ngit merge experimental-feature-branch\ngit push")
    );
}

// test 43: "keeps command lines apart in a paragraph that ends in a path with a period"
#[test]
fn claude_words_keeps_command_lines_apart_with_path_period() {
    let screen = with_above(
        &asked(40),
        &[
            "● Merge and push:",
            "",
            "  git merge experimental-feature-branch",
            "  git push",
            "  docs/release-notes.md.",
            "",
        ],
    );
    assert_eq!(
        parse_claude(&screen).unwrap().screen_words.as_deref(),
        Some(
            "Merge and push:\n\ngit merge experimental-feature-branch\ngit push\ndocs/release-notes.md."
        )
    );
}

// test 44: "keeps command lines apart when text follows them with no blank line"
#[test]
fn claude_words_keeps_command_lines_apart_before_text() {
    let screen = with_above(
        &asked(40),
        &[
            "● Merge and push:",
            "",
            "  git merge experimental-feature-branch",
            "  git push",
            "  Then the branch is on the remote.",
            "",
        ],
    );
    assert_eq!(
        parse_claude(&screen).unwrap().screen_words.as_deref(),
        Some(
            "Merge and push:\n\ngit merge experimental-feature-branch\ngit push\nThen the branch is on the remote."
        )
    );
}

// test 45: "reads Korean prose with a word in parentheses as Claude's words, not a tool call"
#[test]
fn claude_words_korean_prose_with_parentheses() {
    let screen = with_above(&asked(40), &["● 패치(Patch)는 기존 내용을 보존합니다.", ""]);
    assert_eq!(
        parse_claude(&screen).unwrap().screen_words.as_deref(),
        Some("패치(Patch)는 기존 내용을 보존합니다.")
    );
}

// test 46: "joins Korean at its spaces, and Chinese without one only where the line was full"
#[test]
fn claude_words_joins_korean_and_chinese() {
    let ko = with_above(
        &asked(40),
        &[
            "● 마지막 줄에 줄바꿈이 빠져 있어서",
            "  파일이 깔끔하게 끝나지 않습니다.",
            "",
        ],
    );
    assert_eq!(
        parse_claude(&ko).unwrap().screen_words.as_deref(),
        Some("마지막 줄에 줄바꿈이 빠져 있어서 파일이 깔끔하게 끝나지 않습니다.")
    );
    let zh_full = with_above(
        &asked(40),
        &["● 文件最后一行缺少换行符所以文件没有正常", "  地结束。", ""],
    );
    assert_eq!(
        parse_claude(&zh_full).unwrap().screen_words.as_deref(),
        Some("文件最后一行缺少换行符所以文件没有正常地结束。")
    );
    let zh_short = with_above(
        &asked(40),
        &["● 文件缺少换行符。", "  请选择修复方式。", ""],
    );
    assert_eq!(
        parse_claude(&zh_short).unwrap().screen_words.as_deref(),
        Some("文件缺少换行符。\n请选择修复方式。")
    );
}

// test 47: "keeps a list's items on lines of their own"
#[test]
fn claude_words_keeps_list_items_separate() {
    let screen = with_above(
        &asked(40),
        &[
            "● Two ways to fix it:",
            "  - Patch: add the missing newline to",
            "    the end of the last line.",
            "  - Rewrite: rewrite the whole file.",
            "",
        ],
    );
    assert_eq!(
        parse_claude(&screen).unwrap().screen_words.as_deref(),
        Some(
            "Two ways to fix it:\n- Patch: add the missing newline to the end of the last line.\n- Rewrite: rewrite the whole file."
        )
    );
}

// ============================================================================
// Claude Code's question tabs as the card's steps (6 tests)
// ============================================================================

fn steps_tuples(prompt: &InteractivePrompt) -> Option<Vec<(&str, bool, bool, bool)>> {
    prompt.steps.as_ref().map(|s| {
        s.iter()
            .map(|st| {
                (
                    st.label.as_str(),
                    st.answered,
                    st.current,
                    st.can_navigate.unwrap_or(false),
                )
            })
            .collect()
    })
}

// test 48: "offers the other tabs from the one drawn on a background, and Back from all but the first"
#[test]
fn claude_tabs_offers_other_tabs_and_back() {
    let first = parse_claude(&tabs_panel("first")).unwrap();
    assert_eq!(first.title, "Device · 1 of 2");
    assert_eq!(first.question, "Which device do you use?");
    assert_eq!(
        steps_tuples(&first).unwrap(),
        vec![
            ("Device", false, true, false),
            ("Symptoms", false, false, true),
            ("Submit", false, false, true),
        ]
    );
    assert_eq!(first.can_step_back, None);

    let back = parse_claude(&tabs_panel("first-answered")).unwrap();
    assert_eq!(back.title, "Device · 1 of 2");
    assert_eq!(back.question, "Which device do you use?");
    assert_eq!(
        steps_tuples(&back).unwrap(),
        vec![
            ("Device", true, true, false),
            ("Symptoms", false, false, true),
            ("Submit", false, false, true),
        ]
    );

    let second = parse_claude(&tabs_panel("second")).unwrap();
    assert_eq!(second.title, "Symptoms · 2 of 2");
    assert_eq!(second.can_step_back, Some(true));
    assert_eq!(
        steps_tuples(&second).unwrap(),
        vec![
            ("Device", true, false, true),
            ("Symptoms", false, true, false),
            ("Submit", false, false, true),
        ]
    );
}

// test 49: "tells two tabs apart that ask the same question with the same options"
#[test]
fn claude_tabs_tells_identical_tabs_apart() {
    let bar = |lit: usize| -> String {
        let tabs = [" ☐ Device ", " ☐ Device ", " ✔ Submit "];
        let joined: String = tabs
            .iter()
            .enumerate()
            .map(|(at, tab)| {
                if at == lit {
                    format!("\x1b[38;2;0;0;0m\x1b[48;2;177;185;249m{tab}\x1b[0m")
                } else {
                    (*tab).to_string()
                }
            })
            .collect();
        format!("← {joined} →")
    };
    let on = |lit: usize| -> String {
        tabs_panel("first")
            .split('\n')
            .map(|line| {
                if strip_ansi(line).starts_with('←') {
                    bar(lit)
                } else {
                    line.to_string()
                }
            })
            .collect::<Vec<_>>()
            .join("\n")
    };
    let first = parse_claude(&on(0)).unwrap();
    let second = parse_claude(&on(1)).unwrap();
    assert_eq!(first.question, second.question);
    assert!(first.steps.as_ref().unwrap()[0].current);
    assert!(second.steps.as_ref().unwrap()[1].current);
    assert_ne!(first.id, second.id);
}

// test 50: "keeps the tab shown beside the diff panel drawn without its edge (#2730)"
#[test]
fn claude_tabs_kept_beside_edgeless_diff_panel() {
    let bar = |lit: usize| -> String {
        let tabs = [" ☐ Device ", " ☐ Device ", " ✔ Submit "];
        let joined: String = tabs
            .iter()
            .enumerate()
            .map(|(at, tab)| {
                if at == lit {
                    format!("\x1b[38;2;0;0;0m\x1b[48;2;177;185;249m{tab}\x1b[0m")
                } else {
                    (*tab).to_string()
                }
            })
            .collect();
        format!("← {joined} →")
    };
    let rule_re = Regex::new(r"─{100,}").unwrap();
    let on = |lit: usize| -> String {
        let base = tabs_panel("first");
        let replaced = rule_re.replace_all(&base, "─".repeat(108));
        let mut lines = vec![format!("{:<195}✕", "Claude Code")];
        lines.extend(replaced.split('\n').map(|line| {
            if strip_ansi(line).starts_with('←') {
                bar(lit)
            } else {
                line.to_string()
            }
        }));
        lines.push(format!(
            "{}+3 files edited before this session (show)",
            " ".repeat(109)
        ));
        lines.join("\n")
    };
    let first = parse_claude(&on(0)).unwrap();
    let second = parse_claude(&on(1)).unwrap();
    assert!(first.steps.as_ref().unwrap()[0].current);
    assert!(second.steps.as_ref().unwrap()[1].current);
    assert_ne!(first.id, second.id);
}

// test 51: "gives the review its steps and Back"
#[test]
fn claude_tabs_gives_review_steps_and_back() {
    let review = parse_claude(&tabs_panel("review")).unwrap();
    assert_eq!(review.kind, PromptKind::Menu);
    assert_eq!(review.title, "Review your answers");
    assert_eq!(review.can_step_back, Some(true));
    assert_eq!(
        steps_tuples(&review).unwrap(),
        vec![
            ("Device", true, false, true),
            ("Symptoms", true, false, true),
            ("Submit", false, true, false),
        ]
    );

    let review_back = parse_claude(&tabs_panel("review-back")).unwrap();
    assert_eq!(review_back.title, "Symptoms · 2 of 2");
    assert_eq!(review_back.question, "Which problems do you see?");
    assert_eq!(review_back.can_step_back, Some(true));
}

// test 52: "reads Claude Code 2.1.336's review, which asks no question over its rows"
#[test]
fn claude_tabs_reads_2_1_336_review() {
    let screen = read_fixture("claude-tabs-2.1.336-review-100.ansi");
    for shown in [screen.clone(), strip_ansi(&screen)] {
        let parsed = parse_claude_parsed(&shown).unwrap();
        let review = &parsed.prompt;
        assert_eq!(review.kind, PromptKind::Menu);
        assert_eq!(review.title, "Review your answers");
        assert_eq!(review.question, "Submit your answers?");
        assert_eq!(
            review.answers,
            Some(vec![
                InteractivePromptAnswer {
                    question: Some("Pick a color".into()),
                    answer: Some("Red".into()),
                    note: None,
                },
                InteractivePromptAnswer {
                    question: Some("Pick a size".into()),
                    answer: Some("Large".into()),
                    note: None,
                },
            ])
        );
        let expected_own = OwnText {
            title: Some(card_text("Review your answers")),
            question: Some(card_text("Submit your answers?")),
            ..Default::default()
        };
        assert_eq!(review.own_text, Some(expected_own));
        assert_eq!(
            labels(Some(review)).unwrap(),
            vec!["Submit answers", "Cancel"]
        );
        assert_eq!(
            answer_keys(
                &parsed,
                AnswerInput {
                    option_index: Some(0),
                    ..Default::default()
                }
            )
            .unwrap(),
            vec![ks("enter")]
        );
    }

    let as_review =
        |text: &str| parse_claude(text).map(|p| p.title).as_deref() == Some("Review your answers");
    assert!(!as_review(
        &screen.replace("Review your answers", "Your answers")
    ));
    assert!(!as_review(&screen.replace("→ ", "- ")));
    assert!(!as_review(&screen.replace("Cancel", "Edit answers")));
}

// test 53: "offers no steps when the colors do not say which tab is shown, and keeps the card's id while it answers in order"
#[test]
fn claude_tabs_no_steps_when_colors_ambiguous() {
    for state in ["first", "first-answered", "second", "review", "review-back"] {
        let raw = tabs_panel(state);
        let colored = parse_claude(&raw).unwrap();
        let plain = parse_claude(&strip_ansi(&raw)).unwrap();
        assert_eq!(plain.steps, None, "{state}");
        assert_eq!(plain.can_step_back, None, "{state}");
        assert_eq!(
            colored.id == plain.id,
            matches!(state, "first" | "second" | "review"),
            "{state}"
        );
    }

    let two_lit = tabs_panel("first").replace(
        "\x1b[0m ☐ Symptoms ",
        "\x1b[0m\x1b[48;2;177;185;249m ☐ Symptoms \x1b[0m",
    );
    assert_eq!(parse_claude(&two_lit).unwrap().steps, None);

    let plain_bar = "\x1b[2m←  \x1b[22m ☐ Device \x1b[2m ☐ Symptoms  ✔ Submit  →\x1b[0m";
    let no_bg = tabs_panel("first")
        .split('\n')
        .map(|line| {
            if strip_ansi(line).starts_with('←') {
                plain_bar.to_string()
            } else {
                line.to_string()
            }
        })
        .collect::<Vec<_>>()
        .join("\n");
    let no_bg_prompt = parse_claude(&no_bg).unwrap();
    assert_eq!(no_bg_prompt.question, "Which device do you use?");
    assert_eq!(no_bg_prompt.steps, None);

    let cut = tabs_panel("first").replace("✔ Submit  →", "✔ Su");
    assert_eq!(parse_claude(&cut).unwrap().steps, None);
}

// ============================================================================
// the preview Claude draws for the option under its cursor (#1212) (7 tests)
// ============================================================================

fn shown_preview(option: &str, width: usize) -> Option<InteractivePrompt> {
    parse_claude(&read_fixture(&format!(
        "claude-question-preview-2.1.312-{option}-{width}.txt"
    )))
}

// test 54: "reads the box as drawn, for the option the cursor is on"
#[test]
fn claude_preview_reads_box_for_selected_option() {
    let expected_grid = OptionPreview {
        option_index: 0,
        text: "+--+ +--+\n|  | |  |\n+--+ +--+\ngrid of cards".into(),
        hidden_lines: None,
    };
    assert_eq!(
        shown_preview("grid", 119).unwrap().option_preview,
        Some(expected_grid.clone())
    );
    assert_eq!(
        shown_preview("grid", 67).unwrap().option_preview,
        Some(expected_grid)
    );
    let wide_text = (0..4)
        .map(|_| "wide wide wide wide wide wide\n wide wide wide wide wide")
        .collect::<Vec<_>>()
        .join("\n");
    let wide_text = wide_text.strip_suffix(" wide").unwrap().to_string();
    assert_eq!(
        shown_preview("wide", 67).unwrap().option_preview,
        Some(OptionPreview {
            option_index: 1,
            text: wide_text,
            hidden_lines: None,
        })
    );
}

// test 55: "says how many rows Claude cut from a long preview"
#[test]
fn claude_preview_reports_hidden_lines() {
    let rows = |count: usize| -> String {
        (1..=count)
            .map(|i| format!("row {i}"))
            .collect::<Vec<_>>()
            .join("\n")
    };
    assert_eq!(
        shown_preview("tall", 119).unwrap().option_preview,
        Some(OptionPreview {
            option_index: 2,
            text: rows(14),
            hidden_lines: Some(31),
        })
    );
    assert_eq!(
        shown_preview("tall", 67).unwrap().option_preview,
        Some(OptionPreview {
            option_index: 2,
            text: rows(12),
            hidden_lines: Some(33),
        })
    );
}

// test 56: "keeps the preview out of the card's id, and the options as without it"
#[test]
fn claude_preview_kept_out_of_card_id() {
    let cards: Vec<InteractivePrompt> = ["grid", "wide", "tall"]
        .into_iter()
        .map(|o| shown_preview(o, 119).unwrap())
        .collect();
    assert_eq!(cards[0].id, cards[1].id);
    assert_eq!(cards[1].id, cards[2].id);
    assert_eq!(
        labels(Some(&cards[0])).unwrap(),
        vec!["Grid", "Wide", "Tall"]
    );
}

// test 57: "reads only the box beside the menu, between its edges (#3060 review)"
#[test]
fn claude_preview_reads_only_box_beside_menu() {
    let screen = read_fixture("claude-question-preview-2.1.312-grid-67.txt");
    let expected = OptionPreview {
        option_index: 0,
        text: "+--+ +--+\n|  | |  |\n+--+ +--+\ngrid of cards".into(),
        hidden_lines: None,
    };
    let box_str = [
        format!("{}┌{}┐", " ".repeat(34), "─".repeat(31)),
        format!("{}│ {:<30}│", " ".repeat(34), "PRIVATE USER TEXT"),
        format!("{}└{}┘", " ".repeat(34), "─".repeat(31)),
    ]
    .join("\n");
    let above = screen.replace(" ☐ Layout", &format!("{box_str}\n ☐ Layout"));
    assert_eq!(
        parse_claude(&above).unwrap().option_preview,
        Some(expected.clone())
    );

    let beside = screen.replace(
        "│ grid of cards                 │",
        "│ grid of cards                 │ OUTSIDE PANEL TEXT",
    );
    assert_eq!(
        parse_claude(&beside).unwrap().option_preview.unwrap().text,
        expected.text
    );
}

// test 58: "cuts the options at the preview box, not at a box drawn above them (#3062)"
#[test]
fn claude_preview_cuts_options_at_preview_box_not_above() {
    let screen = read_fixture("claude-question-preview-2.1.312-grid-67.txt");
    let diagram = [
        format!("{}┌──────┐", " ".repeat(20)),
        format!("{}│ api  │", " ".repeat(20)),
        format!("{}└──────┘", " ".repeat(20)),
    ]
    .join("\n");
    let card =
        parse_claude(&screen.replace(" ☐ Layout", &format!("{diagram}\n ☐ Layout"))).unwrap();
    let baseline = shown_preview("grid", 67).unwrap();
    assert_eq!(card.options, baseline.options);
    assert_eq!(card.id, baseline.id);
    assert_eq!(
        card.option_preview,
        Some(OptionPreview {
            option_index: 0,
            text: "+--+ +--+\n|  | |  |\n+--+ +--+\ngrid of cards".into(),
            hidden_lines: None,
        })
    );

    let label = parse_claude(&screen.replace(
        "❯ 1. Grid                         ┌",
        "❯ 1. API  ┌────┐                  ┌",
    ))
    .unwrap();
    assert_eq!(
        labels(Some(&label)).unwrap(),
        vec!["API  ┌────┐", "Wide", "Tall"]
    );
    assert_eq!(
        label.option_preview.unwrap().text,
        "+--+ +--+\n|  | |  |\n+--+ +--+\ngrid of cards"
    );

    let asked = parse_claude(&screen.replace(
        "\nWhich layout?\n",
        &format!("\nWhich layout?{}│ keep this │\n", " ".repeat(21)),
    ))
    .unwrap();
    assert!(asked.question.contains("keep this"));
}

// test 59: "shows no preview from a box too narrow to read, and still the card"
#[test]
fn claude_preview_skips_box_too_narrow() {
    let screen = read_fixture("claude-question-preview-2.1.312-grid-40.txt");
    let re = Regex::new(r"├─── ✂ ─── 10\n\s+lines hidden ┤").unwrap();
    let alt = re.replace(&screen, "├────┤").into_owned();
    for drawn in [screen, alt] {
        let narrow = parse_claude(&drawn).unwrap();
        assert_eq!(labels(Some(&narrow)).unwrap(), vec!["Grid", "Wide", "Tall"]);
        assert_eq!(narrow.option_preview, None);
    }
}

// test 60: "leaves a question without previews as it was"
#[test]
fn claude_preview_leaves_plain_question_unchanged() {
    let plain = parse_claude(&read_fixture("claude-question-words-2.1.311-120.txt")).unwrap();
    assert_eq!(plain.kind, PromptKind::Question);
    assert_eq!(plain.option_preview, None);
}
