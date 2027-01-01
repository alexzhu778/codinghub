//! Unified turn/message normalization:
//! - Conversion from engine-specific `ConversationTurn` structs into the canonical
//!   `ovis_conversation_and_ledgers::protocol::ConversationTurn`
//! - Canonical JSON field ordering (aligned with `ovis/shared/protocol.ts`)
//! - UTF-8 char-boundary safe truncation for text and tool output
//! - Tool-call pairing / merging by `call_id`
//! - Turn & part deduplication
//! - Turn, part, and byte limit enforcement

use std::collections::HashMap;

use indexmap::IndexMap;
use js_blank::is_js_blank;
use ovis_conversation_and_ledgers::protocol::{ConversationTurn, TurnRole};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::error::ConvNormalizeError;

/// Default maximum inline tool output size in bytes (4 KiB), matching Ovis tool trimming.
pub const DEFAULT_MAX_TOOL_OUTPUT_BYTES: usize = 4 * 1024;

/// Default maximum text part size in bytes (1 MiB).
pub const DEFAULT_MAX_TEXT_BYTES: usize = 1024 * 1024;

/// Default maximum number of parts per turn.
pub const DEFAULT_MAX_PARTS_PER_TURN: usize = 512;

/// Limits applied during turn normalization.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct NormalizeLimits {
    /// Maximum number of trailing turns to keep (`None` = unlimited).
    pub max_turns: Option<usize>,
    /// Maximum number of parts kept in a single turn (`None` = unlimited).
    pub max_parts_per_turn: Option<usize>,
    /// Maximum UTF-8 byte length of any `text` or `thinking` part (`None` = unlimited).
    pub max_text_bytes: Option<usize>,
    /// Maximum UTF-8 byte length of any inline `tool.output` (`None` = unlimited).
    pub max_tool_output_bytes: Option<usize>,
}

impl Default for NormalizeLimits {
    fn default() -> Self {
        Self {
            max_turns: None,
            max_parts_per_turn: Some(DEFAULT_MAX_PARTS_PER_TURN),
            max_text_bytes: Some(DEFAULT_MAX_TEXT_BYTES),
            max_tool_output_bytes: Some(DEFAULT_MAX_TOOL_OUTPUT_BYTES),
        }
    }
}

impl NormalizeLimits {
    /// Unlimited normalization (no turn/part/byte truncation).
    #[must_use]
    pub const fn unlimited() -> Self {
        Self {
            max_turns: None,
            max_parts_per_turn: None,
            max_text_bytes: None,
            max_tool_output_bytes: None,
        }
    }
}

/// Result of UTF-8 safe tool-output truncation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TruncatedOutput {
    pub output: String,
    pub output_size: Option<usize>,
    pub output_ref: Option<String>,
    pub truncated: bool,
}

/// Truncates `s` to at most `max_bytes` bytes without ever splitting a UTF-8 codepoint.
///
/// Returns `(prefix, was_truncated)`.
#[must_use]
pub fn truncate_utf8_bytes(s: &str, max_bytes: usize) -> (&str, bool) {
    if s.len() <= max_bytes {
        return (s, false);
    }
    let mut end = max_bytes;
    while end > 0 && !s.is_char_boundary(end) {
        end -= 1;
    }
    (&s[..end], true)
}

/// Truncates `s` to at most `max_chars` Unicode scalar values.
///
/// Returns `(prefix, was_truncated)`.
#[must_use]
pub fn truncate_utf8_chars(s: &str, max_chars: usize) -> (&str, bool) {
    match s.char_indices().nth(max_chars) {
        Some((byte_idx, _)) => (&s[..byte_idx], true),
        None => (s, false),
    }
}

/// Truncates a tool output string at a valid UTF-8 boundary when it exceeds `max_bytes`,
/// attaching `output_size` (original UTF-8 byte length) and `output_ref` when truncated.
#[must_use]
pub fn truncate_tool_output(
    output: &str,
    max_bytes: usize,
    output_ref: Option<&str>,
) -> TruncatedOutput {
    let (prefix, truncated) = truncate_utf8_bytes(output, max_bytes);
    if !truncated {
        return TruncatedOutput {
            output: output.to_string(),
            output_size: None,
            output_ref: None,
            truncated: false,
        };
    }
    TruncatedOutput {
        output: prefix.to_string(),
        output_size: Some(output.len()),
        output_ref: output_ref.map(str::to_owned),
        truncated: true,
    }
}

