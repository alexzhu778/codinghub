//! Live rendering, incremental transcript resolution, and unified facade.
//!
//! Port of `codexShownRollout`, `codexOpenRollout`, `codexTranscriptPath`,
//! `loadedRollouts`, `loadedConversation`, `scanSaid`, `everSaid`, `withCutPrompt`,
//! `lastTurnConversation`, `withoutStartedThreads`, `stillAsWeighed`,
//! `shortThreadFromProcess`, `freshReportedThread`, `servedRollouts`, `tmuxRollout`,
//! and incremental rollout parsing from `ovis/server/codex.ts`.

use crate::error::{CodexLiveReaderError, Result};
use crate::executable::{CodexConversationMode, is_remote_codex};
use crate::runtime::{
    CodexLiveEnv, CodexProcess, HeldRollouts, OwnServerRolloutResult, PaneAgentInfo,
    ProcessHomeCache, RolloutDescriptorProof, RuntimePlatform, ServedConversationsResult,
    certain_process_codex_home, codex_agent_info, codex_processes_of, process_codex_home,
};
use indexmap::IndexMap;
use js_blank::{is_js_blank, js_trim};
use ovis_claude_transcript::stubs::ConversationTurn;
use ovis_codex_rollout_parser::{
    CodexTranscriptParser, HistorySegment, TranscriptParser, chain_complete, codex_history_limits,
    codex_history_segments, codex_history_tail, codex_peers_in, codex_rollout_path,
    compressed_rollout, create_codex_transcript_parser, parse_codex_transcript, rollout_header,
    rollout_thread, same_directory, store_rollout_path, turn_under_way, without_memory_citations,
};
use ovis_codex_session_store::{
    Candidate, CodexExchange, CodexSessionStoreError, CodexThreadRecord, FirstExchangeCandidate,
    PeerFirstExchange, PeerScreenObservation, Said, SessionBindingState, ShortCandidate,
    binding_screen, displayed_first_exchange, footed_short_transcript, footed_tail_transcript,
    footed_view, idle_turn_footer, is_interactive_source, match_codex_first_exchange,
    match_codex_transcript, match_short_codex_answers, normalize_display, peers_first_exchanges,
    reported_rollout, resumed_thread, said_text, shown_answers, shown_screen, tail_said,
    thread_created_earliest_ms, thread_created_latest_ms, titled_candidate,
};
use ovis_conversation_and_ledgers::conversation_shared::open_bound;
use ovis_pane_state::HerdrPane;
use regex::Regex;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::collections::{HashMap, HashSet};
use std::fs::{self, File};
use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::sync::LazyLock;
use std::time::UNIX_EPOCH;

const HELD_THREAD_LIMIT: usize = 32;
const SHORT_THREAD_LIMIT: usize = 32;
const SHORT_ROLLOUT_LIMIT: usize = 1024 * 1024;
const TAIL_BUDGET_BYTES: usize = 1024 * 1024;
const CUT_PROMPT_BYTES: u64 = 16 * 1024 * 1024;
const CLAIM_CHECK_MS: u64 = 5_000;
const SAID_SCANS_LIMIT: usize = 4096;
const LOOKUP_ANSWERS_LIMIT: usize = 128;
const SHORT_SCANS_LIMIT: usize = 128;
const CUT_PROMPTS_LIMIT: usize = 64;
const CLAIM_CHECKS_LIMIT: usize = 64;
const ENTITY_MARKER: &str = "\x01";

const SAID_MARKERS: &[&[u8]] = &[
    br#""type":"message""#,
    br#""type":"user_message""#,
    br#""type":"agent_message""#,
    br#""type":"item_completed""#,
    br#"_call""#,
    br#""type":"reasoning""#,
    br#""type":"agent_reasoning"#,
    br#""type":"task_started""#,
    br#""type":"task_complete""#,
    br#""type":"turn_started""#,
    br#""type":"turn_complete""#,
    br#""type":"turn_aborted""#,
];

const ITEM_OUTPUTS: &[&str] = &[
    "aggregated_output",
    "formatted_output",
    "output",
    "result",
    "stdout",
    "stderr",
    "model_context",
];

/// How [`codex_transcript_path`] proved or inferred the rollout path (`CodexTranscript["how"]`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum CodexTranscriptSource {
    /// Reported as the sole thread by an Ovis-managed Codex app-server.
    Served,
    /// Proven via an open file descriptor or Restart Manager / app-server lock proof.
    Held,
    /// Inferred from screen matching, remembered bindings, launch argv, or herdr reports.
    Inferred,
}

/// Resolved rollout path and provenance (`CodexTranscript` in `ovis/server/codex.ts`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CodexTranscript {
    /// Canonical rollout JSONL file path.
    pub path: String,
    /// Provenance of the resolution.
    pub how: CodexTranscriptSource,
}

/// Optional parameters for [`CodexLiveReader::codex_transcript_path`].
#[derive(Debug, Clone, Default)]
pub struct CodexTranscriptOptions {
    /// Pre-fetched session panes (saves a `session_snapshot` call and prunes closed panes).
    pub panes: Option<Vec<HerdrPane>>,
    /// True when `home` was not yet placed by a live process (`homeUnplaced`).
    pub home_unplaced: bool,
    /// True when `home` came from an earlier process read (`homeFromEarlierRead`).
    pub home_from_earlier_read: bool,
}

/// Extracted `dev:ino` and size/mtime metadata of a file (portable across Unix).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct FileStamp {
    dev: u64,
    ino: u64,
    size: u64,
    mtime_ns: u128,
}

fn file_stamp(path: &Path) -> Option<FileStamp> {
    let meta = fs::metadata(path).ok()?;
    if !meta.is_file() {
        return None;
    }
    let mtime_ns = meta
        .modified()
        .ok()
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    #[cfg(unix)]
    let (dev, ino) = {
        use std::os::unix::fs::MetadataExt;
        (meta.dev(), meta.ino())
    };
    #[cfg(not(unix))]
    let (dev, ino) = (0u64, 0u64);
    Some(FileStamp {
        dev,
        ino,
        size: meta.len(),
        mtime_ns,
    })
}

fn database_identity(home: &str) -> Option<String> {
    let canonical = fs::canonicalize(Path::new(home).join("state_5.sqlite")).ok()?;
    let stamp = file_stamp(&canonical)?;
    Some(format!("{}:{}", stamp.dev, stamp.ino))
}

fn sha256_hex(input: &str) -> String {
    let mut hasher = Sha256::new();
    hasher.update(input.as_bytes());
    let bytes = hasher.finalize();
    let mut out = String::with_capacity(bytes.len() * 2);
    for b in bytes {
        use std::fmt::Write;
        let _ = write!(&mut out, "{b:02x}");
    }
    out
}

fn content_text(value: Option<&Value>) -> String {
    let Some(val) = value else {
        return String::new();
    };
    if let Some(s) = val.as_str() {
        return s.to_string();
    }
    if let Some(arr) = val.as_array() {
        let mut parts = Vec::new();
        for item in arr {
            if let Some(s) = item.as_str() {
                parts.push(s.to_string());
            } else if let Some(obj) = item.as_object() {
                if let Some(t) = obj.get("text").and_then(Value::as_str) {
                    parts.push(t.to_string());
                } else if let Some(t) = obj.get("content").and_then(Value::as_str) {
                    parts.push(t.to_string());
                }
            }
        }
        return parts.join("\n");
    }
    String::new()
}

/// Extracts answers from `<send_user_message_question_reply>...</send_user_message_question_reply>`.
#[must_use]
pub fn question_reply(text: &str) -> Option<String> {
    static RE: LazyLock<Regex> = LazyLock::new(|| {
        #[allow(clippy::expect_used)]
        Regex::new(
            r"(?s)^<send_user_message_question_reply>\s*(.*?)\s*</send_user_message_question_reply>$",
        )
        .unwrap_or_else(|_| unreachable!())
    });
    let trimmed = js_trim(text);
    let caps = RE.captures(trimmed)?;
    let inner = caps.get(1)?.as_str();
    let items = serde_json::from_str::<Value>(inner).ok()?;
    let arr = items.as_array()?;
    let answers: Vec<&str> = arr
        .iter()
        .filter_map(|item| {
            let ans = item.as_object()?.get("answer")?.as_str()?;
            let t = js_trim(ans);
            (!t.is_empty()).then_some(t)
        })
        .collect();
    if answers.is_empty() {
        None
    } else {
        Some(answers.join("\n"))
    }
}

/// Strips markdown reference link definitions/labels and normalizes `#L12C3` locations
/// (`shownMarkup` in `ovis/server/codex.ts`).
#[must_use]
pub fn shown_markup(text: &str) -> String {
    static REF_DEF: LazyLock<Regex> = LazyLock::new(|| {
        #[allow(clippy::expect_used)]
        Regex::new(r"(?m)^ {0,3}\[[^\]\n]+\]:[^\n]*$").unwrap_or_else(|_| unreachable!())
    });
    static REF_LABEL: LazyLock<Regex> = LazyLock::new(|| {
        #[allow(clippy::expect_used)]
        Regex::new(r"\]\[[^\]\n]*\]").unwrap_or_else(|_| unreachable!())
    });
    static LINE_LOC: LazyLock<Regex> = LazyLock::new(|| {
        #[allow(clippy::expect_used)]
        Regex::new(r"#L(\d+)(?:C(\d+))?(?:-L(\d+)(?:C(\d+))?)?").unwrap_or_else(|_| unreachable!())
    });

    let step1 = REF_DEF.replace_all(text, "");
    let step2 = REF_LABEL.replace_all(&step1, "]");
    LINE_LOC
        .replace_all(&step2, |caps: &regex::Captures<'_>| {
            let mut nums = Vec::new();
            for i in 1..=4 {
                if let Some(m) = caps.get(i) {
                    nums.push(m.as_str());
                }
            }
            format!(":{}", nums.join(":"))
        })
        .into_owned()
}

/// Decodes numeric HTML entities (`&#101;`, `&#x65;`) and valid UTF-8 percent-escapes (`%65`)
/// (`decoded` in `ovis/server/codex.ts`).
#[must_use]
pub fn decoded_escapes(text: &str) -> String {
    static ENTITY_RE: LazyLock<Regex> = LazyLock::new(|| {
        #[allow(clippy::expect_used)]
        Regex::new(r"&#(\d{1,7});|&#[xX]([0-9A-Fa-f]{1,6});").unwrap_or_else(|_| unreachable!())
    });
    static PERCENT_RE: LazyLock<Regex> = LazyLock::new(|| {
        #[allow(clippy::expect_used)]
        Regex::new(r"(?:%[0-9A-Fa-f]{2})+").unwrap_or_else(|_| unreachable!())
    });

    let after_entities = ENTITY_RE.replace_all(text, |caps: &regex::Captures<'_>| {
        let full = caps.get(0).map(|m| m.as_str()).unwrap_or("");
        let code = if let Some(dec) = caps.get(1) {
            dec.as_str().parse::<u32>().ok()
        } else if let Some(hex) = caps.get(2) {
            u32::from_str_radix(hex.as_str(), 16).ok()
        } else {
            None
        };
        match code {
            Some(c) if c > 0 && c <= 0x10_ffff => char::from_u32(c)
                .map(|ch| ch.to_string())
                .unwrap_or_else(|| full.to_string()),
            _ => full.to_string(),
        }
    });

    PERCENT_RE
        .replace_all(&after_entities, |caps: &regex::Captures<'_>| {
            let escaped = caps.get(0).map(|m| m.as_str()).unwrap_or("");
            let mut bytes = Vec::with_capacity(escaped.len() / 3);
            let raw = escaped.as_bytes();
            let mut i = 0;
            while i + 2 < raw.len() {
                if raw[i] == b'%'
                    && let Ok(hex_str) = std::str::from_utf8(&raw[i + 1..i + 3])
                    && let Ok(byte) = u8::from_str_radix(hex_str, 16)
                {
                    bytes.push(byte);
                    i += 3;
                } else {
                    return escaped.to_string();
                }
            }
            String::from_utf8(bytes).unwrap_or_else(|_| escaped.to_string())
        })
        .into_owned()
}

/// Splits text at named HTML entities (`&amp;`, `&lt;`, etc.) and joins normalized pieces with
/// `ENTITY_MARKER` (`entityForm` in `ovis/server/codex.ts`).
#[must_use]
pub fn entity_form(text: &str) -> String {
    static NAMED_ENTITY: LazyLock<Regex> = LazyLock::new(|| {
        #[allow(clippy::expect_used)]
        Regex::new(r"&[A-Za-z][A-Za-z0-9]{1,31};").unwrap_or_else(|_| unreachable!())
    });
    let pieces: Vec<&str> = NAMED_ENTITY.split(text).collect();
    if pieces.len() <= 1 {
        return String::new();
    }
    pieces
        .into_iter()
        .map(normalize_display)
        .collect::<Vec<_>>()
        .join(ENTITY_MARKER)
}

/// Collects every string recursively inside a JSON value (`stringsIn` in `ovis/server/codex.ts`).
#[must_use]
pub fn strings_in(value: &Value) -> Vec<String> {
    let mut out = Vec::new();
    collect_strings(value, &mut out);
    out
}

fn collect_strings(value: &Value, out: &mut Vec<String>) {
    match value {
        Value::String(s) => out.push(s.clone()),
        Value::Array(arr) => {
            for item in arr {
                collect_strings(item, out);
            }
        }
        Value::Object(map) => {
            for v in map.values() {
                collect_strings(v, out);
            }
        }
        _ => {}
    }
}

