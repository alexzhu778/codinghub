//! Incremental transcript reader state, history-boundary reset state machine,
//! live-turn & Pi page cache budgets, and pane/global forget operations.
//!
//! Mirrors `clearScans`, `liveScans`, `settledTurns`, `liveTranscriptTurns`,
//! `cache`, `paneReads`, `paneBindings`, `applyHistoryBoundary`, `newestPage`,
//! `liveTurns`, `incrementalLiveTurn`, `metadataHead`, `piPageCacheUsage`,
//! `liveTurnCacheUsage`, `forgetTranscriptState`, and `forgetPaneTranscriptState`
//! in `ovis/server/conversation.ts`.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};

use indexmap::IndexMap;
use ovis_claude_subagents::claude_subagents::{forget_subagents, subagent_details};
use ovis_claude_transcript::claude_transcript::{
    ClaudeTranscriptOptions, ClaudeTranscriptParser, create_claude_transcript_parser,
};
use ovis_claude_transcript::stubs::SubagentDetail as ClaudeStubSubagentDetail;
use ovis_claude_transcript::transcript_records::{
    OmpTranscriptParser, TranscriptParser, create_omp_transcript_parser, is_context_clear,
};
use ovis_codex_rollout_parser::history::{forget_all_codex_state, forget_codex_state_for};
use ovis_codex_rollout_parser::parser::{CodexTranscriptParser, create_codex_transcript_parser};
use ovis_codex_rollout_parser::paths::read_range;
use ovis_conv_normalize::{
    AbandonedBranches, ClaudeSettingHistory, ConversationMetadata, ConversationTurn,
    IncrementalSource, LIVE_TURN_BYTES, LIVE_TURN_ENTRIES, LiveTurnBudgetBucket,
    METADATA_HEAD_BYTES, MetadataFold, PANE_READS_MAX, PI_PAGE_CACHE_BYTES, ParseTurnsOptions,
    RevisionTracker, StreamSource, TRANSCRIPT_WINDOW_BYTES, TrackedSetting, claude_setting,
    collect_subagent_ids, count_before, merged_ranges, normalize_turn_from_claude,
    omp_reading_options, parse_conversation_metadata, parse_turns, remember_lru, to_base36,
};
use ovis_conversation_and_ledgers::codex_images::forget_omp_blob_types;
use ovis_grok_omp_acp_readers::grok::forget_grok_state;
use ovis_kimi_grok_stores::kimi::{KimiUndo, follow_kimi_undo};
use ovis_kimi_grok_stores::transcript_turns::{
    ClaudeBranch, PromptChain, claude_forks, follow_claude_branch,
};
use ovis_pi_codex_readers::pi_models::pi_catalog_version;
use ovis_pi_codex_readers::pi_tree::PiIndexCache;
use ovis_store_primitives::retention_budget::within_retention_budget;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

use crate::error::ConvPaginationError;
use crate::stream::{TranscriptStream, bytes_before, read_stream, turn_blobs};
use crate::window::{PageSlice, TAIL_WINDOW_BYTES, stream_turn_starts};

const CLEAR_SCANS_LIMIT: usize = 32;
const LIVE_SCANS_LIMIT: usize = 32;
const SETTLED_TURNS_LIMIT: usize = 8;
pub(crate) const PAGE_CACHE_LIMIT: usize = 32;
const PI_MAX_CACHED_ENTRIES: usize = 4;
const CLAUDE_CARRY_BYTES: usize = 8 * 1024 * 1024;

/// Diagnostics returned by [`pi_page_cache_usage`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PiPageCacheUsage {
    pub pages: usize,
    pub settled: usize,
    pub within_budget: bool,
}

/// Diagnostics returned by [`live_turn_cache_usage`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LiveTurnCacheUsage {
    pub paths: Vec<String>,
    pub within_budget: bool,
}

/// Cached rendered page stored in [`TranscriptState::page_cache`].
#[derive(Debug, Clone, Serialize)]
pub(crate) struct CachedPage {
    pub source: StreamSource,
    pub signature: String,
    #[serde(skip)]
    pub header_hash: Vec<u8>,
    #[serde(skip)]
    pub byte_size: usize,
    pub turns: Vec<ConversationTurn>,
    pub metadata: ConversationMetadata,
    pub cursor: Option<String>,
    pub abandoned: Option<AbandonedBranches>,
}

/// Cached backward-read byte window for scroll-up pagination without re-reading disk.
#[derive(Debug, Clone)]
pub(crate) struct TailWindow {
    pub id: String,
    pub source: StreamSource,
    pub start: usize,
    pub end: usize,
    pub bytes: Vec<u8>,
}

pub(crate) const MAX_PAGE_CACHE_BYTES: usize = 32 * 1024 * 1024;
const MAX_TAIL_WINDOWS: usize = 8;
const MAX_TAIL_WINDOW_BYTES: usize = 32 * 1024 * 1024;

#[derive(Debug, Clone)]
pub(crate) struct ClearScanEntry {
    pub id: String,
    pub source: StreamSource,
    pub scanned: usize,
    pub floor: usize,
    pub tail: Vec<u8>,
    pub settings: IndexMap<String, TrackedSetting>,
    pub branch: Option<ClaudeBranch>,
    pub claude: Option<ClaudeSettingHistory>,
    pub undo: Option<KimiUndo>,
}

#[derive(Debug, Clone)]
pub(crate) struct LiveScan {
    pub id: String,
    pub source: StreamSource,
    pub scanned: usize,
    pub starts: Vec<usize>,
    pub tail: Vec<u8>,
    pub chain: PromptChain,
}

#[derive(Debug, Clone, Serialize)]
pub(crate) struct SettledTurns {
    pub source: StreamSource,
    pub id: String,
    pub start: usize,
    pub end: usize,
    pub turns: Vec<ConversationTurn>,
    pub metadata: ConversationMetadata,
    #[serde(skip)]
    pub tail: Vec<u8>,
    pub task_titles: HashMap<String, String>,
    pub noticed: HashSet<String>,
    pub inherited: HashMap<String, String>,
    pub observed_end: usize,
    #[serde(skip)]
    pub fold: MetadataFold,
    pub pi_agent_dir: Option<Option<PathBuf>>,
    pub catalogs: Option<String>,
    #[serde(skip)]
    pub byte_size: usize,
}

enum IncrementalParser {
    Codex(CodexTranscriptParser),
    Claude(Box<ClaudeTranscriptParser>),
    Omp(OmpTranscriptParser),
}

