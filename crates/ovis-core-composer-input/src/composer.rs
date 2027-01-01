//! Composer submission, framing, input-box safety checks, and agent-specific dispatch
//! (`server/core/composer.ts`).
//!
//! Strictly scoped to the 12 retained engines (`agy`, `claude`, `codex`, `copilot`, `devin`,
//! `grok`, `kimi`, `muse`, `omp`, `opencode`, `pi`, `zcode`) + `gemini` exception.
//! All I/O, clock, and Herdr RPC operations are injectable via [`ComposerHost`].

use std::collections::HashMap;
use std::sync::OnceLock;

use js_blank::{is_js_blank, is_js_whitespace, js_trim, js_trim_end};
use ovis_conv_aux::command_data_send::{CommandDataRoute, command_data_route};
use ovis_dialogs_core::claude::CLAUDE_REWIND_OPEN_MESSAGE;
use ovis_dialogs_core::codex::{CODEX_OWN_SCREEN_MESSAGE, codex_own_screen_open};
use ovis_dialogs_core::fallback::without_echoed_devin_draft;
use ovis_dialogs_registry_records::registry::{
    agent_picker_waits, is_screen_read_agent, waits as registry_waits,
};
use ovis_grok_omp_acp_readers::core::grok_queue::{
    GROK_SEND_UNCONFIRMED_MESSAGE, GrokBeforeSend, GrokPaneSight, GrokSendNowIo, grok_echo,
    grok_queue, send_grok_queued_now,
};
use ovis_grok_omp_acp_readers::error::ReaderError;
use ovis_herdr_client::{HerdrError, PaneProcessInfo, PaneScrollInfo, strip_vt_control_characters};
use ovis_outcome::CommandSend;
use ovis_pane_state::mirror_input::{PASTE_END, PASTE_START, mirror_input};
use ovis_pane_state::types::{AgentSessionInfo, AgentStatus};
use ovis_pi_omp_stores::omp::{is_omp_process, omp_loads_integration};
use ovis_prompt_detect::{
    CLAUDE_CLEAR_INPUT_KEYS, ScrollOffset, claude_box_rows, claude_clearable_draft,
    claude_input_box_content, claude_input_draft, claude_input_empty, claude_restored_draft,
    claude_rewind_open, claude_send_anyway_box, codex_questions_collapsed, folded_placeholder,
    history_end_shows_live, parse_interactive_prompt, viewport_shows_live,
};
use pending_input::PendingIdentity;
use regex::Regex;
use serde::{Deserialize, Serialize};

use crate::error::{
    CLAUDE_INPUT_DRAFT_MESSAGE, ClaudeDialogRefusal, ComposerError, InputDraftError,
    refused_first_write,
};
use crate::input_row::{
    draws_colour, is_powerline_working_rule, reads_typed_draft, screen_from_ansi, typed_draft,
};
use crate::text_rules::{
    AGENT_INPUT_DRAFT_MESSAGE, AGENT_PICKER_MESSAGE, CLAUDE_FOLDED_DRAFT_MESSAGE,
    FALLBACK_ENTER_WITHHELD_MESSAGE, NO_AGENT_MESSAGE, has_message_control_chars,
    masked_prompt_at_any_width, normalize_line_breaks, utf16_len, without_trailing_breaks,
};

/// Maximum characters (UTF-16 code units) for a chat submission (`MAX_CHAT_SUBMIT_CHARS`).
pub const MAX_CHAT_SUBMIT_CHARS: usize = 20_000;

/// Maximum characters (UTF-16 code units) for a typed terminal line (`MAX_TYPED_SUBMIT_CHARS`).
pub const MAX_TYPED_SUBMIT_CHARS: usize = 32_768;

/// Longest single line typed raw from the terminal input line before promoting to `agent.prompt`
/// (`TYPED_LINE_MAX`).
pub const TYPED_LINE_MAX: usize = 200;

/// How long after process start an unreported omp is waited for (`OMP_STARTUP_MS`).
pub const OMP_STARTUP_MS: u64 = 30_000;

/// Poll interval while waiting for omp session report (`OMP_REPORT_POLL_MS`).
pub const OMP_REPORT_POLL_MS: u64 = 250;

/// Poll interval while waiting for a Claude dialog to close (`CLAUDE_DIALOG_POLL_MS`).
pub const CLAUDE_DIALOG_POLL_MS: u64 = 2_000;

/// Maximum wait time for a Claude dialog to close (`CLAUDE_DIALOG_WAIT_MS`).
pub const CLAUDE_DIALOG_WAIT_MS: u64 = 10 * 60_000;

/// Gap between the two Esc presses when clearing a restored Claude draft (`RESTORED_CLEAR_GAP_MS`).
pub const RESTORED_CLEAR_GAP_MS: u64 = 200;

/// Settle delay after the two Esc presses (`RESTORED_CLEAR_SETTLE_MS`).
pub const RESTORED_CLEAR_SETTLE_MS: u64 = 300;

/// Minimum remaining deadline budget required before attempting restored draft clear
/// (`RESTORED_CLEAR_RESERVE_MS`).
pub const RESTORED_CLEAR_RESERVE_MS: u64 = 2_000;

const AGENT_BOX_READS: usize = 3;

/// Pane view needed by composer operations (aligns with `HerdrPane` in `shared/protocol.ts`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ComposerPane {
    pub pane_id: String,
    #[serde(default)]
    pub workspace_id: String,
    #[serde(default)]
    pub tab_id: String,
    #[serde(default)]
    pub terminal_id: String,
    #[serde(default)]
    pub focused: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cwd: Option<String>,
    #[serde(default)]
    pub agent: Option<String>,
    #[serde(default = "default_agent_status")]
    pub agent_status: AgentStatus,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agent_session: Option<AgentSessionInfo>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub scroll: Option<PaneScrollInfo>,
}

fn default_agent_status() -> AgentStatus {
    AgentStatus::Unknown
}

impl ComposerPane {
    /// Creates a minimal [`ComposerPane`] with `pane_id` and `terminal_id`.
    #[must_use]
    pub fn new(pane_id: impl Into<String>, terminal_id: impl Into<String>) -> Self {
        Self {
            pane_id: pane_id.into(),
            workspace_id: String::new(),
            tab_id: String::new(),
            terminal_id: terminal_id.into(),
            focused: false,
            cwd: None,
            agent: None,
            agent_status: AgentStatus::Unknown,
            agent_session: None,
            scroll: None,
        }
    }
}

/// Process roots returned for a pane (`paneProcessRoots`).
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct ProcessRoots {
    pub processes: Option<PaneProcessInfo>,
    pub has_agent_process: bool,
    pub resolved_agent_override: Option<String>,
}

/// Source selector for `pane.read`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PaneReadSource {
    Detection,
    Visible,
    Recent,
}

/// Output format selector for `pane.read`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PaneReadFormat {
    Text,
    Ansi,
}

/// Result of a native command-as-data send (`sendCommandAsData`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CommandDataOutcome {
    pub at: u64,
    pub ran: bool,
}

/// Result of a Codex text-as-data send (`sendCodexTextAsData`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CodexDataOutcome {
    pub started: bool,
    pub at: u64,
    pub turn_token: u64,
}

/// Result of OpenCode skill-attach typing (`typeWithSkills`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OpenCodeSkillTypeOutcome {
    pub attached: Vec<String>,
    pub missed: Vec<String>,
    pub prompt_pieces: Vec<String>,
}

/// Injectable I/O, clock, and runtime boundary for all composer operations.
pub trait ComposerHost {
    /// Current wall-clock timestamp in milliseconds.
    fn now_ms(&self) -> u64;

    /// Sleeps for `ms` milliseconds.
    fn sleep_ms(&mut self, ms: u64);

    /// Calls `pane.get`.
    ///
    /// # Errors
    /// Returns [`HerdrError`] when the RPC fails or the pane is not found.
    fn pane_get(&mut self, pane_id: &str) -> Result<ComposerPane, HerdrError>;

    /// Calls `pane.read`.
    ///
    /// # Errors
    /// Returns [`HerdrError`] when the RPC fails.
    fn pane_read(&mut self, pane_id: &str, source: PaneReadSource, format: PaneReadFormat, lines: Option<usize>) -> Result<String, HerdrError>;
    fn check_draft_text(&mut self, pane_id: &str, agent: Option<&str>, identity: Option<&PendingIdentity>, expected_box: Option<&str>) -> Result<(), ComposerError> {
        let _ = (pane_id, agent, identity, expected_box);
        Ok(())
    }
    fn pane_scroll_info(&mut self, pane_id: &str) -> Result<Option<PaneScrollInfo>, HerdrError> { let _ = pane_id; Ok(None) }
    fn pane_process_info(&mut self, pane_id: &str) -> Result<Option<PaneProcessInfo>, HerdrError> { let _ = pane_id; Ok(None) }

    /// Calls `pane.send_keys` with a pre-write authorization guard.
    ///
    /// # Errors
    /// Returns [`HerdrError`] when the RPC fails or is cancelled by `guard`.
    fn pane_send_keys(
        &mut self,
        pane_id: &str,
        keys: &[String],
        guard: &mut dyn FnMut() -> bool,
    ) -> Result<(), HerdrError>;

    /// Calls `pane.send_text` with a pre-write authorization guard.
    ///
    /// # Errors
    /// Returns [`HerdrError`] when the RPC fails or is cancelled by `guard`.
    fn pane_send_text(
        &mut self,
        pane_id: &str,
        text: &str,
        guard: &mut dyn FnMut() -> bool,
    ) -> Result<(), HerdrError>;

    /// Calls `agent.prompt` with a pre-write authorization guard.
    ///
    /// # Errors
    /// Returns [`HerdrError`] when the RPC fails or is cancelled by `guard`.
    fn agent_prompt(
        &mut self,
        pane_id: &str,
        text: &str,
        guard: &mut dyn FnMut() -> bool,
    ) -> Result<(), HerdrError>;

    /// Whether terminal attach is active (if `false`, fallback `mirrorInput` checks `pane_agent_of`).
    fn terminal_attach(&mut self) -> bool {
        true
    }

    /// Looks up the pane's agent name for `mirrorInput` when not attached.
    fn pane_agent_of(&mut self, pane_id: &str) -> Option<String> {
        self.pane_get(pane_id).ok().and_then(|p| p.agent)
    }