/// Collects every string in `value` and recursively parses JSON strings starting with `[` or `{`
/// (`deepStrings` in `ovis/server/codex.ts`).
#[must_use]
pub fn deep_strings(value: &Value) -> Vec<String> {
    let mut out = Vec::new();
    for s in strings_in(value) {
        let trimmed = js_trim(&s);
        let looks_json = trimmed.starts_with('[') || trimmed.starts_with('{');
        out.push(s.clone());
        if looks_json && let Ok(parsed) = serde_json::from_str::<Value>(&s) {
            out.extend(deep_strings(&parsed));
        }
    }
    out
}

/// Extracts displayable text candidates from a rollout JSON record (`lineTexts` in `codex.ts`).
#[must_use]
pub fn line_texts(value: &Value) -> Vec<String> {
    let Some(entry) = value.as_object() else {
        return Vec::new();
    };
    let entry_type = entry.get("type").and_then(Value::as_str).unwrap_or("");
    let Some(payload) = entry.get("payload").and_then(Value::as_object) else {
        return Vec::new();
    };
    let payload_type = payload.get("type").and_then(Value::as_str).unwrap_or("");
    let mut texts = Vec::new();

    if entry_type == "event_msg" && matches!(payload_type, "user_message" | "agent_message") {
        let msg = payload.get("message");
        texts.push(content_text(msg));
        if let Some(m) = msg {
            texts.extend(strings_in(m));
        }
    } else if entry_type == "event_msg" && payload_type == "item_completed" {
        if let Some(item) = payload.get("item") {
            let item_type = item
                .as_object()
                .and_then(|o| o.get("type"))
                .and_then(Value::as_str)
                .unwrap_or("");
            if matches!(item_type, "UserMessage" | "AgentMessage") {
                texts.extend(strings_in(item));
            } else if let Some(obj) = item.as_object() {
                let filtered: Vec<Value> = obj
                    .iter()
                    .filter(|(k, _)| !ITEM_OUTPUTS.contains(&k.as_str()))
                    .map(|(_, v)| v.clone())
                    .collect();
                texts.extend(deep_strings(&Value::Array(filtered)));
            }
        }
    } else if entry_type == "response_item"
        && payload_type == "message"
        && matches!(
            payload.get("role").and_then(Value::as_str),
            Some("user" | "assistant")
        )
    {
        let content = payload.get("content");
        texts.push(content_text(content));
        if let Some(c) = content {
            texts.extend(strings_in(c));
        }
    } else if entry_type == "response_item" && payload_type.ends_with("_call") {
        texts.extend(deep_strings(&Value::Object(payload.clone())));
    } else if entry_type == "response_item" && payload_type == "reasoning" {
        let arr = Value::Array(vec![
            payload.get("summary").cloned().unwrap_or(Value::Null),
            payload.get("content").cloned().unwrap_or(Value::Null),
        ]);
        texts.extend(deep_strings(&arr));
    } else if entry_type == "event_msg"
        && matches!(
            payload_type,
            "agent_reasoning" | "agent_reasoning_raw_content"
        )
        && let Some(t) = payload.get("text")
    {
        texts.extend(deep_strings(t));
    }

    texts
}

/// Computes deduplicated normalized text forms for a rollout JSON record (`lineForms` in `codex.ts`).
#[must_use]
pub fn line_forms(value: &Value) -> Vec<String> {
    let mut out = Vec::new();
    for text in line_texts(value) {
        let candidates = [
            text.clone(),
            without_memory_citations(&text),
            question_reply(&text).unwrap_or_default(),
            decoded_escapes(&text),
            shown_markup(&text),
        ];
        let mut seen = HashSet::new();
        for c in candidates {
            if seen.insert(c.clone()) {
                out.push(c);
            }
        }
    }
    out
}

#[derive(Debug, Clone)]
struct SaidScan {
    ino: u64,
    offset: u64,
    said: Vec<(u64, usize)>,
    text: String,
    running: bool,
    aborted_at: u64,
}

#[derive(Debug, Clone)]
struct LoadedThread {
    offered: bool,
    segments: Vec<HistorySegment>,
    exec: bool,
    loaded_at: u64,
}

#[derive(Debug, Clone)]
struct ClaimCheck {
    panes: String,
    at_ms: u64,
}

#[derive(Debug, Clone)]
struct LookupAnswer {
    weighed: String,
    found: Option<String>,
    held: bool,
}

#[derive(Debug, Clone)]
struct ShortScan {
    offset: u64,
    retained: usize,
    text: String,
    dead: bool,
}

#[derive(Debug, Clone)]
struct CachedShortScan {
    ino: u64,
    size: u64,
    mtime_ns: u128,
    scan: ShortScan,
}

#[derive(Debug, Clone)]
struct CutRead {
    turn: String,
    next: u64,
    begun: bool,
    asked: Vec<(u64, Vec<u8>)>,
}

struct IncrementalRolloutState {
    ino: u64,
    offset: u64,
    parser: CodexTranscriptParser,
}

enum ServedRolloutsResult {
    Only { path: String, identity: String },
    Among { paths: Vec<String>, running: bool },
}

enum WithoutStartedResult {
    Found {
        path: String,
        known: HashSet<String>,
    },
    Refused(String),
}

/// Stateful Layer 3 facade tying together process/pane discovery, rollout parsing,
/// thread store queries, and live rendered screen matching.
pub struct CodexLiveReader {
    binding_state: SessionBindingState,
    process_homes: ProcessHomeCache,
    claim_checks: IndexMap<String, ClaimCheck>,
    lookup_answers: IndexMap<String, LookupAnswer>,
    short_scans: IndexMap<String, CachedShortScan>,
    said_scans: IndexMap<String, SaidScan>,
    cut_prompts: IndexMap<String, CutRead>,
    incremental_parsers: IndexMap<String, IncrementalRolloutState>,
}

impl Default for CodexLiveReader {
    fn default() -> Self {
        Self::new()
    }
}

impl CodexLiveReader {
    /// Creates a new [`CodexLiveReader`] with empty caches and binding state.
    #[must_use]
    pub fn new() -> Self {
        Self {
            binding_state: SessionBindingState::new(),
            process_homes: ProcessHomeCache::new(),
            claim_checks: IndexMap::new(),
            lookup_answers: IndexMap::new(),
            short_scans: IndexMap::new(),
            said_scans: IndexMap::new(),
            cut_prompts: IndexMap::new(),
            incremental_parsers: IndexMap::new(),
        }
    }

    /// Borrows the underlying Layer 2 [`SessionBindingState`].
    #[must_use]
    pub fn binding_state(&self) -> &SessionBindingState {
        &self.binding_state
    }

    /// Mutably borrows the underlying Layer 2 [`SessionBindingState`].
    pub fn binding_state_mut(&mut self) -> &mut SessionBindingState {
        &mut self.binding_state
    }

    /// Borrows the [`ProcessHomeCache`].
    #[must_use]
    pub fn process_home_cache(&self) -> &ProcessHomeCache {
        &self.process_homes
    }

    /// Mutably borrows the [`ProcessHomeCache`].
    pub fn process_home_cache_mut(&mut self) -> &mut ProcessHomeCache {
        &mut self.process_homes
    }

    /// Forgets cached state for a single pane.
    pub fn forget_pane(&mut self, pane_id: &str) {
        self.binding_state.unbind(pane_id);
        let keys: Vec<String> = self
            .lookup_answers
            .keys()
            .filter(|k| k.split_once('\0').is_some_and(|(_, p)| p == pane_id))
            .cloned()
            .collect();
        for key in keys {
            self.lookup_answers.shift_remove(&key);
        }
    }

    /// Forgets cached file scan state for a rollout path.
    pub fn forget_path(&mut self, path: &str) {
        self.said_scans.shift_remove(path);
        self.short_scans.shift_remove(path);
        self.incremental_parsers.shift_remove(path);
        let cut_keys: Vec<String> = self
            .cut_prompts
            .keys()
            .filter(|k| k.split_once('\0').is_some_and(|(p, _)| p == path))
            .cloned()
            .collect();
        for key in cut_keys {
            self.cut_prompts.shift_remove(&key);
        }
    }

    /// Clears all cached bindings, scans, and incremental parser state.
    pub fn forget_all(&mut self) {
        self.binding_state.clear();
        self.process_homes.clear();
        self.claim_checks.clear();
        self.lookup_answers.clear();
        self.short_scans.clear();
        self.said_scans.clear();
        self.cut_prompts.clear();
        self.incremental_parsers.clear();
    }

    /// Incrementally reads and parses a rollout file into `ConversationTurn`s, only scanning
    /// newly appended bytes when the same file grows.
    pub fn read_incremental_transcript(
        &mut self,
        path: &str,
        max_turns: usize,
    ) -> Result<Vec<ConversationTurn>> {
        let file_path = Path::new(path);
        let stamp = file_stamp(file_path).ok_or_else(|| CodexLiveReaderError::Io {
            path: path.to_string(),
            source: std::io::Error::new(std::io::ErrorKind::NotFound, "rollout file not found"),
        })?;

        let reset = match self.incremental_parsers.get(path) {
            Some(state) => state.ino != stamp.ino || stamp.size < state.offset,
            None => true,
        };
        if reset {
            self.incremental_parsers.insert(
                path.to_string(),
                IncrementalRolloutState {
                    ino: stamp.ino,
                    offset: 0,
                    parser: create_codex_transcript_parser(None),
                },
            );
        }

        let Some(state) = self.incremental_parsers.get_mut(path) else {
            return Ok(Vec::new());
        };

        if stamp.size > state.offset {
            let mut file = open_bound(file_path).map_err(|e| CodexLiveReaderError::Io {
                path: path.to_string(),
                source: std::io::Error::other(e.to_string()),
            })?;
            file.seek(SeekFrom::Start(state.offset)).map_err(|source| {
                CodexLiveReaderError::Io {
                    path: path.to_string(),
                    source,
                }
            })?;
            let to_read = usize::try_from(stamp.size - state.offset).unwrap_or(0);
            let mut buf = vec![0u8; to_read];
            let mut filled = 0usize;
            while filled < buf.len() {
                let n =
                    file.read(&mut buf[filled..])
                        .map_err(|source| CodexLiveReaderError::Io {
                            path: path.to_string(),
                            source,
                        })?;
                if n == 0 {
                    break;
                }
                filled += n;
            }
            buf.truncate(filled);
            if let Some(last_nl) = buf.iter().rposition(|&b| b == b'\n') {
                let complete = &buf[..=last_nl];
                let text = String::from_utf8_lossy(complete);
                state.parser.write(&text);
                state.offset += u64::try_from(complete.len()).unwrap_or(0);
            }
        }

        let turns = state.parser.snapshot("");
        if max_turns == 0 {
            return Ok(Vec::new());
        }
        let start = turns.len().saturating_sub(max_turns);
        Ok(turns[start..].to_vec())
    }

    /// Returns the rollout a pane's Codex shows only when proven as a fact (`held` or `served`)
    /// (`codexShownRollout` in `ovis/server/codex.ts`).
    pub fn codex_shown_rollout(
        &mut self,
        env: &dyn CodexLiveEnv,
        pane_id: &str,
        home: Option<&str>,
    ) -> Result<Option<String>> {
        let resolved_home = home
            .map(ToString::to_string)
            .unwrap_or_else(|| env.default_codex_home());
        let (codex_processes, processes, held_info) =
            open_rollouts(env, pane_id, &resolved_home, None);
        if codex_processes.is_empty() || processes.starts_with("tmux:") || held_info.open.len() > 1
        {
            return Ok(None);
        }
        if held_info.open.len() == 1 {
            let only = &held_info.open[0];
            return Ok(
                (held_info.complete && held_info.held.contains_key(only)).then(|| only.clone())
            );
        }
        if !held_info.complete {
            return Ok(None);
        }
        let told = served_rollouts(env, pane_id, &codex_processes, &resolved_home);
        Ok(match told {
            Some(ServedRolloutsResult::Only { path, .. }) => Some(path),
            _ => None,
        })
    }

    /// Returns the rollout currently open or validly bound for `pane_id`
    /// (`codexOpenRollout` in `ovis/server/codex.ts`).
    pub fn codex_open_rollout(
        &mut self,
        env: &dyn CodexLiveEnv,
        pane_id: &str,
        cwd: Option<&str>,
        home: Option<&str>,
    ) -> Result<Option<String>> {
        let resolved_home = home
            .map(ToString::to_string)
            .unwrap_or_else(|| env.default_codex_home());
        let home_path = Path::new(&resolved_home);
        let agent = codex_agent_info(env, pane_id)?;
        let (codex_processes, processes, held_info) =
            open_rollouts(env, pane_id, &resolved_home, None);

        if processes.starts_with("tmux:") {
            return Ok(tmux_rollout(
                env,
                pane_id,
                &resolved_home,
                &codex_processes,
                &processes,
                &held_info,
            )
            .map(|p| p.path));
        }
        if held_info.open.len() == 1 {
            return Ok(Some(held_info.open[0].clone()));
        }
        let told = if held_info.open.is_empty() {
            served_rollouts(env, pane_id, &codex_processes, &resolved_home)
        } else {
            None
        };
        if let Some(served) = told {
            return Ok(match served {
                ServedRolloutsResult::Only { path, .. } => Some(path),
                ServedRolloutsResult::Among { .. } => None,
            });
        }

        if let Some(cwd_str) = cwd {
            let reported =
                reported_rollout_from_env(env, agent.agent_session.as_ref(), &resolved_home);
            let argvs = collect_argvs(&codex_processes);
            if let Some(ref rep) = reported
                && !agent.nested_terminal
                && !agent.unlabelled
                && resumed_thread(&argvs).is_none()
                && self.fresh_reported_thread(
                    env,
                    pane_id,
                    cwd_str,
                    &resolved_home,
                    rep,
                    &codex_processes,
                    None,
                )
            {
                return Ok(Some(rep.clone()));
            }
        }

        let Some(bound) = self.binding_state.get(pane_id).cloned() else {
            return Ok(None);
        };
        let Some(cwd_str) = cwd else {
            return Ok(None);
        };
        if bound.processes != processes
            || processes.is_empty()
            || codex_rollout_path(Path::new(&bound.path), home_path)
                .ok()
                .flatten()
                .is_none()
        {
            return Ok(None);
        }

        match env.open_thread_store(&resolved_home) {
            Ok(store) => {
                let titled_away = if bound.titled {
                    let title = agent_title(&agent);
                    let cwds = [agent.cwd.as_deref(), agent.foreground_cwd.as_deref()];
                    match titled_candidate(
                        store.as_ref(),
                        title,
                        &cwds,
                        !codex_processes.is_empty(),
                        home_path,
                    ) {
                        Ok(t) => {
                            t.map(|p| p.to_string_lossy().into_owned()).as_deref()
                                != Some(bound.path.as_str())
                        }
                        Err(CodexSessionStoreError::StoreChanged(_)) => return Ok(None),
                        Err(_) => true,
                    }
                } else {
                    false
                };
                if titled_away {
                    return Ok(None);
                }
                let newer = match self.binding_state.newer_threads(
                    store.as_ref(),
                    cwd_str,
                    bound.at_ms / 1000,
                    None,
                    pane_id,
                    home_path,
                    None,
                ) {
                    Ok(v) => v,
                    Err(CodexSessionStoreError::StoreChanged(_)) => return Ok(None),
                    Err(_) => return Ok(if bound.titled { None } else { Some(bound.path) }),
                };
                if store.settled().is_err() {
                    return Ok(None);
                }
                Ok(if newer.is_empty() {
                    Some(bound.path)
                } else {
                    None
                })
            }
            Err(CodexLiveReaderError::StoreChanged(_)) => Ok(None),
            Err(_) => Ok(if bound.titled { None } else { Some(bound.path) }),
        }
    }

