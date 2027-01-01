//! High-level 9-engine prompt detection orchestrator (`readKnownPrompt`, `fallbackCard`,
//! `readPrompt`, `currentPrompt`, `shownPromptText`, `waitingCard`).
//!
//! All external I/O (Herdr pane reads, scroll info, process info, OpenCode service, Pi/OMP
//! transcripts, Codex rollout, record lookups, approval hub) is injected via [`PromptDetectHost`],
//! enabling deterministic testing, differential verification, and clean reuse by Crate 4
//! (`ovis-prompt-answer`).

use ovis_claude_history_artifacts::claude_input::{
    viewport_shows_live, ScrollOffset, SUGGESTION_READ_MS,
};
use ovis_conv_aux::record_cards::record_for;
use ovis_conversation_and_ledgers::codex_queue::{
    codex_queued_prompt, queued_question_count, QueuedQuestion,
};
use ovis_dialogs_core::fallback::parse_fallback_parsed_prompt;
use ovis_dialogs_core::shared::{
    public_prompt, strip_ansi, InteractivePrompt, ParsedPrompt, PromptInternal, RecordRequest,
};
use ovis_dialogs_omp_form::omp_ask::{
    omp_call_prompt, omp_form_prompt, omp_markdown_prompt, omp_step_prompt, OmpAskCall,
};
use ovis_dialogs_omp_form::omp_form::{omp_form_on_screen, omp_form_textarea_focus};
use ovis_dialogs_pi::pi_questionnaire::{
    is_pi_questionnaire_screen, parse_pi_questionnaire, pi_questionnaire_of,
};
use ovis_dialogs_registry_records::opencode::{
    open_code_permission_prompt, OpenCodePermissionRequest as DialogOpenCodePermissionRequest,
    OpenCodePermissionSource as DialogOpenCodePermissionSource,
};
use ovis_dialogs_registry_records::record::with_record;
use ovis_dialogs_registry_records::registry::{agent_picker_waits, is_screen_read_agent};
use ovis_herdr_client::PaneProcessInfo;
use ovis_opencode_core::opencode::opencode_session_id;
use ovis_opencode_core::opencode_prompt::{
    open_code_permissions_read, OpenCodeFormInfo, OpenCodePermissionRequest, OpenCodePromptState,
};
use ovis_pane_state::{HerdrPane, SessionSnapshot};
use ovis_pi_codex_readers::pi_questionnaire::PiQuestionnaireCall;
use ovis_pi_omp_stores::common::labelled_agent;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

use crate::commands::{
    idle_shell_holds_input_from_info, omp_owns_input_from_info, pi_owns_input_from_info,
};
use crate::error::PromptDetectError;
use crate::opencode_card::{build_opencode_form_parsed, OpenCodeFormMeta};
use crate::registry::{
    claude_input_box_ends_screen, codex_questions_collapsed, default_registry, has_claude_tabs_bar,
    has_omp_tabs_hint, has_pi_tabs_bar, is_allowed_agent_or_unlabelled, parse_prompt_full,
    plain_screen,
};
use crate::state::{
    OmpLookupEntry, OmpLookups, PromptTracker, QueueRollout, StampedPrompt, OMP_LOOKUP_FAILURES,
    QUEUE_ROLLOUT_MS, SMALL_LRU_MAX,
};
use crate::suggestions::claude_held_is_grey_parsed;
use crate::waiting::{held_only, wait_status, waiting_kind_of, WaitingKind};

/// Result of querying OpenCode's live service for pending forms & permissions on a session.
#[derive(Debug, Clone, Default)]
pub struct OpenCodePendingResult {
    /// Service version string (e.g. `"2.1.0"`), `None` if no verified service is available.
    pub service_version: Option<String>,
    /// Pending question forms (`None` if the request failed or service was unavailable).
    pub forms: Option<Vec<OpenCodeFormInfo>>,
    /// Pending permission requests (`None` if unsupported by version or failed).
    pub permissions: Option<Vec<OpenCodePermissionRequest>>,
}

/// Result of querying an OMP pane's transcript for open `ask` tool calls.
#[derive(Debug, Clone)]
pub enum OmpTranscriptResult {
    /// Transcript resolved and parsed.
    Found { path: String, open: Vec<OmpAskCall> },
    /// Conversation has not started yet (clears cached binding immediately).
    ConversationNotStarted,
    /// Transient lookup failure (retains cached binding up to [`OMP_LOOKUP_FAILURES`]).
    TransientError(String),
}

/// Zero-I/O injectable backend trait for prompt detection (`ovis-prompt-detect` & `ovis-prompt-answer`).
pub trait PromptDetectHost {
    /// Current session snapshot of live panes.
    fn snapshot(&mut self) -> Result<SessionSnapshot, PromptDetectError>;

    /// Reads the live detection-text screen for `pane_id`.
    fn live_screen(&mut self, pane_id: &str) -> Result<String, PromptDetectError>;

    /// Reads the visible ANSI viewport for `pane_id` (bounded by `timeout_ms`).
    fn read_visible_ansi(
        &mut self,
        _pane_id: &str,
        _timeout_ms: u64,
    ) -> Result<Option<String>, PromptDetectError> {
        Ok(None)
    }

    /// Reads scroll offset info for `pane_id`.
    fn scroll_info(&mut self, _pane_id: &str) -> Result<Option<ScrollOffset>, PromptDetectError> {
        Ok(None)
    }

    /// Reads foreground process info for `pane_id`.
    fn process_info(
        &mut self,
        _pane_id: &str,
    ) -> Result<Option<PaneProcessInfo>, PromptDetectError> {
        Ok(None)
    }

    /// Whether the host platform is Windows (disables foreground process-group checks).
    fn is_windows(&self) -> bool {
        cfg!(windows)
    }

    /// Whether the current read has been aborted by caller cancellation.
    fn is_aborted(&self) -> bool {
        false
    }

