use ovis_core_composer_input::{
    ComposerError, ComposerHost, ComposerPane, FALLBACK_ENTER_WITHHELD_MESSAGE, PaneReadFormat,
    PaneReadSource, SubmitRequest, SubmitTextConfig, SubmitTextOptions, Submitter,
    create_submit_text,
};
use ovis_herdr_client::HerdrError;
use ovis_pane_state::types::AgentStatus;

const DEVIN_COMPOSER: &str = "\n ✓ Trust ~/scratch/devin?\n\n⠀⣴⣾⣶⡄⠀⠀⠀⠀\n⠀⠛⠿⠟⠻⣶⣾⣶⡄  Devin CLI\n⠀⣤⣶⣦⣴⠿⢿⠿⠃  v3000.12.43\n⠀⠻⢿⠿⠃⠀⠀⠀⠀\n\n Free plan, use /upgrade to access better models · 100% remaining (resets in 1h 7m)\n\n ● ~/scratch/devin\n────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────\n❭ Ask Devin to build features, fix bugs, or work on your code\n────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────\nSWE-2 Flash Medium                                                         Use /help to see all available slash commands\n";

const DEVIN_TRUST: &str = "devin\nuser@host:~/scratch/devin$ devin\n\n ✱ Do you trust the authors of this directory?\n   For security, devin should not be run in directories with untrusted content.\n\n ~/scratch/devin\n\n ❭ 1 Yes, trust\n   2 No, exit\n\n ↑↓ select · ↵ confirm · esc cancel\n";

const CODEX_COMPOSER: &str = "\n  >_ OpenAI Codex (v0.167.0)\n     /home/tester0/.cache/ovis-tmp/codex-cap/work\n\n\n\n\n\n\n\n\n\n\n\n\n\n\n\n\n\n\n\n\n\n\n\n› Ask Codex to do anything\n\n  GPT-6.1-Sol default · /home/tester0/.cache/ovis-tmp/codex-cap/work\n  ← for agents · ? for shortcuts\n";

const CODEX_MODEL_EFFORT: &str = "  >_ OpenAI Codex (v0.167.0)\n     /home/tester0/…/codex-cap/work\n\n\n  Select Reasoning Level for\n  GPT-6.1-Sol\n\n\n› 1. Low (default)\n  2. Medium\n  3. High\n  4. Extra high\n  5. More reasoning…\n\n  enter default · s session · esc back\n";

fn long_line() -> String {
    (1..=24)
        .map(|i| format!("This is sentence number {i} of a long dictated message."))
        .collect::<Vec<_>>()
        .join(" ")
}

struct LineSendHost {
    now: u64,
    pane: Option<ComposerPane>,
    screen: String,
    prompt_calls: Vec<(String, String)>,
    typed_calls: Vec<(String, String)>,
    key_calls: Vec<(String, Vec<String>)>,
    prompt_err: Option<HerdrError>,
    on_prompt_set_screen: Option<String>,
    on_typed_set_screen: Option<String>,
    revoke_on_prompt: bool,
    watching: bool,
}

impl LineSendHost {
    fn new() -> Self {
        Self {
            now: 1000,
            pane: None,
            screen: String::new(),
            prompt_calls: Vec::new(),
            typed_calls: Vec::new(),
            key_calls: Vec::new(),
            prompt_err: None,
            on_prompt_set_screen: None,
            on_typed_set_screen: None,
            revoke_on_prompt: false,
            watching: false,
        }
    }

    fn with_agent(agent: &str, terminal_id: &str) -> Self {
        let mut host = Self::new();
        let mut pane = ComposerPane::new("w:p1", terminal_id);
        pane.agent = Some(agent.to_owned());
        pane.agent_status = AgentStatus::Idle;
        pane.cwd = Some("/tmp".to_owned());
        host.pane = Some(pane);
        host
    }
}

impl ComposerHost for LineSendHost {
    fn now_ms(&self) -> u64 {
        self.now
    }

    fn sleep_ms(&mut self, ms: u64) {
        self.now += ms;
    }

    fn pane_get(&mut self, _pane_id: &str) -> Result<ComposerPane, HerdrError> {
        self.pane
            .clone()
            .ok_or_else(|| HerdrError::new("pane_not_found", "not found"))
    }

    fn pane_read(
        &mut self,
        _pane_id: &str,
        _source: PaneReadSource,
        _format: PaneReadFormat,
        _lines: Option<usize>,
    ) -> Result<String, HerdrError> {
        Ok(self.screen.clone())
    }

    fn pane_send_keys(
        &mut self,
        pane_id: &str,
        keys: &[String],
        guard: &mut dyn FnMut() -> bool,
    ) -> Result<(), HerdrError> {
        if !guard() {
            return Err(HerdrError::new("cancelled", "cancelled"));
        }
        self.key_calls.push((pane_id.to_owned(), keys.to_vec()));
        Ok(())
    }

