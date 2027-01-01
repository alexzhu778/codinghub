use ovis_agent_rules::codex_steering::{
    agy_steering_pending, codex_steering_pending, interrupt_codex_steering,
    strip_vt_control_characters, CodexSteeringContext, SteeringError, SteeringIo, SteeringOutcome,
    STEERING_HINT,
};

fn frame(header: &str, composer: &str) -> String {
    format!(
        "› earlier input\n• Working (2s • esc to interrupt)\n• {header}\n  ↳ send this now\n{composer}\n  gpt-6.1 default · /workspace\n"
    )
}

fn default_frame() -> String {
    frame(STEERING_HINT, "› Ask Codex to do anything")
}

fn working_ctx() -> CodexSteeringContext {
    CodexSteeringContext {
        agent: Some("codex".into()),
        working: true,
        screen: "• Working (2s • esc to interrupt)\n› send this now\n".into(),
    }
}

fn pending_ctx() -> CodexSteeringContext {
    CodexSteeringContext {
        agent: Some("codex".into()),
        working: true,
        screen: default_frame(),
    }
}

fn live_screen(entries: &str) -> String {
    format!(
        "› first task\n• Working (13s • esc to interrupt)\n• {STEERING_HINT}\n{entries}› Ask Codex to do anything\n  gpt-5.1 default · /tmp/work · ⠇\n  ← for agents · ? for shortcuts                                    ⚠ 1 warning · f2 to view\n"
    )
}

fn long_msg() -> String {
    let words: Vec<String> = (0..120).map(|i| format!("w{i}")).collect();
    format!("LLLL {}", words.join(" "))
}

struct MockIo {
    contexts: Vec<CodexSteeringContext>,
    now: u64,
    reads: usize,
    effects: Vec<String>,
    read_error: Option<String>,
    advance_on_read: u64,
    advance_on_press: u64,
}

impl MockIo {
    fn new(contexts: Vec<CodexSteeringContext>) -> Self {
        Self {
            contexts,
            now: 0,
            reads: 0,
            effects: Vec::new(),
            read_error: None,
            advance_on_read: 0,
            advance_on_press: 0,
        }
    }
}

impl SteeringIo for MockIo {
    type Error = String;

    fn read(&mut self) -> Result<CodexSteeringContext, Self::Error> {
        if let Some(err) = &self.read_error {
            return Err(err.clone());
        }
        if self.advance_on_read > 0 {
            self.now += self.advance_on_read;
        }
        let idx = self.reads.min(self.contexts.len() - 1);
        self.reads += 1;
        Ok(self.contexts[idx].clone())
    }

    fn press(&mut self, key: &str, deadline: u64) -> Result<(), Self::Error> {
        if self.advance_on_press > 0 {
            self.now += self.advance_on_press;
        }
        let fresh = self.now < deadline;
        self.effects.push(if fresh {
            key.to_string()
        } else {
            format!("{key} withheld")
        });
        Ok(())
    }

    fn restarting(&mut self) {
        self.effects.push("restart gate".into());
    }

    fn now(&mut self) -> u64 {
        self.now
    }

    fn wait(&mut self, ms: u64) {
        self.now += ms;
    }
}

// --- Pure-Rust ANSI/VT stripping parity test ---
#[test]
fn strip_vt_control_characters_matches_node_bun() {
    assert_eq!(strip_vt_control_characters("\x1b[31mhello\x1b[0m"), "hello");
    assert_eq!(
        strip_vt_control_characters("\x1b[38;5;196mred\x1b[m"),
        "red"
    );
    assert_eq!(
        strip_vt_control_characters("\x1b[?25lhidden\x1b[?25h"),
        "hidden"
    );
    assert_eq!(
        strip_vt_control_characters("\x1b]8;;https://example.com\x1b\\link\x1b]8;;\x1b\\"),
        "link"
    );
    assert_eq!(
        strip_vt_control_characters("\u{009B}31m8bit\u{009B}0m"),
        "8bit"
    );
    assert_eq!(
        strip_vt_control_characters("plain\t\r\n text"),
        "plain\t\r\n text"
    );
}

