//! Logical transcript stream abstraction across single-file, multi-file Codex
//! history chains, Pi branch segments, Grok projections, and Agy step projections.
//!
//! Mirrors `TranscriptStream`, `transcriptStream`, `readStream`, `readStreamInto`,
//! `bytesBefore`, and `turnBlobs` in `ovis/server/conversation.ts`.

use std::collections::HashSet;
use std::fs::{self, File};
use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};

use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use js_blank::js_trim;
use ovis_codex_rollout_parser::history::codex_history_segments;
use ovis_conv_normalize::{
    RevisionStat, RevisionTracker, StreamSource, agy_user_text, hide_off_branch, to_base36,
};
use ovis_conversation_and_ledgers::conversation_shared::{FileIdentity, bind_file, open_bound};
use ovis_grok_omp_acp_readers::grok::{FileStat as GrokFileStat, grok_projection};
use ovis_pi_codex_readers::pi_tree::PiIndexCache;
use ovis_pi_omp_stores::omp::omp_blob_store;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest, Sha256};

use crate::error::ConvPaginationError;

/// Maximum byte length of a single Agy ledger line (16 MiB).
const AGY_MAX_LINE: usize = 16 * 1024 * 1024;
/// Maximum step entries scanned in an Agy ledger.
const AGY_MAX_ENTRIES: usize = 100_000;

/// One contiguous byte slice within a physical file contributing to a [`TranscriptStream`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StreamSegment {
    /// Physical filesystem path for this segment.
    pub path: PathBuf,
    /// Starting byte offset in the logical stream.
    pub start: usize,
    /// Byte length of this segment in the logical stream.
    pub length: usize,
    /// Starting byte offset inside the physical file.
    pub offset: usize,
}

/// Contiguous byte range `[start, end)` in an Agy ledger file.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct AgySegment {
    pub start: usize,
    pub end: usize,
}

/// Reduced Agy activity state (`"working"` or `"idle"`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum AgyActivity {
    Working,
    Idle,
}

impl AgyActivity {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Working => "working",
            Self::Idle => "idle",
        }
    }
}

/// Reduced projection of an Agy step ledger, matching `AgyProjection` in `ovis/server/agy.ts`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AgyProjection {
    pub segments: Vec<AgySegment>,
    pub prompt_starts: Vec<usize>,
    pub revision: String,
    pub indices: Vec<u64>,
    pub activity: AgyActivity,
    pub model: Option<String>,
    pub reasoning_effort: Option<String>,
}

/// Logical transcript stream assembled over one or more physical files.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TranscriptStream {
    /// Stable stream identity including `(dev, ino)` base-36, chain/branch/projection hash,
    /// revision generation token, and any `/clear` / `-fork-` suffixes.
    pub id: String,
    /// Ordered segments composing `[0, length)`.
    pub files: Vec<StreamSegment>,
    /// Total logical byte length of the stream.
    pub length: usize,
    /// Byte offset of the active history floor (after the latest `/clear` or `context_clear`).
    pub floor: usize,
    /// Off-branch byte ranges masked to spaces on reads (preserving `\n`).
    pub hidden: Vec<(usize, usize)>,
    /// Precomputed prompt-start offsets in logical stream coordinates (Grok & Agy).
    pub prompt_starts: Option<Vec<usize>>,
}

impl TranscriptStream {
    /// Returns the path of the live (trailing) segment, if any.
    #[must_use]
    pub fn live_path(&self) -> Option<&Path> {
        self.files.last().map(|seg| seg.path.as_path())
    }
}

