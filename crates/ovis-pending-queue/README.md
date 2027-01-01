# `ovis-pending-queue`

Pending-message queue state, turn-gate delivery state machine, process birth-guard, agent-only rules, and delivery anchors (`server/core/pending.ts` Part 1).

Designed as the lower half of `core/pending.ts` that `ovis-pending-leases` aggregates to expose the full pending-delivery surface without duplicating types or host abstractions.

## Scope & Modules

- **`host`** — Injectable `PendingQueueHost` trait, `PendingLease`, `PendingOwner`, `PendingItem`, `SubmitReply`, `PendingQueueConfig`, and shared domain types.
- **`error`** — Strongly typed `PendingQueueError` (`thiserror`), `CodexOwnScreenRefusal`, `PendingWaitError`, and fault helpers (`pasted_not_sent_fault`, `target_changed_fault`, `agent_not_ready_fault`).
- **`agent_only`** — Foreground process recognition (`runs_agent_program`, `runs_other_program`, `agent_runs`, `process_name`, `without_escapes`) for the 12 retained engines (`agy`, `claude`, `codex`, `copilot`, `devin`, `grok`, `kimi`, `muse`, `omp`, `opencode`, `pi`, `zcode`) + `gemini`.
- **`birth_guard`** — Process start-timestamp and identity guards (`current_identity`, `same_start`, `still_in_front`, `no_masked_prompt`, `learn_identity`, `target_changed`, `launch_gone`, `pi_session`, `pin_pi_session`).
- **`codex_screen`** — Codex own-screen refusal logic (`codex_screen_refusal`, `HerdrBlockState`).
- **`delivery_anchors`** — Pi receipt reservation/matching (`PiReceiptTracker`) and Codex rollout delivery anchors & consumed replay (`CodexDeliveryTracker`).
- **`turn_gate`** — `pending_context`, `dispatch_pending_text`, `OmpStartTracker`, `DispatchRequest`, and `DispatchCallbacks`.
- **Re-exports** — `PendingInputs`, `PendingIdentity`, `PendingRecord`, `PendingRequestBook`, `same_pending_identity`, `same_process_birth`, and `FirstMessageAsk`.

## Quick Example

```rust
use ovis_herdr_client::PaneProcessInfoProcess;
use ovis_pending_queue::{
    HerdrBlockState, PendingIdentity, agent_runs, codex_screen_refusal, runs_agent_program,
    runs_other_program,
};

let codex = PaneProcessInfoProcess {
    pid: 41001,
    name: "codex".to_owned(),
    argv0: None,
    argv: Some(vec!["codex".to_owned()]),
    cmdline: None,
    cwd: None,
};
assert!(runs_agent_program(&codex, Some("codex")));
assert!(!runs_other_program(&codex, Some("codex")));

let mut id = PendingIdentity::new(Some("codex".to_owned()), "p1", None);
id.process_pid = Some(41001);
assert!(agent_runs(&id, true));

let rename_screen = "  Name thread\n› Type a name and press Enter\n  enter submit · esc back\n";
let err = codex_screen_refusal(rename_screen, None, false, HerdrBlockState::Rest);
assert!(err.as_ref().is_some_and(|e| e.code() == Some("agent_blocked")));
```
