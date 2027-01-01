//! Multi-step question navigation (`move_between_questions`) delegating to baseline
//! `ovis_dialogs_pi::step_navigate::{native_step_target, draft_kept, navigate_native_steps}` and
//! `ovis_dialogs_pi::pi_ask_navigate::{navigate_pi_ask, navigate_pi_ask_with_tabs}`.

use ovis_dialogs_core::shared::{ParsedPrompt, PromptAnswer};
use ovis_dialogs_pi::pi_ask_navigate::{navigate_pi_ask, navigate_pi_ask_with_tabs, NavigateIo};
use ovis_dialogs_pi::step_navigate::{draft_kept, native_step_target, navigate_native_steps};
use ovis_opencode_core::opencode_prompt::OpenCodePromptState;
use ovis_pane_state::HerdrPane;
use ovis_prompt_detect::{
    read_known_prompt, read_prompt, Asking, PromptTracker, ReadKnownOptions, ReadPromptResult,
    SettleMode,
};

use crate::error::{KeyRefusalReason, PromptAnswerError};
use crate::host::PromptAnswerHost;

/// Validates and executes a `nativeSteps` move (e.g. `omp-form`).
#[allow(clippy::too_many_arguments)]
pub fn handle_native_step_navigation<H: PromptAnswerHost>(
    host: &mut H,
    tracker: &mut PromptTracker,
    open_code_state: &mut OpenCodePromptState,
    pane: &HerdrPane,
    panes: &[HerdrPane],
    agent: &str,
    parsed: &ParsedPrompt,
    body: &PromptAnswer,
    codex_home: Option<&str>,
    deadline_at: u64,
    guard_key: &dyn Fn(&mut H, &str, &str) -> Result<(), PromptAnswerError>,
) -> Result<(), PromptAnswerError> {
    let target = native_step_target(parsed, body).map_err(PromptAnswerError::InvalidAnswer)?;
    if !draft_kept(parsed, body.draft.as_ref()) {
        return Err(PromptAnswerError::InvalidAnswer(
            "Submit or clear edits before switching questions.".to_string(),
        ));
    }

    let expected_agent = parsed.prompt.agent.clone();
    move_between_questions(
        host,
        tracker,
        open_code_state,
        pane,
        panes,
        agent,
        &body.pane_id,
        codex_home,
        deadline_at,
        guard_key,
        |live| {
            if !live.input_unverified {
                if let Some(ref stamped) = live.stamped {
                    if stamped.parsed.prompt.agent == expected_agent {
                        return Some(stamped.parsed.clone());
                    }
                }
            }
            None
        },
        |io| navigate_native_steps(parsed, target, io),
    )
}

