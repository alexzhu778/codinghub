//! Port of `ovis/server/transcript-turns.ts` (pruned to the 9 supported engines).
//!
//! Supported engines: `agy`, `claude`, `codex`, `grok`, `kimi`, `omp`,
//! `opencode`, `pi`, `zcode`. Non-9-engine branches (`copilot`, `letta`, `muse`,
//! `gjc`, `omo`, `cmd`, etc.) are pruned and rejected with
//! [`StoreError::UnsupportedEngine`].
//!
//! Directly reuses [`ovis_claude_transcript::claude_transcript`] and
//! [`ovis_claude_transcript::transcript_records`].

use std::collections::{HashMap, HashSet};
use std::path::Path;
use std::str::FromStr;
use std::sync::OnceLock;

use ovis_claude_transcript::claude_transcript::{
    claude_images, is_claude_stop_entry, is_command_entry, senpi_prompt, without_picture_bytes,
};
use ovis_claude_transcript::transcript_records::{
    claude_handback, claude_peer_notice, pi_message, pi_prompt_images,
};
use ovis_grok_omp_acp_readers::SupportedEngine;
use regex::Regex;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::error::StoreError;
use crate::kimi::kimi_prompt;
use crate::proc_fs::{JS_WS_CLASS, js_trim};

const CLAUDE_CHAIN_LINE_BYTES: usize = 1024 * 1024;
const PEER_MARK: &[u8] = b"\"kind\":\"peer\"";

/// Transcript stream sources retained under the 9-engine scope.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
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
    /// Canonical string name of this stream source.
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

    /// The [`SupportedEngine`] corresponding to this stream source.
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

    /// Fast byte-level prefilter mark for candidate turn-opening lines.
    #[must_use]
    pub const fn turn_mark(self) -> &'static [u8] {
        match self {
            Self::AgyTranscript => b"\"USER_INPUT\"",
            Self::ClaudeTranscript | Self::OmpTranscript | Self::PiTranscript => b"\"user\"",
            Self::CodexTranscript => b"\"task_started\"",
            Self::GrokTranscript => b"\"user_message_chunk\"",
            Self::KimiTranscript => b"\"context.append_message\"",
        }
    }
}

impl FromStr for StreamSource {
    type Err = StoreError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s {
            "agy-transcript" => Ok(Self::AgyTranscript),
            "claude-transcript" => Ok(Self::ClaudeTranscript),
            "codex-transcript" => Ok(Self::CodexTranscript),
            "grok-transcript" => Ok(Self::GrokTranscript),
            "kimi-transcript" => Ok(Self::KimiTranscript),
            "omp-transcript" => Ok(Self::OmpTranscript),
            "pi-transcript" => Ok(Self::PiTranscript),
            other => Err(StoreError::UnsupportedEngine(other.to_owned())),
        }
    }
}

/// Result of [`opens_turn`], matching TS `boolean | "inline"`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum TurnOpen {
    /// Does not open a turn (`false`).
    No,
    /// Opens a new turn and page boundary (`true`).
    Yes,
    /// Inline prompt (e.g., senpi prompt accompanied by host tool results):
    /// forks the branch and advances the prompt chain without opening a new page.
    Inline,
}

impl TurnOpen {
    /// Returns `true` for both [`TurnOpen::Yes`] and [`TurnOpen::Inline`].
    #[must_use]
    pub const fn is_truthy(self) -> bool {
        !matches!(self, Self::No)
    }
}

/// Pending slash-command echo branch state inside [`ClaudeBranch`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ClaudeEcho {
    pub range: (usize, usize),
    pub line: HashSet<String>,
}

/// Tracks Claude Code's `parentUuid` chain and off-branch `/rewind` forks while
/// scanning a transcript file.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ClaudeBranch {
    pub last: Option<String>,
    pub ends: HashMap<String, usize>,
    pub answers: Vec<usize>,
    pub forks: Vec<(usize, usize)>,
    pub echo: Option<ClaudeEcho>,
}

/// Returns all off-branch fork byte intervals for `branch`, including an active
/// command echo fork once the chain continues on it.
#[must_use]
pub fn claude_forks(branch: &ClaudeBranch) -> Vec<(usize, usize)> {
    if let (Some(echo), Some(last)) = (&branch.echo, &branch.last)
        && echo.line.contains(last)
    {
        let mut out = branch.forks.clone();
        out.push(echo.range);
        return out;
    }
    branch.forks.clone()
}

