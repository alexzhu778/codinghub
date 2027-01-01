//! Grok native event adapter, rewind projection, tool output lookup, and inline image reader (`server/grok.ts`).

use crate::acp::updates::{
    Picture, ProjectionOptions, UpdateEvent, digest_of, project_updates, update_pictures,
};
use crate::error::ReaderError;
use crate::js_blank::is_js_blank;
use crate::json_order::{JsonObject, JsonValue, as_record, parse_json, to_json_string};
use crate::protocol::{
    Activity, ConversationPart, ConversationTurn, decode_base64_lenient, format_iso_ms, image_type,
    sha256_base64url,
};
use indexmap::{IndexMap, IndexSet};
use regex::Regex;
use std::fs;
use std::io::{Read, Seek, SeekFrom};
use std::path::Path;
use std::sync::{Mutex, OnceLock};

#[cfg(unix)]
use std::os::unix::fs::MetadataExt;

const MAX_LINE: usize = 16 * 1024 * 1024;
const SCAN_BYTES: u64 = 32 * 1024 * 1024;
const MAX_ENTRIES: usize = 100_000;
const IMAGE_WINDOW: usize = 1024 * 1024;
const MAX_TOOL_SEGMENT_BYTES: u64 = 64 * 1024 * 1024;
const MAX_CACHED_INDEXES: usize = 16;

/// Regex pattern matching a Grok tool output ref (`grok:<43-char-base64url>`).
#[must_use]
pub fn is_grok_tool_ref(r#ref: &str) -> bool {
    static RE: OnceLock<Option<Regex>> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"^grok:[A-Za-z0-9_-]{43}$").ok())
        .as_ref()
        .is_some_and(|re| re.is_match(r#ref))
}

/// Extracts the 64-char hex digest from a `grok-image:<sha256hex>` ref, if valid.
#[must_use]
pub fn parse_grok_image_ref(r#ref: &str) -> Option<&str> {
    static RE: OnceLock<Option<Regex>> = OnceLock::new();
    let re = RE
        .get_or_init(|| Regex::new(r"^grok-image:([a-f0-9]{64})$").ok())
        .as_ref()?;
    re.captures(r#ref)
        .and_then(|caps| caps.get(1))
        .map(|m| m.as_str())
}

/// One validated Grok JSON-RPC `session/update` (or `_x.ai/session/update`) envelope.
#[derive(Debug, Clone, PartialEq)]
pub struct GrokEvent {
    pub update: JsonObject,
    pub session: String,
    pub ts: Option<String>,
}

/// Validates a single JSONL line from a Grok native transcript (`grokEvent`).
///
/// # Errors
/// Returns [`ReaderError::GrokUnavailable`] if the line is invalid JSON, lacks a valid
/// `sessionId` (or mismatches `expected_session`), or lacks a string `update.sessionUpdate`.
pub fn grok_event(
    line: &str,
    expected_session: Option<&str>,
) -> Result<Option<GrokEvent>, ReaderError> {
    if is_js_blank(line) {
        return Ok(None);
    }
    let parsed = parse_json(line).map_err(|_| ReaderError::GrokUnavailable)?;
    let value = as_record(Some(&parsed));
    let method = value.get("method").and_then(JsonValue::as_str);
    if method != Some("session/update") && method != Some("_x.ai/session/update") {
        return Ok(None);
    }
    let params = as_record(value.get("params"));
    let Some(session_id) = params.get("sessionId").and_then(JsonValue::as_str) else {
        return Err(ReaderError::GrokUnavailable);
    };
    if let Some(expected) = expected_session
        && session_id != expected
    {
        return Err(ReaderError::GrokUnavailable);
    }
    let update = as_record(params.get("update"));
    if update
        .get("sessionUpdate")
        .and_then(JsonValue::as_str)
        .is_none()
    {
        return Err(ReaderError::GrokUnavailable);
    }
    let ms = as_record(params.get("_meta"))
        .get("agentTimestampMs")
        .and_then(JsonValue::as_f64);
    let time = ms.or_else(|| {
        value
            .get("timestamp")
            .and_then(JsonValue::as_f64)
            .map(|t| t * 1000.0)
    });
    let ts = time.and_then(format_iso_ms);
    Ok(Some(GrokEvent {
        update,
        session: session_id.to_string(),
        ts,
    }))
}

/// File stat metadata passed to [`grok_projection`], mirroring Node's `statSync`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FileStat {
    pub dev: u64,
    pub ino: u64,
    pub size: u64,
    pub mtime_ms: i64,
    pub ctime_ms: i64,
}

impl FileStat {
    /// Reads `FileStat` from `path` via `fs::metadata`.
    ///
    /// # Errors
    /// Returns [`ReaderError::Io`] if the path cannot be stat'd.
    pub fn from_path(path: &Path) -> Result<Self, ReaderError> {
        let meta =
            fs::metadata(path).map_err(|e| ReaderError::io(path.display().to_string(), e))?;
        #[cfg(unix)]
        {
            let mtime_ms = meta
                .mtime()
                .saturating_mul(1_000)
                .saturating_add(meta.mtime_nsec() / 1_000_000);
            let ctime_ms = meta
                .ctime()
                .saturating_mul(1_000)
                .saturating_add(meta.ctime_nsec() / 1_000_000);
            Ok(Self {
                dev: meta.dev(),
                ino: meta.ino(),
                size: meta.len(),
                mtime_ms,
                ctime_ms,
            })
        }
        #[cfg(not(unix))]
        {
            Ok(Self {
                dev: 0,
                ino: 0,
                size: meta.len(),
                mtime_ms: 0,
                ctime_ms: 0,
            })
        }
    }
}

/// One contiguous active byte range in a Grok transcript after rewinds.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct ByteSegment {
    pub start: u64,
    pub end: u64,
}