/// Converts a Claude/OMP/Pi `ConversationTurn` from `ovis-claude-transcript` into
/// the canonical `ovis_conversation_and_ledgers::protocol::ConversationTurn`.
pub fn normalize_turn_from_claude(
    turn: ovis_claude_transcript::stubs::ConversationTurn,
) -> Result<ConversationTurn, ConvNormalizeError> {
    let role = match turn.role {
        ovis_claude_transcript::stubs::TurnRole::User => TurnRole::User,
        ovis_claude_transcript::stubs::TurnRole::Assistant => TurnRole::Assistant,
    };
    let mut parts = Vec::with_capacity(turn.parts.len());
    for part in turn.parts {
        let val = serde_json::to_value(part)?;
        parts.push(canonicalize_part_field_order(&val));
    }
    Ok(ConversationTurn {
        role,
        ts: turn.ts,
        end_ts: turn.end_ts,
        text_rows: None,
        parts,
    })
}

/// Converts a Grok `ConversationTurn` from `ovis-grok-omp-acp-readers` into
/// the canonical `ovis_conversation_and_ledgers::protocol::ConversationTurn`.
pub fn normalize_turn_from_grok(
    turn: ovis_grok_omp_acp_readers::protocol::ConversationTurn,
) -> Result<ConversationTurn, ConvNormalizeError> {
    let role = if turn.role == "user" {
        TurnRole::User
    } else {
        TurnRole::Assistant
    };
    let mut parts = Vec::with_capacity(turn.parts.len());
    for part in turn.parts {
        let val = serde_json::to_value(part)?;
        parts.push(canonicalize_part_field_order(&val));
    }
    Ok(ConversationTurn {
        role,
        ts: turn.ts,
        end_ts: turn.end_ts,
        text_rows: None,
        parts,
    })
}

/// Returns an [`IndexMap`] with fields ordered to match `ovis/shared/protocol.ts`
/// so direct JSON serialization preserves exact TypeScript key order.
#[must_use]
pub fn canonicalize_part_map(part: &Value) -> Option<IndexMap<String, Value>> {
    let obj = part.as_object()?;
    let kind = obj.get("kind").and_then(Value::as_str).unwrap_or("");
    let preferred_keys: &[&str] = match kind {
        "text" => &["kind", "text", "phase", "failed"],
        "thinking" => &["kind", "text"],
        "tool" => &[
            "kind",
            "name",
            "summary",
            "input",
            "output",
            "error",
            "edits",
            "skill",
            "output_ref",
            "output_size",
            "images",
            "call_id",
            "state",
        ],
        "image" => &["kind", "media_type", "ref"],
        "skill" => &["kind", "skill"],
        "compact" => &[
            "kind",
            "text",
            "tokens_before",
            "tokens_after",
            "tokens_saved",
        ],
        "notice" => &["kind", "text", "source"],
        "shell" => &["kind", "command", "stdout", "stderr"],
        "task_result" => &["kind", "tasks"],
        _ => &["kind"],
    };

    let mut ordered: IndexMap<String, Value> = IndexMap::with_capacity(obj.len());
    for &key in preferred_keys {
        if let Some(val) = obj.get(key) {
            ordered.insert(key.to_string(), val.clone());
        }
    }
    for (key, val) in obj {
        if !ordered.contains_key(key) {
            ordered.insert(key.clone(), val.clone());
        }
    }
    Some(ordered)
}

/// Serializes a `ConversationPart` with canonical `ovis/shared/protocol.ts` key order.
pub fn serialize_canonical_part(part: &Value) -> Result<String, ConvNormalizeError> {
    if let Some(ordered) = canonicalize_part_map(part) {
        Ok(serde_json::to_string(&ordered)?)
    } else {
        Ok(serde_json::to_string(part)?)
    }
}