impl IncrementalParser {
    fn write(&mut self, text: &str) {
        match self {
            Self::Codex(p) => p.write_chunk(text),
            Self::Claude(p) => p.write(text),
            Self::Omp(p) => p.write(text),
        }
    }

    fn snapshot(&self, tail: &str) -> Result<Vec<ConversationTurn>, ConvPaginationError> {
        let raw = match self {
            Self::Codex(p) => p.snapshot_turns(tail),
            Self::Claude(p) => p.snapshot(tail),
            Self::Omp(p) => p.snapshot(tail),
        };
        let mut out = Vec::with_capacity(raw.len());
        for turn in raw {
            out.push(normalize_turn_from_claude(turn)?);
        }
        Ok(out)
    }
}

struct ClaudeSubagentCache {
    ids: HashSet<String>,
    details: HashMap<String, ClaudeStubSubagentDetail>,
}

pub(crate) struct LiveTranscriptTurn {
    pub source: IncrementalSource,
    pub id: String,
    pub start: usize,
    pub page_start: usize,
    pub prefix_boundary: Vec<u8>,
    pub scanned: usize,
    pub boundary: Vec<u8>,
    pub content_hash: Option<String>,
    parser: IncrementalParser,
    pub metadata: ConversationMetadata,
    pub fold: MetadataFold,
    pub pi_agent_dir: Option<Option<PathBuf>>,
    pub catalogs: Option<String>,
    subagents: Option<ClaudeSubagentCache>,
}

#[derive(Debug, Clone, Default)]
pub struct PaneReads {
    pub paths: HashSet<String>,
    pub sessions: HashSet<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PaneBinding {
    pub key: String,
    pub generation: u64,
}

/// Complete in-memory pagination, incremental reader, and cache state for
/// `ovis-conv-pagination`.
///
/// Can be instantiated independently per test/harness or accessed through the
/// process-wide singleton helpers ([`global_state`], [`forget_transcript_state`],
/// [`forget_pane_transcript_state`], [`pi_page_cache_usage`], [`live_turn_cache_usage`]).
pub struct TranscriptState {
    pub(crate) revisions: RevisionTracker,
    pub(crate) pi_tree: PiIndexCache,
    pub(crate) file_revisions: HashMap<String, RevisionTracker>,
    pub(crate) file_pi_trees: HashMap<String, PiIndexCache>,
    pub(crate) forgotten_paths: HashMap<String, u64>,
    pub(crate) page_cache: IndexMap<String, CachedPage>,
    pub(crate) tail_windows: IndexMap<String, TailWindow>,
    pub(crate) clear_scans: IndexMap<String, ClearScanEntry>,
    pub(crate) live_scans: IndexMap<String, LiveScan>,
    pub(crate) settled_turns: IndexMap<String, SettledTurns>,
    pub(crate) live_turns: IndexMap<String, LiveTranscriptTurn>,
    pub(crate) pane_reads: IndexMap<String, PaneReads>,
    pub(crate) pane_bindings: IndexMap<String, PaneBinding>,
    pub(crate) binding_count: u64,
    pub(crate) written_sessions: HashSet<String>,
    pub(crate) forgets: u64,
    pub(crate) forgotten_floor: u64,
    pub(crate) forgotten_panes: IndexMap<String, u64>,
}

impl Default for TranscriptState {
    fn default() -> Self {
        Self::new()
    }
}

impl TranscriptState {
    /// Creates an empty [`TranscriptState`].
    #[must_use]
    pub fn new() -> Self {
        Self {
            revisions: RevisionTracker::new(),
            pi_tree: PiIndexCache::new(),
            file_revisions: HashMap::new(),
            file_pi_trees: HashMap::new(),
            forgotten_paths: HashMap::new(),
            page_cache: IndexMap::new(),
            tail_windows: IndexMap::new(),
            clear_scans: IndexMap::new(),
            live_scans: IndexMap::new(),
            settled_turns: IndexMap::new(),
            live_turns: IndexMap::new(),
            pane_reads: IndexMap::new(),
            pane_bindings: IndexMap::new(),
            binding_count: 0,
            written_sessions: HashSet::new(),
            forgets: 0,
            forgotten_floor: 0,
            forgotten_panes: IndexMap::new(),
        }
    }

    /// Records that `pane_id` read transcript `path` so [`Self::forget_pane_transcript_state`]
    /// can evict unshared file state when the pane closes.
    pub fn remember_pane_read(&mut self, pane_id: &str, path: &str) {
        let mut reads = self.pane_reads.shift_remove(pane_id).unwrap_or_default();
        reads.paths.insert(path.to_string());
        remember_lru(
            &mut self.pane_reads,
            pane_id.to_string(),
            reads,
            PANE_READS_MAX,
        );
    }

    /// Records that `pane_id` observed `session` so unshared session markers can be evicted.
    pub fn remember_pane_session(&mut self, pane_id: &str, session: &str) {
        let mut reads = self.pane_reads.shift_remove(pane_id).unwrap_or_default();
        reads.sessions.insert(session.to_string());
        remember_lru(
            &mut self.pane_reads,
            pane_id.to_string(),
            reads,
            PANE_READS_MAX,
        );
    }

    /// Notes a `(source, path)` binding for `pane_id` and returns its binding generation.
    pub fn note_binding(&mut self, pane_id: &str, source: &str, path: &str) -> u64 {
        let key = format!("{source}\0{path}");
        let generation = match self.pane_bindings.get(pane_id) {
            Some(prev) if prev.key == key => prev.generation,
            _ => {
                self.binding_count = self.binding_count.saturating_add(1);
                self.binding_count
            }
        };
        remember_lru(
            &mut self.pane_bindings,
            pane_id.to_string(),
            PaneBinding { key, generation },
            PANE_READS_MAX,
        );
        generation
    }

    /// Returns `true` if `pane_id` has been rebound away from `generation`.
    #[must_use]
    pub fn is_rebound(&self, pane_id: &str, generation: u64) -> bool {
        self.pane_bindings
            .get(pane_id)
            .is_none_or(|b| b.generation != generation)
    }

    /// Returns `true` if global or pane-specific forget occurred after sequence `at`.
    #[must_use]
    pub fn forgotten_since(&self, pane_id: &str, at: u64) -> bool {
        self.forgotten_floor > at || self.forgotten_panes.get(pane_id).copied().unwrap_or(0) > at
    }

    /// Returns the current global forget sequence number.
    #[must_use]
    pub const fn forget_sequence(&self) -> u64 {
        self.forgets
    }

