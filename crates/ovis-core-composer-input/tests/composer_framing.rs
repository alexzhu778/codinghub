use ovis_core_composer_input::{
    CLAUDE_DIALOG_POLL_MS, CLAUDE_DIALOG_WAIT_MS, ComposerError, ComposerHost, ComposerPane,
    InputDraftError, OMP_REPORT_POLL_MS, OMP_STARTUP_MS, OmpWaitOptions, PaneReadFormat,
    PaneReadSource, SubmitConfirmation, SubmitOutcome, SubmitRequest, SubmitTextConfig,
    SubmitTextOptions, Submitter, claude_dialog_closed, close_backslash, close_mention,
    codex_takes_as_data, create_submit_text, free_agent_input, model_switch_text,
    omp_starting_until, pending_fault, pending_identity, pending_text, refused_first_write,
    shows_live, submit_framing, until_omp_reported,
};
use ovis_herdr_client::{
    FailureViewOutput, HerdrError, PaneProcessInfo, PaneProcessInfoProcess, PaneScrollInfo,
};
use ovis_pane_state::types::{AgentSessionInfo, AgentStatus};
use pending_input::{PendingIdentity, PendingInputError};

const START: &str = "\x1b[200~";
const END: &str = "\x1b[201~";

#[derive(Debug, Clone, PartialEq, Eq)]
enum Call {
    PaneGet(String),
    PaneSendText(String, String),
    PaneSendKeys(String, Vec<String>),
    AgentPrompt(String, String),
    PaneRead(String, PaneReadSource, PaneReadFormat),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum FailWrite {
    RejectPaste,
    LosePasteReply,
    RejectEnter,
}

struct FramingHost {
    now: u64,
    calls: Vec<Call>,
    fail_write: Option<FailWrite>,
    pane: ComposerPane,
    screens: Vec<String>,
    screen_idx: usize,
    scroll: Option<PaneScrollInfo>,
    process_info: Option<PaneProcessInfo>,
    started_at: Option<u64>,
    environ: Option<Vec<String>>,
    omp_report_after_polls: Option<usize>,
    poll_count: usize,
}

impl FramingHost {
    fn new() -> Self {
        let mut pane = ComposerPane::new("w:p1", "w:p1");
        pane.workspace_id = "w".to_owned();
        pane.tab_id = "w:t1".to_owned();
        pane.cwd = Some("/tmp".to_owned());
        Self {
            now: 10_000,
            calls: Vec::new(),
            fail_write: None,
            pane,
            screens: Vec::new(),
            screen_idx: 0,
            scroll: None,
            process_info: Some(PaneProcessInfo {
                foreground_process_group_id: None,
                foreground_processes: Vec::new(),
                pane_id: "w:p1".to_owned(),
                shell_pid: None,
                tty: None,
            }),
            started_at: None,
            environ: None,
            omp_report_after_polls: None,
            poll_count: 0,
        }
    }

    fn write_calls(&self) -> Vec<&Call> {
        self.calls
            .iter()
            .filter(|c| {
                matches!(
                    c,
                    Call::PaneSendText(..) | Call::PaneSendKeys(..) | Call::AgentPrompt(..)
                )
            })
            .collect()
    }
}

impl ComposerHost for FramingHost {
    fn now_ms(&self) -> u64 {
        self.now
    }

    fn sleep_ms(&mut self, ms: u64) {
        self.now += ms;
    }

    fn pane_get(&mut self, pane_id: &str) -> Result<ComposerPane, HerdrError> {
        self.calls.push(Call::PaneGet(pane_id.to_owned()));
        if let Some(target_polls) = self.omp_report_after_polls {
            self.poll_count += 1;
            if self.poll_count >= target_polls {
                self.pane.agent_session = Some(AgentSessionInfo {
                    agent: "omp".to_owned(),
                    kind: "session".to_owned(),
                    source: "herdr:omp".to_owned(),
                    value: "sess-1".to_owned(),
                });
            }
        }
        Ok(self.pane.clone())
    }