// --- Describe: "Codex's live steering buffer" ---

// Original: "recognizes the native pending-steering panel beside an empty composer"
#[test]
fn recognizes_the_native_pending_steering_panel_beside_an_empty_composer() {
    assert!(codex_steering_pending(
        &default_frame(),
        "send this now",
        false
    ));
    assert!(codex_steering_pending(
        &frame(STEERING_HINT, "›"),
        "send this now",
        false
    ));
}

// Original: "recognizes a narrow pane's wrapped native hint"
#[test]
fn recognizes_a_narrow_panes_wrapped_native_hint() {
    assert!(codex_steering_pending(
        &frame(
            "Messages to be submitted after next tool\ncall (press esc to interrupt and send\nimmediately)",
            "› Ask Codex to do anything"
        ),
        "send this now",
        false
    ));
}

// Original: `recognizes a working turn lasting ${elapsed}` (3 cases)
#[test]
fn recognizes_a_working_turn_lasting_1m_12s() {
    assert!(codex_steering_pending(
        &default_frame().replace("2s • esc", "1m 12s • esc"),
        "send this now",
        false
    ));
}

#[test]
fn recognizes_a_working_turn_lasting_1h_2m_3s() {
    assert!(codex_steering_pending(
        &default_frame().replace("2s • esc", "1h 2m 3s • esc"),
        "send this now",
        false
    ));
}

#[test]
fn recognizes_a_working_turn_lasting_2m() {
    assert!(codex_steering_pending(
        &default_frame().replace("2s • esc", "2m • esc"),
        "send this now",
        false
    ));
}

// Original: `does not authorize Escape from ${name}` (7 cases)
#[test]
fn does_not_authorize_escape_from_quoted_hint() {
    let screen = format!(
        "› explain this\n{STEERING_HINT}\n• Working (2s • esc to interrupt)\n› Ask Codex to do anything\n"
    );
    assert!(!codex_steering_pending(&screen, "send this now", false));
}

#[test]
fn does_not_authorize_escape_from_old_panel_above_a_newer_turn() {
    let screen = format!(
        "{}\n• Working (3s • esc to interrupt)\n› Ask Codex to do anything\n",
        default_frame()
    );
    assert!(!codex_steering_pending(&screen, "send this now", false));
}

#[test]
fn does_not_authorize_escape_from_native_next_turn_queue() {
    assert!(!codex_steering_pending(
        &frame("Queued follow-up inputs", "› Ask Codex to do anything"),
        "send this now",
        false
    ));
}

#[test]
fn does_not_authorize_escape_from_nonempty_composer() {
    assert!(!codex_steering_pending(
        &frame(STEERING_HINT, "› unsent user draft"),
        "send this now",
        false
    ));
}

#[test]
fn does_not_authorize_escape_from_missing_pending_message() {
    assert!(!codex_steering_pending(
        &default_frame().replace("  ↳ send this now\n", ""),
        "send this now",
        false
    ));
}

#[test]
fn does_not_authorize_escape_from_no_native_working_status() {
    assert!(!codex_steering_pending(
        &default_frame().replace("• Working (2s • esc to interrupt)\n", ""),
        "send this now",
        false
    ));
}

#[test]
fn does_not_authorize_escape_from_another_open_ui_after_the_composer() {
    let screen = format!(
        "{}Select Model and Effort\nenter select · esc back\n",
        default_frame()
    );
    assert!(!codex_steering_pending(&screen, "send this now", false));
}

// Original: "recognizes Codex 0.162's panel above its shortcuts hint"
#[test]
fn recognizes_codex_0_162s_panel_above_its_shortcuts_hint() {
    assert!(codex_steering_pending(
        &live_screen("  ↳ send this now\n"),
        "send this now",
        false
    ));
}

// Original: "recognizes the panel above Codex 0.164's Fast-mode footer"
#[test]
fn recognizes_the_panel_above_codex_0_164s_fast_mode_footer() {
    let fast = live_screen("  ↳ send this now\n").replace(
        "  gpt-5.1 default · /tmp/work · ⠇",
        "  gpt-6.1 high fast · ~/work · Fix the flaky test · Main [default]",
    );
    assert!(codex_steering_pending(&fast, "send this now", false));
    assert!(!codex_steering_pending(
        &fast.replace("high fast ·", "high faster ·"),
        "send this now",
        false
    ));
}

