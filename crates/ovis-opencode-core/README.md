# `ovis-opencode-core`

Pure-Rust 1:1 port of the 3 OpenCode core modules from Ovis `v0.5.16` (`server/opencode.ts`, `server/opencode-native.ts`, `server/opencode-prompt.ts`), strictly scoped to the 9 retained engines (`agy`, `claude`, `codex`, `grok`, `kimi`, `omp`, `opencode`, `pi`, `zcode`).

## What It Does / Does Not Do

- **Does**:
  - **`opencode` + `store`**: Resolves OpenCode database paths, parses CLI tabs config (JSONC), matches terminal titles (`OC | ...`), detects fresh sessions, folds v2/v1 records into `ConversationTurn`s, pages sessions with byte/prompt caps and incremental cursors, and resolves tool outputs and inline/blob images via injectable `OpenCodeStore` / `OpenCodeStoreProvider` traits.
  - **`opencode_native`**: Tracks verified OpenCode panes, manages SSE-style event stream lifecycle and holds, translates OpenCode events into `ConversationDeltaEvent`s, caches slash-command/skill catalogs, matches prompt texts, and coordinates native command watches via an injectable `OpenCodeNativeBackend` trait.
  - **`opencode_prompt`**: Manages per-pane `OpenCodePromptState` (LRU + TTL pruning, out-of-order snapshot reconciliation), builds form/permission cards using `ovis_dialogs_core` public types, and validates/applies form answers and permission decisions.
- **Does Not**:
  - Open real SQLite C libraries, access the network, spawn external host processes, or hardcode filesystem paths. All I/O, storage, HTTP, and process inspection are injected by the caller.

## Primary Inputs & Return Values

| Area | Primary Inputs | Return Values |
| :--- | :--- | :--- |
| Session & Store (`opencode`) | Env map + `home`, `HerdrPane`, `OpenCodeStoreProvider`, `session_id`, `OpencodePage` | `Option<String>`, `OpencodeAnswer` (`Page`, `Changed`, `Unavailable`), `Vec<ConversationTurn>`, `DecodedImage` |
| Native Runtime (`opencode_native`) | `OpenCodeNativeBackend`, `HerdrPane`, `OpenCodeEvent`, `PromptPiece` slice, `OpenCodeCatalog` | `OpenCodeNativeState`, `Option<ConversationDeltaEvent>`, `Vec<SlashCommand>`, `SkillsToTypeResult`, `WatchHandle` |
| Prompt State & Cards (`opencode_prompt`) | `pane_id`, `session_id`, `now_ms`, `OpenCodeFormInfo`, `OpenCodePermissionRequest`, `PromptAnswer` | `OpenCodePromptEntry`, `InteractivePrompt`, `Result<FormAnswerOutcome, OpenCodeError>` |

## Error List (`OpenCodeError`)

- `InvalidSessionId(String)` / `InvalidMessageId(String)` / `InvalidRef(String)` — ID or tool/image ref failed format validation.
- `UnsupportedEngine(String)` — Engine is outside the 9 supported engines.
- `StoreUnavailable(String)` / `StoreBusy(String)` / `StoreQuery(String)` — Missing/corrupt store, lock timeout, or query failure.
- `SessionNotFound(String)` / `HistoryChanged` / `InvalidCursor(String)` — Missing session or stale/invalid pagination cursor.
- `ServiceUnavailable(String)` / `ServiceHttp { status, message }` / `ReplyUnconfirmed(String)` — Background service unreachable, non-2xx HTTP response, or unconfirmed reply timeout.
- `PromptChanged(String)` / `InvalidAnswer(String)` — Prompt/form mutated before answer or invalid step/selection payload.
- `HostRpc(String)` / `Io(std::io::Error)` / `Json(serde_json::Error)` — Host RPC, I/O, or JSON failure.

## Preconditions

- Provide injectable `env`/`home` maps and trait implementations (`OpenCodeStoreProvider`, `OpenCodeNativeBackend`, `FreshSessionHost`) in production; use `MemoryStoreRegistry` / `MemoryOpenCodeStore` for in-memory testing.
- Pass valid `ses_*` / `msg_*` identifiers and monotonic millisecond timestamps (`now_ms`) to stateful APIs.

## Minimal Runnable Example

```rust
use std::collections::HashMap;
use ovis_opencode_core::{
    opencode_database_path, opencode_record_inline, opencode_terminal_title, opencode_turns,
    validate_supported_engine, OpenCodePromptState,
};
use serde_json::json;

assert_eq!(validate_supported_engine("opencode").ok(), Some("opencode"));

let mut env = HashMap::new();
env.insert("XDG_DATA_HOME".to_string(), "/tmp/data".to_string());
assert_eq!(
    opencode_database_path(&env, "/home/user").as_deref(),
    Some("/tmp/data/opencode/opencode.db")
);

let user_data = json!({ "time": { "created": 1_791_363_600_000_i64 }, "text": "Hello" })
    .as_object()
    .cloned()
    .unwrap_or_default();
let asst_data = json!({
    "time": { "created": 1_791_363_601_000_i64, "completed": 1_791_363_602_000_i64 },
    "content": [{ "type": "text", "text": "Hi there!" }],
    "finish": "stop"
})
.as_object()
.cloned()
.unwrap_or_default();

let turns = opencode_turns(&[
    opencode_record_inline("msg_1", "user", &user_data),
    opencode_record_inline("msg_2", "assistant", &asst_data),
]);
assert_eq!(turns.len(), 2);
assert_eq!(opencode_terminal_title("Short"), "OC | Short");

let mut prompt_state = OpenCodePromptState::new();
let entry = prompt_state.begin("pane_1", "ses_abc123", 1_000);
assert_eq!(entry.session_id, "ses_abc123");
```