    /// Incrementally scans `stream` for `/clear` / `context_clear` floors, settings,
    /// Claude branch forks, and Kimi `/undo` hidden ranges, resetting on stream identity
    /// change, truncation, or prefix rewrite.
    ///
    /// Mirrors `applyHistoryBoundary` in `ovis/server/conversation.ts:775-916`.
    pub fn apply_history_boundary(
        &mut self,
        path: &str,
        stream: &mut TranscriptStream,
        source: StreamSource,
    ) -> Result<(), ConvPaginationError> {
        if !source.scans_history_boundary() {
            return Ok(());
        }

        let mut scan = match self.clear_scans.get(path) {
            Some(prev)
                if prev.id == stream.id
                    && prev.source == source
                    && prev.scanned <= stream.length
                    && bytes_before(stream, prev.scanned)? == prev.tail =>
            {
                prev.clone()
            }
            _ => ClearScanEntry {
                id: stream.id.clone(),
                source,
                scanned: 0,
                floor: 0,
                tail: Vec::new(),
                settings: IndexMap::new(),
                branch: (source == StreamSource::ClaudeTranscript).then(ClaudeBranch::default),
                claude: (source == StreamSource::ClaudeTranscript)
                    .then(ClaudeSettingHistory::default),
                undo: (source == StreamSource::KimiTranscript).then(KimiUndo::default),
            },
        };

        let clear_needle: &[u8] = if source == StreamSource::ClaudeTranscript {
            b"/clear"
        } else {
            b"context_clear"
        };
        let source_str = source.as_str();
        let carry_limit = if scan.branch.is_some() {
            CLAUDE_CARRY_BYTES
        } else {
            METADATA_HEAD_BYTES
        };

        let mut position = scan.scanned;
        let mut carry: Vec<u8> = Vec::new();
        let mut skipping = false;

        let is_clear = |line: &[u8]| -> bool {
            contains_subslice(line, clear_needle)
                && std::str::from_utf8(line)
                    .ok()
                    .and_then(|s| serde_json::from_str::<Value>(s).ok())
                    .is_some_and(|v| is_context_clear(&v, source_str))
        };

        while position < stream.length {
            let end = stream
                .length
                .min(position.saturating_add(TRANSCRIPT_WINDOW_BYTES));
            let read = read_stream(stream, position, end)?;
            let base = position.saturating_sub(carry.len());
            let mut bytes = carry;
            bytes.extend_from_slice(&read);
            let mut offset = 0usize;

            while let Some(rel_nl) = bytes[offset..].iter().position(|&b| b == b'\n') {
                let newline = offset + rel_nl;
                let line = &bytes[offset..newline];

                if !skipping && is_clear(line) {
                    scan.floor = base + offset;
                    if let Some(claude) = scan.claude.as_mut() {
                        claude.model.clear();
                        claude.effort.clear();
                    }
                } else if !skipping && source != StreamSource::ClaudeTranscript {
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
                                scan.settings.insert(
                                    "kimi_request".to_string(),
                                    TrackedSetting {
                                        offset: base + offset,
                                        end: base + newline,
                                        line: line_str.to_string(),
                                    },
                                );
                            }
                        } else if let Some(t @ ("model_change" | "thinking_level_change")) =
                            entry_type
                        {
                            scan.settings.insert(
                                t.to_string(),
                                TrackedSetting {
                                    offset: base + offset,
                                    end: base + newline,
                                    line: line_str.to_string(),
                                },
                            );
                        }
                    }
                }

                if let Some(branch) = scan.branch.as_mut() {
                    if skipping {
                        branch.last = None;
                    } else if let Some(entry) = follow_claude_branch(
                        branch,
                        line,
                        base + offset,
                        base + newline + 1,
                        scan.floor,
                    ) && let Some(claude) = scan.claude.as_mut()
                    {
                        let set = claude_setting(&entry);
                        if let Some(model) = set.model {
                            claude.model.push(TrackedSetting {
                                offset: base + offset,
                                end: base + newline,
                                line: json!({ "type": "assistant", "message": { "model": model } })
                                    .to_string(),
                            });
                        }
                        if let Some(effort) = set.effort {
                            claude.effort.push(TrackedSetting {
                                offset: base + offset,
                                end: base + newline,
                                line: json!({ "type": "assistant", "effort": effort }).to_string(),
                            });
                        }
                    }
                }

                if !skipping && let Some(undo) = scan.undo.as_mut() {
                    follow_kimi_undo(undo, line, base + offset, base + newline + 1);
                }

                skipping = false;
                offset = newline + 1;
                scan.scanned = base + offset;
            }