// Original: "matches the submitted message however Codex wrapped or cut it"
#[test]
fn matches_the_submitted_message_however_codex_wrapped_or_cut_it() {
    assert!(codex_steering_pending(
        &live_screen(
            "  ↳ older entry\n  ↳ second message that wraps around\n    the narrow pane\n"
        ),
        "second message that wraps around the narrow pane",
        false
    ));
    assert!(codex_steering_pending(
        &live_screen("  ↳ line one\n    line two\n"),
        "line one\nline two",
        false
    ));
    assert!(codex_steering_pending(
        &live_screen("  ↳ LLLL w0 w1 w2\n    w3 w4 w5\n    …\n"),
        &long_msg(),
        false
    ));
}

// Original: "reads a message whose own second line starts with the arrow"
#[test]
fn reads_a_message_whose_own_second_line_starts_with_the_arrow() {
    assert!(codex_steering_pending(
        &live_screen("  ↳ explain\n    ↳ send this now\n"),
        "explain\n↳ send this now",
        false
    ));
    assert!(!codex_steering_pending(
        &live_screen("  ↳ explain\n    ↳ send this now\n"),
        "send this now",
        false
    ));
}

// Original: "compares only the steering section's last entry, not a later section's"
#[test]
fn compares_only_the_steering_sections_last_entry_not_a_later_sections() {
    let sections =
        "  ↳ older steer\n• Messages to be submitted at end of turn\n  ↳ send this now\n";
    assert!(!codex_steering_pending(
        &live_screen(sections),
        "send this now",
        false
    ));
    assert!(codex_steering_pending(
        &live_screen(
            "  ↳ send this now\n• Messages to be submitted at end of turn\n  ↳ queued for later\n"
        ),
        "send this now",
        false
    ));
}

// Original: "takes a trailing ellipsis for a cut only on its own row"
#[test]
fn takes_a_trailing_ellipsis_for_a_cut_only_on_its_own_row() {
    assert!(!codex_steering_pending(
        &live_screen("  ↳ wait…\n"),
        "wait for tests",
        false
    ));
    assert!(codex_steering_pending(
        &live_screen("  ↳ wait…\n"),
        "wait…",
        false
    ));
    assert!(!codex_steering_pending(
        &live_screen("  ↳ …\n"),
        "anything",
        false
    ));
}

fn without_shortcuts(screen: &str) -> String {
    screen
        .lines()
        .filter(|line| !line.contains("for shortcuts"))
        .collect::<Vec<_>>()
        .join("\n")
        + "\n"
}

// Original: `does not take ${name} for the submitted message` (4 cases)
#[test]
fn does_not_take_an_entry_that_was_already_waiting() {
    let s = live_screen("  ↳ older entry\n");
    assert!(!codex_steering_pending(&s, "send this now", false));
    assert!(!codex_steering_pending(
        &without_shortcuts(&s),
        "send this now",
        false
    ));
}

#[test]
fn does_not_take_an_older_entry_above_the_newest_one() {
    let s = live_screen("  ↳ send this now\n  ↳ typed in the terminal\n");
    assert!(!codex_steering_pending(&s, "send this now", false));
    assert!(!codex_steering_pending(
        &without_shortcuts(&s),
        "send this now",
        false
    ));
}

#[test]
fn does_not_take_a_cut_entry_of_another_message() {
    let s = live_screen("  ↳ LLLL w0 w1 w9\n    …\n");
    let l = long_msg();
    assert!(!codex_steering_pending(&s, &l, false));
    assert!(!codex_steering_pending(&without_shortcuts(&s), &l, false));
}

#[test]
fn does_not_take_an_empty_message() {
    let s = live_screen("  ↳ older entry\n");
    assert!(!codex_steering_pending(&s, " ", false));
    assert!(!codex_steering_pending(&without_shortcuts(&s), " ", false));
}

// --- Describe: "explicit Codex Send now" ---