/// Canonicalizes a `ConversationPart` JSON value (preserving `IndexMap` ordering
/// when serialized via [`canonicalize_part_map`] / [`serialize_canonical_part`]).
#[must_use]
pub fn canonicalize_part_field_order(part: &Value) -> Value {
    match canonicalize_part_map(part) {
        Some(ordered) => serde_json::to_value(ordered).unwrap_or_else(|_| part.clone()),
        None => part.clone(),
    }
}

/// Canonicalizes every part in a [`ConversationTurn`].
#[must_use]
pub fn canonicalize_turn(mut turn: ConversationTurn) -> ConversationTurn {
    for part in &mut turn.parts {
        *part = canonicalize_part_field_order(part);
    }
    turn
}

/// Pairs and merges split tool-call / tool-result parts that share the same non-empty `call_id`.
///
/// When an earlier `tool` part has a `call_id` and empty `output` (or pending state),
/// and a subsequent `tool` or `tool_result` part references the same `call_id`,
/// the result's `output`, `error`, `output_ref`, `output_size`, `images`, and `state`
/// are merged into the original call part and the redundant follow-up part is dropped.
#[must_use]
pub fn merge_tool_call_results(mut turns: Vec<ConversationTurn>) -> Vec<ConversationTurn> {
    let mut call_index: HashMap<String, (usize, usize)> = HashMap::new();
    let mut to_remove: Vec<(usize, usize)> = Vec::new();

    for turn_idx in 0..turns.len() {
        let part_count = turns[turn_idx].parts.len();
        for part_idx in 0..part_count {
            let kind = turns[turn_idx].parts[part_idx]
                .get("kind")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string();
            let call_id = turns[turn_idx].parts[part_idx]
                .get("call_id")
                .and_then(Value::as_str)
                .filter(|id| !is_js_blank(id))
                .map(str::to_owned);

            let Some(cid) = call_id else {
                continue;
            };

            if kind == "tool" {
                if let Some(&(prev_t, prev_p)) = call_index.get(&cid) {
                    // Merge follow-up tool update into the original tool call.
                    let incoming = turns[turn_idx].parts[part_idx].clone();
                    if let (Some(target), Some(src)) = (
                        turns[prev_t].parts[prev_p].as_object_mut(),
                        incoming.as_object(),
                    ) {
                        merge_tool_fields(target, src);
                        let canonical =
                            canonicalize_part_field_order(&Value::Object(target.clone()));
                        turns[prev_t].parts[prev_p] = canonical;
                    }
                    to_remove.push((turn_idx, part_idx));
                } else {
                    call_index.insert(cid, (turn_idx, part_idx));
                }
            } else if kind == "tool_result"
                && let Some(&(prev_t, prev_p)) = call_index.get(&cid)
            {
                let incoming = turns[turn_idx].parts[part_idx].clone();
                if let (Some(target), Some(src)) = (
                    turns[prev_t].parts[prev_p].as_object_mut(),
                    incoming.as_object(),
                ) {
                    merge_tool_fields(target, src);
                    let canonical = canonicalize_part_field_order(&Value::Object(target.clone()));
                    turns[prev_t].parts[prev_p] = canonical;
                }
                to_remove.push((turn_idx, part_idx));
            }
        }
    }

    // Remove merged follow-up parts in reverse index order so indices stay valid.
    to_remove.sort_unstable();
    for (t_idx, p_idx) in to_remove.into_iter().rev() {
        if t_idx < turns.len() && p_idx < turns[t_idx].parts.len() {
            turns[t_idx].parts.remove(p_idx);
        }
    }
    turns.retain(|t| !t.parts.is_empty());
    turns
}

fn merge_tool_fields(
    target: &mut serde_json::Map<String, Value>,
    src: &serde_json::Map<String, Value>,
) {
    if let Some(out) = src.get("output").and_then(Value::as_str)
        && !out.is_empty()
    {
        let existing = target.get("output").and_then(Value::as_str).unwrap_or("");
        if existing.is_empty() {
            target.insert("output".to_string(), Value::String(out.to_string()));
        } else if existing != out {
            target.insert(
                "output".to_string(),
                Value::String(format!("{existing}\n{out}")),
            );
        }
    }
    for key in [
        "error",
        "output_ref",
        "output_size",
        "images",
        "state",
        "edits",
    ] {
        if let Some(val) = src.get(key)
            && !val.is_null()
        {
            target.insert(key.to_string(), val.clone());
        }
    }
}