    /// Resolves the rollout JSONL file a pane's Codex writes, with provenance (`served`, `held`,
    /// or `inferred`) (`codexTranscriptPath` in `ovis/server/codex.ts`).
    pub fn codex_transcript_path(
        &mut self,
        env: &dyn CodexLiveEnv,
        pane_id: &str,
        cwd: &str,
        home: Option<&str>,
        options: CodexTranscriptOptions,
        mut proofs: Option<&mut IndexMap<String, String>>,
    ) -> Result<Option<CodexTranscript>> {
        let resolved_home = home
            .map(ToString::to_string)
            .unwrap_or_else(|| env.default_codex_home());
        let home_path = Path::new(&resolved_home);

        if let Some(ref panes) = options.panes {
            let open_ids: HashSet<String> = panes.iter().map(|p| p.pane_id.clone()).collect();
            self.binding_state.prune_closed(&open_ids);
            let stale_keys: Vec<String> = self
                .lookup_answers
                .keys()
                .filter(|k| {
                    k.split_once('\0')
                        .is_some_and(|(_, p)| !open_ids.contains(p))
                })
                .cloned()
                .collect();
            for key in stale_keys {
                self.lookup_answers.shift_remove(&key);
            }
        }

        let asked_at = env.now_ms();
        let agent = codex_agent_info(env, pane_id)?;
        let session = agent.agent_session.clone();
        if agent.process_read.is_none() && !agent.nested_terminal {
            return Ok(None);
        }

        let known_info = agent.process_read.as_ref().map(|opt| opt.as_ref());
        let (codex_processes, processes, held_info) =
            open_rollouts(env, pane_id, &resolved_home, known_info);
        if codex_processes.is_empty() {
            return Ok(None);
        }
        let attached = processes.starts_with("tmux:");

        if env.platform() == RuntimePlatform::Win32 && !attached {
            let sessions_dir = Path::new(&resolved_home)
                .join("sessions")
                .to_string_lossy()
                .into_owned();
            let pids: Vec<u64> = codex_processes.iter().map(|p| p.pid).collect();
            if let Some(win_held) =
                env.windows_held_file(&sessions_dir, 4, &pids, asked_at, pane_id)
                && let Ok(Some(canonical)) =
                    codex_rollout_path(Path::new(&win_held.name), home_path)
                && codex_processes_of(env, pane_id, None).key == processes
            {
                let path = canonical.to_string_lossy().into_owned();
                if let Some(map) = proofs.as_deref_mut() {
                    map.insert(path.clone(), win_held.id);
                }
                return Ok(Some(CodexTranscript {
                    path,
                    how: CodexTranscriptSource::Held,
                }));
            }
        }

        let told = if !attached && held_info.open.is_empty() {
            served_rollouts(env, pane_id, &codex_processes, &resolved_home)
        } else {
            None
        };
        if let Some(served) = told {
            match served {
                ServedRolloutsResult::Only { path, identity } => {
                    if let Some(map) = proofs.as_deref_mut() {
                        map.insert(path.clone(), identity);
                    }
                    return Ok(Some(CodexTranscript {
                        path,
                        how: CodexTranscriptSource::Served,
                    }));
                }
                ServedRolloutsResult::Among { paths, running } => {
                    if paths.is_empty() || running || !paths.iter().all(|p| read_whole(p)) {
                        return Ok(None);
                    }
                    let Ok(shown) = env.pane_read(pane_id, 400, true) else {
                        return Ok(None);
                    };
                    let candidates: Vec<Candidate> = paths
                        .iter()
                        .filter_map(|p| {
                            codex_history_tail(
                                Path::new(p),
                                TAIL_BUDGET_BYTES as u64,
                                Some(home_path),
                            )
                            .ok()
                            .map(|text| Candidate {
                                path: p.clone(),
                                text,
                            })
                        })
                        .collect();
                    if candidates.len() != paths.len() {
                        return Ok(None);
                    }
                    let scrutinized: HashSet<String> = paths.iter().cloned().collect();
                    let empty_said = HashMap::new();
                    let matched = match_codex_transcript(
                        &shown,
                        &candidates,
                        &scrutinized,
                        &empty_said,
                        false,
                        None,
                    )
                    .or_else(|| {
                        let shorts: Vec<ShortCandidate> = candidates
                            .iter()
                            .map(|c| ShortCandidate {
                                path: c.path.clone(),
                                text: c.text.clone(),
                                cut: false,
                            })
                            .collect();
                        match_short_codex_answers(&shown, &shorts)
                    });
                    let Some(matched_path) = matched else {
                        return Ok(None);
                    };
                    let again = served_rollouts(env, pane_id, &codex_processes, &resolved_home);
                    if let Some(ServedRolloutsResult::Among {
                        paths: again_paths,
                        running: false,
                    }) = again
                        && again_paths == paths
                    {
                        return Ok(Some(CodexTranscript {
                            path: matched_path,
                            how: CodexTranscriptSource::Inferred,
                        }));
                    }
                    return Ok(None);
                }
            }
        }

        let any_remote = codex_processes
            .iter()
            .any(|p| p.argv.as_deref().is_some_and(is_remote_codex));
        if !attached && agent.unlabelled && any_remote {
            return Ok(None);
        }

        if let Some(first) = codex_processes.first() {
            let argv = first.argv.as_deref().unwrap_or(&[]);
            if options.home_unplaced
                && process_codex_home(env, &mut self.process_homes, first.pid, argv).as_deref()
                    != Some(resolved_home.as_str())
            {
                return Ok(None);
            }
            if options.home_from_earlier_read {
                let effective = process_codex_home(env, &mut self.process_homes, first.pid, argv)
                    .unwrap_or_else(|| env.default_codex_home());
                if effective != resolved_home {
                    return Ok(None);
                }
            }
        }

        if attached {
            let Some(proof) = tmux_rollout(
                env,
                pane_id,
                &resolved_home,
                &codex_processes,
                &processes,
                &held_info,
            ) else {
                return Ok(None);
            };
            if let Some(map) = proofs.as_deref_mut() {
                map.insert(proof.path.clone(), proof.identity);
            }
            return Ok(Some(CodexTranscript {
                path: proof.path,
                how: CodexTranscriptSource::Held,
            }));
        }

        if held_info.open.len() == 1 {
            let only = held_info.open[0].clone();
            let proven = held_info.held.get(&only).cloned();
            if let Some(map) = proofs.as_deref_mut() {
                map.insert(only.clone(), proven.clone().unwrap_or_default());
            }
            return Ok(Some(CodexTranscript {
                path: only,
                how: if proven.is_some() {
                    CodexTranscriptSource::Held
                } else {
                    CodexTranscriptSource::Inferred
                },
            }));
        }

        if held_info.open.is_empty() {
            match env.own_server_rollout(&codex_processes, &resolved_home) {
                OwnServerRolloutResult::Unproven => return Ok(None),
                OwnServerRolloutResult::Proven(proof) => {
                    if let Some(map) = proofs {
                        map.insert(proof.path.clone(), proof.identity);
                    }
                    return Ok(Some(CodexTranscript {
                        path: proof.path,
                        how: CodexTranscriptSource::Held,
                    }));
                }
                OwnServerRolloutResult::None => {}
            }
        }

        let argvs = collect_argvs(&codex_processes);
        let resumed = resumed_thread(&argvs);

        let mut paths: Vec<String> = held_info.open.clone();
        let mut resumed_path: Option<String> = None;
        let mut resumed_newer: Vec<String> = Vec::new();
        let mut firsts: HashMap<String, String> = HashMap::new();
        let mut bound_here = self
            .binding_state
            .get(pane_id)
            .filter(|b| b.processes == processes && !processes.is_empty())
            .cloned();
        let mut bound_newer: Vec<String> = Vec::new();
        let mut checked_bound = false;
        let reported = reported_rollout_from_env(env, session.as_ref(), &resolved_home);
        let mut listed = false;
        let mut crowded = false;
        let mut titled_elsewhere: Option<String> = None;
        let mut folder_rollouts: HashSet<String> = HashSet::new();

        if let Ok(store) = env.open_thread_store(&resolved_home) {
            let store_res: std::result::Result<(), CodexSessionStoreError> = (|| {
                if let Some(ref resumed_id) = resumed {
                    let row = store.thread_by_id(resumed_id)?;
                    let min_started = codex_processes
                        .iter()
                        .filter_map(|p| env.process_started_at(p.pid))
                        .min();
                    let since_secs: i64 = match min_started {
                        Some(ms) => i64::try_from(ms / 1000).unwrap_or(0),
                        None => row.as_ref().map(|r| r.updated_at).unwrap_or(0),
                    };
                    resumed_path = row.and_then(|r| {
                        codex_rollout_path(Path::new(&r.rollout_path), home_path)
                            .ok()
                            .flatten()
                            .map(|p| p.to_string_lossy().into_owned())
                    });
                    resumed_newer = self.binding_state.newer_threads(
                        store.as_ref(),
                        cwd,
                        since_secs,
                        Some(resumed_id),
                        pane_id,
                        home_path,
                        Some(&mut firsts),
                    )?;
                }

                let rows = store.list_interactive_in_cwd(cwd, 33)?;
                let mut rollouts: Vec<Option<String>> = Vec::new();
                for row in rows.iter().take(32) {
                    if !compressed_rollout(Path::new(&row.rollout_path), home_path) {
                        let resolved = codex_rollout_path(Path::new(&row.rollout_path), home_path)
                            .ok()
                            .flatten()
                            .map(|p| p.to_string_lossy().into_owned());
                        rollouts.push(resolved);
                    }
                }
                let any_null = rollouts.iter().any(Option::is_none);
                listed = rows.len() <= 32 && !any_null;
                crowded = rows.len() > 32 && !any_null;
                for r in rollouts.into_iter().flatten() {
                    folder_rollouts.insert(r.clone());
                    push_unique(&mut paths, r);
                }
                if let Some(ref rep) = reported {
                    push_unique(&mut paths, rep.clone());
                }
                let title = agent_title(&agent);
                let cwds = [agent.cwd.as_deref(), agent.foreground_cwd.as_deref()];
                if let Some(titled) = titled_candidate(
                    store.as_ref(),
                    title,
                    &cwds,
                    !codex_processes.is_empty(),
                    home_path,
                )? {
                    let t_str = titled.to_string_lossy().into_owned();
                    if !paths.contains(&t_str) {
                        titled_elsewhere = Some(t_str.clone());
                        paths.push(t_str);
                    }
                }
                if let Some(ref b) = bound_here {
                    bound_newer = self.binding_state.newer_threads(
                        store.as_ref(),
                        cwd,
                        b.at_ms / 1000,
                        None,
                        pane_id,
                        home_path,
                        Some(&mut firsts),
                    )?;
                    checked_bound = true;
                }
                store.settled()?;
                Ok(())
            })();
            if let Err(CodexSessionStoreError::StoreChanged(_)) = store_res {
                return Ok(None);
            }
        }

        if let Some(ref rep) = reported {
            push_unique(&mut paths, rep.clone());
        }
        let added_resume = resumed_path
            .as_ref()
            .filter(|rp| !paths.contains(*rp))
            .cloned();
        if let Some(ref ar) = added_resume {
            paths.push(ar.clone());
        }

        if bound_here.as_ref().is_some_and(|b| b.titled)
            && titled_elsewhere.as_deref() != bound_here.as_ref().map(|b| b.path.as_str())
        {
            self.binding_state.unbind(pane_id);
            bound_here = None;
            bound_newer.clear();
        }

        let screen = if paths.is_empty() {
            None
        } else {
            env.pane_read(pane_id, 400, true).ok()
        };
        let candidates: Vec<Candidate> = paths
            .iter()
            .filter_map(|p| {
                codex_history_tail(Path::new(p), TAIL_BUDGET_BYTES as u64, Some(home_path))
                    .ok()
                    .map(|text| Candidate {
                        path: p.clone(),
                        text,
                    })
            })
            .collect();
        let mut scrutinized: HashSet<String> = HashSet::new();
        if let Some(ref te) = titled_elsewhere {
            scrutinized.insert(te.clone());
        }
        let empty_said = HashMap::new();
        let mut matched = screen.as_deref().and_then(|s| {
            match_codex_transcript(
                s,
                &candidates,
                &scrutinized,
                &empty_said,
                false,
                Some(&folder_rollouts),
            )
        });

        if matched.is_none()
            && let Some(ref s) = screen
        {
            match self.without_started_threads(
                env,
                pane_id,
                &processes,
                s,
                &candidates,
                &scrutinized,
                resumed_path.as_deref(),
                &folder_rollouts,
                &resolved_home,
            ) {
                Some(WithoutStartedResult::Refused(refused)) => {
                    if bound_here.as_ref().is_some_and(|b| b.path == refused) {
                        self.binding_state.unbind(pane_id);
                        bound_here = None;
                        bound_newer.clear();
                    }
                }
                Some(WithoutStartedResult::Found { path, known }) => {
                    if !still_as_weighed(env, pane_id, &processes, s, &resolved_home, &known) {
                        return Ok(None);
                    }
                    matched = Some(path);
                }
                None => {}
            }
        }

        if let Some(matched_path) = matched {
            if added_resume.as_deref() == Some(matched_path.as_str())
                && let Some(ref s) = screen
            {
                let loaded = loaded_rollouts(env, &resolved_home);
                let Some(loaded_map) = loaded else {
                    self.binding_state.unbind(pane_id);
                    return Ok(None);
                };
                let loaded_keys: HashSet<String> = loaded_map.keys().cloned().collect();
                let other_loaded = loaded_keys.iter().any(|p| p != &matched_path);
                if other_loaded {
                    let weighed: Vec<String> = paths
                        .iter()
                        .filter(|p| *p != &matched_path)
                        .cloned()
                        .collect();
                    let found = self.loaded_conversation(
                        env,
                        s,
                        &weighed,
                        &resolved_home,
                        Some(&loaded_map),
                    );
                    if found.as_deref() != Some(matched_path.as_str()) {
                        self.binding_state.unbind(pane_id);
                        return Ok(None);
                    }
                }
                if !still_as_weighed(env, pane_id, &processes, s, &resolved_home, &loaded_keys) {
                    self.binding_state.unbind(pane_id);
                    return Ok(None);
                }
            }
            let now_i64 = i64::try_from(env.now_ms()).unwrap_or(0);
            self.binding_state.bind_screen(
                pane_id,
                processes,
                matched_path.clone(),
                now_i64,
                screen.as_deref().unwrap_or(""),
                titled_elsewhere.as_deref() == Some(matched_path.as_str()),
            );
            return Ok(Some(CodexTranscript {
                path: matched_path,
                how: CodexTranscriptSource::Inferred,
            }));
        }

        if let Some(ref s) = screen
            && (listed || crowded)
            && candidates.len() == paths.len()
            && !agent.nested_terminal
            && !agent.unlabelled
            && (resumed.is_none() || resumed_path.is_some())
            && !any_remote
            && let Some((found, known)) = self.last_turn_conversation(
                env,
                pane_id,
                &processes,
                s,
                &candidates,
                resumed_path.as_deref(),
                &folder_rollouts,
                &resolved_home,
                crowded,
            )
        {
            if !still_as_weighed(env, pane_id, &processes, s, &resolved_home, &known) {
                return Ok(None);
            }
            if bound_here.as_ref().is_some_and(|b| b.path != found) {
                self.binding_state.unbind(pane_id);
            }
            return Ok(Some(CodexTranscript {
                path: found,
                how: CodexTranscriptSource::Inferred,
            }));
        }

        let mut unsure: Vec<String> = Vec::new();
        for p in &bound_newer {
            push_unique(&mut unsure, p.clone());
        }
        if resumed_path.is_some() {
            for p in &resumed_newer {
                push_unique(&mut unsure, p.clone());
            }
        }
        if !unsure.is_empty() {
            let mut own = Vec::new();
            if let Some(ref b) = bound_here {
                own.push(b.path.clone());
            }
            if let Some(ref rp) = resumed_path {
                own.push(rp.clone());
            }
            let claimed = self.claimed_by_other_panes(
                env,
                pane_id,
                cwd,
                &unsure,
                &own,
                &firsts,
                &resolved_home,
                options.panes.as_deref(),
            );
            bound_newer = self.binding_state.theirs(&bound_newer, pane_id, &claimed);
            resumed_newer = self.binding_state.theirs(&resumed_newer, pane_id, &claimed);
        }

        let local = !codex_processes.is_empty() && held_info.open.is_empty() && !any_remote;
        let loaded = if local && (bound_here.is_some() || resumed_path.is_some()) {
            loaded_rollouts(env, &resolved_home)
        } else {
            None
        };

        if let (Some(s), Some(loaded_map)) = (screen.as_deref(), loaded.as_ref())
            && loaded_map.keys().any(|p| !paths.contains(p))
            && let Some(found) = self.loaded_conversation(env, s, &paths, &resolved_home, None)
        {
            return Ok(Some(CodexTranscript {
                path: found,
                how: CodexTranscriptSource::Inferred,
            }));
        }

        let mut plausible: Vec<String> = paths.clone();
        if let Some(ref loaded_map) = loaded {
            for p in loaded_map.keys() {
                push_unique(&mut plausible, p.clone());
            }
        }
        let only_plausible =
            |path: &str| listed && loaded.is_some() && plausible.iter().all(|c| c == path);
        let screen_has_answer = screen
            .as_deref()
            .is_some_and(|s| !is_js_blank(&shown_answers(s)));
        let no_loaded_competitor = |path: &str| {
            loaded
                .as_ref()
                .is_some_and(|m| m.keys().all(|other| other == path))
        };
        let without_answer = |path: &str| {
            !screen_has_answer
                && no_loaded_competitor(path)
                && screen.as_deref().is_some_and(|s| !is_js_blank(s))
        };
        let visible_match = |path: &str| {
            let Some(s) = screen.as_deref() else {
                return false;
            };
            if !listed || !screen_has_answer || !no_loaded_competitor(path) {
                return false;
            }
            let visible: Vec<&Candidate> = candidates
                .iter()
                .filter(|c| {
                    let mut single_owner = HashSet::new();
                    single_owner.insert(c.path.clone());
                    let slice = [(*c).clone()];
                    footed_short_transcript(s, &slice, &single_owner, read_whole).is_some()
                        || footed_tail_transcript(s, &slice, &single_owner, read_whole, Vec::new)
                            .is_some()
                })
                .collect();
            visible.len() == 1 && visible[0].path == path
        };

        if let Some(ref b) = bound_here
            && checked_bound
            && bound_newer.is_empty()
            && codex_rollout_path(Path::new(&b.path), home_path)
                .ok()
                .flatten()
                .is_some()
        {
            let screen_unchanged_and_others_turnless = listed
                && loaded.is_some()
                && screen
                    .as_deref()
                    .is_some_and(|s| b.screen_hash.as_deref() == Some(binding_screen(s).as_str()))
                && plausible.iter().all(|p| {
                    p == &b.path
                        || candidates
                            .iter()
                            .find(|c| &c.path == p)
                            .is_some_and(|c| read_whole(p) && turnless(c))
                });
            if (!screen_has_answer && only_plausible(&b.path))
                || (listed && without_answer(&b.path))
                || visible_match(&b.path)
                || screen_unchanged_and_others_turnless
            {
                self.binding_state.bind(pane_id, b.clone());
                return Ok(Some(CodexTranscript {
                    path: b.path.clone(),
                    how: CodexTranscriptSource::Inferred,
                }));
            }
        }

        if resumed.is_none()
            && let Some(ref rep) = reported
            && !agent.nested_terminal
            && !agent.unlabelled
            && self.fresh_reported_thread(
                env,
                pane_id,
                cwd,
                &resolved_home,
                rep,
                &codex_processes,
                options.panes.as_deref(),
            )
        {
            return Ok(Some(CodexTranscript {
                path: rep.clone(),
                how: CodexTranscriptSource::Inferred,
            }));
        }

        if resumed.is_some() {
            let Some(ref rp) = resumed_path else {
                return Ok(None);
            };
            if !resumed_newer.is_empty() {
                return Ok(None);
            }
            if (!screen_has_answer && only_plausible(rp)) || without_answer(rp) || visible_match(rp)
            {
                return Ok(Some(CodexTranscript {
                    path: rp.clone(),
                    how: CodexTranscriptSource::Inferred,
                }));
            }
        }

        if agent.nested_terminal || agent.unlabelled {
            return Ok(None);
        }

        if let Some(ref s) = screen {
            let short = if listed && candidates.len() == paths.len() {
                let mut short_candidates = Vec::with_capacity(candidates.len());
                let mut ok = true;
                for c in &candidates {
                    match file_stamp(Path::new(&c.path)) {
                        Some(st) => {
                            let has_base = rollout_has_history_base(&c.path);
                            short_candidates.push(ShortCandidate {
                                path: c.path.clone(),
                                text: c.text.clone(),
                                cut: has_base || st.size > TAIL_BUDGET_BYTES as u64,
                            });
                        }
                        None => {
                            ok = false;
                            break;
                        }
                    }
                }
                if !ok {
                    None
                } else {
                    let found = match_short_codex_answers(s, &short_candidates);
                    if let Some(ref f) = found
                        && bound_here.as_ref().is_none_or(|b| &b.path == f)
                    {
                        found
                    } else if bound_here.is_some()
                        || resumed.is_some()
                        || titled_elsewhere.is_some()
                    {
                        None
                    } else {
                        self.short_thread_from_process(
                            env,
                            pane_id,
                            cwd,
                            &resolved_home,
                            s,
                            &codex_processes,
                            options.panes.as_deref(),
                        )
                    }
                }
            } else {
                None
            };
            if let Some(found) = short {
                return Ok(Some(CodexTranscript {
                    path: found,
                    how: CodexTranscriptSource::Inferred,
                }));
            }
        }

        if !local {
            return Ok(None);
        }
        let final_screen = match screen {
            Some(s) => s,
            None => match env.pane_read(pane_id, 400, true) {
                Ok(s) => s,
                Err(_) => return Ok(None),
            },
        };
        let loaded_found =
            self.loaded_conversation(env, &final_screen, &paths, &resolved_home, None);
        Ok(loaded_found.map(|path| CodexTranscript {
            path,
            how: CodexTranscriptSource::Inferred,
        }))
    }

