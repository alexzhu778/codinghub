//! Supported engines (13 engines: 12 native + `gemini` generic channel), conversation/stream
//! sources, pagination constants, and session-id validation.

use std::fmt;
use std::str::FromStr;

use js_blank::js_trim;
use ovis_claude_transcript::transcript_records::MAX_TURNS;
use ovis_conversation_and_ledgers::conversation_shared::{
    ConversationPage, TRANSCRIPT_WINDOW_BYTES,
};
use serde::{Deserialize, Serialize};

use crate::error::ConvNormalizeError;

/// A page never holds more prompts than this (each opens a user + assistant pair).
pub const MAX_PAGE_PROMPTS: usize = MAX_TURNS / 2;

/// The default page size in prompts when the caller does not specify `prompts`.
pub const DEFAULT_PAGE_PROMPTS: usize = MAX_PAGE_PROMPTS;

/// Maximum byte span a widened page may cover (16 MiB).
pub const MAX_PAGE_BYTES: usize = 16 * 1024 * 1024;

/// Retention budget for cached Pi pages (4 MiB).
pub const PI_PAGE_CACHE_BYTES: usize = 4 * 1024 * 1024;

/// Bytes read from the head of a transcript to recover initial metadata (64 KiB).
pub const METADATA_HEAD_BYTES: usize = 64 * 1024;

/// Bytes hashed from the prefix of a transcript for rewrite detection (64 KiB).
pub const PREFIX_BYTES: usize = 64 * 1024;

/// Maximum cached live incremental parser entries per budget bucket.
pub const LIVE_TURN_ENTRIES: usize = 8;

/// Maximum retained bytes across live incremental parsers per budget bucket.
pub const LIVE_TURN_BYTES: usize = 2 * TRANSCRIPT_WINDOW_BYTES;

/// Maximum number of tracked pane read records.
pub const PANE_READS_MAX: usize = 128;

/// All 13 supported engines in Ovis conversation aggregation (12 native + `gemini` generic channel).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum SupportedEngine {
    Agy,
    Claude,
    Codex,
    Copilot,
    Devin,
    Gemini,
    Grok,
    Kimi,
    Muse,
    Omp,
    Opencode,
    Pi,
    Zcode,
}

impl SupportedEngine {
    /// All 13 supported engines in canonical alphabetical order.
    pub const ALL: [Self; 13] = [
        Self::Agy,
        Self::Claude,
        Self::Codex,
        Self::Copilot,
        Self::Devin,
        Self::Gemini,
        Self::Grok,
        Self::Kimi,
        Self::Muse,
        Self::Omp,
        Self::Opencode,
        Self::Pi,
        Self::Zcode,
    ];

    /// Canonical lowercase engine name.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Agy => "agy",
            Self::Claude => "claude",
            Self::Codex => "codex",
            Self::Copilot => "copilot",
            Self::Devin => "devin",
            Self::Gemini => "gemini",
            Self::Grok => "grok",
            Self::Kimi => "kimi",
            Self::Muse => "muse",
            Self::Omp => "omp",
            Self::Opencode => "opencode",
            Self::Pi => "pi",
            Self::Zcode => "zcode",
        }
    }

    /// Parses an engine name against the 13 supported engines.
    pub fn parse(raw: &str) -> Result<Self, ConvNormalizeError> {
        let trimmed = js_trim(raw);
        match trimmed {
            "agy" => Ok(Self::Agy),
            "claude" => Ok(Self::Claude),
            "codex" => Ok(Self::Codex),
            "copilot" => Ok(Self::Copilot),
            "devin" => Ok(Self::Devin),
            "gemini" => Ok(Self::Gemini),
            "grok" => Ok(Self::Grok),
            "kimi" => Ok(Self::Kimi),
            "muse" => Ok(Self::Muse),
            "omp" => Ok(Self::Omp),
            "opencode" => Ok(Self::Opencode),
            "pi" => Ok(Self::Pi),
            "zcode" => Ok(Self::Zcode),
            _ => Err(ConvNormalizeError::UnsupportedEngine(raw.to_string())),
        }
    }

    /// Returns `true` if `raw` matches one of the 13 supported engines.
    #[must_use]
    pub fn is_supported(raw: &str) -> bool {
        Self::parse(raw).is_ok()
    }

    /// Returns the file-based [`StreamSource`] for this engine, if it uses one.
    #[must_use]
    pub const fn stream_source(self) -> Option<StreamSource> {
        match self {
            Self::Agy => Some(StreamSource::AgyTranscript),
            Self::Claude => Some(StreamSource::ClaudeTranscript),
            Self::Codex => Some(StreamSource::CodexTranscript),
            Self::Grok => Some(StreamSource::GrokTranscript),
            Self::Kimi => Some(StreamSource::KimiTranscript),
            Self::Omp => Some(StreamSource::OmpTranscript),
            Self::Pi => Some(StreamSource::PiTranscript),
            Self::Opencode
            | Self::Zcode
            | Self::Copilot
            | Self::Devin
            | Self::Muse
            | Self::Gemini => None,
        }
    }

    /// Returns the primary [`ConversationSource`] wire identifier for this engine.
    #[must_use]
    pub const fn conversation_source(self) -> ConversationSource {
        match self {
            Self::Agy => ConversationSource::AgyTranscript,
            Self::Claude => ConversationSource::ClaudeTranscript,
            Self::Codex => ConversationSource::CodexTranscript,
            Self::Copilot => ConversationSource::CopilotTranscript,
            Self::Devin => ConversationSource::DevinTranscript,
            Self::Gemini => ConversationSource::CmdTranscript,
            Self::Grok => ConversationSource::GrokTranscript,
            Self::Kimi => ConversationSource::KimiTranscript,
            Self::Muse => ConversationSource::MuseTranscript,
            Self::Omp => ConversationSource::OmpTranscript,
            Self::Opencode => ConversationSource::OpencodeTranscript,
            Self::Pi => ConversationSource::PiTranscript,
            Self::Zcode => ConversationSource::Acp,
        }
    }
}

