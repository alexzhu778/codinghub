//! Full 9-engine answer routing, guarded key-plan execution, card lifecycle management,
//! `confirm_claude_model_switch`, `read_request_card`, and `restored_on_live_screen`.

use std::collections::HashSet;

use js_blank::js_trim;
use ovis_acp_tasks::QuestionRespondResult;
use ovis_approvals_hub::answer_acp_prompt;
use ovis_conv_aux::record_cards::record_for;
use ovis_conversation_and_ledgers::claude_question::{
    held_question_answer, shows_held_question, HeldQuestion as LedgerHeldQuestion,
};
use ovis_conversation_and_ledgers::protocol::{
    InteractivePrompt as LedgerInteractivePrompt, PromptAnswer as LedgerPromptAnswer,
};
use ovis_dialogs_core::codex::{codex_async_answer_matches, parse_codex_notes};
use ovis_dialogs_core::fallback::parse_fallback_parsed_prompt;
use ovis_dialogs_core::interaction_plan::{
    execute_interaction_plan, ExecutionOutcome, InteractionIo,
};
use ovis_dialogs_core::shared::{
    key, AnswerStep, EditorCursor, InteractivePrompt, ListMode, ParsedPrompt, PromptAnswer,
    RereadMode, TypedEditorAnswer,
};
use ovis_dialogs_omp::omp::{omp_custom_editor_matches, TypedEditorAnswer as OmpTypedEditorAnswer};
use ovis_dialogs_pi::pi::parse_pi_dialog;
use ovis_dialogs_pi::pi_questionnaire::pi_questionnaire_input_matches;
use ovis_dialogs_registry_records::agy::{
    agy_custom_editor_matches, agy_same_question, parse_agy_question,
};
use ovis_dialogs_registry_records::live::prompt_tail_is_active;
use ovis_dialogs_registry_records::opencode::opencode_v1_custom_editor_matches;
use ovis_dialogs_registry_records::record::with_record;
use ovis_opencode_core::opencode_prompt::OpenCodePromptState;
use ovis_pane_state::HerdrPane;
use ovis_pi_codex_readers::codex_question::AnswerServedOutcome;
use ovis_prompt_detect::{
    approval_dialog_of, claude_input_draft, claude_restored_draft, claude_step_still,
    current_prompt, default_registry, held_only, held_request_of, omp_owns_input_from_info,
    pi_owns_input_from_info, plain_screen, prompt_asking_id, read_from_record, read_known_prompt,
    read_prompt, viewport_shows_live, waiting_kind_of, with_held_permission, with_plan_file,
    AnswerWay, PromptTracker, ReadKnownOptions, SettleMode, SUGGESTION_READ_MS,
};

use crate::codex_queue::{close_open_question, close_queue, open_queued_question};
use crate::error::{KeyRefusalReason, PromptAnswerError};
use crate::host::{AnswerLogEntry, PromptAnswerHost};
use crate::keys::{answer_keys, single_line_inline_editor};
use crate::navigation::{handle_native_step_navigation, handle_tab_navigation};
use crate::opencode::{answer_opencode_form, answer_opencode_permission, OpenCodeAnswerOutcome};

/// Default settling window for key verification and custom editor polling (1.5 seconds).
pub const SETTLE_MS: u64 = 1_500;
/// Default overall answer deadline (4 seconds).
pub const DEFAULT_ANSWER_DEADLINE_MS: u64 = 4_000;
/// Post-answer form-settling poll window (1 second).
pub const FORM_MOVED_ON_MS: u64 = 1_000;

/// Options for answering a prompt or handling prompt requests (`PromptRequestOptions`).
#[derive(Debug, Clone, Default)]
pub struct PromptAnswerOptions {
    pub codex_home: Option<String>,
    pub read_only: bool,
    pub answer_deadline_ms: Option<u64>,
}

/// Outcome of `answer_prompt`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AnswerPromptOutcome {
    pub delivered: Option<AnswerWay>,
    pub waited_on: bool,
    pub asking: Option<String>,
    pub record: Option<String>,
}

/// Outcome of `confirm_claude_model_switch`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ClaudeModelSwitchOutcome {
    pub card: String,
    pub answered: bool,
}

/// Standard 9-engine `beforeKey` guard:
/// - `pi`: refuses if `pi-ask` extension refuses terminal keys
/// - `omp`: refuses if `omp` no longer owns the pane foreground
pub fn before_key<H: PromptAnswerHost>(
    host: &mut H,
    pane_id: &str,
    agent: &str,
) -> Result<(), PromptAnswerError> {
    if let Some(res) = host.before_key_override(pane_id, agent) {
        return res;
    }
    if agent == "pi" && host.pi_ask_refuses_keys(pane_id)? {
        return Err(PromptAnswerError::KeyRefused(
            KeyRefusalReason::PiAskFormOpen,
        ));
    }
    if agent == "omp" {
        let info = host.process_info(pane_id).ok().flatten();
        if !omp_owns_input_from_info(info.as_ref(), host.is_windows()) {
            return Err(PromptAnswerError::KeyRefused(
                KeyRefusalReason::OmpNotInFront,
            ));
        }
    }
    Ok(())
}

/// Converts an `ovis_dialogs_core::shared::InteractivePrompt` to the ledger crate's view for
/// `shows_held_question` / `held_question_answer`.
fn to_ledger_prompt(prompt: &InteractivePrompt) -> Option<LedgerInteractivePrompt> {
    serde_json::to_value(prompt)
        .ok()
        .and_then(|v| serde_json::from_value(v).ok())
}

/// Converts an `ovis_dialogs_core::shared::PromptAnswer` to the ledger crate's `PromptAnswer`.
fn to_ledger_answer(body: &PromptAnswer) -> Option<LedgerPromptAnswer> {
    serde_json::to_value(body)
        .ok()
        .and_then(|v| serde_json::from_value(v).ok())
}

/// Checks if a post-answer settling predicate still matches the live prompt.
enum StillCondition {
    SameContent(String),
    ClaudeStep(Box<ParsedPrompt>),
}

impl StillCondition {
    fn matches(&self, shown: Option<&ParsedPrompt>, is_fallback: bool) -> bool {
        match self {
            Self::SameContent(content_id) => shown.is_some_and(|p| p.prompt.id == *content_id),
            Self::ClaudeStep(answered) => claude_step_still(answered, shown, is_fallback),
        }
    }
}

/// Polls up to 20 times (50ms sleep each, bounded by `FORM_MOVED_ON_MS`) until the form moves on.
fn form_moved_on<H: PromptAnswerHost>(
    host: &mut H,
    tracker: &mut PromptTracker,
    open_code_state: &mut OpenCodePromptState,
    pane_id: &str,
    still: &StillCondition,
    codex_home: Option<&str>,
) {
    let deadline_at = host.now_ms().saturating_add(FORM_MOVED_ON_MS);
    let opts = ReadKnownOptions {
        codex_home: codex_home.map(ToString::to_string),
        markdown: false,
        settle: SettleMode::None,
    };
    for _ in 0..20 {
        if host.now_ms() >= deadline_at {
            break;
        }
        host.sleep_ms(50);
        let now = host.now_ms();
        let Ok(read) = read_prompt(host, tracker, open_code_state, pane_id, &opts, now) else {
            continue;
        };
        if read.stale {
            continue;
        }
        let shown = read.stamped.as_ref().map(|s| &s.parsed);
        let is_fallback = read
            .stamped
            .as_ref()
            .and_then(|s| s.prompt.fallback)
            .unwrap_or(false);
        if !still.matches(shown, is_fallback) {
            return;
        }
    }
}

/// Marks dialog observation / closure evidence on the last sent command when its `dialog_id`
/// matches `prompt_id`.
fn note_command_evidence(
    tracker: &mut PromptTracker,
    pane_id: &str,
    prompt_id: &str,
    expected_responder: Option<&str>,
    at_ms: u64,
) {
    if let Some(entry) = tracker.chat_sent.get_mut(pane_id) {
        if let Some(last) = entry.commands.last_mut() {
            let dialog_matches = last.send.dialog_id.as_deref() == Some(prompt_id);
            let form_matches = match expected_responder {
                Some(resp) => last
                    .send
                    .form
                    .as_ref()
                    .is_some_and(|f| f.dialog.as_deref() == Some(resp)),
                None => true,
            };
            if dialog_matches && form_matches {
                last.send.dialog_observed = Some(true);
                if last.send.closed_at.is_none() {
                    last.send.closed_at = Some(at_ms as i64);
                }
            }
        }
    }
}