/// Builds a [`TranscriptStream`] for `source` at `path`, matching `transcriptStream`
/// in `ovis/server/conversation.ts:485-529`.
pub fn build_transcript_stream(
    source: StreamSource,
    path: &Path,
    stat: RevisionStat,
    codex_home: Option<&Path>,
    agy: Option<&AgyProjection>,
    revisions: &mut RevisionTracker,
    pi_tree: &mut PiIndexCache,
) -> Result<TranscriptStream, ConvPaginationError> {
    let file_size = usize::try_from(stat.size)
        .map_err(|_| ConvPaginationError::unavailable("transcript_missing"))?;

    let mut raw_segments: Vec<(PathBuf, usize, usize)> = Vec::new();
    let mut prompt_starts: Option<Vec<usize>> = None;
    let mut grok_rev: Option<String> = None;
    let mut is_pi_branch = false;

    match source {
        StreamSource::CodexTranscript => {
            let segments = codex_history_segments(path, codex_home)
                .map_err(|_| ConvPaginationError::unavailable("transcript_missing"))?;
            for seg in segments {
                if let Some(id) = seg.identity {
                    bind_file(&seg.path, FileIdentity::new(id.dev, id.ino));
                }
                let end = usize::try_from(seg.end).unwrap_or(usize::MAX);
                raw_segments.push((seg.path, 0, end));
            }
        }
        StreamSource::GrokTranscript => {
            let grok_stat = GrokFileStat {
                dev: stat.dev,
                ino: stat.ino,
                size: stat.size,
                mtime_ms: (stat.mtime_ns / 1_000_000) as i64,
                ctime_ms: (stat.ctime_ns / 1_000_000) as i64,
            };
            let proj = grok_projection(path, grok_stat)
                .map_err(|_| ConvPaginationError::unavailable("transcript_missing"))?;
            for seg in proj.segments {
                let start = usize::try_from(seg.start).unwrap_or(0);
                let end = usize::try_from(seg.end).unwrap_or(file_size);
                raw_segments.push((path.to_path_buf(), start, end));
            }
            prompt_starts = Some(
                proj.prompt_starts
                    .into_iter()
                    .filter_map(|v| usize::try_from(v).ok())
                    .collect(),
            );
            grok_rev = Some(proj.revision);
        }
        StreamSource::AgyTranscript => {
            let proj = agy.ok_or_else(|| ConvPaginationError::unavailable("transcript_missing"))?;
            for seg in &proj.segments {
                raw_segments.push((path.to_path_buf(), seg.start, seg.end));
            }
            prompt_starts = Some(proj.prompt_starts.clone());
        }
        StreamSource::PiTranscript => {
            let segments = pi_tree
                .branch_segments(path, stat.size, None)
                .map_err(|_| ConvPaginationError::unavailable("branch_unreadable"))?
                .ok_or_else(|| ConvPaginationError::unavailable("branch_unreadable"))?;
            for seg in segments {
                let start = usize::try_from(seg.start).unwrap_or(0);
                let end = usize::try_from(seg.end).unwrap_or(file_size);
                raw_segments.push((path.to_path_buf(), start, end));
            }
            is_pi_branch = true;
        }
        StreamSource::ClaudeTranscript
        | StreamSource::OmpTranscript
        | StreamSource::KimiTranscript => {
            raw_segments.push((path.to_path_buf(), 0, file_size));
        }
    }

    let mut files = Vec::with_capacity(raw_segments.len());
    let mut stream_len = 0usize;
    for (seg_path, seg_start, seg_end) in raw_segments {
        let end = if seg_path == path {
            seg_end.min(file_size)
        } else {
            seg_end
        };
        if end <= seg_start {
            continue;
        }
        let length = end - seg_start;
        files.push(StreamSegment {
            path: seg_path,
            start: stream_len,
            length,
            offset: seg_start,
        });
        stream_len = stream_len.saturating_add(length);
    }

    let chain = if let Some(rev) = grok_rev {
        let path_hash = sha256_base64url_10(path.to_string_lossy().as_bytes());
        format!("-grok-{path_hash}-{rev}")
    } else if let Some(proj) = agy {
        format!("-agy-{}", proj.revision)
    } else if is_pi_branch {
        let mut layout = String::new();
        for (idx, file) in files.iter().enumerate() {
            if idx > 0 {
                layout.push('\n');
            }
            if idx + 1 == files.len() {
                layout.push_str(&file.offset.to_string());
            } else {
                layout.push_str(&format!("{}\0{}", file.offset, file.length));
            }
        }
        format!("-{}", sha256_base64url_10(layout.as_bytes()))
    } else if source == StreamSource::CodexTranscript && files.len() > 1 {
        let mut earlier = Vec::with_capacity(files.len() - 1);
        for file in &files[..files.len() - 1] {
            let ident = fs::metadata(&file.path)
                .ok()
                .map(|m| RevisionStat::from_metadata(&m))
                .map_or_else(|| "-".to_string(), |s| format!("{}:{}", s.dev, s.ino));
            earlier.push(format!(
                "{}\0{}\0{ident}",
                file.path.to_string_lossy(),
                file.length
            ));
        }
        format!("-{}", sha256_base64url_10(earlier.join("\n").as_bytes()))
    } else {
        String::new()
    };

    let generation = revisions.transcript_generation(path, stat, true);
    let id = format!(
        "{}-{}{chain}{generation}",
        to_base36(stat.dev),
        to_base36(stat.ino)
    );

    Ok(TranscriptStream {
        id,
        files,
        length: stream_len,
        floor: 0,
        hidden: Vec::new(),
        prompt_starts,
    })
}

