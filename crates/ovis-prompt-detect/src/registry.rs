//! 9-engine dialog reader registry, interactive prompt parsing, and screen helpers.
//!
//! Assembles the full 9-engine registry (`agy`, `claude`, `codex`, `grok`, `kimi`, `omp`,
//! `opencode`, `pi`, `zcode`) in Ovis's exact reader priority order by combining
//! `ovis-dialogs-registry-records` with `ovis-dialogs-omp`, `ovis-dialogs-omp-form`, and
//! `ovis-dialogs-pi`. All unsupported engines (`omo`, `kiro`, `cmd`, `copilot`, `letta`,
//! `dsh`, `gjc`, `hermes`, `devin`, `muse`) are strictly pruned.

use std::sync::OnceLock;

use js_blank::{js_trim, js_trim_end};
use ovis_claude_history_artifacts::claude_input::claude_input_box_content;
use ovis_conversation_and_ledgers::codex_queue::queued_question_count;
use ovis_dialogs_core::shared::{
    cached_regex, clean_line, find_last_index, is_divider, public_prompt, strip_ansi, DialogReader,
    InteractivePrompt, ParsedPrompt,
};
use ovis_dialogs_omp::omp;
use ovis_dialogs_omp_form::omp_form;
use ovis_dialogs_pi::{pi, pi_ask, pi_ask_user, pi_questionnaire};
use ovis_dialogs_registry_records::live::parse_prompt_with_readers;
use ovis_dialogs_registry_records::registry::Registry;
use regex::Regex;

use crate::error::PromptDetectError;

/// Retained agent engines from the single source of truth (D-083: 12 engines + `gemini`).
pub const SUPPORTED_ENGINES: &[&str] = ovis_agent_rules::agent_identity::RETAINED_ENGINES;

/// Returns `true` if `engine` is one of the 9 supported engines.
#[must_use]
pub fn is_supported_engine(engine: &str) -> bool {
    SUPPORTED_ENGINES.contains(&engine)
}

/// Validates that `engine` is one of the 9 supported engines.
pub fn validate_supported_engine(engine: &str) -> Result<&'static str, PromptDetectError> {
    SUPPORTED_ENGINES
        .iter()
        .copied()
        .find(|&e| e == engine)
        .ok_or_else(|| PromptDetectError::UnsupportedEngine(engine.to_owned()))
}

/// Returns `true` if `agent` is either an unlabelled pane (`""`) or one of the 9 supported engines.
#[must_use]
pub fn is_allowed_agent_or_unlabelled(agent: &str) -> bool {
    agent.is_empty() || is_supported_engine(agent)
}

/// Builds a fresh full 9-engine [`Registry`] in Ovis's exact reader order:
/// `claude`, `codex`, `omp`, `omp-form`, `pi`, `pi-questionnaire`, `pi-ask`, `pi-ask-user`,
/// `opencode`, `agy`, `fallback`.
#[must_use]
pub fn full_registry() -> Registry {
    let mut extra: Vec<DialogReader> = Vec::new();
    extra.extend(omp::readers());
    extra.extend(omp_form::readers());
    extra.extend(pi::readers());
    extra.extend(pi_questionnaire::readers());
    extra.extend(pi_ask::readers());
    extra.extend(pi_ask_user::readers());
    extra.extend(ovis_devin_muse_pack::devin_dialog_readers());
    extra.extend(ovis_copilot_reader::readers());
    Registry::with_extra(&extra)
}

/// Returns a lazily initialized shared reference to the full 9-engine [`Registry`].
#[must_use]
pub fn default_registry() -> &'static Registry {
    static REGISTRY: OnceLock<Registry> = OnceLock::new();
    REGISTRY.get_or_init(full_registry)
}

/// Parses the active [`ParsedPrompt`] for `agent` from `screen` using the full 9-engine registry.
///
/// Pruned/unsupported engine names return `None`. An empty `agent` (`""`) represents an
/// unlabelled pane, matching Ovis `server/prompt.ts`.
#[must_use]
pub fn parse_prompt_full(
    agent: &str,
    screen: &str,
    sent: Option<&str>,
    working: bool,
) -> Option<ParsedPrompt> {
    if !is_allowed_agent_or_unlabelled(agent) {
        return None;
    }
    parse_prompt_with_readers(
        default_registry().all_readers(),
        agent,
        screen,
        sent,
        working,
    )
}

/// Parses the active public [`InteractivePrompt`] for `agent` from `screen`.
///
/// Mirrors `parseInteractivePrompt` in Ovis `server/prompt.ts` (pruned of OmO arguments).
#[must_use]
pub fn parse_interactive_prompt(
    agent: &str,
    screen: &str,
    sent: Option<&str>,
    working: bool,
) -> Option<InteractivePrompt> {
    parse_prompt_full(agent, screen, sent, working).map(|parsed| public_prompt(&parsed))
}