    #[allow(clippy::too_many_arguments)]
    fn fresh_reported_thread(
        &self,
        env: &dyn CodexLiveEnv,
        pane_id: &str,
        cwd: &str,
        home: &str,
        reported: &str,
        processes: &[CodexProcess],
        panes: Option<&[HerdrPane]>,
    ) -> bool {
        let mut starts = Vec::with_capacity(processes.len());
        for p in processes {
            let bound = if env.platform() == RuntimePlatform::Darwin {
                env.process_started_at(p.pid).map(|s| s.saturating_add(1))
            } else {
                env.process_start_upper_bound(p.pid)
            };
            let Some(val) = bound else {
                return false;
            };
            starts.push(val);
        }
        let Some(&not_before_u64) = starts.iter().min() else {
            return false;
        };
        let not_before = i64::try_from(not_before_u64).unwrap_or(i64::MAX);
        if self
            .binding_state
            .theirs(&[reported.to_string()], pane_id, &HashSet::new())
            .len()
            != 1
        {
            return false;
        }
        let Ok(store) = env.open_thread_store(home) else {
            return false;
        };
        let schema = store.schema();
        let Ok(rows) = store.list_interactive_in_cwd(cwd, usize::MAX) else {
            return false;
        };
        if store.settled().is_err() {
            return false;
        }
        let home_path = Path::new(home);
        let row = rows.iter().find(|r| {
            let resolved = codex_rollout_path(Path::new(&r.rollout_path), home_path)
                .ok()
                .flatten()
                .map(|p| p.to_string_lossy().into_owned())
                .unwrap_or_else(|| r.rollout_path.clone());
            resolved == reported
        });
        let Some(row) = row else {
            return false;
        };
        let row_earliest = thread_created_earliest_ms(row, schema.has_created_at_ms);
        let row_latest = thread_created_latest_ms(row, schema.has_created_at_ms);
        if row_earliest < not_before {
            return false;
        }
        if rows.iter().any(|other| {
            other.id != row.id
                && thread_created_earliest_ms(other, schema.has_created_at_ms) >= row_earliest
        }) {
            return false;
        }
        let snapshot = match panes {
            Some(p) => p.to_vec(),
            None => match env.session_snapshot() {
                Ok(p) => p,
                Err(_) => return false,
            },
        };
        for peer in snapshot
            .iter()
            .filter(|p| p.pane_id != pane_id && p.agent.as_deref() == Some("codex"))
        {
            let list = codex_processes_of(env, &peer.pane_id, None).list;
            if list.is_empty() {
                return false;
            }
            for proc_entry in list {
                let Some(lb) = env.process_start_lower_bound(proc_entry.pid) else {
                    return false;
                };
                if i64::try_from(lb).unwrap_or(i64::MAX) <= row_latest {
                    return false;
                }
            }
        }
        true
    }