    /// Queries OpenCode pending forms and permissions for `session_id`.
    fn opencode_pending(
        &mut self,
        _pane_id: &str,
        _session_id: &str,
    ) -> Result<OpenCodePendingResult, PromptDetectError> {
        Ok(OpenCodePendingResult::default())
    }

    /// Resolves Pi's transcript path for `pane_id`.
    fn pi_transcript_path(&mut self, _pane_id: &str) -> Result<Option<String>, PromptDetectError> {
        Ok(None)
    }

    /// Attempts to bind a `pi-ask` extension `ask_user` form for `pane_id`.
    fn pi_ask_bind(
        &mut self,
        _pane_id: &str,
        _transcript_path: &str,
    ) -> Result<Option<ParsedPrompt>, PromptDetectError> {
        Ok(None)
    }

    /// Returns `true` if `pi-ask` extension activity refuses terminal key injection on `pane_id`.
    fn pi_ask_refuses_keys(&mut self, _pane_id: &str) -> Result<bool, PromptDetectError> {
        Ok(false)
    }

    /// Reads pending Pi questionnaire calls from `transcript_path` (`None` = unreadable/ambiguous).
    fn pi_pending_questionnaires(
        &mut self,
        _transcript_path: &str,
    ) -> Result<Option<Vec<PiQuestionnaireCall>>, PromptDetectError> {
        Ok(Some(Vec::new()))
    }

    /// Reads OMP transcript ask calls for `pane_id` / `cwd`.
    fn omp_transcript_asks(
        &mut self,
        _pane_id: &str,
        _cwd: &str,
    ) -> Result<OmpTranscriptResult, PromptDetectError> {
        Ok(OmpTranscriptResult::ConversationNotStarted)
    }

    /// Reads the latest pending session record request for `agent` (`agy`, `grok`, etc.).
    fn record_request(
        &mut self,
        _pane_id: &str,
        _agent: &str,
    ) -> Result<Option<RecordRequest>, PromptDetectError> {
        Ok(None)
    }

    /// Binds a parsed `codex-question` card to any active Codex server ask (`withServedAsk`).
    fn codex_served_ask(&mut self, _pane_id: &str, parsed: ParsedPrompt) -> ParsedPrompt {
        parsed
    }

    /// Resolves Codex's rollout path and unanswered async questions for collapsed queue display.
    fn codex_queued_questions(
        &mut self,
        _pane_id: &str,
        _cwd: &str,
        _codex_home: Option<&str>,
    ) -> Result<Option<(String, Vec<QueuedQuestion>)>, PromptDetectError> {
        Ok(None)
    }

    /// Returns `true` if `ApprovalHub` currently holds at least one request for `pane_id`.
    fn hub_has_held(&self, _pane_id: &str) -> bool {
        false
    }

    /// Optional terminal title for `pane_id` (used by `wait_status`).
    fn terminal_title(&self, _pane_id: &str) -> Option<&str> {
        None
    }
}

/// Settling verification mode for `read_known_prompt`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum SettleMode {
    #[default]
    None,
    /// Re-read screen at the end and verify card ID + active step match.
    Verify,
    /// Re-read screen to verify inline custom editor state.
    Editor,
    /// Re-read screen allowing `omp_form_textarea_focus` fallback.
    OmpFormDraft,
}

/// Options controlling `read_known_prompt` and `read_prompt`.
#[derive(Debug, Clone, Default)]
pub struct ReadKnownOptions {
    pub codex_home: Option<String>,
    pub markdown: bool,
    pub settle: SettleMode,
}

/// Output of [`read_known_prompt`].
#[derive(Clone, Default)]
pub struct KnownPromptResult {
    pub parsed: Option<ParsedPrompt>,
    pub opencode_form: Option<OpenCodeFormMeta>,
    pub screen: Option<String>,
    pub stale: bool,
    pub input_unverified: bool,
    pub suppress_fallback: bool,
    pub settled: Option<ParsedPrompt>,
}

/// Output of [`fallback_card`].
#[derive(Clone)]
pub struct FallbackResult {
    pub parsed: Option<ParsedPrompt>,
    pub screen: String,
}

/// Output of [`read_prompt`].
#[derive(Clone)]
pub struct ReadPromptResult {
    pub agent: String,
    pub status: String,
    pub stamped: Option<StampedPrompt>,
    pub pane: HerdrPane,
    pub snapshot: SessionSnapshot,
    pub screen: Option<String>,
    pub stale: bool,
    pub input_unverified: bool,
    pub fallback_logged: bool,
}

/// Output of [`current_prompt`].
#[derive(Clone)]
pub struct CurrentPromptResult {
    pub stamped: StampedPrompt,
    pub screen: Option<String>,
}

/// Output of [`waiting_card`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WaitingCardInfo {
    pub kind: WaitingKind,
    pub id: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub asking: Option<String>,
}

/// Tri-state result of [`waiting_card`] matching `Promise<... | null | undefined>` in `prompt.ts`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WaitingCardOutcome {
    /// Agent is actively waiting on this card.
    Waiting(WaitingCardInfo),
    /// Confirmed no waiting card is shown.
    None,
    /// Read was inconclusive (raced, stale, unverified, `pi`, or OpenCode unavailable).
    Unknown,
}

fn to_dialog_opencode_permission(
    req: &OpenCodePermissionRequest,
) -> DialogOpenCodePermissionRequest {
    let mut input_map: Option<Map<String, Value>> = None;
    if let Some(ref cmd) = req.resolved_command {
        let mut m = Map::new();
        m.insert("command".to_owned(), Value::String(cmd.clone()));
        input_map = Some(m);
    }
    let source = req.source.as_ref().and_then(|s| {
        s.message_id
            .as_ref()
            .map(|msg_id| DialogOpenCodePermissionSource {
                message_id: msg_id.clone(),
                call_id: s.id.clone().unwrap_or_default(),
            })
    });
    DialogOpenCodePermissionRequest {
        id: req.id.clone(),
        session_id: req.session_id.clone(),
        action: req.action.clone(),
        resources: req.resources.clone(),
        save: (!req.save.is_empty()).then(|| req.save.clone()),
        metadata: req.metadata.clone(),
        source,
        input: input_map,
    }
}

