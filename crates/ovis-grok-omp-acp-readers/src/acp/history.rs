//! ACP keeper archive indexer, pager, and asset reader (`server/acp/history.ts`).

use crate::acp::messages::{Entry, ParsedLine, parse_line};
use crate::acp::updates::{Picture, ProjectionOptions, UpdateEvent, digest_of, project_updates};
use crate::error::ReaderError;
use crate::json_order::{JsonObject, JsonValue};
use crate::protocol::{
    ConversationMetadata, ConversationPage, ConversationPart, ConversationTurn, PlanStep,
    RecognizedConversation, answer_version_with_salt, decode_base64_lenient,
    default_process_version, format_iso_ms, image_type, sha256_hex, slice_utf16_prefix,
};
use indexmap::IndexMap;
use regex::Regex;
use std::fs;
use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::sync::OnceLock;

#[cfg(unix)]
use std::os::unix::fs::MetadataExt;

const MAX_BYTES: usize = 64 * 1024 * 1024;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Span {
    start: u64,
    end: u64,
}

#[derive(Debug, Clone)]
struct Prompt {
    start: u64,
    end: u64,
    tail: u64,
    prior: Vec<Span>,
    replay: bool,
    session: String,
    final_turn: bool,
}

impl Prompt {
    fn byte_count(&self) -> u64 {
        let prior_sum: u64 = self
            .prior
            .iter()
            .map(|s| s.end.saturating_sub(s.start))
            .sum();
        prior_sum.saturating_add(self.end.saturating_sub(self.tail))
    }
}

#[derive(Debug, Clone)]
struct HistoryState {
    generation: i64,
    prompts: Vec<Prompt>,
    pending: IndexMap<String, usize>,
    finished: i64,
    plan: Option<Vec<PlanStep>>,
    user: bool,
    session: Option<String>,
}

impl HistoryState {
    fn empty(generation: i64, session: Option<String>) -> Self {
        Self {
            generation,
            prompts: Vec::new(),
            pending: IndexMap::new(),
            finished: 0,
            plan: None,
            user: false,
            session,
        }
    }
}

/// Resolved ACP asset: either a raster image or a full tool output string.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AcpAsset {
    Image { media_type: String, bytes: Vec<u8> },
    ToolOutput(String),
}

fn plan_steps(entries: &[JsonValue]) -> Vec<PlanStep> {
    let mut out = Vec::new();
    for (i, value) in entries.iter().enumerate() {
        let Some(item) = value.as_object() else {
            continue;
        };
        let Some(content) = item.get("content").and_then(JsonValue::as_str) else {
            continue;
        };
        let Some(status @ ("completed" | "pending" | "in_progress")) =
            item.get("status").and_then(JsonValue::as_str)
        else {
            continue;
        };
        out.push(PlanStep {
            id: (i + 1).to_string(),
            label: content.to_string(),
            status: status.to_string(),
            active: None,
            blocked_by: Vec::new(),
            owner: None,
            started_at: None,
            ended_at: None,
        });
    }
    out
}

/// Indexes an ACP keeper `archive.jsonl` stream and serves paged turns and assets (`AcpHistory`).
#[derive(Debug)]
pub struct AcpHistory {
    pub path: PathBuf,
    active: HistoryState,
    loading: Option<HistoryState>,
    incomplete: bool,
    resume_span: bool,
    position: u64,
    file_id: Option<(u64, u64)>,
    process_salt: String,
}

struct AssetCapture {
    r#ref: String,
    image: Option<Picture>,
    output: Option<String>,
}

impl AcpHistory {
    /// Creates a new `AcpHistory` bound to `<root>/archive.jsonl`.
    #[must_use]
    pub fn new(root: impl AsRef<Path>) -> Self {
        Self::with_salt(root, default_process_version().to_string())
    }

    /// Creates a new `AcpHistory` with an explicit version salt (useful for deterministic testing).
    #[must_use]
    pub fn with_salt(root: impl AsRef<Path>, process_salt: String) -> Self {
        Self {
            path: root.as_ref().join("archive.jsonl"),
            active: HistoryState::empty(0, None),
            loading: None,
            incomplete: false,
            resume_span: false,
            position: 0,
            file_id: None,
            process_salt,
        }
    }

    /// Returns the history signature `"<generation>:<last_end>:<finished>"`.
    #[must_use]
    pub fn signature(&self) -> String {
        let last_end = self.active.prompts.last().map_or(0, |p| p.end);
        format!(
            "{}:{last_end}:{}",
            self.active.generation, self.active.finished
        )
    }