// Original: "arms the restart gate before one Escape on a freshly checked native panel"
#[test]
fn arms_the_restart_gate_before_one_escape_on_a_freshly_checked_native_panel() {
    let mut io = MockIo::new(vec![pending_ctx()]);
    let res = interrupt_codex_steering(true, "send this now", &working_ctx(), &mut io);
    assert_eq!(res, Ok(Some(SteeringOutcome::Unconfirmed)));
    assert_eq!(io.effects, vec!["restart gate", "Escape"]);
    assert_eq!(io.reads, 1);
}

// Original: "interrupts Ultra's pending panel with either empty composer form"
#[test]
fn interrupts_ultras_pending_panel_with_either_empty_composer_form() {
    for composer in ["»", "» Ask Codex to do anything"] {
        let ultra = CodexSteeringContext {
            screen: frame(STEERING_HINT, composer).replace("default ·", "ultra ·"),
            ..working_ctx()
        };
        let mut io = MockIo::new(vec![ultra]);
        let res = interrupt_codex_steering(true, "send this now", &working_ctx(), &mut io);
        assert_eq!(res, Ok(Some(SteeringOutcome::Unconfirmed)));
        assert_eq!(io.effects, vec!["restart gate", "Escape"]);
        assert_eq!(io.reads, 1);
    }
}

// Original: "does not infer delivery from a panel under the background-terminal status"
#[test]
fn does_not_infer_delivery_from_a_panel_under_the_background_terminal_status() {
    let bg_screen = default_frame().replace(
        "• Working (2s • esc to interrupt)",
        "Working (2s • esc to interrupt) · 1 background terminal running · /ps to view · /stop to close",
    );
    let background = CodexSteeringContext {
        screen: bg_screen.clone(),
        ..working_ctx()
    };
    let mut io = MockIo::new(vec![background]);
    let res = interrupt_codex_steering(true, "send this now", &working_ctx(), &mut io);
    assert_eq!(res, Err(SteeringError::Unconfirmed));
    assert!(io.effects.is_empty());

    let unrelated = CodexSteeringContext {
        screen: bg_screen.replace("↳ send this now", "↳ something else"),
        ..working_ctx()
    };
    let mut io2 = MockIo::new(vec![unrelated]);
    let res2 = interrupt_codex_steering(true, "send this now", &working_ctx(), &mut io2);
    assert_eq!(res2, Err(SteeringError::Unconfirmed));
    assert!(io2.effects.is_empty());
}

const LIVE_STATUS: &str =
    "Working (5s • esc to interrupt) · 1 background terminal running · /ps to view · /stop to close";
const LIVE_COMPOSER: &str =
    "› Ask Codex to do anything\n  GPT-6.2-Sol default · /workspace\n  ← for agents · ? for shortcuts";

fn live_ctx(history: &str, composer: &str) -> CodexSteeringContext {
    CodexSteeringContext {
        agent: Some("codex".into()),
        working: true,
        screen: format!("\n{history}\n\n{LIVE_STATUS}\n\n{composer}\n"),
    }
}

// Original: `never interrupts an older identical entry under %s` (2 cases)
#[test]
fn never_interrupts_an_older_identical_entry_under_background_status() {
    let queued = CodexSteeringContext {
        screen: default_frame().replace("• Working (2s • esc to interrupt)", LIVE_STATUS),
        ..working_ctx()
    };
    let submitted = CodexSteeringContext {
        screen: queued
            .screen
            .replace("› Ask Codex to do anything", "› send this now"),
        ..queued.clone()
    };
    let mut io = MockIo::new(vec![queued]);
    assert_eq!(
        interrupt_codex_steering(true, "send this now", &submitted, &mut io),
        Err(SteeringError::Unconfirmed)
    );
    assert!(io.effects.is_empty());
}

#[test]
fn never_interrupts_an_older_identical_entry_under_working_status() {
    let queued = CodexSteeringContext {
        screen: default_frame(),
        ..working_ctx()
    };
    let submitted = CodexSteeringContext {
        screen: queued
            .screen
            .replace("› Ask Codex to do anything", "› send this now"),
        ..queued.clone()
    };
    let mut io = MockIo::new(vec![queued]);
    assert_eq!(
        interrupt_codex_steering(true, "send this now", &submitted, &mut io),
        Err(SteeringError::Unconfirmed)
    );
    assert!(io.effects.is_empty());
}