fn with_omp_markdown<H: PromptDetectHost>(
    host: &mut H,
    pane_id: &str,
    cwd: &str,
    parsed: ParsedPrompt,
    markdown: bool,
    lookups: &mut OmpLookups,
) -> (Option<ParsedPrompt>, bool, Vec<OmpAskCall>, String) {
    let is_omp_card = matches!(
        parsed.responder.as_str(),
        "omp-question" | "omp-submit" | "omp-form"
    ) || parsed.native_steps.is_some();
    if !is_omp_card {
        return (Some(parsed), false, Vec::new(), String::new());
    }

    let mut path = String::new();
    let mut open: Vec<OmpAskCall> = Vec::new();
    let mut unverified = false;

    if !cwd.is_empty() {
        match host.omp_transcript_asks(pane_id, cwd) {
            Ok(OmpTranscriptResult::Found {
                path: found_path,
                open: found_open,
            }) => {
                path = found_path.clone();
                open = found_open.clone();
                lookups.shift_remove(pane_id);
                lookups.insert(
                    pane_id.to_owned(),
                    OmpLookupEntry {
                        path: found_path,
                        open: found_open,
                        failures: 0,
                    },
                );
                while lookups.len() > SMALL_LRU_MAX {
                    lookups.shift_remove_index(0);
                }
            }
            Ok(OmpTranscriptResult::ConversationNotStarted) => {
                lookups.shift_remove(pane_id);
            }
            Ok(OmpTranscriptResult::TransientError(_)) | Err(_) => {
                let remove = match lookups.get_mut(pane_id) {
                    None => false,
                    Some(last) if last.failures + 1 >= OMP_LOOKUP_FAILURES => true,
                    Some(last) => {
                        last.failures += 1;
                        path = last.path.clone();
                        open = last.open.clone();
                        unverified = true;
                        false
                    }
                };
                if remove {
                    lookups.shift_remove(pane_id);
                }
            }
        }
    }

    if parsed.responder == "omp-form" {
        let form = omp_form_prompt(&parsed, &open, &path);
        return (form.prompt, unverified || form.unverified, open, path);
    }

    let called = omp_call_prompt(&parsed, &open, &path);
    let bound = omp_step_prompt(&called.prompt, &open, &path);
    let final_card = if markdown {
        omp_markdown_prompt(&bound, &open)
    } else {
        bound
    };
    (
        Some(final_card),
        unverified || called.unverified,
        open,
        path,
    )
}

fn rebind_omp_card(card: &ParsedPrompt, open: &[OmpAskCall], path: &str) -> Option<ParsedPrompt> {
    if card.responder == "omp-form" {
        return omp_form_prompt(card, open, path).prompt;
    }
    let called = omp_call_prompt(card, open, path);
    Some(omp_step_prompt(&called.prompt, open, path))
}

fn codex_queued_to_parsed(prompt: InteractivePrompt) -> ParsedPrompt {
    let selected = prompt.default_option_index.unwrap_or(0) as isize;
    let custom = prompt.custom_option_index;
    let menu_labels: Vec<String> = prompt.options.iter().map(|o| o.label.clone()).collect();
    ParsedPrompt {
        prompt,
        result_text: None,
        catalog_changed: None,
        responder: "codex-queued-question".to_owned(),
        native_steps: None,
        pi_ask_form: None,
        pi_ask_typing: None,
        pi_ask_draft: None,
        pi_questionnaire_input: None,
        pi_questionnaire_input_rows: None,
        omp_call: None,
        claude_tabs: None,
        claude_model_switch: None,
        gjc_title_rows: None,
        gjc_title_width: None,
        gjc_call: None,
        claude_ultracode: None,
        omp_question_cut: None,
        approval_command: None,
        approval_held_only: None,
        approval_kind: None,
        menu_labels,
        selected_index: selected,
        checked_option_indices: Vec::new(),
        custom_menu_index: custom,
        reject_with_escape_index: None,
        option_steps: None,
        row_key: None,
        gjc_menu_identity: None,
        custom_steps: None,
        custom_editor_matches: None,
        omp_form_choices: None,
        omp_form_step_rows: None,
        omp_form_position_unverified: None,
        omp_form_radio_group: None,
        open_code_permission: None,
        record: None,
        agy_question_id: None,
        multi_steps: None,
    }
}