/// Reads the terminal card a device can see through FAP, without its answer controls
/// (`readRequestCard` in `server/prompt.ts`).
pub fn read_request_card<H: PromptAnswerHost>(
    host: &mut H,
    tracker: &mut PromptTracker,
    open_code_state: &mut OpenCodePromptState,
    pane_id: &str,
) -> Result<Option<InteractivePrompt>, PromptAnswerError> {
    let opts = ReadKnownOptions::default();
    let now = host.now_ms();
    let read = read_prompt(host, tracker, open_code_state, pane_id, &opts, now)?;
    if read.stale || read.input_unverified || read.agent.is_empty() {
        return Ok(None);
    }
    let Some(stamped) = read.stamped else {
        return Ok(None);
    };
    if stamped.prompt.fallback == Some(true) {
        return Ok(None);
    }
    let (bound, _actions) = with_held_permission(
        pane_id,
        stamped.prompt,
        &stamped.parsed,
        host.approval_hub_mut(),
    );
    Ok(bound)
}

/// Checks whether Claude restored the chat's last submitted message back into its input box on
/// the live screen (`restoredOnLiveScreen` in `server/prompt.ts`).
pub fn restored_on_live_screen<H: PromptAnswerHost>(
    host: &mut H,
    tracker: &PromptTracker,
    pane_id: &str,
    viewport: &str,
) -> Result<Option<String>, PromptAnswerError> {
    let sent = tracker.last_chat_submitted(pane_id);
    if claude_restored_draft(&plain_screen(viewport), Some(viewport), sent).is_none() {
        return Ok(None);
    }
    let before = host.live_screen(pane_id)?;
    if !claude_input_draft(&before, None) {
        return Ok(None);
    }
    let scroll_before = host.scroll_info(pane_id)?;
    let Some(colors) = host.read_visible_ansi(pane_id, SUGGESTION_READ_MS)? else {
        return Ok(None);
    };
    let scroll_after = host.scroll_info(pane_id)?;
    let live = host.live_screen(pane_id)?;
    if viewport_shows_live(scroll_before, scroll_after, &colors, &before, &live, None) {
        Ok(claude_restored_draft(&live, Some(&colors), sent))
    } else {
        Ok(None)
    }
}

/// Confirms a Claude model-switch confirmation dialog if and only if the currently shown dialog
/// matches `label` and (when provided) `card` (`confirmClaudeModelSwitch` in `server/prompt.ts`).
pub fn confirm_claude_model_switch<H: PromptAnswerHost>(
    host: &mut H,
    tracker: &mut PromptTracker,
    open_code_state: &mut OpenCodePromptState,
    pane_id: &str,
    label: &str,
    card: Option<&str>,
    options: &PromptAnswerOptions,
) -> Result<Option<ClaudeModelSwitchOutcome>, PromptAnswerError> {
    if host.is_aborted() {
        return Ok(None);
    }
    let now = host.now_ms();
    let read_opts = ReadKnownOptions {
        codex_home: options.codex_home.clone(),
        markdown: false,
        settle: SettleMode::None,
    };
    let shown = current_prompt(host, tracker, open_code_state, pane_id, &read_opts, now)?;
    let Some(shown) = shown else {
        return Ok(None);
    };
    if host.is_aborted() || shown.stamped.parsed.claude_model_switch.as_deref() != Some(label) {
        return Ok(None);
    }
    if let Some(expected_card) = card {
        if shown.stamped.prompt.id != expected_card {
            return Ok(None);
        }
    }

    let prompt_id = shown.stamped.prompt.id.clone();
    let body = PromptAnswer {
        pane_id: pane_id.to_string(),
        prompt_id: prompt_id.clone(),
        option_index: Some(0),
        ..PromptAnswer::default()
    };
    match answer_prompt(host, tracker, open_code_state, &body, options) {
        Ok(_) => Ok(Some(ClaudeModelSwitchOutcome {
            card: prompt_id,
            answered: true,
        })),
        Err(PromptAnswerError::PromptChanged(_) | PromptAnswerError::KeyRefused(_)) => {
            Ok(Some(ClaudeModelSwitchOutcome {
                card: prompt_id,
                answered: false,
            }))
        }
        Err(_) => Ok(Some(ClaudeModelSwitchOutcome {
            card: prompt_id,
            answered: true,
        })),
    }
}

/// Full 9-engine prompt answer orchestrator (`answerPrompt` in `server/prompt.ts`).
pub fn answer_prompt<H: PromptAnswerHost>(
    host: &mut H,
    tracker: &mut PromptTracker,
    open_code_state: &mut OpenCodePromptState,
    body: &PromptAnswer,
    options: &PromptAnswerOptions,
) -> Result<AnswerPromptOutcome, PromptAnswerError> {
    let pane_id = body.pane_id.as_str();
    host.on_answering_begin(pane_id);

    // 1. ACP child short-circuit (zero screen reads, zero terminal keys).
    if let Some((_harness, acp_client)) = host.acp_client_for_pane(pane_id) {
        let res = answer_acp_prompt(acp_client, body);
        let outcome = match res {
            QuestionRespondResult::Invalid => {
                host.on_answering_end(pane_id, None, false, None);
                Err(PromptAnswerError::InvalidAnswer(
                    "option_index must name one of the card's options.".to_string(),
                ))
            }
            QuestionRespondResult::Changed => {
                host.on_answering_end(pane_id, None, false, None);
                Err(PromptAnswerError::prompt_changed())
            }
            QuestionRespondResult::Answered => {
                host.on_answering_end(pane_id, Some(AnswerWay::Native), false, None);
                Ok(AnswerPromptOutcome {
                    delivered: Some(AnswerWay::Native),
                    waited_on: false,
                    asking: None,
                    record: None,
                })
            }
        };
        return outcome;
    }

    let mut matched_flag = false;
    let mut delivered: Option<AnswerWay> = None;
    let mut waited_on = false;
    let mut answered_asking: Option<String> = None;
    let mut still_condition: Option<StillCondition> = None;
    let mut record_to_settle: Option<(String, String)> = None;

    let result = answer_prompt_inner(
        host,
        tracker,
        open_code_state,
        body,
        options,
        &mut matched_flag,
        &mut delivered,
        &mut waited_on,
        &mut answered_asking,
        &mut still_condition,
        &mut record_to_settle,
    );

    // Post-turn settling & record check (after pane turn releases).
    let mut record_outcome: Option<String> = None;
    if result.is_ok() {
        if let Some(ref still) = still_condition {
            form_moved_on(
                host,
                tracker,
                open_code_state,
                pane_id,
                still,
                options.codex_home.as_deref(),
            );
        }
        if let Some((ref rec_agent, ref rec_id)) = record_to_settle {
            record_outcome = host.record_settled(pane_id, rec_agent, rec_id);
        }
    }

    let notify_answered = waited_on && result.is_ok() && delivered.is_some();
    host.on_answering_end(
        pane_id,
        delivered,
        notify_answered,
        if notify_answered {
            answered_asking.as_deref()
        } else {
            None
        },
    );

    let outcome_code = match &result {
        Ok(_) => "ok".to_string(),
        Err(err) => err.http_status_and_code().1.to_string(),
    };
    host.on_answer_log(&AnswerLogEntry {
        pane_id: pane_id.to_string(),
        matched: matched_flag,
        outcome: outcome_code,
        record: record_outcome.clone(),
    });

    result.map(|()| AnswerPromptOutcome {
        delivered,
        waited_on,
        asking: answered_asking,
        record: record_outcome,
    })
}