// Original: "cannot confirm an active-turn message from terminal scrollback alone"
#[test]
fn cannot_confirm_an_active_turn_message_from_terminal_scrollback_alone() {
    let submitted = live_ctx(
        "› earlier input",
        &LIVE_COMPOSER.replace("Ask Codex to do anything", "send this now"),
    );
    let mut io = MockIo::new(vec![live_ctx(
        "› earlier input\n\n› send this now",
        LIVE_COMPOSER,
    )]);
    assert_eq!(
        interrupt_codex_steering(true, "send this now", &submitted, &mut io),
        Err(SteeringError::Unconfirmed)
    );
    assert!(io.effects.is_empty());
}

// Original: "does not credit an earlier terminal submission drawn after Chat pressed Enter"
#[test]
fn does_not_credit_an_earlier_terminal_submission_drawn_after_chat_pressed_enter() {
    let terminal_queue = "• Messages to be submitted at end of turn\n  ↳ repeat\n";
    let submitted = live_ctx(
        "› earlier input",
        &format!(
            "{terminal_queue}{}",
            LIVE_COMPOSER.replace("Ask Codex to do anything", "repeat")
        ),
    );
    let mut io = MockIo::new(vec![live_ctx(
        "› earlier input\n\n› repeat",
        &format!("{terminal_queue}{LIVE_COMPOSER}"),
    )]);
    assert_eq!(
        interrupt_codex_steering(true, "repeat", &submitted, &mut io),
        Err(SteeringError::Unconfirmed)
    );
    assert!(io.effects.is_empty());
}

// Original: "does not confirm the draft or an unchanged earlier occurrence of the same message"
#[test]
fn does_not_confirm_the_draft_or_an_unchanged_earlier_occurrence_of_the_same_message() {
    let submitted = live_ctx(
        "› send this now",
        &LIVE_COMPOSER.replace("Ask Codex to do anything", "send this now"),
    );
    let other_draft = LIVE_COMPOSER.replace("Ask Codex to do anything", "another draft");
    for current in [
        submitted.clone(),
        live_ctx("› send this now", LIVE_COMPOSER),
        live_ctx("› send this now\n\n  › send this now", LIVE_COMPOSER),
        live_ctx("› send this now\n\n› send this now", &other_draft),
        live_ctx(
            "› send this now\n\n› send this now\n\n› send this now",
            LIVE_COMPOSER,
        ),
    ] {
        let mut io = MockIo::new(vec![current]);
        assert_eq!(
            interrupt_codex_steering(true, "send this now", &submitted, &mut io),
            Err(SteeringError::Unconfirmed)
        );
        assert!(io.effects.is_empty());
    }
}

// Original: `never interrupts ${name}` (2 cases)
#[test]
fn never_interrupts_ordinary_send_racing_with_work() {
    let mut io = MockIo::new(vec![pending_ctx()]);
    assert_eq!(
        interrupt_codex_steering(false, "send this now", &working_ctx(), &mut io),
        Ok(None)
    );
    assert!(io.effects.is_empty());
    assert_eq!(io.reads, 0);
}

#[test]
fn never_interrupts_another_working_agent() {
    let mut io = MockIo::new(vec![pending_ctx()]);
    let claude = CodexSteeringContext {
        agent: Some("claude".into()),
        ..working_ctx()
    };
    assert_eq!(
        interrupt_codex_steering(true, "send this now", &claude, &mut io),
        Ok(None)
    );
    assert!(io.effects.is_empty());
    assert_eq!(io.reads, 0);
}