            carry = bytes[offset..].to_vec();
            if carry.len() > carry_limit {
                if let Some(undo) = scan.undo.as_mut() {
                    let prefix_len = carry.len().min(512);
                    let prefix = &carry[..prefix_len];
                    if contains_subslice(prefix, b"\"context.append_message\"")
                        && contains_subslice(prefix, b"\"role\":\"user\"")
                    {
                        undo.anchors.clear();
                    }
                }
                carry.clear();
                skipping = true;
            }
            position = end;
        }

        scan.tail = bytes_before(stream, scan.scanned)?;
        stream.floor = if !skipping && !carry.is_empty() && is_clear(&carry) {
            stream.length.saturating_sub(carry.len())
        } else {
            scan.floor
        };
        if stream.floor > 0 {
            stream.id.push_str("-clear-");
            stream.id.push_str(&to_base36(stream.floor as u64));
        }

        let mut undone = scan
            .undo
            .as_ref()
            .map_or_else(Vec::new, |u| u.undone.clone());
        if let Some(undo) = scan.undo.as_ref()
            && !skipping
            && !carry.is_empty()
        {
            let mut final_undo = undo.clone();
            follow_kimi_undo(
                &mut final_undo,
                &carry,
                stream.length.saturating_sub(carry.len()),
                stream.length,
            );
            undone = final_undo.undone;
        }

        let forks = if let Some(branch) = scan.branch.as_ref() {
            claude_forks(branch)
        } else {
            undone
        };
        let hidden: Vec<(usize, usize)> = forks
            .into_iter()
            .filter(|&(_, end)| end > stream.floor)
            .collect();
        if let Some(&(_, last_end)) = hidden.last() {
            stream.id.push_str(&format!(
                "-fork-{}-{}",
                hidden.len(),
                to_base36(last_end as u64)
            ));
            stream.hidden = hidden;
        }

        remember_lru(
            &mut self.clear_scans,
            path.to_string(),
            scan,
            CLEAR_SCANS_LIMIT,
        );
        Ok(())
    }

    /// Incrementally scans the trailing `TRANSCRIPT_WINDOW_BYTES` of `stream` to locate
    /// the start offset of the newest `prompts` user prompts.
    ///
    /// Mirrors `newestPage` in `ovis/server/conversation.ts:1040-1067`.
    pub fn newest_page(
        &mut self,
        path: &str,
        stream: &TranscriptStream,
        source: StreamSource,
        prompts: usize,
    ) -> Result<Option<(usize, Vec<usize>)>, ConvPaginationError> {
        let from = stream.floor.max(stream.length.saturating_sub(TAIL_WINDOW_BYTES));
        if let Some(ref precomputed) = stream.prompt_starts {
            let starts: Vec<usize> = precomputed
                .iter()
                .copied()
                .filter(|&at| at >= from)
                .collect();
            let start = if starts.len() > prompts {
                Some(starts[starts.len() - prompts])
            } else if from == stream.floor {
                Some(stream.floor)
            } else {
                starts.first().copied()
            };
            return Ok(start.map(|s| (s, starts)));
        }

        let mut scan = match self.live_scans.get(path) {
            Some(prev)
                if prev.id == stream.id
                    && prev.source == source
                    && prev.scanned <= stream.length
                    && prev.scanned >= from
                    && bytes_before(stream, prev.scanned)? == prev.tail =>
            {
                prev.clone()
            }
            _ => LiveScan {
                id: stream.id.clone(),
                source,
                scanned: from,
                starts: Vec::new(),
                tail: bytes_before(stream, from)?,
                chain: PromptChain::default(),
            },
        };

        let mut pending: Vec<usize> = Vec::new();
        if scan.scanned < stream.length {
            let bytes = read_stream(stream, scan.scanned, stream.length)?;
            let complete = bytes
                .iter()
                .rposition(|&b| b == b'\n')
                .map_or(0, |nl| nl + 1);
            let blobs = turn_blobs(stream, source);
            for offset in stream_turn_starts(
                &bytes[..complete],
                source,
                &mut scan.chain,
                blobs.as_deref(),
            ) {
                scan.starts.push(scan.scanned + offset);
            }
            let mut pending_chain = scan.chain.clone();
            pending = stream_turn_starts(
                &bytes[complete..],
                source,
                &mut pending_chain,
                blobs.as_deref(),
            )
            .into_iter()
            .map(|offset| scan.scanned + complete + offset)
            .collect();
            scan.scanned += complete;
            scan.tail = bytes_before(stream, scan.scanned)?;
        }

        if let Some(first_valid) = scan.starts.iter().position(|&off| off >= from) {
            if first_valid > 0 {
                scan.starts.drain(0..first_valid);
            }
        } else {
            scan.starts.clear();
        }

        let starts = if pending.is_empty() {
            scan.starts.clone()
        } else {
            let mut combined = scan.starts.clone();
            combined.extend(pending);
            combined
        };
        remember_lru(
            &mut self.live_scans,
            path.to_string(),
            scan,
            LIVE_SCANS_LIMIT,
        );

        let start = if starts.len() > prompts {
            Some(starts[starts.len() - prompts])
        } else if from == stream.floor {
            Some(stream.floor)
        } else {
            starts.first().copied()
        };
        Ok(start.map(|s| (s, starts)))
    }

    /// Assembles the metadata head text for a page starting at `start`, combining the
    /// first `METADATA_HEAD_BYTES` from `stream.floor` with tracked settings recorded
    /// between `floor + METADATA_HEAD_BYTES` and `start`.
    ///
    /// Mirrors `metadataHead` in `ovis/server/conversation.ts:1280-1300`.
    pub fn metadata_head(
        &self,
        path: &Path,
        stream: &TranscriptStream,
        source: StreamSource,
        start: usize,
    ) -> Result<String, ConvPaginationError> {
        if source == StreamSource::CodexTranscript {
            return read_range(path, 0, METADATA_HEAD_BYTES as u64)
                .map_err(|_| ConvPaginationError::unavailable("transcript_missing"));
        }

        let end = start.min(stream.floor.saturating_add(METADATA_HEAD_BYTES));
        let head_bytes = read_stream(stream, stream.floor, end)?;
        let path_key = path.to_string_lossy();
        let scan = self.clear_scans.get(path_key.as_ref());

        let mut later: Vec<&TrackedSetting> = scan
            .map(|s| {
                s.settings
                    .values()
                    .filter(|setting| setting.end > end && setting.offset < start)
                    .collect()
            })
            .unwrap_or_default();
        later.sort_unstable_by_key(|s| s.offset);
        later.dedup_by_key(|s| s.offset);

        let mut parts: Vec<String> = Vec::with_capacity(1 + later.len() + 2);
        parts.push(String::from_utf8_lossy(&head_bytes).into_owned());
        for setting in later {
            parts.push(setting.line.clone());
        }

        if let Some(claude) = scan.and_then(|s| s.claude.as_ref()) {
            let hidden = merged_ranges(&stream.hidden);
            for records in [&claude.model, &claude.effort] {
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
                        parts.push(setting.line.clone());
                    }
                    break;
                }
            }
        }

        Ok(parts.join("\n"))
    }

    /// Parses the newest page using settled-turn caching plus incremental live-turn parsing.
    ///
    /// Mirrors `liveTurns` in `ovis/server/conversation.ts:1302-1337`.
    pub fn live_turns(
        &mut self,
        path: &Path,
        stream: &TranscriptStream,
        source: StreamSource,
        start: usize,
        starts: &[usize],
        pi_agent_dir: Option<Option<&Path>>,
    ) -> Result<(Vec<ConversationTurn>, ConversationMetadata), ConvPaginationError> {
        let path_str = path.to_string_lossy().to_string();
        let last = start.max(starts.last().copied().unwrap_or(start));
        let key = format!("{path_str}\0{}\0{start}", source.as_str());
        let owned_pi_dir: Option<Option<PathBuf>> =
            pi_agent_dir.map(|inner| inner.map(Path::to_path_buf));
        let catalogs = if source == StreamSource::PiTranscript {
            match pi_agent_dir {
                Some(Some(dir)) => Some(pi_catalog_version(dir)),
                Some(None) => None,
                None => None,
            }
        } else {
            None
        };

        let mut settled = match self.settled_turns.get(&key) {
            Some(prev)
                if prev.source == source
                    && prev.id == stream.id
                    && prev.end <= last
                    && bytes_before(stream, prev.end)? == prev.tail
                    && prev.pi_agent_dir == owned_pi_dir
                    && prev.catalogs == catalogs =>
            {
                prev.clone()
            }
            _ => {
                let head = if start > stream.floor {
                    self.metadata_head(path, stream, source, start)?
                } else {
                    String::new()
                };
                let prefix_key = format!("{path_str}\0{}\0", source.as_str());
                let kept: Option<SettledTurns> = self
                    .settled_turns
                    .iter()
                    .filter(|(other, page)| {
                        other.starts_with(&prefix_key)
                            && page.source == source
                            && page.id == stream.id
                            && page.start < start
                    })
                    .max_by_key(|(_, page)| page.start)
                    .map(|(_, page)| page.clone());

                let mut inherited = match &kept {
                    None => HashMap::new(),
                    Some(k) if k.end <= start => k.task_titles.clone(),
                    Some(k) => k.inherited.clone(),
                };
                if let Some(k) = kept {
                    let from = if k.end <= start { k.end } else { k.start };
                    let to = start.min(k.observed_end);
                    if to > from {
                        let gap_bytes = read_stream(stream, from, to)?;
                        let gap_text = String::from_utf8_lossy(&gap_bytes);
                        let mut opts = ParseTurnsOptions {
                            task_titles: inherited.clone(),
                            noticed: HashSet::new(),
                            max_turns: usize::MAX,
                        };
                        let _ = parse_turns(source, Some(path), &gap_text, &mut opts)?;
                        inherited = opts.task_titles;
                    }
                }
                let mut fold = MetadataFold::default();
                let pi_dir_ref = pi_agent_dir.flatten();
                let metadata = parse_conversation_metadata(
                    &format!("{head}\n"),
                    source.into(),
                    None,
                    pi_dir_ref,
                    Some(&mut fold),
                );
                SettledTurns {
                    source,
                    id: stream.id.clone(),
                    start,
                    end: start,
                    turns: Vec::new(),
                    metadata,
                    tail: bytes_before(stream, start)?,
                    task_titles: inherited.clone(),
                    noticed: HashSet::new(),
                    inherited,
                    observed_end: stream.length,
                    fold,
                    pi_agent_dir: owned_pi_dir.clone(),
                    catalogs: catalogs.clone(),
                    byte_size: 0,
                }
            }
        };

        if settled.end < last {
            let chunk_bytes = read_stream(stream, settled.end, last)?;
            let text = String::from_utf8_lossy(&chunk_bytes);
            let mut opts = ParseTurnsOptions {
                task_titles: settled.task_titles.clone(),
                noticed: settled.noticed.clone(),
                max_turns: usize::MAX,
            };
            let new_turns = parse_turns(source, Some(path), &text, &mut opts)?;
            settled.task_titles = opts.task_titles;
            settled.noticed = opts.noticed;
            settled.turns.extend(new_turns);
            let pi_dir_ref = pi_agent_dir.flatten();
            settled.metadata = parse_conversation_metadata(
                &text,
                source.into(),
                Some(&settled.metadata),
                pi_dir_ref,
                Some(&mut settled.fold),
            );
            settled.end = last;
            settled.tail = bytes_before(stream, last)?;
        }

        settled.observed_end = stream.length;
        remember_settled_page(
            &mut self.settled_turns,
            key,
            settled.clone(),
            SETTLED_TURNS_LIMIT,
        );

        if let Some(inc_source) = source.to_incremental() {
            let (live_turns, live_meta) =
                self.incremental_live_turn(path, stream, inc_source, last, &settled)?;
            let mut combined = settled.turns;
            combined.extend(live_turns);
            return Ok((combined, live_meta));
        }

        let tail_bytes = read_stream(stream, last, stream.length)?;
        let tail_text = String::from_utf8_lossy(&tail_bytes);
        let mut opts = ParseTurnsOptions {
            task_titles: settled.task_titles.clone(),
            noticed: settled.noticed.clone(),
            max_turns: usize::MAX,
        };
        let mut combined = settled.turns;
        combined.extend(parse_turns(source, Some(path), &tail_text, &mut opts)?);
        let mut fold_copy = settled.fold.clone();
        let pi_dir_ref = pi_agent_dir.flatten();
        let metadata = parse_conversation_metadata(
            &tail_text,
            source.into(),
            Some(&settled.metadata),
            pi_dir_ref,
            Some(&mut fold_copy),
        );
        Ok((combined, metadata))
    }

    fn incremental_live_turn(
        &mut self,
        path: &Path,
        stream: &TranscriptStream,
        source: IncrementalSource,
        start: usize,
        before: &SettledTurns,
    ) -> Result<(Vec<ConversationTurn>, ConversationMetadata), ConvPaginationError> {
        let path_key = path.to_string_lossy().to_string();
        let stream_source = match source {
            IncrementalSource::CodexTranscript => StreamSource::CodexTranscript,
            IncrementalSource::OmpTranscript => StreamSource::OmpTranscript,
            IncrementalSource::ClaudeTranscript => StreamSource::ClaudeTranscript,
            IncrementalSource::PiTranscript => StreamSource::PiTranscript,
        };

        let mut cached = self.live_turns.shift_remove(&path_key);
        if let Some(ref c) = cached
            && (c.source != source
                || c.id != stream.id
                || c.start != start
                || c.page_start != before.start
                || c.prefix_boundary != before.tail
                || c.pi_agent_dir != before.pi_agent_dir
                || c.catalogs != before.catalogs
                || c.scanned > stream.length
                || bytes_before(stream, c.scanned)? != c.boundary)
        {
            cached = None;
        }

        let mut latest_details: Option<HashMap<String, ClaudeStubSubagentDetail>> = None;
        if let Some(ref c) = cached
            && let Some(ref sub) = c.subagents
        {
            let fetched = fetch_claude_subagent_details(path, &sub.ids);
            let mut changed = false;
            for id in &sub.ids {
                let prev = sub.details.get(id);
                let curr = fetched.get(id);
                if prev.map(|d| (&d.title, &d.agent)) != curr.map(|d| (&d.title, &d.agent)) {
                    changed = true;
                    break;
                }
            }
            if changed {
                cached = None;
            } else {
                latest_details = Some(fetched);
            }
        }

        let current_bytes = if source == IncrementalSource::CodexTranscript {
            None
        } else {
            Some(read_stream(stream, start, stream.length)?)
        };

        let mut digest = current_bytes.as_ref().map(|_| Sha256::new());
        if let (Some(bytes), Some(c), Some(hasher)) =
            (current_bytes.as_ref(), cached.as_ref(), digest.as_mut())
        {
            let prefix_len = c.scanned.saturating_sub(start).min(bytes.len());
            hasher.update(&bytes[..prefix_len]);
            let hex = sha256_hex(&hasher.clone().finalize());
            if c.content_hash.as_deref() != Some(hex.as_str()) {
                cached = None;
                latest_details = None;
                *hasher = Sha256::new();
            }
        }

        // For Claude, pre-check if newly arrived text/tail introduces subagent IDs not yet
        // in the cached parser's snapshot; if so, rebuild parser cleanly with updated details.
        if source == IncrementalSource::ClaudeTranscript
            && let (Some(bytes), Some(c)) = (current_bytes.as_ref(), cached.as_ref())
        {
            let rel_start = c.scanned.saturating_sub(start).min(bytes.len());
            let new_slice = String::from_utf8_lossy(&bytes[rel_start..]);
            if new_slice.contains("<task-notification>") {
                let mut ids = c
                    .subagents
                    .as_ref()
                    .map_or_else(HashSet::new, |s| s.ids.clone());
                collect_subagent_ids(&new_slice, &mut ids);
                let fetched = fetch_claude_subagent_details(path, &ids);
                if c.subagents.as_ref().is_some_and(|s| s.details != fetched) {
                    cached = None;
                    latest_details = Some(fetched);
                    if let Some(hasher) = digest.as_mut() {
                        *hasher = Sha256::new();
                    }
                }
            }
        }

        let mut entry = match cached {
            Some(c) => c,
            None => {
                let subagents = if source == IncrementalSource::ClaudeTranscript {
                    let mut ids = HashSet::new();
                    if let Some(bytes) = current_bytes.as_ref() {
                        let full = String::from_utf8_lossy(bytes);
                        collect_subagent_ids(&full, &mut ids);
                    }
                    let details = match latest_details.take() {
                        Some(d) => d,
                        None if !ids.is_empty() => fetch_claude_subagent_details(path, &ids),
                        None => HashMap::new(),
                    };
                    Some(ClaudeSubagentCache { ids, details })
                } else {
                    None
                };
                let parser = match source {
                    IncrementalSource::CodexTranscript => {
                        IncrementalParser::Codex(create_codex_transcript_parser(None))
                    }
                    IncrementalSource::ClaudeTranscript => {
                        let details = subagents
                            .as_ref()
                            .map_or_else(HashMap::new, |s| s.details.clone());
                        IncrementalParser::Claude(Box::new(create_claude_transcript_parser(
                            ClaudeTranscriptOptions {
                                subagents: details,
                                noticed: before.noticed.clone(),
                            },
                        )))
                    }
                    IncrementalSource::OmpTranscript | IncrementalSource::PiTranscript => {
                        IncrementalParser::Omp(create_omp_transcript_parser(omp_reading_options(
                            stream_source,
                            Some(path),
                            Some(before.task_titles.clone()),
                        )))
                    }
                };
                LiveTranscriptTurn {
                    source,
                    id: stream.id.clone(),
                    start,
                    page_start: before.start,
                    prefix_boundary: before.tail.clone(),
                    scanned: start,
                    boundary: bytes_before(stream, start)?,
                    content_hash: None,
                    parser,
                    metadata: before.metadata.clone(),
                    fold: before.fold.clone(),
                    pi_agent_dir: before.pi_agent_dir.clone(),
                    catalogs: before.catalogs.clone(),
                    subagents,
                }
            }
        };

        let delta_bytes: Vec<u8> = match current_bytes.as_ref() {
            Some(bytes) => {
                let rel = entry.scanned.saturating_sub(start).min(bytes.len());
                bytes[rel..].to_vec()
            }
            None => read_stream(stream, entry.scanned, stream.length)?,
        };
        let complete = delta_bytes
            .iter()
            .rposition(|&b| b == b'\n')
            .map_or(0, |nl| nl + 1);
        let text = String::from_utf8_lossy(&delta_bytes[..complete]).into_owned();
        let tail = String::from_utf8_lossy(&delta_bytes[complete..]).into_owned();

        if let Some(sub) = entry.subagents.as_mut() {
            collect_subagent_ids(&text, &mut sub.ids);
        }

        let pi_dir_ref = entry.pi_agent_dir.as_ref().and_then(|o| o.as_deref());
        if complete > 0 {
            entry.parser.write(&text);
            entry.metadata = parse_conversation_metadata(
                &text,
                stream_source.into(),
                Some(&entry.metadata),
                pi_dir_ref,
                Some(&mut entry.fold),
            );
            entry.scanned = entry.scanned.saturating_add(complete);
            entry.boundary = bytes_before(stream, entry.scanned)?;
        }
        if let Some(mut hasher) = digest {
            hasher.update(&delta_bytes[..complete]);
            entry.content_hash = Some(sha256_hex(&hasher.finalize()));
        }

        let turns = entry.parser.snapshot(&tail)?;
        let mut tail_fold = entry.fold.clone();
        let metadata = parse_conversation_metadata(
            &tail,
            stream_source.into(),
            Some(&entry.metadata),
            pi_dir_ref,
            Some(&mut tail_fold),
        );

        let bucket = source.budget_bucket();
        self.live_turns.insert(path_key, entry);
        enforce_live_turn_budget(&mut self.live_turns, bucket);

        Ok((turns, metadata))
    }

    /// Retention diagnostics for Pi cached pages and settled turns.
    ///
    /// Mirrors `piPageCacheUsage` in `ovis/server/conversation.ts:1340-1344`.
    #[must_use]
    pub fn pi_page_cache_usage(&self) -> PiPageCacheUsage {
        let pages: Vec<&CachedPage> = self
            .page_cache
            .values()
            .filter(|item| item.source == StreamSource::PiTranscript)
            .collect();
        let settled: Vec<&SettledTurns> = self
            .settled_turns
            .values()
            .filter(|item| item.source == StreamSource::PiTranscript)
            .collect();
        let pages_ok = pages.iter().all(|item| {
            serde_json::to_value(item)
                .map(|v| within_retention_budget(&v, PI_PAGE_CACHE_BYTES))
                .unwrap_or(false)
        });
        let settled_ok = settled.iter().all(|item| {
            serde_json::to_value(item)
                .map(|v| within_retention_budget(&v, PI_PAGE_CACHE_BYTES))
                .unwrap_or(false)
        });
        PiPageCacheUsage {
            pages: pages.len(),
            settled: settled.len(),
            within_budget: pages_ok && settled_ok,
        }
    }

    /// Retention diagnostics for live transcript turns across budget buckets.
    ///
    /// Mirrors `liveTurnCacheUsage` in `ovis/server/conversation.ts:1347-1354`.
    #[must_use]
    pub fn live_turn_cache_usage(&self) -> LiveTurnCacheUsage {
        let buckets = [
            LiveTurnBudgetBucket::CodexOmpClaude,
            LiveTurnBudgetBucket::Pi,
        ];
        let within_budget = buckets.iter().all(|&bucket| {
            let mut count = 0usize;
            let mut retained = 0usize;
            for turn in self.live_turns.values() {
                if turn.source.budget_bucket() == bucket {
                    count += 1;
                    retained = retained.saturating_add(turn.scanned.saturating_sub(turn.start));
                }
            }
            count <= LIVE_TURN_ENTRIES && retained <= LIVE_TURN_BYTES
        });
        LiveTurnCacheUsage {
            paths: self.live_turns.keys().cloned().collect(),
            within_budget,
        }
    }

    /// Clears all transcript, revision, scan, cache, and pane tracking state, as well
    /// as underlying baseline store caches for supported engines.
    ///
    /// Mirrors `forgetTranscriptState` in `ovis/server/conversation.ts:1361-1393`.
    pub fn forget_transcript_state(&mut self) {
        self.forgets = self.forgets.saturating_add(1);
        self.forgotten_floor = self.forgets;
        self.forgotten_panes.clear();
        self.forgotten_paths.clear();
        self.file_revisions.clear();
        self.file_pi_trees.clear();
        self.page_cache.clear();
        self.tail_windows.clear();
        self.written_sessions.clear();
        self.live_scans.clear();
        self.settled_turns.clear();
        self.live_turns.clear();
        self.revisions.clear();
        self.clear_scans.clear();
        self.pane_reads.clear();
        self.pane_bindings.clear();
        self.pi_tree.forget_all();
        forget_subagents();
        forget_omp_blob_types();
        forget_all_codex_state();
        forget_grok_state(None);
    }

    /// Evicts cached transcript state exclusively associated with `pane_id`, preserving
    /// file/session state still shared by other active panes.
    ///
    /// Mirrors `forgetPaneTranscriptState` in `ovis/server/conversation.ts:1395-1436`.
    pub fn forget_pane_transcript_state(&mut self, pane_id: &str) {
        self.forgets = self.forgets.saturating_add(1);
        self.forgotten_panes.shift_remove(pane_id);
        self.forgotten_panes
            .insert(pane_id.to_string(), self.forgets);
        while self.forgotten_panes.len() > PANE_READS_MAX {
            if let Some((_, at)) = self.forgotten_panes.shift_remove_index(0) {
                self.forgotten_floor = self.forgotten_floor.max(at);
            }
        }
        let reads = self.pane_reads.shift_remove(pane_id);
        self.pane_bindings.shift_remove(pane_id);
        let Some(reads) = reads else {
            return;
        };

        for session in &reads.sessions {
            let shared = self
                .pane_reads
                .values()
                .any(|other| other.sessions.contains(session));
            if !shared {
                self.written_sessions.remove(session);
            }
        }

        for path in &reads.paths {
            let shared = self
                .pane_reads
                .values()
                .any(|other| other.paths.contains(path));
            if shared {
                continue;
            }
            let prefix = format!("{path}\0");
            self.forgotten_paths.insert(path.clone(), self.forgets);
            self.file_revisions.remove(path);
            self.file_pi_trees.remove(path);
            self.page_cache.retain(|k, _| !k.starts_with(&prefix));
            self.tail_windows.shift_remove(path);
            self.revisions.forget(Path::new(path));
            self.live_scans.shift_remove(path);
            self.settled_turns.retain(|k, _| !k.starts_with(&prefix));
            self.live_turns.shift_remove(path);
            self.clear_scans.shift_remove(path);
            self.pi_tree.forget(Path::new(path));
            forget_codex_state_for(Path::new(path));
            forget_grok_state(Some(path));
        }
    }
}

