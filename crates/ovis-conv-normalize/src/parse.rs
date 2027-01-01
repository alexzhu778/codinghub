//! Unified transcript parser dispatch, history-boundary scanning (`/clear`,
//! `context_clear`, settings tracking, Claude branching, Kimi undo), metadata-head
//! assembly, range utilities, and cursor formatting/parsing for the 7 supported
//! file-backed [`StreamSource`] engines.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};

use indexmap::IndexMap;
use js_blank::is_js_blank;
use ovis_claude_subagents::claude_subagents::{line_notifications, subagent_details};
use ovis_claude_transcript::claude_transcript::{ClaudeTranscriptOptions, parse_claude_transcript};
use ovis_claude_transcript::stubs::SubagentDetail as ClaudeStubSubagentDetail;
use ovis_claude_transcript::transcript_records::{
    OmpTranscriptOptions, is_context_clear, parse_omp_transcript,
};
use ovis_codex_rollout_parser::parser::parse_codex_transcript;
use ovis_conversation_and_ledgers::agy_task_ledger::{AgyTaskState, read_agy_task};
use ovis_conversation_and_ledgers::protocol::{ConversationTurn, TurnRole};
use ovis_grok_omp_acp_readers::grok::parse_grok_transcript;
use ovis_kimi_grok_stores::kimi::{KimiUndo, follow_kimi_undo, parse_kimi_transcript};
use ovis_kimi_grok_stores::transcript_turns::{ClaudeBranch, claude_forks, follow_claude_branch};
use ovis_pi_omp_stores::omp::omp_blob_store;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

use crate::engine::{METADATA_HEAD_BYTES, StreamSource};
use crate::error::ConvNormalizeError;
use crate::metadata::claude_setting;
use crate::normalize::{
    DEFAULT_MAX_TOOL_OUTPUT_BYTES, canonicalize_part_field_order, normalize_turn_from_claude,
    normalize_turn_from_grok, truncate_tool_output,
};
use crate::revision::to_base36;

/// Options passed to [`parse_turns`] for stateful cross-page context.
#[derive(Debug, Clone, Default)]
pub struct ParseTurnsOptions {
    /// Inherited task titles for OMP/Pi subagent task results.
    pub task_titles: HashMap<String, String>,
    /// Set of already-noticed Claude task notification IDs.
    pub noticed: HashSet<String>,
    /// Maximum turns to return (`usize::MAX` for unbounded).
    pub max_turns: usize,
}

impl ParseTurnsOptions {
    /// Creates default unbounded options (`max_turns = usize::MAX`).
    #[must_use]
    pub fn unbounded() -> Self {
        Self {
            task_titles: HashMap::new(),
            noticed: HashSet::new(),
            max_turns: usize::MAX,
        }
    }
}

/// Collects Claude subagent IDs referenced in `<task-notification>` records.
///
/// Matches `collectSubagentIds` in `ovis/server/conversation.ts:1116`.
pub fn collect_subagent_ids(text: &str, ids: &mut HashSet<String>) {
    if !text.contains("<task-notification>") {
        return;
    }
    for line in text.split('\n') {
        for notice in line_notifications(line) {
            if notice.agent {
                ids.insert(notice.task_id);
            }
        }
    }
}

/// Resolves subagent details on a Claude transcript page.
///
/// Matches `subagentsOnPage` in `ovis/server/conversation.ts:1121`.
#[must_use]
pub fn subagents_on_page(
    path: Option<&Path>,
    text: &str,
) -> HashMap<String, ClaudeStubSubagentDetail> {
    let Some(path) = path else {
        return HashMap::new();
    };
    let mut ids = HashSet::new();
    collect_subagent_ids(text, &mut ids);
    if ids.is_empty() {
        return HashMap::new();
    }
    subagent_details(path, ids.iter().map(String::as_str))
        .into_iter()
        .map(|(k, v)| {
            (
                k,
                ClaudeStubSubagentDetail {
                    title: v.title,
                    agent: v.agent,
                },
            )
        })
        .collect()
}

