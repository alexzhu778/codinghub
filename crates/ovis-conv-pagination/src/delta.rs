//! Incremental conversation delta computation and coalescing, reusing
//! `ovis-conversation-delta`.

use ovis_conversation_and_ledgers::protocol::{ConversationTurn, TurnRole};
use serde_json::Value;

pub use ovis_conversation_delta::{
    CONVERSATION_DELTA_COALESCE_MS, CONVERSATION_DELTA_MAX_BYTES, ConversationDeltaCoalescer,
    ConversationDeltaEvent, ConversationDeltaHub, ConversationDeltaMessage, DeltaKind, ListenerId,
};

/// Computes incremental [`ConversationDeltaEvent`]s between a previous turn slice
/// and a newly parsed turn slice for a streaming assistant turn.
///
/// - If the turn list was reset/shrunk or the leading turns diverged, emits a non-final
///   `Reset { kind: None, is_final: false }`.
/// - If the trailing assistant turn grew by appending text or thinking suffix bytes to
///   its last matching part (or added a new text/thinking part), emits incremental
///   `Delta` events for those newly appended fragments.
/// - If a new user turn appeared after an assistant turn, emits a final reset
///   `Reset { kind: None, is_final: true }` to close the previous streaming turn.
#[must_use]
pub fn compute_turn_deltas(
    previous: &[ConversationTurn],
    current: &[ConversationTurn],
) -> Vec<ConversationDeltaEvent> {
    if current.is_empty() {
        if previous.is_empty() {
            return Vec::new();
        }
        return vec![ConversationDeltaEvent::Reset {
            kind: None,
            is_final: false,
        }];
    }

    if previous.len() > current.len() {
        return vec![ConversationDeltaEvent::Reset {
            kind: None,
            is_final: false,
        }];
    }

    // Check that all strictly earlier turns before the previous tail are unchanged.
    let prefix_check = previous.len().saturating_sub(1);
    if previous[..prefix_check] != current[..prefix_check] {
        return vec![ConversationDeltaEvent::Reset {
            kind: None,
            is_final: false,
        }];
    }

    let mut events = Vec::new();

    if previous.is_empty() {
        if let Some(last) = current.last()
            && last.role == TurnRole::Assistant
        {
            emit_parts_deltas(&[], &last.parts, &mut events);
        }
        return events;
    }

    let prev_last_idx = previous.len() - 1;
    let prev_last = &previous[prev_last_idx];
    let curr_at_prev = &current[prev_last_idx];

    if current.len() == previous.len() {
        if prev_last.role != curr_at_prev.role {
            return vec![ConversationDeltaEvent::Reset {
                kind: None,
                is_final: false,
            }];
        }
        if curr_at_prev.role == TurnRole::Assistant {
            emit_parts_deltas(&prev_last.parts, &curr_at_prev.parts, &mut events);
        }
        return events;
    }

    // New turn(s) were appended after `prev_last_idx`.
    if prev_last.role == TurnRole::Assistant && prev_last != curr_at_prev {
        emit_parts_deltas(&prev_last.parts, &curr_at_prev.parts, &mut events);
    }
    if prev_last.role == TurnRole::Assistant {
        events.push(ConversationDeltaEvent::Reset {
            kind: None,
            is_final: true,
        });
    }
    if let Some(newest) = current.last()
        && newest.role == TurnRole::Assistant
    {
        emit_parts_deltas(&[], &newest.parts, &mut events);
    }
    events
}

fn emit_parts_deltas(
    prev_parts: &[Value],
    curr_parts: &[Value],
    out: &mut Vec<ConversationDeltaEvent>,
) {
    if curr_parts.len() < prev_parts.len() {
        out.push(ConversationDeltaEvent::Reset {
            kind: None,
            is_final: false,
        });
        return;
    }

    let shared_prefix = prev_parts.len().saturating_sub(1);
    if prev_parts[..shared_prefix] != curr_parts[..shared_prefix] {
        out.push(ConversationDeltaEvent::Reset {
            kind: None,
            is_final: false,
        });
        return;
    }

    if let Some(prev_tail) = prev_parts.last() {
        let tail_idx = prev_parts.len() - 1;
        let curr_tail = &curr_parts[tail_idx];
        if prev_tail != curr_tail {
            match (
                extract_stream_part(prev_tail),
                extract_stream_part(curr_tail),
            ) {
                (Some((pk, pt, pi)), Some((ck, ct, ci)))
                    if pk == ck && pi == ci && ct.starts_with(pt) =>
                {
                    let suffix = &ct[pt.len()..];
                    if !suffix.is_empty() {
                        out.push(ConversationDeltaEvent::Delta {
                            kind: ck,
                            delta: suffix.to_string(),
                            item_id: ci.map(str::to_string),
                        });
                    }
                }
                _ => {
                    out.push(ConversationDeltaEvent::Reset {
                        kind: None,
                        is_final: false,
                    });
                    return;
                }
            }
        }
    }

    for part in &curr_parts[prev_parts.len()..] {
        if let Some((kind, text, item_id)) = extract_stream_part(part)
            && !text.is_empty()
        {
            out.push(ConversationDeltaEvent::Delta {
                kind,
                delta: text.to_string(),
                item_id: item_id.map(str::to_string),
            });
        }
    }
}

fn extract_stream_part(part: &Value) -> Option<(DeltaKind, &str, Option<&str>)> {
    let obj = part.as_object()?;
    let kind_str = obj.get("kind").and_then(Value::as_str)?;
    let kind = match kind_str {
        "text" => DeltaKind::Text,
        "thinking" => DeltaKind::Thinking,
        _ => return None,
    };
    let text = obj.get("text").and_then(Value::as_str)?;
    let item_id = obj.get("id").and_then(Value::as_str);
    Some((kind, text, item_id))
}