/// Removes consecutive duplicate parts within each turn and drops empty turns.
///
/// Blank `text`/`thinking` parts (as judged by `js_blank::is_js_blank`) are dropped.
#[must_use]
pub fn dedup_turns(turns: Vec<ConversationTurn>) -> Vec<ConversationTurn> {
    let mut out = Vec::with_capacity(turns.len());
    for mut turn in turns {
        let mut deduped: Vec<Value> = Vec::with_capacity(turn.parts.len());
        for part in turn.parts {
            if is_blank_text_part(&part) {
                continue;
            }
            if deduped.last() == Some(&part) {
                continue;
            }
            deduped.push(part);
        }
        if deduped.is_empty() {
            continue;
        }
        turn.parts = deduped;
        out.push(turn);
    }
    out
}

fn is_blank_text_part(part: &Value) -> bool {
    let Some(obj) = part.as_object() else {
        return false;
    };
    let kind = obj.get("kind").and_then(Value::as_str);
    if matches!(kind, Some("text" | "thinking"))
        && let Some(text) = obj.get("text").and_then(Value::as_str)
    {
        return is_js_blank(text);
    }
    false
}

/// Applies turn count, per-turn part count, text byte, and tool-output byte limits
/// using UTF-8 char-boundary safe truncation.
#[must_use]
pub fn apply_part_and_byte_limits(
    mut turns: Vec<ConversationTurn>,
    limits: &NormalizeLimits,
) -> Vec<ConversationTurn> {
    if let Some(max_turns) = limits.max_turns
        && turns.len() > max_turns
    {
        let drop_count = turns.len() - max_turns;
        turns.drain(0..drop_count);
    }

    for turn in &mut turns {
        if let Some(max_parts) = limits.max_parts_per_turn
            && turn.parts.len() > max_parts
        {
            turn.parts.truncate(max_parts);
        }
        for part in &mut turn.parts {
            let Some(obj) = part.as_object_mut() else {
                continue;
            };
            let kind = obj
                .get("kind")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string();
            if matches!(kind.as_str(), "text" | "thinking")
                && let Some(max_bytes) = limits.max_text_bytes
                && let Some(text) = obj.get("text").and_then(Value::as_str)
            {
                let (prefix, truncated) = truncate_utf8_bytes(text, max_bytes);
                if truncated {
                    obj.insert("text".to_string(), Value::String(prefix.to_string()));
                }
            } else if kind == "tool"
                && let Some(max_bytes) = limits.max_tool_output_bytes
                && let Some(output) = obj.get("output").and_then(Value::as_str)
            {
                let existing_ref = obj
                    .get("output_ref")
                    .and_then(Value::as_str)
                    .map(str::to_owned);
                let res = truncate_tool_output(output, max_bytes, existing_ref.as_deref());
                if res.truncated {
                    obj.insert("output".to_string(), Value::String(res.output));
                    if let Some(sz) = res.output_size
                        && !obj.contains_key("output_size")
                    {
                        obj.insert("output_size".to_string(), Value::from(sz));
                    }
                    if let Some(r) = res.output_ref {
                        obj.insert("output_ref".to_string(), Value::String(r));
                    }
                }
            }
            *part = canonicalize_part_field_order(&Value::Object(obj.clone()));
        }
    }

    turns
}

/// Runs the full Layer 1 turn normalization pipeline:
/// 1. Tool-call / tool-result pairing & merging
/// 2. Deduplication of consecutive identical / blank parts
/// 3. Part count and UTF-8 safe byte-limit enforcement
/// 4. Canonical JSON field-order alignment
#[must_use]
pub fn normalize_turns(
    turns: Vec<ConversationTurn>,
    limits: &NormalizeLimits,
) -> Vec<ConversationTurn> {
    let merged = merge_tool_call_results(turns);
    let deduped = dedup_turns(merged);
    apply_part_and_byte_limits(deduped, limits)
}