impl fmt::Display for SupportedEngine {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for SupportedEngine {
    type Err = ConvNormalizeError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Self::parse(s)
    }
}

/// Supported conversation sources (wire `source` field).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
pub enum ConversationSource {
    #[serde(rename = "acp")]
    Acp,
    #[serde(rename = "agy-transcript")]
    AgyTranscript,
    #[serde(rename = "claude-transcript")]
    ClaudeTranscript,
    #[serde(rename = "cmd-transcript")]
    CmdTranscript,
    #[serde(rename = "codex-transcript")]
    CodexTranscript,
    #[serde(rename = "copilot-transcript")]
    CopilotTranscript,
    #[serde(rename = "devin-transcript")]
    DevinTranscript,
    #[serde(rename = "grok-transcript")]
    GrokTranscript,
    #[serde(rename = "kimi-transcript")]
    KimiTranscript,
    #[serde(rename = "muse-transcript")]
    MuseTranscript,
    #[serde(rename = "omp-transcript")]
    OmpTranscript,
    #[serde(rename = "opencode-transcript")]
    OpencodeTranscript,
    #[serde(rename = "pi-transcript")]
    PiTranscript,
}

impl ConversationSource {
    /// Wire string representation matching `RecognizedConversation["source"]`.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Acp => "acp",
            Self::AgyTranscript => "agy-transcript",
            Self::ClaudeTranscript => "claude-transcript",
            Self::CmdTranscript => "cmd-transcript",
            Self::CodexTranscript => "codex-transcript",
            Self::CopilotTranscript => "copilot-transcript",
            Self::DevinTranscript => "devin-transcript",
            Self::GrokTranscript => "grok-transcript",
            Self::KimiTranscript => "kimi-transcript",
            Self::MuseTranscript => "muse-transcript",
            Self::OmpTranscript => "omp-transcript",
            Self::OpencodeTranscript => "opencode-transcript",
            Self::PiTranscript => "pi-transcript",
        }
    }

    /// Parses a wire `source` string, rejecting any unsupported engine source.
    pub fn parse(raw: &str) -> Result<Self, ConvNormalizeError> {
        match js_trim(raw) {
            "acp" => Ok(Self::Acp),
            "agy-transcript" => Ok(Self::AgyTranscript),
            "claude-transcript" => Ok(Self::ClaudeTranscript),
            "cmd-transcript" => Ok(Self::CmdTranscript),
            "codex-transcript" => Ok(Self::CodexTranscript),
            "copilot-transcript" => Ok(Self::CopilotTranscript),
            "devin-transcript" => Ok(Self::DevinTranscript),
            "grok-transcript" => Ok(Self::GrokTranscript),
            "kimi-transcript" => Ok(Self::KimiTranscript),
            "muse-transcript" => Ok(Self::MuseTranscript),
            "omp-transcript" => Ok(Self::OmpTranscript),
            "opencode-transcript" => Ok(Self::OpencodeTranscript),
            "pi-transcript" => Ok(Self::PiTranscript),
            _ => Err(ConvNormalizeError::UnsupportedSource(raw.to_string())),
        }
    }

    /// Converts to [`StreamSource`] if this source is a file-backed transcript stream.
    #[must_use]
    pub const fn to_stream_source(self) -> Option<StreamSource> {
        match self {
            Self::AgyTranscript => Some(StreamSource::AgyTranscript),
            Self::ClaudeTranscript => Some(StreamSource::ClaudeTranscript),
            Self::CodexTranscript => Some(StreamSource::CodexTranscript),
            Self::GrokTranscript => Some(StreamSource::GrokTranscript),
            Self::KimiTranscript => Some(StreamSource::KimiTranscript),
            Self::OmpTranscript => Some(StreamSource::OmpTranscript),
            Self::PiTranscript => Some(StreamSource::PiTranscript),
            Self::Acp
            | Self::CmdTranscript
            | Self::CopilotTranscript
            | Self::DevinTranscript
            | Self::MuseTranscript
            | Self::OpencodeTranscript => None,
        }
    }

    /// Returns the engine associated with this source, or `None` for generic `acp`/`cmd-transcript`.
    #[must_use]
    pub const fn engine(self) -> Option<SupportedEngine> {
        match self {
            Self::Acp | Self::CmdTranscript => None,
            Self::AgyTranscript => Some(SupportedEngine::Agy),
            Self::ClaudeTranscript => Some(SupportedEngine::Claude),
            Self::CodexTranscript => Some(SupportedEngine::Codex),
            Self::CopilotTranscript => Some(SupportedEngine::Copilot),
            Self::DevinTranscript => Some(SupportedEngine::Devin),
            Self::GrokTranscript => Some(SupportedEngine::Grok),
            Self::KimiTranscript => Some(SupportedEngine::Kimi),
            Self::MuseTranscript => Some(SupportedEngine::Muse),
            Self::OmpTranscript => Some(SupportedEngine::Omp),
            Self::OpencodeTranscript => Some(SupportedEngine::Opencode),
            Self::PiTranscript => Some(SupportedEngine::Pi),
        }
    }

    /// Returns `true` if this source supports incremental live-turn parsing.
    #[must_use]
    pub const fn is_incremental(self) -> bool {
        matches!(
            self,
            Self::CodexTranscript
                | Self::OmpTranscript
                | Self::ClaudeTranscript
                | Self::PiTranscript
        )
    }
}