/// Detects a known prompt for `pane_id` across the 9 supported engines.
///
/// Mirrors `readKnownPrompt` in Ovis `server/prompt.ts` (lines 1163–1596), strictly pruned to
/// the 9 supported engines.
#[allow(clippy::too_many_arguments)]
pub fn read_known_prompt<H: PromptDetectHost>(
    host: &mut H,
    tracker: &mut PromptTracker,
    opencode_state: &mut OpenCodePromptState,
    omp_lookups_override: Option<&mut OmpLookups>,
    pane_id: &str,
    pane: &HerdrPane,
    agent: &str,
    options: &ReadKnownOptions,
    now_ms: u64,
) -> Result<KnownPromptResult, PromptDetectError> {
    if !is_allowed_agent_or_unlabelled(agent) {
        return Ok(KnownPromptResult::default());
    }

    // 1. OpenCode v2 native service (permissions first, then question forms)
    if agent == "opencode" {
        if let Some(session_id) = opencode_session_id(pane) {
            let (revision, issued) = {
                let state = opencode_state.begin(pane_id, &session_id, now_ms as i64);
                let rev = state.revision;
                state.issued += 1;
                (rev, state.issued)
            };
            let pending = host.opencode_pending(pane_id, &session_id)?;
            if host.is_aborted() || !opencode_state.entries.contains_key(pane_id) {
                return Ok(KnownPromptResult {
                    stale: true,
                    ..KnownPromptResult::default()
                });
            }
            let perms_supported = pending
                .service_version
                .as_deref()
                .is_some_and(open_code_permissions_read);
            let permissions = if perms_supported {
                pending.permissions
            } else {
                None
            };
            let forms = if pending.service_version.is_some() {
                pending.forms
            } else {
                None
            };

            let mut closed_now = false;
            let mut perm_card: Option<ParsedPrompt> = None;
            let mut form_card: Option<(ParsedPrompt, OpenCodeFormMeta)> = None;
            let mut no_pending_now = false;

            if let Some(state) = opencode_state.entries.get_mut(pane_id) {
                if state.revision == revision && issued >= state.applied {
                    state.applied = issued;
                    let permission_gone = permissions.as_ref().is_some_and(|listed| {
                        state.permissions.as_ref().is_some_and(|held| {
                            held.iter().any(|h| !listed.iter().any(|l| l.id == h.id))
                        })
                    });
                    let form_gone = forms.as_ref().is_some_and(|listed| {
                        state
                            .listed
                            .as_ref()
                            .is_some_and(|held| !listed.iter().any(|l| l.id == held.id))
                    });
                    if permission_gone || form_gone {
                        closed_now = true;
                    }
                    state.permissions = permissions.clone();
                    state.available = forms.is_some();
                    if let Some(ref listed_forms) = forms {
                        state.listed = listed_forms.first().cloned();
                        if state.listed.is_none() && state.form.is_some() {
                            state.draft = None;
                            state.form = None;
                            state.revision += 1;
                        }
                    }
                }

                if let Some(perm) = state.permissions.as_ref().and_then(|p| p.first()) {
                    let dialog_req = to_dialog_opencode_permission(perm);
                    perm_card = open_code_permission_prompt(&dialog_req);
                } else if let Some(form) = state.listed.clone() {
                    if !form.fields.is_empty() {
                        form_card =
                            build_opencode_form_parsed(&form, &session_id, state, now_ms as i64);
                    }
                } else {
                    no_pending_now = state.permissions.as_ref().is_none_or(Vec::is_empty);
                }
            }

            if closed_now {
                tracker.note_opencode_closed(pane_id, session_id.clone(), now_ms);
            }

            if let Some(card) = perm_card {
                return Ok(KnownPromptResult {
                    parsed: Some(card),
                    ..KnownPromptResult::default()
                });
            }

            let lists_read = forms.is_some() && (permissions.is_some() || !perms_supported);
            if form_card.is_none()
                && no_pending_now
                && lists_read
                && tracker.is_opencode_closed_settling(pane_id, &session_id, now_ms)
            {
                return Ok(KnownPromptResult {
                    suppress_fallback: true,
                    ..KnownPromptResult::default()
                });
            }

            if let Some((parsed, meta)) = form_card {
                return Ok(KnownPromptResult {
                    parsed: Some(parsed),
                    opencode_form: Some(meta),
                    ..KnownPromptResult::default()
                });
            }
            // Otherwise fall through to OpenCode v1 screen reader below.
        }
    }

    // 2. Screen-read eligibility check (SCREEN_READ_AGENTS + "agy" + "devin")
    if !is_screen_read_agent(agent) && !matches!(agent, "agy" | "devin") {
        return Ok(KnownPromptResult::default());
    }

    // 3. Pi `pi-ask` extension bind (answered via extension, never keys)
    let pi_transcript = if agent == "pi" {
        host.pi_transcript_path(pane_id).ok().flatten()
    } else {
        None
    };
    if let Some(ref path) = pi_transcript {
        if let Some(card) = host.pi_ask_bind(pane_id, path)? {
            return Ok(KnownPromptResult {
                parsed: Some(card),
                ..KnownPromptResult::default()
            });
        }
    }

    // 4. Read live detection screen & optional ANSI verification for tabbed forms
    let mut screen = host.live_screen(pane_id)?;
    let questionnaire = agent == "pi" && is_pi_questionnaire_screen(&screen);
    let pi_tabs = agent == "pi" && has_pi_tabs_bar(&screen, questionnaire);
    let claude_tabs = agent == "claude" && has_claude_tabs_bar(&screen);
    let omp_tabs = agent == "omp" && has_omp_tabs_hint(&screen);
    let mut input_unverified = false;

    if pi_tabs || claude_tabs || omp_tabs {
        let before = screen.clone();
        let scroll_before = host.scroll_info(pane_id).ok().flatten();
        let colors = host
            .read_visible_ansi(pane_id, SUGGESTION_READ_MS)
            .ok()
            .flatten();
        let scroll_after = host.scroll_info(pane_id).ok().flatten();
        screen = host.live_screen(pane_id)?;
        let mut matched_ansi = false;
        if let Some(ref ansi) = colors {
            if viewport_shows_live(scroll_before, scroll_after, ansi, &before, &screen, None)
                && plain_screen(ansi) == plain_screen(&screen)
            {
                screen = ansi.clone();
                matched_ansi = true;
            }
        }
        if !matched_ansi && pi_tabs {
            input_unverified = true;
        }
    }

    // 5. Pi questionnaire native binding
    let mut pi_native: Option<ParsedPrompt> = None;
    let mut pi_questionnaire_source: Option<ovis_dialogs_pi::pi_questionnaire::PiQuestionnaire> =
        None;
    if agent == "pi" {
        if let Some(ref path) = pi_transcript {
            if let Ok(calls_opt) = host.pi_pending_questionnaires(path) {
                match calls_opt {
                    None if questionnaire => {
                        return Ok(KnownPromptResult {
                            screen: Some(screen),
                            suppress_fallback: true,
                            ..KnownPromptResult::default()
                        });
                    }
                    Some(calls) => {
                        let mut matches = Vec::new();
                        for call in &calls {
                            let key = format!("{path}\0{}", call.id);
                            if let Some(src) = pi_questionnaire_of(&key, &call.args) {
                                if let Some(parsed) = parse_pi_questionnaire(&screen, Some(&src)) {
                                    matches.push((parsed, src));
                                }
                            }
                        }
                        if matches.len() == 1 {
                            let (p, s) = matches.remove(0);
                            pi_native = Some(p);
                            pi_questionnaire_source = Some(s);
                        } else if !calls.is_empty() {
                            return Ok(KnownPromptResult {
                                screen: Some(screen),
                                suppress_fallback: true,
                                ..KnownPromptResult::default()
                            });
                        }
                    }
                    None => {}
                }
            }
        }
    }

    if pi_tabs && !questionnaire && pi_native.is_none() {
        screen = strip_ansi(&screen);
    }

    // 6. Parse screen with 9-engine registry
    let held = if agent == "claude" {
        tracker.held_candidate(pane_id, now_ms)
    } else {
        None
    };
    let working = pane.agent_status.as_str() == "working";
    let hub_held = host.hub_has_held(pane_id);

    let parse_drawn = |drawn: &str,
                       pi_q: Option<&ovis_dialogs_pi::pi_questionnaire::PiQuestionnaire>|
     -> Option<ParsedPrompt> {
        if let Some(src) = pi_q {
            return parse_pi_questionnaire(drawn, Some(src));
        }
        let mut parsed = parse_prompt_full(agent, drawn, held.as_deref(), working);
        if parsed.is_none() && agent == "omp" && options.settle == SettleMode::OmpFormDraft {
            parsed = omp_form_textarea_focus(drawn);
        }
        if let Some(ref p) = parsed {
            if held_only(p) && !hub_held {
                return None;
            }
        }
        parsed
    };

    let mut prompt = pi_native.or_else(|| parse_drawn(&screen, pi_questionnaire_source.as_ref()));
    if matches!(agent, "agy" | "devin") {
        let prefix = format!("{agent}-");
        if let Some(ref p) = prompt {
            if !p.responder.starts_with(&prefix) {
                prompt = None;
            }
        }
    }

    // 7. OMP markdown & session binding + foreground ownership guard
    let mut omp_rebind_data: Option<(Vec<OmpAskCall>, String)> = None;
    if let Some(p) = prompt.take() {
        if agent == "omp" {
            let cwd = pane.cwd.as_deref().unwrap_or("");
            let lookups = omp_lookups_override.unwrap_or(&mut tracker.omp_lookups);
            let (bound, unv, open, path) =
                with_omp_markdown(host, pane_id, cwd, p, options.markdown, lookups);
            let Some(bound) = bound else {
                return Ok(KnownPromptResult {
                    screen: Some(screen),
                    suppress_fallback: true,
                    input_unverified: true,
                    ..KnownPromptResult::default()
                });
            };
            prompt = Some(bound);
            if unv {
                input_unverified = true;
            }
            omp_rebind_data = Some((open, path));
        } else {
            prompt = Some(p);
        }
    }

    if agent == "omp"
        && (prompt.is_some() || pane.agent_status.as_str() == "blocked")
        && !omp_owns_input_from_info(
            host.process_info(pane_id).ok().flatten().as_ref(),
            host.is_windows(),
        )
    {
        return Ok(KnownPromptResult {
            screen: Some(screen),
            suppress_fallback: true,
            input_unverified: true,
            ..KnownPromptResult::default()
        });
    }

    // 8. Recently answered folder trust settling (`agy-trust`)
    if let Some(ref p) = prompt {
        if tracker.check_trust_settling(pane_id, &p.prompt.id, now_ms) {
            return Ok(KnownPromptResult {
                screen: Some(screen),
                suppress_fallback: true,
                ..KnownPromptResult::default()
            });
        }
    }

    // 9. Antigravity & Devin idle-shell guard + record binding
    if matches!(agent, "agy" | "devin")
        && prompt.is_some()
        && idle_shell_holds_input_from_info(host.process_info(pane_id).ok().flatten().as_ref())
    {
        return Ok(KnownPromptResult {
            screen: Some(screen),
            suppress_fallback: true,
            ..KnownPromptResult::default()
        });
    }

    let mut agy_record_req: Option<RecordRequest> = None;
    if agent == "agy" {
        if let Some(ref p) = prompt {
            if p.responder == "agy-approval" {
                agy_record_req = host.record_request(pane_id, agent).ok().flatten();
                if let Some(shape) = record_for(agent) {
                    prompt = Some(with_record(p, agy_record_req.as_ref(), &screen, &shape));
                }
            }
        }
    }

    // 10. Codex served-ask binding
    let mut codex_served_bound = false;
    if agent == "codex" {
        if let Some(p) = prompt.take() {
            if p.responder == "codex-question" {
                codex_served_bound = true;
                prompt = Some(host.codex_served_ask(pane_id, p));
            } else {
                prompt = Some(p);
            }
        }
    }

    // 11. Pi foreground ownership & `pi-ask` key-refusal guards
    if agent == "pi" {
        if let Some(ref p) = prompt {
            if p.responder.starts_with("pi-")
                && !pi_owns_input_from_info(
                    host.process_info(pane_id).ok().flatten().as_ref(),
                    host.is_windows(),
                )
            {
                return Ok(KnownPromptResult {
                    screen: Some(screen),
                    suppress_fallback: true,
                    ..KnownPromptResult::default()
                });
            }
        }
    }

    // 12. Claude held-message grey placeholder check
    if let Some(ref p) = prompt {
        if p.responder == "claude-held" {
            let viewport = host
                .read_visible_ansi(pane_id, SUGGESTION_READ_MS)
                .ok()
                .flatten();
            if claude_held_is_grey_parsed(p, viewport.as_deref()) {
                return Ok(KnownPromptResult {
                    screen: Some(screen),
                    ..KnownPromptResult::default()
                });
            }
        }
    }

    // 13. Pi never gets a generic fallback card (pruned OmO check) and respects pi-ask key refusal
    if agent == "pi"
        && (prompt.is_none()
            || prompt
                .as_ref()
                .is_some_and(|p| p.responder.starts_with("fallback")))
    {
        return Ok(KnownPromptResult {
            screen: Some(screen),
            suppress_fallback: true,
            ..KnownPromptResult::default()
        });
    }

    if agent == "pi"
        && prompt
            .as_ref()
            .is_none_or(|p| crate::waiting::approval_dialog_of(p).is_none())
        && host.pi_ask_refuses_keys(pane_id).unwrap_or(false)
    {
        return Ok(KnownPromptResult {
            screen: Some(screen),
            suppress_fallback: true,
            ..KnownPromptResult::default()
        });
    }

    // 14. Optional settling re-read (for key verification in Crate 4)
    let count = if agent == "codex" && prompt.is_none() {
        queued_question_count(&screen)
    } else {
        0
    };
    let mut settled: Option<ParsedPrompt> = None;
    if options.settle != SettleMode::None
        && (prompt.is_some() || options.settle == SettleMode::Editor)
    {
        let styled = screen.contains("\x1b[");
        let drawn = if styled {
            host.read_visible_ansi(pane_id, SUGGESTION_READ_MS)
                .ok()
                .flatten()
        } else {
            host.live_screen(pane_id).ok()
        };
        if options.settle == SettleMode::Editor {
            if styled {
                if let Some(ref d) = drawn {
                    if let Ok(live) = host.live_screen(pane_id) {
                        if plain_screen(d) != plain_screen(&live) {
                            return Ok(KnownPromptResult {
                                input_unverified: true,
                                ..KnownPromptResult::default()
                            });
                        }
                    }
                }
            }
            let reparsed = drawn
                .as_deref()
                .and_then(|d| parse_drawn(d, pi_questionnaire_source.as_ref()));
            return Ok(KnownPromptResult {
                parsed: reparsed,
                screen: drawn,
                input_unverified,
                ..KnownPromptResult::default()
            });
        }
        if let Some(ref p) = prompt {
            let again = drawn
                .as_deref()
                .and_then(|d| parse_drawn(d, pi_questionnaire_source.as_ref()));
            let rebound = again.and_then(|card| {
                if let Some((ref open, ref path)) = omp_rebind_data {
                    rebind_omp_card(&card, open, path)
                } else if agent == "agy" && card.responder == "agy-approval" {
                    if let Some(shape) = record_for(agent) {
                        Some(with_record(
                            &card,
                            agy_record_req.as_ref(),
                            drawn.as_deref().unwrap_or(&screen),
                            &shape,
                        ))
                    } else {
                        Some(card)
                    }
                } else if codex_served_bound {
                    Some(host.codex_served_ask(pane_id, card))
                } else {
                    Some(card)
                }
            });
            let active_step = |card: &ParsedPrompt| {
                card.prompt
                    .steps
                    .as_ref()
                    .and_then(|steps| steps.iter().position(|s| s.current))
            };
            match rebound {
                Some(now_card)
                    if now_card.prompt.id == p.prompt.id
                        && active_step(&now_card) == active_step(p) =>
                {
                    settled = Some(now_card);
                }
                _ => {
                    input_unverified = true;
                }
            }
        }
    }

    if count == 0 || pane.cwd.as_deref().unwrap_or("").is_empty() {
        return Ok(KnownPromptResult {
            parsed: prompt,
            screen: Some(screen),
            input_unverified,
            settled,
            ..KnownPromptResult::default()
        });
    }

    // 15. Codex collapsed question queue
    let cwd = pane.cwd.as_deref().unwrap_or("");
    let rollout_stale = tracker
        .queue_rollouts
        .get(pane_id)
        .is_none_or(|r| now_ms.saturating_sub(r.at) > QUEUE_ROLLOUT_MS);
    let queued = host
        .codex_queued_questions(pane_id, cwd, options.codex_home.as_deref())
        .ok()
        .flatten();
    if rollout_stale {
        let path = queued.as_ref().map(|(p, _)| p.clone());
        tracker.queue_rollouts.shift_remove(pane_id);
        tracker
            .queue_rollouts
            .insert(pane_id.to_owned(), QueueRollout { path, at: now_ms });
        while tracker.queue_rollouts.len() > SMALL_LRU_MAX {
            tracker.queue_rollouts.shift_remove_index(0);
        }
    }
    let queued_parsed = if let Some((rollout_path, unanswered)) = queued {
        let front_matches = tracker
            .queue_fronts
            .get(pane_id)
            .is_some_and(|f| f.rollout == rollout_path);
        if !front_matches {
            tracker.queue_fronts.shift_remove(pane_id);
        }
        let front = tracker.queue_fronts.get(pane_id).map(|f| &f.front);
        codex_queued_prompt(&screen, &unanswered, front).map(codex_queued_to_parsed)
    } else {
        None
    };

    Ok(KnownPromptResult {
        parsed: queued_parsed,
        screen: Some(screen),
        input_unverified,
        settled,
        ..KnownPromptResult::default()
    })
}

