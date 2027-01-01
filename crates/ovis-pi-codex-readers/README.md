# `ovis-pi-codex-readers`

1:1 Rust port of the Ovis `v0.5.16` Pi and Codex read-layer modules (`pi-tree`, `pi-delivery`, `pi-models`, `pi-questionnaire`, `codex-delivery`, `codex-turn-ends`, `codex-question`, `codex-session-labels`).

## Scope

### What it does
- **`pi_tree`**: Incrementally indexes append-only Pi JSONL session trees (`id`/`parentId`), coalesces active-branch byte segments, reads active-branch records, and counts abandoned turns/branches with the newest live `branch_summary`.
- **`pi_delivery`**: Captures stable Pi transcript delivery anchors, enforces per-owner receipt capacity (`PiReceiptCapacity`), normalizes paste text (`pi_record_text`), parses `/skill:` expansions, and reconciles Ovis-origin receipts against active-branch user records.
- **`pi_models`**: Resolves Pi model `contextWindow` values strictly from on-disk JSONC catalogs (`models.json`, `commandcode-models.json`, `models-store.json`) with `modelOverrides` and non-blocking regular-file reads.
- **`pi_questionnaire`**: Computes pending `questionnaire` tool calls on the active Pi branch with strict root-to-leaf ancestry verification.
- **`codex_delivery`**: Captures bound Codex rollout anchors and reconciles client-ID-tagged `UserMessage` `item_completed` events.
- **`codex_turn_ends`**: Tracks Codex pane turn endings across app-server status and bounded rollout reads, failure read-epochs, session changes, and pane ID moves (9-engine pruned).
- **`codex_question`**: Binds `codex-question` cards to pending `request_user_input` requests, checks closed state, and validates structured data answers.
- **`codex_session_labels`**: Parses Codex append-only JSONL session name indexes and builds/executes bounded `threads` table label queries (`name`, `legacyTitle`, `firstMessage`).

### What it does not do
- No network I/O, no subprocess spawning, no terminal keystroke injection, and no direct SQLite C bindings (callers supply a `CodexThreadsStore` implementation or use `InMemoryThreadsStore`).
- No built-in/remote Pi model registry fallback; only on-disk catalogs are consulted.
- Only the 9 retained engines (`agy`, `claude`, `codex`, `grok`, `kimi`, `omp`, `opencode`, `pi`, `zcode`) are modeled.

## Primary Inputs, Return Values & Preconditions

- **Inputs**: Injectable filesystem paths (`&Path`) to Pi/Codex JSONL transcripts or Pi catalog directories, JSONL lines, `ParsedPrompt`/`CodexAsk`/`PromptAnswer` structs, and trait implementations (`CodexTurnEndsDeps`, `CodexServedQuestionsBackend`, `CodexThreadsStore`).
- **Preconditions**:
  - Transcript files must be UTF-8 JSONL with `\n`-terminated records; paths must be non-empty.
  - All whitespace trimming follows ECMAScript 25-code-point rules (`js_blank`, excluding U+0085 NEL).
- **Return Values**: Strongly typed domain structs/enums wrapped in `Result<T, Error>` for fallible I/O, parsing, or store operations (`Ok(None)` indicates an authorized empty/unmatched state rather than a swallowed error).

## Error Types (`ovis_pi_codex_readers::Error`)

- `Error::Io { path, source }` — Filesystem or OS I/O failure.
- `Error::InvalidArgument(String)` — Empty path or invalid caller parameter.
- `Error::InvalidFormat(String)` — Malformed JSON, oversized entry identity/metadata, invalid schema, or non-regular file.
- `Error::BudgetExceeded(String)` — Entry count, record byte size, metadata retention, or catalog size limit exceeded.
- `Error::ReadPending(String)` — Bound file identity mismatch, concurrent file modification/truncation, or incomplete trailing record.
- `Error::CyclicBranch(String)` — Cycle detected in a Pi `parentId` chain.
- `Error::Upstream(String)` — Injected dependency or thread store error.

## Minimal Runnable Example

```rust
use ovis_pi_codex_readers::codex_session_labels::codex_indexed_names;
use ovis_pi_codex_readers::pi_delivery::pi_record_text;
use ovis_pi_codex_readers::pi_tree::PiIndexCache;
use std::fs;

let dir = std::env::temp_dir().join(format!("ovis-readme-example-{}", std::process::id()));
fs::create_dir_all(&dir)?;
let path = dir.join("session.jsonl");
let content = concat!(
    r#"{"type":"session","id":"sess-1"}"#, "\n",
    r#"{"type":"message","id":"u1","parentId":null,"message":{"role":"user","content":"hi"}}"#, "\n",
    r#"{"type":"message","id":"a1","parentId":"u1","message":{"role":"assistant","content":"hello"}}"#, "\n",
);
fs::write(&path, content)?;

let mut cache = PiIndexCache::new();
let segments = cache.branch_segments(&path, content.len() as u64, None)?.unwrap();
assert_eq!(segments.len(), 1);

assert_eq!(pi_record_text("hello\r\n\tworld\u{0007}  "), "hello\n    world");

let names = codex_indexed_names(&[
    r#"{"id":"AbC","thread_name":"First"}"#,
    r#"{"id":"abc","thread_name":"Latest"}"#,
]);
assert_eq!(names.get("abc").map(String::as_str), Some("Latest"));

let _ = fs::remove_dir_all(&dir);
# Ok::<(), Box<dyn std::error::Error>>(())
```