/// Builds [`OmpTranscriptOptions`] for OMP or Pi transcript parsing.
///
/// Matches `ompReading` in `ovis/server/conversation.ts:1172` (pruned to supported engines).
#[must_use]
pub fn omp_reading_options(
    source: StreamSource,
    path: Option<&Path>,
    task_titles: Option<HashMap<String, String>>,
) -> OmpTranscriptOptions {
    let images = matches!(
        source,
        StreamSource::PiTranscript | StreamSource::OmpTranscript
    );
    let blobs = if source == StreamSource::OmpTranscript {
        path.and_then(|p| p.to_str())
            .and_then(omp_blob_store)
            .map(PathBuf::from)
    } else {
        None
    };
    OmpTranscriptOptions {
        images,
        blobs,
        call_ids: false,
        task_titles,
    }
}

/// Parses transcript text for any of the 7 supported [`StreamSource`] engines into
/// canonical `ovis_conversation_and_ledgers::protocol::ConversationTurn` values.
///
/// Matches `parseTurns` in `ovis/server/conversation.ts:1141`, scoped strictly to
/// the supported engines.
pub fn parse_turns(
    source: StreamSource,
    path: Option<&Path>,
    text: &str,
    options: &mut ParseTurnsOptions,
) -> Result<Vec<ConversationTurn>, ConvNormalizeError> {
    let limit = if options.max_turns == 0 {
        usize::MAX
    } else {
        options.max_turns
    };

    match source {
        StreamSource::CodexTranscript => {
            let raw = parse_codex_transcript(text, limit);
            let mut turns = Vec::with_capacity(raw.len());
            for t in raw {
                turns.push(normalize_turn_from_claude(t)?);
            }
            Ok(turns)
        }
        StreamSource::KimiTranscript => {
            let raw = parse_kimi_transcript(text);
            let mut turns = Vec::with_capacity(raw.len());
            for t in raw {
                turns.push(normalize_turn_from_grok(t)?);
            }
            if turns.len() > limit {
                let drop = turns.len() - limit;
                turns.drain(0..drop);
            }
            Ok(turns)
        }
        StreamSource::GrokTranscript => {
            let raw = parse_grok_transcript(text, path, None).map_err(|err| {
                let msg = err.to_string();
                if msg.contains("Grok history cannot be reconstructed") {
                    ConvNormalizeError::TranscriptUnavailable {
                        reason: "transcript_missing".to_string(),
                    }
                } else {
                    ConvNormalizeError::Parser {
                        source_kind: source.as_str().to_string(),
                        message: msg,
                    }
                }
            })?;
            let mut turns = Vec::with_capacity(raw.len());
            for t in raw {
                turns.push(normalize_turn_from_grok(t)?);
            }
            if turns.len() > limit {
                let drop = turns.len() - limit;
                turns.drain(0..drop);
            }
            Ok(turns)
        }
        StreamSource::ClaudeTranscript => {
            let subagents = subagents_on_page(path, text);
            let opts = ClaudeTranscriptOptions {
                subagents,
                noticed: options.noticed.clone(),
            };
            let raw = parse_claude_transcript(text, limit, opts);
            let mut turns = Vec::with_capacity(raw.len());
            for t in raw {
                turns.push(normalize_turn_from_claude(t)?);
            }
            Ok(turns)
        }
        StreamSource::OmpTranscript | StreamSource::PiTranscript => {
            let opts = omp_reading_options(source, path, Some(options.task_titles.clone()));
            let raw = parse_omp_transcript(text, limit, opts);
            let mut turns = Vec::with_capacity(raw.len());
            for t in raw {
                turns.push(normalize_turn_from_claude(t)?);
            }
            Ok(turns)
        }
        StreamSource::AgyTranscript => {
            let mut turns = parse_agy_transcript_text(text);
            if turns.len() > limit {
                let drop = turns.len() - limit;
                turns.drain(0..drop);
            }
            Ok(turns)
        }
    }
}

