# ovis-approvals-hub

Pure-Rust (`#![forbid(unsafe_code)]`) port of Ovis `v0.5.16` `server/approvals/{relay,hub,acp,claude,adapters}.ts`.

## What It Does / Does Not Do
- **Does**: AES-256-GCM + HMAC-SHA256 relay sealing/unsealing (wire-compatible with Node `node:crypto`), deterministic `ApprovalHub` launch/request/delta-stream/screen-binding state machine, ACP permission & question card formatting/answering (`acp_prompt`, `answer_acp_prompt`), Claude Code approval adapter (`ClaudeApprovals`), and the 9-engine-pruned adapter registry (`claude`, `pi`, `omp`).
- **Does Not**: Open live OS sockets or spawn subprocesses in core state transitions (all transport, clock, randomness, and callbacks are injectable), nor include pruned adapters (`cmd`, `copilot`, `omo`).

## Main Inputs, Return Values & Errors
- **Relay**: `seal` / `seal_with_iv` / `unseal` / `key_digest` / `line_object` / `is_nonce` / `is_pid`.
- **Hub**: `ApprovalHub::new(dir, adapters, options)` -> `launch_args`, `resume`, `accept_connection`, `on_socket_data`, `on_socket_close`, `hold`, `shown`, `holds`, `only_open`, `shows_only`, `answer`, `answer_question`, `settle`, `rebind`, `forget`, `stop`.
- **ACP**: `acp_card`, `acp_card_kinds`, `acp_prompt`, `answer_acp_prompt` (`QuestionRespondResult::{Answered, Changed, Invalid}`).
- **Errors**: `ApprovalHubError` (`Entropy`, `LineTooLarge`, `EventTooLarge`, `UntrustedHubDir`, `SocketPathTooLong`, `Io`, `Json`, `SettingsFile`, `StateDocument`, `Extension`).

## Prerequisites
- Rust `1.94.1` (edition 2021), workspace baseline crates from `基线-007`.

## Example

```rust
use ovis_approvals_hub::{
    ApprovalDecision, ApprovalDialog, ApprovalHub, ApprovalRequest, HubOptions,
    RelaySide, SimpleApprovalSource, approval_adapters, held_body, seal_with_iv,
    showable, unseal_str,
};
use std::sync::Arc;

// 1. Seal and unseal a relay payload deterministically
let nonce = "0123456789abcdef0123456789abcdef";
let iv = [7u8; 12];
let sealed = seal_with_iv("launch-key", RelaySide::Request, nonce, "{\"ok\":true}", Some(42), iv);
assert_eq!(
    unseal_str("launch-key", RelaySide::Request, nonce, &sealed, Some(42)).as_deref(),
    Some("{\"ok\":true}")
);

// 2. Hold a direct approval request and answer it against a matching dialog
let mut hub = ApprovalHub::new("/tmp/ovis-hub-doc-example", approval_adapters(), HubOptions::default());
let source = Arc::new(SimpleApprovalSource::new("codex", |label| match label {
    "Yes" => Some(ApprovalDecision::Allow),
    "No" => Some(ApprovalDecision::Deny),
    _ => None,
}));
let req = ApprovalRequest::simple("git status", Some("Check repo".into()));
assert!(showable(&held_body(&req.command, req.description.as_deref())));
let handle = hub.hold("p1", source, req, |_| {}).expect("held");
let dialog = ApprovalDialog::new(Some("git status".into()));
assert!(hub.holds("p1", &dialog, &handle.id));
let (answered, _) = hub.answer("p1", &dialog, &handle.id, ApprovalDecision::Allow);
assert!(answered);
```
