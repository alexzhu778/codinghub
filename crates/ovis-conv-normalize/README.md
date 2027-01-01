# `ovis-conv-normalize`

Layer 1 of Ovis's conversation aggregator (`server/conversation.ts` Part 1 & `server/conversation-metadata.ts`), supporting the 13 retained engines (`agy`, `claude`, `codex`, `copilot`, `devin`, `gemini`, `grok`, `kimi`, `muse`, `omp`, `opencode`, `pi`, and `zcode`).

## Responsibilities

- **Engine & Source Modeling**: `SupportedEngine`, `ConversationSource`, `StreamSource`, `IncrementalSource`, `MAX_PAGE_PROMPTS`, `DEFAULT_PAGE_PROMPTS`, `page_prompts`, and UUID `is_valid_session_id`.
- **Metadata & Hook Overlays**: `parse_conversation_metadata`, `claude_setting`, `context_of`, `MetadataFold`, `ToldMode`, `ToldSession`, `with_told_mode`, and `with_served_codex`.
- **Turn Normalization**: Unified conversion into canonical `ConversationTurn`, `IndexMap`-based protocol field ordering (`canonicalize_part_field_order`), `call_id` tool-call/result merging (`merge_tool_call_results`), JS-whitespace-aware deduplication (`dedup_turns`), and UTF-8 char-boundary safe truncation (`truncate_utf8_bytes`, `truncate_tool_output`, `apply_part_and_byte_limits`).
- **Stream Parsing & Revision Tracking**: `parse_turns`, `scan_history_boundary`, `metadata_head_text`, `RevisionTracker`, `authorized_file`, `still_authorized`, `format_cursor`, and `parse_cursor`.

## Example

```rust
use ovis_conv_normalize::{
    ConversationSource, NormalizeLimits, ParseTurnsOptions, StreamSource, SupportedEngine,
    ToldMode, normalize_turns, parse_conversation_metadata, parse_turns,
    with_told_mode_with_salt,
};
use ovis_conv_normalize::RecognizedConversation;

assert_eq!(SupportedEngine::ALL.len(), 13);
assert!(SupportedEngine::parse("claude").is_ok());
assert!(SupportedEngine::parse("copilot").is_ok());
assert!(SupportedEngine::parse("hermes").is_err());

let jsonl = concat!(
    r#"{"type":"user","uuid":"u1","parentUuid":null,"message":{"role":"user","content":"Hello"}}"#,
    "\n",
    r#"{"type":"assistant","uuid":"a1","parentUuid":"u1","effort":"high","message":{"role":"assistant","model":"claude-opus-4-6","content":[{"type":"text","text":"Hi there!"}]}}"#,
    "\n",
);

let mut opts = ParseTurnsOptions::unbounded();
let raw_turns = parse_turns(StreamSource::ClaudeTranscript, None, jsonl, &mut opts)?;
let turns = normalize_turns(raw_turns, &NormalizeLimits::default());
let metadata = parse_conversation_metadata(jsonl, ConversationSource::ClaudeTranscript, None, None, None);

let answer = RecognizedConversation {
    activity: None,
    source: StreamSource::ClaudeTranscript.as_str().to_string(),
    turns,
    metadata,
    screen: None,
    cursor: None,
    abandoned: None,
    transcript_bytes: None,
    history_id: "h1".to_string(),
    version: "v1".to_string(),
};
let told = ToldMode { mode: "plan".to_string(), session: "s1".to_string() };
let overlaid = with_told_mode_with_salt(answer, Some(&told), "s1", "salt");
assert_eq!(overlaid.metadata.permission_mode.as_deref(), Some("plan"));
# Ok::<(), ovis_conv_normalize::ConvNormalizeError>(())
```