/// Active projection of a Grok transcript (`GrokProjection`).
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct GrokProjection {
    pub activity: Activity,
    pub segments: Vec<ByteSegment>,
    pub prompt_starts: Vec<u64>,
    pub revision: String,
}

/// Resolved inline image from a Grok transcript.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GrokImageData {
    pub media_type: String,
    pub bytes: Vec<u8>,
}

#[derive(Debug, Clone)]
struct Prompt {
    index: i64,
    start: u64,
    end: u64,
    answered: bool,
    calls: IndexSet<String>,
    activity: Activity,
}

#[derive(Debug, Clone)]
struct Call {
    owner_prompt_index: i64,
    revision: u64,
    digest: String,
}

#[derive(Debug, Clone)]
struct Index {
    identity: String,
    changed: String,
    size: u64,
    scanned: u64,
    revision: u64,
    prompts: Vec<Prompt>,
    calls: IndexMap<String, Call>,
    failed: bool,
}

impl Index {
    fn new(identity: String, changed: String, size: u64) -> Self {
        Self {
            identity,
            changed,
            size,
            scanned: 0,
            revision: 0,
            prompts: Vec::new(),
            calls: IndexMap::new(),
            failed: false,
        }
    }
}

fn global_indexes() -> &'static Mutex<IndexMap<String, Index>> {
    static INDEXES: OnceLock<Mutex<IndexMap<String, Index>>> = OnceLock::new();
    INDEXES.get_or_init(|| Mutex::new(IndexMap::new()))
}

/// Clears cached Grok projection state for `path` (or all paths if `None`) (`forgetGrokState`).
pub fn forget_grok_state(path: Option<&str>) {
    if let Ok(mut map) = global_indexes().lock() {
        match path {
            None => map.clear(),
            Some(p) => {
                map.shift_remove(p);
            }
        }
    }
}

fn as_safe_nonneg_int(val: Option<&JsonValue>) -> Option<i64> {
    let v = val?;
    if let Some(i) = v.as_i64() {
        if (0..=9_007_199_254_740_991).contains(&i) {
            return Some(i);
        }
        return None;
    }
    if let Some(u) = v.as_u64() {
        if u <= 9_007_199_254_740_991 {
            return i64::try_from(u).ok();
        }
        return None;
    }
    if let Some(f) = v.as_f64()
        && f.is_finite()
        && (0.0..=9_007_199_254_740_991.0).contains(&f)
        && f.fract() == 0.0
    {
        #[allow(clippy::cast_possible_truncation)]
        return Some(f as i64);
    }
    None
}

fn format_radix36(mut n: u64) -> String {
    const DIGITS: &[u8; 36] = b"0123456789abcdefghijklmnopqrstuvwxyz";
    if n == 0 {
        return "0".to_string();
    }
    let mut buf = Vec::new();
    while n > 0 {
        buf.push(DIGITS[(n % 36) as usize]);
        n /= 36;
    }
    buf.reverse();
    String::from_utf8(buf).unwrap_or_else(|_| "0".to_string())
}