pub(crate) fn cached_page_bytes(map: &IndexMap<String, CachedPage>) -> usize {
    map.values().map(|v| v.byte_size).sum()
}

pub(crate) fn remember_cached_page(
    map: &mut IndexMap<String, CachedPage>,
    key: String,
    mut value: CachedPage,
    limit: usize,
) {
    map.shift_remove(&key);
    let real_bytes = serde_json::to_vec(&value)
        .map(|b| b.len())
        .unwrap_or(0)
        .saturating_add(value.header_hash.len());
    value.byte_size = real_bytes;
    if value.source == StreamSource::PiTranscript {
        let ok = serde_json::to_value(&value)
            .map(|v| within_retention_budget(&v, PI_PAGE_CACHE_BYTES))
            .unwrap_or(false);
        if !ok {
            return;
        }
    }
    if real_bytes > MAX_PAGE_CACHE_BYTES {
        return;
    }
    remember_lru(map, key, value, limit);
    let mut total: usize = cached_page_bytes(map);
    while total > MAX_PAGE_CACHE_BYTES && !map.is_empty() {
        let Some((_, removed)) = map.shift_remove_index(0) else {
            break;
        };
        total = total.saturating_sub(removed.byte_size);
    }
    let mut pi_keys: Vec<String> = map
        .iter()
        .filter(|(_, item)| item.source == StreamSource::PiTranscript)
        .map(|(k, _)| k.clone())
        .collect();
    while pi_keys.len() > PI_MAX_CACHED_ENTRIES {
        let oldest = pi_keys.remove(0);
        map.shift_remove(&oldest);
    }
}