    /// Resolves the effective agent for `pane` (optionally refined by `roots`).
    fn resolve_agent(&self, pane: &ComposerPane, roots: Option<&ProcessRoots>) -> Option<String> {
        if let Some(r) = roots {
            if let Some(ref ov) = r.resolved_agent_override {
                return Some(ov.clone());
            }
            if !r.has_agent_process {
                return None;
            }
        }
        pane.agent
            .clone()
            .or_else(|| pane.agent_session.as_ref().map(|s| s.agent.clone()))
    }

    /// Fetches process roots for `pane_id` filtered for `kind`.
    fn pane_process_roots(&mut self, pane_id: &str, kind: &str) -> Option<ProcessRoots> {
        let _ = (pane_id, kind);
        None
    }

    /// Returns environment variables (`KEY=VALUE`) for `pid`.
    fn process_environ(&self, pid: u64) -> Option<Vec<String>> {
        let _ = pid;
        None
    }

    /// Returns process start timestamp in epoch ms for `pid`.
    fn process_started_at(&self, pid: u64) -> Option<u64> {
        let _ = pid;
        None
    }

    /// Returns the user's home directory path (used by omp integration check).
    fn user_home(&self) -> String {
        String::new()
    }

    /// Returns a human-readable waiting dialog description from Claude's PID record, if any.
    fn claude_foreground_waiting(&mut self, pane_id: &str) -> Option<String> {
        let _ = pane_id;
        None
    }

    /// Checks whether Claude's folded paste box matches the last sent chat message.
    fn claude_restored_paste(&mut self, pane_id: &str, box_content: &str, sent: &str) -> bool {
        let _ = (pane_id, box_content, sent);
        false
    }

    /// Returns the last chat message submitted to `pane_id`.
    fn last_chat_submitted(&self, pane_id: &str) -> Option<String> {
        let _ = pane_id;
        None
    }

    /// Returns any held prompt candidate for `pane_id`.
    fn held_candidate(&self, pane_id: &str) -> Option<String> {
        let _ = pane_id;
        None
    }

    /// Returns the terminal column count for an attached pane, if known.
    fn attachment_cols(&self, pane_id: &str) -> Option<usize> {
        let _ = pane_id;
        None
    }

    /// Prepares a command-send tracking record if `text` is a tracked slash command.
    fn prepare_command_send(
        &mut self,
        pane: &ComposerPane,
        text: &str,
        before_screen: Option<&str>,
    ) -> Option<CommandSend> {
        let _ = (pane, text, before_screen);
        None
    }

    /// Binds a prepared command send to the pane's current process snapshot.
    fn bind_command_process(
        &mut self,
        pane_id: &str,
        command: Option<&CommandSend>,
        seen: Option<&PaneProcessInfo>,
        pane: Option<&ComposerPane>,
    ) {
        let _ = (pane_id, command, seen, pane);
    }

    /// Records that a message was submitted to `pane_id`.
    fn note_submitted(
        &mut self,
        pane_id: &str,
        text: &str,
        command: Option<CommandSend>,
        sent_at: u64,
    ) {
        let _ = (pane_id, text, command, sent_at);
    }

    /// Records native command evidence after a data-route command ran.
    fn note_command_evidence(&mut self, pane_id: &str, command_id: &str, at: u64) {
        let _ = (pane_id, command_id, at);
    }

    /// Attempts to send a tracked command via native data route.
    fn send_command_as_data(
        &mut self,
        pane: &ComposerPane,
        route: &CommandDataRoute,
        guard: &mut dyn FnMut() -> bool,
        opencode_state_dir: Option<&str>,
    ) -> Option<CommandDataOutcome> {
        let _ = (pane, route, guard, opencode_state_dir);
        None
    }

    /// Attempts to send plain text to Codex as a native server turn.
    fn send_codex_text_as_data(
        &mut self,
        pane: &ComposerPane,
        text: &str,
        guard: &mut dyn FnMut() -> bool,
    ) -> Option<CodexDataOutcome> {
        let _ = (pane, text, guard);
        None
    }

    /// Determines OpenCode `@skill` attachments that need key-by-key typing.
    fn open_code_skills_to_type(
        &mut self,
        pane: &ComposerPane,
        command: Option<CommandSend>,
        text: &str,
        before_screen: Option<&str>,
        opencode_state_dir: Option<&str>,
    ) -> (Option<CommandSend>, Vec<String>) {
        let _ = (pane, text, before_screen, opencode_state_dir);
        (command, Vec::new())
    }

    /// Marks skills as unattached on a [`CommandSend`].
    fn skills_not_attached(&self, command: CommandSend, skills: &[String]) -> CommandSend {
        let _ = skills;
        command
    }

    /// Executes OpenCode key-by-key typing with skill attachments.
    ///
    /// # Errors
    /// Returns [`ComposerError`] if typing fails or is interrupted.
    fn type_opencode_with_skills(
        &mut self,
        pane_id: &str,
        text: &str,
        skills: &[String],
        guard: &mut dyn FnMut() -> bool,
        typed_flag: &mut bool,
    ) -> Result<OpenCodeSkillTypeOutcome, ComposerError> {
        let _ = (pane_id, text, skills, guard, typed_flag);
        Err(ComposerError::herdr(
            "submit_failed",
            "OpenCode skill attachment typing is not configured on this host",
        ))
    }

    /// Optional warning sink (e.g. omp startup timeout warning).
    fn warn(&mut self, message: &str) {
        let _ = message;
    }
}

// ============================================================================
// Pure composer framing & shaping helpers
// ============================================================================

/// Adds a trailing space after a final `@mention` so file-suggestion popups close before Enter
/// (`closeMention`). If wrapped in bracketed-paste markers, places the space inside them.
#[must_use]
pub fn close_mention(text: &str) -> String {
    let open = if text.starts_with(PASTE_START) {
        PASTE_START
    } else {
        ""
    };
    let close = if !open.is_empty() && text.ends_with(PASTE_END) {
        PASTE_END
    } else {
        ""
    };
    let body = &text[open.len()..text.len() - close.len()];
    if ends_with_mention(body) {
        format!("{open}{body} {close}")
    } else {
        text.to_owned()
    }
}

fn ends_with_mention(body: &str) -> bool {
    // Matches `/(?:^|\s)@\S+$/` using JS whitespace semantics.
    let mut last_ws_end = 0usize;
    for (idx, ch) in body.char_indices() {
        if is_js_whitespace(ch) {
            last_ws_end = idx + ch.len_utf8();
        }
    }
    let tail = &body[last_ws_end..];
    tail.starts_with('@') && tail.len() > 1
}

/// Returns `true` if `text` may be sent to Codex as data (`turn/start` or `turn/steer`) rather than
/// typed into its TUI (`codexTakesAsData`).
#[must_use]
pub fn codex_takes_as_data(text: &str, sent: &str) -> bool {
    if sent != text || close_mention(sent) != text {
        return false;
    }
    if has_codex_tui_token(text) {
        return false;
    }
    !has_image_file_extension(text)
}

fn has_codex_tui_token(text: &str) -> bool {
    // Matches `/(?:^|\s)[!/@$]\S*/u`
    let mut prev_ws = true;
    for ch in text.chars() {
        if prev_ws && matches!(ch, '!' | '/' | '@' | '$') {
            return true;
        }
        prev_ws = is_js_whitespace(ch);
    }
    false
}

fn is_unicode_ident_char(ch: char) -> bool {
    static RE: OnceLock<Option<Regex>> = OnceLock::new();
    let mut buf = [0u8; 4];
    let s = ch.encode_utf8(&mut buf);
    RE.get_or_init(|| Regex::new(r"^[\p{L}\p{N}_]$").ok())
        .as_ref()
        .is_some_and(|re| re.is_match(s))
}

fn has_image_file_extension(text: &str) -> bool {
    // Matches `/\.(?:png|jpe?g|gif|webp|bmp|tiff?|heic|svg)(?![\p{L}\p{N}_])/iu`
    const EXTS: &[&str] = &[
        "png", "jpeg", "jpg", "gif", "webp", "bmp", "tiff", "tif", "heic", "svg",
    ];
    let bytes = text.as_bytes();
    for (idx, &b) in bytes.iter().enumerate() {
        if b != b'.' {
            continue;
        }
        let after_dot = &text[idx + 1..];
        for &ext in EXTS {
            if after_dot.len() >= ext.len()
                && after_dot
                    .get(..ext.len())
                    .is_some_and(|prefix| prefix.eq_ignore_ascii_case(ext))
            {
                let rest = &after_dot[ext.len()..];
                let next_is_ident = rest.chars().next().is_some_and(is_unicode_ident_char);
                if !next_is_ident {
                    return true;
                }
            }
        }
    }
    false
}

/// Rewrites `/model` to `/switch` for `omp` so chat opens the session-only model picker
/// (`modelSwitchText`).
#[must_use]
pub fn model_switch_text(agent: Option<&str>, text: &str) -> String {
    if agent == Some("omp") && js_trim(text) == "/model" {
        "/switch".to_owned()
    } else {
        text.to_owned()
    }
}

/// Appends a trailing space after a final `\` for `claude` and `pi` (inside `\x1b[201~` if framed)
/// so Enter submits instead of inserting a newline (`closeBackslash`).
#[must_use]
pub fn close_backslash(agent: Option<&str>, text: &str) -> String {
    if !matches!(agent, Some("claude" | "pi")) {
        return text.to_owned();
    }
    let framed_suffix = format!("\\{PASTE_END}");
    if let Some(prefix) = text.strip_suffix(&framed_suffix) {
        format!("{prefix}\\ {PASTE_END}")
    } else if let Some(prefix) = text.strip_suffix('\\') {
        format!("{prefix}\\ ")
    } else {
        text.to_owned()
    }
}

/// Builds a [`PendingIdentity`] snapshot for `pane` (`pendingIdentity`).
#[must_use]
pub fn pending_identity(pane: &ComposerPane) -> PendingIdentity {
    let agent = pane
        .agent
        .clone()
        .or_else(|| pane.agent_session.as_ref().map(|s| s.agent.clone()));
    let session = pane
        .agent_session
        .as_ref()
        .map(|s| format!("{}:{}:{}", s.kind, s.source, s.value));
    PendingIdentity::new(agent, pane.terminal_id.clone(), session)
}