/// Strips the `<USER_REQUEST>...</USER_REQUEST>` envelope Agy wraps around user prompts.
///
/// Matches `agyUserText` in `ovis/server/agy.ts:349`.
#[must_use]
pub fn agy_user_text(text: &str) -> &str {
    const OPEN: &str = "<USER_REQUEST>";
    const CLOSE: &str = "</USER_REQUEST>";
    if let Some(after_open) = text.strip_prefix(OPEN)
        && let Some(end) = after_open.find(CLOSE)
    {
        let inner = &after_open[..end];
        let inner = inner.strip_prefix('\n').unwrap_or(inner);
        return inner.strip_suffix('\n').unwrap_or(inner);
    }
    text
}

/// Parses Agy JSONL ledger text into canonical [`ConversationTurn`] values.
///
/// Faithful lightweight port of `parseAgyTranscript` in `ovis/server/agy.ts:373`
/// using `ovis_conversation_and_ledgers::agy_task_ledger::read_agy_task`.
#[must_use]
pub fn parse_agy_transcript_text(text: &str) -> Vec<ConversationTurn> {
    let mut turns: Vec<ConversationTurn> = Vec::new();
    let mut tasks = AgyTaskState::default();

    for line in text.split('\n') {
        if is_js_blank(line) {
            continue;
        }
        let Ok(value) = serde_json::from_str::<Value>(line) else {
            continue;
        };
        let Some(obj) = value.as_object() else {
            continue;
        };
        let _card = read_agy_task(&mut tasks, obj);
        if obj.get("status").and_then(Value::as_str) != Some("DONE") {
            continue;
        }
        let step_type = obj.get("type").and_then(Value::as_str).unwrap_or("");
        let content = obj.get("content").and_then(Value::as_str).unwrap_or("");
        let ts = obj
            .get("created_at")
            .and_then(Value::as_str)
            .map(str::to_owned);

        match step_type {
            "USER_INPUT" => {
                let prompt = agy_user_text(content);
                if !is_js_blank(prompt) {
                    turns.push(ConversationTurn {
                        role: TurnRole::User,
                        ts,
                        end_ts: None,
                        text_rows: None,
                        parts: vec![canonicalize_part_field_order(&json!({
                            "kind": "text",
                            "text": prompt,
                        }))],
                    });
                }
            }
            "PLANNER_RESPONSE" | "ASSISTANT_MESSAGE" => {
                if !is_js_blank(content) {
                    let part = canonicalize_part_field_order(&json!({
                        "kind": "text",
                        "text": content,
                    }));
                    if let Some(last) = turns.last_mut()
                        && last.role == TurnRole::Assistant
                    {
                        last.parts.push(part);
                        if ts.is_some() {
                            last.end_ts = ts;
                        }
                    } else {
                        turns.push(ConversationTurn {
                            role: TurnRole::Assistant,
                            ts: ts.clone(),
                            end_ts: ts,
                            text_rows: None,
                            parts: vec![part],
                        });
                    }
                }
            }
            "GENERIC" => {
                if !is_js_blank(content) {
                    let step_idx = obj.get("step_index").and_then(Value::as_u64).unwrap_or(0);
                    let digest = sha256_hex_prefix(line.as_bytes(), 16);
                    let ref_id = format!("agy:{digest}");
                    let trimmed =
                        truncate_tool_output(content, DEFAULT_MAX_TOOL_OUTPUT_BYTES, Some(&ref_id));
                    let mut tool = serde_json::Map::new();
                    tool.insert("kind".to_string(), json!("tool"));
                    tool.insert("name".to_string(), json!("Tool output"));
                    tool.insert("summary".to_string(), json!(format!("Step {step_idx}")));
                    tool.insert("input".to_string(), json!(""));
                    tool.insert("output".to_string(), json!(trimmed.output));
                    if let Some(r) = trimmed.output_ref {
                        tool.insert("output_ref".to_string(), json!(r));
                    }
                    if let Some(sz) = trimmed.output_size {
                        tool.insert("output_size".to_string(), json!(sz));
                    }
                    let part = canonicalize_part_field_order(&Value::Object(tool));
                    if let Some(last) = turns.last_mut()
                        && last.role == TurnRole::Assistant
                    {
                        last.parts.push(part);
                        if ts.is_some() {
                            last.end_ts = ts;
                        }
                    } else {
                        turns.push(ConversationTurn {
                            role: TurnRole::Assistant,
                            ts: ts.clone(),
                            end_ts: ts,
                            text_rows: None,
                            parts: vec![part],
                        });
                    }
                }
            }
            _ => {}
        }
    }

    turns
}