// Original: "checks after Enter when Codex was idle before it, without interrupting a newly visible turn"
#[test]
fn checks_after_enter_when_codex_was_idle_before_it() {
    let idle = CodexSteeringContext {
        working: false,
        ..working_ctx()
    };
    let mut turned = MockIo::new(vec![pending_ctx()]);
    assert_eq!(
        interrupt_codex_steering(true, "send this now", &idle, &mut turned),
        Ok(Some(SteeringOutcome::Unconfirmed))
    );
    assert!(turned.effects.is_empty());
    assert_eq!(turned.reads, 1);

    let mut still_idle = MockIo::new(vec![idle.clone()]);
    assert_eq!(
        interrupt_codex_steering(true, "send this now", &idle, &mut still_idle),
        Ok(None)
    );
    assert!(still_idle.effects.is_empty());
    assert_eq!(still_idle.reads, 1);
}

// Original: "waits for the native panel instead of appending Escape blindly"
#[test]
fn waits_for_the_native_panel_instead_of_appending_escape_blindly() {
    let mut io = MockIo::new(vec![working_ctx(), pending_ctx()]);
    assert_eq!(
        interrupt_codex_steering(true, "send this now", &working_ctx(), &mut io),
        Ok(Some(SteeringOutcome::Unconfirmed))
    );
    assert_eq!(io.reads, 2);
    assert!(io.now > 0);
    assert_eq!(io.effects, vec!["restart gate", "Escape"]);
}

// Original: "does not interrupt a turn that already finished after Enter"
#[test]
fn does_not_interrupt_a_turn_that_already_finished_after_enter() {
    let done = CodexSteeringContext {
        working: false,
        ..working_ctx()
    };
    let mut io = MockIo::new(vec![done]);
    assert_eq!(
        interrupt_codex_steering(true, "send this now", &working_ctx(), &mut io),
        Ok(Some(SteeringOutcome::Unconfirmed))
    );
    assert!(io.effects.is_empty());
    assert_eq!(io.reads, 1);
    assert_eq!(io.now, 0);
}

// Original: `keeps additional input cancelled after ${cause}` (5 cases)
#[test]
fn keeps_additional_input_cancelled_after_disconnected() {
    let mut io = MockIo::new(vec![pending_ctx()]);
    io.read_error = Some("disconnected".into());
    assert_eq!(
        interrupt_codex_steering(true, "send this now", &working_ctx(), &mut io),
        Err(SteeringError::Io("disconnected".into()))
    );
    assert!(io.effects.is_empty());
}

#[test]
fn keeps_additional_input_cancelled_after_read_only() {
    let mut io = MockIo::new(vec![pending_ctx()]);
    io.read_error = Some("read_only".into());
    assert_eq!(
        interrupt_codex_steering(true, "send this now", &working_ctx(), &mut io),
        Err(SteeringError::Io("read_only".into()))
    );
    assert!(io.effects.is_empty());
}

#[test]
fn keeps_additional_input_cancelled_after_agent_blocked() {
    let mut io = MockIo::new(vec![pending_ctx()]);
    io.read_error = Some("agent_blocked".into());
    assert_eq!(
        interrupt_codex_steering(true, "send this now", &working_ctx(), &mut io),
        Err(SteeringError::Io("agent_blocked".into()))
    );
    assert!(io.effects.is_empty());
}

#[test]
fn keeps_additional_input_cancelled_after_pending_target_changed() {
    let mut io = MockIo::new(vec![pending_ctx()]);
    io.read_error = Some("pending_target_changed".into());
    assert_eq!(
        interrupt_codex_steering(true, "send this now", &working_ctx(), &mut io),
        Err(SteeringError::Io("pending_target_changed".into()))
    );
    assert!(io.effects.is_empty());
}

#[test]
fn keeps_additional_input_cancelled_after_input_not_ready() {
    let mut io = MockIo::new(vec![pending_ctx()]);
    io.read_error = Some("input_not_ready".into());
    assert_eq!(
        interrupt_codex_steering(true, "send this now", &working_ctx(), &mut io),
        Err(SteeringError::Io("input_not_ready".into()))
    );
    assert!(io.effects.is_empty());
}