/// Validates and executes a Pi-ask / Claude-tabs move (`step_back`, `step_next`, `step_index`).
#[allow(clippy::too_many_arguments)]
pub fn handle_tab_navigation<H: PromptAnswerHost>(
    host: &mut H,
    tracker: &mut PromptTracker,
    open_code_state: &mut OpenCodePromptState,
    pane: &HerdrPane,
    panes: &[HerdrPane],
    agent: &str,
    parsed: &ParsedPrompt,
    body: &PromptAnswer,
    codex_home: Option<&str>,
    deadline_at: u64,
    guard_key: &dyn Fn(&mut H, &str, &str) -> Result<(), PromptAnswerError>,
) -> Result<(), PromptAnswerError> {
    let is_claude = parsed.claude_tabs.is_some();
    let native = parsed.pi_ask_form.as_ref().or(parsed.claude_tabs.as_ref());
    let action_count = usize::from(body.step_back == Some(true))
        + usize::from(body.step_next == Some(true))
        + usize::from(body.step_index.is_some());

    let Some(native) = native else {
        return Err(PromptAnswerError::InvalidAnswer(
            "Exactly one supported navigation action is required.".to_string(),
        ));
    };
    if action_count != 1
        || body.option_index.is_some()
        || body.option_indices.is_some()
        || body.custom_text.is_some()
    {
        return Err(PromptAnswerError::InvalidAnswer(
            "Exactly one supported navigation action is required.".to_string(),
        ));
    }

    let target: isize = if let Some(idx) = body.step_index {
        idx as isize
    } else if body.step_next == Some(true) {
        native.index as isize + 1
    } else {
        native.index as isize - 1
    };

    let can_nav = target >= 0
        && target as usize != native.index
        && parsed
            .prompt
            .steps
            .as_ref()
            .and_then(|s| s.get(target as usize))
            .and_then(|step| step.can_navigate)
            .unwrap_or(false);
    if !can_nav {
        return Err(PromptAnswerError::InvalidAnswer(
            "Invalid question to navigate to.".to_string(),
        ));
    }

    if !draft_kept(parsed, body.draft.as_ref()) {
        return Err(PromptAnswerError::InvalidAnswer(
            "Submit or clear edits before switching questions.".to_string(),
        ));
    }

    let is_pi_questionnaire = parsed.responder.starts_with("pi-questionnaire-");
    move_between_questions(
        host,
        tracker,
        open_code_state,
        pane,
        panes,
        agent,
        &body.pane_id,
        codex_home,
        deadline_at,
        guard_key,
        |live| {
            let ours = if is_claude {
                live.agent == "claude"
            } else {
                live.agent == "pi"
                    && (live.status == "blocked" || (live.status == "idle" && is_pi_questionnaire))
            };
            if !live.input_unverified && ours {
                live.stamped.as_ref().map(|s| s.parsed.clone())
            } else {
                None
            }
        },
        |io| {
            if is_claude {
                navigate_pi_ask_with_tabs(parsed, target, io, |p| p.claude_tabs.as_ref())
            } else {
                navigate_pi_ask(parsed, target, io)
            }
        },
    )
}