    fn pane_read(
        &mut self,
        pane_id: &str,
        source: PaneReadSource,
        format: PaneReadFormat,
        _lines: Option<usize>,
    ) -> Result<String, HerdrError> {
        self.calls
            .push(Call::PaneRead(pane_id.to_owned(), source, format));
        if self.screens.is_empty() {
            return Ok(String::new());
        }
        let idx = self.screen_idx.min(self.screens.len() - 1);
        self.screen_idx += 1;
        Ok(self.screens[idx].clone())
    }

    fn pane_scroll_info(&mut self, _pane_id: &str) -> Result<Option<PaneScrollInfo>, HerdrError> {
        Ok(self.scroll.clone())
    }

    fn pane_process_info(&mut self, _pane_id: &str) -> Result<Option<PaneProcessInfo>, HerdrError> {
        Ok(self.process_info.clone())
    }

    fn pane_send_keys(
        &mut self,
        pane_id: &str,
        keys: &[String],
        guard: &mut dyn FnMut() -> bool,
    ) -> Result<(), HerdrError> {
        self.calls
            .push(Call::PaneSendKeys(pane_id.to_owned(), keys.to_vec()));
        if !guard() {
            return Err(HerdrError::new("cancelled", "cancelled"));
        }
        if self.fail_write == Some(FailWrite::RejectEnter) {
            return Err(HerdrError::with_flags(
                "pane_not_found",
                "pane no longer exists",
                true,
                false,
                None,
            ));
        }
        Ok(())
    }

    fn pane_send_text(
        &mut self,
        pane_id: &str,
        text: &str,
        guard: &mut dyn FnMut() -> bool,
    ) -> Result<(), HerdrError> {
        self.calls
            .push(Call::PaneSendText(pane_id.to_owned(), text.to_owned()));
        if !guard() {
            return Err(HerdrError::new("cancelled", "cancelled"));
        }
        match self.fail_write {
            Some(FailWrite::LosePasteReply) => Err(HerdrError::with_flags(
                "disconnected",
                "connection closed",
                false,
                true,
                None,
            )),
            Some(FailWrite::RejectPaste) => Err(HerdrError::with_flags(
                "pane_not_found",
                "pane no longer exists",
                true,
                false,
                None,
            )),
            _ => Ok(()),
        }
    }

    fn agent_prompt(
        &mut self,
        pane_id: &str,
        text: &str,
        guard: &mut dyn FnMut() -> bool,
    ) -> Result<(), HerdrError> {
        self.calls
            .push(Call::AgentPrompt(pane_id.to_owned(), text.to_owned()));
        if !guard() {
            return Err(HerdrError::new("cancelled", "cancelled"));
        }
        Err(HerdrError::with_flags(
            "agent_not_found",
            "no agent",
            true,
            false,
            None,
        ))
    }

    fn process_started_at(&self, _pid: u64) -> Option<u64> {
        self.started_at
    }