/// Reads `[from, to)` from `stream` into a freshly allocated `Vec<u8>`, applying
/// `hide_off_branch` masking to any hidden fork ranges.
///
/// Matches `readStream` in `ovis/server/conversation.ts:551-567`.
pub fn read_stream(
    stream: &TranscriptStream,
    from: usize,
    to: usize,
) -> Result<Vec<u8>, ConvPaginationError> {
    if from >= to {
        return Ok(Vec::new());
    }
    let mut out = Vec::with_capacity(to.saturating_sub(from));
    read_stream_into(stream, from, to, &mut out)?;
    Ok(out)
}

/// Reads `[from, to)` from `stream` into `into` (cleared first), applying
/// `hide_off_branch` masking to any hidden fork ranges.
///
/// Matches `readStreamInto` in `ovis/server/conversation.ts:531-549`.
pub fn read_stream_into(
    stream: &TranscriptStream,
    from: usize,
    to: usize,
    into: &mut Vec<u8>,
) -> Result<(), ConvPaginationError> {
    into.clear();
    if from >= to {
        return Ok(());
    }
    for file in &stream.files {
        let seg_end = file.start.saturating_add(file.length);
        let low = from.max(file.start);
        let high = to.min(seg_end);
        if low >= high {
            continue;
        }
        let want = high - low;
        let file_pos = file.offset.saturating_add(low - file.start) as u64;
        let mut handle = open_stream_file(&file.path)?;
        handle
            .seek(SeekFrom::Start(file_pos))
            .map_err(|source| ConvPaginationError::Io {
                path: file.path.clone(),
                source,
            })?;
        let start_len = into.len();
        into.resize(start_len + want, 0);
        let mut got = 0usize;
        while got < want {
            let n = handle
                .read(&mut into[start_len + got..start_len + want])
                .map_err(|source| ConvPaginationError::Io {
                    path: file.path.clone(),
                    source,
                })?;
            if n == 0 {
                break;
            }
            got += n;
        }
        into.truncate(start_len + got);
    }
    if !stream.hidden.is_empty() {
        hide_off_branch(into, from, &stream.hidden);
    }
    Ok(())
}

/// Reads up to 64 raw bytes immediately preceding `offset` in `stream`.
///
/// Mirrors `bytesBefore` in `ovis/server/conversation.ts:975`.
pub fn bytes_before(
    stream: &TranscriptStream,
    offset: usize,
) -> Result<Vec<u8>, ConvPaginationError> {
    let from = offset.saturating_sub(64);
    read_stream(stream, from, offset)
}

/// Returns the OMP blob store directory for `stream` when `source == StreamSource::OmpTranscript`.
///
/// Mirrors `turnBlobs` in `ovis/server/conversation.ts:1176`.
#[must_use]
pub fn turn_blobs(stream: &TranscriptStream, source: StreamSource) -> Option<PathBuf> {
    if source != StreamSource::OmpTranscript {
        return None;
    }
    stream
        .live_path()
        .and_then(|p| p.to_str())
        .and_then(omp_blob_store)
        .map(PathBuf::from)
}