/// Core `moveBetweenQuestions` lifecycle harness (lines 2326–2381 of `server/prompt.ts`).
#[allow(clippy::too_many_arguments)]
fn move_between_questions<H, FRead, FNav>(
    host: &mut H,
    tracker: &mut PromptTracker,
    open_code_state: &mut OpenCodePromptState,
    pane: &HerdrPane,
    panes: &[HerdrPane],
    agent: &str,
    pane_id: &str,
    codex_home: Option<&str>,
    deadline_at: u64,
    guard_key: &dyn Fn(&mut H, &str, &str) -> Result<(), PromptAnswerError>,
    map_read: FRead,
    navigate: FNav,
) -> Result<(), PromptAnswerError>
where
    H: PromptAnswerHost,
    FRead: Fn(&ReadPromptResult) -> Option<ParsedPrompt>,
    FNav: FnOnce(&mut dyn NavigateIo) -> Option<ParsedPrompt>,
{
    let Some(prior) = tracker.askings.get(pane_id).cloned() else {
        return Err(PromptAnswerError::prompt_changed());
    };
    if prior.content.is_none() {
        return Err(PromptAnswerError::prompt_changed());
    }

    tracker.asking_count = tracker.asking_count.saturating_add(1);
    let asking_n = tracker.asking_count;
    tracker.askings.insert(
        pane_id.to_string(),
        Asking {
            content: prior.content,
            n: asking_n,
            queued: prior.queued,
            call: None,
            answered: None,
        },
    );

    tracker.begin_answer(pane_id);

    struct MoveIo<'a, H: PromptAnswerHost, FRead> {
        host: &'a mut H,
        tracker: &'a mut PromptTracker,
        open_code_state: &'a mut OpenCodePromptState,
        pane: &'a HerdrPane,
        panes: &'a [HerdrPane],
        agent: &'a str,
        pane_id: &'a str,
        codex_home: Option<&'a str>,
        deadline_at: u64,
        asking_n: u64,
        pressed: bool,
        fatal_error: Option<PromptAnswerError>,
        guard_key: &'a dyn Fn(&mut H, &str, &str) -> Result<(), PromptAnswerError>,
        map_read: FRead,
    }

    impl<H: PromptAnswerHost, FRead: Fn(&ReadPromptResult) -> Option<ParsedPrompt>> NavigateIo
        for MoveIo<'_, H, FRead>
    {
        fn active(&self) -> bool {
            if self.fatal_error.is_some() || self.host.is_aborted() {
                return false;
            }
            self.tracker
                .askings
                .get(self.pane_id)
                .is_some_and(|a| a.n == self.asking_n && a.content.is_some())
        }

        fn now_ms(&self) -> u64 {
            self.host.now_ms()
        }

        fn deadline_ms(&self) -> u64 {
            self.deadline_at
        }

        fn sleep_ms(&mut self, ms: u64) {
            self.host.sleep_ms(ms);
        }

        fn read(&mut self) -> Option<ParsedPrompt> {
            if !self.active() {
                return None;
            }
            let opts = ReadKnownOptions {
                codex_home: self.codex_home.map(ToString::to_string),
                markdown: false,
                settle: SettleMode::None,
            };
            let now = self.host.now_ms();
            let live = read_prompt(
                self.host,
                self.tracker,
                self.open_code_state,
                self.pane_id,
                &opts,
                now,
            )
            .ok()?;
            if !self.active() {
                return None;
            }
            (self.map_read)(&live)
        }

        fn send(&mut self, key_name: &str, from: &dyn Fn(&ParsedPrompt, bool) -> bool) {
            if !self.active() || self.host.now_ms() >= self.deadline_at {
                self.fatal_error =
                    Some(PromptAnswerError::KeyRefused(KeyRefusalReason::MoveLapsed));
                return;
            }

            if let Err(err) = (self.guard_key)(self.host, self.pane_id, self.agent) {
                self.fatal_error = Some(match err {
                    PromptAnswerError::KeyRefused(_) => {
                        PromptAnswerError::KeyRefused(KeyRefusalReason::MoveLapsed)
                    }
                    other => other,
                });
                return;
            }

            let opts = ReadKnownOptions {
                codex_home: self.codex_home.map(ToString::to_string),
                markdown: true,
                settle: SettleMode::Verify,
            };
            let now = self.host.now_ms();
            let _ = self.panes;
            let known = match read_known_prompt(
                self.host,
                self.tracker,
                self.open_code_state,
                None,
                self.pane_id,
                self.pane,
                self.agent,
                &opts,
                now,
            ) {
                Ok(k) => k,
                Err(_) => {
                    self.fatal_error =
                        Some(PromptAnswerError::KeyRefused(KeyRefusalReason::MoveLapsed));
                    return;
                }
            };

            let in_time = self.active() && self.host.now_ms() < self.deadline_at;
            let matched = !known.stale
                && !known.input_unverified
                && known.parsed.as_ref().is_some_and(|p| from(p, in_time));

            if !matched {
                self.fatal_error =
                    Some(PromptAnswerError::KeyRefused(KeyRefusalReason::MoveLapsed));
                return;
            }

            match self
                .host
                .send_keys(self.pane_id, &[key_name.to_string()], true)
            {
                Ok(()) => {
                    self.pressed = true;
                }
                Err(err) => {
                    if !err.is_herdr_before_write() {
                        self.pressed = true;
                    }
                    self.fatal_error = Some(if err.is_herdr_cancelled() {
                        PromptAnswerError::KeyRefused(KeyRefusalReason::MoveLapsed)
                    } else {
                        err
                    });
                }
            }
        }
    }

    let mut io = MoveIo {
        host,
        tracker,
        open_code_state,
        pane,
        panes,
        agent,
        pane_id,
        codex_home,
        deadline_at,
        asking_n,
        pressed: false,
        fatal_error: None,
        guard_key,
        map_read,
    };

    let moved = navigate(&mut io);
    let pressed = io.pressed;
    let fatal_error = io.fatal_error.take();
    drop(io);

    tracker.end_answer(pane_id);

    if let Some(err) = fatal_error {
        if pressed {
            tracker.asking_ended(pane_id);
        }
        return match err {
            PromptAnswerError::KeyRefused(_) => Err(PromptAnswerError::prompt_changed()),
            other => Err(other),
        };
    }

    match moved {
        Some(target_prompt) => {
            if let Some(asking) = tracker.askings.get_mut(pane_id) {
                if asking.n == asking_n {
                    asking.content = Some(target_prompt.prompt.id);
                }
            }
            Ok(())
        }
        None => {
            if pressed {
                tracker.asking_ended(pane_id);
            }
            Err(PromptAnswerError::prompt_changed())
        }
    }
}