pub(crate) fn remember_settled_page(
    map: &mut IndexMap<String, SettledTurns>,
    key: String,
    mut value: SettledTurns,
    limit: usize,
) {
    map.shift_remove(&key);
    let real_bytes = serde_json::to_vec(&value)
        .map(|b| b.len())
        .unwrap_or(0)
        .saturating_add(value.tail.len());
    value.byte_size = real_bytes;
    if value.source == StreamSource::PiTranscript {
        let ok = serde_json::to_value(&value)
            .map(|v| within_retention_budget(&v, PI_PAGE_CACHE_BYTES))
            .unwrap_or(false);
        if !ok {
            return;
        }
    }
    if real_bytes > MAX_PAGE_CACHE_BYTES {
        return;
    }
    remember_lru(map, key, value, limit);
    let mut total: usize = map.values().map(|v| v.byte_size).sum();
    while total > MAX_PAGE_CACHE_BYTES && !map.is_empty() {
        let Some((_, removed)) = map.shift_remove_index(0) else {
            break;
        };
        total = total.saturating_sub(removed.byte_size);
    }
    let mut pi_keys: Vec<String> = map
        .iter()
        .filter(|(_, item)| item.source == StreamSource::PiTranscript)
        .map(|(k, _)| k.clone())
        .collect();
    while pi_keys.len() > PI_MAX_CACHED_ENTRIES {
        let oldest = pi_keys.remove(0);
        map.shift_remove(&oldest);
    }
}

