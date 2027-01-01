//! GitHub Copilot CLI approval/hook adapter (1:1 port of `server/approvals/copilot.ts`).
//!
//! Decoupled from `server/approvals/hub.ts` via a minimal [`ApprovalAdapter`] contract.

use std::fs::{self, DirBuilder, OpenOptions};
use std::io::{Read, Write};
use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use indexmap::IndexMap;
use js_blank::is_js_blank;
use ovis_approvals_ext::types::{
    ApprovalDecision, ApprovalRequest, HookCommand, meets_min_version,
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::error::OpsError;

/// The first Copilot CLI whose hooks from a `--plugin-dir` plugin were measured in its terminal UI.
pub const COPILOT_HOOK_MIN_VERSION: &str = "1.0.109";

/// Seconds Copilot waits on such a hook at most (its default is 30): the hub answers them at once.
pub const TOLD_TIMEOUT_S: u64 = 10;

/// The events in their VS Code compatible names, whose payload names its event (`hook_event_name`).
pub const COPILOT_HOOK_EVENTS: [&str; 4] =
    ["SessionStart", "UserPromptSubmit", "Stop", "SessionEnd"];

/// A turn reported by a Copilot hook (`UserPromptSubmit` or `Stop`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "turn", rename_all = "lowercase")]
pub enum CopilotTurnEvent {
    Began {
        prompt: Option<String>,
    },
    Ended {
        prompt: Option<String>,
        #[serde(skip_serializing_if = "Option::is_none")]
        transcript: Option<String>,
    },
}

/// A session lifecycle event reported by a Copilot hook (`SessionStart`, `UserPromptSubmit`, `Stop`, `SessionEnd`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum CopilotSessionEvent {
    Session { session: String },
    Ended { ended: String },
}

/// Minimal decoupled approval adapter contract mirroring `server/approvals/hub.ts::ApprovalAdapter`.
pub trait ApprovalAdapter {
    /// The agent kind it serves, as herdr names it.
    fn kind(&self) -> &'static str;

    /// Whether the hook only reports lifecycle/turns and never answers approvals.
    fn told_only(&self) -> bool {
        false
    }

    /// Whether this agent version supports the hook injected by [`Self::launch_args`].
    fn supports(&self, version: &str) -> bool;

    /// Builds launch arguments with the hook plugin mounted under `dir`.
    fn launch_args(
        &self,
        args: Option<&[String]>,
        hook: &HookCommand,
        dir: &Path,
    ) -> Result<Vec<String>, OpsError>;

    /// Converts a hook event into an approval card request, or `None` if not applicable.
    fn to_card(&self, event: &Value) -> Option<ApprovalRequest>;

    /// Extracts a turn lifecycle event from a hook payload.
    fn turn(&self, event: &Value) -> Option<CopilotTurnEvent>;

    /// Extracts a session lifecycle event from a hook payload.
    fn session(&self, event: &Value) -> Option<CopilotSessionEvent>;

    /// Maps a card option label to an approval decision, or `None`.
    fn decision(&self, label: &str) -> Option<ApprovalDecision>;

    /// Formats the hook's stdout answer for a decision.
    fn to_answer(&self, decision: Option<ApprovalDecision>) -> &'static str;
}

/// GitHub Copilot CLI's adapter to the approval hub (`copilotApprovals`).
#[derive(Debug, Clone, Copy, Default)]
pub struct CopilotApprovalAdapter;

/// Singleton instance matching `server/approvals/copilot.ts::copilotApprovals`.
pub const COPILOT_APPROVALS: CopilotApprovalAdapter = CopilotApprovalAdapter;

fn non_blank_text(value: Option<&Value>) -> Option<String> {
    let s = value?.as_str()?;
    if is_js_blank(s) {
        None
    } else {
        Some(s.to_string())
    }
}

struct ParsedEvent<'a> {
    name: Option<&'a str>,
    session: Option<String>,
    transcript: Option<String>,
}

fn event_of(event: &Value) -> Option<ParsedEvent<'_>> {
    let obj = event.as_object()?;
    Some(ParsedEvent {
        name: obj.get("hook_event_name").and_then(Value::as_str),
        session: non_blank_text(obj.get("session_id")),
        transcript: non_blank_text(obj.get("transcript_path")),
    })
}

static UUID_COUNTER: AtomicU64 = AtomicU64::new(1);