/// Produces a generic fallback card for a blocked pane when no dedicated reader recognized the
/// screen (`fallbackCard` in Ovis `server/prompt.ts`, lines 925–955, 9-engine pruned).
pub fn fallback_card<H: PromptDetectHost>(
    host: &mut H,
    tracker: &mut PromptTracker,
    pane_id: &str,
    agent: &str,
    status: &str,
    known: &KnownPromptResult,
    now_ms: u64,
) -> Result<Option<FallbackResult>, PromptDetectError> {
    if known.parsed.is_some() || status != "blocked" {
        tracker.agy_ask_seen.shift_remove(pane_id);
    }
    let settling = tracker.is_form_settling(pane_id, now_ms);
    if known.parsed.is_some()
        || known.suppress_fallback
        || agent.is_empty()
        || !is_allowed_agent_or_unlabelled(agent)
        || settling
    {
        return Ok(None);
    }
    if status != "blocked" && is_screen_read_agent(agent) {
        return Ok(None);
    }
    let screen = match known.screen.as_ref() {
        Some(s) => s.clone(),
        None => host.live_screen(pane_id)?,
    };
    if status != "blocked" && !agent_picker_waits(agent, &screen) {
        return Ok(None);
    }
    if (agent == "codex" && codex_questions_collapsed(&screen))
        || default_registry().waits(agent, &screen)
        || (agent == "omp" && omp_form_on_screen(&screen))
        || (agent == "claude" && claude_input_box_ends_screen(&screen))
        || (agent == "agy" && tracker.agy_awaits_draw(pane_id, &screen, now_ms))
    {
        return Ok(Some(FallbackResult {
            parsed: None,
            screen,
        }));
    }
    if matches!(agent, "agy" | "devin")
        && idle_shell_holds_input_from_info(host.process_info(pane_id).ok().flatten().as_ref())
    {
        return Ok(Some(FallbackResult {
            parsed: None,
            screen,
        }));
    }
    let mut fallback = parse_fallback_parsed_prompt(agent, &screen);
    if let Some(shape) = record_for(agent) {
        let req = host.record_request(pane_id, agent).ok().flatten();
        fallback = with_record(&fallback, req.as_ref(), &screen, &shape);
    }
    Ok(Some(FallbackResult {
        parsed: Some(fallback),
        screen,
    }))
}

