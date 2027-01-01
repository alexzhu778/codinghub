//! Codex own-screen refusal classification (`codexScreenRefusal` in `server/core/pending.ts`).

use std::sync::OnceLock;

use ovis_dialogs_core::codex::codex_own_screen_open;
use ovis_dialogs_registry_records::registry::waits as registry_waits;
use regex::Regex;

use crate::error::{CodexOwnScreenRefusal, PendingQueueError};

/// Card title used by Codex's startup update menu (`CODEX_UPDATE_MENU_TITLE`).
pub const CODEX_UPDATE_MENU_TITLE: &str = "Codex";

/// Whether Herdr currently reports Codex as blocked, at rest, or was not consulted (`"unknown"`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HerdrBlockState {
    Blocked,
    Rest,
    Unknown,
}

fn codex_folder_question_re() -> Option<&'static Regex> {
    static RE: OnceLock<Option<Regex>> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"(?i)^(?:Trust this folder\?|Do you trust the contents)").ok())
        .as_ref()
}

/// Classifies a Codex screen that holds input (`codexScreenRefusal` in `server/core/pending.ts`).
///
/// - The update menu (`card_title == Some("Codex")`) is always held as an unannounced screen
///   (`CodexOwnScreenRefusal`), regardless of Herdr's reported status.
/// - If `!codex_own_screen_open(screen)`, the composer has input (`None`).
/// - If `herdr == HerdrBlockState::Blocked`, returns a normal waiting-menu refusal so a future
///   status event drains the queue.
/// - If no card is parsed (`!has_card`) or `registry.waits("codex", screen)` is true (e.g.,
///   `/model` effort levels), returns `CodexOwnScreenRefusal`.
/// - If `herdr == HerdrBlockState::Rest` and the card title matches the folder-trust question
///   (which Herdr reports at rest on narrow panes), returns `CodexOwnScreenRefusal`; otherwise
///   returns a normal waiting-menu refusal.
#[must_use]
pub fn codex_screen_refusal(
    screen: &str,
    card_title: Option<&str>,
    has_card: bool,
    herdr: HerdrBlockState,
) -> Option<PendingQueueError> {
    if has_card && card_title == Some(CODEX_UPDATE_MENU_TITLE) {
        return Some(PendingQueueError::CodexOwnScreen(
            CodexOwnScreenRefusal::codex_default(),
        ));
    }
    if !codex_own_screen_open(screen) {
        return None;
    }
    let waiting = || {
        PendingQueueError::herdr(
            "agent_blocked",
            "The agent is waiting for an answer in the terminal",
        )
    };
    if herdr == HerdrBlockState::Blocked {
        return Some(waiting());
    }
    if !has_card || registry_waits("codex", screen) {
        return Some(PendingQueueError::CodexOwnScreen(
            CodexOwnScreenRefusal::codex_default(),
        ));
    }
    let is_folder_question =
        codex_folder_question_re().is_some_and(|re| re.is_match(card_title.unwrap_or("")));
    if herdr == HerdrBlockState::Rest && is_folder_question {
        Some(PendingQueueError::CodexOwnScreen(
            CodexOwnScreenRefusal::codex_default(),
        ))
    } else {
        Some(waiting())
    }
}