#[allow(clippy::too_many_arguments)]
fn answer_prompt_inner<H: PromptAnswerHost>(
    host: &mut H,
    tracker: &mut PromptTracker,
    open_code_state: &mut OpenCodePromptState,
    body: &PromptAnswer,
    options: &PromptAnswerOptions,
    matched_flag: &mut bool,
    delivered: &mut Option<AnswerWay>,
    waited_on: &mut bool,
    answered_asking: &mut Option<String>,
    still_condition: &mut Option<StillCondition>,
    record_to_settle: &mut Option<(String, String)>,
) -> Result<(), PromptAnswerError> {
    let pane_id = body.pane_id.as_str();
    if host.is_aborted() {
        return Err(PromptAnswerError::prompt_changed());
    }

    let deadline_ms = options
        .answer_deadline_ms
        .unwrap_or(DEFAULT_ANSWER_DEADLINE_MS);
    let deadline_at = host.now_ms().saturating_add(deadline_ms);

    let read_opts = ReadKnownOptions {
        codex_home: options.codex_home.clone(),
        markdown: false,
        settle: SettleMode::None,
    };
    let now = host.now_ms();
    let first_read = read_prompt(host, tracker, open_code_state, pane_id, &read_opts, now)?;
    if host.now_ms() > deadline_at || first_read.stale || first_read.input_unverified {
        return Err(PromptAnswerError::prompt_changed());
    }

    let Some(stamped) = first_read.stamped else {
        return Err(PromptAnswerError::prompt_changed());
    };
    let agent = first_read.agent.clone();
    let pane = first_read.pane.clone();
    let panes = first_read.snapshot.panes.clone();
    let prompt = stamped.prompt.clone();
    let parsed_prompt = stamped.parsed.clone();
    let matched_asking_n = stamped.asking_n;
    let opencode_form_meta = stamped.opencode_form.clone();

    // Verify held request or plan-file revision matches `body.prompt_id`.
    let has_hub = host.approval_hub().is_some();
    let held_id = held_request_of(&prompt.id, &body.prompt_id, &parsed_prompt, has_hub);
    if held_id.is_none() && held_only(&parsed_prompt) {
        return Err(PromptAnswerError::prompt_changed());
    }
    if let Some(ref hid) = held_id {
        let Some(dialog) = approval_dialog_of(&parsed_prompt) else {
            return Err(PromptAnswerError::prompt_changed());
        };
        let holds = host
            .approval_hub()
            .is_some_and(|hub| hub.holds(pane_id, &dialog, hid));
        if !holds {
            return Err(PromptAnswerError::prompt_changed());
        }
    } else {
        let expected_prompt = if parsed_prompt.responder == "claude-plan" {
            if let Some(plan) = host.claude_plan_file(pane_id)? {
                with_plan_file(prompt.clone(), &parsed_prompt, &plan.text, &plan.path)
            } else {
                prompt.clone()
            }
        } else {
            prompt.clone()
        };
        if expected_prompt.id != body.prompt_id {
            return Err(PromptAnswerError::prompt_changed());
        }
    }

    *matched_flag = true;
    *waited_on = waiting_kind_of(&parsed_prompt).is_some();
    *answered_asking = if *waited_on {
        prompt_asking_id(
            &parsed_prompt,
            opencode_form_meta.as_ref(),
            Some(matched_asking_n),
        )
    } else {
        None
    };

    // 2. Claude held question answered natively through ApprovalHub.
    if let Some(ref hid) = held_id {
        if parsed_prompt.responder == "claude-question" {
            let held_q = host.approval_hub().and_then(|hub| {
                hub.held(pane_id)
                    .into_iter()
                    .find(|h| h.id == *hid)
                    .and_then(|h| h.question)
            });
            if let Some(hq) = held_q {
                let ledger_q = LedgerHeldQuestion {
                    text: hq.text.clone(),
                    options: hq.options.clone(),
                    descriptions: hq.descriptions.clone(),
                    multiple: hq.multiple,
                };
                if let (Some(lp), Some(la)) = (to_ledger_prompt(&prompt), to_ledger_answer(body)) {
                    if shows_held_question(&lp, &ledger_q) {
                        if let Some(answer_text) = held_question_answer(&lp, &la) {
                            if host.is_aborted() {
                                return Err(PromptAnswerError::prompt_changed());
                            }
                            let dialog = approval_dialog_of(&parsed_prompt)
                                .ok_or_else(PromptAnswerError::prompt_changed)?;
                            let answered = host.approval_hub_mut().is_some_and(|hub| {
                                hub.answer_question(pane_id, &dialog, hid, &answer_text).0
                            });
                            if !answered {
                                return Err(PromptAnswerError::prompt_changed());
                            }
                            *delivered = Some(AnswerWay::Native);
                            let now_ms = host.now_ms();
                            tracker.asking_answered(
                                pane_id,
                                matched_asking_n,
                                &parsed_prompt,
                                None,
                                now_ms,
                            );
                            *still_condition =
                                Some(StillCondition::SameContent(parsed_prompt.prompt.id.clone()));
                            return Ok(());
                        }
                    }
                }
            }
        }
    }

    // 3. `step_next` guard (Next only navigates, never answers).
    if body.step_next == Some(true)
        && ((parsed_prompt.native_steps.is_none()
            && parsed_prompt.pi_ask_form.is_none()
            && parsed_prompt.responder != "pi-ask-user")
            || body.option_index.is_some()
            || body.option_indices.is_some()
            || body.custom_text.is_some())
    {
        return Err(PromptAnswerError::InvalidAnswer(
            "Next goes to another question and answers none.".to_string(),
        ));
    }

    // 4. OpenCode permission request.
    if parsed_prompt.responder == "opencode-permission"
        && parsed_prompt.open_code_permission.is_some()
    {
        let oc_outcome = answer_opencode_permission(
            host,
            tracker,
            open_code_state,
            &parsed_prompt,
            body,
            deadline_at,
        )?;
        if oc_outcome == OpenCodeAnswerOutcome::DeliveredNatively {
            *delivered = Some(AnswerWay::Native);
            note_command_evidence(tracker, pane_id, &prompt.id, None, host.now_ms());
        }
        return Ok(());
    }

    // 5. OpenCode multi-step question form.
    if parsed_prompt.responder == "opencode-question" {
        if let Some(ref form_meta) = opencode_form_meta {
            let oc_outcome = answer_opencode_form(
                host,
                tracker,
                open_code_state,
                &parsed_prompt,
                form_meta,
                body,
                deadline_at,
            )?;
            if oc_outcome == OpenCodeAnswerOutcome::DeliveredNatively {
                *delivered = Some(AnswerWay::Native);
                note_command_evidence(tracker, pane_id, &prompt.id, None, host.now_ms());
            }
            return Ok(());
        }
    }

    // Build reusable per-key guard closure for navigation & key execution.
    let omp_call = if agent == "omp" {
        parsed_prompt.omp_call.clone()
    } else {
        None
    };
    let pane_cwd = pane.cwd.clone().unwrap_or_default();
    let parsed_for_guard = parsed_prompt.clone();
    let guard_key = |host: &mut H, pid: &str, key_agent: &str| -> Result<(), PromptAnswerError> {
        before_key(host, pid, key_agent)?;
        if parsed_for_guard.responder.starts_with("pi-") {
            let info = host.process_info(pid).ok().flatten();
            if !pi_owns_input_from_info(info.as_ref(), host.is_windows()) {
                return Err(PromptAnswerError::KeyRefused(
                    KeyRefusalReason::PiNotInFront,
                ));
            }
        }
        if let Some(call_id) = omp_call.as_deref() {
            if !host.omp_call_still_open(pid, &pane_cwd, call_id)? {
                return Err(PromptAnswerError::KeyRefused(
                    KeyRefusalReason::OmpCallChanged,
                ));
            }
        }
        if key_agent == "codex" && host.codex_question_closed(pid, &parsed_for_guard) {
            return Err(PromptAnswerError::KeyRefused(
                KeyRefusalReason::CodexQuestionClosed,
            ));
        }
        Ok(())
    };

    // 6. Native step navigation (`omp-form` etc.).
    if parsed_prompt.native_steps.is_some()
        && (body.step_back == Some(true)
            || body.step_next == Some(true)
            || body.step_index.is_some())
    {
        return handle_native_step_navigation(
            host,
            tracker,
            open_code_state,
            &pane,
            &panes,
            &agent,
            &parsed_prompt,
            body,
            options.codex_home.as_deref(),
            deadline_at,
            &guard_key,
        );
    }

    // 7. Pi ask-user extension bridge.
    if parsed_prompt.responder == "pi-ask-user" {
        let outcome = host.answer_pi_ask_user(pane_id, &parsed_prompt, body)?;
        if outcome.ok {
            tracker.asking_ended(pane_id);
        }
        if outcome.answered {
            *delivered = Some(AnswerWay::Native);
            let now_ms = host.now_ms();
            tracker.form_answered(pane_id, now_ms);
            note_command_evidence(tracker, pane_id, &prompt.id, None, now_ms);
        }
        if outcome.ok {
            return Ok(());
        }
        return Err(match outcome.status {
            400 => PromptAnswerError::InvalidAnswer(
                outcome
                    .error_message
                    .unwrap_or_else(|| "Invalid answer.".to_string()),
            ),
            409 => PromptAnswerError::PromptChanged(outcome.error_message.unwrap_or_else(|| {
                "The interactive prompt changed; reopen it and try again.".to_string()
            })),
            504 => PromptAnswerError::ReplyUnconfirmed(
                outcome
                    .error_message
                    .unwrap_or_else(|| "Pi ask-user reply unconfirmed.".to_string()),
            ),
            502 => PromptAnswerError::ServiceUnavailable(
                outcome
                    .error_message
                    .unwrap_or_else(|| "Pi ask-user bridge unavailable.".to_string()),
            ),
            s => PromptAnswerError::ReplyFailed {
                status: s,
                message: outcome
                    .error_message
                    .unwrap_or_else(|| format!("Pi ask-user bridge failed (HTTP {s}).")),
            },
        });
    }

    // 8. Pi ask tabs / Claude question tabs navigation.
    if body.step_back == Some(true) || body.step_next == Some(true) || body.step_index.is_some() {
        return handle_tab_navigation(
            host,
            tracker,
            open_code_state,
            &pane,
            &panes,
            &agent,
            &parsed_prompt,
            body,
            options.codex_home.as_deref(),
            deadline_at,
            &guard_key,
        );
    }

    // 9. Held approval hook decision (Yes / No natively without keys).
    if let Some(ref hid) = held_id {
        let dialog =
            approval_dialog_of(&parsed_prompt).ok_or_else(PromptAnswerError::prompt_changed)?;
        let decision = if body.custom_text.is_none() {
            body.option_index
                .and_then(|idx| prompt.options.get(idx))
                .and_then(|opt| {
                    host.approval_hub()
                        .and_then(|hub| hub.decision(pane_id, hid, &opt.label))
                })
        } else {
            None
        };
        if let Some(dec) = decision {
            let answered = host
                .approval_hub_mut()
                .is_some_and(|hub| hub.answer(pane_id, &dialog, hid, dec).0);
            if !answered {
                return Err(PromptAnswerError::prompt_changed());
            }
            *delivered = Some(AnswerWay::Native);
            let now_ms = host.now_ms();
            tracker.asking_answered(pane_id, matched_asking_n, &parsed_prompt, None, now_ms);
            *still_condition = Some(if parsed_prompt.responder == "claude-approval" {
                StillCondition::ClaudeStep(Box::new(parsed_prompt))
            } else {
                StillCondition::SameContent(parsed_prompt.prompt.id)
            });
            return Ok(());
        }
        let shows_only = host
            .approval_hub()
            .is_some_and(|hub| hub.shows_only(pane_id, &dialog, hid));
        if !shows_only {
            return Err(PromptAnswerError::prompt_changed());
        }
    }

    // 10. Codex served ask answered natively via Codex server.
    if host.is_aborted() {
        return Err(PromptAnswerError::prompt_changed());
    }
    if agent == "codex" {
        if let Some(served) = host.codex_answer_served(pane_id, &parsed_prompt, body) {
            match served {
                AnswerServedOutcome::DelegateToTui => {}
                AnswerServedOutcome::Gone => return Err(PromptAnswerError::prompt_changed()),
                AnswerServedOutcome::Sent => {
                    *delivered = Some(AnswerWay::Native);
                    let now_ms = host.now_ms();
                    tracker.asking_answered(
                        pane_id,
                        matched_asking_n,
                        &parsed_prompt,
                        None,
                        now_ms,
                    );
                    *still_condition = Some(StillCondition::SameContent(parsed_prompt.prompt.id));
                    return Ok(());
                }
            }
        }
    }

    // 11. Compute key plan for terminal-driven answering.
    let mut steps = answer_keys(&parsed_prompt, body)?;

    let asking_n = tracker
        .askings
        .get(pane_id)
        .map(|a| a.n)
        .ok_or_else(PromptAnswerError::prompt_changed)?;

    let opens_queue = parsed_prompt.responder == "codex-queued-question";
    let mut target_parsed = parsed_prompt.clone();
    let mut last_seen_id: Option<String> = None;
    let mut answered = false;
    let mut committed = false;
    let mut queue_opened = false;

    tracker.begin_answer(pane_id);

    let key_exec_result: Result<(), PromptAnswerError> = (|| {
        if host.is_aborted() {
            return Err(PromptAnswerError::prompt_changed());
        }

        if opens_queue {
            let opened =
                open_queued_question(host, tracker, pane_id, &parsed_prompt, &mut queue_opened)?;
            let Some(opened_parsed) = opened else {
                return Err(PromptAnswerError::prompt_changed());
            };
            if !is_asking_active(tracker, pane_id, asking_n) {
                return Err(PromptAnswerError::prompt_changed());
            }
            target_parsed = opened_parsed;
            steps = answer_keys(&target_parsed, body)?;
        }

        let responder = target_parsed.responder.clone();
        let reg = default_registry();
        let reader = reg.reader_for(&responder);
        let interaction = if body.custom_text.is_none() {
            reader.as_ref().and_then(|r| r.interaction(&target_parsed))
        } else {
            None
        };

        let check_before_text =
            single_line_inline_editor(&responder) || responder == "agy-question";
        let codex_typed = responder == "codex-question" || responder == "codex-async-question";
        let editor_answer_text: Option<String> = body.custom_text.as_deref().and_then(|ct| {
            if check_before_text
                || codex_typed
                || responder == "claude-question"
                || responder == "omp-question"
                || responder == "opencode-v1-question"
            {
                Some(js_trim(ct).to_string())
            } else {
                None
            }
        });

        let mut cursor = target_parsed.selected_index;
        let mut moved = reader
            .as_ref()
            .is_some_and(|r| r.reread != RereadMode::None);
        let list_mode = reader.as_ref().is_some_and(|r| r.list != ListMode::None);
        let sideways = reader.as_ref().is_some_and(|r| r.list == ListMode::Slider);
        let reread_each_move = reader
            .as_ref()
            .is_some_and(|r| r.reread == RereadMode::EachMove);

        let omp_checks: Option<HashSet<usize>> =
            if responder == "omp-form" && target_parsed.prompt.multi_select {
                Some(
                    body.option_indices
                        .as_deref()
                        .unwrap_or(&target_parsed.checked_option_indices)
                        .iter()
                        .copied()
                        .collect(),
                )
            } else {
                None
            };

        let mut agy_write_in_opened = false;
        let mut ticks: HashSet<usize> = target_parsed
            .checked_option_indices
            .iter()
            .copied()
            .collect();
        let mut custom_typed = false;
        let mut omp_draft: Option<String> = None;
        let mut seen: Option<ParsedPrompt> = None;

        if let Some(mut plan) = interaction {
            let Some(opt_idx) = body.option_index else {
                return Err(PromptAnswerError::InvalidAnswer(
                    "A valid option index is required.".to_string(),
                ));
            };

            struct PlanIo<'a, H: PromptAnswerHost> {
                host: &'a mut H,
                tracker: &'a mut PromptTracker,
                open_code_state: &'a mut OpenCodePromptState,
                pane: &'a HerdrPane,
                panes: &'a [HerdrPane],
                agent: &'a str,
                pane_id: &'a str,
                asking_n: u64,
                responder: &'a str,
                target_parsed: &'a ParsedPrompt,
                codex_home: Option<&'a str>,
                reread_moves: bool,
                committed: &'a mut bool,
                last_seen_id: &'a mut Option<String>,
                fatal_error: Option<PromptAnswerError>,
                guard_key: &'a dyn Fn(&mut H, &str, &str) -> Result<(), PromptAnswerError>,
            }

            impl<H: PromptAnswerHost> InteractionIo for PlanIo<'_, H> {
                fn reread_moves(&self) -> bool {
                    self.reread_moves
                }

                fn active(&self) -> bool {
                    self.fatal_error.is_none()
                        && is_asking_active(self.tracker, self.pane_id, self.asking_n)
                }

                fn cancelled(&self) -> bool {
                    self.host.is_aborted()
                }

                fn read(&mut self) -> Option<String> {
                    let deadline = self.host.now_ms().saturating_add(SETTLE_MS);
                    let opts = ReadKnownOptions {
                        codex_home: self.codex_home.map(ToString::to_string),
                        markdown: false,
                        settle: SettleMode::None,
                    };
                    loop {
                        if !self.active() || self.cancelled() || self.host.now_ms() >= deadline {
                            return None;
                        }
                        let now = self.host.now_ms();
                        let _ = self.panes;
                        let Ok(known) = read_known_prompt(
                            self.host,
                            self.tracker,
                            self.open_code_state,
                            None,
                            self.pane_id,
                            self.pane,
                            self.agent,
                            &opts,
                            now,
                        ) else {
                            return None;
                        };
                        if self.host.now_ms() > deadline {
                            return None;
                        }
                        if !known.input_unverified
                            && self.active()
                            && known
                                .parsed
                                .as_ref()
                                .is_some_and(|p| p.responder == self.responder)
                        {
                            *self.last_seen_id = known.parsed.as_ref().map(|p| p.prompt.id.clone());
                            return known.screen;
                        }
                        self.host.sleep_ms(50);
                    }
                }

                fn send(&mut self, step: &AnswerStep, commit: bool) {
                    let move_step = !commit;
                    let first = !move_step && !*self.committed;
                    if let Err(err) = (self.guard_key)(self.host, self.pane_id, self.agent) {
                        self.fatal_error = Some(err);
                        return;
                    }
                    if !*self.committed {
                        let read_until = self.host.now_ms().saturating_add(SETTLE_MS);
                        let opts = ReadKnownOptions {
                            codex_home: self.codex_home.map(ToString::to_string),
                            markdown: true,
                            settle: SettleMode::None,
                        };
                        let now = self.host.now_ms();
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
                                self.fatal_error = Some(PromptAnswerError::KeyRefused(
                                    KeyRefusalReason::ScreenChanged,
                                ));
                                return;
                            }
                        };
                        if known.stale
                            || known.input_unverified
                            || self.host.now_ms() > read_until
                            || known.parsed.as_ref().map(|p| p.responder.as_str())
                                != Some(self.responder)
                        {
                            self.fatal_error = Some(PromptAnswerError::KeyRefused(
                                KeyRefusalReason::ScreenChanged,
                            ));
                            return;
                        }
                        if let Some(ref rec) = self.target_parsed.record {
                            let current_rec = self
                                .host
                                .record_request(self.pane_id, self.agent)
                                .ok()
                                .flatten();
                            if current_rec.as_ref().map(|r| r.id.as_str()) != Some(rec.id.as_str())
                            {
                                self.fatal_error = Some(PromptAnswerError::KeyRefused(
                                    KeyRefusalReason::RecordChanged,
                                ));
                                return;
                            }
                        }
                    }

                    if !move_step {
                        *self.committed = true;
                    }
                    let send_res = if let Some(ref keys) = step.keys {
                        self.host.send_keys(self.pane_id, keys, true)
                    } else if let Some(ref text) = step.text {
                        self.host.send_text(self.pane_id, text, true)
                    } else {
                        Ok(())
                    };
                    if let Err(err) = send_res {
                        if first && err.is_herdr_before_write() {
                            *self.committed = false;
                        }
                        self.fatal_error = Some(err);
                        return;
                    }
                    if move_step {
                        self.host.sleep_ms(30);
                    }
                }
            }

            let mut plan_io = PlanIo {
                host,
                tracker,
                open_code_state,
                pane: &pane,
                panes: &panes,
                agent: &agent,
                pane_id,
                asking_n,
                responder: &responder,
                target_parsed: &target_parsed,
                codex_home: options.codex_home.as_deref(),
                reread_moves: list_mode || reread_each_move,
                committed: &mut committed,
                last_seen_id: &mut last_seen_id,
                fatal_error: None,
                guard_key: &guard_key,
            };

            let outcome = execute_interaction_plan(&mut plan, opt_idx, &mut plan_io);
            let fatal = plan_io.fatal_error.take();
            drop(plan_io);
            if let Some(err) = fatal {
                return Err(err);
            }
            if outcome == ExecutionOutcome::PromptChanged {
                return Err(PromptAnswerError::prompt_changed());
            }
        } else {
            let mut walked = false;
            for (step_idx, step) in steps.iter().enumerate() {
                let is_move = step.keys.as_ref().is_some_and(|ks| {
                    ks.iter().all(|k| {
                        k == key::UP
                            || k == key::DOWN
                            || (sideways && (k == key::LEFT || k == key::RIGHT))
                    })
                });
                let more = step_idx + 1 < steps.len();

                if !is_asking_active(tracker, pane_id, asking_n) {
                    return Err(PromptAnswerError::prompt_changed());
                }

                let toggles_in_place = responder == "agy-question"
                    && target_parsed.prompt.multi_select
                    && !agy_write_in_opened;

                // Wait for inline custom editor to open before pasting.
                if editor_answer_text.is_some()
                    && committed
                    && !custom_typed
                    && check_before_text
                    && (responder != "agy-question" || agy_write_in_opened)
                    && !wait_custom_editor_ready(
                        host,
                        tracker,
                        open_code_state,
                        &pane,
                        &panes,
                        &agent,
                        pane_id,
                        asking_n,
                        &responder,
                        &target_parsed,
                        &ticks,
                        "",
                        options.codex_home.as_deref(),
                    )
                {
                    return Err(PromptAnswerError::prompt_changed());
                }

                // Wait for pasted text to appear in inline custom editor before Enter.
                if let Some(ref editor_text) = editor_answer_text {
                    if custom_typed
                        && check_before_text
                        && !wait_custom_editor_ready(
                            host,
                            tracker,
                            open_code_state,
                            &pane,
                            &panes,
                            &agent,
                            pane_id,
                            asking_n,
                            &responder,
                            &target_parsed,
                            &ticks,
                            editor_text,
                            options.codex_home.as_deref(),
                        )
                    {
                        return Err(PromptAnswerError::prompt_changed());
                    }
                }

                if is_move && walked && (list_mode || reread_each_move) {
                    let Some(shown) = wait_on_row(
                        host,
                        tracker,
                        open_code_state,
                        &pane,
                        &panes,
                        &agent,
                        pane_id,
                        asking_n,
                        &responder,
                        &target_parsed,
                        cursor,
                        moved,
                        toggles_in_place,
                        &ticks,
                        options.codex_home.as_deref(),
                    ) else {
                        return Err(PromptAnswerError::prompt_changed());
                    };
                    last_seen_id = Some(shown.prompt.id.clone());
                    seen = Some(shown);
                }

                if !is_move && (!committed || toggles_in_place) {
                    if moved || (toggles_in_place && committed) {
                        let Some(shown) = wait_on_row(
                            host,
                            tracker,
                            open_code_state,
                            &pane,
                            &panes,
                            &agent,
                            pane_id,
                            asking_n,
                            &responder,
                            &target_parsed,
                            cursor,
                            moved,
                            toggles_in_place,
                            &ticks,
                            options.codex_home.as_deref(),
                        ) else {
                            return Err(PromptAnswerError::prompt_changed());
                        };
                        last_seen_id = Some(shown.prompt.id.clone());
                        seen = Some(shown);
                    }
                    if host.is_aborted() {
                        return Err(PromptAnswerError::prompt_changed());
                    }
                }

                let resolved_step: AnswerStep = if step.pick == Some(true) {
                    match seen
                        .as_ref()
                        .and_then(|s| s.row_key.as_ref())
                        .and_then(|rk| rk.clone())
                    {
                        Some(k) => k,
                        None => return Err(PromptAnswerError::prompt_changed()),
                    }
                } else {
                    step.clone()
                };

                // Determine whether this step requires pre-send screen verification.
                let claude_down = responder == "claude-question"
                    && target_parsed.prompt.multi_select
                    && resolved_step
                        .keys
                        .as_ref()
                        .and_then(|k| k.first())
                        .is_some_and(|k| k == key::DOWN);
                let codex_notes_paste =
                    committed && responder == "codex-question" && resolved_step.text.is_some();
                let typed_editor = if custom_typed
                    && resolved_step
                        .keys
                        .as_ref()
                        .is_some_and(|k| k.len() == 1 && (k[0] == key::ENTER || claude_down))
                {
                    editor_answer_text.as_deref()
                } else {
                    None
                };
                let omp_enter = responder == "omp-form"
                    && resolved_step
                        .keys
                        .as_ref()
                        .and_then(|k| k.first())
                        .is_some_and(|k| k == key::ENTER);

                let needs_verify = !committed
                    || responder == "omp-form"
                    || toggles_in_place
                    || typed_editor.is_some()
                    || codex_notes_paste;

                guard_key(host, pane_id, &agent)?;

                if needs_verify {
                    let read_until = host.now_ms().saturating_add(SETTLE_MS);
                    let settle_mode = if omp_enter && custom_typed {
                        SettleMode::OmpFormDraft
                    } else if typed_editor.is_some() || codex_notes_paste {
                        SettleMode::Editor
                    } else if responder == "pi-question"
                        || responder == "pi-confirm"
                        || responder.starts_with("fallback")
                    {
                        SettleMode::None
                    } else {
                        SettleMode::Verify
                    };

                    let verify_opts = ReadKnownOptions {
                        codex_home: options.codex_home.clone(),
                        markdown: true,
                        settle: settle_mode,
                    };
                    let now_ms = host.now_ms();
                    let known = read_known_prompt(
                        host,
                        tracker,
                        open_code_state,
                        None,
                        pane_id,
                        &pane,
                        &agent,
                        &verify_opts,
                        now_ms,
                    )?;
                    if known.stale || known.input_unverified || host.now_ms() > read_until {
                        return Err(PromptAnswerError::KeyRefused(
                            KeyRefusalReason::ScreenChanged,
                        ));
                    }

                    let screen = match known.screen {
                        Some(s) => s,
                        None if settle_mode == SettleMode::None
                            && responder.starts_with("fallback") =>
                        {
                            let s = host.live_screen(pane_id)?;
                            if host.is_aborted() {
                                return Err(PromptAnswerError::KeyRefused(
                                    KeyRefusalReason::Cancelled,
                                ));
                            }
                            s
                        }
                        None => String::new(),
                    };
                    if matches!(settle_mode, SettleMode::Editor)
                        && (screen.is_empty() || known.suppress_fallback)
                    {
                        return Err(PromptAnswerError::KeyRefused(
                            KeyRefusalReason::ScreenChanged,
                        ));
                    }

                    let shown = known.parsed.as_ref();
                    let settled = known.settled.as_ref();
                    let on_cursor = !is_move
                        && resolved_step.keys.as_ref().is_some_and(|ks| {
                            ks.iter().all(|k| k == key::ENTER || k == key::SPACE)
                        });

                    let verified = if responder == "codex-question"
                        && (codex_notes_paste || typed_editor.is_some())
                    {
                        if !is_asking_active(tracker, pane_id, asking_n) || host.is_aborted() {
                            false
                        } else if let Some(notes) = parse_codex_notes(&screen, typed_editor) {
                            host.codex_served_ask(pane_id, notes).prompt.id
                                == target_parsed.prompt.id
                        } else {
                            false
                        }
                    } else if let Some(editor_text) = typed_editor {
                        if !is_asking_active(tracker, pane_id, asking_n) || host.is_aborted() {
                            false
                        } else if check_before_text {
                            inline_editor_matches(
                                &responder,
                                &target_parsed,
                                &ticks,
                                shown,
                                &screen,
                                editor_text,
                            )
                        } else if responder == "codex-async-question" {
                            codex_async_answer_matches(&screen, &target_parsed, editor_text)
                        } else if responder == "omp-question" {
                            omp_custom_editor_matches(
                                &screen,
                                &OmpTypedEditorAnswer {
                                    prompt: target_parsed.prompt.clone(),
                                    text: editor_text.to_string(),
                                },
                            )
                        } else if responder == "opencode-v1-question" {
                            opencode_v1_custom_editor_matches(
                                &screen,
                                &TypedEditorAnswer {
                                    prompt: &target_parsed,
                                    text: editor_text,
                                },
                            )
                        } else {
                            let mode = if claude_down {
                                EditorCursor::Editor
                            } else {
                                EditorCursor::Submit
                            };
                            shown.is_some_and(|s| {
                                s.prompt.agent == target_parsed.prompt.agent
                                    && s.custom_editor_matches
                                        .as_ref()
                                        .is_some_and(|f| f(&target_parsed, editor_text, mode))
                            })
                        }
                    } else if responder == "omp-form"
                        && (committed || (omp_enter && omp_checks.is_some()))
                    {
                        verify_omp_form_step(
                            shown,
                            settled,
                            &target_parsed,
                            cursor,
                            moved,
                            omp_enter,
                            custom_typed,
                            omp_draft.as_deref(),
                            omp_checks.as_ref(),
                        )
                    } else {
                        verify_same_question(
                            &agent,
                            &responder,
                            &target_parsed,
                            shown,
                            &screen,
                            settled,
                            cursor,
                            moved,
                            on_cursor,
                            toggles_in_place,
                            &ticks,
                            is_asking_active(tracker, pane_id, asking_n),
                        )
                    };

                    if !verified {
                        return Err(PromptAnswerError::KeyRefused(
                            KeyRefusalReason::ScreenChanged,
                        ));
                    }

                    if let Some(ref rec) = target_parsed.record {
                        let current_rec = host.record_request(pane_id, &agent)?;
                        if current_rec.as_ref().map(|r| r.id.as_str()) != Some(rec.id.as_str()) {
                            return Err(PromptAnswerError::KeyRefused(
                                KeyRefusalReason::RecordChanged,
                            ));
                        }
                    }

                    if matches!(responder.as_str(), "pi-question" | "pi-confirm") {
                        let info = host.process_info(pane_id).ok().flatten();
                        if !pi_owns_input_from_info(info.as_ref(), host.is_windows()) {
                            return Err(PromptAnswerError::KeyRefused(
                                KeyRefusalReason::PiNotInFront,
                            ));
                        }
                    }

                    if agent == "codex" && host.codex_question_closed(pane_id, &target_parsed) {
                        return Err(PromptAnswerError::KeyRefused(
                            KeyRefusalReason::CodexQuestionClosed,
                        ));
                    }
                }

                // Execute the actual key/text write.
                let first_commit = !is_move && !committed;
                if !is_move {
                    committed = true;
                }
                if !is_move && (!is_asking_active(tracker, pane_id, asking_n) || host.is_aborted())
                {
                    if first_commit {
                        committed = false;
                    }
                    return Err(PromptAnswerError::KeyRefused(KeyRefusalReason::Cancelled));
                }

                let write_res = if let Some(ref keys) = resolved_step.keys {
                    host.send_keys(pane_id, keys, true)
                } else if let Some(ref text) = resolved_step.text {
                    host.send_text(pane_id, text, true)
                } else {
                    Ok(())
                };

                if let Err(err) = write_res {
                    if first_commit && err.is_herdr_before_write() {
                        committed = false;
                    }
                    if !is_move
                        && err.is_herdr_cancelled()
                        && (!is_asking_active(tracker, pane_id, asking_n) || host.is_aborted())
                    {
                        return Err(PromptAnswerError::KeyRefused(KeyRefusalReason::Cancelled));
                    }
                    return Err(err);
                }

                if more {
                    host.sleep_ms(30);
                }

                // Track post-step cursor, custom typing, bracketed paste draft, and ticks.
                if responder == "agy-question"
                    && body.custom_text.is_some()
                    && !is_move
                    && resolved_step
                        .keys
                        .as_ref()
                        .is_some_and(|ks| ks.iter().any(|k| k == key::ENTER))
                {
                    agy_write_in_opened = true;
                }
                if let Some(ref text) = resolved_step.text {
                    custom_typed = true;
                    if responder == "omp-form" {
                        omp_draft = strip_bracketed_paste(text);
                    }
                }
                if is_move {
                    moved = true;
                    walked = true;
                    if let Some(ref keys) = resolved_step.keys {
                        for k in keys {
                            if k == key::DOWN || k == key::RIGHT {
                                cursor += 1;
                            } else {
                                cursor = (cursor - 1).max(0);
                            }
                        }
                    }
                } else if toggles_in_place
                    && resolved_step
                        .keys
                        .as_ref()
                        .is_some_and(|ks| ks.len() == 1 && ks[0] == key::SPACE)
                {
                    let c = cursor.max(0) as usize;
                    if !ticks.remove(&c) {
                        ticks.insert(c);
                    }
                }
            }
        }

        answered = true;
        *delivered = Some(if read_from_record(&target_parsed) {
            AnswerWay::Record
        } else {
            AnswerWay::Screen
        });
        if committed {
            if let Some(ref rec) = parsed_prompt.record {
                *record_to_settle = Some((agent.clone(), rec.id.clone()));
            }
            if body.option_index.map(|i| i as isize) != target_parsed.reject_with_escape_index {
                note_command_evidence(
                    tracker,
                    pane_id,
                    &prompt.id,
                    Some(&target_parsed.responder),
                    host.now_ms(),
                );
            }
        }
        Ok(())
    })();

    // Finally-block cleanup (always runs even on error).
    tracker.end_answer(pane_id);
    if queue_opened && !answered {
        let _ = close_open_question(host, pane_id);
    }
    if committed {
        if *waited_on && delivered.is_some() {
            let now_ms = host.now_ms();
            tracker.asking_answered(
                pane_id,
                matched_asking_n,
                &parsed_prompt,
                Some(&target_parsed.prompt.id),
                now_ms,
            );
        } else {
            tracker.asking_ended(pane_id);
        }
        if target_parsed.responder == "claude-held" {
            tracker.clear_held_candidate(pane_id);
        }
        if matches!(target_parsed.responder.as_str(), "agy-trust" | "devin-trust") {
            let now_ms = host.now_ms();
            tracker.note_trust_answered(pane_id, target_parsed.prompt.id.clone(), now_ms);
        }
    }

    if let Err(err) = key_exec_result {
        return match err {
            PromptAnswerError::KeyRefused(_) => Err(PromptAnswerError::prompt_changed()),
            other => Err(other),
        };
    }

    // Post-commit queue close & settling setup.
    if target_parsed.responder == "codex-async-question" {
        tracker.queue_fronts.shift_remove(pane_id);
        let _ = close_queue(host, pane_id, &target_parsed.prompt.id);
    }

    let resp = target_parsed.responder.as_str();
    if matches!(
        resp,
        "pi-ask-question"
            | "pi-ask-submit"
            | "pi-questionnaire-question"
            | "pi-questionnaire-submit"
    ) {
        let now_ms = host.now_ms();
        tracker.form_answered(pane_id, now_ms);
    }

    if matches!(
        resp,
        "claude-question" | "claude-submit" | "claude-approval" | "claude-plan" | "claude-confirm"
    ) {
        *still_condition = Some(StillCondition::ClaudeStep(Box::new(target_parsed)));
    } else if target_parsed.prompt.steps.is_some() {
        *still_condition = Some(StillCondition::SameContent(target_parsed.prompt.id));
    } else if matches!(resp, "claude-model" | "claude-effort" | "codex-model") {
        let id = last_seen_id.unwrap_or(target_parsed.prompt.id);
        *still_condition = Some(StillCondition::SameContent(id));
    } else if record_to_settle.is_some() {
        *still_condition = Some(StillCondition::SameContent(target_parsed.prompt.id));
    }

    Ok(())
}

