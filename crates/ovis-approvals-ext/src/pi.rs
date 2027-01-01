//! Port of `server/approvals/pi.ts`.
//!
//! pi approval adapter: version gating (1.x from 1.4.0), session-level approval
//! label, extension JS glue, and session approval state model.

use crate::extension::{
    ALLOW_LABEL, DENY_LABEL, ExtensionApprovalAdapter, extension_approvals, permission_decision,
};
use crate::types::{ApprovalDecision, ApprovalRequest, meets_min_version};

/// Minimum pi version supported by the approval hook extension.
pub const PI_HOOK_MIN_VERSION: &str = "1.4.0";

/// Third dialog option allowing all subsequent bash commands in the same pi process.
pub const ALLOW_SESSION_LABEL: &str = "Allow all for this session";

/// Block reason returned to pi when the user declines a bash command.
pub const DECLINED_REASON: &str = "The user declined this command.";

/// Exact JavaScript glue embedded into pi's approval extension.
///
/// Byte-for-byte identical to `GLUE` in `server/approvals/pi.ts`.
pub const PI_GLUE: &str = r##"
export default function ovisApprovals(pi) {
  const on = createListener(pi);
  // Allow all for this session, of this process only
  let allowAll = false;
  for (const event of ["session_start", "agent_end", "model_select", "session_compact", "session_tree"]) on(event, tellContext);
  attachDeltaStream(on, (_event, ctx) => ctx?.mode === undefined || ctx.mode === "tui");
  pi.on("tool_call", async (event, ctx) => {
    const command = event?.input?.command;
    if (allowAll || event?.toolName !== "bash" || typeof command !== "string" || ctx?.mode !== "tui") return undefined;
    const closing = new AbortController();
    const signal = ctx.signal ? AbortSignal.any([closing.signal, ctx.signal]) : closing.signal;
    let decision;
    try {
      decision = await Promise.race([
        ctx.ui.select("Permission required: bash\n\nCommand: $ " + command, ["Allow once","Allow all for this session","Deny"], { signal })
          .then((choice) => choice === "Allow once" ? "allow" : choice === "Allow all for this session" ? "session" : "deny"),
        hubDecision({ tool: "bash", command, description: null }, signal),
      ]);
    } finally {
      closing.abort();
    }
    // only the answer that won: a dialog picked after the hub's answer allows nothing
    if (decision === "session") allowAll = true;
    return decision === "allow" || decision === "session" ? undefined : { block: true, reason: "The user declined this command." };
  });
}
"##;

/// Returns `true` if `version` is pi 1.x from 1.4.0 onward.
#[must_use]
pub fn pi_supports(version: &str) -> bool {
    meets_min_version(version, PI_HOOK_MIN_VERSION) && version.split('.').next() == Some("1")
}

/// Returns the pi approval adapter matching `pi.ts::piApprovals`.
#[must_use]
pub const fn pi_approvals() -> ExtensionApprovalAdapter {
    extension_approvals("pi", pi_supports, PI_GLUE)
        .with_decision(permission_decision)
        .with_context()
}

/// Returns `true` when pi's delta stream gate allows forwarding events.
#[must_use]
pub fn pi_is_main_stream(mode: Option<&str>) -> bool {
    mode.is_none() || mode == Some("tui")
}

/// Builds the dialog title shown by pi's extension for a bash command.
#[must_use]
pub fn pi_dialog_title(command: &str) -> String {
    format!("Permission required: bash\n\nCommand: $ {command}")
}

/// Returns the 3 dialog options presented by pi's extension.
#[must_use]
pub const fn pi_dialog_options() -> [&'static str; 3] {
    [ALLOW_LABEL, ALLOW_SESSION_LABEL, DENY_LABEL]
}

/// Outcome of a pi `tool_call` approval race.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PiToolCallOutcome {
    /// Allowed to proceed (`undefined` in pi's extension API).
    Proceed,
    /// Blocked with reason (`{ block: true, reason }` in pi's extension API).
    Block { reason: &'static str },
}

/// Winning choice from either the terminal dialog or the hub.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PiApprovalChoice {
    AllowOnce,
    AllowSession,
    Deny,
}

impl PiApprovalChoice {
    /// Maps a terminal dialog label (or `None` on Escape/abort) to a choice.
    #[must_use]
    pub fn from_dialog_label(label: Option<&str>) -> Self {
        match label {
            Some(l) if l == ALLOW_LABEL => Self::AllowOnce,
            Some(l) if l == ALLOW_SESSION_LABEL => Self::AllowSession,
            _ => Self::Deny,
        }
    }

    /// Maps a hub decision to a choice.
    #[must_use]
    pub const fn from_hub_decision(decision: ApprovalDecision) -> Self {
        match decision {
            ApprovalDecision::Allow => Self::AllowOnce,
            ApprovalDecision::Deny => Self::Deny,
        }
    }
}

/// Per-process session approval state mirroring `PI_GLUE`.
#[derive(Debug, Default)]
pub struct PiApprovalSession {
    allow_all: bool,
}

impl PiApprovalSession {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    #[must_use]
    pub fn allow_all(&self) -> bool {
        self.allow_all
    }

    /// Determines whether a `tool_call` should be held for approval.
    /// Returns `Some(ApprovalRequest)` if it must prompt/race, or `None` if it proceeds immediately.
    #[must_use]
    pub fn should_hold(
        &self,
        tool_name: &str,
        command: Option<&str>,
        mode: Option<&str>,
    ) -> Option<ApprovalRequest> {
        if self.allow_all || tool_name != "bash" || mode != Some("tui") {
            return None;
        }
        let cmd = command?;
        Some(ApprovalRequest {
            command: cmd.to_owned(),
            description: None,
        })
    }

    /// Applies the winning choice from the dialog/hub race and returns the `tool_call` result.
    pub fn apply_choice(&mut self, choice: PiApprovalChoice) -> PiToolCallOutcome {
        if choice == PiApprovalChoice::AllowSession {
            self.allow_all = true;
        }
        match choice {
            PiApprovalChoice::AllowOnce | PiApprovalChoice::AllowSession => {
                PiToolCallOutcome::Proceed
            }
            PiApprovalChoice::Deny => PiToolCallOutcome::Block {
                reason: DECLINED_REASON,
            },
        }
    }
}
