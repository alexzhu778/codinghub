# `ovis-session-core`

Narrow domain session core for **Ovis v0.5.16**, assembling the baseline Rust crates into a single `Send + Sync` facade (`SessionCore`) backed by a dedicated actor thread.

## Scope (7 Core Domains)

- **Approvals & Prompt Detection / Answering**: `ovis-prompt-detect`, `ovis-prompt-answer`, `ovis-approvals-hub` (with `approval_adapters()`), `ovis-approvals-codex`, `prompt_watch` (`PromptMonitor`, exact `prompt_watch_ended` error frame).
- **Pending Input Queue & Leases**: `ovis-pending-leases`, `ovis-pending-queue`, `pending-input`, `grok_queue` (busy queue, UUID v4 `command_key` dedup, discard, pane move, disconnect/observe hold).
- **Composer & Input Lane**: `ovis-core-composer-input` (`Submitter`, `InputLane`, `free_claude_box`, `claude_box_reads`, `free_agent_input`).
- **Status & Activity Hub**: `ovis-core-status` + `ovis-copilot-ops-and-skills` (`CopilotActivityBridge`).
- **Codex & Herdr Runtime Wiring**: `ovis-codex-live-reader`, `ovis-codex-session-store`, `ovis-herdr-layout`, `ovis-herdr-runtime-misc` (`HerdrCoreRuntime::capabilities()`), strictly limited to the 20 `STRICT_HERDR_METHODS` and 12 retained engines + `gemini`.
- **HTTP Pane & Seen Routes**: `/api/seen`, `/api/pane/prompt`, `/api/pane/prompt/answer`, `/api/pane/input`, `/api/pane/keys`, `/api/pane/model` (pure async `confirm_claude`), `/api/pane/turn/{cancel,release,cancel-children}` with `pane_lock_timeout` (`408`).
- **Browser Control & FAP Events**: `browser_control` (`BrowserControl`) and `fap_events` (`FapEvents`).

WebSocket connection-layer mechanics (`hello`, `features`/`snapshot` broadcast, `ping`/`pong`, `watch`/`unwatch`, `machine-events`, PTY `attach`/`detach`/`resize`/`pty-ack`, `conversation-watch`, `1008`/`4008` backpressure closes) live in the outer server (`codinghub-ovisd`) and sync state via `register_client`, `set_client_role`, `set_client_attached`, `set_client_present`, `on_client_disconnected`, and `pane_moved`.

## Quick Example

```rust
use ovis_session_core::traits::{STRICT_HERDR_METHODS, is_retained_engine, is_strict_herdr_method};

assert_eq!(STRICT_HERDR_METHODS.len(), 20);
assert!(is_strict_herdr_method("terminal.list"));
assert!(is_retained_engine("claude"));
assert!(is_retained_engine("gemini"));
assert!(!is_retained_engine("qwen"));
```
