//! Pagination window, cursor state machine, and backward page-boundary scanning.
//!
//! Mirrors `pageBefore` (`ovis/server/conversation.ts:918-943`), `formatCursor` /
//! `parseCursor` (`1438-1449`), and `paginateTurns` (`conversation-shared.ts`).

use std::path::Path;

use ovis_conv_normalize::{
    ConversationPage, DEFAULT_PAGE_PROMPTS, MAX_PAGE_BYTES, MAX_PAGE_PROMPTS,
    RecognizedConversation, StreamSource, format_cursor, page_prompts, parse_cursor,
};
use ovis_conversation_and_ledgers::conversation_shared::{
    PaginateTurnsOptions, answer_version, paginate_turns,
};
use ovis_conversation_and_ledgers::protocol::{ConversationMetadata, ConversationTurn, TurnRole};
use ovis_kimi_grok_stores::transcript_turns::{PromptChain, turn_starts_for_source};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::error::ConvPaginationError;
use crate::stream::{TranscriptStream, read_stream, turn_blobs};

/// Tail read chunk size for incremental backward pagination (5 MiB).
pub const TAIL_WINDOW_BYTES: usize = 5 * 1024 * 1024;
/// Chunk size used when widening backward across a newline boundary (1 MiB).
pub const IMAGE_SEARCH_WINDOW: usize = 1024 * 1024;

/// Options for [`page_before`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PageBeforeOptions {
    /// Minimum logical byte offset to stop at (defaults to `stream.floor`).
    pub floor: usize,
    /// Whether to widen backward beyond a single `TRANSCRIPT_WINDOW_BYTES` slice
    /// up to `MAX_PAGE_BYTES` when no prompt boundary is found.
    pub widen: bool,
    /// Maximum number of user prompts to include in the returned page.
    pub prompts: usize,
}

/// Byte slice returned by [`page_before`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PageSlice {
    /// Starting logical byte offset of this slice.
    pub start: usize,
    /// Raw (off-branch masked) UTF-8/JSONL bytes from `start` to `to`.
    pub bytes: Vec<u8>,
}

/// Scans `bytes` for line byte offsets that open a new conversation turn for `source`.
#[must_use]
pub fn stream_turn_starts(
    bytes: &[u8],
    source: StreamSource,
    chain: &mut PromptChain,
    blobs: Option<&Path>,
) -> Vec<usize> {
    turn_starts_for_source(bytes, source.as_str(), chain, blobs).unwrap_or_default()
}

/// Walks backward from `to` in `stream` to locate a page of at most `options.prompts`
/// user prompts, bounded below by `options.floor` and by `MAX_PAGE_BYTES`.
///
/// Matches `pageBefore` in `ovis/server/conversation.ts:918-943`.
pub fn page_before(
    stream: &TranscriptStream,
    source: StreamSource,
    to: usize,
    options: PageBeforeOptions,
) -> Result<PageSlice, ConvPaginationError> {
    let floor = options.floor;
    let prompts = options.prompts.clamp(1, MAX_PAGE_PROMPTS);
    let mut from = floor.max(to.saturating_sub(TAIL_WINDOW_BYTES));
    let bytes = read_stream(stream, from, to)?;
    let mut searched = bytes.clone();
    let mut searched_is_bytes = true;
    let blobs = turn_blobs(stream, source);

    loop {
        let starts: Vec<usize> = if let Some(ref precomputed) = stream.prompt_starts {
            let searched_end = from.saturating_add(searched.len());
            precomputed
                .iter()
                .copied()
                .filter(|&at| at >= from && at < searched_end)
                .map(|at| at - from)
                .collect()
        } else {
            let mut chain = PromptChain::default();
            stream_turn_starts(&searched, source, &mut chain, blobs.as_deref())
        };

        let keep = if starts.len() > prompts {
            Some(starts[starts.len() - prompts])
        } else if from == floor {
            Some(0)
        } else {
            starts.first().copied()
        };

        if let Some(keep_rel) = keep {
            let start = from.saturating_add(keep_rel);
            let slice_bytes = if searched_is_bytes {
                bytes[keep_rel..].to_vec()
            } else {
                read_stream(stream, start, to)?
            };
            return Ok(PageSlice {
                start,
                bytes: slice_bytes,
            });
        }

        if (!options.widen && !starts.is_empty())
            || (to.saturating_sub(from) >= MAX_PAGE_BYTES && !starts.is_empty())
            || from == floor
        {
            let first_line = bytes
                .iter()
                .position(|&b| b == b'\n')
                .map_or(0, |nl| nl + 1);
            let start = to.saturating_sub(bytes.len()).saturating_add(first_line);
            return Ok(PageSlice {
                start,
                bytes: bytes[first_line..].to_vec(),
            });
        }

        let next = floor.max(from.saturating_sub(TAIL_WINDOW_BYTES));
        let mut pieces = read_stream(stream, next, from)?;
        let mut at = from;
        while at < to {
            let piece_end = to.min(at.saturating_add(IMAGE_SEARCH_WINDOW));
            let piece = read_stream(stream, at, piece_end)?;
            if piece.is_empty() {
                break;
            }
            if let Some(line_end) = piece.iter().position(|&b| b == b'\n') {
                pieces.extend_from_slice(&piece[..=line_end]);
                break;
            }
            pieces.extend_from_slice(&piece);
            at = at.saturating_add(piece.len());
        }
        searched = pieces;
        searched_is_bytes = false;
        from = next;
    }
}