fn sha256_hex_prefix(bytes: &[u8], chars: usize) -> String {
    let digest = Sha256::digest(bytes);
    let mut out = String::with_capacity(64);
    for b in digest {
        use std::fmt::Write as _;
        let _ = write!(&mut out, "{b:02x}");
    }
    out.truncate(chars);
    out
}

/// Merges overlapping or adjacent half-open byte ranges `[low, high)`.
///
/// Matches `mergedRanges` in `ovis/server/conversation.ts:758`.
#[must_use]
pub fn merged_ranges(ranges: &[(usize, usize)]) -> Vec<(usize, usize)> {
    let mut sorted = ranges.to_vec();
    sorted.sort_unstable_by_key(|&(low, _)| low);
    let mut merged: Vec<(usize, usize)> = Vec::with_capacity(sorted.len());
    for (low, high) in sorted {
        if let Some(last) = merged.last_mut()
            && low <= last.1
        {
            last.1 = last.1.max(high);
        } else {
            merged.push((low, high));
        }
    }
    merged
}

/// Binary search returning the number of items in `items` (sorted by `value`)
/// strictly less than `bound`.
///
/// Matches `countBefore` in `ovis/server/conversation.ts:768`.
#[must_use]
pub fn count_before<T>(items: &[T], value: impl Fn(&T) -> usize, bound: usize) -> usize {
    let mut low = 0usize;
    let mut high = items.len();
    while low < high {
        let mid = low + ((high - low) >> 1);
        if value(&items[mid]) < bound {
            low = mid + 1;
        } else {
            high = mid;
        }
    }
    low
}

/// Blanks bytes inside `hidden` off-branch ranges with ASCII space (`0x20`),
/// preserving newline bytes (`0x0a`).
///
/// Matches `hideOffBranch` in `ovis/server/conversation.ts:607`.
pub fn hide_off_branch(bytes: &mut [u8], from: usize, hidden: &[(usize, usize)]) {
    let buf_end = from.saturating_add(bytes.len());
    for &(start, end) in hidden {
        let low = start.max(from);
        let high = end.min(buf_end);
        if low >= high {
            continue;
        }
        let rel_low = low - from;
        let rel_high = high - from;
        for b in &mut bytes[rel_low..rel_high] {
            if *b != b'\n' {
                *b = b' ';
            }
        }
    }
}

/// Formats a stream pagination cursor `<stream_id>:<offset>`, or `None` when
/// `offset <= floor`.
///
/// Matches `formatCursor` in `ovis/server/conversation.ts:1438`.
#[must_use]
pub fn format_cursor(stream_id: &str, floor: usize, offset: usize) -> Option<String> {
    if offset > floor {
        Some(format!("{stream_id}:{offset}"))
    } else {
        None
    }
}

/// Parses and validates a stream cursor against `(stream_id, floor, length)`.
///
/// Matches `parseCursor` in `ovis/server/conversation.ts:1442`.
pub fn parse_cursor(
    stream_id: &str,
    floor: usize,
    length: usize,
    cursor: &str,
) -> Result<usize, ConvNormalizeError> {
    let Some(sep) = cursor.rfind(':') else {
        return Err(ConvNormalizeError::HistoryChanged);
    };
    if sep == 0 || &cursor[..sep] != stream_id {
        return Err(ConvNormalizeError::HistoryChanged);
    }
    let offset_str = &cursor[sep + 1..];
    if offset_str.is_empty() || !offset_str.bytes().all(|b| b.is_ascii_digit()) {
        return Err(ConvNormalizeError::HistoryChanged);
    }
    let Ok(offset) = offset_str.parse::<usize>() else {
        return Err(ConvNormalizeError::HistoryChanged);
    };
    if offset < floor || offset > length {
        return Err(ConvNormalizeError::HistoryChanged);
    }
    Ok(offset)
}

/// A recorded setting line (e.g., `model_change`, `thinking_level_change`, `llm.request`)
/// captured during history boundary scanning.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TrackedSetting {
    pub offset: usize,
    pub end: usize,
    pub line: String,
}