/// Generates a random RFC 4122 UUID v4 string without external dependencies.
pub(crate) fn generate_uuid_v4() -> String {
    let mut bytes = [0u8; 16];
    let filled = fs::File::open("/dev/urandom")
        .and_then(|mut f| f.read_exact(&mut bytes))
        .is_ok();
    if !filled {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let seq = UUID_COUNTER.fetch_add(1, Ordering::Relaxed) as u128;
        let mixed = nanos ^ (seq.wrapping_mul(0x9E37_79B9_7F4A_7C15));
        bytes = mixed.to_le_bytes();
    }
    bytes[6] = (bytes[6] & 0x0f) | 0x40;
    bytes[8] = (bytes[8] & 0x3f) | 0x80;
    format!(
        "{:02x}{:02x}{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}{:02x}{:02x}{:02x}{:02x}",
        bytes[0],
        bytes[1],
        bytes[2],
        bytes[3],
        bytes[4],
        bytes[5],
        bytes[6],
        bytes[7],
        bytes[8],
        bytes[9],
        bytes[10],
        bytes[11],
        bytes[12],
        bytes[13],
        bytes[14],
        bytes[15],
    )
}

fn create_dir_0700(path: &Path) -> Result<(), OpsError> {
    let mut builder = DirBuilder::new();
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        builder.mode(0o700);
    }
    builder.create(path).map_err(|source| OpsError::HookIo {
        path: path.to_path_buf(),
        source,
    })
}

fn write_exclusive_0600(path: &Path, bytes: &[u8]) -> Result<(), OpsError> {
    let mut opts = OpenOptions::new();
    opts.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
    }
    let mut file = opts.open(path).map_err(|source| OpsError::HookIo {
        path: path.to_path_buf(),
        source,
    })?;
    file.write_all(bytes).map_err(|source| OpsError::HookIo {
        path: path.to_path_buf(),
        source,
    })
}

impl CopilotApprovalAdapter {
    /// Creates a `--plugin-dir` with an explicit plugin ID (deterministic helper for tests and diff-testing).
    pub fn launch_args_with_id(
        &self,
        args: Option<&[String]>,
        hook: &HookCommand,
        dir: &Path,
        plugin_id: &str,
    ) -> Result<Vec<String>, OpsError> {
        let plugin = dir.join(format!("{plugin_id}.plugin"));
        create_dir_0700(&plugin)?;

        let plugin_json = json!({
            "name": "ovis-hooks",
            "version": "1.0.0",
            "description": "Tells Ovis the session and turns of a Copilot it started."
        });

        let told = vec![json!({
            "type": "command",
            "exec": hook.command,
            "args": hook.args,
            "timeoutSec": TOLD_TIMEOUT_S,
        })];

        let mut hooks_map: IndexMap<&str, Value> = IndexMap::new();
        for event in COPILOT_HOOK_EVENTS {
            hooks_map.insert(event, Value::Array(told.clone()));
        }
        let hooks_json = json!({
            "version": 1,
            "hooks": hooks_map,
        });

        let plugin_bytes = serde_json::to_vec(&plugin_json)?;
        write_exclusive_0600(&plugin.join("plugin.json"), &plugin_bytes)?;

        let hooks_bytes = serde_json::to_vec(&hooks_json)?;
        write_exclusive_0600(&plugin.join("hooks.json"), &hooks_bytes)?;

        let mut out = Vec::with_capacity(2 + args.map_or(0, <[String]>::len));
        out.push("--plugin-dir".to_string());
        out.push(plugin.to_string_lossy().into_owned());
        if let Some(extra) = args {
            out.extend(extra.iter().cloned());
        }
        Ok(out)
    }
}

impl ApprovalAdapter for CopilotApprovalAdapter {
    fn kind(&self) -> &'static str {
        "copilot"
    }

    fn told_only(&self) -> bool {
        true
    }

    fn supports(&self, version: &str) -> bool {
        meets_min_version(version, COPILOT_HOOK_MIN_VERSION)
            && version.split('.').next() == Some("1")
    }

    fn launch_args(
        &self,
        args: Option<&[String]>,
        hook: &HookCommand,
        dir: &Path,
    ) -> Result<Vec<String>, OpsError> {
        let id = generate_uuid_v4();
        self.launch_args_with_id(args, hook, dir, &id)
    }

    fn to_card(&self, _event: &Value) -> Option<ApprovalRequest> {
        None
    }

    fn turn(&self, event: &Value) -> Option<CopilotTurnEvent> {
        let input = event_of(event)?;
        match input.name {
            Some("UserPromptSubmit") => Some(CopilotTurnEvent::Began { prompt: None }),
            Some("Stop") => Some(CopilotTurnEvent::Ended {
                prompt: None,
                transcript: input.transcript,
            }),
            _ => None,
        }
    }

    fn session(&self, event: &Value) -> Option<CopilotSessionEvent> {
        let input = event_of(event)?;
        let session = input.session?;
        let name = input.name?;
        if name == "SessionEnd" {
            return Some(CopilotSessionEvent::Ended { ended: session });
        }
        if COPILOT_HOOK_EVENTS.contains(&name) {
            Some(CopilotSessionEvent::Session { session })
        } else {
            None
        }
    }

    fn decision(&self, _label: &str) -> Option<ApprovalDecision> {
        None
    }

    fn to_answer(&self, _decision: Option<ApprovalDecision>) -> &'static str {
        ""
    }
}