/// Performs a full prompt read for `pane_id`, including snapshot reconciliation, pane pruning,
/// Claude read-ordering checks, fallback card evaluation, and per-asking ID stamping
/// (`readPrompt` in Ovis `server/prompt.ts`, lines 841–897).
#[allow(clippy::too_many_arguments)]
pub fn read_prompt<H: PromptDetectHost>(
    host: &mut H,
    tracker: &mut PromptTracker,
    opencode_state: &mut OpenCodePromptState,
    pane_id: &str,
    options: &ReadKnownOptions,
    now_ms: u64,
) -> Result<ReadPromptResult, PromptDetectError> {
    let before = opencode_state.checkpoint();
    let snapshot = host.snapshot()?;
    let live_ids: Vec<&str> = snapshot.panes.iter().map(|p| p.pane_id.as_str()).collect();
    tracker.prune_panes(&live_ids);
    opencode_state.reconcile(&snapshot.panes, &before, now_ms as i64);

    let pane = snapshot
        .panes
        .iter()
        .find(|p| p.pane_id == pane_id)
        .cloned()
        .ok_or_else(|| PromptDetectError::PaneNotFound(pane_id.to_owned()))?;

    let agent = labelled_agent(pane.agent.as_deref())
        .unwrap_or("")
        .to_owned();
    let status = wait_status(
        &agent,
        pane.agent_status.as_str(),
        host.terminal_title(pane_id),
    )
    .to_owned();
    let turns = tracker.answer_turn(pane_id);
    let claude_read = if agent == "claude" {
        tracker.next_claude_read()
    } else {
        0
    };
    let occurrence = if claude_read == 0 {
        None
    } else {
        tracker.askings.get(pane_id).map(|a| a.n)
    };

    let known = read_known_prompt(
        host,
        tracker,
        opencode_state,
        None,
        pane_id,
        &pane,
        &agent,
        options,
        now_ms,
    )?;

    if known.stale {
        return Ok(ReadPromptResult {
            agent,
            status,
            stamped: None,
            pane,
            snapshot,
            screen: None,
            stale: true,
            input_unverified: false,
            fallback_logged: false,
        });
    }

    let fb = fallback_card(host, tracker, pane_id, &agent, &status, &known, now_ms)?;

    if claude_read != 0 {
        let shown_raw_id = match &fb {
            None => known.parsed.as_ref().map(|p| p.prompt.id.as_str()),
            Some(f) => f.parsed.as_ref().map(|p| p.prompt.id.as_str()),
        };
        if tracker.check_and_publish_claude_read(
            pane_id,
            claude_read,
            occurrence,
            turns,
            shown_raw_id,
            host.is_aborted(),
        ) {
            return Ok(ReadPromptResult {
                agent,
                status,
                stamped: None,
                pane,
                snapshot,
                screen: None,
                stale: true,
                input_unverified: false,
                fallback_logged: false,
            });
        }
    }

    match fb {
        None => {
            tracker.clear_fallback_logged(pane_id);
            let stamped = tracker.asked(pane_id, known.parsed, known.opencode_form, turns);
            Ok(ReadPromptResult {
                agent,
                status,
                stamped,
                pane,
                snapshot,
                screen: known.screen,
                stale: false,
                input_unverified: known.input_unverified,
                fallback_logged: false,
            })
        }
        Some(FallbackResult {
            parsed: None,
            screen,
        }) => {
            tracker.clear_fallback_logged(pane_id);
            let _ = tracker.asked(pane_id, None, None, turns);
            Ok(ReadPromptResult {
                agent,
                status,
                stamped: None,
                pane,
                snapshot,
                screen: Some(screen),
                stale: false,
                input_unverified: false,
                fallback_logged: false,
            })
        }
        Some(FallbackResult {
            parsed: Some(fb_parsed),
            screen,
        }) => {
            let stamped = tracker.asked(pane_id, Some(fb_parsed), None, turns);
            let fallback_logged = tracker.record_fallback_logged(pane_id);
            Ok(ReadPromptResult {
                agent,
                status,
                stamped,
                pane,
                snapshot,
                screen: Some(screen),
                stale: false,
                input_unverified: known.input_unverified,
                fallback_logged,
            })
        }
    }
}