/// Recorded Claude model/effort setting lines for branch-aware metadata recovery.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ClaudeSettingHistory {
    pub model: Vec<TrackedSetting>,
    pub effort: Vec<TrackedSetting>,
}

/// Result of scanning a transcript stream for `/clear` / `context_clear` floors,
/// settings beyond `METADATA_HEAD_BYTES`, Claude branch forks, and Kimi undo ranges.
///
/// Mirrors `clearScans` / `applyHistoryBoundary` in `ovis/server/conversation.ts:775-916`.
#[derive(Debug, Clone, Default)]
pub struct HistoryBoundaryScan {
    pub floor: usize,
    pub hidden: Vec<(usize, usize)>,
    pub settings: IndexMap<String, TrackedSetting>,
    pub claude: ClaudeSettingHistory,
}

impl HistoryBoundaryScan {
    /// Returns the stream-id suffix contributed by `/clear` floor and hidden forks,
    /// matching `conversation.ts:903,914`.
    #[must_use]
    pub fn stream_id_suffix(&self) -> String {
        let mut suffix = String::new();
        if self.floor > 0 {
            suffix.push_str("-clear-");
            suffix.push_str(&to_base36(self.floor as u64));
        }
        if let Some(&(_, last_end)) = self.hidden.last() {
            suffix.push_str(&format!(
                "-fork-{}-{}",
                self.hidden.len(),
                to_base36(last_end as u64)
            ));
        }
        suffix
    }
}

/// Scans `bytes` for a supported [`StreamSource`] to compute its [`HistoryBoundaryScan`].
///
/// Handles:
/// - `/clear` (Claude) and `context_clear` (OMP/Pi/Kimi) floor detection
/// - `model_change` / `thinking_level_change` (OMP/Pi) and `llm.request` (Kimi) setting capture
/// - Claude branch fork detection via `ovis_kimi_grok_stores::transcript_turns::follow_claude_branch`
/// - Kimi `/undo` hidden ranges via `ovis_kimi_grok_stores::kimi::follow_kimi_undo`
#[must_use]
pub fn scan_history_boundary(source: StreamSource, bytes: &[u8]) -> HistoryBoundaryScan {
    let mut result = HistoryBoundaryScan::default();
    if !source.scans_history_boundary() {
        return result;
    }

    let source_str = source.as_str();
    let clear_needle: &[u8] = if source == StreamSource::ClaudeTranscript {
        b"/clear"
    } else {
        b"context_clear"
    };
    let mut branch = (source == StreamSource::ClaudeTranscript).then(ClaudeBranch::default);
    let mut undo = (source == StreamSource::KimiTranscript).then(KimiUndo::default);

    let mut offset = 0usize;
    while offset < bytes.len() {
        let newline = bytes[offset..]
            .iter()
            .position(|&b| b == b'\n')
            .map(|rel| offset + rel);
        let line_end = newline.unwrap_or(bytes.len());
        let line = &bytes[offset..line_end];
        let next_offset = newline.map_or(bytes.len(), |nl| nl + 1);

        let cleared = contains_subslice(line, clear_needle)
            && std::str::from_utf8(line)
                .ok()
                .and_then(|s| serde_json::from_str::<Value>(s).ok())
                .is_some_and(|v| is_context_clear(&v, source_str));

        if cleared {
            result.floor = offset;
            result.claude.model.clear();
            result.claude.effort.clear();
        } else if newline.is_some() && source != StreamSource::ClaudeTranscript {
            let matches_setting = match source {
                StreamSource::KimiTranscript => contains_subslice(line, b"\"llm.request\""),
                StreamSource::OmpTranscript | StreamSource::PiTranscript => {
                    contains_subslice(line, b"\"model_change\"")
                        || contains_subslice(line, b"\"thinking_level_change\"")
                }
                _ => false,
            };
            if matches_setting
                && let Ok(line_str) = std::str::from_utf8(line)
                && let Ok(entry) = serde_json::from_str::<Value>(line_str)
                && let Some(obj) = entry.as_object()
            {
                let entry_type = obj.get("type").and_then(Value::as_str);
                if source == StreamSource::KimiTranscript {
                    if entry_type == Some("llm.request")
                        && obj.get("kind").and_then(Value::as_str) != Some("compaction")
                    {
                        result.settings.insert(
                            "kimi_request".to_string(),
                            TrackedSetting {
                                offset,
                                end: line_end,
                                line: line_str.to_string(),
                            },
                        );
                    }
                } else if let Some(t @ ("model_change" | "thinking_level_change")) = entry_type {
                    result.settings.insert(
                        t.to_string(),
                        TrackedSetting {
                            offset,
                            end: line_end,
                            line: line_str.to_string(),
                        },
                    );
                }
            }
        }

        if let Some(b) = branch.as_mut()
            && newline.is_some()
            && let Some(entry) = follow_claude_branch(b, line, offset, next_offset, result.floor)
        {
            let set = claude_setting(&entry);
            if let Some(model) = set.model {
                result.claude.model.push(TrackedSetting {
                    offset,
                    end: line_end,
                    line: json!({ "type": "assistant", "message": { "model": model } }).to_string(),
                });
            }
            if let Some(effort) = set.effort {
                result.claude.effort.push(TrackedSetting {
                    offset,
                    end: line_end,
                    line: json!({ "type": "assistant", "effort": effort }).to_string(),
                });
            }
        }

        if let Some(u) = undo.as_mut() {
            follow_kimi_undo(u, line, offset, next_offset);
        }

        offset = next_offset;
    }

    let forks = if let Some(b) = branch.as_ref() {
        claude_forks(b)
    } else if let Some(u) = undo {
        u.undone
    } else {
        Vec::new()
    };
    result.hidden = forks
        .into_iter()
        .filter(|&(_, end)| end > result.floor)
        .collect();
    result
}