fn answered_between(answers: &[usize], from: usize, to: usize) -> bool {
    let idx = answers.partition_point(|&a| a < from);
    idx < answers.len() && answers[idx] < to
}

fn command_echo_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        #[allow(clippy::expect_used)]
        Regex::new(&format!(
            r"^{JS_WS_CLASS}*(?:<command-message>[^<]*</command-message>{JS_WS_CLASS}*)?<command-name>/"
        ))
        .expect("valid static command echo regex")
    })
}

/// Returns `true` when `entry` is a Claude Code local slash-command echo record.
#[must_use]
pub fn claude_command_echo_record(entry: &Value) -> bool {
    let Some(obj) = entry.as_object() else {
        return false;
    };
    let text = if obj.get("type").and_then(Value::as_str) == Some("system")
        && obj.get("subtype").and_then(Value::as_str) == Some("local_command")
    {
        obj.get("content").and_then(Value::as_str)
    } else if obj.get("type").and_then(Value::as_str) == Some("user")
        && !is_js_truthy(obj.get("isMeta"))
    {
        obj.get("message")
            .and_then(Value::as_object)
            .and_then(|m| m.get("content"))
            .and_then(Value::as_str)
    } else {
        None
    };
    text.is_some_and(|t| command_echo_re().is_match(t))
}

fn is_js_truthy(val: Option<&Value>) -> bool {
    match val {
        None | Some(Value::Null) => false,
        Some(Value::Bool(b)) => *b,
        Some(Value::Number(n)) => n.as_f64().is_some_and(|f| f != 0.0 && !f.is_nan()),
        Some(Value::String(s)) => !s.is_empty(),
        Some(Value::Array(_) | Value::Object(_)) => true,
    }
}

fn contains_subslice(haystack: &[u8], needle: &[u8]) -> bool {
    if needle.is_empty() {
        return true;
    }
    haystack.windows(needle.len()).any(|w| w == needle)
}

/// Follows one JSONL line of a Claude transcript to update `branch` and detect
/// `/rewind` forks.
pub fn follow_claude_branch(
    branch: &mut ClaudeBranch,
    line: &[u8],
    start: usize,
    end: usize,
    floor: usize,
) -> Option<Value> {
    if !contains_subslice(line, b"\"uuid\"") {
        return None;
    }
    let raw_text = String::from_utf8_lossy(line);
    let text = if line.len() > CLAUDE_CHAIN_LINE_BYTES {
        without_picture_bytes(&raw_text)
    } else {
        raw_text.into_owned()
    };
    if text.len() > CLAUDE_CHAIN_LINE_BYTES {
        branch.last = None;
        return serde_json::from_str(&text).ok();
    }
    let Ok(entry) = serde_json::from_str::<Value>(&text) else {
        branch.last = None;
        return None;
    };
    let Some(obj) = entry.as_object() else {
        return Some(entry);
    };
    let Some(uuid) = obj.get("uuid").and_then(Value::as_str) else {
        return Some(entry);
    };
    if obj.get("isSidechain") == Some(&Value::Bool(true)) {
        return Some(entry);
    }

    // `parent`: None means missing/non-string; Some(None) means null parent; Some(Some(id)) means parent UUID.
    let parent: Option<Option<&str>> = match obj.get("parentUuid") {
        Some(Value::Null) => match obj.get("logicalParentUuid").and_then(Value::as_str) {
            Some(lp) => Some(Some(lp)),
            None => Some(None),
        },
        Some(Value::String(p)) => Some(Some(p.as_str())),
        _ => None,
    };

    let prompt = opens_turn(StreamSource::ClaudeTranscript, &text, None).is_truthy();
    let echo = !prompt && claude_command_echo_record(&entry);

    if let Some(ref mut active_echo) = branch.echo
        && let Some(Some(p)) = parent
        && active_echo.line.contains(p)
    {
        if prompt {
            branch.forks.push(active_echo.range);
            branch.echo = None;
        } else {
            active_echo.line.insert(uuid.to_owned());
        }
    } else if prompt {
        branch.echo = None;
    }

    if let (Some(last), Some(parent_opt)) = (branch.last.as_deref(), parent)
        && parent_opt != Some(last)
        && (prompt || echo)
    {
        let from = match parent_opt {
            None => Some(floor),
            Some(p) => branch.ends.get(p).copied(),
        };
        if let Some(from_pos) = from {
            let clamped = from_pos.max(floor);
            if clamped < start && answered_between(&branch.answers, clamped, start) {
                let range = (clamped, start);
                if prompt {
                    branch.forks.push(range);
                } else {
                    let mut set = HashSet::new();
                    set.insert(uuid.to_owned());
                    branch.echo = Some(ClaudeEcho { range, line: set });
                }
            }
        }
    }

    if obj.get("type").and_then(Value::as_str) == Some("assistant") {
        branch.answers.push(start);
    }
    branch.ends.insert(uuid.to_owned(), end);
    branch.last = Some(uuid.to_owned());
    Some(entry)
}

