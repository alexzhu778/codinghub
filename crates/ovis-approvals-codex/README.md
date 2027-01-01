# ovis-approvals-codex

Pure-Rust (`#![forbid(unsafe_code)]`) port of Ovis `v0.5.16` `server/approvals/codex.ts`.

## What It Does / Does Not Do
- **Does**: Codex app-server version gating (`0.169.0 <= v < 0.175.0`), POSIX shell unwrapping (`shell_script`), approval card formatting (`codex_card`), strict whitelist decision matching (`codex_decision`) and JSON-RPC answer encoding (`codex_answer`), CLI argument splitting (`server_args`, `codex_resume_argv`), POSIX launcher script generation (`launcher_script`), Unix socket/folder ownership trust checks (`server_socket`, `private_chain`, `launch_folder`, `private_folder`), deterministic sans-IO `CodexConnection` state machine (threads, turns, approvals via `ApprovalHub::hold`, questions, settings, models, `/plan`, `steer`, `start_turn`, `conversations`), and multi-pane `CodexServers` lifecycle management.
- **Does Not**: Open live WebSocket connections, spawn real `codex` subprocesses, or run OS file watchers (filesystem, clock, and callbacks are injectable traits for deterministic offline execution).

## Main Inputs, Return Values & Errors
- **Protocol**: `supports_codex_server`, `shell_script`, `codex_card`, `codex_answer`, `codex_decision`, `server_args`, `codex_resume_argv`, `launcher_script`.
- **FS Trust**: `private_chain`, `server_socket`, `launch_folder`, `private_folder` (plus `*_with_fs` for injected `CodexFs`).
- **State Machine**: `CodexConnection` (`on_open`, `receive`, `status`, `questions`, `waits_on_none`, `answer`, `observe`, `begin_plan`, `begin_model_state`, `begin_change_settings`, `begin_steer`, `begin_start_turn`, `begin_conversations`, `close`) and `CodexServers` (`launch`, `poll_socket`, `rebind`, `forget`, `abandon`, `stop`).
- **Errors**: `CodexApprovalsError` (`Io`, `Json`, `ShellQuote`, `InvalidSocketPath`, `UntrustedFolder`, `UnsupportedVersion`, `UnsupportedArgs`, `UnsupportedMethod`, `InvalidDecision`, `ConnectionClosed`, `NotFound`).

## Prerequisites
- Rust `1.94.1` (edition 2021), `ovis-approvals-hub`, and workspace baseline crates from `基线-007`.

## Example

```rust
use ovis_approvals_codex::{
    codex_answer, codex_card, codex_decision, codex_resume_argv, shell_script,
    supports_codex_server,
};
use ovis_approvals_hub::ApprovalDecision;
use serde_json::json;

assert!(supports_codex_server("0.171.0"));
assert!(!supports_codex_server("0.175.0"));
assert_eq!(shell_script("/bin/bash -lc 'ls -la'"), "ls -la");
assert_eq!(codex_decision("Yes, proceed (y)"), Some(ApprovalDecision::Allow));
assert_eq!(codex_decision("Yes, grant these permissions for this session (s)"), None);

let params = json!({ "command": "/bin/bash -lc 'ls -la'", "cwd": "/tmp/work" });
let card = codex_card("item/commandExecution/requestApproval", &params, None).expect("card");
assert_eq!(card.command, "ls -la");
assert_eq!(card.dialog.as_deref(), Some("command"));
assert_eq!(
    codex_answer("item/commandExecution/requestApproval", &params, ApprovalDecision::Deny),
    Some(serde_json::from_value(json!({ "decision": "cancel" })).expect("map"))
);

let argv: Vec<String> = ["codex", "--model", "gpt-6", "--remote", "unix:///tmp/c.sock"]
    .into_iter().map(String::from).collect();
let resume = codex_resume_argv(&argv, "01A210A7-62BD-79A2-9C7B-0C09D625D336").expect("resume");
assert_eq!(resume, vec!["codex", "resume", "--model", "gpt-6", "01a210a7-62bd-79a2-9c7b-0c09d625d336"]);
```