fn is_asking_active(tracker: &PromptTracker, pane_id: &str, asking_n: u64) -> bool {
    tracker
        .askings
        .get(pane_id)
        .is_some_and(|a| a.n == asking_n && a.content.is_some())
}

fn strip_bracketed_paste(text: &str) -> Option<String> {
    text.strip_prefix("\u{001b}[200~")
        .and_then(|s| s.strip_suffix("\u{001b}[201~"))
        .map(ToString::to_string)
}

fn ticked_matches(shown: &ParsedPrompt, toggles_in_place: bool, ticks: &HashSet<usize>) -> bool {
    !toggles_in_place
        || (shown.checked_option_indices.len() == ticks.len()
            && shown
                .checked_option_indices
                .iter()
                .all(|idx| ticks.contains(idx)))
}

fn same_bound_radio(shown: &ParsedPrompt, parsed: &ParsedPrompt, moved: bool) -> bool {
    moved
        && parsed.omp_form_radio_group.is_some()
        && shown.omp_form_radio_group == parsed.omp_form_radio_group
        && shown.omp_call == parsed.omp_call
        && shown.menu_labels == parsed.menu_labels
}

fn same_omp_form_field(
    field: Option<&ParsedPrompt>,
    parsed: &ParsedPrompt,
    cursor: isize,
    moved: bool,
) -> bool {
    let Some(field) = field else {
        return false;
    };
    if field.responder != "omp-form" || field.selected_index != cursor {
        return false;
    }
    same_bound_radio(field, parsed, moved)
        || (field.prompt.question == parsed.prompt.question
            && field.native_steps.as_ref().map(|s| s.index)
                == parsed.native_steps.as_ref().map(|s| s.index)
            && field.omp_call == parsed.omp_call
            && field.menu_labels == parsed.menu_labels)
}

