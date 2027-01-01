# `ovis-codex-rollout-parser`

Layer 1 Rust port of `ovis/server/codex.ts` (Part 1, lines 1–1450) and `ovis/shared/patch.ts`.

## Scope

**What it does:**
- Streams and parses native Codex JSONL rollout logs into `ConversationTurn` / `ConversationPart` records (`CodexTranscriptParser`, `create_codex_transcript_parser`, `parse_codex_transcript`), including memory-citation stripping, tool-call/output pairing, `apply_patch` summaries, skill activity, and failure detection (`codex_call_failed`, `codex_output_text`).
- Normalizes Windows (`\\?\`, `\\?\UNC\`, drive-letter casing) and POSIX rollout/CWD paths (`without_verbatim_prefix`, `stored_cwds`, `directory_key`, `same_directory`, `stored_cwd_condition`, `rollout_inside_store`, `rollout_inside_store_with_style`, `rollout_thread`, `interactive_codex_rollout`, `codex_rollout_path`, `codex_peers_in`, `codex_home_in_ps_line`, `read_range`).
- Tracks unanswered `request_user_input_async` questions (`unanswered_codex_questions`), resolves paginated rollout history chains and tail slices (`codex_history_segments`, `codex_history_tail`, cache invalidation helpers), and detects turn-end state (`codex_turn_end`, `codex_last_turn_end`).

**What it does not do:**
- Does not open or query `state_5.sqlite` (handled by Layer 2, `ovis-codex-session-store`).
- Does not inspect live terminal screens or Herdr process trees (handled by Layer 3, `ovis-codex-live-reader`).

## Inputs, Outputs & Errors

- **Main inputs:** Raw JSONL rollout text (`&str`), `serde_json::Value` payloads, directory/rollout paths (`&Path`, `&str`), and `HerdrPane` slices.
- **Main outputs:** `Vec<ConversationTurn>`, `Option<CodexTurnEnd>`, `Vec<QueuedQuestion>`, `Vec<HistorySegment>`, `StoredCwdCondition`, and validated canonical `PathBuf`s.
- **Errors (`CodexRolloutError`):**
  - `Pending` — a `read_bound` file changed inode while reading (retryable).
  - `Io { path, source }` — filesystem I/O failure.
  - `HeaderTooLong { path, max_bytes }` — first line exceeded the 256 KiB header read cap.
  - `InvalidHeaderJson { path, source }` — first line was not valid JSON.
  - `NonRegularFile { path }` — target was a symlink, FIFO, or directory where a regular file was required.

## Prerequisites

- Rust 1.94+ (edition 2024), workspace baseline crates (`js-blank`, `ovis-agent-rules`, `ovis-claude-transcript`, `ovis-conversation-and-ledgers`, `ovis-pane-state`), and Unix `libc` flags (`O_NOFOLLOW`, `O_NONBLOCK`) on Unix targets.

## Minimal Example

```rust
use ovis_codex_rollout_parser::{
    CodexTurnEnd, codex_turn_end, parse_codex_transcript, stored_cwds,
};

let rollout = concat!(
    r#"{"type":"event_msg","timestamp":"2026-01-01T00:00:00Z","payload":{"type":"user_message","message":"Hi"}}"#, "\n",
    r#"{"type":"event_msg","timestamp":"2026-01-01T00:00:01Z","payload":{"type":"agent_message","message":"Hello!"}}"#, "\n",
    r#"{"type":"event_msg","timestamp":"2026-01-01T00:00:02Z","payload":{"type":"task_complete"}}"#, "\n",
);

let turns = parse_codex_transcript(rollout, 100);
assert_eq!(turns.len(), 2);
assert_eq!(codex_turn_end(rollout), Some(CodexTurnEnd::Answered));
assert_eq!(stored_cwds(r"d:\work"), [r"d:\work", r"\\?\d:\work"]);
```
