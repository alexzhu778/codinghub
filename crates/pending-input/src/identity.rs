//! Port of `PendingIdentity`, `sameProcessBirth`, and `samePendingIdentity`
//! from `server/pending-input.ts`.

use serde::{Deserialize, Serialize};

/// Port of `PendingIdentity["piSession"]`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PiSession {
    pub path: String,
    pub file_identity: Option<String>,
}

/// Port of `PendingIdentity` in `server/pending-input.ts`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PendingIdentity {
    pub agent: Option<String>,
    pub terminal_id: String,
    pub session: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub process_pid: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub process_birth: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub omo_session: Option<String>,
    /// The session Claude's PID record names: it changes with `/clear` and `/resume`
    /// in the same process, hook or not.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub claude_session: Option<String>,
    /// Pi's extension-verified file when the backend does not report the session.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub pi_session: Option<PiSession>,
}

impl PendingIdentity {
    pub fn new(
        agent: Option<String>,
        terminal_id: impl Into<String>,
        session: Option<String>,
    ) -> Self {
        Self {
            agent,
            terminal_id: terminal_id.into(),
            session,
            process_pid: None,
            process_birth: None,
            omo_session: None,
            claude_session: None,
            pi_session: None,
        }
    }
}

/// Default Node.js-compatible platform string for the current compilation target.
pub fn current_platform() -> &'static str {
    match std::env::consts::OS {
        "macos" => "darwin",
        "windows" => "win32",
        other => other,
    }
}

/// Whether two reads of a process's start name the same process.
/// macOS (`"darwin"`) allows up to 1000ms difference; all other platforms require exact equality.
pub fn same_process_birth(before: i64, after: i64, platform: Option<&str>) -> bool {
    let platform = platform.unwrap_or(current_platform());
    if platform == "darwin" {
        (i128::from(before) - i128::from(after)).abs() <= 1000
    } else {
        before == after
    }
}

fn changed<T: PartialEq>(a: &Option<T>, b: &Option<T>) -> bool {
    match (a, b) {
        (Some(av), Some(bv)) => av != bv,
        _ => false,
    }
}

/// An identity learned after enqueue is not a replacement; only mutually known parts disagree.
/// A known start of the same PID that can no longer be read is no match either: the process
/// may have ended and another taken its PID.
///
/// Note: matching the TypeScript original, `pi_session` is intentionally not compared here.
pub fn same_pending_identity(
    before: &PendingIdentity,
    after: &PendingIdentity,
    platform: Option<&str>,
) -> bool {
    let birth_ok = match before.process_birth {
        None => true,
        Some(before_birth) => match after.process_birth {
            None => before.process_pid.is_none() || before.process_pid != after.process_pid,
            Some(after_birth) => same_process_birth(before_birth, after_birth, platform),
        },
    };
    before.agent == after.agent
        && before.terminal_id == after.terminal_id
        && !changed(&before.session, &after.session)
        && !changed(&before.omo_session, &after.omo_session)
        && !changed(&before.claude_session, &after.claude_session)
        && !changed(&before.process_pid, &after.process_pid)
        && birth_ok
}