/// Returns `true` when Codex's collapsed question queue is shown above its main prompt with no
/// active open dialog or approval holding input.
///
/// Mirrors `codexQuestionsCollapsed` in Ovis `server/prompt.ts`.
#[must_use]
pub fn codex_questions_collapsed(screen: &str) -> bool {
    parse_prompt_full("codex", screen, None, false).is_none() && queued_question_count(screen) > 0
}

fn osc_re() -> Option<&'static Regex> {
    static RE: OnceLock<Option<Regex>> = OnceLock::new();
    cached_regex(&RE, r"\x1b\][^\x07\x1b]*(?:\x07|\x1b\\)")
}

/// Strips both ANSI CSI escape sequences and OSC sequences (`ESC ] ... BEL/ST`).
#[must_use]
pub fn strip_ansi_and_osc(text: &str) -> String {
    let no_csi = strip_ansi(text);
    match osc_re() {
        Some(re) => re.replace_all(&no_csi, "").into_owned(),
        None => no_csi,
    }
}

/// Normalizes a screen to plain text for viewport-vs-detection equality comparison
/// (`plain()` in Ovis `server/prompt.ts`).
#[must_use]
pub fn plain_screen(text: &str) -> String {
    let cleaned = strip_ansi_and_osc(text);
    let joined = cleaned
        .split('\n')
        .map(|line| {
            let without_cr = line.strip_suffix('\r').unwrap_or(line);
            js_trim_end(without_cr)
        })
        .collect::<Vec<_>>()
        .join("\n");
    js_trim_end(&joined).to_owned()
}

fn claude_numbered_cursor_re() -> Option<&'static Regex> {
    static RE: OnceLock<Option<Regex>> = OnceLock::new();
    cached_regex(&RE, r"^❯\s*\d+\.")
}

/// Whether Claude's own input box ends the screen: a `❯` or bash `!` row between the last two
/// rules, with at most 8 footer lines under them and no `❯` row in the footer.
///
/// Mirrors `claudeInputBoxEndsScreen` in Ovis `server/prompt.ts`.
#[must_use]
pub fn claude_input_box_ends_screen(screen: &str) -> bool {
    let stripped = strip_ansi(screen);
    let lines: Vec<&str> = stripped
        .split('\n')
        .map(|l| l.strip_suffix('\r').unwrap_or(l))
        .collect();
    let Some(bottom) = find_last_index(&lines, |line, _| is_divider(line)) else {
        return false;
    };
    let footer: Vec<String> = lines[bottom + 1..]
        .iter()
        .map(|line| clean_line(line))
        .filter(|line| !line.is_empty())
        .collect();
    if footer.len() > 8 || footer.iter().any(|line| line.starts_with('❯')) {
        return false;
    }
    let content = claude_input_box_content(screen).unwrap_or_default();
    let first_ok = content.starts_with('❯') || content.starts_with('!');
    let numbered_list = claude_numbered_cursor_re().is_some_and(|re| re.is_match(&content));
    first_ok && !numbered_list
}

fn pi_tabs_submit_re() -> Option<&'static Regex> {
    static RE: OnceLock<Option<Regex>> = OnceLock::new();
    cached_regex(&RE, r"(?m)^\s*←.*✓ Submit\s*→$")
}

fn claude_tabs_bar_re() -> Option<&'static Regex> {
    static RE: OnceLock<Option<Regex>> = OnceLock::new();
    cached_regex(
        &RE,
        r"(?m)^\s*\u{2190}\s+[\u{2610}\u{2612}\u{2611}\u{2714}].*\u{2192}\s*$",
    )
}

/// Returns `true` when `screen` shows a Pi multi-question tab bar requiring ANSI color verification.
#[must_use]
pub fn has_pi_tabs_bar(screen: &str, is_questionnaire: bool) -> bool {
    if is_questionnaire && (screen.contains('□') || screen.contains('■')) {
        return true;
    }
    pi_tabs_submit_re().is_some_and(|re| re.is_match(screen))
        && screen.contains("Enter to select · ↑/↓ to navigate")
}

/// Returns `true` when `screen` shows Claude's multi-question tab bar requiring ANSI color verification.
#[must_use]
pub fn has_claude_tabs_bar(screen: &str) -> bool {
    claude_tabs_bar_re().is_some_and(|re| re.is_match(screen))
}

/// Returns `true` when `screen` shows OMP's multi-question tab or review hint requiring ANSI colors.
#[must_use]
pub fn has_omp_tabs_hint(screen: &str) -> bool {
    ovis_dialogs_omp::omp::omp_tabs_hint_re().is_some_and(|re| re.is_match(screen))
        || ovis_dialogs_omp::omp::omp_review_hint_re().is_some_and(|re| re.is_match(screen))
}

/// Trims a pane id using JS whitespace rules and validates it is non-empty.
pub fn normalize_pane_id(raw: &str) -> Result<&str, PromptDetectError> {
    let trimmed = js_trim(raw);
    if trimmed.is_empty() {
        return Err(PromptDetectError::InvalidInput(
            "pane_id is required.".to_owned(),
        ));
    }
    Ok(trimmed)
}