/// Validates and normalizes text for a pending chat message (`pendingText`).
///
/// # Errors
/// Returns [`ComposerError::Herdr`] with code `"invalid_submit_text"` when empty, over 20,000
/// UTF-16 code units, or containing disallowed terminal control characters.
pub fn pending_text(text: &str) -> Result<String, ComposerError> {
    let written = without_trailing_breaks(text);
    let normalized = if utf16_len(written) > 2 * MAX_CHAT_SUBMIT_CHARS {
        written.to_owned()
    } else {
        normalize_line_breaks(written)
    };
    if utf16_len(&normalized) > MAX_CHAT_SUBMIT_CHARS
        || is_js_blank(&normalized)
        || has_message_control_chars(&normalized)
    {
        return Err(ComposerError::herdr(
            "invalid_submit_text",
            "A pending chat message must be nonempty text, at most 20000 characters, without terminal control characters",
        ));
    }
    Ok(normalized)
}

/// Validated `{ text, payload }` pair returned by [`submit_framing`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SubmitFramed {
    pub text: String,
    pub payload: String,
}

/// Validates canonical submit framing (`submitFraming`).
///
/// # Errors
/// Returns [`ComposerError::Herdr`] with code `"invalid_submit_text"` if `text` exceeds the limit,
/// contains terminal control characters, or `payload` does not equal the CR-normalized body (bare or
/// wrapped once in `\x1b[200~...\x1b[201~`).
pub fn submit_framing(
    text: &str,
    payload: &str,
    typed: bool,
) -> Result<SubmitFramed, ComposerError> {
    let written = without_trailing_breaks(text);
    let limit = if typed {
        MAX_TYPED_SUBMIT_CHARS
    } else {
        MAX_CHAT_SUBMIT_CHARS
    };
    let refusal = || {
        ComposerError::herdr(
            "invalid_submit_text",
            format!(
                "A message must be at most {limit} characters, without terminal control characters or paste markers, and sent as the composer shapes it; nothing was typed"
            ),
        )
    };
    if utf16_len(written) > 2 * limit {
        return Err(refusal());
    }
    let message = normalize_line_breaks(written);
    let body = message.replace('\n', "\r");
    let framed = format!("{PASTE_START}{body}{PASTE_END}");
    if utf16_len(&message) > limit
        || has_message_control_chars(&message)
        || (payload != body && payload != framed)
    {
        return Err(refusal());
    }
    Ok(SubmitFramed {
        text: message,
        payload: payload.to_owned(),
    })
}

fn screen_text(text: &str) -> String {
    let stripped = strip_vt_control_characters(text);
    let joined = stripped
        .split('\n')
        .map(|line| js_trim_end(line.strip_suffix('\r').unwrap_or(line)))
        .collect::<Vec<_>>()
        .join("\n");
    js_trim_end(&joined).to_owned()
}

fn spinnerless(text: &str) -> String {
    text.split('\n')
        .map(|row| {
            if is_powerline_working_rule(row)
                && let Some(rest) = row.strip_prefix(" ── ")
            {
                let mut chars = rest.chars();
                if let Some(ch) = chars.next()
                    && ('\u{2801}'..='\u{28ff}').contains(&ch)
                {
                    return format!(" ── \u{2800}{}", chars.as_str());
                }
            }
            row.to_owned()
        })
        .collect::<Vec<_>>()
        .join("\n")
}

/// Whether the viewport ANSI read shows the same screen as the live plain-text read (`showsLive`).
#[must_use]
pub fn shows_live(colors: &str, live: &str) -> bool {
    let shown_s = spinnerless(&screen_text(colors));
    let current_s = spinnerless(&screen_text(live));
    let shown: Vec<&str> = shown_s.split('\n').collect();
    let current: Vec<&str> = current_s.split('\n').collect();
    shown.len() <= current.len()
        && shown.len() + 2 >= current.len()
        && current[current.len() - shown.len()..] == shown[..]
}

fn claude_refusal_message(live: &str) -> &'static str {
    match claude_input_box_content(live) {
        Some(content) if folded_placeholder(&content, true) => CLAUDE_FOLDED_DRAFT_MESSAGE,
        _ => CLAUDE_INPUT_DRAFT_MESSAGE,
    }
}

// ============================================================================
// Stateful / host-backed composer operations
// ============================================================================

/// Timing options for omp startup wait (`untilOmpReported` / `ompStartingUntil`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct OmpWaitOptions {
    pub omp_report_poll_ms: Option<u64>,
    pub omp_startup_ms: Option<u64>,
}

struct OmpProcessFound {
    pid: u64,
    integrated: bool,
}

fn omp_process(
    host: &mut dyn ComposerHost,
    pane_id: &str,
) -> Result<Option<OmpProcessFound>, HerdrError> {
    let info = host.pane_process_info(pane_id)?;
    let Some(info) = info else {
        return Ok(None);
    };
    for candidate in &info.foreground_processes {
        let pid = candidate.pid;
        let argv = candidate.argv.as_deref().unwrap_or(&[]);
        if !is_omp_process(argv) {
            continue;
        }
        let environ = host.process_environ(pid);
        let home = environ
            .as_ref()
            .and_then(|env| env.iter().find_map(|w| w.strip_prefix("HOME=")))
            .filter(|s| !s.is_empty())
            .map(ToOwned::to_owned)
            .unwrap_or_else(|| host.user_home());
        let integrated =
            omp_loads_integration(argv, environ.as_deref(), &home, candidate.cwd.as_deref());
        return Ok(Some(OmpProcessFound { pid, integrated }));
    }
    Ok(None)
}

struct StartingOmp {
    pid: u64,
    until: u64,
}

fn starting_omp(
    host: &mut dyn ComposerHost,
    pane_id: &str,
    pane: &ComposerPane,
    startup_ms: u64,
    strict: bool,
) -> Result<Option<StartingOmp>, ComposerError> {
    if pane
        .agent_session
        .as_ref()
        .is_some_and(|s| s.source == "herdr:omp")
    {
        return Ok(None);
    }
    let omp = match omp_process(host, pane_id) {
        Ok(v) => v,
        Err(err) => {
            if strict {
                return Err(ComposerError::Herdr(err));
            }
            None
        }
    };
    let Some(omp) = omp else {
        return Ok(None);
    };
    let started = if omp.integrated {
        host.process_started_at(omp.pid)
    } else {
        None
    };
    let Some(started) = started else {
        return Ok(None);
    };
    let until = started.saturating_add(startup_ms);
    if host.now_ms() >= until {
        Ok(None)
    } else {
        Ok(Some(StartingOmp {
            pid: omp.pid,
            until,
        }))
    }
}

/// Returns the epoch-ms deadline until which an unreported integrated `omp` is still starting
/// (`ompStartingUntil`).
///
/// # Errors
/// Propagates Herdr lookup errors in strict mode.
pub fn omp_starting_until(
    host: &mut dyn ComposerHost,
    pane_id: &str,
    pane: &ComposerPane,
    options: OmpWaitOptions,
) -> Result<Option<u64>, ComposerError> {
    let startup_ms = options.omp_startup_ms.unwrap_or(OMP_STARTUP_MS);
    Ok(starting_omp(host, pane_id, pane, startup_ms, true)?.map(|s| s.until))
}

/// Waits until a freshly started `omp` reports its `herdr:omp` session or `omp_startup_ms` elapses
/// (`untilOmpReported`).
///
/// # Errors
/// Returns [`ComposerError`] if `in_time` fails, the pane's agent stops being `omp`, or the omp
/// process is replaced while starting.
pub fn until_omp_reported(
    host: &mut dyn ComposerHost,
    pane_id: &str,
    mut pane: ComposerPane,
    in_time: &mut dyn FnMut(&dyn ComposerHost) -> Result<(), ComposerError>,
    options: OmpWaitOptions,
    strict: bool,
    waiting: Option<&mut dyn FnMut()>,
) -> Result<ComposerPane, ComposerError> {
    let poll_ms = options.omp_report_poll_ms.unwrap_or(OMP_REPORT_POLL_MS);
    let startup_ms = options.omp_startup_ms.unwrap_or(OMP_STARTUP_MS);
    if pane
        .agent_session
        .as_ref()
        .is_some_and(|s| s.source == "herdr:omp")
    {
        return Ok(pane);
    }
    let starting = starting_omp(host, pane_id, &pane, startup_ms, strict)?;
    in_time(host)?;
    let Some(starting) = starting else {
        return Ok(pane);
    };
    if let Some(cb) = waiting {
        cb();
    }
    let mut reported = false;
    while host.now_ms() < starting.until {
        host.sleep_ms(poll_ms);
        in_time(host)?;
        pane = host.pane_get(pane_id)?;
        if host.resolve_agent(&pane, None).as_deref() != Some("omp") {
            return Err(ComposerError::herdr(
                "pending_target_changed",
                "The omp this message waited for stopped while it started; nothing was sent",
            ));
        }
        if pane
            .agent_session
            .as_ref()
            .is_some_and(|s| s.source == "herdr:omp")
        {
            reported = true;
            break;
        }
    }
    let now_pid = omp_process(host, pane_id).ok().flatten().map(|p| p.pid);
    if let Some(pid) = now_pid
        && pid != starting.pid
    {
        return Err(ComposerError::herdr(
            "pending_target_changed",
            "The omp this message waited for was replaced while it started; nothing was sent",
        ));
    }
    if !reported {
        let secs = startup_ms / 1000;
        host.warn(&format!(
            "[omp] {pane_id}: herdr's omp integration reported no session within {secs} s of omp starting; sending anyway"
        ));
    }
    Ok(pane)
}

fn pane_roots_as(
    host: &mut dyn ComposerHost,
    pane: Option<&ComposerPane>,
    kind: &str,
) -> Option<ProcessRoots> {
    let pane = pane?;
    if host.resolve_agent(pane, None).as_deref() != Some(kind) {
        return None;
    }
    let roots = host.pane_process_roots(&pane.pane_id, kind)?;
    if host.resolve_agent(pane, Some(&roots)).as_deref() == Some(kind) {
        Some(roots)
    } else {
        None
    }
}

