# `ovis-codex-session-store`

Layer 2 of `ovis/server/codex.ts`: Codex thread store abstraction, screen-to-transcript matching, completed-turn footer correlation, and deterministic session binding state.

## What It Does
- **Store & Thread Index (`store`)**: Abstracts `state_5.sqlite` `threads` queries behind `CodexThreadStore`, provides a deterministic `MemoryCodexThreadStore`, and implements `StoreSnapshotGuard` for immutable-read change detection (`CodexSessionStoreError::StoreChanged`).
- **Screen/Transcript Matching (`matching`)**: Ports `matchCodexTranscript`, `footedTailTranscript`, `footedShortTranscript`, `matchShortCodexAnswers`, `matchCodexFirstExchange`, `titledThread`, `asCodexTitle`, `resumedThread`, footer/notice parsing, and Markdown shown-text rendering (`markdown`).
- **Session Binding & Fresh Sessions (`binding`)**: Manages bounded LRU pane bindings (`SessionBindingState`), peer disambiguation (`peers_first_exchanges`, `claim_from_peer_screens`), and unused fresh-session detection (`codex_fresh_session`).

## What It Does Not Do
- Does not embed or link SQLite C libraries; live SQLite adapters plug into `CodexThreadStore`.
- Does not spawn OS processes (`lsof`, `ps`), read `/proc`, or talk to `herdr` IPC (handled by Layer 3 `ovis-codex-live-reader`).

## Main Inputs & Outputs
- **Inputs**: Terminal screen snapshots (`&str`), rollout `Candidate` / `ShortCandidate` / `FirstExchangeCandidate` slices, `CodexThreadRecord` rows, and process `argv`/timestamp metadata.
- **Outputs**: Matched canonical rollout path (`Option<String>`), parsed `FootedAnswer` / `CodexExchange` / thread IDs, or fresh-session IDs (`unwritten:codex:<pane>:<key>`).

## Errors (`CodexSessionStoreError`)
- `StoreChanged(String)`: Underlying store moved, changed metadata, or gained WAL/SHM/journal side files during an immutable read.
- `StoreUnavailable(String)`: Store file could not be inspected or queried.
- `Io { path, source }`: Filesystem I/O failure.
- `Rollout(CodexRolloutError)`: Propagated Layer 1 rollout parser/path error.
- `InvalidInput(String)`: Invalid caller input.

## Prerequisites
- Rust 1.94+ (`edition = "2024"`), `#![forbid(unsafe_code)]`, workspace crates `ovis-codex-rollout-parser`, `ovis-pane-state`, `ovis-agent-rules`, `ovis-skills-scanner`, and `js-blank`.

## Minimal Example
```rust
use std::collections::{HashMap, HashSet};
use ovis_codex_session_store::{Candidate, match_codex_transcript, titled_thread};

let answer = "The implementation preserves request metadata and trace identifiers while masking sensitive values before recording responses.";
let rollout = format!(
    "{}\n",
    serde_json::json!({
        "type": "response_item",
        "payload": {
            "type": "message",
            "role": "assistant",
            "phase": "final_answer",
            "content": [{ "type": "output_text", "text": answer }]
        }
    })
);
let screen = format!("› Explain the implementation.\n\n• {answer}\n");
let matched = match_codex_transcript(
    &screen,
    &[Candidate { path: "own".into(), text: rollout }],
    &HashSet::new(),
    &HashMap::new(),
    false,
    None,
);
assert_eq!(matched.as_deref(), Some("own"));
assert_eq!(
    titled_thread(Some("⠋ 01a0c7a1-56d9-7e20-9f08-f7a2d973bc01 | repo")).as_deref(),
    Some("01a0c7a1-56d9-7e20-9f08-f7a2d973bc01"),
);
```