#[allow(clippy::too_many_arguments)]
fn verify_omp_form_step(
    shown: Option<&ParsedPrompt>,
    settled: Option<&ParsedPrompt>,
    parsed: &ParsedPrompt,
    cursor: isize,
    moved: bool,
    omp_enter: bool,
    custom_typed: bool,
    omp_draft: Option<&str>,
    omp_checks: Option<&HashSet<usize>>,
) -> bool {
    if !same_omp_form_field(shown, parsed, cursor, moved) {
        return false;
    }
    let Some(settled) = settled else {
        return false;
    };
    if !same_omp_form_field(Some(settled), parsed, cursor, moved) {
        return false;
    }
    if !omp_enter {
        return true;
    }
    if custom_typed
        && settled.prompt.default_custom_text.as_deref().unwrap_or("") != omp_draft.unwrap_or("")
    {
        return false;
    }
    let Some(checks) = omp_checks else {
        return true;
    };
    if settled.checked_option_indices.len() != checks.len()
        || !settled
            .checked_option_indices
            .iter()
            .all(|idx| checks.contains(idx))
    {
        return false;
    }
    let other = if settled.custom_menu_index.is_some() {
        settled
            .omp_form_choices
            .as_ref()
            .and_then(|c| c.shown.other.as_ref())
    } else {
        None
    };
    match other {
        Some(o) => o.ticked == custom_typed && o.text == omp_draft.unwrap_or(""),
        None => !custom_typed,
    }
}

