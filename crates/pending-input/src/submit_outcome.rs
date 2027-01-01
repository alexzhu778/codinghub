//! Minimal port of `shared/submit-outcome.ts` used by `server/pending-input.ts`.

/// Returns `true` when the submit refusal `code` guarantees nothing was typed into the terminal.
pub fn submit_not_typed(code: &str) -> bool {
    matches!(
        code,
        "agent_blocked"
            | "read_only"
            | "submit_timeout"
            | "agent_not_ready"
            | "pending_input_unsupported"
            | "invalid_delivery"
            | "invalid_submit_text"
            | "invalid_submit_id"
            | "pending_limit"
            | "pending_not_found"
            | "pending_busy"
            | "invalid_pending_action"
            | "pending_target_changed"
            | "first_message_launch_ended"
            | "pending_lease_lost"
            | "not_attached"
            | "input_not_ready"
            | "attach_held"
            | "pane_not_found"
            | "retired_submit_id"
            | "input_draft"
            | "rewind_dialog_open"
            | "held_input"
            | "not_transmitted"
            | "capabilities_unknown"
            | "agent_only_unsupported"
            | "pending_hold_unsupported"
    )
}
