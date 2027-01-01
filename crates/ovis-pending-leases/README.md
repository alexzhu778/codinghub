# `ovis-pending-leases`

Pending-delivery controller, send-lease lifecycle, left-lease & identity-race protection, AGY immediate send-now, OMP startup report waiting, Grok queue coordination, OpenCode skill-attach delivery, Pi/Codex receipt reservation & consumption, and `submit` / `pending-action` frame handling (`server/core/pending.ts` Part 2).

Aggregates and re-exports `ovis-pending-queue` to provide the complete `core/pending.ts` public API surface (strictly scoped to the 12 retained engines `agy`, `claude`, `codex`, `copilot`, `devin`, `grok`, `kimi`, `muse`, `omp`, `opencode`, `pi`, `zcode` + `gemini`; `omo-holder` pruned).

## Scope & Modules

- **`controller`** — `PendingController` facade (`handle_submit`, `handle_pending_action`, `drain_pending`, `hold_pending`, `hold_pending_pane`, `move_pending_pane`, `ask_first_message`, `queue_first_message`, `attached`, `close_connection`, `step_omp_wait`, `step_claude_dialog_wait`, `reconcile_pi_deliveries`, `reconcile_codex_deliveries`).
- **`host`** — Injectable `PendingLeasesHost` trait, `LeaseTable` (generation-stamped per-client/pane send leases and `authorize`), and `ControllerHost` adapter bridging `PendingQueueHost`.
- **`frames`** — Typed `SubmitFrame`, `PendingActionFrame`, `PendingActionKind`, `PendingServerFrame`, `DeliveryMode`, and frame validators (`validate_submit_frame`, `validate_pending_action_frame`, `is_valid_command_key`, `is_valid_receipt_resume_id`).
- **`receipts`** — `ReceiptLedger` for command-key deduplication, post-disconnect `Held` receipt reload, pane-move receipt transfer, and monotonic-elapsed sent-receipt retention.
- **`first_message`** — `FirstMessageTracker` and `FirstMessageAskId` tracking create-request attendance across pane creation, observe-mode toggles, detachment, revocation, and pane-gone races.
- **`waits`** — `WaitTracker` managing deterministic OMP startup report polling and Claude dialog close waits.
- **Re-exports** — Full `ovis-pending-queue` surface (`PendingInputs`, `PendingIdentity`, `PendingMessage`, `PendingState`, `PendingLease`, `PendingOwner`, `Fault`, `PiReceiptTracker`, `CodexDeliveryTracker`, `OmpStartTracker`, `pending_context`, `dispatch_pending_text`, and more).

## Quick Example

```rust
use ovis_pending_leases::{
    DeliveryMode, PendingActionFrame, PendingActionKind, SubmitFrame,
    is_valid_command_key, validate_pending_action_frame, validate_submit_frame,
};

let submit = SubmitFrame::new(1, "p1", "run tests", "run tests\r", Some(DeliveryMode::Queue));
assert_eq!(validate_submit_frame(&submit).unwrap(), DeliveryMode::Queue);

let action = PendingActionFrame::new(2, "p1", "msg-1", PendingActionKind::Steer);
assert!(validate_pending_action_frame(&action).is_ok());
assert!(is_valid_command_key("11111111-1111-4111-8111-111111111111"));
assert!(!is_valid_command_key("not-a-uuid"));
```