fn enforce_live_turn_budget(
    live_turns: &mut IndexMap<String, LiveTranscriptTurn>,
    bucket: LiveTurnBudgetBucket,
) {
    let entries: Vec<(String, usize)> = live_turns
        .iter()
        .filter(|(_, turn)| turn.source.budget_bucket() == bucket)
        .map(|(k, turn)| (k.clone(), turn.scanned.saturating_sub(turn.start)))
        .collect();
    let mut count = entries.len();
    let mut retained: usize = entries.iter().map(|(_, bytes)| *bytes).sum();
    for (key, bytes) in entries {
        if count <= LIVE_TURN_ENTRIES && retained <= LIVE_TURN_BYTES {
            break;
        }
        live_turns.shift_remove(&key);
        count = count.saturating_sub(1);
        retained = retained.saturating_sub(bytes);
    }
}

fn fetch_claude_subagent_details(
    path: &Path,
    ids: &HashSet<String>,
) -> HashMap<String, ClaudeStubSubagentDetail> {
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

fn sha256_hex(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len() * 2);
    for b in bytes {
        use std::fmt::Write as _;
        let _ = write!(&mut out, "{b:02x}");
    }
    out
}

fn contains_subslice(haystack: &[u8], needle: &[u8]) -> bool {
    if needle.is_empty() {
        return true;
    }
    haystack.windows(needle.len()).any(|w| w == needle)
}

