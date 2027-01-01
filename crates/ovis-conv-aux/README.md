# `ovis-conv-aux`

Auxiliary conversation modules ported from `ovis/server/` for the 9 supported engines (`agy`, `claude`, `codex`, `grok`, `kimi`, `omp`, `opencode`, `pi`, `zcode`), with `#![forbid(unsafe_code)]`, zero network/subprocess I/O, and typed `ConvAuxError` errors.

## Modules

- `conversation_metadata` — Extracts model, effort, permission mode, and context usage from Claude, Codex, OMP, Pi, Kimi, Grok, and Agy transcripts.
- `conversation_monitor` — Watches transcript/store changes via 22-character SHA-256 signatures and notifies subscribers.
- `conversation_search` — Paginated case-insensitive substring search over visible user/assistant turns with page, match, and time budgets.
- `completion` — Tracks agent turn completion (`Working` → `Done`) across live observations, out-of-order snapshots, and daemon restarts.
- `finishes` — Monotonic per-pane finish counters with daemon epoch rotation and pane-move renumbering.
- `pane_context` — Resolves pane working directory, canonical agent, and cached version source.
- `pane_model` — HTTP-style `GET`/`POST` handler for inspecting and updating pane model/effort state.
- `command_data_send` — Routes Codex `/plan`, Codex chat turns, and OpenCode slash commands over structured data channels.
- `record_cards` — Resolves and settles fallback interactive dialog records for `grok` and `agy`.
- `skill_invocations` — Parses invoked skill names for `agy`, `claude`, `grok`, and `opencode`.

## Example

```rust
use ovis_conv_aux::completion::CompletionTracker;
use ovis_conv_aux::finishes::Finishes;
use ovis_pane_state::AgentStatus;

let mut tracker = CompletionTracker::new();
let mut finishes = Finishes::new(Box::new(|| Some("daemon-1".to_string())));

let s1 = tracker.observe("pane-1", AgentStatus::Working, Some("codex"), None);
assert_eq!(finishes.status("pane-1", s1).finish_id, 0);

let s2 = tracker.observe("pane-1", AgentStatus::Idle, Some("codex"), None);
assert_eq!(s2, AgentStatus::Done);
assert_eq!(finishes.status("pane-1", s2).finish_id, 1);
```