    /// Returns the active session's current plan steps, if any.
    #[must_use]
    pub fn plan(&self) -> Option<&[PlanStep]> {
        self.active.plan.as_deref()
    }

    /// Returns the current session ID (from `loading` if replaying, else `active`).
    #[must_use]
    pub fn session(&self) -> Option<&str> {
        self.loading
            .as_ref()
            .unwrap_or(&self.active)
            .session
            .as_deref()
    }

    /// Observes one archive entry of `length` bytes (`AcpHistory.observe`).
    pub fn observe(&mut self, entry: &Entry, length: u64) {
        let start = self.position;
        if start == 0 {
            #[cfg(unix)]
            if let Ok(meta) = fs::symlink_metadata(&self.path)
                && meta.is_file()
            {
                self.file_id = Some((meta.dev(), meta.ino()));
            }
        }
        self.position = self.position.saturating_add(length);

        let Entry { row, message } = entry;
        let Some(message) = message else {
            if self.loading.is_some() {
                self.incomplete = true;
            }
            return;
        };
        if row.dir == "keeper" && message.method_str() == Some("_keeper/oversize") {
            if self.loading.is_some() {
                self.incomplete = true;
            }
            return;
        }

        let params = message.params();
        if row.dir == "keeper"
            && message.method_str() == Some("_keeper/mode")
            && params
                .and_then(|p| p.get("mode"))
                .and_then(JsonValue::as_str)
                == Some("acp")
        {
            let phase = params
                .and_then(|p| p.get("phase"))
                .and_then(JsonValue::as_str);
            if phase == Some("start") {
                let sess = params
                    .and_then(|p| p.get("sessionId"))
                    .and_then(JsonValue::as_str)
                    .map(ToString::to_string)
                    .or_else(|| self.active.session.clone());
                self.loading = Some(HistoryState::empty(row.seq, sess));
                self.incomplete = false;
            }
            if matches!(phase, Some("ready" | "failed"))
                && let Some(loaded) = self.loading.take()
            {
                self.resume_span = phase == Some("failed") || self.incomplete;
                if !self.resume_span {
                    self.active = loaded;
                }
            }
            return;
        }

        let is_loading = self.loading.is_some();
        let state = self.loading.as_mut().unwrap_or(&mut self.active);

        if row.dir == "from-agent"
            && message.has_no_method()
            && let Some(id) = message.id_str()
        {
            let answered_idx = state.pending.swap_remove(id);
            let is_end_turn = message
                .result()
                .and_then(|r| r.get("stopReason"))
                .and_then(JsonValue::as_str)
                == Some("end_turn");
            if let Some(idx) = answered_idx
                && is_end_turn
                && !message.has_error()
                && let Some(p) = state.prompts.get_mut(idx)
            {
                p.final_turn = true;
                state.finished = row.seq;
            }
            return;
        }

        if row.dir == "keeper"
            && matches!(
                message.method_str(),
                Some("_keeper/agent_exit" | "_keeper/ready")
            )
        {
            state.pending.clear();
        }

        let is_session_switch = (row.dir == "keeper"
            && message.method_str() == Some("_keeper/session"))
            || (row.dir == "to-agent"
                && message.method_str() == Some("session/load")
                && message.id_str().is_some_and(|id| id.starts_with("keeper-")));
        if is_session_switch {
            let session = params
                .and_then(|p| p.get("sessionId"))
                .and_then(JsonValue::as_str)
                .map(ToString::to_string);
            if session != state.session {
                let next = HistoryState::empty(row.seq, session);
                if is_loading {
                    self.loading = Some(next);
                } else {
                    self.active = next;
                }
            }
            return;
        }

        let Some(active_session) = state.session.as_deref() else {
            return;
        };
        if params
            .and_then(|p| p.get("sessionId"))
            .and_then(JsonValue::as_str)
            != Some(active_session)
        {
            return;
        }

        let update = if row.dir == "from-agent" && message.method_str() == Some("session/update") {
            params
                .and_then(|p| p.get("update"))
                .and_then(JsonValue::as_object)
        } else {
            None
        };
        let session_update = update
            .and_then(|u| u.get("sessionUpdate"))
            .and_then(JsonValue::as_str);

        if session_update == Some("plan")
            && let Some(entries) = update
                .and_then(|u| u.get("entries"))
                .and_then(JsonValue::as_array)
        {
            state.plan = Some(plan_steps(entries));
        }

        let is_prompt = row.dir == "to-agent" && message.method_str() == Some("session/prompt");
        let is_user = session_update == Some("user_message_chunk");
        let is_tracked_update = matches!(
            session_update,
            Some(
                "agent_message_chunk"
                    | "agent_thought_chunk"
                    | "tool_call"
                    | "tool_call_update"
                    | "plan"
                    | "user_message_chunk"
            )
        );
        if !is_prompt && !is_tracked_update {
            return;
        }
        if is_user && !is_loading {
            return;
        }
        if is_prompt || (is_user && !state.user) || state.prompts.is_empty() {
            state.prompts.push(Prompt {
                start,
                end: self.position,
                tail: start,
                prior: Vec::new(),
                replay: is_loading,
                session: active_session.to_string(),
                final_turn: false,
            });
        }
        if let Some(last_idx) = state.prompts.len().checked_sub(1) {
            if is_prompt && let Some(id) = message.id_str() {
                state.pending.insert(id.to_string(), last_idx);
            }
            let last = &mut state.prompts[last_idx];
            if !is_loading && self.resume_span && last.start != start {
                last.prior.push(Span {
                    start: last.tail,
                    end: last.end,
                });
                last.tail = start;
            }
            if !is_loading {
                self.resume_span = false;
            }
            last.end = self.position;
        }
        state.user = is_user;
    }