/// Request parameters for in-memory turn pagination with `before`/`after`/`since`/`from` cursors.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct TurnWindowRequest {
    /// Exclusive upper-bound cursor (fetch turns earlier than this cursor).
    pub before: Option<String>,
    /// Exclusive lower-bound cursor (fetch turns strictly after this cursor).
    pub after: Option<String>,
    /// Inclusive lower-bound floor cursor.
    pub since: Option<String>,
    /// Inclusive start cursor to hold while streaming newer turns.
    pub from: Option<String>,
    /// Requested prompt window size (clamped to `1..=MAX_PAGE_PROMPTS`).
    pub prompts: Option<f64>,
    /// Maximum serialized UTF-8 bytes to include in a page (defaults to `MAX_PAGE_BYTES`).
    pub max_bytes: Option<usize>,
}

/// Result of paginating an in-memory turn slice with full window metadata.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PaginatedTurnsWindow {
    /// Underlying [`RecognizedConversation`] page response.
    pub conversation: RecognizedConversation,
    /// Cursor pointing to the start of this window (`None` if at the beginning).
    pub prev_cursor: Option<String>,
    /// Cursor pointing to the end of this window (`None` if at the latest turn).
    pub next_cursor: Option<String>,
    /// Whether earlier turns exist before this page.
    pub has_earlier: bool,
    /// Whether later turns exist after this page.
    pub has_later: bool,
    /// Total number of turns in the full slice.
    pub total_turns: usize,
    /// Inclusive start turn index of this window.
    pub start_index: usize,
    /// Exclusive end turn index of this window.
    pub end_index: usize,
}

