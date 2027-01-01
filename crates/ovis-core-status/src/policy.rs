//! Pure status policy helpers ported from `shared/notify-policy.ts` and `server/core/status.ts`.

use std::sync::OnceLock;

use js_blank::js_trim;
use regex::Regex;

use crate::types::{AgentStatus, PaneProcessInfo, is_supported_engine};

/// Returns `working` when a non-working, non-blocked pane still has background work running
/// (`alertStatus` in `shared/notify-policy.ts`).
#[must_use]
pub fn alert_status(status: &AgentStatus, background_work_runs: bool) -> AgentStatus {
    if background_work_runs && !matches!(status, AgentStatus::Working | AgentStatus::Blocked) {
        AgentStatus::Working
    } else {
        status.clone()
    }
}

/// Returns `true` when `status` is a rest state (`done`, `idle`, or `unknown`).
#[must_use]
pub fn at_rest(status: &AgentStatus) -> bool {
    matches!(
        status,
        AgentStatus::Done | AgentStatus::Idle | AgentStatus::Unknown
    )
}

/// Returns `true` when a Codex turn should be checked in its rollout (`codexTurnOver` in `status.ts`).
#[must_use]
pub fn codex_turn_over(status: &AgentStatus, reported_only: bool) -> bool {
    *status == AgentStatus::Done || (*status == AgentStatus::Unknown && reported_only)
}

/// Returns `true` when `agent` is one of the 12 retained dedicated engines plus `gemini`.
#[must_use]
pub fn is_retained_engine(agent: &str) -> bool {
    is_supported_engine(agent)
}

/// Converts [`ovis_pane_state::AgentStatus`] to [`pending_input::AgentStatus`].
#[must_use]
pub fn to_pending_status(status: &AgentStatus) -> pending_input::AgentStatus {
    match status {
        AgentStatus::Working => pending_input::AgentStatus::Working,
        AgentStatus::Blocked => pending_input::AgentStatus::Blocked,
        AgentStatus::Idle => pending_input::AgentStatus::Idle,
        AgentStatus::Done => pending_input::AgentStatus::Done,
        AgentStatus::Unknown | AgentStatus::Other(_) => pending_input::AgentStatus::Unknown,
    }
}

/// Checks whether a pane's foreground process list shows only the login/interactive shell alone
/// (`shellAlone` in `server/core/status.ts:1468-1473`).
///
/// Returns `Some(shell_pid)` if the shell is alone in the foreground, or `None` otherwise.
#[must_use]
pub fn shell_alone(info: Option<&PaneProcessInfo>) -> Option<u32> {
    static SHELL_RE: OnceLock<Option<Regex>> = OnceLock::new();
    let info = info?;
    let shell_pid = info.shell_pid?;
    if info.foreground_processes.len() != 1 {
        return None;
    }
    let front = info.foreground_processes.first()?;
    if front.pid != shell_pid {
        return None;
    }
    let re = SHELL_RE
        .get_or_init(|| {
            Regex::new(r"(?:^|/)-?(?:sh|bash|dash|zsh|fish|ksh|mksh|csh|tcsh|ash|nu)$").ok()
        })
        .as_ref()?;
    let cmd0 = front
        .argv
        .first()
        .map(String::as_str)
        .or(front.argv0.as_deref())
        .unwrap_or(front.name.as_str());
    if re.is_match(&front.name) && re.is_match(cmd0) {
        Some(shell_pid)
    } else {
        None
    }
}

/// Validates a non-blank pane identifier using ECMAScript whitespace rules (`js_blank`).
#[must_use]
pub fn is_valid_pane_id(pane_id: &str) -> bool {
    !js_trim(pane_id).is_empty()
}