    fn pane_send_text(
        &mut self,
        pane_id: &str,
        text: &str,
        guard: &mut dyn FnMut() -> bool,
    ) -> Result<(), HerdrError> {
        if !guard() {
            return Err(HerdrError::new("cancelled", "cancelled"));
        }
        self.typed_calls.push((pane_id.to_owned(), text.to_owned()));
        if let Some(next) = self.on_typed_set_screen.take() {
            self.screen = next;
        }
        Ok(())
    }

    fn agent_prompt(
        &mut self,
        pane_id: &str,
        text: &str,
        guard: &mut dyn FnMut() -> bool,
    ) -> Result<(), HerdrError> {
        self.prompt_calls
            .push((pane_id.to_owned(), text.to_owned()));
        if self.revoke_on_prompt {
            self.watching = true;
        }
        if !guard() {
            return Err(HerdrError::new(
                "cancelled",
                "herdr agent.prompt was not sent",
            ));
        }
        if let Some(next) = self.on_prompt_set_screen.take() {
            self.screen = next;
        }
        if let Some(err) = self.prompt_err.clone() {
            return Err(err);
        }
        Ok(())
    }
}

fn submitter() -> Submitter {
    create_submit_text(SubmitTextConfig {
        options: SubmitTextOptions {
            submit_delay_ms: Some(0),
            ..SubmitTextOptions::default()
        },
        submit_deadline_ms: 1000,
        typed_settle_ms: 0,
        draft_clear_wait_ms: 0,
        draft_clear_poll_ms: 0,
        submit_delay_ms: 0,
    })
}

#[test]
fn sends_one_long_input_line_to_agent_prompt_not_typed_raw() {
    let mut host = LineSendHost::new();
    let long = long_line();
    let req = SubmitRequest::new("w:p1", &long, &long, host.now, true);
    submitter()
        .submit_text(&mut host, &req, &mut || Ok(()), None)
        .unwrap();
    assert_eq!(host.prompt_calls, vec![("w:p1".to_owned(), long)]);
    assert!(host.typed_calls.is_empty());
    assert!(host.key_calls.is_empty());
}

#[test]
fn withholds_fallback_enter_when_devin_or_codex_menu_appears_after_paste() {
    for (agent, composer, menu) in [
        ("devin", DEVIN_COMPOSER, DEVIN_TRUST),
        ("codex", CODEX_COMPOSER, CODEX_MODEL_EFFORT),
    ] {
        let mut host = LineSendHost::with_agent(agent, &format!("{agent}-test"));
        host.screen = composer.to_owned();
        host.prompt_err = Some(HerdrError::new("agent_not_ready", "fixture refusal"));
        host.on_typed_set_screen = Some(menu.to_owned());
        let req = SubmitRequest::new("w:p1", "hello agent", "hello agent", host.now, false);
        let err = submitter()
            .submit_text(&mut host, &req, &mut || Ok(()), None)
            .unwrap_err();
        assert_eq!(err.code(), Some("submit_partial"), "agent={agent}");
        assert_eq!(err.message(), FALLBACK_ENTER_WITHHELD_MESSAGE);
        assert_eq!(host.typed_calls.len(), 1);
        assert!(host.key_calls.is_empty());
    }
}

#[test]
fn sends_devin_draft_ending_in_shortcut_hints_after_fallback_paste() {
    for ending in [
        "Up/Down and Enter.",
        "Up/Down to select a row, Enter to confirm.",
    ] {
        let mut host = LineSendHost::with_agent("devin", "devin-test");
        host.screen = DEVIN_COMPOSER.to_owned();
        let message = format!("Document these keyboard shortcuts:\n{ending}");
        let echoed = DEVIN_COMPOSER.replace(
            "❭ Ask Devin to build features, fix bugs, or work on your code",
            &format!("❭ {message}"),
        );
        host.prompt_err = Some(HerdrError::new("agent_not_ready", "fixture refusal"));
        host.on_typed_set_screen = Some(echoed);
        let req = SubmitRequest::new(
            "w:p1",
            &message,
            message.replace('\n', "\r"),
            host.now,
            false,
        );
        submitter()
            .submit_text(&mut host, &req, &mut || Ok(()), None)
            .unwrap();
        assert_eq!(host.typed_calls.len(), 1);
        assert_eq!(
            host.key_calls,
            vec![("w:p1".to_owned(), vec!["Enter".to_owned()])]
        );
    }
}

#[test]
fn still_types_short_input_line() {
    let mut host = LineSendHost::new();
    let req = SubmitRequest::new("w:p1", "2", "2", host.now, true);
    submitter()
        .submit_text(&mut host, &req, &mut || Ok(()), None)
        .unwrap();
    assert!(host.prompt_calls.is_empty());
    assert_eq!(host.typed_calls, vec![("w:p1".to_owned(), "2".to_owned())]);
    assert_eq!(
        host.key_calls,
        vec![("w:p1".to_owned(), vec!["Enter".to_owned()])]
    );
}