fn apply(
    index: &mut Index,
    event: Option<&GrokEvent>,
    start: u64,
    end: u64,
) -> Result<(), ReaderError> {
    let u = event.map(|e| &e.update);
    let session_update = u
        .and_then(|obj| obj.get("sessionUpdate"))
        .and_then(JsonValue::as_str);

    if session_update == Some("rewind_marker") {
        let target = as_safe_nonneg_int(u.and_then(|obj| obj.get("target_prompt_index")))
            .ok_or(ReaderError::GrokUnavailable)?;
        if !index.prompts.iter().any(|p| p.index == target) {
            return Err(ReaderError::GrokUnavailable);
        }
        while let Some(last) = index.prompts.last() {
            if last.index >= target {
                if let Some(removed) = index.prompts.pop() {
                    for id in removed.calls {
                        index.calls.shift_remove(&id);
                    }
                }
            } else {
                break;
            }
        }
        index.revision = end;
        return Ok(());
    }

    if session_update == Some("user_message_chunk") {
        let meta = as_record(u.and_then(|obj| obj.get("_meta")));
        let number =
            as_safe_nonneg_int(meta.get("promptIndex")).ok_or(ReaderError::GrokUnavailable)?;
        if let Some(current) = index.prompts.last() {
            if current.index == number {
                if current.answered {
                    return Err(ReaderError::GrokUnavailable);
                }
            } else {
                if number <= current.index {
                    return Err(ReaderError::GrokUnavailable);
                }
                index.prompts.push(Prompt {
                    index: number,
                    start,
                    end,
                    answered: false,
                    calls: IndexSet::new(),
                    activity: Activity::Working,
                });
            }
        } else {
            index.prompts.push(Prompt {
                index: number,
                start,
                end,
                answered: false,
                calls: IndexSet::new(),
                activity: Activity::Working,
            });
        }
    }

    if matches!(session_update, Some("tool_call" | "tool_call_update")) {
        let Some(u_obj) = u else {
            return Err(ReaderError::GrokUnavailable);
        };
        let Some(id) = u_obj.get("toolCallId").and_then(JsonValue::as_str) else {
            return Err(ReaderError::GrokUnavailable);
        };
        let id_utf16: usize = id.chars().map(char::len_utf16).sum();
        let Some(current) = index.prompts.last_mut() else {
            return Err(ReaderError::GrokUnavailable);
        };
        if id_utf16 == 0 || id_utf16 > 1024 {
            return Err(ReaderError::GrokUnavailable);
        }
        let u_json = to_json_string(&JsonValue::Object(u_obj.clone()));
        if session_update == Some("tool_call") {
            if index.calls.contains_key(id) {
                return Err(ReaderError::GrokUnavailable);
            }
            current.calls.insert(id.to_string());
            index.calls.insert(
                id.to_string(),
                Call {
                    owner_prompt_index: current.index,
                    revision: end,
                    digest: sha256_base64url(u_json.as_bytes()),
                },
            );
        } else {
            let Some(call) = index.calls.get_mut(id) else {
                return Err(ReaderError::GrokUnavailable);
            };
            if call.owner_prompt_index != current.index {
                return Err(ReaderError::GrokUnavailable);
            }
            call.revision = end;
            let combined = format!("{}{u_json}", call.digest);
            call.digest = sha256_base64url(combined.as_bytes());
        }
    }

    if let Some(current) = index.prompts.last_mut() {
        if session_update == Some("turn_completed") {
            current.activity = Activity::Idle;
        } else if session_update == Some("agent_thought_chunk") {
            current.activity = Activity::Thinking;
        } else if matches!(session_update, Some("agent_message_chunk" | "tool_call")) {
            current.activity = Activity::Working;
        }
        if current.end == start || current.start == start {
            current.end = end;
        } else if matches!(
            session_update,
            Some(
                "agent_message_chunk"
                    | "agent_thought_chunk"
                    | "tool_call"
                    | "tool_call_update"
                    | "turn_completed"
            )
        ) {
            return Err(ReaderError::GrokUnavailable);
        }
        if matches!(
            session_update,
            Some("agent_message_chunk" | "agent_thought_chunk" | "tool_call" | "turn_completed")
        ) {
            current.answered = true;
        }
    } else if matches!(
        session_update,
        Some("agent_message_chunk" | "tool_call" | "tool_call_update")
    ) {
        return Err(ReaderError::GrokUnavailable);
    }

    if index.prompts.len() + index.calls.len() > MAX_ENTRIES {
        return Err(ReaderError::GrokUnavailable);
    }
    Ok(())
}

