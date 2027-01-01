# ovis-herdr-adapter-core

Pure Rust port of Ovis `v0.5.16` `server/herdr-core/seen-label.ts` and `server/herdr-core/adapter.ts` Part 1.

## Scope

- **Does**:
  - Tracks per-terminal read watermarks and synchronizes `herdr.seen` labels (`SeenMarker`).
  - Parses herdr JSON-RPC frames and provides pure protocol, shell-quoting, and first-paint screen extraction helpers (`parse_request`, `start_shell_of`, `start_line`, `painted_screen`, `without_plain_trailing_spaces`, `alternate_screen_at`, `pane_id_of`, `herdr_code`).
  - Maintains `SessionLabeler`, `PanePlaces`, and `OpenCodeSessionTracker` state shared with `ovis-herdr-adapter-events`.
  - Dispatches all 31 herdr RPC command handlers (`AdapterCore::answer`) over injectable offline traits for `hc` RPC, filesystem, Git, process tables, clock, ACP registry, and OpenCode hooks, pruned strictly to the 9 supported engines (`agy`, `claude`, `codex`, `grok`, `kimi`, `omp`, `opencode`, `pi`, `zcode`).
- **Does not**:
  - Manage live Unix/named-pipe socket listeners or `events.subscribe` streaming (implemented in `ovis-herdr-adapter-events`).
  - Spawn real network connections or subprocesses by default.

## Inputs, Return Values & Errors

- **Inputs**: JSON request lines (`parse_request`) or `Request { id, method, params }`, raw `HcTerminal` records, first-paint strings, and trait-injected `AdapterHcClient` / `AdapterDeps`.
- **Return values**: `Reply::Result { result }` or `Reply::Error { error: ReplyError { code, message } }`, `Option<String>` for `painted_screen`, and `Result<bool, HcError>` for `SeenMarker`.
- **Errors**: Strongly typed `AdapterCoreError` (`Adapter`, `Hc`, `Layout`, `Worktree`, `Json`) mapping to stable wire codes (`invalid_params`, `pane_not_found`, `agent_not_found`, `agent_blocked`, `agent_pane_unsupported`, `agent_pane_busy`, `agent_start_failed`, `acp_prompt_required`, `input_draft`, `workspace_not_found`, `tab_not_found`, `split_not_found`, `worktree_*`, `unsupported`, `connect_failed`, `timeout`, `server_unavailable`, `internal`).

## Prerequisites

- Rust `1.94.1` (edition 2021), offline workspace dependencies from Baseline-006.

## Minimal Example

```rust
use ovis_herdr_adapter_core::{
    PAINT_CLEAR, PAINT_END, StartShell, painted_screen, parse_request, start_line,
};

let req = parse_request(r#"{"id":"1","method":"ping","params":{}}"#).expect("valid frame");
assert_eq!(req.method, "ping");

let line = start_line(StartShell::Posix, "claude", &["--resume", "s1"]).expect("quoted line");
assert!(line.starts_with('\u{0015}') && line.ends_with('\r'));

let paint = format!("{PAINT_CLEAR}hello   \n\x1b[31mred \x1b[0m  {PAINT_END}");
assert_eq!(
    painted_screen(&paint, 5).as_deref(),
    Some("hello\n\x1b[31mred \x1b[0m")
);
```