// Original: "does not claim success for working Codex without a recognized pending panel"
#[test]
fn does_not_claim_success_for_working_codex_without_a_recognized_pending_panel() {
    let mut io = MockIo::new(vec![CodexSteeringContext {
        screen: frame("Queued follow-up inputs", "› Ask Codex to do anything"),
        ..working_ctx()
    }]);
    assert_eq!(
        interrupt_codex_steering(true, "send this now", &working_ctx(), &mut io),
        Err(SteeringError::Unconfirmed)
    );
    assert!(io.effects.is_empty());
    assert!(io.now <= 1500);
}

// Original: "hands the key write a freshness check that fails once the deadline has passed"
#[test]
fn hands_the_key_write_a_freshness_check_that_fails_once_the_deadline_has_passed() {
    let mut io = MockIo::new(vec![pending_ctx()]);
    io.advance_on_press = 1600;
    assert_eq!(
        interrupt_codex_steering(true, "send this now", &working_ctx(), &mut io),
        Ok(Some(SteeringOutcome::Unconfirmed))
    );
    assert_eq!(io.effects, vec!["restart gate", "Escape withheld"]);
}

// Original: "checks the deadline again after a slow screen read before sending Escape"
#[test]
fn checks_the_deadline_again_after_a_slow_screen_read_before_sending_escape() {
    let mut io = MockIo::new(vec![working_ctx()]);
    io.advance_on_read = 1501;
    assert_eq!(
        interrupt_codex_steering(true, "send this now", &working_ctx(), &mut io),
        Err(SteeringError::Unconfirmed)
    );
    assert!(io.effects.is_empty());
}

// --- Describe: "agy's queued messages" ---

fn agy_screen(queued: &[&str]) -> String {
    let bar = "─".repeat(52);
    format!(
        "● Running (sleep 15; echo two) (ctrl+o to expand)\n⣷  Running command...\n{}\n{bar}\n>\n{bar}\n  Press up to edit queued messages\n",
        queued.join("\n")
    )
}

fn agy_working() -> CodexSteeringContext {
    CodexSteeringContext {
        agent: Some("agy".into()),
        working: true,
        screen: agy_screen(&["▸ send this now (alt+m to send immediately)"]),
    }
}

// Original: "recognizes the message just queued, whole or cut, as the last row above the input box"
#[test]
fn recognizes_the_message_just_queued_whole_or_cut_as_the_last_row_above_the_input_box() {
    assert!(agy_steering_pending(&agy_working().screen, "send this now"));
    assert!(agy_steering_pending(
        &agy_screen(&[
            "▸ Now run `sleep 40; echo five` as one tool call,...",
            "▸ LONGSTEER this is a... (alt+m to send immediately)",
        ]),
        "LONGSTEER this is a deliberately long queued message"
    ));
    assert!(agy_steering_pending(
        &agy_screen(&["▸ ... (alt+m to send immediately)"]),
        "..."
    ));
}

// Original: `ignores ${name}` (9 cases)
#[test]
fn ignores_another_message() {
    assert!(!agy_steering_pending(
        &agy_screen(&["▸ something else (alt+m to send immediately)"]),
        "send this now"
    ));
}

#[test]
fn ignores_an_earlier_message_under_this_one() {
    assert!(!agy_steering_pending(
        &agy_screen(&[
            "▸ send this now",
            "▸ something else (alt+m to send immediately)",
        ]),
        "send this now"
    ));
}

#[test]
fn ignores_a_hint_quoted_in_the_transcript() {
    let bar = "─".repeat(52);
    let screen =
        format!("▸ send this now (alt+m to send immediately)\nmore output\n{bar}\n>\n{bar}\n");
    assert!(!agy_steering_pending(&screen, "send this now"));
}

#[test]
fn ignores_no_queue() {
    assert!(!agy_steering_pending(
        &agy_screen(&["▸ Thought for 8s, 146 tokens"]),
        "send this now"
    ));
}

#[test]
fn ignores_a_row_cut_to_its_dots_alone() {
    assert!(!agy_steering_pending(
        &agy_screen(&["▸ ... (alt+m to send immediately)"]),
        "send this now"
    ));
}

#[test]
fn ignores_a_row_cut_to_its_ellipsis_alone() {
    assert!(!agy_steering_pending(
        &agy_screen(&["▸ … (alt+m to send immediately)"]),
        "send this now"
    ));
}