fn open_bound_regular(path: &Path) -> Result<fs::File, ReaderError> {
    let lmeta = fs::symlink_metadata(path).map_err(|_| ReaderError::GrokUnavailable)?;
    if !lmeta.file_type().is_file() {
        return Err(ReaderError::GrokUnavailable);
    }
    let file = fs::File::open(path).map_err(|_| ReaderError::GrokUnavailable)?;
    let meta = file.metadata().map_err(|_| ReaderError::GrokUnavailable)?;
    if !meta.is_file() {
        return Err(ReaderError::GrokUnavailable);
    }
    #[cfg(unix)]
    if meta.dev() != lmeta.dev() || meta.ino() != lmeta.ino() {
        return Err(ReaderError::GrokUnavailable);
    }
    Ok(file)
}

fn session_from_path(path: &Path) -> Option<String> {
    path.parent()
        .and_then(Path::file_name)
        .and_then(|n| n.to_str())
        .map(ToString::to_string)
}

/// Scans a Grok JSONL file incrementally and returns its active rewind-resolved projection (`grokProjection`).
///
/// # Errors
/// Returns [`ReaderError::GrokUnavailable`] if the file cannot be opened safely, changed identity,
/// exceeds line/entry/scan limits, or contains invalid/unreconstructable Grok records.
pub fn grok_projection(path: &Path, stat: FileStat) -> Result<GrokProjection, ReaderError> {
    let path_str = path.to_string_lossy().to_string();
    let size = stat.size;
    let identity = format!("{}:{}", stat.dev, stat.ino);
    let changed = format!("{}:{}", stat.mtime_ms, stat.ctime_ms);

    let mut index = {
        let mut map = global_indexes()
            .lock()
            .map_err(|_| ReaderError::GrokUnavailable)?;
        let existing = map.shift_remove(&path_str);
        let mut idx = match existing {
            Some(idx)
                if idx.identity == identity
                    && size >= idx.size
                    && !(size == idx.size && changed != idx.changed) =>
            {
                idx
            }
            _ => Index::new(identity.clone(), changed.clone(), size),
        };
        idx.size = size;
        idx.changed = changed;
        if idx.failed {
            map.insert(path_str, idx);
            while map.len() > MAX_CACHED_INDEXES {
                map.shift_remove_index(0);
            }
            return Err(ReaderError::GrokUnavailable);
        }
        idx
    };

    let mut file = open_bound_regular(path)?;
    #[cfg(unix)]
    {
        let opened = file.metadata().map_err(|_| ReaderError::GrokUnavailable)?;
        if opened.dev() != stat.dev || opened.ino() != stat.ino {
            return Err(ReaderError::GrokUnavailable);
        }
    }

    let expected_session = session_from_path(path);
    let mut position = index.scanned;
    let mut carry: Vec<u8> = Vec::new();
    let deadline = size.min(position.saturating_add(SCAN_BYTES));

    let scan_res: Result<(), ReaderError> = (|| {
        while position < deadline {
            let to_read =
                usize::try_from((deadline - position).min(64 * 1024)).unwrap_or(64 * 1024);
            let mut chunk = vec![0u8; to_read];
            file.seek(SeekFrom::Start(position))
                .map_err(|_| ReaderError::GrokUnavailable)?;
            let read = file
                .read(&mut chunk)
                .map_err(|_| ReaderError::GrokUnavailable)?;
            if read == 0 {
                return Err(ReaderError::GrokUnavailable);
            }
            let bytes = &chunk[..read];
            let mut offset = 0usize;
            while let Some(rel_nl) = bytes[offset..].iter().position(|&b| b == b'\n') {
                let newline = offset + rel_nl;
                let carried = carry.len();
                if carried + newline - offset > MAX_LINE {
                    return Err(ReaderError::GrokUnavailable);
                }
                let line_str = if carried > 0 {
                    carry.extend_from_slice(&bytes[offset..newline]);
                    let s = String::from_utf8_lossy(&carry).into_owned();
                    carry.clear();
                    s
                } else {
                    String::from_utf8_lossy(&bytes[offset..newline]).into_owned()
                };
                let start = position + (offset as u64) - (carried as u64);
                let end = position + (newline as u64) + 1;
                let ev = grok_event(&line_str, expected_session.as_deref())?;
                apply(&mut index, ev.as_ref(), start, end)?;
                index.scanned = end;
                offset = newline + 1;
            }
            if offset < bytes.len() {
                carry.extend_from_slice(&bytes[offset..]);
            }
            if carry.len() > MAX_LINE {
                return Err(ReaderError::GrokUnavailable);
            }
            position += read as u64;
        }
        Ok(())
    })();

    if let Err(err) = scan_res {
        index.failed = true;
        if let Ok(mut map) = global_indexes().lock() {
            map.insert(path_str, index);
            while map.len() > MAX_CACHED_INDEXES {
                map.shift_remove_index(0);
            }
        }
        return Err(err);
    }

    let projection = if position < size {
        Err(ReaderError::GrokUnavailable)
    } else {
        let mut segments: Vec<ByteSegment> = Vec::new();
        let mut prompt_starts: Vec<u64> = Vec::new();
        let mut length: u64 = 0;
        for prompt in &index.prompts {
            prompt_starts.push(length);
            if let Some(prev) = segments.last_mut()
                && prev.end == prompt.start
            {
                prev.end = prompt.end;
            } else {
                segments.push(ByteSegment {
                    start: prompt.start,
                    end: prompt.end,
                });
            }
            length += prompt.end - prompt.start;
        }
        let activity = index.prompts.last().map_or(Activity::Idle, |p| p.activity);
        Ok(GrokProjection {
            segments,
            prompt_starts,
            revision: format_radix36(index.revision),
            activity,
        })
    };

    if let Ok(mut map) = global_indexes().lock() {
        map.insert(path_str, index);
        while map.len() > MAX_CACHED_INDEXES {
            map.shift_remove_index(0);
        }
    }

    projection
}

