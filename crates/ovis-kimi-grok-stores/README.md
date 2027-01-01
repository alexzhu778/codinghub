# `ovis-kimi-grok-stores`

1:1 Rust port of 4 Ovis `v0.5.16` server modules (`kimi.ts`, `grok-store.ts`, `sqlite-snapshot.ts`, `transcript-turns.ts`), scoped strictly to the 9 supported engines (`agy`, `claude`, `codex`, `grok`, `kimi`, `omp`, `opencode`, `pi`, `zcode`).

## What It Does / Does Not Do

- **Does**:
  - `kimi`: Parses Kimi Code `wire.jsonl` logs into `ConversationTurn`s, tracks `/undo` byte intervals (`follow_kimi_undo`), reads bounded tool output with `open_bound` protection (`kimi_tool_output`), and proves pane-to-session bindings via live locks, Linux `/proc/<pid>/fd`, Windows process tables, and MD5-keyed input history (`KimiStore`).
  - `grok_store`: Validates Grok executables, filters Herdr foreground processes, parses `lsof -FfDin` evidence, inspects held `events.jsonl` descriptors, reads bounded `active_sessions.json`, and resolves `updates.jsonl` transcripts by proof.
  - `sqlite_snapshot`: Safely reads live SQLite databases via immutable in-place open or bounded mode-`0600` private WAL copies with RAII temp cleanup, git-style 2000 ms settled caching, and pre/post-read mutation verification through an injectable `SqliteOpener` trait.
  - `transcript_turns`: Extracts turn-opening offsets (`opens_turn`, `turn_starts`) for the 9-engine stream sources (`agy`, `claude`, `codex`, `grok`, `kimi`, `omp`, `pi`) and tracks Claude `/rewind` branches (`follow_claude_branch`, `claude_forks`).
- **Does Not**:
  - Spawn external processes (`lsof`, `powershell`), access the network, link native C SQLite libraries, or use `unsafe` code.
  - Support pruned non-9 engines (`copilot`, `letta`, `muse`, `gjc`, `omo`, `cmd`, `hermes`, `devin`, etc.) — these return `StoreError::UnsupportedEngine`.

## Inputs, Return Values & Preconditions

- **Inputs**: UTF-8 JSONL transcript text/bytes, absolute filesystem paths (`home`, `db_path`, injectable `proc_root`/`temp_root`), `PaneProcessInfo` from `ovis-herdr-client`, `ProcessRow` slices, and injectable `ProcessIdentity` / `GrokSystem` / `SqliteOpener` traits.
- **Return Values**: `Vec<ConversationTurn>`, `Vec<usize>` byte offsets, `TurnOpen` (`No | Yes | Inline`), `Result<Option<PathBuf>, StoreError>`, `Result<T, StoreError>`.
- **Preconditions**: Store roots (`home`) and `db_path` must be absolute canonical paths; `sqlite_snapshot` requires regular non-symlink files within `max_bytes`; all callers must handle `StoreError` variants explicitly.

## Error List (`StoreError`)

- `InvalidArgument(String)`: Empty/relative path, zero/unsafe PID, invalid session ID, or encoding error.
- `UnsupportedEngine(String)`: Non-9-engine stream source or agent name.
- `InvalidFormat(String)`: Malformed JSON, truncated/invalid `lsof` listing, oversized store/registry, or held-file integrity violation.
- `SnapshotUnavailable(String)`: Symlink, non-file, size > `max_bytes`, concurrent file/side-file mutation, or opener failure.
- `AmbiguousSession(String)`: Duplicate session ID across groups or tied `opened_at` timestamps.
- `OpenBound(OpenBoundError)`: Bound-file identity mismatch (e.g., directory swap around open).
- `Io { path, source }`: Filesystem I/O failure.
- `DatabaseRead(String)`: Injected `SqliteOpener` / reader callback error.

## Minimal Copy-Paste Example

Verified by `cargo +1.94.1 test --doc -p ovis-kimi-grok-stores`:

```rust
use ovis_kimi_grok_stores::grok_store::is_grok_executable;
use ovis_kimi_grok_stores::kimi::parse_kimi_transcript;
use ovis_kimi_grok_stores::transcript_turns::{
    PromptChain, StreamSource, turn_starts, turn_starts_for_source,
};

let wire = concat!(
    r#"{"type":"context.append_message","message":{"role":"user","content":"Hello"}}"#, "\n",
    r#"{"type":"context.append_loop_event","event":{"type":"content.part","part":{"type":"text","text":"Hi!"}},"time":1793439031000}"#, "\n"
);
let turns = parse_kimi_transcript(wire);
assert_eq!(turns.len(), 2);
assert_eq!(turns[0].role, "user");
assert_eq!(turns[1].role, "assistant");

let mut chain = PromptChain::default();
let starts = turn_starts(wire.as_bytes(), StreamSource::KimiTranscript, &mut chain, None);
assert_eq!(starts, vec![0]);
assert!(turn_starts_for_source(wire.as_bytes(), "copilot-transcript", &mut chain, None).is_err());
assert!(is_grok_executable("/usr/local/bin/grok-1.0.52-linux-x86_64"));
```