fn pane_is(host: &mut dyn ComposerHost, pane: Option<&ComposerPane>, kind: &str) -> bool {
    pane_roots_as(host, pane, kind).is_some()
}

/// Returns `true` if `pane_id` is running Codex and is blocked only by collapsed queued questions
/// (`blockedOnlyByCodexQueue`).
///
/// # Errors
/// Propagates non-`pane_not_found` Herdr errors.
pub fn blocked_only_by_codex_queue(
    host: &mut dyn ComposerHost,
    pane_id: &str,
) -> Result<bool, ComposerError> {
    let check_codex = |host: &mut dyn ComposerHost| -> Result<bool, ComposerError> {
        let pane = match host.pane_get(pane_id) {
            Ok(p) => Some(p),
            Err(err) if err.code == "pane_not_found" => None,
            Err(err) => return Err(ComposerError::Herdr(err)),
        };
        Ok(pane_is(host, pane.as_ref(), "codex"))
    };
    if !check_codex(host)? {
        return Ok(false);
    }
    let screen = host.pane_read(
        pane_id,
        PaneReadSource::Detection,
        PaneReadFormat::Text,
        None,
    )?;
    if !codex_questions_collapsed(&screen) {
        return Ok(false);
    }
    check_codex(host)
}

/// Checks non-Claude agents whose input row reports typed drafts (`freeAgentInput`).
///
/// # Errors
/// Returns [`ComposerError::InputDraft`] when typed text is detected, or [`ComposerError::Herdr`]
/// (`agent_blocked`) when `codex_screens` is `true` and Codex has its own screen open.
pub fn free_agent_input(
    host: &mut dyn ComposerHost,
    pane_id: &str,
    agent: Option<&str>,
    identity: Option<PendingIdentity>,
    codex_screens: bool,
) -> Result<(), ComposerError> {
    if !reads_typed_draft(agent) {
        return Ok(());
    }
    for _ in 0..AGENT_BOX_READS {
        let colors =
            host.pane_read(pane_id, PaneReadSource::Visible, PaneReadFormat::Ansi, None)?;
        let live = host.pane_read(
            pane_id,
            PaneReadSource::Detection,
            PaneReadFormat::Text,
            None,
        )?;
        if codex_screens && codex_own_screen_open(&live) {
            return Err(ComposerError::herdr(
                "agent_blocked",
                CODEX_OWN_SCREEN_MESSAGE,
            ));
        }
        if !draws_colour(&colors) {
            return host.check_draft_text(pane_id, agent, identity.as_ref(), None);
        }
        if !shows_live(&colors, &live) {
            continue;
        }
        let screen = screen_from_ansi(&colors);
        if typed_draft(agent, &screen) {
            return Err(ComposerError::input_draft(InputDraftError::new(
                None,
                identity,
                None,
                AGENT_INPUT_DRAFT_MESSAGE,
            )));
        }
        return Ok(());
    }
    Ok(())
}

/// Checks whether Codex has one of its own screens open (`freeCodexInput`).
///
/// # Errors
/// Returns [`ComposerError::Herdr`] with code `"agent_blocked"` when Codex's own screen is open.
pub fn free_codex_input(host: &mut dyn ComposerHost, pane_id: &str) -> Result<(), ComposerError> {
    let screen = host.pane_read(
        pane_id,
        PaneReadSource::Detection,
        PaneReadFormat::Text,
        None,
    )?;
    if codex_own_screen_open(&screen) {
        return Err(ComposerError::herdr(
            "agent_blocked",
            CODEX_OWN_SCREEN_MESSAGE,
        ));
    }
    Ok(())
}

fn free_agent_picker(
    host: &mut dyn ComposerHost,
    pane_id: &str,
    agent: &str,
) -> Result<String, ComposerError> {
    let screen = host.pane_read(
        pane_id,
        PaneReadSource::Detection,
        PaneReadFormat::Text,
        None,
    )?;
    if agent_picker_waits(agent, &screen) {
        return Err(ComposerError::herdr("agent_blocked", AGENT_PICKER_MESSAGE));
    }
    Ok(screen)
}

fn claude_box_live(host: &mut dyn ComposerHost, pane_id: &str, screen: &str) -> bool {
    if claude_input_box_content(screen).is_none() {
        return false;
    }
    let rows = host
        .pane_scroll_info(pane_id)
        .ok()
        .flatten()
        .map(|s| s.viewport_rows);
    let stripped = strip_vt_control_characters(screen);
    let lines: Vec<&str> = stripped
        .split('\n')
        .map(|l| l.strip_suffix('\r').unwrap_or(l))
        .collect();
    let mut blank = 0usize;
    while blank < lines.len() && is_js_blank(lines[lines.len() - 1 - blank]) {
        blank += 1;
    }
    match rows {
        None => true,
        Some(v) if v < 0 => false,
        Some(v) => claude_box_rows(screen).unwrap_or(0) + blank <= v as usize,
    }
}

fn refuse_claude_dialog(
    host: &mut dyn ComposerHost,
    pane_id: &str,
    screen: &str,
) -> Result<(), ComposerError> {
    if claude_box_live(host, pane_id, screen) {
        return Ok(());
    }
    if let Some(waiting) = host.claude_foreground_waiting(pane_id) {
        return Err(ComposerError::ClaudeDialogRefusal(
            ClaudeDialogRefusal::new(format!(
                "Claude Code is waiting in the terminal ({waiting}); answer or close it there, then send"
            )),
        ));
    }
    Ok(())
}

/// Checks whether a Claude dialog that caused a [`ClaudeDialogRefusal`] has closed
/// (`claudeDialogClosed`).
///
/// # Errors
/// Propagates Herdr read errors.
pub fn claude_dialog_closed(
    host: &mut dyn ComposerHost,
    pane_id: &str,
) -> Result<bool, ComposerError> {
    let screen = host.pane_read(
        pane_id,
        PaneReadSource::Detection,
        PaneReadFormat::Text,
        None,
    )?;
    Ok(claude_box_live(host, pane_id, &screen))
}

fn to_scroll_offset(scroll: Option<&PaneScrollInfo>) -> Option<ScrollOffset> {
    scroll.map(|s| ScrollOffset {
        offset_from_bottom: s.offset_from_bottom,
    })
}

/// Reads Claude's live screen and (when needed) ANSI viewport/recent colors (`claudeBoxReads`).
///
/// # Errors
/// Returns `rewind_dialog_open`, [`ClaudeDialogRefusal`], `ClaudeBoxMovedError`, or Herdr errors.
pub fn claude_box_reads(
    host: &mut dyn ComposerHost,
    pane_id: &str,
) -> Result<(String, Option<String>), ComposerError> {
    let before = host.pane_read(
        pane_id,
        PaneReadSource::Detection,
        PaneReadFormat::Text,
        None,
    )?;
    if claude_rewind_open(&before) {
        return Err(ComposerError::herdr(
            "rewind_dialog_open",
            CLAUDE_REWIND_OPEN_MESSAGE,
        ));
    }
    refuse_claude_dialog(host, pane_id, &before)?;
    if !claude_input_draft(&before, None) {
        return Ok((before, None));
    }
    let scroll_before = host.pane_scroll_info(pane_id)?;
    if let Some(sb) = scroll_before.as_ref()
        && sb.offset_from_bottom > 0
    {
        let recent_lines = usize::try_from(sb.viewport_rows).ok();
        let colors = host.pane_read(
            pane_id,
            PaneReadSource::Recent,
            PaneReadFormat::Ansi,
            recent_lines,
        )?;
        let live = host.pane_read(
            pane_id,
            PaneReadSource::Detection,
            PaneReadFormat::Text,
            None,
        )?;
        if live != before {
            refuse_claude_dialog(host, pane_id, &live)?;
        }
        let colors_after = host.pane_read(
            pane_id,
            PaneReadSource::Recent,
            PaneReadFormat::Ansi,
            recent_lines,
        )?;
        if history_end_shows_live(&colors, &colors_after, &[before.as_str(), live.as_str()]) {
            return Ok((live, Some(colors)));
        }
        if claude_rewind_open(&strip_vt_control_characters(&colors_after)) {
            return Err(ComposerError::herdr(
                "rewind_dialog_open",
                CLAUDE_REWIND_OPEN_MESSAGE,
            ));
        }
        return Err(ComposerError::input_draft(InputDraftError::box_moved(
            claude_send_anyway_box(&live),
            claude_refusal_message(&live),
        )));
    }
    let colors = host.pane_read(pane_id, PaneReadSource::Visible, PaneReadFormat::Ansi, None)?;
    let scroll_after = host.pane_scroll_info(pane_id)?;
    let live = host.pane_read(
        pane_id,
        PaneReadSource::Detection,
        PaneReadFormat::Text,
        None,
    )?;
    if live != before {
        refuse_claude_dialog(host, pane_id, &live)?;
    }
    let sb_off = to_scroll_offset(scroll_before.as_ref());
    let sa_off = to_scroll_offset(scroll_after.as_ref());
    if viewport_shows_live(sb_off, sa_off, &colors, &before, &live, None) {
        return Ok((live, Some(colors)));
    }
    if !viewport_shows_live(
        sb_off,
        sa_off,
        &colors,
        &before,
        &live,
        claude_box_rows(&live),
    ) {
        return Ok((live, None));
    }
    let colors_after =
        host.pane_read(pane_id, PaneReadSource::Visible, PaneReadFormat::Ansi, None)?;
    Ok((live, (colors_after == colors).then_some(colors)))
}

fn restored_paste(
    host: &mut dyn ComposerHost,
    pane_id: &str,
    live: &str,
    sent: Option<&str>,
) -> bool {
    let Some(sent) = sent else {
        return false;
    };
    let Some(box_content) = claude_input_box_content(live) else {
        return false;
    };
    if !folded_placeholder(&box_content, true) {
        return false;
    }
    host.claude_restored_paste(pane_id, &box_content, sent)
}