fn compute_output_ref(path_str: &str, index: &Index, id: &str) -> Result<String, ReaderError> {
    let call = index.calls.get(id).ok_or(ReaderError::GrokUnavailable)?;
    let payload = serde_json::to_string(&(
        path_str,
        &index.identity,
        index.revision,
        id,
        call.revision,
        &call.digest,
    ))
    .map_err(|_| ReaderError::GrokUnavailable)?;
    Ok(format!("grok:{}", sha256_base64url(payload.as_bytes())))
}

/// Parses Grok JSONL transcript text into [`ConversationTurn`]s (`parseGrokTranscript`).
///
/// # Errors
/// Returns [`ReaderError::GrokUnavailable`] if any line is invalid or if `path` is provided
/// and a tool call ID is missing from the indexed projection for `path`.
pub fn parse_grok_transcript(
    text: &str,
    path: Option<&Path>,
    whole_call: Option<&str>,
) -> Result<Vec<ConversationTurn>, ReaderError> {
    let expected_session = path.and_then(session_from_path);
    let mut events: Vec<Option<UpdateEvent>> = Vec::new();
    for line in text.split('\n') {
        match grok_event(line, expected_session.as_deref())? {
            Some(ev) => events.push(Some(UpdateEvent {
                ts: ev.ts,
                update: ev.update,
            })),
            None => events.push(None),
        }
    }

    let path_str = path.map(|p| p.to_string_lossy().to_string());
    let cached_index = path_str.as_deref().and_then(|ps| {
        global_indexes()
            .lock()
            .ok()
            .and_then(|map| map.get(ps).cloned())
    });

    let mut ref_error = false;
    let mut image_ref_fn = |picture: &Picture| format!("grok-image:{}", digest_of(&picture.data));
    let mut output_ref_fn = |id: &str, output: &str| -> String {
        if let Some(ps) = path_str.as_deref() {
            if let Some(idx) = cached_index.as_ref()
                && let Ok(r) = compute_output_ref(ps, idx, id)
            {
                return r;
            }
            ref_error = true;
            String::new()
        } else {
            let combined = format!("{id}{output}");
            format!("grok:{}", sha256_base64url(combined.as_bytes()))
        }
    };

    let mut opts = ProjectionOptions {
        keeper: false,
        whole_call,
        image_ref: &mut image_ref_fn,
        output_ref: &mut output_ref_fn,
    };
    let turns = project_updates(events, &mut opts)?;
    if ref_error {
        return Err(ReaderError::GrokUnavailable);
    }
    Ok(turns)
}