fn inline_editor_matches(
    responder: &str,
    parsed: &ParsedPrompt,
    ticks: &HashSet<usize>,
    shown: Option<&ParsedPrompt>,
    screen: &str,
    draft: &str,
) -> bool {
    match responder {
        "pi-questionnaire-question" => shown.is_some_and(|s| {
            s.prompt.id == parsed.prompt.id
                && parsed.custom_menu_index.map(|i| i as isize) == Some(s.selected_index)
                && pi_questionnaire_input_matches(s, draft)
        }),
        "pi-ask-question" => shown.is_some_and(|s| {
            s.prompt.id == parsed.prompt.id
                && parsed.custom_menu_index.map(|i| i as isize) == Some(s.selected_index)
                && s.pi_ask_typing == Some(true)
                && s.pi_ask_draft.as_deref() == Some(draft)
        }),
        "agy-question" => agy_custom_editor_matches(screen, parsed, ticks, draft, false),
        _ => false,
    }
}

#[allow(clippy::too_many_arguments)]
fn verify_same_question(
    agent: &str,
    responder: &str,
    parsed: &ParsedPrompt,
    shown: Option<&ParsedPrompt>,
    screen: &str,
    settled: Option<&ParsedPrompt>,
    cursor: isize,
    moved: bool,
    on_cursor: bool,
    toggles_in_place: bool,
    ticks: &HashSet<usize>,
    asks_active: bool,
) -> bool {
    if matches!(responder, "pi-question" | "pi-confirm") {
        let dialog = parse_pi_dialog(screen, true);
        return dialog.is_some_and(|d| {
            d.prompt.id == parsed.prompt.id && (!on_cursor || d.selected_index == cursor)
        });
    }
    if responder.starts_with("fallback") {
        if !asks_active {
            return false;
        }
        let drawn = parse_fallback_parsed_prompt(agent, screen);
        let card = match (parsed.record.as_ref(), record_for(agent)) {
            (Some(rec), Some(spec)) => with_record(&drawn, Some(rec), screen, &spec),
            _ => drawn,
        };
        return card.prompt.id == parsed.prompt.id && (!on_cursor || card.selected_index == cursor);
    }
    if let Some(s) = shown {
        if same_bound_radio(s, parsed, moved) {
            return !on_cursor || s.selected_index == cursor;
        }
    }
    let Some(s) = shown else {
        return false;
    };
    let id_ok = if responder == "agy-question" {
        agy_same_question(Some(s), parsed)
    } else {
        s.prompt.id == parsed.prompt.id
    };
    if !id_ok {
        return false;
    }
    s.prompt.question == parsed.prompt.question
        && s.omp_call == parsed.omp_call
        && s.native_steps.as_ref().map(|n| n.index) == parsed.native_steps.as_ref().map(|n| n.index)
        && (!on_cursor
            || (s.selected_index == cursor
                && ticked_matches(s, toggles_in_place, ticks)
                && settled.is_none_or(|st| {
                    st.selected_index == cursor && ticked_matches(st, toggles_in_place, ticks)
                })))
}