/// Returns the current actionable prompt on `pane_id`, or `None` if stale, unverified, empty, or
/// hub-held-only (`currentPrompt` in Ovis `server/prompt.ts`).
pub fn current_prompt<H: PromptDetectHost>(
    host: &mut H,
    tracker: &mut PromptTracker,
    opencode_state: &mut OpenCodePromptState,
    pane_id: &str,
    options: &ReadKnownOptions,
    now_ms: u64,
) -> Result<Option<CurrentPromptResult>, PromptDetectError> {
    let read = read_prompt(host, tracker, opencode_state, pane_id, options, now_ms)?;
    if read.stale || read.input_unverified {
        return Ok(None);
    }
    let Some(stamped) = read.stamped else {
        return Ok(None);
    };
    if held_only(&stamped.parsed) {
        return Ok(None);
    }
    Ok(Some(CurrentPromptResult {
        stamped,
        screen: read.screen,
    }))
}

/// Computes the watch fingerprint for a pane's currently shown prompt (`shownPromptText` in
/// Ovis `server/prompt.ts`, lines 1804–1816).
///
/// Returns `Ok(None)` when the watch read is inconclusive (`pi` pane or stale read),
/// `Ok(Some(None))` when no prompt is shown, and `Ok(Some(Some(fingerprint)))` when a prompt is shown.
#[allow(clippy::too_many_arguments)]
pub fn shown_prompt_text<H: PromptDetectHost>(
    host: &mut H,
    tracker: &mut PromptTracker,
    watch_opencode_state: &mut OpenCodePromptState,
    answers_opencode_state: &OpenCodePromptState,
    watch_omp_lookups: &mut OmpLookups,
    pane: &HerdrPane,
    codex_home: Option<String>,
    now_ms: u64,
) -> Result<Option<Option<String>>, PromptDetectError> {
    let agent = labelled_agent(pane.agent.as_deref()).unwrap_or("");
    if agent == "pi" {
        return Ok(None);
    }
    let opts = ReadKnownOptions {
        codex_home,
        markdown: false,
        settle: SettleMode::None,
    };
    let known = read_known_prompt(
        host,
        tracker,
        watch_opencode_state,
        Some(watch_omp_lookups),
        &pane.pane_id,
        pane,
        agent,
        &opts,
        now_ms,
    )?;
    if known.stale {
        return Ok(None);
    }
    let status = wait_status(
        agent,
        pane.agent_status.as_str(),
        host.terminal_title(&pane.pane_id),
    );
    let shown_id = if let Some(ref p) = known.parsed {
        Some(p.prompt.id.clone())
    } else {
        fallback_card(host, tracker, &pane.pane_id, agent, status, &known, now_ms)?
            .and_then(|fb| fb.parsed)
            .map(|p| p.prompt.id)
    };
    let Some(shown) = shown_id else {
        return Ok(Some(None));
    };
    if agent == "opencode" {
        if let Some(draft) = answers_opencode_state
            .entries
            .get(&pane.pane_id)
            .and_then(|e| e.draft.as_ref())
        {
            if let Ok(draft_json) = serde_json::to_string(draft) {
                return Ok(Some(Some(format!("{shown}\0{draft_json}"))));
            }
        }
    }
    Ok(Some(Some(shown)))
}