/// Determines whether a single JSONL line opens a conversation turn for `source`.
#[must_use]
pub fn opens_turn(source: StreamSource, line: &str, blobs: Option<&Path>) -> TurnOpen {
    let Ok(entry) = serde_json::from_str::<Value>(line) else {
        return TurnOpen::No;
    };
    let Some(obj) = entry.as_object() else {
        return TurnOpen::No;
    };

    match source {
        StreamSource::CodexTranscript => {
            let is_start = obj.get("type").and_then(Value::as_str) == Some("event_msg")
                && obj
                    .get("payload")
                    .and_then(Value::as_object)
                    .and_then(|p| p.get("type"))
                    .and_then(Value::as_str)
                    == Some("task_started");
            if is_start {
                TurnOpen::Yes
            } else {
                TurnOpen::No
            }
        }
        StreamSource::KimiTranscript => {
            if kimi_prompt(&entry).is_some() {
                TurnOpen::Yes
            } else {
                TurnOpen::No
            }
        }
        StreamSource::AgyTranscript
        | StreamSource::GrokTranscript
        | StreamSource::OmpTranscript
        | StreamSource::PiTranscript => {
            let Some(message) = pi_message(&entry) else {
                return TurnOpen::No;
            };
            if message.get("role").and_then(Value::as_str) != Some("user") {
                return TurnOpen::No;
            }
            let has_text = message
                .get("content")
                .and_then(Value::as_array)
                .is_some_and(|arr| {
                    arr.iter().any(|part| {
                        part.as_object().is_some_and(|p| {
                            p.get("type").and_then(Value::as_str) == Some("text")
                                && p.get("text")
                                    .and_then(Value::as_str)
                                    .is_some_and(|t| !t.is_empty())
                        })
                    })
                });
            if has_text {
                return TurnOpen::Yes;
            }
            let has_images = match source {
                StreamSource::OmpTranscript => {
                    !pi_prompt_images(&entry, &message, blobs).is_empty()
                }
                StreamSource::PiTranscript => !pi_prompt_images(&entry, &message, None).is_empty(),
                _ => false,
            };
            if has_images {
                TurnOpen::Yes
            } else {
                TurnOpen::No
            }
        }
        StreamSource::ClaudeTranscript => {
            if claude_peer_notice(&entry).is_some() {
                return if claude_handback(&entry).is_none() {
                    TurnOpen::Yes
                } else {
                    TurnOpen::No
                };
            }
            if obj.get("type").and_then(Value::as_str) != Some("user")
                || is_js_truthy(obj.get("isMeta"))
                || is_js_truthy(obj.get("isCompactSummary"))
            {
                return TurnOpen::No;
            }
            let content = obj
                .get("message")
                .and_then(Value::as_object)
                .and_then(|m| m.get("content"));
            if is_claude_stop_entry(obj, content) {
                return TurnOpen::No;
            }
            if let Some(s) = content.and_then(Value::as_str) {
                return if !is_command_entry(s, obj) {
                    TurnOpen::Yes
                } else {
                    TurnOpen::No
                };
            }
            let Some(arr) = content.and_then(Value::as_array) else {
                return TurnOpen::No;
            };
            let sent = senpi_prompt(obj, content);
            let own: Vec<Value> = sent
                .own
                .into_iter()
                .filter(|block| !block.is_null())
                .collect();
            let has_text = own.iter().any(|block| {
                block.as_object().is_some_and(|b| {
                    b.get("type").and_then(Value::as_str) == Some("text")
                        && b.get("text").and_then(Value::as_str).is_some_and(|t| {
                            let trimmed = js_trim(t);
                            !trimmed.is_empty() && !is_command_entry(trimmed, obj)
                        })
                })
            });
            let has_tool_result = arr.iter().any(|block| {
                block
                    .as_object()
                    .and_then(|b| b.get("type"))
                    .and_then(Value::as_str)
                    == Some("tool_result")
            });
            let uuid = obj.get("uuid").and_then(Value::as_str);
            let prompt =
                has_text || (!has_tool_result && !claude_images(uuid, &own, &[]).is_empty());
            if prompt && !sent.hosts.is_empty() {
                TurnOpen::Inline
            } else if prompt {
                TurnOpen::Yes
            } else {
                TurnOpen::No
            }
        }
    }
}