impl fmt::Display for ConversationSource {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for ConversationSource {
    type Err = ConvNormalizeError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Self::parse(s)
    }
}

/// File-backed transcript stream sources for the supported engines only.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
pub enum StreamSource {
    #[serde(rename = "agy-transcript")]
    AgyTranscript,
    #[serde(rename = "claude-transcript")]
    ClaudeTranscript,
    #[serde(rename = "codex-transcript")]
    CodexTranscript,
    #[serde(rename = "grok-transcript")]
    GrokTranscript,
    #[serde(rename = "kimi-transcript")]
    KimiTranscript,
    #[serde(rename = "omp-transcript")]
    OmpTranscript,
    #[serde(rename = "pi-transcript")]
    PiTranscript,
}

impl StreamSource {
    /// All 7 file-backed stream sources for supported engines.
    pub const ALL: [Self; 7] = [
        Self::AgyTranscript,
        Self::ClaudeTranscript,
        Self::CodexTranscript,
        Self::GrokTranscript,
        Self::KimiTranscript,
        Self::OmpTranscript,
        Self::PiTranscript,
    ];

    /// Wire string representation.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::AgyTranscript => "agy-transcript",
            Self::ClaudeTranscript => "claude-transcript",
            Self::CodexTranscript => "codex-transcript",
            Self::GrokTranscript => "grok-transcript",
            Self::KimiTranscript => "kimi-transcript",
            Self::OmpTranscript => "omp-transcript",
            Self::PiTranscript => "pi-transcript",
        }
    }

    /// Parses a stream source string strictly for the 7 supported stream engines.
    pub fn parse(raw: &str) -> Result<Self, ConvNormalizeError> {
        match js_trim(raw) {
            "agy-transcript" => Ok(Self::AgyTranscript),
            "claude-transcript" => Ok(Self::ClaudeTranscript),
            "codex-transcript" => Ok(Self::CodexTranscript),
            "grok-transcript" => Ok(Self::GrokTranscript),
            "kimi-transcript" => Ok(Self::KimiTranscript),
            "omp-transcript" => Ok(Self::OmpTranscript),
            "pi-transcript" => Ok(Self::PiTranscript),
            _ => Err(ConvNormalizeError::UnsupportedSource(raw.to_string())),
        }
    }

    /// Associated [`SupportedEngine`].
    #[must_use]
    pub const fn engine(self) -> SupportedEngine {
        match self {
            Self::AgyTranscript => SupportedEngine::Agy,
            Self::ClaudeTranscript => SupportedEngine::Claude,
            Self::CodexTranscript => SupportedEngine::Codex,
            Self::GrokTranscript => SupportedEngine::Grok,
            Self::KimiTranscript => SupportedEngine::Kimi,
            Self::OmpTranscript => SupportedEngine::Omp,
            Self::PiTranscript => SupportedEngine::Pi,
        }
    }

    /// Converts to [`IncrementalSource`] if this stream supports incremental parsing.
    #[must_use]
    pub const fn to_incremental(self) -> Option<IncrementalSource> {
        match self {
            Self::CodexTranscript => Some(IncrementalSource::CodexTranscript),
            Self::OmpTranscript => Some(IncrementalSource::OmpTranscript),
            Self::ClaudeTranscript => Some(IncrementalSource::ClaudeTranscript),
            Self::PiTranscript => Some(IncrementalSource::PiTranscript),
            Self::AgyTranscript | Self::GrokTranscript | Self::KimiTranscript => None,
        }
    }

    /// Returns `true` if this source supports incremental live-turn parsing.
    #[must_use]
    pub const fn is_incremental(self) -> bool {
        self.to_incremental().is_some()
    }

    /// Returns `true` if history boundary scanning (`/clear` or `context_clear`,
    /// settings tracking, Claude branching, or Kimi undo) applies to this source.
    #[must_use]
    pub const fn scans_history_boundary(self) -> bool {
        !matches!(
            self,
            Self::CodexTranscript | Self::GrokTranscript | Self::AgyTranscript
        )
    }
}