/// Checks Claude's input box and clears a restored copy of the last submitted message via two Esc
/// presses when safe (`freeClaudeBox`).
///
/// # Errors
/// Returns [`ComposerError::InputDraft`], `submit_timeout`, `rewind_dialog_open`,
/// [`ClaudeDialogRefusal`], or authorization/Herdr errors.
pub fn free_claude_box(
    host: &mut dyn ComposerHost,
    pane_id: &str,
    working: bool,
    authorize: &mut dyn FnMut() -> Result<(), ComposerError>,
    deadline_ms: u64,
    automatic: bool,
    sent: Option<&str>,
) -> Result<(), ComposerError> {
    let sent_owned: Option<String>;
    let effective_sent = match sent {
        Some(s) => Some(s),
        None => {
            sent_owned = host.last_chat_submitted(pane_id);
            sent_owned.as_deref()
        }
    };
    let (live, colors) = claude_box_reads(host, pane_id)?;
    if !claude_input_draft(&live, colors.as_deref()) {
        return Ok(());
    }
    let typed = claude_restored_draft(&live, colors.as_deref(), effective_sent).is_some();
    if working || automatic || (!typed && !restored_paste(host, pane_id, &live, effective_sent)) {
        return Err(ComposerError::input_draft(InputDraftError::new(
            claude_clearable_draft(&live, colors.as_deref()),
            None,
            claude_send_anyway_box(&live),
            claude_refusal_message(&live),
        )));
    }
    if !typed {
        let (now, _) = claude_box_reads(host, pane_id)?;
        if claude_input_box_content(&now) != claude_input_box_content(&live) {
            return Err(ComposerError::input_draft(InputDraftError::new(
                None,
                None,
                claude_send_anyway_box(&now),
                claude_refusal_message(&now),
            )));
        }
    }
    if deadline_ms.saturating_sub(host.now_ms()) < RESTORED_CLEAR_RESERVE_MS {
        return Err(ComposerError::herdr(
            "submit_timeout",
            "Too little time was left to clear Claude Code's input box and send; nothing was typed",
        ));
    }
    let esc = vec!["esc".to_owned()];
    authorize()?;
    send_keys_with_auth(host, pane_id, &esc, authorize)?;
    host.sleep_ms(RESTORED_CLEAR_GAP_MS);
    authorize()?;
    send_keys_with_auth(host, pane_id, &esc, authorize)?;
    host.sleep_ms(RESTORED_CLEAR_SETTLE_MS);
    let (after_live, after_colors) = claude_box_reads(host, pane_id)?;
    if claude_input_draft(&after_live, after_colors.as_deref()) {
        return Err(ComposerError::herdr(
            "input_draft",
            CLAUDE_INPUT_DRAFT_MESSAGE,
        ));
    }
    Ok(())
}

fn send_keys_with_auth(
    host: &mut dyn ComposerHost,
    pane_id: &str,
    keys: &[String],
    authorize: &mut dyn FnMut() -> Result<(), ComposerError>,
) -> Result<(), ComposerError> {
    let mut refused: Option<ComposerError> = None;
    let mut guard = || match authorize() {
        Ok(()) => true,
        Err(err) => {
            refused = Some(err);
            false
        }
    };
    match host.pane_send_keys(pane_id, keys, &mut guard) {
        Ok(()) => Ok(()),
        Err(err) => Err(refused.unwrap_or(ComposerError::Herdr(err))),
    }
}

// ============================================================================
// createSubmitText / Submitter
// ============================================================================

/// Runtime options passed to [`Submitter`] (`options` in `createSubmitText`).
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct SubmitTextOptions {
    pub submit_deadline_ms: Option<u64>,
    pub submit_delay_ms: Option<u64>,
    pub omp_report_poll_ms: Option<u64>,
    pub omp_startup_ms: Option<u64>,
    pub opencode_state_dir: Option<String>,
}

/// Configuration for [`create_submit_text`] / [`Submitter`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SubmitTextConfig {
    pub options: SubmitTextOptions,
    pub submit_deadline_ms: u64,
    pub typed_settle_ms: u64,
    pub draft_clear_wait_ms: u64,
    pub draft_clear_poll_ms: u64,
    pub submit_delay_ms: u64,
}

impl Default for SubmitTextConfig {
    fn default() -> Self {
        Self {
            options: SubmitTextOptions::default(),
            submit_deadline_ms: 20_000,
            typed_settle_ms: 200,
            draft_clear_wait_ms: 2_000,
            draft_clear_poll_ms: 100,
            submit_delay_ms: 300,
        }
    }
}

/// Confirmation metadata for `clearDraft` or `sendAnyway` retries.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SubmitConfirmation {
    pub draft: Option<String>,
    pub identity: PendingIdentity,
    pub box_content: Option<String>,
}

/// Parameters for a single [`Submitter::submit_text`] invocation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SubmitRequest {
    pub pane_id: String,
    pub text: String,
    pub payload: String,
    pub arrived_at: u64,
    pub from_terminal: bool,
    pub clear_draft: Option<String>,
    pub confirmation: Option<SubmitConfirmation>,
    pub send_anyway: bool,
    pub agent_only: bool,
    pub send_now: bool,
}

impl SubmitRequest {
    /// Creates a standard chat or terminal submit request with defaults for optional flags.
    #[must_use]
    pub fn new(
        pane_id: impl Into<String>,
        text: impl Into<String>,
        payload: impl Into<String>,
        arrived_at: u64,
        from_terminal: bool,
    ) -> Self {
        Self {
            pane_id: pane_id.into(),
            text: text.into(),
            payload: payload.into(),
            arrived_at,
            from_terminal,
            clear_draft: None,
            confirmation: None,
            send_anyway: false,
            agent_only: false,
            send_now: false,
        }
    }
}

/// Outcome returned by [`Submitter::submit_text`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SubmitOutcome {
    /// Message was submitted normally.
    Sent,
    /// Codex took the message as a native server turn (`{ over }`).
    CodexTurnStarted { turn_token: u64 },
}

/// Stateful composer submitter created by [`create_submit_text`].
#[derive(Debug, Clone)]
pub struct Submitter {
    pub config: SubmitTextConfig,
    pub last_typed: HashMap<String, u64>,
}

/// Creates a [`Submitter`] (`createSubmitText`).
#[must_use]
pub fn create_submit_text(config: SubmitTextConfig) -> Submitter {
    Submitter {
        config,
        last_typed: HashMap::new(),
    }
}

struct GrokConfirmIo<'a, F> {
    host: &'a mut dyn ComposerHost,
    pane_id: &'a str,
    target: &'a PendingIdentity,
    arrived_at: u64,
    deadline_ms: u64,
    authorize: &'a mut F,
    write_started: &'a mut bool,
}

impl<F> GrokSendNowIo for GrokConfirmIo<'_, F>
where
    F: FnMut() -> Result<(), ComposerError>,
{
    fn sleep(&mut self, delay_ms: u64) {
        self.host.sleep_ms(delay_ms);
    }

    fn look(&mut self) -> Result<GrokPaneSight, ReaderError> {
        let latest = self
            .host
            .pane_get(self.pane_id)
            .map_err(|_| ReaderError::SubmitChanged(GROK_SEND_UNCONFIRMED_MESSAGE.to_owned()))?;
        if (self.authorize)().is_err()
            || self.host.now_ms().saturating_sub(self.arrived_at) > self.deadline_ms
        {
            return Err(ReaderError::SubmitChanged(
                GROK_SEND_UNCONFIRMED_MESSAGE.to_owned(),
            ));
        }
        let now = pending_identity(&latest);
        if now.agent.as_deref() != Some("grok")
            || now.terminal_id != self.target.terminal_id
            || now.session != self.target.session
        {
            return Err(ReaderError::SubmitChanged(
                GROK_SEND_UNCONFIRMED_MESSAGE.to_owned(),
            ));
        }
        let screen = self
            .host
            .pane_read(
                self.pane_id,
                PaneReadSource::Detection,
                PaneReadFormat::Text,
                None,
            )
            .map_err(|_| ReaderError::SubmitChanged(GROK_SEND_UNCONFIRMED_MESSAGE.to_owned()))?;
        if (self.authorize)().is_err()
            || self.host.now_ms().saturating_sub(self.arrived_at) > self.deadline_ms
        {
            return Err(ReaderError::SubmitChanged(
                GROK_SEND_UNCONFIRMED_MESSAGE.to_owned(),
            ));
        }
        Ok(GrokPaneSight {
            status: latest.agent_status.as_str().to_owned(),
            screen,
        })
    }

    fn send_enter(&mut self) -> Result<(), ReaderError> {
        if (self.authorize)().is_err()
            || self.host.now_ms().saturating_sub(self.arrived_at) > self.deadline_ms
        {
            return Err(ReaderError::SubmitChanged(
                GROK_SEND_UNCONFIRMED_MESSAGE.to_owned(),
            ));
        }
        let enter = vec!["Enter".to_owned()];
        let mut guard = || {
            if (self.authorize)().is_ok() {
                *self.write_started = true;
                true
            } else {
                false
            }
        };
        self.host
            .pane_send_keys(self.pane_id, &enter, &mut guard)
            .map_err(|_| ReaderError::SubmitChanged(GROK_SEND_UNCONFIRMED_MESSAGE.to_owned()))
    }
}

fn is_prompt_refused_code(code: &str) -> bool {
    matches!(
        code,
        "agent_not_found" | "agent_not_ready" | "agent_blocked"
    )
}

impl Submitter {
    /// Submits a composer message or terminal input line (`submitText`).
    ///
    /// # Errors
    /// Returns [`ComposerError`] on framing refusal, timeout, authorization failure, input draft,
    /// agent block, or write failure. Calls `after_write_failure` if a draft clear or write may
    /// have already occurred when an error is returned.
    pub fn submit_text(
        &mut self,
        host: &mut dyn ComposerHost,
        req: &SubmitRequest,
        authorize: &mut dyn FnMut() -> Result<(), ComposerError>,
        after_write_failure: Option<&mut dyn FnMut()>,
    ) -> Result<SubmitOutcome, ComposerError> {
        let framed = submit_framing(&req.text, &req.payload, req.from_terminal)?;
        let text = framed.text;
        let mut payload = framed.payload;
        let mut cleared_draft = false;
        let mut write_started = false;

        let result = self.submit_text_inner(
            host,
            req,
            &text,
            &mut payload,
            authorize,
            &mut cleared_draft,
            &mut write_started,
        );
        match result {
            Ok(outcome) => Ok(outcome),
            Err(err) => {
                if (cleared_draft || write_started)
                    && let Some(cb) = after_write_failure
                {
                    cb();
                }
                if cleared_draft {
                    return Err(ComposerError::herdr(
                        "submit_partial",
                        "Claude Code's terminal draft was cleared or may have changed, but sending was not confirmed. Your chat text stayed here. Check the terminal before sending again.",
                    ));
                }
                Err(err)
            }
        }
    }