#[test]
fn ignores_a_draft_in_the_input_box() {
    let screen = agy_screen(&["▸ send this now (alt+m to send immediately)"])
        .replace("\n>\n", "\n> half a thought\n");
    assert!(!agy_steering_pending(&screen, "send this now"));
}

#[test]
fn ignores_a_draft_over_two_rows() {
    let screen = agy_screen(&["▸ send this now (alt+m to send immediately)"])
        .replace("\n>\n", "\n> half\n  a thought\n");
    assert!(!agy_steering_pending(&screen, "send this now"));
}

#[test]
fn ignores_a_pickers_row_in_place_of_the_input_box() {
    let screen = agy_screen(&["▸ send this now (alt+m to send immediately)"])
        .replace("\n>\n", "\n> Yes, I trust this folder\n");
    assert!(!agy_steering_pending(&screen, "send this now"));
}

// Original: "sends it now with alt+m, joining the turn at work rather than restarting it"
#[test]
fn sends_it_now_with_alt_m_joining_the_turn_at_work_rather_than_restarting_it() {
    let ctx = agy_working();
    let mut io = MockIo::new(vec![ctx.clone()]);
    assert_eq!(
        interrupt_codex_steering(true, "send this now", &ctx, &mut io),
        Ok(None)
    );
    assert_eq!(io.effects, vec!["alt+m"]);
}

// Original: "presses no key and says not sent now when agy still works with no queued row of the message shown"
#[test]
fn presses_no_key_and_says_not_sent_now_when_agy_still_works_with_no_queued_row() {
    let ctx = agy_working();
    let mut io = MockIo::new(vec![CodexSteeringContext {
        screen: agy_screen(&["● Thought for 2s"]),
        ..ctx.clone()
    }]);
    assert_eq!(
        interrupt_codex_steering(true, "send this now", &ctx, &mut io),
        Ok(Some(SteeringOutcome::Queued))
    );
    assert!(io.effects.is_empty());
    assert!(io.now >= 1500);
}

// Original: "never presses alt+m for an ordinary Send or one Codex's panel would take"
#[test]
fn never_presses_alt_m_for_an_ordinary_send_or_one_codexs_panel_would_take() {
    let ctx = agy_working();
    let mut io = MockIo::new(vec![ctx.clone()]);
    assert_eq!(
        interrupt_codex_steering(false, "send this now", &ctx, &mut io),
        Ok(None)
    );
    assert!(io.effects.is_empty());

    let mut codex_io = MockIo::new(vec![ctx]);
    assert_eq!(
        interrupt_codex_steering(true, "send this now", &working_ctx(), &mut codex_io),
        Err(SteeringError::Unconfirmed)
    );
    assert!(codex_io.effects.is_empty());
}

// Original: `presses nothing, and fails nothing, for an agent named ${agent}` (3 cases)
#[test]
fn presses_nothing_for_agent_named_constructor() {
    let ctx = CodexSteeringContext {
        agent: Some("constructor".into()),
        ..agy_working()
    };
    let mut io = MockIo::new(vec![ctx.clone()]);
    assert_eq!(
        interrupt_codex_steering(true, "send this now", &ctx, &mut io),
        Ok(None)
    );
    assert!(io.effects.is_empty());
}

#[test]
fn presses_nothing_for_agent_named_to_string() {
    let ctx = CodexSteeringContext {
        agent: Some("toString".into()),
        ..agy_working()
    };
    let mut io = MockIo::new(vec![ctx.clone()]);
    assert_eq!(
        interrupt_codex_steering(true, "send this now", &ctx, &mut io),
        Ok(None)
    );
    assert!(io.effects.is_empty());
}

#[test]
fn presses_nothing_for_agent_named_proto() {
    let ctx = CodexSteeringContext {
        agent: Some("__proto__".into()),
        ..agy_working()
    };
    let mut io = MockIo::new(vec![ctx.clone()]);
    assert_eq!(
        interrupt_codex_steering(true, "send this now", &ctx, &mut io),
        Ok(None)
    );
    assert!(io.effects.is_empty());
}