/// String-source wrapper around [`opens_turn`] that rejects unsupported engines
/// with [`StoreError::UnsupportedEngine`].
///
/// # Errors
/// Returns [`StoreError::UnsupportedEngine`] if `source` is not a supported
/// 9-engine transcript source.
pub fn opens_turn_for_source(
    source: &str,
    line: &str,
    blobs: Option<&Path>,
) -> Result<TurnOpen, StoreError> {
    let parsed = StreamSource::from_str(source)?;
    Ok(opens_turn(parsed, line, blobs))
}

/// Tracks the last turn-opening Claude prompt's parent and whether an assistant
/// entry has answered it since (`server/transcript-turns.ts` `PromptChain`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PromptChain {
    pub parent: Option<String>,
    pub answered: bool,
}

impl Default for PromptChain {
    fn default() -> Self {
        Self {
            parent: None,
            answered: true,
        }
    }
}

/// Scans `bytes` for line offsets that open a new conversation turn for `source`.
pub fn turn_starts(
    bytes: &[u8],
    source: StreamSource,
    chain: &mut PromptChain,
    blobs: Option<&Path>,
) -> Vec<usize> {
    let mut starts = Vec::new();
    let mark = source.turn_mark();
    let mut offset = 0usize;
    while offset < bytes.len() {
        let newline = bytes[offset..]
            .iter()
            .position(|&b| b == b'\n')
            .map(|i| offset + i);
        let end = newline.unwrap_or(bytes.len());
        let line = &bytes[offset..end];

        if source == StreamSource::ClaudeTranscript
            && contains_subslice(line, b"\"type\":\"assistant\"")
        {
            chain.answered = true;
        }
        let candidate = contains_subslice(line, mark)
            || (source == StreamSource::ClaudeTranscript && contains_subslice(line, PEER_MARK));
        let opens = if candidate {
            opens_turn(source, &String::from_utf8_lossy(line), blobs)
        } else {
            TurnOpen::No
        };

        if opens.is_truthy() {
            if source == StreamSource::ClaudeTranscript {
                let mut parent: Option<String> = None;
                let mut peer = false;
                if let Ok(entry) = serde_json::from_slice::<Value>(line) {
                    if let Some(p) = entry
                        .as_object()
                        .and_then(|o| o.get("parentUuid"))
                        .and_then(Value::as_str)
                    {
                        parent = Some(p.to_owned());
                    }
                    peer = claude_peer_notice(&entry).is_some();
                }
                if peer {
                    starts.push(offset);
                    offset = end.saturating_add(1);
                    continue;
                }
                if opens == TurnOpen::Yes
                    && (chain.answered
                        || parent.is_none()
                        || parent.as_deref() != chain.parent.as_deref())
                {
                    starts.push(offset);
                }
                chain.parent = parent;
                chain.answered = false;
            } else {
                starts.push(offset);
            }
        }

        offset = end.saturating_add(1);
    }
    starts
}

/// String-source wrapper around [`turn_starts`] that rejects unsupported engines
/// with [`StoreError::UnsupportedEngine`].
///
/// # Errors
/// Returns [`StoreError::UnsupportedEngine`] if `source` is not a supported
/// 9-engine transcript source.
pub fn turn_starts_for_source(
    bytes: &[u8],
    source: &str,
    chain: &mut PromptChain,
    blobs: Option<&Path>,
) -> Result<Vec<usize>, StoreError> {
    let parsed = StreamSource::from_str(source)?;
    Ok(turn_starts(bytes, parsed, chain, blobs))
}