/// Paginates an in-memory `turns` slice with `before`/`after`/`since`/`from` cursors,
/// prompt-window clamping (`MAX_PAGE_PROMPTS`), and byte-budget capping (`MAX_PAGE_BYTES`).
///
/// Reuses `ovis_conversation_and_ledgers::conversation_shared::paginate_turns` when
/// `after` is not set and the page fits within `max_bytes`.
pub fn paginate_turns_window(
    source: &str,
    turns: &[ConversationTurn],
    history: &str,
    metadata: ConversationMetadata,
    text_digest: &str,
    request: &TurnWindowRequest,
) -> Result<PaginatedTurnsWindow, ConvPaginationError> {
    let total_turns = turns.len();
    let max_bytes = request.max_bytes.unwrap_or(MAX_PAGE_BYTES);
    let default_window = DEFAULT_PAGE_PROMPTS * 2;

    let make_cursor = |index: usize| -> String {
        let json = serde_json::to_string(&turns[..index]).unwrap_or_default();
        let digest = Sha256::digest(json.as_bytes());
        let mut hex = String::with_capacity(16);
        for b in &digest[..8] {
            use std::fmt::Write as _;
            let _ = write!(&mut hex, "{b:02x}");
        }
        format!("{history}:{index}:{hex}")
    };

    let parse_idx = |value: Option<&str>, fallback: usize| -> Result<usize, ConvPaginationError> {
        let Some(v) = value else {
            return Ok(fallback);
        };
        let mut parts = v.split(':');
        let _ = parts.next();
        let Some(idx_str) = parts.next() else {
            return Err(ConvPaginationError::HistoryChanged);
        };
        let Ok(index) = idx_str.parse::<usize>() else {
            return Err(ConvPaginationError::HistoryChanged);
        };
        if index > turns.len() || v != make_cursor(index) {
            return Err(ConvPaginationError::HistoryChanged);
        }
        Ok(index)
    };

    if request.after.is_none() {
        let conv_page = ConversationPage {
            before: request.before.clone(),
            since: request.since.clone(),
            from: request.from.clone(),
            history_id: Some(history.to_string()),
            prompts: request.prompts,
        };
        let mut conversation = paginate_turns(PaginateTurnsOptions {
            source: source.to_string(),
            turns,
            history,
            metadata,
            text_digest,
            page: conv_page,
            default_window,
            supports_prompts: true,
        })?;

        let end_index = parse_idx(request.before.as_deref(), total_turns)?;
        let mut start_index = end_index.saturating_sub(conversation.turns.len());

        // Enforce MAX_PAGE_BYTES cap by trimming oldest turns from the front of the window
        // (always retaining at least 1 turn when the window is non-empty).
        let mut kept = conversation.turns.len();
        if kept > 1 && estimated_turns_bytes(&conversation.turns) > max_bytes {
            let mut running = 0usize;
            let mut from_tail = 0usize;
            for turn in conversation.turns.iter().rev() {
                let size = serde_json::to_string(turn).map_or(0, |s| s.len());
                if from_tail > 0 && running.saturating_add(size) > max_bytes {
                    break;
                }
                running = running.saturating_add(size);
                from_tail += 1;
            }
            let drop_count = kept.saturating_sub(from_tail);
            if drop_count > 0 {
                conversation.turns.drain(0..drop_count);
                start_index = start_index.saturating_add(drop_count);
                kept = conversation.turns.len();
                conversation.cursor = if start_index > 0 {
                    Some(make_cursor(start_index))
                } else {
                    None
                };
                conversation.version = answer_version(
                    history,
                    &format!("{text_digest}\0{start_index}\0{end_index}"),
                );
            }
        }
        let _ = kept;
        let has_earlier = start_index > 0;
        let has_later = end_index < total_turns;
        let prev_cursor = conversation.cursor.clone();
        let next_cursor = if has_later {
            Some(make_cursor(end_index))
        } else {
            None
        };
        return Ok(PaginatedTurnsWindow {
            conversation,
            prev_cursor,
            next_cursor,
            has_earlier,
            has_later,
            total_turns,
            start_index,
            end_index,
        });
    }

    // Forward pagination (`after` cursor): collect up to `prompts` user prompts forward.
    let start_index = parse_idx(request.after.as_deref(), 0)?;
    let upper_limit = parse_idx(request.before.as_deref(), total_turns)?;
    if start_index > upper_limit {
        return Err(ConvPaginationError::HistoryChanged);
    }
    let prompt_budget = page_prompts(&ConversationPage {
        prompts: request.prompts,
        ..ConversationPage::default()
    });

    let mut end_index = start_index;
    let mut users = 0usize;
    let mut running_bytes = 0usize;
    while end_index < upper_limit {
        let turn = &turns[end_index];
        if turn.role == TurnRole::User {
            if users >= prompt_budget {
                break;
            }
            users += 1;
        }
        let turn_bytes = serde_json::to_string(turn).map_or(0, |s| s.len());
        if end_index > start_index && running_bytes.saturating_add(turn_bytes) > max_bytes {
            break;
        }
        running_bytes = running_bytes.saturating_add(turn_bytes);
        end_index += 1;
    }

    let has_earlier = start_index > 0;
    let has_later = end_index < total_turns;
    let prev_cursor = if has_earlier {
        Some(make_cursor(start_index))
    } else {
        None
    };
    let next_cursor = if has_later {
        Some(make_cursor(end_index))
    } else {
        None
    };

    let conversation = RecognizedConversation {
        activity: None,
        source: source.to_string(),
        turns: turns[start_index..end_index].to_vec(),
        metadata,
        screen: None,
        cursor: prev_cursor.clone(),
        abandoned: None,
        transcript_bytes: None,
        history_id: history.to_string(),
        version: answer_version(
            history,
            &format!("{text_digest}\0{start_index}\0{end_index}"),
        ),
    };

    Ok(PaginatedTurnsWindow {
        conversation,
        prev_cursor,
        next_cursor,
        has_earlier,
        has_later,
        total_turns,
        start_index,
        end_index,
    })
}

fn estimated_turns_bytes(turns: &[ConversationTurn]) -> usize {
    turns
        .iter()
        .map(|t| serde_json::to_string(t).map_or(0, |s| s.len()))
        .sum()
}

/// Validates and parses a stream cursor against `stream`, returning a logical byte offset.
pub fn parse_stream_cursor(
    stream: &TranscriptStream,
    cursor: &str,
) -> Result<usize, ConvPaginationError> {
    parse_cursor(&stream.id, stream.floor, stream.length, cursor)
        .map_err(|_| ConvPaginationError::HistoryChanged)
}

/// Formats a stream cursor for `offset` in `stream` (`None` when `offset <= stream.floor`).
#[must_use]
pub fn format_stream_cursor(stream: &TranscriptStream, offset: usize) -> Option<String> {
    format_cursor(&stream.id, stream.floor, offset)
}