    fn process_environ(&self, _pid: u64) -> Option<Vec<String>> {
        self.environ.clone()
    }
}

fn submitter() -> Submitter {
    create_submit_text(SubmitTextConfig {
        options: SubmitTextOptions {
            submit_delay_ms: Some(0),
            ..SubmitTextOptions::default()
        },
        submit_deadline_ms: 20_000,
        typed_settle_ms: 0,
        draft_clear_wait_ms: 0,
        draft_clear_poll_ms: 0,
        submit_delay_ms: 0,
    })
}

#[test]
fn recognizes_possibly_written_submit_faults() {
    for (fault, expected_uncertain) in [
        (FailWrite::RejectPaste, false),
        (FailWrite::LosePasteReply, true),
        (FailWrite::RejectEnter, true),
    ] {
        let mut host = FramingHost::new();
        host.fail_write = Some(fault);
        let mut sub = submitter();
        let mut uncertain = false;
        let req = SubmitRequest::new("w:p1", "hi", "hi", host.now, false);
        let err = sub
            .submit_text(
                &mut host,
                &req,
                &mut || Ok(()),
                Some(&mut || uncertain = true),
            )
            .unwrap_err();
        assert!(err.is_herdr_like());
        assert_eq!(uncertain, expected_uncertain, "fault={fault:?}");
    }
}

#[test]
fn accepts_bare_and_wrapped_canonical_submits() {
    let text = "첫 줄\tcolumn\r\nsecond ✓\rthird 🙂\n\n";
    let body = "첫 줄\tcolumn\rsecond ✓\rthird 🙂";
    let wrapped = format!("{START}{body}{END}");
    for typed in [true, false] {
        for payload in [body, wrapped.as_str()] {
            let mut host = FramingHost::new();
            let mut sub = submitter();
            let req = SubmitRequest::new("w:p1", text, payload, host.now, typed);
            let out = sub
                .submit_text(&mut host, &req, &mut || Ok(()), None)
                .expect("canonical submit should succeed");
            assert_eq!(out, SubmitOutcome::Sent);
            assert!(
                host.calls
                    .iter()
                    .any(|c| matches!(c, Call::PaneSendText(_, t) if t == payload)),
                "typed={typed}"
            );
            let key_calls: Vec<&Vec<String>> = host
                .calls
                .iter()
                .filter_map(|c| match c {
                    Call::PaneSendKeys(_, k) => Some(k),
                    _ => None,
                })
                .collect();
            assert_eq!(key_calls, vec![&vec!["Enter".to_owned()]]);
        }
    }
    for (typed, payload) in [(true, ""), (false, &format!("{START}{END}"))] {
        let mut host = FramingHost::new();
        let mut sub = submitter();
        let req = SubmitRequest::new("w:p1", "", payload, host.now, typed);
        sub.submit_text(&mut host, &req, &mut || Ok(()), None)
            .expect("empty submit should succeed");
        assert!(
            host.calls
                .iter()
                .any(|c| matches!(c, Call::PaneSendText(_, t) if t == payload))
        );
        let enter_count = host
            .calls
            .iter()
            .filter(|c| matches!(c, Call::PaneSendKeys(..)))
            .count();
        assert_eq!(enter_count, 1);
    }
}

#[test]
fn refuses_forged_framing_before_any_write() {
    let forged = [
        (
            "embedded end marker, then command",
            "ok\x1b[201~\rtouch /tmp/pwned".to_owned(),
            format!("{START}ok{END}\rtouch /tmp/pwned{END}"),
        ),
        (
            "embedded start marker",
            format!("a{START}b"),
            format!("{START}a{START}b{END}"),
        ),
        (
            "payload disagrees with text",
            "ls".to_owned(),
            "rm -rf ~".to_owned(),
        ),
        ("hidden trailing CR", "ls".to_owned(), "ls\r".to_owned()),
        (
            "CR hidden inside paste",
            "ls".to_owned(),
            format!("{START}ls\r{END}"),
        ),
        (
            "LF where payload needs CR",
            "a\nb".to_owned(),
            "a\nb".to_owned(),
        ),
        ("lone start marker", "ls".to_owned(), format!("{START}ls")),
        ("lone end marker", "ls".to_owned(), format!("ls{END}")),
        (
            "repeated markers",
            "ls".to_owned(),
            format!("{START}{START}ls{END}{END}"),
        ),
        (
            "reversed markers",
            "ls".to_owned(),
            format!("{END}ls{START}"),
        ),
        (
            "control character",
            "a\x03b".to_owned(),
            "a\x03b".to_owned(),
        ),
        (
            "C1 control",
            "a\u{009b}31mb".to_owned(),
            "a\u{009b}31mb".to_owned(),
        ),
        (
            "escape sequence",
            "\x1b[31mred".to_owned(),
            "\x1b[31mred".to_owned(),
        ),
    ];
    for typed in [true, false] {
        for (what, text, payload) in &forged {
            let mut host = FramingHost::new();
            let mut sub = submitter();
            let req = SubmitRequest::new("w:p1", text, payload, host.now, typed);
            let err = sub
                .submit_text(&mut host, &req, &mut || Ok(()), None)
                .unwrap_err();
            assert_eq!(
                err.code(),
                Some("invalid_submit_text"),
                "{what} typed={typed}"
            );
            assert!(host.calls.is_empty(), "{what} typed={typed}");
        }
    }
    let mut host = FramingHost::new();
    let mut sub = submitter();
    let mut req = SubmitRequest::new("w:p1", "ls", "ls\r", host.now, false);
    req.clear_draft = Some("old draft".to_owned());
    req.confirmation = Some(SubmitConfirmation {
        draft: Some("old draft".to_owned()),
        identity: PendingIdentity::new(Some("claude".to_owned()), "w:p1", None),
        box_content: None,
    });
    let err = sub
        .submit_text(&mut host, &req, &mut || Ok(()), None)
        .unwrap_err();
    assert_eq!(err.code(), Some("invalid_submit_text"));
    assert!(host.write_calls().is_empty());
    assert!(host.calls.is_empty());
}

#[test]
fn caps_chat_at_20000_and_typed_at_32768() {
    for (typed, len) in [(false, 20_000usize), (true, 20_001), (true, 32_768)] {
        let mut host = FramingHost::new();
        let mut sub = submitter();
        let text = "x".repeat(len);
        let req = SubmitRequest::new("w:p1", &text, &text, host.now, typed);
        sub.submit_text(&mut host, &req, &mut || Ok(()), None)
            .expect("within cap should succeed");
        assert!(
            host.calls
                .iter()
                .any(|c| matches!(c, Call::PaneSendText(_, t) if t == &text))
        );
    }
    for (typed, len) in [(false, 20_001usize), (true, 32_769)] {
        let mut host = FramingHost::new();
        let mut sub = submitter();
        let text = "x".repeat(len);
        let req = SubmitRequest::new("w:p1", &text, &text, host.now, typed);
        let err = sub
            .submit_text(&mut host, &req, &mut || Ok(()), None)
            .unwrap_err();
        assert_eq!(err.code(), Some("invalid_submit_text"));
        assert!(host.calls.is_empty());
    }
}

#[test]
fn strips_trailing_breaks_in_one_pass() {
    let breaks = format!("{}a", "\n".repeat(60_000));
    let breaks_cr = breaks.replace('\n', "\r");
    for typed in [false, true] {
        let err = submit_framing(&breaks, &breaks_cr, typed).unwrap_err();
        assert!(err.message().contains("at most"));
    }
    assert!(
        pending_text(&breaks)
            .unwrap_err()
            .message()
            .contains("at most")
    );
    assert!(
        pending_text(&format!("{}a", "\r\n".repeat(30_000)))
            .unwrap_err()
            .message()
            .contains("at most")
    );
    let ok = submit_framing(&format!("hi{}", "\r\n".repeat(50_000)), "hi", false).unwrap();
    assert_eq!(ok.text, "hi");
    assert_eq!(ok.payload, "hi");
    assert_eq!(
        pending_text(&format!("a\r\nb{}", "\n".repeat(50_000))).unwrap(),
        "a\nb"
    );
}

#[test]
fn enforces_double_limit_precheck_and_normalized_limit() {
    for (typed, limit) in [(false, 20_000usize), (true, 32_768)] {
        let most = format!("{}a", "\r\n".repeat(limit - 1));
        let framed = format!("{START}{}a{END}", "\r".repeat(limit - 1));
        assert_eq!(
            submit_framing(&most, &framed, typed).unwrap().text,
            format!("{}a", "\n".repeat(limit - 1))
        );
        let over = format!("{most}\r\nb");
        let over_framed = format!("{START}{}b{END}", "\r".repeat(limit));
        assert!(
            submit_framing(&over, &over_framed, typed)
                .unwrap_err()
                .message()
                .contains(&format!("at most {limit}"))
        );
        let way_over = format!("{}a", "\n".repeat(2 * limit));
        let way_over_cr = format!("{}a", "\r".repeat(2 * limit));
        assert!(
            submit_framing(&way_over, &way_over_cr, typed)
                .unwrap_err()
                .message()
                .contains(&format!("at most {limit}"))
        );
    }
    assert_eq!(
        pending_text(&format!("{}a", "\r\n".repeat(19_999))).unwrap(),
        format!("{}a", "\n".repeat(19_999))
    );
    assert!(
        pending_text(&format!("{}a", "\r\n".repeat(20_000)))
            .unwrap_err()
            .message()
            .contains("at most 20000")
    );
    assert!(
        pending_text(&format!("{}a", "\n".repeat(40_000)))
            .unwrap_err()
            .message()
            .contains("at most 20000")
    );
}

#[test]
fn pending_fault_uses_view_for_failed_herdr_call() {
    let view = |_: &HerdrError| FailureViewOutput {
        code: "worded".to_owned(),
        message: "the view's words".to_owned(),
    };
    let failed = ComposerError::Herdr(HerdrError::with_flags(
        "connect_failed",
        "herdr's own words",
        false,
        true,
        None,
    ));
    assert_eq!(
        pending_fault(&failed, Some(&view)),
        FailureViewOutput {
            code: "worded".to_owned(),
            message: "the view's words".to_owned(),
        }
    );
    assert_eq!(
        pending_fault(&failed, None),
        FailureViewOutput {
            code: "connect_failed".to_owned(),
            message: "herdr's own words".to_owned(),
        }
    );
    let blocked = ComposerError::herdr("agent_blocked", "the bridge's words");
    assert_eq!(
        pending_fault(&blocked, Some(&view)),
        FailureViewOutput {
            code: "agent_blocked".to_owned(),
            message: "the bridge's words".to_owned(),
        }
    );
    let p_err =
        ComposerError::PendingInput(PendingInputError::new("pending_wait", "the bridge's words"));
    assert_eq!(
        pending_fault(&p_err, Some(&view)),
        FailureViewOutput {
            code: "pending_wait".to_owned(),
            message: "the bridge's words".to_owned(),
        }
    );
    let other = ComposerError::Other("other".to_owned());
    assert_eq!(
        pending_fault(&other, Some(&view)),
        FailureViewOutput {
            code: "submit_failed".to_owned(),
            message: "the view's words".to_owned(),
        }
    );
    assert_eq!(
        pending_fault(&other, None),
        FailureViewOutput {
            code: "submit_failed".to_owned(),
            message: "other".to_owned(),
        }
    );
}

#[test]
fn close_backslash_gives_pi_trailing_backslash_a_space() {
    assert_eq!(
        close_backslash(Some("pi"), "under requisiciones? \\"),
        "under requisiciones? \\ "
    );
    assert_eq!(
        close_backslash(Some("pi"), "\x1b[200~see C:\\temp\\\x1b[201~"),
        "\x1b[200~see C:\\temp\\ \x1b[201~"
    );
    assert_eq!(
        close_backslash(Some("pi"), "see C:\\temp\\x"),
        "see C:\\temp\\x"
    );
    assert_eq!(close_backslash(Some("codex"), "trail\\"), "trail\\");
}

#[test]
fn shows_live_ignores_only_powerline_working_border_spinner() {
    let viewport = " status\n \x1b[38;2;111;164;201m── ⠼\x1b[0m Working ──────────\n > how\n ──────────────────";
    let live = " status\n ── ⠴ Working ──────────\n > how\n ──────────────────";
    assert!(shows_live(viewport, live));
    assert!(!shows_live(viewport, &live.replace("how", "hows")));
    assert!(!shows_live(
        &viewport.replace("how", "how⠋"),
        &live.replace("how", "how⠙")
    ));
    assert!(!shows_live(" > ─ ⠋ x", " > ─ ⠙ x"));
    assert!(!shows_live(
        " >\n   ── ⠋ x\n ──────────",
        " >\n   ── ⠙ x\n ──────────"
    ));
    assert!(!shows_live(
        " > a\n   ── ⠼ notation ──────────",
        " > a\n   ── ⠴ notation ──────────"
    ));
    assert!(!shows_live(
        "── ⠸ Working ──────────",
        "── ⠴ Working ──────────"
    ));
    assert!(shows_live(
        " ── ⠸ Working ───────\n > how",
        " ── ⠴ Working ───────\n > how"
    ));
    assert!(shows_live(
        " ── ⠸ Working ──── ↑ 2 more ─────\n > how",
        " ── ⠴ Working ──── ↑ 2 more ─────\n > how"
    ));
}

#[test]
fn helper_exports_for_pending_crates_behave_accurately() {
    assert_eq!(OMP_STARTUP_MS, 30_000);
    assert_eq!(OMP_REPORT_POLL_MS, 250);
    assert_eq!(CLAUDE_DIALOG_POLL_MS, 2_000);
    assert_eq!(CLAUDE_DIALOG_WAIT_MS, 600_000);

    assert_eq!(close_mention("look @foo.rs"), "look @foo.rs ");
    assert_eq!(
        close_mention("\x1b[200~look @foo.rs\x1b[201~"),
        "\x1b[200~look @foo.rs \x1b[201~"
    );
    assert_eq!(close_mention("email a@b.com"), "email a@b.com");

    assert!(codex_takes_as_data("plain message", "plain message"));
    assert!(!codex_takes_as_data("/model", "/model"));
    assert!(!codex_takes_as_data("check @file.rs", "check @file.rs"));
    assert!(!codex_takes_as_data("run $skill", "run $skill"));
    assert!(!codex_takes_as_data("open shot.png", "open shot.png"));
    assert!(codex_takes_as_data("file.pngx", "file.pngx"));

    assert_eq!(model_switch_text(Some("omp"), " /model "), "/switch");
    assert_eq!(model_switch_text(Some("claude"), "/model"), "/model");

    let mut pane = ComposerPane::new("w:p1", "term-1");
    pane.agent = Some("claude".to_owned());
    pane.agent_session = Some(AgentSessionInfo {
        agent: "claude".to_owned(),
        kind: "session".to_owned(),
        source: "hook".to_owned(),
        value: "abc".to_owned(),
    });
    let id = pending_identity(&pane);
    assert_eq!(id.agent.as_deref(), Some("claude"));
    assert_eq!(id.terminal_id, "term-1");
    assert_eq!(id.session.as_deref(), Some("session:hook:abc"));

    let refused = ComposerError::Herdr(HerdrError::with_flags(
        "agent_not_found",
        "no agent",
        true,
        false,
        None,
    ));
    assert!(refused_first_write(&refused));
    let non_reply = ComposerError::herdr("agent_not_found", "no agent");
    assert!(!refused_first_write(&non_reply));

    let draft_err = InputDraftError::claude_default(Some("abc".to_owned()), Some(id), None);
    assert_eq!(draft_err.code, "input_draft");
}

#[test]
fn omp_wait_and_claude_dialog_closed_and_free_agent_input() {
    let mut host = FramingHost::new();
    host.pane.agent = Some("omp".to_owned());
    host.pane.agent_status = AgentStatus::Idle;
    host.started_at = Some(9_000);
    host.environ = Some(vec!["HOME=/home/test".to_owned()]);
    host.process_info = Some(PaneProcessInfo {
        foreground_process_group_id: None,
        foreground_processes: vec![PaneProcessInfoProcess {
            pid: 42,
            argv: Some(vec![
                "omp".to_owned(),
                "--extension".to_owned(),
                "herdr-omp-agent-state.ts".to_owned(),
            ]),
            argv0: None,
            cmdline: None,
            cwd: Some("/tmp".to_owned()),
            name: "omp".to_owned(),
        }],
        pane_id: "w:p1".to_owned(),
        shell_pid: None,
        tty: None,
    });
    host.omp_report_after_polls = Some(2);

    let pane_snap = host.pane.clone();
    let until = omp_starting_until(
        &mut host,
        "w:p1",
        &pane_snap,
        OmpWaitOptions {
            omp_startup_ms: Some(5_000),
            ..OmpWaitOptions::default()
        },
    )
    .unwrap();
    assert_eq!(until, Some(14_000));

    let mut waited = false;
    let updated = until_omp_reported(
        &mut host,
        "w:p1",
        pane_snap,
        &mut |_| Ok(()),
        OmpWaitOptions {
            omp_report_poll_ms: Some(100),
            omp_startup_ms: Some(5_000),
        },
        false,
        Some(&mut || waited = true),
    )
    .unwrap();
    assert!(waited);
    assert_eq!(
        updated.agent_session.as_ref().map(|s| s.source.as_str()),
        Some("herdr:omp")
    );

    // claude_dialog_closed
    let mut c_host = FramingHost::new();
    c_host.screens = vec!["──────────\n❯ \n──────────".to_owned()];
    assert!(claude_dialog_closed(&mut c_host, "w:p1").unwrap());

    // free_agent_input detects typed draft in muse (retained engine)
    let mut m_host = FramingHost::new();
    let ansi = "\x1b[37m────────────\x1b[0m\n❯ hello draft\n\x1b[37m────────────\x1b[0m";
    let plain = "────────────\n❯ hello draft\n────────────";
    m_host.screens = vec![ansi.to_owned(), plain.to_owned()];
    let err = free_agent_input(&mut m_host, "w:p1", Some("muse"), None, false).unwrap_err();
    assert_eq!(err.code(), Some("input_draft"));
}