#[allow(clippy::too_many_arguments)]
fn wait_on_row<H: PromptAnswerHost>(
    host: &mut H,
    tracker: &mut PromptTracker,
    open_code_state: &mut OpenCodePromptState,
    pane: &HerdrPane,
    panes: &[HerdrPane],
    agent: &str,
    pane_id: &str,
    asking_n: u64,
    responder: &str,
    parsed: &ParsedPrompt,
    cursor: isize,
    moved: bool,
    toggles_in_place: bool,
    ticks: &HashSet<usize>,
    codex_home: Option<&str>,
) -> Option<ParsedPrompt> {
    let deadline = host.now_ms().saturating_add(SETTLE_MS);
    let opts = ReadKnownOptions {
        codex_home: codex_home.map(ToString::to_string),
        markdown: false,
        settle: SettleMode::None,
    };
    loop {
        if !is_asking_active(tracker, pane_id, asking_n)
            || host.is_aborted()
            || host.now_ms() >= deadline
        {
            return None;
        }
        let now = host.now_ms();
        let _ = panes;
        let Ok(read) = read_known_prompt(
            host,
            tracker,
            open_code_state,
            None,
            pane_id,
            pane,
            agent,
            &opts,
            now,
        ) else {
            return None;
        };
        if host.now_ms() > deadline {
            return None;
        }
        let screen = read.screen.as_deref().unwrap_or("");
        let shown = read.parsed.as_ref();
        let aimed = if matches!(responder, "pi-question" | "pi-confirm") && cursor != 0 {
            parse_pi_dialog(screen, true).is_some_and(|d| {
                d.prompt.id == parsed.prompt.id
                    && d.selected_index == cursor
                    && prompt_tail_is_active(&d, screen)
            })
        } else {
            shown.is_some_and(|s| {
                let id_ok = if responder == "agy-question" {
                    agy_same_question(Some(s), parsed)
                } else {
                    s.prompt.id == parsed.prompt.id || same_bound_radio(s, parsed, moved)
                };
                id_ok
                    && s.selected_index == cursor
                    && ticked_matches(s, toggles_in_place, ticks)
                    && (responder != "pi-questionnaire-question"
                        || s.pi_questionnaire_input.is_none())
            })
        };

        if !read.input_unverified && is_asking_active(tracker, pane_id, asking_n) && aimed {
            return read.parsed.or_else(|| parse_pi_dialog(screen, true));
        }
        host.sleep_ms(50);
    }
}