static GLOBAL_STATE: OnceLock<Mutex<TranscriptState>> = OnceLock::new();
static FILE_LOCKS: OnceLock<Mutex<HashMap<PathBuf, Arc<Mutex<()>>>>> = OnceLock::new();

/// Returns a per-path mutex so reads of the same file serialize while
/// reads of different files run concurrently without holding `GLOBAL_STATE`.
pub(crate) fn lock_for_path(path: &Path) -> Arc<Mutex<()>> {
    let key = std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
    let map_mutex = FILE_LOCKS.get_or_init(|| Mutex::new(HashMap::new()));
    let mut map = map_mutex.lock().unwrap_or_else(|e| e.into_inner());
    Arc::clone(map.entry(key).or_insert_with(|| Arc::new(Mutex::new(()))))
}

/// Accesses the process-wide [`TranscriptState`] mutex.
pub fn global_state() -> &'static Mutex<TranscriptState> {
    GLOBAL_STATE.get_or_init(|| Mutex::new(TranscriptState::new()))
}

impl TranscriptState {
    /// Reads a backward page window before `before`, reusing a cached 5 MiB tail window
    /// when covered (zero disk reads) and extending backward by 5 MiB chunks when exceeded.
    pub(crate) fn page_before_cached(
        &mut self,
        path: &str,
        stream: &TranscriptStream,
        source: StreamSource,
        before: usize,
        floor: usize,
        prompts: usize,
    ) -> Result<PageSlice, ConvPaginationError> {
        let mut window = match self.tail_windows.shift_remove(path) {
            Some(prev)
                if prev.id == stream.id
                    && prev.source == source
                    && prev.start <= before
                    && before <= prev.end =>
            {
                prev
            }
            _ => {
                let start = floor.max(before.saturating_sub(TAIL_WINDOW_BYTES));
                let bytes = read_stream(stream, start, before)?;
                TailWindow {
                    id: stream.id.clone(),
                    source,
                    start,
                    end: before,
                    bytes,
                }
            }
        };
        let blobs = turn_blobs(stream, source);
        let result = loop {
            let rel_end = before.saturating_sub(window.start).min(window.bytes.len());
            let slice = &window.bytes[..rel_end];
            let starts: Vec<usize> = if let Some(ref precomputed) = stream.prompt_starts {
                precomputed
                    .iter()
                    .copied()
                    .filter(|&at| at >= window.start && at < before)
                    .map(|at| at - window.start)
                    .collect()
            } else {
                let mut chain = PromptChain::default();
                stream_turn_starts(slice, source, &mut chain, blobs.as_deref())
            };
            let keep = if starts.len() > prompts {
                Some(starts[starts.len() - prompts])
            } else if window.start == floor {
                Some(0)
            } else {
                None
            };
            if let Some(keep_rel) = keep {
                break Ok(PageSlice {
                    start: window.start.saturating_add(keep_rel),
                    bytes: slice[keep_rel..].to_vec(),
                });
            }
            let next = floor.max(window.start.saturating_sub(TAIL_WINDOW_BYTES));
            if next == window.start {
                break Ok(PageSlice {
                    start: window.start,
                    bytes: slice.to_vec(),
                });
            }
            let mut prefix = read_stream(stream, next, window.start)?;
            prefix.extend_from_slice(&window.bytes);
            window.bytes = prefix;
            window.start = next;
        };
        if window.bytes.len() <= MAX_TAIL_WINDOW_BYTES {
            remember_lru(
                &mut self.tail_windows,
                path.to_string(),
                window,
                MAX_TAIL_WINDOWS,
            );
            let mut total: usize = self.tail_windows.values().map(|w| w.bytes.len()).sum();
            while total > MAX_TAIL_WINDOW_BYTES && !self.tail_windows.is_empty() {
                let Some((_, removed)) = self.tail_windows.shift_remove_index(0) else {
                    break;
                };
                total = total.saturating_sub(removed.bytes.len());
            }
        }
        result
    }
}

pub(crate) fn with_global_state<R>(f: impl FnOnce(&mut TranscriptState) -> R) -> R {
    let mutex = global_state();
    match mutex.lock() {
        Ok(mut guard) => f(&mut guard),
        Err(poisoned) => f(&mut poisoned.into_inner()),
    }
}

/// Returns retention diagnostics for cached Pi pages and settled turns in the global state.
#[must_use]
pub fn pi_page_cache_usage() -> PiPageCacheUsage {
    with_global_state(|s| s.pi_page_cache_usage())
}

/// Returns retention diagnostics for live turns in the global state.
#[must_use]
pub fn live_turn_cache_usage() -> LiveTurnCacheUsage {
    with_global_state(|s| s.live_turn_cache_usage())
}

/// Clears all cached transcript state in the global state.
pub fn forget_transcript_state() {
    with_global_state(TranscriptState::forget_transcript_state);
}

/// Evicts cached transcript state exclusively owned by `pane_id` in the global state.
pub fn forget_pane_transcript_state(pane_id: &str) {
    with_global_state(|s| s.forget_pane_transcript_state(pane_id));
}
