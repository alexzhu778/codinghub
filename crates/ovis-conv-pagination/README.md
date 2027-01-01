# `ovis-conv-pagination`

Layer 2 of Ovis's conversation aggregator (`server/conversation.ts`), providing
stream-based pagination, incremental transcript reading, reset detection, cache
budgeting, and streaming delta coalescing for the 9 supported engines.

## Capabilities

- **Pagination & Cursors**: `transcript_page`, `agy_transcript_page`, `page_before`,
  `paginate_turns_window`, `parse_stream_cursor`, and `format_stream_cursor`.
- **Incremental State & Reset Detection**: `TranscriptState` tracks file revisions
  (truncation, prefix rewrite, inode replacement), `/clear` & `context_clear` floors,
  Claude branch forks, Kimi `/undo` ranges, settled turns, and incremental live turns.
- **Cache Budgets & Eviction**: `pi_page_cache_usage`, `live_turn_cache_usage`,
  `forget_transcript_state`, and `forget_pane_transcript_state`.
- **Streaming Deltas**: Re-exports `ovis-conversation-delta` (`ConversationDeltaCoalescer`,
  `ConversationDeltaHub`) and provides `compute_turn_deltas`.

## Example

```rust
use std::io::Write as _;
use ovis_conv_pagination::{
    ConversationPage, StreamSource, TranscriptState,
};

let mut file = tempfile::NamedTempFile::new().expect("temp transcript");
writeln!(
    file,
    r#"{{"type":"message","message":{{"role":"user","content":"hello"}}}}"#
).expect("write user turn");
writeln!(
    file,
    r#"{{"type":"message","message":{{"role":"assistant","content":[{{"type":"text","text":"hi there"}}]}}}}"#
).expect("write assistant turn");

let mut state = TranscriptState::new();
let page = state
    .transcript_page(
        StreamSource::OmpTranscript,
        file.path(),
        &ConversationPage::default(),
        None,
        None,
    )
    .expect("read transcript page");

assert_eq!(page.source, "omp-transcript");
assert_eq!(page.turns.len(), 2);
assert!(page.cursor.is_none());
assert!(state.live_turn_cache_usage().within_budget);
```