    #[allow(clippy::too_many_arguments)]
    fn claimed_by_other_panes(
        &mut self,
        env: &dyn CodexLiveEnv,
        pane_id: &str,
        cwd: &str,
        threads: &[String],
        own: &[String],
        firsts: &HashMap<String, String>,
        home: &str,
        session_panes: Option<&[HerdrPane]>,
    ) -> HashSet<String> {
        let mut sorted_threads = threads.to_vec();
        sorted_threads.sort();
        let key = format!("{pane_id}\0{}", sorted_threads.join("\0"));
        let all_panes = match session_panes {
            Some(p) => p.to_vec(),
            None => env.session_snapshot().unwrap_or_default(),
        };
        let peers: Vec<HerdrPane> = codex_peers_in(&all_panes, pane_id, cwd)
            .into_iter()
            .take(8)
            .collect();
        let seen = peers
            .iter()
            .map(|p| p.pane_id.as_str())
            .collect::<Vec<_>>()
            .join(",");
        let now = env.now_ms();
        if peers.is_empty()
            || self.claim_checks.get(&key).is_some_and(|last| {
                last.panes == seen && now.saturating_sub(last.at_ms) < CLAIM_CHECK_MS
            })
        {
            return HashSet::new();
        }
        self.claim_checks.shift_remove(&key);
        self.claim_checks.insert(
            key,
            ClaimCheck {
                panes: seen,
                at_ms: now,
            },
        );
        while self.claim_checks.len() > CLAIM_CHECKS_LIMIT {
            self.claim_checks.shift_remove_index(0);
        }

        let home_path = Path::new(home);
        let read_cand = |path: &str| -> Option<Candidate> {
            codex_history_tail(Path::new(path), TAIL_BUDGET_BYTES as u64, Some(home_path))
                .ok()
                .map(|text| Candidate {
                    path: path.to_string(),
                    text,
                })
        };
        let thread_candidates: Vec<Candidate> =
            threads.iter().filter_map(|p| read_cand(p)).collect();
        if thread_candidates.is_empty() {
            return HashSet::new();
        }
        let own_candidates: Vec<Candidate> = own.iter().filter_map(|p| read_cand(p)).collect();
        let mut observations = Vec::new();
        for peer in &peers {
            if let Ok(screen) = env.pane_read(&peer.pane_id, 400, true) {
                let procs = codex_processes_of(env, &peer.pane_id, None).key;
                let bound_candidate = self
                    .binding_state
                    .get(&peer.pane_id)
                    .map(|b| b.path.clone())
                    .filter(|p| !threads.contains(p) && !own.contains(p))
                    .and_then(|p| read_cand(&p));
                observations.push(PeerScreenObservation {
                    pane_id: peer.pane_id.clone(),
                    screen,
                    process_key: procs,
                    bound_candidate,
                });
            }
        }
        self.binding_state.claim_from_peer_screens(
            threads,
            &thread_candidates,
            &own_candidates,
            firsts,
            &observations,
            i64::try_from(now).unwrap_or(0),
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn short_thread_from_process(
        &mut self,
        env: &dyn CodexLiveEnv,
        pane_id: &str,
        cwd: &str,
        home: &str,
        screen: &str,
        processes: &[CodexProcess],
        panes: Option<&[HerdrPane]>,
    ) -> Option<String> {
        let starts: Vec<Option<u64>> = processes
            .iter()
            .map(|p| env.process_start_lower_bound(p.pid))
            .collect();
        if starts.is_empty() || starts.iter().any(Option::is_none) {
            return None;
        }
        let not_before_u64 = starts.into_iter().flatten().min()?;
        let not_before = i64::try_from(not_before_u64).ok()?;

        let raw_panes = match panes {
            Some(p) => p.to_vec(),
            None => env.session_snapshot().ok()?,
        };
        let peers = without_other_codex_stores(env, raw_panes, pane_id, cwd, home, processes);
        if peers
            .iter()
            .any(|p| p.pane_id != pane_id && p.agent.as_deref() == Some("codex") && p.cwd.is_none())
        {
            return None;
        }

        let store = env.open_thread_store(home).ok()?;
        let schema = store.schema();
        if !schema.has_first_user_message || !schema.has_source {
            return None;
        }
        let fetched = store.list_interactive_in_cwd(cwd, 33).ok()?;
        store.settled().ok()?;
        if fetched.len() > SHORT_THREAD_LIMIT {
            return None;
        }
        let home_path = Path::new(home);
        let rows: Vec<CodexThreadRecord> = fetched
            .into_iter()
            .filter(|r| !compressed_rollout(Path::new(&r.rollout_path), home_path))
            .collect();
        let rollout_of = |row: &CodexThreadRecord| -> String {
            codex_rollout_path(Path::new(&row.rollout_path), home_path)
                .ok()
                .flatten()
                .map(|p| p.to_string_lossy().into_owned())
                .unwrap_or_else(|| row.rollout_path.clone())
        };
        let since: Vec<&CodexThreadRecord> = rows
            .iter()
            .filter(|r| thread_created_latest_ms(r, schema.has_created_at_ms) >= not_before)
            .collect();
        let since_paths: Vec<String> = since.iter().map(|r| rollout_of(r)).collect();

        let mut held = HashSet::new();
        if !since_paths.is_empty() {
            for peer in codex_peers_in(&peers, pane_id, cwd) {
                if let Some(ref sess) = peer.agent_session
                    && sess.kind == "path"
                    && !sess.value.is_empty()
                    && let Ok(Some(rep)) = codex_rollout_path(Path::new(&sess.value), home_path)
                {
                    held.insert(rep.to_string_lossy().into_owned());
                }
            }
            let firsts: HashMap<String, String> = rows
                .iter()
                .filter_map(|r| {
                    r.first_user_message
                        .as_ref()
                        .map(|m| (rollout_of(r), m.clone()))
                })
                .collect();
            for c in self.claimed_by_other_panes(
                env,
                pane_id,
                cwd,
                &since_paths,
                &[],
                &firsts,
                home,
                Some(&peers),
            ) {
                held.insert(c);
            }
        }

        let elsewhere: HashSet<String> = since_paths
            .iter()
            .filter(|p| {
                self.binding_state
                    .theirs(&[(*p).clone()], pane_id, &held)
                    .is_empty()
            })
            .cloned()
            .collect();
        let begun_count = since_paths
            .iter()
            .filter(|p| !elsewhere.contains(*p))
            .count();
        if begun_count == 0 {
            return None;
        }

        let candidates = self.safe_short_threads(&rows, schema.has_created_at_ms, home)?;
        let peer_panes = codex_peers_in(&peers, pane_id, cwd);
        let mut peer_screens = Vec::with_capacity(peer_panes.len());
        for peer in &peer_panes {
            let text = env.pane_read(&peer.pane_id, 400, true).ok()?;
            peer_screens.push(text);
        }

        let mut excluded = elsewhere;
        if begun_count > 1 {
            let peer_inputs: Vec<PeerFirstExchange> = peer_panes
                .iter()
                .zip(peer_screens.iter())
                .map(|(peer, scr)| {
                    let list = codex_processes_of(env, &peer.pane_id, None).list;
                    let bounds: Vec<Option<u64>> = list
                        .iter()
                        .map(|p| env.process_start_lower_bound(p.pid))
                        .collect();
                    let min_start = if bounds.is_empty() || bounds.iter().any(Option::is_none) {
                        None
                    } else {
                        bounds
                            .into_iter()
                            .flatten()
                            .min()
                            .and_then(|v| i64::try_from(v).ok())
                    };
                    PeerFirstExchange {
                        pane_id: peer.pane_id.clone(),
                        screen: scr.clone(),
                        start_lower_bound_ms: min_start.map(|v| v as f64),
                    }
                })
                .collect();
            let shown = peers_first_exchanges(screen, &candidates, &peer_inputs, &excluded)?;
            excluded.extend(shown);
        }

        let matched =
            match_codex_first_exchange(screen, &candidates, not_before as f64, &excluded)?;
        if self
            .binding_state
            .theirs(std::slice::from_ref(&matched), pane_id, &held)
            .len()
            != 1
        {
            return None;
        }
        let own_cands: Vec<FirstExchangeCandidate> = candidates
            .iter()
            .filter(|c| c.path == matched)
            .cloned()
            .collect();
        let plain_cands: Vec<Candidate> = candidates
            .iter()
            .map(|c| Candidate {
                path: c.path.clone(),
                text: c.text.clone(),
            })
            .collect();
        let empty_set = HashSet::new();
        let empty_said = HashMap::new();
        for peer_screen in &peer_screens {
            let screens_to_check: Vec<String> = if peer_screen.contains("OpenAI Codex (v") {
                vec![peer_screen.clone()]
            } else {
                split_before_prompt_rows(peer_screen)
                    .into_iter()
                    .map(|part| format!("OpenAI Codex (v\n{part}"))
                    .collect()
            };
            if screens_to_check.iter().any(|s| {
                match_codex_first_exchange(s, &own_cands, f64::NEG_INFINITY, &empty_set).is_some()
            }) {
                return None;
            }
            if displayed_first_exchange(peer_screen, false).is_none() {
                let m = match_codex_transcript(
                    peer_screen,
                    &plain_cands,
                    &empty_set,
                    &empty_said,
                    false,
                    None,
                );
                if m.is_none() || m.as_deref() == Some(matched.as_str()) {
                    return None;
                }
            }
        }
        Some(matched)
    }

    fn safe_short_threads(
        &mut self,
        rows: &[CodexThreadRecord],
        has_created_at_ms: bool,
        home: &str,
    ) -> Option<Vec<FirstExchangeCandidate>> {
        if rows.is_empty() || rows.len() > SHORT_THREAD_LIMIT {
            return None;
        }
        let home_path = Path::new(home);
        let mut candidates = Vec::with_capacity(rows.len());
        for row in rows {
            let canonical = codex_rollout_path(Path::new(&row.rollout_path), home_path)
                .ok()
                .flatten()?;
            let path = canonical.to_string_lossy().into_owned();
            let stamp = file_stamp(&canonical)?;
            if stamp.size == 0 {
                return None;
            }
            let header = rollout_header(&canonical).ok().flatten()?;
            if header
                .get("history_base")
                .and_then(Value::as_object)
                .is_some_and(|m| !m.is_empty())
            {
                return None;
            }
            let cached = self.short_scans.get(&path).cloned();
            let same_file = cached.as_ref().is_some_and(|c| c.ino == stamp.ino);
            let scan = if let Some(ref c) = cached
                && same_file
                && c.size == stamp.size
                && c.mtime_ns == stamp.mtime_ns
            {
                c.scan.clone()
            } else {
                let grown = same_file && cached.as_ref().is_some_and(|c| stamp.size > c.size);
                let from = if grown {
                    match cached.as_ref() {
                        Some(c) if c.scan.dead => c.scan.clone(),
                        Some(c) => scan_short_text(&canonical, stamp.size, c.scan.clone())?,
                        None => scan_short_text(
                            &canonical,
                            stamp.size,
                            ShortScan {
                                offset: 0,
                                retained: 0,
                                text: String::new(),
                                dead: false,
                            },
                        )?,
                    }
                } else {
                    scan_short_text(
                        &canonical,
                        stamp.size,
                        ShortScan {
                            offset: 0,
                            retained: 0,
                            text: String::new(),
                            dead: false,
                        },
                    )?
                };
                let after = file_stamp(&canonical)?;
                if after != stamp {
                    return None;
                }
                self.short_scans.shift_remove(&path);
                self.short_scans.insert(
                    path.clone(),
                    CachedShortScan {
                        ino: stamp.ino,
                        size: stamp.size,
                        mtime_ns: stamp.mtime_ns,
                        scan: from.clone(),
                    },
                );
                while self.short_scans.len() > SHORT_SCANS_LIMIT {
                    self.short_scans.shift_remove_index(0);
                }
                from
            };
            if scan.dead || scan.offset != stamp.size {
                return None;
            }
            let exchanges = extract_codex_exchanges(&scan.text);
            let stored = normalize_prompt(row.first_user_message.as_deref().unwrap_or(""));
            if !stored.is_empty() {
                let first_user = exchanges.first().map(|e| normalize_prompt(&e.user));
                if first_user.as_deref() != Some(stored.as_str()) {
                    return None;
                }
            }
            candidates.push(FirstExchangeCandidate {
                path,
                text: scan.text,
                first_user_message: row.first_user_message.clone(),
                created_at_ms: Some(thread_created_latest_ms(row, has_created_at_ms) as f64),
            });
        }
        Some(candidates)
    }

    fn loaded_conversation(
        &mut self,
        env: &dyn CodexLiveEnv,
        screen: &str,
        weighed: &[String],
        home: &str,
        known: Option<&IndexMap<String, LoadedThread>>,
    ) -> Option<String> {
        let shown = shown_answers(screen);
        if normalize_display(&shown).chars().count() < 64 {
            return None;
        }
        let owned_loaded;
        let loaded = match known {
            Some(k) => k,
            None => {
                owned_loaded = loaded_rollouts(env, home)?;
                &owned_loaded
            }
        };
        let offered: Vec<&String> = loaded
            .iter()
            .filter(|(p, t)| t.offered && !weighed.contains(*p))
            .map(|(p, _)| p)
            .collect();
        let home_path = Path::new(home);
        let mut tails: HashMap<String, String> = HashMap::new();
        let mut get_tail = |path: &str| -> Option<String> {
            if let Some(t) = tails.get(path) {
                return Some(t.clone());
            }
            let text =
                codex_history_tail(Path::new(path), TAIL_BUDGET_BYTES as u64, Some(home_path))
                    .ok()?;
            tails.insert(path.to_string(), text.clone());
            Some(text)
        };

        let empty_set = HashSet::new();
        let empty_said = HashMap::new();
        let any_offered_matches = offered.iter().any(|p| {
            let Some(text) = get_tail(p) else {
                return false;
            };
            let single = [Candidate {
                path: (*p).clone(),
                text,
            }];
            match_codex_transcript(&shown, &single, &empty_set, &empty_said, true, None).is_some()
        });
        if !any_offered_matches {
            return None;
        }

        let mut files: HashMap<PathBuf, u64> = HashMap::new();
        for thread in loaded.values() {
            for seg in &thread.segments {
                let entry = files.entry(seg.path.clone()).or_insert(0);
                *entry = (*entry).max(seg.end);
            }
        }
        let (history_bytes, _) = codex_history_limits();
        let total_bytes: u64 = files.values().copied().sum();
        if total_bytes > u64::try_from(history_bytes).unwrap_or(u64::MAX) {
            return None;
        }

        let mut candidates = Vec::with_capacity(loaded.len());
        for p in loaded.keys() {
            let text = get_tail(p)?;
            candidates.push(Candidate {
                path: p.clone(),
                text,
            });
        }
        let mut said_map: HashMap<String, Said> = HashMap::new();
        let mut unwritten: HashSet<String> = HashSet::new();
        for c in &candidates {
            let thread = loaded.get(&c.path)?;
            let (ever_text, ends, running, aborted_at) = self.ever_said(&thread.segments).ok()?;
            said_map.insert(
                c.path.clone(),
                Said {
                    text: format!("{ever_text}{}", tail_said(&c.text)),
                    ends,
                },
            );
            if !thread.exec && (running || aborted_at >= thread.loaded_at) {
                unwritten.insert(c.path.clone());
            }
        }
        let scrutinized: HashSet<String> = loaded.keys().cloned().collect();
        let found =
            match_codex_transcript(&shown, &candidates, &scrutinized, &said_map, true, None)?;
        if unwritten.iter().any(|p| p != &found) {
            None
        } else {
            Some(found)
        }
    }

    fn ever_said(
        &mut self,
        segments: &[HistorySegment],
    ) -> Result<(String, Vec<usize>, bool, u64)> {
        let mut texts = Vec::with_capacity(segments.len());
        let mut ends = Vec::new();
        let mut length = 0usize;
        let mut running = false;
        let mut aborted_at = 0u64;

        for (index, seg) in segments.iter().enumerate() {
            let own = index + 1 == segments.len();
            let path_str = seg.path.to_string_lossy().into_owned();
            let up_to = if own { u64::MAX } else { seg.end };
            let scan = self.read_said(&path_str, up_to)?;
            let mut count = scan.said.len();
            if !own {
                while count > 0 && scan.said[count - 1].0 > seg.end {
                    count -= 1;
                }
            }
            let slice = if count == 0 {
                ""
            } else {
                let byte_end = scan.said[count - 1].1.min(scan.text.len());
                &scan.text[..byte_end]
            };
            for &(_, at) in scan.said.iter().take(count) {
                ends.push(length + at);
            }
            texts.push(slice.to_string());
            length += slice.len();
            if own {
                running = scan.running;
                aborted_at = scan.aborted_at;
            }
        }
        Ok((texts.concat(), ends, running, aborted_at))
    }

    fn read_said(&mut self, path: &str, up_to: u64) -> Result<SaidScan> {
        let (_, history_text_limit) = codex_history_limits();
        let stamp = file_stamp(Path::new(path)).ok_or_else(|| CodexLiveReaderError::Io {
            path: path.to_string(),
            source: std::io::Error::new(std::io::ErrorKind::NotFound, "rollout file not found"),
        })?;
        let mut scan = match self.said_scans.shift_remove(path) {
            Some(s) if s.ino == stamp.ino && stamp.size >= s.offset => s,
            _ => SaidScan {
                ino: stamp.ino,
                offset: 0,
                said: Vec::new(),
                text: String::new(),
                running: false,
                aborted_at: 0,
            },
        };
        let size = stamp.size.min(up_to);
        if size > scan.offset {
            let mut file = File::open(path).map_err(|source| CodexLiveReaderError::Io {
                path: path.to_string(),
                source,
            })?;
            file.seek(SeekFrom::Start(scan.offset))
                .map_err(|source| CodexLiveReaderError::Io {
                    path: path.to_string(),
                    source,
                })?;
            let mut pending: Vec<u8> = Vec::new();
            let mut position = scan.offset;
            let mut line_start = scan.offset;
            let mut buf = vec![0u8; 64 * 1024];
            while position < size {
                let to_read = usize::try_from((size - position).min(buf.len() as u64)).unwrap_or(0);
                let n =
                    file.read(&mut buf[..to_read])
                        .map_err(|source| CodexLiveReaderError::Io {
                            path: path.to_string(),
                            source,
                        })?;
                if n == 0 {
                    break;
                }
                let chunk = &buf[..n];
                let mut start = 0usize;
                while let Some(rel) = chunk[start..].iter().position(|&b| b == b'\n') {
                    let newline = start + rel;
                    let line_bytes: Vec<u8> = if pending.is_empty() {
                        chunk[start..newline].to_vec()
                    } else {
                        let mut combined = std::mem::take(&mut pending);
                        combined.extend_from_slice(&chunk[start..newline]);
                        combined
                    };
                    let end = position + u64::try_from(newline + 1).unwrap_or(0);
                    if SAID_MARKERS
                        .iter()
                        .any(|marker| bytes_contains(&line_bytes, marker))
                        && let Ok(line_str) = std::str::from_utf8(&line_bytes)
                        && let Ok(entry) = serde_json::from_str::<Value>(line_str)
                    {
                        let mut added = String::new();
                        for form in line_forms(&entry) {
                            let pieces = said_text(&form);
                            let multi = pieces.len() > 1;
                            for piece in pieces {
                                added.push_str(&piece);
                            }
                            if multi {
                                added.push_str(&normalize_display(&form));
                            }
                            added.push_str(&entity_form(&form));
                        }
                        if !added.is_empty() {
                            scan.text.push_str(&added);
                            scan.said.push((end, scan.text.len()));
                            if scan.text.len() > history_text_limit {
                                return Err(CodexLiveReaderError::HistoryTextExceeded {
                                    path: path.to_string(),
                                    limit: history_text_limit,
                                });
                            }
                        }
                        turn_after(&mut scan, &entry);
                    }
                    line_start = end;
                    start = newline + 1;
                }
                if start < n {
                    pending.extend_from_slice(&chunk[start..n]);
                }
                position += u64::try_from(n).unwrap_or(0);
            }
            scan.offset = line_start;
        }
        if scan.text.len() > history_text_limit {
            return Err(CodexLiveReaderError::HistoryTextExceeded {
                path: path.to_string(),
                limit: history_text_limit,
            });
        }
        self.said_scans.insert(path.to_string(), scan.clone());
        let mut kept: usize = self.said_scans.values().map(|s| s.text.len()).sum();
        while self.said_scans.len() > SAID_SCANS_LIMIT || kept > history_text_limit {
            if self.said_scans.len() <= 1 {
                break;
            }
            let first_is_current = self.said_scans.get_index(0).is_some_and(|(k, _)| k == path);
            if first_is_current {
                break;
            }
            if let Some((_, removed)) = self.said_scans.shift_remove_index(0) {
                kept = kept.saturating_sub(removed.text.len());
            } else {
                break;
            }
        }
        Ok(scan)
    }

    #[allow(clippy::too_many_arguments)]
    fn last_turn_conversation(
        &mut self,
        env: &dyn CodexLiveEnv,
        pane_id: &str,
        processes: &str,
        screen: &str,
        candidates: &[Candidate],
        resumed: Option<&str>,
        owners: &HashSet<String>,
        home: &str,
        loaded_only: bool,
    ) -> Option<(String, HashSet<String>)> {
        let start = screen.rfind("OpenAI Codex (v").unwrap_or(0);
        let view = footed_view(&screen[start..]);
        let lines: Vec<&str> = view
            .split('\n')
            .map(|l| l.strip_suffix('\r').unwrap_or(l))
            .collect();
        idle_turn_footer(&lines)?;

        let BesideResult {
            beside,
            weighed,
            known,
            loaded: loaded_set,
        } = conversations_beside(
            env,
            "last turn",
            processes,
            screen,
            candidates,
            resumed,
            owners,
            home,
        )?;
        let cache_key = format!("last turn\0{pane_id}");
        let found = if let Some(cached) = self.lookup_answers.get(&cache_key)
            && cached.weighed == weighed
        {
            cached.found.clone()
        } else {
            let home_path = Path::new(home);
            let mut others = Vec::with_capacity(beside.len());
            for path in &beside {
                others.push(history_tail_with_lead(path, TAIL_BUDGET_BYTES, home_path)?);
            }
            let mut every: Vec<Candidate> = Vec::with_capacity(candidates.len() + beside.len());
            for c in candidates {
                every.push(self.with_cut_prompt(c));
            }
            for (path, (text, _)) in beside.iter().zip(others.iter()) {
                every.push(self.with_cut_prompt(&Candidate {
                    path: path.clone(),
                    text: text.clone(),
                }));
            }
            let short = footed_short_transcript(screen, &every, owners, read_whole);
            let computed = if let Some(s) = short {
                Some(s)
            } else {
                let candidates_clone = candidates.to_vec();
                let beside_clone = beside.clone();
                let others_leads: Vec<String> = others.into_iter().map(|(_, lead)| lead).collect();
                let home_owned = home_path.to_path_buf();
                let leads_fn = move || -> Vec<Candidate> {
                    let mut out = Vec::new();
                    for c in &candidates_clone {
                        if !read_whole(&c.path)
                            && let Some((_, lead)) =
                                history_tail_with_lead(&c.path, TAIL_BUDGET_BYTES, &home_owned)
                            && !lead.is_empty()
                        {
                            out.push(Candidate {
                                path: c.path.clone(),
                                text: lead,
                            });
                        }
                    }
                    for (path, lead) in beside_clone.iter().zip(others_leads.iter()) {
                        if !lead.is_empty() {
                            out.push(Candidate {
                                path: path.clone(),
                                text: lead.clone(),
                            });
                        }
                    }
                    out
                };
                let tail = footed_tail_transcript(screen, &every, owners, read_whole, leads_fn);
                match tail {
                    Some(t) => {
                        let incomplete_other = every.iter().any(|c| {
                            c.path != t
                                && rollout_has_history_base(&c.path)
                                && !chain_complete(Path::new(&c.path), Some(home_path))
                                    .unwrap_or(false)
                        });
                        if incomplete_other { None } else { Some(t) }
                    }
                    None => None,
                }
            };
            self.lookup_answers.shift_remove(&cache_key);
            self.lookup_answers.insert(
                cache_key,
                LookupAnswer {
                    weighed,
                    found: computed.clone(),
                    held: true,
                },
            );
            while self.lookup_answers.len() > LOOKUP_ANSWERS_LIMIT {
                self.lookup_answers.shift_remove_index(0);
            }
            computed
        };

        let found_path = found?;
        if loaded_only && !loaded_set.contains(&found_path) {
            return None;
        }
        Some((found_path, known))
    }

    #[allow(clippy::too_many_arguments)]
    fn without_started_threads(
        &mut self,
        env: &dyn CodexLiveEnv,
        pane_id: &str,
        processes: &str,
        screen: &str,
        candidates: &[Candidate],
        scrutinized: &HashSet<String>,
        resumed: Option<&str>,
        owners: &HashSet<String>,
        home: &str,
    ) -> Option<WithoutStartedResult> {
        let begun: Vec<Candidate> = candidates
            .iter()
            .filter(|c| !only_started(c))
            .cloned()
            .collect();
        if begun.len() == candidates.len() {
            return None;
        }
        let mut sorted_scrut: Vec<&str> = scrutinized.iter().map(String::as_str).collect();
        sorted_scrut.sort_unstable();
        let asked = format!("without started threads\n{}", sorted_scrut.join("\n"));
        let BesideResult {
            beside,
            weighed,
            known,
            ..
        } = conversations_beside(
            env, &asked, processes, screen, candidates, resumed, owners, home,
        )?;
        let cache_key = format!("without started threads\0{pane_id}");
        let (matched, held) = if let Some(cached) = self.lookup_answers.get(&cache_key)
            && cached.weighed == weighed
        {
            (cached.found.clone(), cached.held)
        } else {
            let empty_said = HashMap::new();
            let matched = match_codex_transcript(
                screen,
                &begun,
                scrutinized,
                &empty_said,
                false,
                Some(owners),
            );
            let held = match matched.as_deref() {
                None => true,
                Some(_) if beside.is_empty() => true,
                Some(m) => {
                    let home_path = Path::new(home);
                    let mut all = begun.clone();
                    for path in &beside {
                        let Ok(text) = codex_history_tail(
                            Path::new(path),
                            TAIL_BUDGET_BYTES as u64,
                            Some(home_path),
                        ) else {
                            return None;
                        };
                        let cand = Candidate {
                            path: path.clone(),
                            text,
                        };
                        if !only_started(&cand) {
                            all.push(cand);
                        }
                    }
                    match_codex_transcript(
                        screen,
                        &all,
                        scrutinized,
                        &empty_said,
                        false,
                        Some(owners),
                    )
                    .as_deref()
                        == Some(m)
                }
            };
            self.lookup_answers.shift_remove(&cache_key);
            self.lookup_answers.insert(
                cache_key,
                LookupAnswer {
                    weighed,
                    found: matched.clone(),
                    held,
                },
            );
            while self.lookup_answers.len() > LOOKUP_ANSWERS_LIMIT {
                self.lookup_answers.shift_remove_index(0);
            }
            (matched, held)
        };
        let found = matched?;
        if held {
            Some(WithoutStartedResult::Found { path: found, known })
        } else {
            Some(WithoutStartedResult::Refused(found))
        }
    }

    fn with_cut_prompt(&mut self, candidate: &Candidate) -> Candidate {
        let Some((turn_id, has_asked)) = last_finished_turn_id(&candidate.text) else {
            return candidate.clone();
        };
        if has_asked {
            return candidate.clone();
        }
        let path = Path::new(&candidate.path);
        let Some(stamp) = file_stamp(path) else {
            return candidate.clone();
        };
        if stamp.size <= TAIL_BUDGET_BYTES as u64 || rollout_has_history_base(&candidate.path) {
            return candidate.clone();
        }
        let Ok(mut file) = open_bound(path) else {
            return candidate.clone();
        };
        let key = format!("{}\0{}", candidate.path, stamp.ino);
        let kept = self.cut_prompts.get(&key).cloned();
        let reuse = kept.as_ref().is_some_and(|k| {
            k.turn == turn_id
                && k.next <= stamp.size
                && stamp.size - k.next <= CUT_PROMPT_BYTES
                && (k.next == 0
                    || read_file_slice(&mut file, k.next - 1, k.next).as_deref() == Some(b"\n"))
                && k.asked.iter().all(|(at, line)| {
                    read_file_slice(&mut file, *at, *at + line.len() as u64).as_deref()
                        == Some(line.as_slice())
                })
        });
        let mut read = if reuse {
            match kept {
                Some(k) => k,
                None => return candidate.clone(),
            }
        } else {
            CutRead {
                turn: turn_id.clone(),
                next: stamp.size.saturating_sub(CUT_PROMPT_BYTES),
                begun: stamp.size <= CUT_PROMPT_BYTES,
                asked: Vec::new(),
            }
        };
        let from = read.next;
        let Some(appended) = read_file_slice(&mut file, from, stamp.size) else {
            return candidate.clone();
        };
        let whole = appended
            .iter()
            .rposition(|&b| b == b'\n')
            .map(|p| p + 1)
            .unwrap_or(0);
        let id_bytes = turn_id.as_bytes();
        let mut end = if reuse || from == 0 {
            0
        } else {
            appended
                .iter()
                .position(|&b| b == b'\n')
                .map(|p| p + 1)
                .unwrap_or(appended.len())
        };
        while end < whole {
            let Some(rel_hit) = find_subslice(&appended[end..whole], id_bytes) else {
                break;
            };
            let hit = end + rel_hit;
            let begin = appended[..hit]
                .iter()
                .rposition(|&b| b == b'\n')
                .map(|p| p + 1)
                .unwrap_or(0);
            let Some(rel_nl) = appended[hit..].iter().position(|&b| b == b'\n') else {
                break;
            };
            end = hit + rel_nl + 1;
            if let Ok(line_str) = std::str::from_utf8(&appended[begin..end - 1])
                && let Ok(val) = serde_json::from_str::<Value>(line_str)
                && let Some(payload) = val.get("payload").and_then(Value::as_object)
                && payload.get("turn_id").and_then(Value::as_str) == Some(turn_id.as_str())
            {
                let ptype = payload.get("type").and_then(Value::as_str).unwrap_or("");
                if ptype == "task_started" {
                    read.begun = true;
                    read.asked.clear();
                } else if ptype == "item_completed"
                    && payload
                        .get("item")
                        .and_then(Value::as_object)
                        .and_then(|i| i.get("type"))
                        .and_then(Value::as_str)
                        == Some("UserMessage")
                {
                    read.asked.push((
                        from + u64::try_from(begin).unwrap_or(0),
                        appended[begin..end - 1].to_vec(),
                    ));
                }
            }
        }
        read.next = from + u64::try_from(whole).unwrap_or(0);
        self.cut_prompts.shift_remove(&key);
        self.cut_prompts.insert(key, read.clone());
        while self.cut_prompts.len() > CUT_PROMPTS_LIMIT {
            self.cut_prompts.shift_remove_index(0);
        }
        if !read.begun || read.asked.is_empty() {
            return candidate.clone();
        }
        let found = read
            .asked
            .iter()
            .filter_map(|(_, line)| std::str::from_utf8(line).ok())
            .collect::<Vec<_>>()
            .join("\n");
        if found.is_empty() {
            candidate.clone()
        } else {
            Candidate {
                path: candidate.path.clone(),
                text: format!("{found}\n{}", candidate.text),
            }
        }
    }
}

/// Free-function wrapper for [`CodexLiveReader::codex_shown_rollout`].
pub fn codex_shown_rollout(
    reader: &mut CodexLiveReader,
    env: &dyn CodexLiveEnv,
    pane_id: &str,
    home: Option<&str>,
) -> Result<Option<String>> {
    reader.codex_shown_rollout(env, pane_id, home)
}

/// Free-function wrapper for [`CodexLiveReader::codex_open_rollout`].
pub fn codex_open_rollout(
    reader: &mut CodexLiveReader,
    env: &dyn CodexLiveEnv,
    pane_id: &str,
    cwd: Option<&str>,
    home: Option<&str>,
) -> Result<Option<String>> {
    reader.codex_open_rollout(env, pane_id, cwd, home)
}

/// Free-function wrapper for [`CodexLiveReader::codex_transcript_path`].
pub fn codex_transcript_path(
    reader: &mut CodexLiveReader,
    env: &dyn CodexLiveEnv,
    pane_id: &str,
    cwd: &str,
    home: Option<&str>,
    options: CodexTranscriptOptions,
    proofs: Option<&mut IndexMap<String, String>>,
) -> Result<Option<CodexTranscript>> {
    reader.codex_transcript_path(env, pane_id, cwd, home, options, proofs)
}

// --- Internal helpers ---

fn push_unique(vec: &mut Vec<String>, item: String) {
    if !vec.contains(&item) {
        vec.push(item);
    }
}

fn collect_argvs(processes: &[CodexProcess]) -> Vec<Vec<String>> {
    processes
        .iter()
        .map(|p| p.argv.clone().unwrap_or_default())
        .collect()
}

fn agent_title(agent: &PaneAgentInfo) -> Option<&str> {
    agent
        .terminal_title_stripped
        .as_deref()
        .or(agent.terminal_title.as_deref())
}

fn open_rollouts(
    env: &dyn CodexLiveEnv,
    pane_id: &str,
    home: &str,
    known: Option<Option<&ovis_herdr_client::PaneProcessInfo>>,
) -> (Vec<CodexProcess>, String, HeldRollouts) {
    let procs = codex_processes_of(env, pane_id, known);
    let held = env.read_held_rollouts(&procs.list, home);
    (procs.list, procs.key, held)
}

fn reported_rollout_from_env(
    env: &dyn CodexLiveEnv,
    session: Option<&ovis_pane_state::AgentSessionInfo>,
    home: &str,
) -> Option<String> {
    let session = session?;
    if session.value.is_empty() {
        return None;
    }
    let home_path = Path::new(home);
    if session.kind == "path" {
        return codex_rollout_path(Path::new(&session.value), home_path)
            .ok()
            .flatten()
            .map(|p| p.to_string_lossy().into_owned());
    }
    let store = env.open_thread_store(home).ok()?;
    reported_rollout(store.as_ref(), Some(session), home_path)
        .ok()
        .flatten()
        .map(|p| p.to_string_lossy().into_owned())
}

fn served_rollouts(
    env: &dyn CodexLiveEnv,
    pane_id: &str,
    codex_processes: &[CodexProcess],
    home: &str,
) -> Option<ServedRolloutsResult> {
    if codex_processes.len() != 1 {
        return None;
    }
    let argv = codex_processes[0].argv.as_deref().unwrap_or(&[]);
    let threads = match env.served_conversations(pane_id, argv) {
        ServedConversationsResult::None => return None,
        ServedConversationsResult::Unknown => {
            return Some(ServedRolloutsResult::Among {
                paths: Vec::new(),
                running: false,
            });
        }
        ServedConversationsResult::Threads(t) => t,
    };
    let home_path = Path::new(home);
    let mut among = Vec::new();
    for thread in &threads {
        if let Some(ref p) = thread.path
            && let Ok(Some(rollout)) = codex_rollout_path(Path::new(p), home_path)
            && rollout_thread(&rollout.to_string_lossy()).as_deref()
                == Some(thread.thread_id.to_lowercase().as_str())
        {
            among.push(rollout.to_string_lossy().into_owned());
        }
    }
    if threads.len() == 1 && among.len() == 1 {
        if let Some(stamp) = file_stamp(Path::new(&among[0])) {
            return Some(ServedRolloutsResult::Only {
                path: among[0].clone(),
                identity: format!("{}:{}", stamp.dev, stamp.ino),
            });
        }
        return Some(ServedRolloutsResult::Among {
            paths: Vec::new(),
            running: false,
        });
    }
    let running = threads.iter().any(|t| t.running);
    Some(ServedRolloutsResult::Among {
        paths: among,
        running,
    })
}

fn tmux_rollout(
    env: &dyn CodexLiveEnv,
    pane_id: &str,
    home: &str,
    codex_processes: &[CodexProcess],
    processes_key: &str,
    initial_scan: &HeldRollouts,
) -> Option<RolloutDescriptorProof> {
    let tui = codex_processes.first()?;
    let read_proof = |scan: Option<&HeldRollouts>| -> Option<RolloutDescriptorProof> {
        match tui.argv_state {
            Some(CodexConversationMode::Remote) => {
                match env.own_server_rollout(codex_processes, home) {
                    OwnServerRolloutResult::Proven(p) => Some(p),
                    _ => None,
                }
            }
            Some(CodexConversationMode::Local) => {
                let owned;
                let s = match scan {
                    Some(v) => v,
                    None => {
                        owned = env.read_held_rollouts(codex_processes, home);
                        &owned
                    }
                };
                if !s.complete || s.open.len() != 1 {
                    return None;
                }
                let path = &s.open[0];
                let identity = s.held.get(path)?;
                Some(RolloutDescriptorProof {
                    path: path.clone(),
                    identity: identity.clone(),
                    server: None,
                })
            }
            _ => None,
        }
    };
    let proof = read_proof(Some(initial_scan))?;
    let again = codex_processes_of(env, pane_id, None);
    if again.key != processes_key {
        return None;
    }
    let after = read_proof(None)?;
    (after == proof).then_some(after)
}

fn loaded_rollouts(env: &dyn CodexLiveEnv, home: &str) -> Option<IndexMap<String, LoadedThread>> {
    let ids = env.held_thread_ids(home)?;
    if ids.len() > HELD_THREAD_LIMIT {
        return None;
    }
    let mut loaded = IndexMap::new();
    if ids.is_empty() {
        return Some(loaded);
    }
    let store = env.open_thread_store(home).ok()?;
    let schema = store.schema();
    let id_list: Vec<String> = ids.keys().cloned().collect();
    let rows = store.list_by_ids_case_insensitive(&id_list).ok()?;
    store.settled().ok()?;
    let unique_found: HashSet<String> = rows.iter().map(|r| r.id.to_lowercase()).collect();
    if unique_found.len() != ids.len() {
        return None;
    }
    let home_path = Path::new(home);
    for row in rows {
        let path = store_rollout_path(Path::new(&row.rollout_path), home_path)?;
        let segments = codex_history_segments(&path, Some(home_path)).ok()?;
        if !chain_complete(&path, Some(home_path)).unwrap_or(false) {
            return None;
        }
        let lower_id = row.id.to_lowercase();
        let holder = ids.get(&lower_id);
        let offered = !row.archived
            && row.agent_role.is_none()
            && is_interactive_source(row.source.as_deref(), schema.has_source)
            && codex_rollout_path(&path, home_path)
                .ok()
                .flatten()
                .is_some();
        loaded.insert(
            path.to_string_lossy().into_owned(),
            LoadedThread {
                offered,
                segments,
                exec: holder.is_some_and(|h| h.exec),
                loaded_at: holder.map_or(0, |h| h.loaded_at),
            },
        );
    }
    Some(loaded)
}

struct BesideResult {
    beside: Vec<String>,
    weighed: String,
    known: HashSet<String>,
    loaded: HashSet<String>,
}

#[allow(clippy::too_many_arguments)]
fn conversations_beside(
    env: &dyn CodexLiveEnv,
    asked: &str,
    processes: &str,
    screen: &str,
    candidates: &[Candidate],
    resumed: Option<&str>,
    owners: &HashSet<String>,
    home: &str,
) -> Option<BesideResult> {
    let threads = loaded_rollouts(env, home)?;
    let folder: HashSet<String> = candidates.iter().map(|c| c.path.clone()).collect();
    let mut beside = Vec::new();
    if let Some(r) = resumed
        && !folder.contains(r)
    {
        push_unique(&mut beside, r.to_string());
    }
    for p in threads.keys() {
        if !folder.contains(p) {
            push_unique(&mut beside, p.clone());
        }
    }
    let mut sorted_owners: Vec<&str> = owners.iter().map(String::as_str).collect();
    sorted_owners.sort_unstable();
    let mut parts = vec![
        asked.to_string(),
        processes.to_string(),
        format!("{}:{}", screen.len(), sha256_hex(screen)),
        sorted_owners.join("\n"),
    ];
    for c in candidates {
        parts.push(format!(
            "{}\n{}:{}",
            c.path,
            c.text.len(),
            sha256_hex(&c.text)
        ));
    }
    for p in &beside {
        let st = file_stamp(Path::new(p))?;
        parts.push(format!("{p}\n{}:{}:{}", st.ino, st.size, st.mtime_ns));
    }
    let mut known = folder;
    for p in &beside {
        known.insert(p.clone());
    }
    let loaded_set: HashSet<String> = threads.keys().cloned().collect();
    Some(BesideResult {
        beside,
        weighed: parts.join("\0"),
        known,
        loaded: loaded_set,
    })
}

fn still_as_weighed(
    env: &dyn CodexLiveEnv,
    pane_id: &str,
    processes: &str,
    screen: &str,
    home: &str,
    known: &HashSet<String>,
) -> bool {
    let Ok(now_screen) = env.pane_read(pane_id, 400, true) else {
        return false;
    };
    let running = codex_processes_of(env, pane_id, None);
    if running.key != processes || shown_screen(&now_screen, true) != shown_screen(screen, true) {
        return false;
    }
    let Some(threads) = loaded_rollouts(env, home) else {
        return false;
    };
    threads.keys().all(|p| known.contains(p))
}

fn without_other_codex_stores(
    env: &dyn CodexLiveEnv,
    panes: Vec<HerdrPane>,
    pane_id: &str,
    cwd: &str,
    home: &str,
    processes: &[CodexProcess],
) -> Vec<HerdrPane> {
    let remote = |list: &[CodexProcess]| {
        list.iter()
            .any(|p| p.argv.as_deref().is_some_and(is_remote_codex))
    };
    let is_rival = |pane: &HerdrPane| {
        pane.pane_id != pane_id
            && pane.agent.as_deref() == Some("codex")
            && pane.cwd.as_deref().is_none_or(|c| same_directory(c, cwd))
    };
    if processes.is_empty() || remote(processes) || !panes.iter().any(is_rival) {
        return panes;
    }
    let unread = |info: Option<&ovis_herdr_client::PaneProcessInfo>| -> bool {
        info.is_some_and(|i| {
            i.foreground_processes.iter().any(|fg| {
                if fg.argv.as_ref().is_some_and(|a| !a.is_empty()) {
                    return false;
                }
                if env.platform() != RuntimePlatform::Linux {
                    return true;
                }
                env.read_linux_cmdline(fg.pid).is_none_or(|a| a.is_empty())
            })
        })
    };
    let stores_of = |list: &[CodexProcess]| -> Vec<Option<String>> {
        list.iter()
            .map(|p| {
                let argv = p.argv.as_deref().unwrap_or(&[]);
                certain_process_codex_home(env, p.pid, argv)
                    .and_then(|named| database_identity(&named))
            })
            .collect()
    };

    let Some(store_id) = database_identity(home) else {
        return panes;
    };
    let own_info = env.pane_process_info(pane_id).ok().flatten();
    if unread(own_info.as_ref())
        || stores_of(processes)
            .iter()
            .any(|actual| actual.as_deref() != Some(store_id.as_str()))
    {
        return panes;
    }

    panes
        .into_iter()
        .filter(|pane| {
            if !is_rival(pane) {
                return true;
            }
            let Ok(info) = env.pane_process_info(&pane.pane_id) else {
                return true;
            };
            if unread(info.as_ref()) {
                return true;
            }
            let list = codex_processes_of(env, &pane.pane_id, Some(info.as_ref())).list;
            if list.is_empty() || remote(&list) {
                return true;
            }
            !stores_of(&list)
                .iter()
                .all(|theirs| theirs.as_deref().is_some_and(|t| t != store_id))
        })
        .collect()
}

fn rollout_has_history_base(path: &str) -> bool {
    rollout_header(Path::new(path))
        .ok()
        .flatten()
        .and_then(|h| h.get("history_base").and_then(Value::as_object).cloned())
        .is_some_and(|m| !m.is_empty())
}

fn read_whole(path: &str) -> bool {
    let Some(stamp) = file_stamp(Path::new(path)) else {
        return false;
    };
    !rollout_has_history_base(path) && stamp.size <= TAIL_BUDGET_BYTES as u64
}

fn turnless(candidate: &Candidate) -> bool {
    if !parse_codex_transcript(&candidate.text, 100).is_empty() {
        return false;
    }
    if candidate.text.contains("\"task_complete\"") {
        return false;
    }
    if turn_under_way(&candidate.text) == Some(true) {
        return false;
    }
    for line in candidate.text.split('\n') {
        if line.contains("\"item_completed\"")
            && let Ok(val) = serde_json::from_str::<Value>(line)
            && let Some(payload) = val.get("payload").and_then(Value::as_object)
            && payload.get("type").and_then(Value::as_str) == Some("item_completed")
            && payload
                .get("item")
                .and_then(Value::as_object)
                .and_then(|i| i.get("type"))
                .and_then(Value::as_str)
                == Some("UserMessage")
        {
            return false;
        }
    }
    true
}

fn only_started(candidate: &Candidate) -> bool {
    turnless(candidate) && read_whole(&candidate.path)
}

fn history_tail_with_lead(path: &str, budget: usize, home: &Path) -> Option<(String, String)> {
    let segments = codex_history_segments(Path::new(path), Some(home)).ok()?;
    let mut chunks: Vec<String> = Vec::new();
    let mut lead = String::new();
    let mut remaining = budget;

    for seg in segments.iter().rev() {
        if remaining == 0 {
            break;
        }
        let seg_end = usize::try_from(seg.end).unwrap_or(usize::MAX);
        let start = seg_end.saturating_sub(remaining);
        let mut file = open_bound(&seg.path).ok()?;
        file.seek(SeekFrom::Start(u64::try_from(start).unwrap_or(0)))
            .ok()?;
        let to_read = seg_end.saturating_sub(start);
        let mut buf = vec![0u8; to_read];
        let mut filled = 0usize;
        while filled < buf.len() {
            let n = file.read(&mut buf[filled..]).ok()?;
            if n == 0 {
                break;
            }
            filled += n;
        }
        buf.truncate(filled);
        let read_str = String::from_utf8_lossy(&buf);
        if start > 0 {
            if let Some(cut) = read_str.find('\n') {
                lead = read_str[..cut].to_string();
                chunks.push(read_str[cut + 1..].to_string());
            } else {
                lead = read_str.into_owned();
                chunks.push(String::new());
            }
        } else {
            chunks.push(read_str.into_owned());
        }
        remaining = remaining.saturating_sub(to_read);
    }
    chunks.reverse();
    Some((chunks.join("\n"), lead))
}

fn scan_short_text(path: &Path, size: u64, mut from: ShortScan) -> Option<ShortScan> {
    let mut file = File::open(path).ok()?;
    file.seek(SeekFrom::Start(from.offset)).ok()?;
    let mut position = from.offset;
    let mut carry: Vec<u8> = Vec::new();
    let mut buf = vec![0u8; 64 * 1024];

    while position < size {
        let to_read = usize::try_from((size - position).min(buf.len() as u64)).unwrap_or(0);
        let n = file.read(&mut buf[..to_read]).ok()?;
        if n == 0 {
            break;
        }
        position += u64::try_from(n).unwrap_or(0);
        carry.extend_from_slice(&buf[..n]);
        let mut start = 0usize;
        while let Some(rel) = carry[start..].iter().position(|&b| b == b'\n') {
            let newline = start + rel;
            if newline - start > SHORT_ROLLOUT_LIMIT {
                from.dead = true;
                return Some(from);
            }
            let Ok(line) = std::str::from_utf8(&carry[start..newline]) else {
                from.dead = true;
                return Some(from);
            };
            let Ok(entry) = serde_json::from_str::<Value>(line) else {
                from.dead = true;
                return Some(from);
            };
            let entry_type = entry.get("type").and_then(Value::as_str).unwrap_or("");
            let payload_type = entry
                .get("payload")
                .and_then(Value::as_object)
                .and_then(|p| p.get("type"))
                .and_then(Value::as_str)
                .unwrap_or("");
            if (entry_type == "response_item" && payload_type == "message")
                || (entry_type == "event_msg"
                    && matches!(payload_type, "user_message" | "agent_message"))
            {
                from.retained += newline - start + 1;
                if from.retained > SHORT_ROLLOUT_LIMIT {
                    from.dead = true;
                    return Some(from);
                }
                from.text.push_str(line);
                from.text.push('\n');
            }
            from.offset += u64::try_from(newline - start + 1).unwrap_or(0);
            start = newline + 1;
        }
        carry.drain(..start);
        if carry.len() > SHORT_ROLLOUT_LIMIT {
            from.dead = true;
            return Some(from);
        }
    }
    Some(from)
}

fn extract_codex_exchanges(text: &str) -> Vec<CodexExchange> {
    let turns = parse_codex_transcript(text, 1000);
    let mut exchanges = Vec::new();
    let mut pending_user: Option<String> = None;
    for turn in turns {
        let combined = turn
            .parts
            .iter()
            .filter_map(|p| match p {
                ovis_claude_transcript::stubs::ConversationPart::Text { text, .. } => {
                    Some(text.as_str())
                }
                _ => None,
            })
            .collect::<Vec<_>>()
            .join("\n");
        if turn.role == ovis_claude_transcript::stubs::TurnRole::User {
            pending_user = Some(combined);
        } else if let Some(user) = pending_user.take() {
            exchanges.push(CodexExchange {
                user,
                assistant: combined,
            });
        }
    }
    exchanges
}

fn normalize_prompt(text: &str) -> String {
    text.split(js_blank::is_js_whitespace)
        .filter(|s| !s.is_empty())
        .collect::<Vec<_>>()
        .join(" ")
}

fn split_before_prompt_rows(screen: &str) -> Vec<String> {
    let mut parts = Vec::new();
    let mut current = String::new();
    for line in screen.split('\n') {
        let is_prompt = line
            .strip_prefix('\u{203a}')
            .is_some_and(|rest| rest.starts_with(' ') || rest.starts_with('\t'));
        if is_prompt && !current.is_empty() {
            parts.push(std::mem::take(&mut current));
        }
        if !current.is_empty() {
            current.push('\n');
        }
        current.push_str(line);
    }
    if !current.is_empty() {
        parts.push(current);
    }
    parts
}

fn turn_after(scan: &mut SaidScan, value: &Value) {
    let Some(entry) = value.as_object() else {
        return;
    };
    if entry.get("type").and_then(Value::as_str) != Some("event_msg") {
        return;
    }
    let Some(payload) = entry.get("payload").and_then(Value::as_object) else {
        return;
    };
    let ptype = payload.get("type").and_then(Value::as_str).unwrap_or("");
    if matches!(ptype, "task_started" | "turn_started") {
        scan.running = true;
    } else if matches!(ptype, "task_complete" | "turn_complete" | "turn_aborted") {
        scan.running = false;
        let has_error = payload.get("error").is_some_and(|e| !e.is_null());
        if ptype != "turn_aborted" && !has_error {
            return;
        }
        let ts = entry
            .get("timestamp")
            .and_then(Value::as_str)
            .and_then(parse_iso_ms)
            .unwrap_or(u64::MAX);
        scan.aborted_at = scan.aborted_at.max(ts);
    }
}

fn parse_iso_ms(ts: &str) -> Option<u64> {
    // Minimal RFC3339 parser for `YYYY-MM-DDTHH:MM:SS(.sss)?Z`
    let s = ts.strip_suffix('Z')?;
    let (date, time) = s.split_once('T')?;
    let mut d = date.split('-');
    let year: i64 = d.next()?.parse().ok()?;
    let month: u32 = d.next()?.parse().ok()?;
    let day: u32 = d.next()?.parse().ok()?;
    let (hms, frac) = match time.split_once('.') {
        Some((a, b)) => (a, Some(b)),
        None => (time, None),
    };
    let mut t = hms.split(':');
    let hour: u64 = t.next()?.parse().ok()?;
    let min: u64 = t.next()?.parse().ok()?;
    let sec: u64 = t.next()?.parse().ok()?;
    let ms: u64 = match frac {
        Some(f) => {
            let digits: String = f.chars().take(3).collect();
            let padded = format!("{digits:0<3}");
            padded.parse().ok()?
        }
        None => 0,
    };
    let days = days_from_civil(year, month, day)?;
    let secs = days.checked_mul(86_400)? + hour * 3600 + min * 60 + sec;
    secs.checked_mul(1000)?.checked_add(ms)
}

fn days_from_civil(year: i64, month: u32, day: u32) -> Option<u64> {
    if !(1..=12).contains(&month) || !(1..=31).contains(&day) {
        return None;
    }
    let y = year - i64::from(month <= 2);
    let era = y.div_euclid(400);
    let yoe = y - era * 400;
    let m = i64::from(month);
    let doy = (153 * (m + if m > 2 { -3 } else { 9 }) + 2) / 5 + i64::from(day) - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    let total = era * 146_097 + doe - 719_468;
    u64::try_from(total).ok()
}

fn last_finished_turn_id(text: &str) -> Option<(String, bool)> {
    let mut asked_turns: HashSet<String> = HashSet::new();
    let mut last_complete: Option<String> = None;
    for line in text.split('\n') {
        if !line.contains("\"task_complete\"") && !line.contains("\"item_completed\"") {
            continue;
        }
        let Ok(val) = serde_json::from_str::<Value>(line) else {
            continue;
        };
        let Some(payload) = val.get("payload").and_then(Value::as_object) else {
            continue;
        };
        let ptype = payload.get("type").and_then(Value::as_str).unwrap_or("");
        let Some(turn_id) = payload.get("turn_id").and_then(Value::as_str) else {
            continue;
        };
        if ptype == "item_completed"
            && payload
                .get("item")
                .and_then(Value::as_object)
                .and_then(|i| i.get("type"))
                .and_then(Value::as_str)
                == Some("UserMessage")
        {
            asked_turns.insert(turn_id.to_string());
        } else if ptype == "task_complete" {
            last_complete = Some(turn_id.to_string());
        }
    }
    let turn = last_complete?;
    let has_asked = asked_turns.contains(&turn);
    Some((turn, has_asked))
}

fn read_file_slice(file: &mut File, start: u64, end: u64) -> Option<Vec<u8>> {
    if end < start {
        return None;
    }
    file.seek(SeekFrom::Start(start)).ok()?;
    let len = usize::try_from(end - start).ok()?;
    let mut buf = vec![0u8; len];
    let mut filled = 0usize;
    while filled < len {
        let n = file.read(&mut buf[filled..]).ok()?;
        if n == 0 {
            break;
        }
        filled += n;
    }
    buf.truncate(filled);
    Some(buf)
}

fn bytes_contains(haystack: &[u8], needle: &[u8]) -> bool {
    find_subslice(haystack, needle).is_some()
}

fn find_subslice(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    if needle.is_empty() {
        return Some(0);
    }
    haystack
        .windows(needle.len())
        .position(|window| window == needle)
}