/// Scans an Agy JSONL ledger file and reduces it against an optional catalog of active
/// step indices (and optional stopped step index) into an [`AgyProjection`].
///
/// Mirrors `agyScan` + `agyReduce` in `ovis/server/agy.ts:175-296`.
pub fn build_agy_projection(
    path: &Path,
    catalog_indices: Option<&HashSet<u64>>,
    stopped: Option<u64>,
) -> Result<AgyProjection, ConvPaginationError> {
    let bytes =
        fs::read(path).map_err(|_| ConvPaginationError::unavailable("transcript_missing"))?;
    let mut steps: Vec<AgyStep> = Vec::new();
    let mut pos = 0usize;
    let mut rewind_gen: u64 = 0;

    while pos < bytes.len() {
        let Some(rel_nl) = bytes[pos..].iter().position(|&b| b == b'\n') else {
            if bytes.len() - pos > AGY_MAX_LINE {
                return Err(ConvPaginationError::unavailable("transcript_missing"));
            }
            break;
        };
        if rel_nl > AGY_MAX_LINE {
            return Err(ConvPaginationError::unavailable("transcript_missing"));
        }
        let line_start = pos;
        let line_end = pos + rel_nl + 1;
        let line_str = std::str::from_utf8(&bytes[line_start..pos + rel_nl])
            .map_err(|_| ConvPaginationError::unavailable("transcript_missing"))?;
        let value: Value = serde_json::from_str(line_str)
            .map_err(|_| ConvPaginationError::unavailable("transcript_missing"))?;
        let obj = value
            .as_object()
            .ok_or_else(|| ConvPaginationError::unavailable("transcript_missing"))?;
        let step_index = obj
            .get("step_index")
            .and_then(Value::as_u64)
            .ok_or_else(|| ConvPaginationError::unavailable("transcript_missing"))?;
        let step_type = obj
            .get("type")
            .and_then(Value::as_str)
            .ok_or_else(|| ConvPaginationError::unavailable("transcript_missing"))?
            .to_string();
        let status = obj
            .get("status")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();

        if steps.last().is_some_and(|last| step_index <= last.index) {
            let tail_idx = steps.len() - 1;
            let mut rewound_visible = false;
            while steps.last().is_some_and(|last| last.index >= step_index) {
                let popped_pos = steps.len() - 1;
                if let Some(popped) = steps.pop()
                    && (popped_pos < tail_idx || popped.status == "DONE")
                {
                    rewound_visible = true;
                }
            }
            if rewound_visible {
                rewind_gen += 1;
            }
        }

        let compact = step_type == "USER_INPUT"
            && obj
                .get("content")
                .and_then(Value::as_str)
                .is_some_and(|c| js_trim(agy_user_text(c)) == "/compact");

        let activity = if status == "ERROR" {
            obj.get("error")
                .and_then(Value::as_str)
                .filter(|e| e.contains(": user denied permission "))
                .map(|_| AgyActivity::Idle)
        } else if status != "DONE" {
            None
        } else if step_type == "CHECKPOINT" {
            if steps.last().is_some_and(|s| s.compact) {
                Some(AgyActivity::Idle)
            } else {
                None
            }
        } else if step_type == "USER_INPUT" {
            Some(AgyActivity::Working)
        } else if step_type == "PLANNER_RESPONSE" {
            let has_tools = obj
                .get("tool_calls")
                .and_then(Value::as_array)
                .is_some_and(|arr| !arr.is_empty());
            let has_text = obj
                .get("content")
                .and_then(Value::as_str)
                .is_some_and(|s| !js_trim(s).is_empty());
            if has_tools || !has_text {
                Some(AgyActivity::Working)
            } else {
                Some(AgyActivity::Idle)
            }
        } else {
            None
        };

        let model = obj
            .get("model")
            .and_then(Value::as_str)
            .map(js_trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string);
        let reasoning_effort = obj
            .get("reasoning_effort")
            .and_then(Value::as_str)
            .map(js_trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string);

        steps.push(AgyStep {
            index: step_index,
            start: line_start,
            end: line_end,
            step_type,
            status,
            activity,
            model,
            reasoning_effort,
            compact,
        });
        if steps.len() > AGY_MAX_ENTRIES {
            return Err(ConvPaginationError::unavailable("transcript_missing"));
        }
        pos = line_end;
    }

    let retained: Vec<&AgyStep> = match catalog_indices {
        Some(cat) => steps.iter().filter(|s| cat.contains(&s.index)).collect(),
        None => steps.iter().collect(),
    };
    let visible: &[&AgyStep] = if retained.last().is_some_and(|s| s.status != "DONE") {
        &retained[..retained.len() - 1]
    } else {
        &retained[..]
    };

    let mut segments: Vec<AgySegment> = Vec::new();
    let mut prompt_starts: Vec<usize> = Vec::new();
    let mut indices: Vec<u64> = Vec::new();
    let mut logical_len = 0usize;
    let mut activity = AgyActivity::Idle;
    let mut model: Option<String> = None;
    let mut reasoning_effort: Option<String> = None;

    for step in visible {
        if let Some(act) = step.activity {
            activity = act;
        }
        if let Some(m) = &step.model {
            model = Some(m.clone());
            if step.reasoning_effort.is_some() {
                reasoning_effort = step.reasoning_effort.clone();
            }
        } else if step.reasoning_effort.is_some() {
            reasoning_effort = step.reasoning_effort.clone();
        }
        indices.push(step.index);
        if step.step_type == "USER_INPUT" && step.status == "DONE" {
            prompt_starts.push(logical_len);
        }
        if let Some(prev) = segments.last_mut()
            && prev.end == step.start
        {
            prev.end = step.end;
        } else {
            segments.push(AgySegment {
                start: step.start,
                end: step.end,
            });
        }
        logical_len = logical_len.saturating_add(step.end - step.start);
    }

    if let Some(last) = retained.last()
        && visible.last().is_none_or(|v| v.start != last.start)
        && let Some(act) = last.activity
    {
        activity = act;
    }
    if let Some(stop_idx) = stopped
        && !retained.iter().any(|s| s.index == stop_idx)
    {
        activity = AgyActivity::Idle;
    }

    let head = if let Some(first) = visible.first() {
        let mut raw = &bytes[first.start..first.end];
        while let Some((&last, rest)) = raw.split_last() {
            if last == b'\n' || last == b'\r' {
                raw = rest;
            } else {
                break;
            }
        }
        let encoded = URL_SAFE_NO_PAD.encode(Sha256::digest(raw));
        encoded.chars().take(12).collect::<String>()
    } else {
        "empty".to_string()
    };
    let revision = if rewind_gen > 0 {
        format!("v1-{head}-r{rewind_gen}")
    } else {
        format!("v1-{head}")
    };

    Ok(AgyProjection {
        segments,
        prompt_starts,
        revision,
        indices,
        activity,
        model,
        reasoning_effort,
    })
}

struct AgyStep {
    index: u64,
    start: usize,
    end: usize,
    step_type: String,
    status: String,
    activity: Option<AgyActivity>,
    model: Option<String>,
    reasoning_effort: Option<String>,
    compact: bool,
}

fn open_stream_file(path: &Path) -> Result<File, ConvPaginationError> {
    match open_bound(path) {
        Ok(file) => Ok(file),
        Err(ovis_conversation_and_ledgers::conversation_shared::OpenBoundError::Pending(_)) => {
            Err(ConvPaginationError::ConversationReadPending)
        }
        Err(ovis_conversation_and_ledgers::conversation_shared::OpenBoundError::Io(source)) => {
            Err(ConvPaginationError::Io {
                path: path.to_path_buf(),
                source,
            })
        }
    }
}

fn sha256_base64url_10(data: &[u8]) -> String {
    let digest = Sha256::digest(data);
    let encoded = URL_SAFE_NO_PAD.encode(digest);
    encoded.chars().take(10).collect()
}