/// Determines whether the agent on `pane` is currently waiting on its user (`waitingCard` in
/// Ovis `server/prompt.ts`, lines 1845–1878).
#[allow(clippy::too_many_arguments)]
pub fn waiting_card<H: PromptDetectHost>(
    host: &mut H,
    tracker: &mut PromptTracker,
    watch_opencode_state: &mut OpenCodePromptState,
    watch_omp_lookups: &mut OmpLookups,
    pane: &HerdrPane,
    codex_home: Option<String>,
    now_ms: u64,
) -> WaitingCardOutcome {
    let Some(agent) = pane.agent.as_deref().filter(|a| !a.is_empty()) else {
        return WaitingCardOutcome::Unknown;
    };
    if agent == "pi" {
        return WaitingCardOutcome::Unknown;
    }
    let turns = tracker.answer_turn(&pane.pane_id);
    let before = tracker.snapshot_asking(&pane.pane_id);
    let opts = ReadKnownOptions {
        codex_home,
        markdown: false,
        settle: SettleMode::None,
    };
    let Ok(known) = read_known_prompt(
        host,
        tracker,
        watch_opencode_state,
        Some(watch_omp_lookups),
        &pane.pane_id,
        pane,
        agent,
        &opts,
        now_ms,
    ) else {
        return WaitingCardOutcome::Unknown;
    };
    if known.stale || known.input_unverified {
        return WaitingCardOutcome::Unknown;
    }
    let Some(parsed) = known.parsed else {
        tracker.clear_answered_if_settled(&pane.pane_id, turns);
        return WaitingCardOutcome::None;
    };
    if known
        .opencode_form
        .as_ref()
        .is_some_and(|form| !form.available)
    {
        return WaitingCardOutcome::Unknown;
    }
    let Some(kind) = waiting_kind_of(&parsed) else {
        tracker.clear_answered_if_settled(&pane.pane_id, turns);
        return WaitingCardOutcome::None;
    };
    let id = parsed.prompt.id.clone();
    let Some(asking) = tracker.waiting_asking_id(
        &pane.pane_id,
        &parsed,
        known.opencode_form.as_ref(),
        turns,
        before.as_ref(),
        now_ms,
    ) else {
        return WaitingCardOutcome::Unknown;
    };
    WaitingCardOutcome::Waiting(WaitingCardInfo {
        kind,
        id,
        asking: Some(asking),
    })
}

/// Converts a [`ParsedPrompt`] into its public [`InteractivePrompt`] view.
#[must_use]
pub fn to_public_prompt(parsed: &ParsedPrompt) -> InteractivePrompt {
    public_prompt(parsed)
}

/// Helper to build a [`PromptInternal`] with defaults for custom test/adapter cards.
#[must_use]
pub fn default_parsed_meta(responder: impl Into<String>) -> PromptInternal {
    PromptInternal {
        responder: responder.into(),
        ..PromptInternal::default()
    }
}
