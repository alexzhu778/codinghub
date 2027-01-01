# `ovis-devin-muse-pack`

Pure-Rust port of Ovis's Devin CLI and Muse Code server modules (`devin.ts`, `devin-session.ts`, `dialogs/devin.ts`, `skills/devin.ts`, `skill-invocations/devin.ts`, `muse.ts`, `muse-store.ts`, and `dialogs/muse-record.ts`).

## Highlights

- **Zero C dependencies**: `DevinStore` + `MemoryDevinStore` replicate Devin's `sessions`, `message_nodes`, and `tool_call_state` SQLite schema (including recursive ancestry walk, `MAX_NODES = 5000`, `MAX_BYTES = 8 MiB`, `MAX_SAFE_INTEGER` validation, optional `cogs_json`, and revision/epoch cursor pagination).
- **Strict safety**: `#![forbid(unsafe_code)]`, zero panics/unwraps in library code, JS-compatible whitespace via `js-blank`, and `libc::O_*` Unix open flags.
- **Baseline reuse**: Reuses `js-blank`, `ovis-agent-rules`, `ovis-claude-transcript`, `ovis-conversation-and-ledgers`, `ovis-dialogs-core`, `ovis-dialogs-registry-records`, `ovis-herdr-client`, `ovis-herdr-layout`, `ovis-launch-process-utils`, and `ovis-skills-scanner`.

## Example

```rust
use ovis_devin_muse_pack::{
    DevinHistoryTracker, DevinMessageNodeRow, DevinPageOptions, DevinSessionRow,
    MemoryDevinStore, MuseResult, muse_result,
};

let mut store = MemoryDevinStore::new();
store.sessions.push(DevinSessionRow {
    id: "sess-1".to_string(),
    working_directory: "/repo".to_string(),
    main_chain_id: Some(1),
    hidden: 0,
    model: Some("devin-pro".to_string()),
    cogs_json: None,
});
store.message_nodes.push(DevinMessageNodeRow {
    session_id: "sess-1".to_string(),
    node_id: 1,
    parent_node_id: None,
    chat_message: Some(r#"{"role":"user","content":"Hello Devin"}"#.to_string()),
    created_at: 1_700_000_000,
});

let mut tracker = DevinHistoryTracker::new("doc-salt");
let page = tracker
    .read_conversation(&store, "sess-1", "/repo", &DevinPageOptions::default(), "/db")
    .unwrap();
assert_eq!(page.source, "devin-transcript");
assert_eq!(page.turns.len(), 1);
assert_eq!(
    muse_result(r#"{"output":"ok","exit_code":0}"#),
    MuseResult { text: "ok".to_string(), error: false }
);
```