/// Assembles the metadata head text for a page starting at `start`, combining the
/// first `METADATA_HEAD_BYTES` from `scan.floor` with any tracked settings recorded
/// between `floor + METADATA_HEAD_BYTES` and `start` (respecting hidden fork ranges).
///
/// Matches `metadataHead` in `ovis/server/conversation.ts:1280` (fixes #279).
#[must_use]
pub fn metadata_head_text(
    source: StreamSource,
    bytes: &[u8],
    scan: &HistoryBoundaryScan,
    start: usize,
) -> String {
    if source == StreamSource::CodexTranscript {
        let head_end = bytes.len().min(METADATA_HEAD_BYTES);
        return String::from_utf8_lossy(&bytes[..head_end]).into_owned();
    }

    let floor = scan.floor.min(bytes.len());
    let end = start
        .min(floor.saturating_add(METADATA_HEAD_BYTES))
        .min(bytes.len());
    let mut head_bytes = bytes[floor..end].to_vec();
    hide_off_branch(&mut head_bytes, floor, &scan.hidden);

    let mut later: Vec<&TrackedSetting> = scan
        .settings
        .values()
        .filter(|s| s.end > end && s.offset < start)
        .collect();
    later.sort_unstable_by_key(|s| s.offset);
    later.dedup_by_key(|s| s.offset);
    let mut lines: Vec<String> = Vec::with_capacity(1 + later.len() + 2);
    lines.push(String::from_utf8_lossy(&head_bytes).into_owned());
    for setting in later {
        lines.push(setting.line.clone());
    }

    let hidden = merged_ranges(&scan.hidden);
    for records in [&scan.claude.model, &scan.claude.effort] {
        let mut idx = count_before(records, |s| s.offset, start);
        while idx > 0 {
            idx -= 1;
            let setting = &records[idx];
            let range_idx = count_before(&hidden, |&(low, _)| low, setting.offset + 1);
            if range_idx > 0 {
                let range = hidden[range_idx - 1];
                if range.1 >= setting.end {
                    idx = count_before(records, |other| other.offset, range.0);
                    continue;
                }
            }
            if setting.end > end {
                lines.push(setting.line.clone());
            }
            break;
        }
    }

    lines.join("\n")
}

fn contains_subslice(haystack: &[u8], needle: &[u8]) -> bool {
    if needle.is_empty() {
        return true;
    }
    haystack.windows(needle.len()).any(|w| w == needle)
}