impl From<StreamSource> for ConversationSource {
    fn from(value: StreamSource) -> Self {
        match value {
            StreamSource::AgyTranscript => Self::AgyTranscript,
            StreamSource::ClaudeTranscript => Self::ClaudeTranscript,
            StreamSource::CodexTranscript => Self::CodexTranscript,
            StreamSource::GrokTranscript => Self::GrokTranscript,
            StreamSource::KimiTranscript => Self::KimiTranscript,
            StreamSource::OmpTranscript => Self::OmpTranscript,
            StreamSource::PiTranscript => Self::PiTranscript,
        }
    }
}

impl fmt::Display for StreamSource {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for StreamSource {
    type Err = ConvNormalizeError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Self::parse(s)
    }
}

/// Supported stream sources that maintain incremental live-turn parser state.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum IncrementalSource {
    CodexTranscript,
    OmpTranscript,
    ClaudeTranscript,
    PiTranscript,
}

/// Retention budget bucket for live incremental parsers.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum LiveTurnBudgetBucket {
    CodexOmpClaude,
    Pi,
}

impl IncrementalSource {
    /// Converts back to [`StreamSource`].
    #[must_use]
    pub const fn as_stream_source(self) -> StreamSource {
        match self {
            Self::CodexTranscript => StreamSource::CodexTranscript,
            Self::OmpTranscript => StreamSource::OmpTranscript,
            Self::ClaudeTranscript => StreamSource::ClaudeTranscript,
            Self::PiTranscript => StreamSource::PiTranscript,
        }
    }

    /// Retention budget bucket matching `conversation.ts::liveTurnBudget`.
    #[must_use]
    pub const fn budget_bucket(self) -> LiveTurnBudgetBucket {
        match self {
            Self::PiTranscript => LiveTurnBudgetBucket::Pi,
            Self::CodexTranscript | Self::OmpTranscript | Self::ClaudeTranscript => {
                LiveTurnBudgetBucket::CodexOmpClaude
            }
        }
    }
}

/// Computes the effective prompt count for a [`ConversationPage`], matching
/// `conversation.ts::pagePrompts`.
///
/// Non-finite or absent values default to [`DEFAULT_PAGE_PROMPTS`]; finite values
/// are floored and clamped to `[1, MAX_PAGE_PROMPTS]`.
#[must_use]
pub fn page_prompts(page: &ConversationPage) -> usize {
    match page.prompts {
        Some(asked) if asked.is_finite() => {
            let floored = asked.floor();
            if floored < 1.0 {
                1
            } else if floored > MAX_PAGE_PROMPTS as f64 {
                MAX_PAGE_PROMPTS
            } else {
                floored as usize
            }
        }
        _ => DEFAULT_PAGE_PROMPTS,
    }
}

/// Returns `true` if `id` is a valid UUID (`8-4-4-4-12` hex, case-insensitive).
///
/// Matches `SESSION_ID` in `conversation.ts:134` to keep session paths traversal-free.
#[must_use]
pub fn is_valid_session_id(id: &str) -> bool {
    let bytes = id.as_bytes();
    if bytes.len() != 36 {
        return false;
    }
    for (idx, &b) in bytes.iter().enumerate() {
        if matches!(idx, 8 | 13 | 18 | 23) {
            if b != b'-' {
                return false;
            }
        } else if !b.is_ascii_hexdigit() {
            return false;
        }
    }
    true
}

/// Validates a session identifier, returning [`ConvNormalizeError::InvalidSessionId`] if invalid.
pub fn validate_session_id(id: &str) -> Result<&str, ConvNormalizeError> {
    if is_valid_session_id(id) {
        Ok(id)
    } else {
        Err(ConvNormalizeError::InvalidSessionId(id.to_string()))
    }
}