#[test]
fn types_long_input_line_when_prompt_refused() {
    let long = long_line();
    for code in ["agent_not_found", "agent_not_ready", "agent_blocked"] {
        let mut host = LineSendHost::new();
        host.prompt_err = Some(HerdrError::new(code, "fixture refusal"));
        let req = SubmitRequest::new("w:p1", &long, &long, host.now, true);
        submitter()
            .submit_text(&mut host, &req, &mut || Ok(()), None)
            .unwrap();
        assert_eq!(host.typed_calls, vec![("w:p1".to_owned(), long.clone())]);
        assert_eq!(
            host.key_calls,
            vec![("w:p1".to_owned(), vec!["Enter".to_owned()])]
        );
    }
}

#[test]
fn writes_nothing_when_sender_revoked_at_prompt() {
    let long = long_line();
    let mut host = LineSendHost::new();
    let revoked = std::cell::Cell::new(false);
    host.revoke_on_prompt = true;
    // Simulate revocation when guard is called inside agent_prompt by flipping after first authorize.
    let calls = std::cell::Cell::new(0usize);
    let mut auth = || {
        let n = calls.get();
        calls.set(n + 1);
        if n >= 2 || revoked.get() {
            revoked.set(true);
            Err(ComposerError::herdr(
                "read_only",
                "this connection can only watch",
            ))
        } else {
            Ok(())
        }
    };
    let req = SubmitRequest::new("w:p1", &long, &long, host.now, true);
    let err = submitter()
        .submit_text(&mut host, &req, &mut auth, None)
        .unwrap_err();
    assert_eq!(err.code(), Some("read_only"));
    assert!(host.typed_calls.is_empty());
    assert!(host.key_calls.is_empty());
}

#[test]
fn never_types_long_line_after_timeout_error() {
    let long = long_line();
    let mut host = LineSendHost::new();
    host.prompt_err = Some(HerdrError::new("timeout", "herdr did not answer"));
    let req = SubmitRequest::new("w:p1", &long, &long, host.now, true);
    let err = submitter()
        .submit_text(&mut host, &req, &mut || Ok(()), None)
        .unwrap_err();
    assert_eq!(err.code(), Some("timeout"));
    assert!(host.typed_calls.is_empty());
    assert!(host.key_calls.is_empty());
}

#[test]
fn sends_chat_through_guarded_terminal_path_for_custom_agent_without_adapter() {
    let mut host = LineSendHost::with_agent("custom-shell", "custom-test");
    host.screen = "custom> ".to_owned();
    host.prompt_err = Some(HerdrError::new("agent_not_ready", "custom agent"));
    let req = SubmitRequest::new("w:p1", "hello custom", "hello custom", host.now, false);
    submitter()
        .submit_text(&mut host, &req, &mut || Ok(()), None)
        .unwrap();
    assert_eq!(
        host.typed_calls,
        vec![("w:p1".to_owned(), "hello custom".to_owned())]
    );
    assert_eq!(
        host.key_calls,
        vec![("w:p1".to_owned(), vec!["Enter".to_owned()])]
    );
}

#[test]
fn refuses_chat_over_devin_folder_trust_and_writes_nothing() {
    let mut host = LineSendHost::with_agent("devin", "devin-test");
    host.screen = DEVIN_TRUST.to_owned();
    let req = SubmitRequest::new("w:p1", "hello devin", "hello devin", host.now, false);
    let err = submitter()
        .submit_text(&mut host, &req, &mut || Ok(()), None)
        .unwrap_err();
    assert_eq!(err.code(), Some("agent_blocked"));
    assert!(host.prompt_calls.is_empty());
    assert!(host.typed_calls.is_empty());
    assert!(host.key_calls.is_empty());
}

#[test]
fn types_nothing_after_refused_prompt_once_devin_trust_came_up() {
    let mut host = LineSendHost::with_agent("devin", "devin-test");
    host.screen = DEVIN_COMPOSER.to_owned();
    host.prompt_err = Some(HerdrError::new("agent_not_ready", "fixture refusal"));
    host.on_prompt_set_screen = Some(DEVIN_TRUST.to_owned());
    let req = SubmitRequest::new("w:p1", "hello devin", "hello devin", host.now, false);
    let err = submitter()
        .submit_text(&mut host, &req, &mut || Ok(()), None)
        .unwrap_err();
    assert_eq!(host.prompt_calls.len(), 1);
    assert_eq!(err.code(), Some("agent_blocked"));
    assert!(host.typed_calls.is_empty());
    assert!(host.key_calls.is_empty());
}