    #[allow(clippy::too_many_arguments, clippy::too_many_lines)]
    fn submit_text_inner(
        &mut self,
        host: &mut dyn ComposerHost,
        req: &SubmitRequest,
        text: &str,
        payload: &mut String,
        authorize: &mut dyn FnMut() -> Result<(), ComposerError>,
        cleared_draft: &mut bool,
        write_started: &mut bool,
    ) -> Result<SubmitOutcome, ComposerError> {
        let pane_id = req.pane_id.as_str();
        let deadline_ms = self
            .config
            .options
            .submit_deadline_ms
            .unwrap_or(self.config.submit_deadline_ms);
        let delay_ms = self
            .config
            .options
            .submit_delay_ms
            .unwrap_or(self.config.submit_delay_ms);

        let check_in_time = |host: &dyn ComposerHost,
                             authorize: &mut dyn FnMut() -> Result<(), ComposerError>,
                             reserve: u64|
         -> Result<(), ComposerError> {
            authorize()?;
            let elapsed = host.now_ms().saturating_sub(req.arrived_at);
            if elapsed > deadline_ms.saturating_sub(reserve) {
                return Err(ComposerError::herdr(
                    "submit_timeout",
                    "the message waited too long behind earlier input; nothing was typed",
                ));
            }
            Ok(())
        };

        let mut sent_text = text.to_owned();
        let mut command: Option<CommandSend> = None;
        let mut before_screen: Option<String> = None;
        let mut picker_agent: Option<String> = None;
        let mut grok_send_now: Option<(PendingIdentity, GrokBeforeSend)> = None;
        let mut seen: Option<PaneProcessInfo> = None;

        let typed_gap = host
            .now_ms()
            .saturating_sub(self.last_typed.get(pane_id).copied().unwrap_or(0));
        if typed_gap < self.config.typed_settle_ms {
            host.sleep_ms(self.config.typed_settle_ms - typed_gap);
        }
        self.last_typed.remove(pane_id);
        check_in_time(host, authorize, 0)?;

        if !req.from_terminal {
            let mut pane = match host.pane_get(pane_id) {
                Ok(p) => Some(p),
                Err(err) if err.code == "pane_not_found" => None,
                Err(err) => return Err(ComposerError::Herdr(err)),
            };
            check_in_time(host, authorize, 0)?;
            let identity = pane.as_ref().map(pending_identity);

            let same_claude = |current: Option<&PendingIdentity>| -> bool {
                let Some(cur) = current else { return false };
                let Some(conf) = req.confirmation.as_ref() else {
                    return false;
                };
                cur.agent.as_deref() == Some("claude")
                    && conf.draft == req.clear_draft
                    && cur.terminal_id == conf.identity.terminal_id
                    && cur.session == conf.identity.session
            };

            if req.clear_draft.is_some() && !same_claude(identity.as_ref()) {
                return Err(ComposerError::herdr(
                    "pending_target_changed",
                    "The named draft's Claude terminal or session changed; nothing was cleared or sent",
                ));
            }
            if req.send_anyway {
                let ok_send_anyway = identity.as_ref().is_some_and(|id| {
                    req.confirmation.as_ref().is_some_and(|conf| {
                        matches!(id.agent.as_deref(), Some("claude" | "codex" | "agy"))
                            && conf.draft.is_none()
                            && id.terminal_id == conf.identity.terminal_id
                            && id.session == conf.identity.session
                    })
                });
                if !ok_send_anyway {
                    return Err(ComposerError::herdr(
                        "pending_target_changed",
                        "The refused message's terminal or session changed, or nothing was refused; nothing was sent",
                    ));
                }
                let expected_box = req.confirmation.as_ref().and_then(|c| c.box_content.clone());
                let ag = identity.as_ref().and_then(|i| i.agent.as_deref());
                if ag == Some("claude") && host.pane_process_roots(pane_id, "claude").is_some() {
                    let (live, colors) = claude_box_reads(host, pane_id)?;
                    before_screen = Some(live.clone());
                    check_in_time(host, authorize, 0)?;
                    let box_now = claude_send_anyway_box(&live);
                    if !claude_input_draft(&live, colors.as_deref()) || box_now.is_none() || box_now != expected_box {
                        return Err(ComposerError::input_draft(InputDraftError::new(
                            claude_clearable_draft(&live, colors.as_deref()),
                            identity.clone(),
                            box_now,
                            claude_refusal_message(&live),
                        )));
                    }
                } else {
                    host.check_draft_text(pane_id, ag, identity.as_ref(), expected_box.as_deref())?;
                }
                let latest = host.pane_get(pane_id)?;
                let now = pending_identity(&latest);
                check_in_time(host, authorize, 0)?;
                if let Some(conf) = req.confirmation.as_ref()
                    && (now.agent != conf.identity.agent
                        || now.terminal_id != conf.identity.terminal_id
                        || now.session != conf.identity.session)
                {
                    return Err(ComposerError::herdr(
                        "pending_target_changed",
                        "The refused message's terminal or session changed; nothing was sent",
                    ));
                }
            }

            let labelled_claude = if let Some(p) = pane.as_ref()
                && host.resolve_agent(p, None).as_deref() == Some("claude")
            {
                host.pane_process_roots(&p.pane_id, "claude")
            } else {
                None
            };
            let claude_roots = match (&pane, &labelled_claude) {
                (Some(p), Some(roots))
                    if host.resolve_agent(p, Some(roots)).as_deref() == Some("claude") =>
                {
                    Some(roots.clone())
                }
                _ => None,
            };
            let is_claude = claude_roots.is_some();
            if let Some(ref roots) = claude_roots {
                seen = roots.processes.clone();
            }
            check_in_time(host, authorize, 0)?;

            if is_claude && !req.send_anyway {
                if req.clear_draft.is_none() {
                    let working = pane
                        .as_ref()
                        .is_some_and(|p| p.agent_status == AgentStatus::Working);
                    if let Err(err) = free_claude_box(
                        host,
                        pane_id,
                        working,
                        authorize,
                        req.arrived_at.saturating_add(deadline_ms),
                        false,
                        None,
                    ) {
                        return match err {
                            ComposerError::InputDraft(d) => {
                                Err(ComposerError::input_draft(InputDraftError::new(
                                    d.draft,
                                    identity.clone(),
                                    d.box_content,
                                    d.message,
                                )))
                            }
                            other => Err(other),
                        };
                    }
                }
                let mut reads = claude_box_reads(host, pane_id)?;
                check_in_time(host, authorize, 0)?;

                let clear_screen_ready = |host: &mut dyn ComposerHost,
                                          reads: &mut (String, Option<String>)|
                 -> Result<(), ComposerError> {
                    let current = host.pane_get(pane_id)?;
                    if req.clear_draft.is_some() && !same_claude(Some(&pending_identity(&current)))
                    {
                        return Err(ComposerError::herdr(
                            "pending_target_changed",
                            "The named draft's Claude terminal or session changed; nothing was cleared or sent",
                        ));
                    }
                    *reads = claude_box_reads(host, pane_id)?;
                    let cols = host.attachment_cols(pane_id);
                    let _held = host.held_candidate(pane_id);
                    let blocked_prompt = crate::text_rules::secret_prompt(
                        &reads.0,
                        cols,
                        crate::text_rules::PromptSet::V3,
                    )
                    .is_some()
                        || parse_interactive_prompt("claude", &reads.0, None, true).is_some()
                        || registry_waits("claude", &reads.0)
                        || current.agent_status == AgentStatus::Blocked;
                    if blocked_prompt {
                        return Err(ComposerError::herdr(
                            "agent_blocked",
                            "The terminal is waiting for an answer; its draft was not cleared",
                        ));
                    }
                    if !matches!(
                        current.agent_status,
                        AgentStatus::Working | AgentStatus::Idle | AgentStatus::Done
                    ) {
                        return Err(ComposerError::herdr(
                            "agent_not_ready",
                            "The agent's current input state is not known",
                        ));
                    }
                    Ok(())
                };

                if req.clear_draft.is_some() {
                    clear_screen_ready(host, &mut reads)?;
                }
                if let Some(ref clear) = req.clear_draft
                    && text == clear
                    && claude_input_empty(&reads.0, reads.1.as_deref())
                {
                    return Err(ComposerError::herdr(
                        "agent_not_ready",
                        "The named draft is no longer in Claude Code's input box; nothing was cleared or sent",
                    ));
                }
                if claude_input_draft(&reads.0, reads.1.as_deref()) {
                    let draft = claude_clearable_draft(&reads.0, reads.1.as_deref());
                    if req.clear_draft.is_none() || draft != req.clear_draft {
                        return Err(ComposerError::input_draft(InputDraftError::new(
                            draft,
                            identity.clone(),
                            if req.clear_draft.is_none() {
                                claude_send_anyway_box(&reads.0)
                            } else {
                                None
                            },
                            claude_refusal_message(&reads.0),
                        )));
                    }
                    let reserve = self.config.draft_clear_wait_ms.saturating_add(500);
                    check_in_time(host, authorize, reserve)?;
                    clear_screen_ready(host, &mut reads)?;
                    check_in_time(host, authorize, reserve)?;
                    let current_draft = claude_clearable_draft(&reads.0, reads.1.as_deref());
                    if current_draft != req.clear_draft {
                        return Err(ComposerError::input_draft(InputDraftError::claude_default(
                            current_draft,
                            identity.clone(),
                            None,
                        )));
                    }
                    let clear_keys: Vec<String> = CLAUDE_CLEAR_INPUT_KEYS
                        .iter()
                        .map(|s| (*s).to_owned())
                        .collect();
                    let now_for_guard = host.now_ms();
                    let mut guard = || {
                        if authorize().is_err() {
                            return false;
                        }
                        if now_for_guard.saturating_sub(req.arrived_at)
                            > deadline_ms.saturating_sub(reserve)
                        {
                            return false;
                        }
                        *cleared_draft = true;
                        true
                    };
                    if let Err(err) = host.pane_send_keys(pane_id, &clear_keys, &mut guard) {
                        if err.code == "cancelled" {
                            check_in_time(host, authorize, reserve)?;
                        }
                        return Err(ComposerError::Herdr(err));
                    }
                    *cleared_draft = true;
                    let clear_deadline = host
                        .now_ms()
                        .saturating_add(self.config.draft_clear_wait_ms);
                    loop {
                        let still_draft = match clear_screen_ready(host, &mut reads) {
                            Ok(()) => claude_input_draft(&reads.0, reads.1.as_deref()),
                            Err(err) if err.is_claude_box_moved() => true,
                            Err(err) => return Err(err),
                        };
                        if !still_draft {
                            break;
                        }
                        if host.now_ms() >= clear_deadline {
                            return Err(ComposerError::input_draft(
                                InputDraftError::claude_default(
                                    claude_clearable_draft(&reads.0, reads.1.as_deref()),
                                    None,
                                    None,
                                ),
                            ));
                        }
                        host.sleep_ms(self.config.draft_clear_poll_ms);
                    }
                    clear_screen_ready(host, &mut reads)?;
                    if !claude_input_empty(&reads.0, reads.1.as_deref()) {
                        return Err(ComposerError::input_draft(InputDraftError::claude_default(
                            None, None, None,
                        )));
                    }
                    check_in_time(host, authorize, 0)?;
                }
                if req.clear_draft.is_some() && !claude_input_empty(&reads.0, reads.1.as_deref()) {
                    return Err(ComposerError::input_draft(InputDraftError::claude_default(
                        None, None, None,
                    )));
                }
                before_screen = Some(reads.0);
            }

            // Pruned: hermes branch removed per 12 + gemini engine red line.

            let mut agent = pane.as_ref().and_then(|p| host.resolve_agent(p, None));
            if let Some(p) = pane.as_ref()
                && agent.as_deref() == Some("omp")
                && p.agent_session
                    .as_ref()
                    .is_none_or(|s| s.source != "herdr:omp")
                && let Some(roots) = host.pane_process_roots(&p.pane_id, "omp")
            {
                if seen.is_none() {
                    seen = roots.processes.clone();
                }
                agent = host.resolve_agent(p, Some(&roots));
            }

            let switched = model_switch_text(agent.as_deref(), text);
            let sent = close_backslash(agent.as_deref(), &switched);
            sent_text = sent.clone();
            if switched == text {
                *payload = close_backslash(agent.as_deref(), payload);
            } else {
                *payload = sent.clone();
            }

            if let Some(p) = pane.take() {
                if agent.as_deref() == Some("omp") {
                    let mut in_time_cb = |h: &dyn ComposerHost| check_in_time(h, authorize, 0);
                    let updated = until_omp_reported(
                        host,
                        pane_id,
                        p,
                        &mut in_time_cb,
                        OmpWaitOptions {
                            omp_report_poll_ms: self.config.options.omp_report_poll_ms,
                            omp_startup_ms: self.config.options.omp_startup_ms,
                        },
                        false,
                        None,
                    )?;
                    check_in_time(host, authorize, 0)?;
                    pane = Some(updated);
                } else {
                    pane = Some(p);
                }
            }

            if let Some(ref p) = pane {
                command = host.prepare_command_send(p, text, before_screen.as_deref());
            }
            let snapshot_top = pane
                .as_ref()
                .and_then(|p| p.scroll.as_ref())
                .map(|s| s.max_offset_from_bottom);
            let mut top: Option<i64> = None;
            if command.is_some()
                && before_screen.is_some()
                && let Some(snap) = snapshot_top
                && let Ok(Some(scroll)) = host.pane_scroll_info(pane_id)
                && scroll.max_offset_from_bottom == snap
            {
                top = Some(snap);
            }
            check_in_time(host, authorize, 0)?;

            // Native command-as-data route
            let route = match (&pane, &command) {
                (Some(_), Some(cmd)) => command_data_route(cmd, text),
                _ => None,
            };
            if let (Some(p), Some(cmd), Some(route)) = (pane.as_ref(), command.as_ref(), route) {
                let mut refused: Option<ComposerError> = None;
                let now_check = host.now_ms();
                let mut may_write = || {
                    if let Err(err) = authorize() {
                        refused = Some(err);
                        return false;
                    }
                    if now_check.saturating_sub(req.arrived_at) > deadline_ms {
                        refused = Some(ComposerError::herdr(
                            "submit_timeout",
                            "the message waited too long behind earlier input; nothing was typed",
                        ));
                        return false;
                    }
                    *write_started = true;
                    true
                };
                if let Some(via_data) = host.send_command_as_data(
                    p,
                    &route,
                    &mut may_write,
                    self.config.options.opencode_state_dir.as_deref(),
                ) {
                    host.bind_command_process(pane_id, Some(cmd), seen.as_ref(), Some(p));
                    let mut rec = cmd.clone();
                    if let Some(t) = top {
                        rec.top = Some(t);
                    }
                    let cmd_id = rec.id.clone();
                    host.note_submitted(pane_id, text, Some(rec), via_data.at);
                    if via_data.ran {
                        let ev_at = host.now_ms().max(via_data.at.saturating_add(1));
                        host.note_command_evidence(pane_id, &cmd_id, ev_at);
                    }
                    return Ok(SubmitOutcome::Sent);
                }
                if let Some(err) = refused {
                    return Err(err);
                }
                *write_started = false;
                check_in_time(host, authorize, 0)?;
            }

            // OpenCode skill attachment typing
            let mut skills: Vec<String> = Vec::new();
            if let Some(ref p) = pane {
                let (next_cmd, next_skills) = host.open_code_skills_to_type(
                    p,
                    command.take(),
                    text,
                    before_screen.as_deref(),
                    self.config.options.opencode_state_dir.as_deref(),
                );
                command = next_cmd;
                skills = next_skills;
            }
            check_in_time(host, authorize, 0)?;
            if req.agent_only
                && let Some(cmd) = command.take()
            {
                command = Some(host.skills_not_attached(cmd, &skills));
            }
            if let (Some(p), Some(cmd)) = (pane.as_ref(), command.as_ref())
                && !skills.is_empty()
                && !req.agent_only
            {
                let expected = pending_identity(p);
                let revalidate = |host: &mut dyn ComposerHost,
                                  authorize: &mut dyn FnMut() -> Result<(), ComposerError>|
                 -> Result<(), ComposerError> {
                    let current = host.pane_get(pane_id)?;
                    check_in_time(host, authorize, 0)?;
                    let now = pending_identity(&current);
                    if now.agent != expected.agent
                        || now.terminal_id != expected.terminal_id
                        || now.session != expected.session
                    {
                        return Err(ComposerError::herdr(
                            "pending_target_changed",
                            "The pane's terminal or agent session changed; nothing more was typed",
                        ));
                    }
                    if current.agent_status == AgentStatus::Blocked {
                        return Err(ComposerError::herdr(
                            "agent_blocked",
                            "The agent is waiting for an answer in the terminal",
                        ));
                    }
                    let screen = host.pane_read(
                        pane_id,
                        PaneReadSource::Detection,
                        PaneReadFormat::Text,
                        None,
                    )?;
                    if masked_prompt_at_any_width(&screen) {
                        return Err(ComposerError::herdr(
                            "agent_blocked",
                            "The terminal is waiting for masked input; answer it with the secret-input form first",
                        ));
                    }
                    check_in_time(host, authorize, 0)?;
                    Ok(())
                };
                revalidate(host, authorize)?;
                let mut typed = false;
                let mut refused: Option<ComposerError> = None;
                let now_for_guard = host.now_ms();
                let mut allowed = || {
                    if let Err(err) = authorize() {
                        refused = Some(err);
                        return false;
                    }
                    if now_for_guard.saturating_sub(req.arrived_at) > deadline_ms {
                        refused = Some(ComposerError::herdr(
                            "submit_timeout",
                            "the message waited too long behind earlier input; nothing was typed",
                        ));
                        return false;
                    }
                    true
                };
                host.bind_command_process(pane_id, Some(cmd), seen.as_ref(), Some(p));
                let typing_res = host.type_opencode_with_skills(
                    pane_id,
                    text,
                    &skills,
                    &mut allowed,
                    &mut typed,
                );
                match typing_res {
                    Ok(outcome) => {
                        host.sleep_ms(delay_ms);
                        if let Err(err) = revalidate(host, authorize) {
                            if !typed {
                                return Err(refused.unwrap_or(err));
                            }
                            *write_started = true;
                            if err.is_herdr_code("submit_changed") {
                                return Err(err);
                            }
                            return Err(ComposerError::herdr(
                                "submit_partial",
                                "Part of the message was typed into OpenCode's input, but sending was not confirmed. Your chat text stayed here. Check the terminal before sending again.",
                            ));
                        }
                        let sent_at = host.now_ms();
                        let enter = vec!["Enter".to_owned()];
                        let mut enter_guard = || authorize().is_ok();
                        if let Err(err) = host.pane_send_keys(pane_id, &enter, &mut enter_guard) {
                            *write_started = true;
                            if err.code == "submit_changed" {
                                return Err(ComposerError::Herdr(err));
                            }
                            return Err(ComposerError::herdr(
                                "submit_partial",
                                "Part of the message was typed into OpenCode's input, but sending was not confirmed. Your chat text stayed here. Check the terminal before sending again.",
                            ));
                        }
                        let mut final_cmd = host.skills_not_attached(cmd.clone(), &outcome.missed);
                        if let Some(t) = top {
                            final_cmd.top = Some(t);
                        }
                        host.note_submitted(pane_id, text, Some(final_cmd), sent_at);
                        return Ok(SubmitOutcome::Sent);
                    }
                    Err(err) => {
                        if !typed {
                            return Err(refused.unwrap_or(err));
                        }
                        *write_started = true;
                        if err.is_herdr_code("submit_changed") {
                            return Err(err);
                        }
                        return Err(ComposerError::herdr(
                            "submit_partial",
                            "Part of the message was typed into OpenCode's input, but sending was not confirmed. Your chat text stayed here. Check the terminal before sending again.",
                        ));
                    }
                }
            }

            // Codex text-as-data fast path
            if let Some(ref p) = pane
                && agent.as_deref() == Some("codex")
                && command.is_none()
                && req.clear_draft.is_none()
                && !req.send_anyway
                && codex_takes_as_data(text, &sent)
            {
                let mut refused: Option<ComposerError> = None;
                let now_check = host.now_ms();
                let mut guard = || {
                    if let Err(err) = authorize() {
                        refused = Some(err);
                        return false;
                    }
                    if now_check.saturating_sub(req.arrived_at) > deadline_ms {
                        refused = Some(ComposerError::herdr(
                            "submit_timeout",
                            "the message waited too long behind earlier input; nothing was typed",
                        ));
                        return false;
                    }
                    *write_started = true;
                    true
                };
                if let Some(via_data) = host.send_codex_text_as_data(p, text, &mut guard)
                    && via_data.started
                {
                    host.note_submitted(pane_id, text, None, via_data.at);
                    return Ok(SubmitOutcome::CodexTurnStarted {
                        turn_token: via_data.turn_token,
                    });
                }
                if let Some(err) = refused {
                    return Err(err);
                }
                *write_started = false;
                check_in_time(host, authorize, 0)?;
            }

            // Pre-write input box & picker checks
            let box_agent = match (&pane, &labelled_claude) {
                (Some(p), Some(roots)) if !is_claude => host.resolve_agent(p, Some(roots)),
                _ => agent.clone(),
            };
            if pane.is_some() && !is_claude && !req.send_anyway && reads_typed_draft(box_agent.as_deref()) {
                free_agent_input(
                    host,
                    pane_id,
                    box_agent.as_deref(),
                    identity.clone(),
                    box_agent.as_deref() == Some("codex"),
                )?;
                check_in_time(host, authorize, 0)?;
            } else if agent.as_deref() == Some("codex") {
                free_codex_input(host, pane_id)?;
            }
            if let Some(ref ag) = agent
                && (ag == "codex" || !is_screen_read_agent(ag))
            {
                picker_agent = Some(ag.clone());
                if ag != "codex" {
                    free_agent_picker(host, pane_id, ag)?;
                }
            }

            // Grok Send-now snapshot before prompt
            if req.send_now && agent.as_deref() == Some("grok") && pane.is_some() {
                let latest = host.pane_get(pane_id)?;
                check_in_time(host, authorize, 0)?;
                if host.resolve_agent(&latest, None).as_deref() == Some("grok") {
                    let screen = host.pane_read(
                        pane_id,
                        PaneReadSource::Detection,
                        PaneReadFormat::Text,
                        None,
                    )?;
                    check_in_time(host, authorize, 0)?;
                    grok_send_now = Some((
                        pending_identity(&latest),
                        GrokBeforeSend {
                            working: latest.agent_status == AgentStatus::Working,
                            queue: grok_queue(&screen),
                            echo: grok_echo(&screen),
                        },
                    ));
                }
            }

            // Primary agent.prompt attempt
            check_in_time(host, authorize, 0)?;
            if !req.send_anyway { host.check_draft_text(pane_id, agent.as_deref(), identity.as_ref(), None)?; }
            let sent_at = host.now_ms();
            let prompt_msg = close_mention(&sent);
            let mut refused: Option<ComposerError> = None;
            let mut may_type = || match authorize() {
                Ok(()) => {
                    *write_started = true;
                    true
                }
                Err(err) => {
                    refused = Some(err);
                    false
                }
            };
            let delivery = host.agent_prompt(pane_id, &prompt_msg, &mut may_type);
            host.bind_command_process(pane_id, command.as_ref(), seen.as_ref(), pane.as_ref());
            match delivery {
                Ok(()) => {
                    if let Some((ref target, ref before)) = grok_send_now {
                        let mut io = GrokConfirmIo {
                            host,
                            pane_id,
                            target,
                            arrived_at: req.arrived_at,
                            deadline_ms,
                            authorize: &mut || authorize(),
                            write_started,
                        };
                        send_grok_queued_now(&prompt_msg, before, delay_ms, &mut io).map_err(
                            |e| match e {
                                ReaderError::SubmitChanged(msg) => {
                                    ComposerError::herdr("submit_changed", msg)
                                }
                                other => ComposerError::herdr("submit_changed", other.to_string()),
                            },
                        )?;
                    }
                    let rec = command.take().map(|mut c| {
                        if let Some(t) = top {
                            c.top = Some(t);
                        }
                        c
                    });
                    host.note_submitted(pane_id, &sent, rec, sent_at);
                    return Ok(SubmitOutcome::Sent);
                }
                Err(err) => {
                    let comp_err = ComposerError::Herdr(err);
                    if refused_first_write(&comp_err) {
                        *write_started = false;
                    }
                    if comp_err.is_herdr_code("submit_changed") {
                        return Err(comp_err);
                    }
                    if let Some(ref_err) = refused {
                        return Err(ref_err);
                    }
                    if req.clear_draft.is_some() || req.send_anyway {
                        return Err(comp_err);
                    }
                    let code = comp_err.code().unwrap_or("");
                    if req.agent_only && (code == "agent_not_found" || code == "agent_not_ready") {
                        return Err(ComposerError::herdr("agent_not_ready", NO_AGENT_MESSAGE));
                    }
                    let queued_only = !req.agent_only
                        && code == "agent_blocked"
                        && blocked_only_by_codex_queue(host, pane_id)?;
                    if code != "agent_not_found" && code != "agent_not_ready" && !queued_only {
                        return Err(comp_err);
                    }
                }
            }
        }

        // Long single-line terminal input promotion to agent.prompt (#1174)
        if req.from_terminal && !sent_text.contains('\n') && utf16_len(&sent_text) > TYPED_LINE_MAX
        {
            check_in_time(host, authorize, 0)?;
            let sent_at = host.now_ms();
            let prompt_msg = close_mention(&sent_text);
            let mut refused: Option<ComposerError> = None;
            let mut may_type = || match authorize() {
                Ok(()) => {
                    *write_started = true;
                    true
                }
                Err(err) => {
                    refused = Some(err);
                    false
                }
            };
            match host.agent_prompt(pane_id, &prompt_msg, &mut may_type) {
                Ok(()) => {
                    host.note_submitted(pane_id, &sent_text, command.take(), sent_at);
                    return Ok(SubmitOutcome::Sent);
                }
                Err(err) => {
                    let comp_err = ComposerError::Herdr(err);
                    if refused_first_write(&comp_err) {
                        *write_started = false;
                    }
                    if let Some(ref_err) = refused {
                        return Err(ref_err);
                    }
                    let code = comp_err.code().unwrap_or("");
                    if !is_prompt_refused_code(code) {
                        return Err(comp_err);
                    }
                }
            }
        }

        // Guarded fallback paste + delayed Enter
        check_in_time(host, authorize, 0)?;
        let closed_payload = close_mention(payload);
        let shaped = mirror_input(&closed_payload, || -> Result<Option<String>, ()> {
            if host.terminal_attach() {
                Ok(None)
            } else {
                Ok(host.pane_agent_of(pane_id))
            }
        });
        let before_paste = match picker_agent.as_deref() {
            Some(ag) if ag != "codex" => Some(free_agent_picker(host, pane_id, ag)?),
            _ => None,
        };
        check_in_time(host, authorize, 0)?;

        let mut refused: Option<ComposerError> = None;
        let mut may_type = || match authorize() {
            Ok(()) => {
                *write_started = true;
                true
            }
            Err(err) => {
                refused = Some(err);
                false
            }
        };
        if let Err(err) = host.pane_send_text(pane_id, &shaped, &mut may_type) {
            let comp_err = ComposerError::Herdr(err);
            if refused_first_write(&comp_err) {
                *write_started = false;
            }
            return Err(refused.unwrap_or(comp_err));
        }

        host.sleep_ms(delay_ms);

        if let Some(ref ag) = picker_agent {
            let check_res = if ag == "codex" {
                free_codex_input(host, pane_id)
            } else {
                host.pane_read(
                    pane_id,
                    PaneReadSource::Detection,
                    PaneReadFormat::Text,
                    None,
                )
                .map_err(ComposerError::Herdr)
                .and_then(|screen| {
                    let waits_now = agent_picker_waits(ag, &screen);
                    let devin_echo_clears = ag == "devin"
                        && before_paste.as_deref().is_some_and(|bp| {
                            let stripped = without_echoed_devin_draft(bp, &screen, &sent_text);
                            !agent_picker_waits(ag, &stripped)
                        });
                    if waits_now && !devin_echo_clears {
                        Err(ComposerError::herdr("agent_blocked", AGENT_PICKER_MESSAGE))
                    } else {
                        Ok(())
                    }
                })
            };
            if let Err(err) = check_res {
                if err.is_herdr_like() {
                    return Err(ComposerError::herdr(
                        "submit_partial",
                        FALLBACK_ENTER_WITHHELD_MESSAGE,
                    ));
                }
                return Err(err);
            }
        }

        authorize()?;
        let sent_at = host.now_ms();
        let enter = vec!["Enter".to_owned()];
        let mut refused_enter: Option<ComposerError> = None;
        let mut may_type_enter = || match authorize() {
            Ok(()) => {
                *write_started = true;
                true
            }
            Err(err) => {
                refused_enter = Some(err);
                false
            }
        };
        if let Err(err) = host.pane_send_keys(pane_id, &enter, &mut may_type_enter) {
            return Err(refused_enter.unwrap_or(ComposerError::Herdr(err)));
        }

        if !req.from_terminal
            && let Some((ref target, ref before)) = grok_send_now
        {
            let prompt_msg = close_mention(&sent_text);
            let mut io = GrokConfirmIo {
                host,
                pane_id,
                target,
                arrived_at: req.arrived_at,
                deadline_ms,
                authorize: &mut || authorize(),
                write_started,
            };
            send_grok_queued_now(&prompt_msg, before, delay_ms, &mut io).map_err(|e| match e {
                ReaderError::SubmitChanged(msg) => ComposerError::herdr("submit_changed", msg),
                other => ComposerError::herdr("submit_changed", other.to_string()),
            })?;
        }

        host.note_submitted(pane_id, &sent_text, command.take(), sent_at);
        Ok(SubmitOutcome::Sent)
    }
}