    /// Convenience helper: parses a raw line (including trailing `\n` in byte count) and feeds `observe`.
    /// Returns `true` if the line was a malformed archive row (had `row` with `message: None` or failed parse).
    pub fn observe_raw_line(&mut self, line_with_newline: &str) -> bool {
        let len = line_with_newline.len() as u64;
        let trimmed = line_with_newline
            .strip_suffix('\n')
            .unwrap_or(line_with_newline);
        match parse_line(trimmed) {
            Some(ParsedLine::Entry(entry)) => {
                let malformed = entry.message.is_none();
                self.observe(&entry, len);
                malformed
            }
            Some(ParsedLine::Client { .. }) => {
                self.position = self.position.saturating_add(len);
                false
            }
            None => {
                self.position = self.position.saturating_add(len);
                if self.loading.is_some() {
                    self.incomplete = true;
                }
                true
            }
        }
    }

    fn read_prompt(
        &self,
        prompt: &Prompt,
        mut asset: Option<&mut AssetCapture>,
    ) -> Result<Vec<ConversationTurn>, ReaderError> {
        let size_u64 = prompt.byte_count();
        let size = usize::try_from(size_u64).map_err(|_| {
            ReaderError::ConversationUnavailable("transcript_unreadable".to_string())
        })?;
        if size > MAX_BYTES {
            return Err(ReaderError::ConversationUnavailable(
                "transcript_unreadable".to_string(),
            ));
        }

        let mut spans = prompt.prior.clone();
        spans.push(Span {
            start: prompt.tail,
            end: prompt.end,
        });

        let mut file = open_regular_bound(&self.path, self.file_id)?;
        let mut bytes = vec![0u8; size];
        let mut at = 0usize;
        for span in spans {
            let mut pos = span.start;
            while pos < span.end {
                let want = usize::try_from(span.end - pos).unwrap_or(0);
                file.seek(SeekFrom::Start(pos))
                    .map_err(|e| ReaderError::io(self.path.display().to_string(), e))?;
                let read = file
                    .read(&mut bytes[at..at + want])
                    .map_err(|e| ReaderError::io(self.path.display().to_string(), e))?;
                if read == 0 {
                    return Err(ReaderError::ConversationReadPending);
                }
                at += read;
                pos += read as u64;
            }
        }

        let text = String::from_utf8_lossy(&bytes);
        let mut events: Vec<Option<UpdateEvent>> = Vec::new();
        for line in text.split('\n') {
            let Some(ParsedLine::Entry(Entry { row, message })) = parse_line(line) else {
                continue;
            };
            let Some(message) = message else {
                continue;
            };
            let params = message.params();
            if params
                .and_then(|p| p.get("sessionId"))
                .and_then(JsonValue::as_str)
                != Some(prompt.session.as_str())
            {
                continue;
            }
            let ts = row.ts.and_then(format_iso_ms);
            if row.dir == "to-agent"
                && message.method_str() == Some("session/prompt")
                && let Some(prompt_arr) = params
                    .and_then(|p| p.get("prompt"))
                    .and_then(JsonValue::as_array)
            {
                for content in prompt_arr {
                    let mut u = JsonObject::new();
                    u.insert(
                        "sessionUpdate".to_string(),
                        JsonValue::String("user_message_chunk".to_string()),
                    );
                    u.insert("content".to_string(), content.clone());
                    events.push(Some(UpdateEvent {
                        ts: ts.clone(),
                        update: u,
                    }));
                }
            } else if row.dir == "from-agent"
                && message.method_str() == Some("session/update")
                && let Some(update) = params
                    .and_then(|p| p.get("update"))
                    .and_then(JsonValue::as_object)
            {
                let su = update.get("sessionUpdate").and_then(JsonValue::as_str);
                if (prompt.replay || su != Some("user_message_chunk"))
                    && su != Some("rewind_marker")
                {
                    events.push(Some(UpdateEvent {
                        ts,
                        update: update.clone(),
                    }));
                }
            }
        }

        let start = prompt.start;
        let mut captured_image: Option<Picture> = None;
        let mut captured_output: Option<String> = None;
        let target_ref = asset.as_ref().map(|a| a.r#ref.clone());

        let mut image_ref_fn = |picture: &Picture| -> String {
            let r#ref = format!("acp-image:{start}:{}", digest_of(&picture.data));
            if target_ref.as_deref() == Some(r#ref.as_str()) {
                captured_image = Some(picture.clone());
            }
            r#ref
        };
        let mut output_ref_fn = |id: &str, output: &str| -> String {
            let payload = serde_json::to_string(&(id, output)).unwrap_or_default();
            let r#ref = format!("acp-tool:{start}:{}", sha256_hex(payload.as_bytes()));
            if target_ref.as_deref() == Some(r#ref.as_str()) {
                let utf16_len: usize = output.chars().map(char::len_utf16).sum();
                let trimmed = if utf16_len > 2_000_000 {
                    format!("{}\n… trimmed", slice_utf16_prefix(output, 2_000_000))
                } else {
                    output.to_string()
                };
                captured_output = Some(trimmed);
            }
            r#ref
        };

        let mut proj_opts = ProjectionOptions {
            keeper: true,
            whole_call: None,
            image_ref: &mut image_ref_fn,
            output_ref: &mut output_ref_fn,
        };
        let mut turns = project_updates(events, &mut proj_opts)?;

        if let Some(a) = asset.as_mut() {
            a.image = captured_image;
            a.output = captured_output;
        }

        if prompt.final_turn
            && let Some(last) = turns.last_mut()
            && last.role == "assistant"
        {
            for part in last.parts.iter_mut().rev() {
                if let ConversationPart::Text { phase, .. } = part {
                    *phase = Some("final_answer".to_string());
                    break;
                }
            }
        }

        Ok(turns)
    }

    /// Reads one page of turns from the active ACP history (`AcpHistory.page`).
    ///
    /// # Errors
    /// Returns [`ReaderError::HistoryChanged`] if a cursor is stale or invalid,
    /// [`ReaderError::ConversationUnavailable`] if the archive exceeds `MAX_BYTES` or changed identity,
    /// or [`ReaderError::ConversationReadPending`] on a short read.
    pub fn page(&self, page: &ConversationPage) -> Result<RecognizedConversation, ReaderError> {
        let state = &self.active;
        let path_str = self.path.to_string_lossy();
        let history_id =
            answer_version_with_salt(&self.process_salt, &path_str, &state.generation.to_string());
        let make_cursor = |index: usize| format!("{history_id}:{index}");
        let parse_offset = |asked: Option<&str>, fallback: usize| -> Result<usize, ReaderError> {
            let Some(asked) = asked else {
                return Ok(fallback);
            };
            let idx_str = asked.split(':').nth(1).ok_or(ReaderError::HistoryChanged)?;
            let index: usize = idx_str.parse().map_err(|_| ReaderError::HistoryChanged)?;
            if index > state.prompts.len() || asked != make_cursor(index) {
                return Err(ReaderError::HistoryChanged);
            }
            Ok(index)
        };

        let end = parse_offset(page.before.as_deref(), state.prompts.len())?;
        let floor_cursor = if page.before.is_none() {
            page.from.as_deref()
        } else {
            page.since.as_deref()
        };
        let floor = parse_offset(floor_cursor, 0)?;
        if floor > end {
            return Err(ReaderError::HistoryChanged);
        }

        let count = page.prompts.unwrap_or(50).clamp(1, 50);
        let mut start = end;
        let mut bytes: u64 = 0;
        while start > floor && end - start < count {
            let Some(prompt) = state.prompts.get(start - 1) else {
                break;
            };
            let p_bytes = prompt.byte_count();
            if bytes > 0 && bytes.saturating_add(p_bytes) > MAX_BYTES as u64 {
                break;
            }
            bytes = bytes.saturating_add(p_bytes);
            start -= 1;
        }

        let selection = &state.prompts[start..end];
        let mut turns = Vec::new();
        for prompt in selection {
            turns.extend(self.read_prompt(prompt, None)?);
        }

        let last_end = selection.last().map_or(0, |p| p.end);
        let finals: String = selection
            .iter()
            .map(|p| if p.final_turn { '1' } else { '0' })
            .collect();
        let version = answer_version_with_salt(
            &self.process_salt,
            &history_id,
            &format!("{start}:{end}:{last_end}:{finals}"),
        );

        Ok(RecognizedConversation {
            activity: None,
            source: "acp".to_string(),
            turns,
            cursor: if start > 0 {
                Some(make_cursor(start))
            } else {
                None
            },
            history_id,
            metadata: ConversationMetadata::default(),
            version,
        })
    }

    /// Reads an image or tool output asset referenced by `ref` (`AcpHistory.asset`).
    ///
    /// # Errors
    /// Returns a [`ReaderError`] if the underlying archive cannot be read.
    pub fn asset(&self, r#ref: &str) -> Result<Option<AcpAsset>, ReaderError> {
        static RE: OnceLock<Option<Regex>> = OnceLock::new();
        let re = RE
            .get_or_init(|| Regex::new(r"^acp-(image|tool):(\d+):[0-9a-f]{64}$").ok())
            .as_ref();
        let Some(caps) = re.and_then(|r| r.captures(r#ref)) else {
            return Ok(None);
        };
        let Ok(target_start) = caps[2].parse::<u64>() else {
            return Ok(None);
        };
        let state = &self.active;
        let Some(prompt) = state.prompts.iter().find(|p| p.start == target_start) else {
            return Ok(None);
        };
        let mut capture = AssetCapture {
            r#ref: r#ref.to_string(),
            image: None,
            output: None,
        };
        let turns = self.read_prompt(prompt, Some(&mut capture))?;

        let has_image_ref = turns.iter().flat_map(|t| &t.parts).any(|p| match p {
            ConversationPart::Image { r#ref: r, .. } => r == r#ref,
            ConversationPart::Tool {
                images: Some(imgs), ..
            } => imgs.iter().any(|i| i.r#ref == r#ref),
            _ => false,
        });
        if let Some(img) = capture.image
            && has_image_ref
        {
            let bytes = decode_base64_lenient(&img.data);
            if image_type(&bytes) == Some(img.media_type.as_str()) {
                return Ok(Some(AcpAsset::Image {
                    media_type: img.media_type,
                    bytes,
                }));
            }
        }

        let has_output_ref = turns.iter().flat_map(|t| &t.parts).any(|p| match p {
            ConversationPart::Tool {
                output_ref: Some(r),
                ..
            } => r == r#ref,
            _ => false,
        });
        if let Some(output) = capture.output
            && has_output_ref
        {
            return Ok(Some(AcpAsset::ToolOutput(output)));
        }

        Ok(None)
    }
}

fn open_regular_bound(
    path: &Path,
    expected_id: Option<(u64, u64)>,
) -> Result<fs::File, ReaderError> {
    let lmeta = fs::symlink_metadata(path)
        .map_err(|_| ReaderError::ConversationUnavailable("transcript_unreadable".to_string()))?;
    if !lmeta.file_type().is_file() {
        return Err(ReaderError::ConversationUnavailable(
            "transcript_unreadable".to_string(),
        ));
    }
    let file = fs::File::open(path)
        .map_err(|_| ReaderError::ConversationUnavailable("transcript_unreadable".to_string()))?;
    let meta = file
        .metadata()
        .map_err(|_| ReaderError::ConversationUnavailable("transcript_unreadable".to_string()))?;
    if !meta.is_file() {
        return Err(ReaderError::ConversationUnavailable(
            "transcript_unreadable".to_string(),
        ));
    }
    #[cfg(unix)]
    {
        if expected_id != Some((meta.dev(), meta.ino())) {
            return Err(ReaderError::ConversationUnavailable(
                "transcript_unreadable".to_string(),
            ));
        }
    }
    Ok(file)
}