/// Resolves the full untruncated tool output for a `grok:<hash>` ref (`grokToolOutput`).
#[must_use]
pub fn grok_tool_output(path: &Path, r#ref: &str) -> Option<String> {
    if !is_grok_tool_ref(r#ref) {
        return None;
    }
    let stat = FileStat::from_path(path).ok()?;
    grok_projection(path, stat).ok()?;
    let path_str = path.to_string_lossy().to_string();
    let index = global_indexes().lock().ok()?.get(&path_str).cloned()?;

    for (id, call) in &index.calls {
        if compute_output_ref(&path_str, &index, id).ok().as_deref() != Some(r#ref) {
            continue;
        }
        let owner = index
            .prompts
            .iter()
            .find(|p| p.index == call.owner_prompt_index)?;
        let length = owner.end.saturating_sub(owner.start);
        if length > MAX_TOOL_SEGMENT_BYTES {
            return None;
        }
        let len_usize = usize::try_from(length).ok()?;
        let mut file = open_bound_regular(path).ok()?;
        file.seek(SeekFrom::Start(owner.start)).ok()?;
        let mut bytes = vec![0u8; len_usize];
        file.read_exact(&mut bytes).ok()?;
        let turns =
            parse_grok_transcript(&String::from_utf8_lossy(&bytes), Some(path), Some(id)).ok()?;
        let at = owner.calls.get_index_of(id)?;
        let mut tools = turns
            .into_iter()
            .flat_map(|t| t.parts)
            .filter_map(|p| match p {
                ConversationPart::Tool { output, .. } => Some(output),
                _ => None,
            });
        return tools.nth(at);
    }
    None
}

/// Resolves an inline raster image referenced by `grok-image:<sha256hex>` from active history (`grokImage`).
#[must_use]
pub fn grok_image(path: &Path, r#ref: &str) -> Option<GrokImageData> {
    let digest = parse_grok_image_ref(r#ref)?;
    let real = fs::canonicalize(path).ok()?;
    if real != path {
        return None;
    }
    let mut file = open_bound_regular(path).ok()?;
    let stat = FileStat::from_path(path).ok()?;
    let proj = grok_projection(path, stat).ok()?;

    #[cfg(unix)]
    let (opened_dev, opened_ino) = {
        let opened = file.metadata().ok()?;
        let named = FileStat::from_path(path).ok()?;
        if opened.dev() != named.dev || opened.ino() != named.ino {
            return None;
        }
        (opened.dev(), opened.ino())
    };

    let expected_session = session_from_path(path);
    let mut window = vec![0u8; IMAGE_WINDOW];

    for segment in &proj.segments {
        let mut pieces: Vec<u8> = Vec::new();
        let mut line_start = segment.start;
        let mut position = segment.start;
        while position < segment.end {
            let want = usize::try_from((segment.end - position).min(window.len() as u64)).ok()?;
            file.seek(SeekFrom::Start(position)).ok()?;
            let read = file.read(&mut window[..want]).ok()?;
            if read == 0 {
                return None;
            }
            let mut offset = 0usize;
            while offset < read {
                let newline = window[offset..read]
                    .iter()
                    .position(|&b| b == b'\n')
                    .map(|p| offset + p);
                let stop = newline.unwrap_or(read);
                if pieces.len() + (stop - offset) > MAX_LINE {
                    return None;
                }
                pieces.extend_from_slice(&window[offset..stop]);
                if let Some(nl) = newline {
                    let line = String::from_utf8_lossy(&pieces).into_owned();
                    let at = line_start;
                    pieces.clear();
                    line_start = position + (nl as u64) + 1;
                    offset = nl + 1;

                    if !line.contains("\"image\"") && !line.contains("\\u") {
                        continue;
                    }
                    let event = grok_event(&line, expected_session.as_deref()).ok()?;
                    let pictures = event
                        .as_ref()
                        .map(|e| update_pictures(&e.update))
                        .unwrap_or_default();
                    for picture in pictures {
                        if digest_of(&picture.data) != digest {
                            continue;
                        }
                        let data = decode_base64_lenient(&picture.data);
                        if image_type(&data) != Some(picture.media_type.as_str()) {
                            return None;
                        }
                        let current = FileStat::from_path(path).ok()?;
                        #[cfg(unix)]
                        if current.dev != opened_dev || current.ino != opened_ino {
                            return None;
                        }
                        let now = grok_projection(path, current).ok()?;
                        if now.revision != proj.revision
                            || !now.segments.iter().any(|k| k.start <= at && at < k.end)
                        {
                            return None;
                        }
                        return Some(GrokImageData {
                            media_type: picture.media_type,
                            bytes: data,
                        });
                    }
                } else {
                    break;
                }
            }
            position += read as u64;
        }
    }
    None
}