#[allow(clippy::too_many_arguments)]
fn wait_custom_editor_ready<H: PromptAnswerHost>(
    host: &mut H,
    tracker: &mut PromptTracker,
    open_code_state: &mut OpenCodePromptState,
    pane: &HerdrPane,
    panes: &[HerdrPane],
    agent: &str,
    pane_id: &str,
    asking_n: u64,
    responder: &str,
    parsed: &ParsedPrompt,
    ticks: &HashSet<usize>,
    draft: &str,
    codex_home: Option<&str>,
) -> bool {
    let deadline = host.now_ms().saturating_add(SETTLE_MS);
    if single_line_inline_editor(responder) {
        let opts = ReadKnownOptions {
            codex_home: codex_home.map(ToString::to_string),
            markdown: false,
            settle: SettleMode::None,
        };
        while is_asking_active(tracker, pane_id, asking_n)
            && !host.is_aborted()
            && host.now_ms() < deadline
        {
            let now = host.now_ms();
            let _ = panes;
            let Ok(read) = read_known_prompt(
                host,
                tracker,
                open_code_state,
                None,
                pane_id,
                pane,
                agent,
                &opts,
                now,
            ) else {
                return false;
            };
            if read.input_unverified
                || !is_asking_active(tracker, pane_id, asking_n)
                || host.is_aborted()
                || host.now_ms() >= deadline
            {
                return false;
            }
            let screen = read.screen.as_deref().unwrap_or("");
            if inline_editor_matches(
                responder,
                parsed,
                ticks,
                read.parsed.as_ref(),
                screen,
                draft,
            ) {
                return true;
            }
            if draft.is_empty()
                || !inline_editor_matches(
                    responder,
                    parsed,
                    ticks,
                    read.parsed.as_ref(),
                    screen,
                    "",
                )
            {
                return false;
            }
            host.sleep_ms(50);
        }
        return false;
    }

    if responder == "agy-question" {
        while is_asking_active(tracker, pane_id, asking_n)
            && !host.is_aborted()
            && host.now_ms() < deadline
        {
            let Ok(screen) = host.live_screen(pane_id) else {
                return false;
            };
            if !is_asking_active(tracker, pane_id, asking_n)
                || host.is_aborted()
                || host.now_ms() >= deadline
            {
                return false;
            }
            if inline_editor_matches(responder, parsed, ticks, None, &screen, draft) {
                return true;
            }
            if agy_custom_editor_matches(&screen, parsed, ticks, draft, true) {
                host.sleep_ms(50);
                continue;
            }
            let before = parse_agy_question(&screen);
            let still_before = before.as_ref().is_some_and(|b| {
                agy_same_question(Some(b), parsed)
                    && parsed.custom_menu_index.map(|i| i as isize) == Some(b.selected_index)
                    && ticked_matches(b, parsed.prompt.multi_select, ticks)
            });
            if !still_before {
                return false;
            }
            host.sleep_ms(50);
        }
        return false;
    }

    false
}
