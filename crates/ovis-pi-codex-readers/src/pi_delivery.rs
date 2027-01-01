//! 1:1 Rust port of Ovis `server/pi-delivery.ts`.
//!
//! Tracks Pi delivery anchors, receipt capacities, skill/template/command text matching,
//! and bounded append-only reconciliation against Pi JSONL session transcripts.

use std::collections::{HashMap, HashSet};
use std::fs::File;
use std::hash::Hash;
use std::io::{Read, Seek, SeekFrom};
use std::path::Path;

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use sha2::{Digest, Sha256};

use crate::error::{Error, Result};
use crate::js_blank::js_trim;
use crate::pi_tree::{MAX_PI_ENTRY_BYTES, MAX_PI_INDEX_ENTRIES};
use crate::time_util::{ctime_nanos, file_identity, mtime_nanos, now_epoch_ms, utf16_len};

const TAIL_BYTES: u64 = 64 * 1024;
const MAX_APPEND_BYTES: usize = 32 * 1024 * 1024;
const CLOSE_TAG: &str = "\n</skill>";

/// Bound snapshot of a Pi transcript captured before submitting a user prompt.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct PiDeliveryAnchor {
    /// Transcript filesystem path.
    pub path: String,
    /// File identity (`"{dev}:{ino}"`), or `None` for an unwritten session allowed to be missing.
    pub file: Option<String>,
    /// Pi session UUID from the header line.
    pub session: Option<String>,
    /// Last entry ID at capture time, or `None` if header-only / unwritten.
    pub leaf: Option<String>,
    /// File byte size at capture time.
    pub size: u64,
    /// SHA-256 hex digest of up to the last 64 KiB at `size`.
    pub prefix: String,
    /// Wall-clock capture timestamp in epoch milliseconds.
    pub at: i64,
}

/// Candidate Ovis-origin prompt receipt awaiting confirmation in a Pi transcript.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PiDeliveryCandidate {
    /// Unique receipt identifier.
    pub id: String,
    /// Normalized prompt text (typically via [`pi_record_text`]).
    pub text: String,
    /// Whether the send is a known prompt template (`/name`).
    #[serde(default)]
    pub template: bool,
    /// Transcript anchor captured before Enter.
    pub anchor: PiDeliveryAnchor,
}

/// Result of a single capture attempt.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PiDeliveryCapture {
    /// Captured anchor, or `None` if unavailable/unstable.
    pub anchor: Option<PiDeliveryAnchor>,
    /// Whether a transient incomplete write or race suggests retrying shortly.
    pub retry: bool,
}

/// Result of [`PiDeliveryMatcher::match_deliveries`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PiDeliveryMatchResult {
    /// Receipt IDs confirmed on the active Pi branch.
    pub consumed: Vec<String>,
    /// Receipt IDs invalidated by file replacement, truncation, rewrite, or branch switch.
    pub changed: Vec<String>,
    /// Receipt IDs whose only matching record was stamped earlier than capture.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub ambiguous: Vec<String>,
    /// Receipt IDs permanently unmatchable due to append/record/retention budget exhaustion.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub unavailable: Vec<String>,
    /// Whether the caller should retry due to a transient read error or concurrent file change.
    pub retry: bool,
}

/// Reservation token returned by [`PiReceiptCapacity::reserve`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PiReceiptReservation<Owner> {
    /// Owner that holds this reservation.
    pub owner: Owner,
    /// Whether the reservation is still active.
    pub active: bool,
}

/// Synchronous per-owner capacity guard for Pi delivery receipts.
#[derive(Debug)]
pub struct PiReceiptCapacity<Owner: Eq + Hash + Clone> {
    limit: usize,
    retained: HashMap<Owner, usize>,
    reserved: HashMap<Owner, usize>,
}

impl<Owner: Eq + Hash + Clone> PiReceiptCapacity<Owner> {
    /// Creates a capacity guard allowing at most `limit` retained + reserved receipts per owner.
    #[must_use]
    pub fn new(limit: usize) -> Self {
        Self {
            limit,
            retained: HashMap::new(),
            reserved: HashMap::new(),
        }
    }

    /// Reserves one slot for `owner`, returning `None` if at capacity.
    pub fn reserve(&mut self, owner: Owner) -> Option<PiReceiptReservation<Owner>> {
        let total = self.retained.get(&owner).copied().unwrap_or(0)
            + self.reserved.get(&owner).copied().unwrap_or(0);
        if total >= self.limit {
            return None;
        }
        *self.reserved.entry(owner.clone()).or_insert(0) += 1;
        Some(PiReceiptReservation {
            owner,
            active: true,
        })
    }

    /// Releases an active reservation. Safe to call multiple times or with `None`.
    pub fn release(&mut self, reservation: Option<&mut PiReceiptReservation<Owner>>) {
        let Some(res) = reservation else {
            return;
        };
        if !res.active {
            return;
        }
        res.active = false;
        let count = self.reserved.get(&res.owner).copied().unwrap_or(0);
        if count <= 1 {
            self.reserved.remove(&res.owner);
        } else {
            self.reserved.insert(res.owner.clone(), count - 1);
        }
    }

    /// Promotes an optional reservation into a retained receipt, or retains directly if capacity allows.
    pub fn retain(
        &mut self,
        owner: Owner,
        reservation: Option<&mut PiReceiptReservation<Owner>>,
    ) -> bool {
        if let Some(res) = reservation {
            if res.owner != owner {
                self.release(Some(res));
                return false;
            }
            self.release(Some(res));
        }
        let total = self.retained.get(&owner).copied().unwrap_or(0)
            + self.reserved.get(&owner).copied().unwrap_or(0);
        if total >= self.limit {
            return false;
        }
        *self.retained.entry(owner).or_insert(0) += 1;
        true
    }

    /// Removes `count` retained receipts for `owner`.
    pub fn remove(&mut self, owner: &Owner, count: usize) {
        let current = self.retained.get(owner).copied().unwrap_or(0);
        let next = current.saturating_sub(count);
        if next == 0 {
            self.retained.remove(owner);
        } else {
            self.retained.insert(owner.clone(), next);
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct PiSkillSend {
    name: String,
    request: String,
}

#[derive(Debug, Clone)]
struct BranchEntry {
    id: String,
    parent: Option<String>,
    role: String,
    text: String,
    skill: Option<PiSkillSend>,
    at: Option<i64>,
    start: u64,
}

#[derive(Debug, Clone)]
struct AppendState {
    scanned: u64,
    tail: String,
    entries: Vec<BranchEntry>,
}

/// Optional I/O read interceptor for deterministic testing (byte counting, fault injection, concurrent edits).
pub trait ReadObserver {
    /// Invoked instead of raw `file.read_at` to allow counting or fault injection.
    fn read_at(&mut self, file: &mut File, offset: u64, buf: &mut [u8]) -> std::io::Result<usize> {
        file.seek(SeekFrom::Start(offset))?;
        file.read(buf)
    }
}

/// Default pass-through filesystem reader.
#[derive(Debug, Default, Clone, Copy)]
pub struct DefaultReadObserver;

impl ReadObserver for DefaultReadObserver {}

fn sha256_hex(bytes: &[u8]) -> String {
    let digest = Sha256::digest(bytes);
    let mut out = String::with_capacity(64);
    for b in digest {
        use std::fmt::Write as _;
        let _ = write!(&mut out, "{b:02x}");
    }
    out
}

fn empty_tail_digest() -> String {
    sha256_hex(&[])
}

fn bytes_at(
    file: &mut File,
    start: u64,
    length: usize,
    observer: &mut dyn ReadObserver,
) -> Result<Vec<u8>> {
    let mut buf = vec![0_u8; length];
    let mut offset = 0_usize;
    while offset < length {
        let got = observer
            .read_at(
                file,
                start + u64::try_from(offset).unwrap_or(0),
                &mut buf[offset..],
            )
            .map_err(Error::io_plain)?;
        if got == 0 {
            return Err(Error::ReadPending("Short Pi transcript read".to_string()));
        }
        offset += got;
    }
    Ok(buf)
}

fn tail_at(file: &mut File, end: u64, observer: &mut dyn ReadObserver) -> Result<String> {
    let start = end.saturating_sub(TAIL_BYTES);
    let len = usize::try_from(end - start)
        .map_err(|_| Error::BudgetExceeded("tail length overflow".to_string()))?;
    let bytes = bytes_at(file, start, len, observer)?;
    Ok(sha256_hex(&bytes))
}

fn is_stable(
    file: &mut File,
    path: &Path,
    expected_file: &str,
    size: u64,
    tail: &str,
    observer: &mut dyn ReadObserver,
) -> Result<bool> {
    let current = file.metadata().map_err(|e| Error::io(path, e))?;
    let named = std::fs::metadata(path).map_err(|e| Error::io(path, e))?;
    Ok(file_identity(&current) == expected_file
        && file_identity(&named) == expected_file
        && current.len() >= size
        && named.len() >= size
        && tail_at(file, size, observer)? == tail)
}

fn session_id(
    file: &mut File,
    size: u64,
    observer: &mut dyn ReadObserver,
) -> Result<Option<String>> {
    let len = usize::try_from(size.min(TAIL_BYTES))
        .map_err(|_| Error::BudgetExceeded("header length overflow".to_string()))?;
    let bytes = bytes_at(file, 0, len, observer)?;
    let Some(newline) = bytes.iter().position(|&b| b == b'\n') else {
        return Ok(None);
    };
    let line = String::from_utf8_lossy(&bytes[..newline]);
    let val: Value = serde_json::from_str(&line)
        .map_err(|e| Error::InvalidFormat(format!("Invalid Pi session header JSON: {e}")))?;
    let Some(obj) = val.as_object() else {
        return Ok(None);
    };
    if obj.get("type").and_then(Value::as_str) != Some("session") {
        return Ok(None);
    }
    let Some(id) = obj.get("id").and_then(Value::as_str) else {
        return Ok(None);
    };
    if !id.is_empty() && utf16_len(id) <= 256 {
        Ok(Some(id.to_string()))
    } else {
        Ok(None)
    }
}

fn result_text(value: Option<&Value>) -> String {
    match value {
        Some(Value::String(s)) => s.clone(),
        Some(Value::Array(arr)) => {
            let mut out = String::new();
            for part in arr {
                if let Some(text) = part
                    .as_object()
                    .and_then(|o| o.get("text"))
                    .and_then(Value::as_str)
                {
                    out.push_str(text);
                }
            }
            out
        }
        _ => String::new(),
    }
}

fn pi_message_obj(entry: &Map<String, Value>) -> Option<&Map<String, Value>> {
    if entry.get("type").and_then(Value::as_str) != Some("message") {
        return None;
    }
    if entry.get("display").and_then(Value::as_bool) == Some(false) {
        return None;
    }
    let msg = entry.get("message").and_then(Value::as_object)?;
    if msg.get("display").and_then(Value::as_bool) == Some(false) {
        return None;
    }
    Some(msg)
}

fn valid_skill_label(val: Option<&Value>) -> Option<&str> {
    let s = val?.as_str()?;
    let len = utf16_len(s);
    if len == 0 || len > 200 || s.chars().any(|c| matches!(c, '\r' | '\n' | '<' | '>')) {
        return None;
    }
    Some(s)
}

fn skill_prompt_message_request(entry: &Map<String, Value>) -> Option<String> {
    if entry.get("type").and_then(Value::as_str) != Some("custom_message")
        || entry.get("customType").and_then(Value::as_str) != Some("skill-prompt")
        || entry.get("display").and_then(Value::as_bool) == Some(false)
    {
        return None;
    }
    let details = entry.get("details").and_then(Value::as_object)?;
    let name = valid_skill_label(details.get("name"))?;
    let args = match details.get("args") {
        None | Some(Value::Null) => None,
        Some(Value::String(s)) => Some(s.as_str()),
        Some(_) => return None,
    };
    Some(match args {
        Some(a) if !a.is_empty() => format!("/skill:{name} {a}"),
        _ => format!("/skill:{name}"),
    })
}

fn parse_entry(bytes: &[u8], start: u64, _end: u64) -> Result<BranchEntry> {
    let text_raw = String::from_utf8_lossy(bytes);
    let val: Value = serde_json::from_str(&text_raw)
        .map_err(|e| Error::InvalidFormat(format!("Invalid Pi entry JSON: {e}")))?;
    let obj = val
        .as_object()
        .ok_or_else(|| Error::InvalidFormat("Invalid Pi entry".to_string()))?;

    let id = obj
        .get("id")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty() && utf16_len(s) <= 256)
        .ok_or_else(|| Error::InvalidFormat("Invalid Pi entry".to_string()))?;

    let parent = match obj.get("parentId") {
        None | Some(Value::Null) => None,
        Some(Value::String(p)) if utf16_len(p) <= 256 => Some(p.clone()),
        _ => return Err(Error::InvalidFormat("Invalid Pi entry".to_string())),
    };

    let message = pi_message_obj(obj);
    let role = message
        .and_then(|m| m.get("role"))
        .and_then(Value::as_str)
        .unwrap_or("");
    let is_user = role == "user";

    let skill_req = if is_user {
        skill_prompt_message_request(obj)
    } else {
        None
    };

    let at = if is_user {
        message
            .and_then(|m| m.get("timestamp"))
            .and_then(Value::as_f64)
            .filter(|t| t.is_finite())
            .map(|t| t as i64)
    } else {
        None
    };

    let text = if is_user {
        match &skill_req {
            Some(req) => req.clone(),
            None => result_text(message.and_then(|m| m.get("content"))),
        }
    } else {
        String::new()
    };

    let expansion = if is_user && skill_req.is_none() {
        pi_skill_expansion(&text)
    } else {
        None
    };

    Ok(BranchEntry {
        id: id.to_string(),
        parent,
        role: role.to_string(),
        text,
        skill: expansion,
        at,
        start,
    })
}

/// Normalizes text as Pi's submit handler records it:
/// CRLF and lone CR -> LF, tab -> 4 spaces, other C0 control characters dropped, JS-trimmed.
#[must_use]
pub fn pi_record_text(text: &str) -> String {
    let mut normalized = String::with_capacity(text.len());
    let mut chars = text.chars().peekable();
    while let Some(ch) = chars.next() {
        match ch {
            '\r' => {
                if chars.peek() == Some(&'\n') {
                    chars.next();
                }
                normalized.push('\n');
            }
            '\t' => normalized.push_str("    "),
            '\u{0000}'..='\u{0008}' | '\u{000B}'..='\u{001F}' => {}
            _ => normalized.push(ch),
        }
    }
    js_trim(&normalized).to_string()
}

fn pi_maybe_command(text: &str) -> bool {
    text.starts_with('/') && !text.starts_with("/skill:")
}

fn pi_skill_send(text: &str) -> Option<PiSkillSend> {
    let rest = text.strip_prefix("/skill:")?;
    let (name, request) = match rest.find(' ') {
        Some(space) => (&rest[..space], js_trim(&rest[space + 1..]).to_string()),
        None => (rest, String::new()),
    };
    if name.is_empty() {
        return None;
    }
    Some(PiSkillSend {
        name: name.to_string(),
        request,
    })
}

fn pi_record_of(text: &str, entry: &BranchEntry) -> bool {
    if entry.role != "user" {
        return false;
    }
    if entry.text == text {
        return true;
    }
    if let Some(skill) = pi_skill_send(text)
        && let Some(entry_skill) = &entry.skill
    {
        return entry_skill.name == skill.name && entry_skill.request == skill.request;
    }
    false
}

fn posix_dirname(path: &str) -> String {
    if path.is_empty() {
        return ".".to_string();
    }
    let bytes = path.as_bytes();
    let has_root = bytes[0] == b'/';
    let mut end = bytes.len();
    let mut matched_slash = true;
    let mut last_slash: Option<usize> = None;
    while end > 1 {
        end -= 1;
        if bytes[end] == b'/' {
            if !matched_slash {
                last_slash = Some(end);
                break;
            }
        } else {
            matched_slash = false;
        }
    }
    match last_slash {
        None => {
            if has_root {
                "/".to_string()
            } else {
                ".".to_string()
            }
        }
        Some(idx) => {
            if has_root && idx == 0 {
                "/".to_string()
            } else {
                path[..idx].to_string()
            }
        }
    }
}

fn is_win_sep(b: u8) -> bool {
    b == b'/' || b == b'\\'
}

fn win32_dirname(path: &str) -> String {
    let len = path.len();
    if len == 0 {
        return ".".to_string();
    }
    let bytes = path.as_bytes();
    let mut root_end: isize = -1;
    let mut offset: usize = 0;

    if len == 1 {
        return if is_win_sep(bytes[0]) {
            path.to_string()
        } else {
            ".".to_string()
        };
    }

    if is_win_sep(bytes[0]) {
        root_end = 1;
        offset = 1;
        if is_win_sep(bytes[1]) {
            let mut j = 2;
            let mut last = j;
            while j < len && !is_win_sep(bytes[j]) {
                j += 1;
            }
            if j < len && j != last {
                last = j;
                while j < len && is_win_sep(bytes[j]) {
                    j += 1;
                }
                if j < len && j != last {
                    last = j;
                    while j < len && !is_win_sep(bytes[j]) {
                        j += 1;
                    }
                    if j == len {
                        return path.to_string();
                    }
                    if j != last {
                        root_end = isize::try_from(j + 1).unwrap_or(1);
                        offset = j + 1;
                    }
                }
            }
        }
    } else if bytes[0].is_ascii_alphabetic() && bytes[1] == b':' {
        root_end = if len > 2 && is_win_sep(bytes[2]) {
            3
        } else {
            2
        };
        offset = usize::try_from(root_end).unwrap_or(2);
    }

    let mut end: isize = -1;
    let mut matched_slash = true;
    for i in (offset..len).rev() {
        if is_win_sep(bytes[i]) {
            if !matched_slash {
                end = isize::try_from(i).unwrap_or(-1);
                break;
            }
        } else {
            matched_slash = false;
        }
    }

    if end == -1 {
        if root_end == -1 {
            return ".".to_string();
        }
        end = root_end;
    }
    path[..usize::try_from(end).unwrap_or(0)].to_string()
}

fn skill_request(rest: &str) -> Option<String> {
    let mut ends: Vec<&str> = Vec::new();
    let mut search_from = 0_usize;
    while let Some(rel) = rest[search_from..].find(CLOSE_TAG) {
        let at = search_from + rel;
        let after = &rest[at + CLOSE_TAG.len()..];
        if after.is_empty() {
            ends.push("");
        } else if let Some(req) = after.strip_prefix("\n\n")
            && !req.is_empty()
        {
            ends.push(req);
        }
        search_from = at + 1;
    }
    if ends.len() == 1 {
        Some(ends[0].to_string())
    } else {
        None
    }
}

fn pi_skill_expansion(text: &str) -> Option<PiSkillSend> {
    let after_open = text.strip_prefix("<skill name=\"")?;
    let name_end = after_open.find('"')?;
    let name = &after_open[..name_end];
    if name.is_empty() || name.contains('\r') || name.contains('\n') {
        return None;
    }
    let after_name = after_open[name_end..].strip_prefix("\" location=\"")?;
    let loc_end = after_name.find('"')?;
    let location = &after_name[..loc_end];
    if location.is_empty() || location.contains('\r') || location.contains('\n') {
        return None;
    }
    let after_loc = after_name[loc_end..].strip_prefix("\">\nReferences are relative to ")?;
    let line_end = after_loc.find(".\n\n")?;
    let base_dir = &after_loc[..line_end];
    if base_dir.is_empty() || base_dir.contains('\r') || base_dir.contains('\n') {
        return None;
    }
    if base_dir != posix_dirname(location) && base_dir != win32_dirname(location) {
        return None;
    }
    let rest = &after_loc[line_end + 3..];
    let request = skill_request(rest)?;
    Some(PiSkillSend {
        name: name.to_string(),
        request,
    })
}

fn last_entry(file: &mut File, size: u64, observer: &mut dyn ReadObserver) -> Result<BranchEntry> {
    if size == 0 || bytes_at(file, size - 1, 1, observer)?[0] != b'\n' {
        return Err(Error::ReadPending("Partial Pi entry".to_string()));
    }
    let mut start = size - 1;
    let mut parts: Vec<Vec<u8>> = Vec::new();
    while start > 0 {
        let from = start.saturating_sub(TAIL_BYTES);
        let len = usize::try_from(start - from)
            .map_err(|_| Error::BudgetExceeded("Pi entry read overflow".to_string()))?;
        let part = bytes_at(file, from, len, observer)?;
        let newline = part.iter().rposition(|&b| b == b'\n');
        let slice_start = newline.map_or(0, |n| n + 1);
        parts.push(part[slice_start..].to_vec());
        let entry_start = from + u64::try_from(slice_start).unwrap_or(0);
        if size.saturating_sub(entry_start)
            > u64::try_from(MAX_PI_ENTRY_BYTES + 1).unwrap_or(u64::MAX)
        {
            return Err(Error::BudgetExceeded("Pi entry exceeds limit".to_string()));
        }
        if newline.is_some() || from == 0 {
            parts.reverse();
            let total_len: usize = parts.iter().map(Vec::len).sum();
            let mut full = Vec::with_capacity(total_len);
            for p in parts {
                full.extend_from_slice(&p);
            }
            return parse_entry(&full, entry_start, size);
        }
        start = from;
    }
    Err(Error::InvalidFormat("Empty Pi entry".to_string()))
}

/// Attempts once to capture a stable delivery anchor for `path`.
pub fn capture_pi_delivery_anchor_attempt(
    path: &Path,
    allow_missing: bool,
    expected_session: Option<&str>,
) -> PiDeliveryCapture {
    capture_pi_delivery_anchor_attempt_with(
        path,
        allow_missing,
        expected_session,
        now_epoch_ms(),
        &mut DefaultReadObserver,
    )
}

/// Attempts once to capture a stable delivery anchor using an explicit timestamp and read observer.
pub fn capture_pi_delivery_anchor_attempt_with(
    path: &Path,
    allow_missing: bool,
    expected_session: Option<&str>,
    at: i64,
    observer: &mut dyn ReadObserver,
) -> PiDeliveryCapture {
    let path_str = path.to_string_lossy().into_owned();
    let mut before_meta: Option<std::fs::Metadata> = None;

    let attempt = (|| -> Result<PiDeliveryCapture> {
        let mut file = File::open(path).map_err(|e| Error::io(path, e))?;
        let before = file.metadata().map_err(|e| Error::io(path, e))?;
        before_meta = Some(before.clone());
        if !before.is_file() {
            return Ok(PiDeliveryCapture {
                anchor: None,
                retry: false,
            });
        }
        let session = session_id(&mut file, before.len(), observer)?;
        let leaf = last_entry(&mut file, before.len(), observer)?;
        let Some(session_val) = session else {
            return Ok(PiDeliveryCapture {
                anchor: None,
                retry: false,
            });
        };
        if let Some(expected) = expected_session
            && session_val != expected
        {
            return Ok(PiDeliveryCapture {
                anchor: None,
                retry: false,
            });
        }
        let prefix = tail_at(&mut file, before.len(), observer)?;
        let file_id = file_identity(&before);
        if !is_stable(&mut file, path, &file_id, before.len(), &prefix, observer)? {
            return Ok(PiDeliveryCapture {
                anchor: None,
                retry: true,
            });
        }
        Ok(PiDeliveryCapture {
            anchor: Some(PiDeliveryAnchor {
                path: path_str.clone(),
                file: Some(file_id),
                session: Some(session_val),
                leaf: if leaf.start == 0 { None } else { Some(leaf.id) },
                size: before.len(),
                prefix,
                at,
            }),
            retry: false,
        })
    })();

    match attempt {
        Ok(res) => res,
        Err(err) => {
            let current = std::fs::metadata(path).ok();
            let stat_changed = match (&before_meta, &current) {
                (Some(b), Some(c)) => {
                    file_identity(c) != file_identity(b)
                        || c.len() != b.len()
                        || mtime_nanos(c) != mtime_nanos(b)
                        || ctime_nanos(c) != ctime_nanos(b)
                }
                _ => false,
            };
            let retry = matches!(err, Error::ReadPending(_)) || stat_changed;
            let file_absent = current.as_ref().is_none_or(|m| !m.is_file());
            let anchor = if allow_missing
                && let Some(expected) = expected_session
                && !expected.is_empty()
                && before_meta.is_none()
                && file_absent
            {
                Some(PiDeliveryAnchor {
                    path: path_str,
                    file: None,
                    session: Some(expected.to_string()),
                    leaf: None,
                    size: 0,
                    prefix: empty_tail_digest(),
                    at,
                })
            } else {
                None
            };
            PiDeliveryCapture { anchor, retry }
        }
    }
}

/// Captures a delivery anchor in a single attempt, returning `None` if unavailable.
#[must_use]
pub fn capture_pi_delivery_anchor(
    path: &Path,
    allow_missing: bool,
    expected_session: Option<&str>,
) -> Option<PiDeliveryAnchor> {
    capture_pi_delivery_anchor_attempt(path, allow_missing, expected_session).anchor
}

/// Retries capturing a delivery anchor up to 3 attempts, invoking `wait(20)` between retries.
pub fn capture_pi_delivery_anchor_retrying<C, W>(
    path: &Path,
    allow_missing: bool,
    expected_session: Option<&str>,
    mut capture: C,
    mut wait: W,
) -> Option<PiDeliveryAnchor>
where
    C: FnMut(&Path, bool, Option<&str>) -> PiDeliveryCapture,
    W: FnMut(u64),
{
    for attempt in 0..3 {
        let result = capture(path, allow_missing, expected_session);
        if !result.retry || attempt == 2 {
            return result.anchor;
        }
        wait(20);
    }
    None
}

/// Stateful matcher caching incremental append scans per [`PiDeliveryAnchor`].
#[derive(Debug, Default)]
pub struct PiDeliveryMatcher {
    appends: HashMap<PiDeliveryAnchor, AppendState>,
}

impl PiDeliveryMatcher {
    /// Creates a new matcher with an empty append cache.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Clears cached append states.
    pub fn clear(&mut self) {
        self.appends.clear();
    }

    fn appended(
        &self,
        file: &mut File,
        size: u64,
        anchor: &PiDeliveryAnchor,
        observer: &mut dyn ReadObserver,
    ) -> Result<AppendState> {
        let previous = self
            .appends
            .get(anchor)
            .cloned()
            .unwrap_or_else(|| AppendState {
                scanned: anchor.size,
                tail: anchor.prefix.clone(),
                entries: Vec::new(),
            });
        if size < previous.scanned || tail_at(file, previous.scanned, observer)? != previous.tail {
            return Err(Error::ReadPending("Pi append changed".to_string()));
        }
        let delta = usize::try_from(size - previous.scanned)
            .map_err(|_| Error::BudgetExceeded("Pi append budget exceeded".to_string()))?;
        if delta > MAX_APPEND_BYTES {
            return Err(Error::BudgetExceeded(
                "Pi append budget exceeded".to_string(),
            ));
        }
        let bytes = bytes_at(file, previous.scanned, delta, observer)?;
        let mut entries = previous.entries;
        let mut offset = 0_usize;
        while let Some(rel) = bytes[offset..].iter().position(|&b| b == b'\n') {
            let newline = offset + rel;
            if newline - offset > MAX_PI_ENTRY_BYTES || entries.len() >= MAX_PI_INDEX_ENTRIES {
                return Err(Error::BudgetExceeded(
                    "Pi append budget exceeded".to_string(),
                ));
            }
            let entry = parse_entry(
                &bytes[offset..newline],
                previous.scanned + u64::try_from(offset).unwrap_or(0),
                previous.scanned + u64::try_from(newline + 1).unwrap_or(0),
            )?;
            if !(anchor.size == 0 && entry.start == 0) {
                entries.push(entry);
            }
            offset = newline + 1;
        }
        if bytes.len() - offset > MAX_PI_ENTRY_BYTES {
            return Err(Error::BudgetExceeded(
                "Partial Pi entry exceeds limit".to_string(),
            ));
        }
        let scanned = previous.scanned + u64::try_from(offset).unwrap_or(0);
        let retained: usize = entries
            .iter()
            .map(|e| {
                192 + 2
                    * (utf16_len(&e.id)
                        + e.parent.as_deref().map_or(0, utf16_len)
                        + utf16_len(&e.text))
            })
            .sum();
        if retained > MAX_APPEND_BYTES {
            return Err(Error::BudgetExceeded(
                "Pi append retention budget exceeded".to_string(),
            ));
        }
        if tail_at(file, previous.scanned, observer)? != previous.tail {
            return Err(Error::ReadPending(
                "Pi append changed during read".to_string(),
            ));
        }
        let tail = tail_at(file, scanned, observer)?;
        Ok(AppendState {
            scanned,
            tail,
            entries,
        })
    }

    /// Matches candidate Ovis receipts against durable user records on the active Pi branch.
    pub fn match_deliveries(
        &mut self,
        path: &Path,
        candidates: &[PiDeliveryCandidate],
        consumed_entries: &mut HashSet<String>,
    ) -> PiDeliveryMatchResult {
        self.match_deliveries_with(path, candidates, consumed_entries, &mut DefaultReadObserver)
    }

    /// Matches candidate Ovis receipts using an injectable [`ReadObserver`].
    pub fn match_deliveries_with(
        &mut self,
        path: &Path,
        candidates: &[PiDeliveryCandidate],
        consumed_entries: &mut HashSet<String>,
        observer: &mut dyn ReadObserver,
    ) -> PiDeliveryMatchResult {
        if candidates.is_empty() {
            return PiDeliveryMatchResult {
                consumed: Vec::new(),
                changed: Vec::new(),
                ambiguous: Vec::new(),
                unavailable: Vec::new(),
                retry: false,
            };
        }

        let path_str = path.to_string_lossy().into_owned();

        let run = (|| -> Result<PiDeliveryMatchResult> {
            let mut file = File::open(path).map_err(|e| Error::io(path, e))?;
            let before = file.metadata().map_err(|e| Error::io(path, e))?;
            let file_id = file_identity(&before);
            let size = before.len();
            let session = session_id(&mut file, size, observer)?;
            let tail = tail_at(&mut file, size, observer)?;
            let Some(session_val) = session else {
                return Ok(PiDeliveryMatchResult {
                    consumed: Vec::new(),
                    changed: Vec::new(),
                    ambiguous: Vec::new(),
                    unavailable: Vec::new(),
                    retry: true,
                });
            };

            let mut consumed: Vec<String> = Vec::new();
            let mut changed: Vec<String> = Vec::new();
            let mut ambiguous: Vec<String> = Vec::new();
            let mut matched_entries: Vec<String> = Vec::new();
            let mut updates: HashMap<PiDeliveryAnchor, AppendState> = HashMap::new();
            let mut after_matched: Option<u64> = None;

            for (index, candidate) in candidates.iter().enumerate() {
                let anchor = &candidate.anchor;
                let anchor_valid = anchor.path == path_str
                    && anchor.file.as_deref().is_none_or(|f| f == file_id)
                    && anchor.session.as_deref() == Some(session_val.as_str())
                    && size >= anchor.size
                    && tail_at(&mut file, anchor.size, observer)? == anchor.prefix;
                if !anchor_valid {
                    changed.push(candidate.id.clone());
                    continue;
                }

                let state = if let Some(existing) = updates.get(anchor) {
                    existing.clone()
                } else {
                    let computed = self.appended(&mut file, size, anchor, observer)?;
                    updates.insert(anchor.clone(), computed.clone());
                    computed
                };

                let mut by_id: HashMap<&str, usize> = HashMap::with_capacity(state.entries.len());
                for (i, entry) in state.entries.iter().enumerate() {
                    by_id.insert(entry.id.as_str(), i);
                }

                let mut chain: Vec<usize> = Vec::new();
                let mut seen: HashSet<&str> = HashSet::new();
                let mut next = if state.entries.is_empty() {
                    None
                } else {
                    Some(state.entries.len() - 1)
                };
                let mut parent = anchor.leaf.as_deref();
                while let Some(idx) = next {
                    let entry = &state.entries[idx];
                    if !seen.insert(entry.id.as_str()) {
                        return Err(Error::CyclicBranch("Cyclic Pi branch".to_string()));
                    }
                    chain.push(idx);
                    parent = entry.parent.as_deref();
                    if parent == anchor.leaf.as_deref() {
                        break;
                    }
                    next = parent.and_then(|p| by_id.get(p).copied());
                }
                if parent != anchor.leaf.as_deref() {
                    changed.push(candidate.id.clone());
                    continue;
                }
                chain.reverse();

                let make_key = |entry: &BranchEntry| -> String {
                    serde_json::to_string(&(&path_str, &file_id, &session_val, &entry.id))
                        .unwrap_or_default()
                };
                let after_ok = |entry: &BranchEntry| -> bool {
                    after_matched.is_none_or(|am| entry.start > am)
                };
                let fresh =
                    |entry: &BranchEntry| -> bool { entry.at.is_none_or(|t| t >= anchor.at) };

                let same: Vec<usize> = chain
                    .iter()
                    .copied()
                    .filter(|&i| {
                        let e = &state.entries[i];
                        after_ok(e)
                            && pi_record_of(&candidate.text, e)
                            && !consumed_entries.contains(&make_key(e))
                    })
                    .collect();

                let first: Option<usize> = if pi_maybe_command(&candidate.text) {
                    chain.iter().copied().find(|&i| {
                        let e = &state.entries[i];
                        after_ok(e)
                            && e.role == "user"
                            && fresh(e)
                            && !consumed_entries.contains(&make_key(e))
                    })
                } else {
                    None
                };

                let later = &candidates[index + 1..];
                let claims = first.map_or(0, |fi| {
                    let fe = &state.entries[fi];
                    later
                        .iter()
                        .filter(|next_c| pi_record_of(&next_c.text, fe))
                        .count()
                });
                let passed: Option<usize> = first.and_then(|fi| {
                    let first_start = state.entries[fi].start;
                    chain.iter().copied().find(|&i| {
                        let e = &state.entries[i];
                        e.start >= first_start
                            && fresh(e)
                            && !consumed_entries.contains(&make_key(e))
                            && later.iter().any(|next_c| pi_record_of(&next_c.text, e))
                    })
                });
                let own = same.iter().copied().find(|&i| fresh(&state.entries[i]));

                if let Some(fi) = first {
                    let fe = &state.entries[fi];
                    let own_before_passed = own.is_some_and(|oi| {
                        passed.is_none_or(|pi| state.entries[oi].start < state.entries[pi].start)
                    });
                    if fe.text != candidate.text
                        && !own_before_passed
                        && (passed.is_some() || candidate.template)
                    {
                        consumed.push(candidate.id.clone());
                        let copies = chain
                            .iter()
                            .copied()
                            .filter(|&i| {
                                let e = &state.entries[i];
                                e.start >= fe.start
                                    && e.role == "user"
                                    && e.text == fe.text
                                    && !consumed_entries.contains(&make_key(e))
                            })
                            .count();
                        if copies > claims {
                            matched_entries.push(make_key(fe));
                            after_matched = Some(fe.start);
                        }
                        continue;
                    }
                }

                let matched = same.iter().copied().find(|&i| fresh(&state.entries[i]));
                let earlier = if matched.is_some() {
                    None
                } else {
                    same.first().copied()
                };

                let is_open = |e: &BranchEntry| -> bool {
                    after_ok(e)
                        && e.role == "user"
                        && fresh(e)
                        && !consumed_entries.contains(&make_key(e))
                };
                let reaches = |other: &PiDeliveryCandidate, e: &BranchEntry| -> bool {
                    other.anchor.path == path_str
                        && other.anchor.session.as_deref() == Some(session_val.as_str())
                        && e.start >= other.anchor.size
                        && e.at.is_none_or(|t| t >= other.anchor.at)
                        && pi_record_of(&other.text, e)
                };
                let needed = |e: &BranchEntry| -> bool {
                    let later_need = later.iter().filter(|other| reaches(other, e)).count();
                    let avail_copies = chain
                        .iter()
                        .copied()
                        .filter(|&i| {
                            let c = &state.entries[i];
                            c.start >= e.start && is_open(c) && c.text == e.text
                        })
                        .count();
                    later_need >= avail_copies
                };

                let upcoming = if matched.is_some()
                    || earlier.is_some()
                    || pi_skill_send(&candidate.text).is_some()
                    || pi_maybe_command(&candidate.text)
                {
                    None
                } else {
                    chain.iter().copied().find(|&i| is_open(&state.entries[i]))
                };
                let following = upcoming.filter(|&ui| !needed(&state.entries[ui]));

                let used_idx = if let Some(mi) = matched {
                    consumed.push(candidate.id.clone());
                    mi
                } else if let Some(fi) = following {
                    consumed.push(candidate.id.clone());
                    matched_entries.push(make_key(&state.entries[fi]));
                    fi
                } else if let Some(ei) = earlier {
                    ambiguous.push(candidate.id.clone());
                    ei
                } else {
                    break;
                };

                let used_entry = &state.entries[used_idx];
                let later_capture: Option<i64> = later
                    .iter()
                    .filter(|l| l.text == candidate.text)
                    .map(|l| l.anchor.at)
                    .min();
                for &si in &same {
                    let entry = &state.entries[si];
                    if si == used_idx
                        || (entry.start < used_entry.start
                            && entry
                                .at
                                .is_some_and(|t| later_capture.is_none_or(|cap| t < cap)))
                    {
                        matched_entries.push(make_key(entry));
                    }
                }
                after_matched = Some(used_entry.start);
            }

            if !is_stable(&mut file, path, &file_id, size, &tail, observer)? {
                return Ok(PiDeliveryMatchResult {
                    consumed: Vec::new(),
                    changed: Vec::new(),
                    ambiguous: Vec::new(),
                    unavailable: Vec::new(),
                    retry: true,
                });
            }
            for (anchor, state) in &updates {
                if tail_at(&mut file, anchor.size, observer)? != anchor.prefix
                    || tail_at(&mut file, state.scanned, observer)? != state.tail
                {
                    return Ok(PiDeliveryMatchResult {
                        consumed: Vec::new(),
                        changed: Vec::new(),
                        ambiguous: Vec::new(),
                        unavailable: Vec::new(),
                        retry: true,
                    });
                }
            }
            for (anchor, state) in updates {
                self.appends.insert(anchor, state);
            }
            for key in matched_entries {
                consumed_entries.insert(key);
            }

            Ok(PiDeliveryMatchResult {
                consumed,
                changed,
                ambiguous,
                unavailable: Vec::new(),
                retry: false,
            })
        })();

        match run {
            Ok(res) => res,
            Err(Error::BudgetExceeded(_)) => PiDeliveryMatchResult {
                consumed: Vec::new(),
                changed: Vec::new(),
                ambiguous: Vec::new(),
                unavailable: candidates.iter().map(|c| c.id.clone()).collect(),
                retry: false,
            },
            Err(_) => PiDeliveryMatchResult {
                consumed: Vec::new(),
                changed: Vec::new(),
                ambiguous: Vec::new(),
                unavailable: Vec::new(),
                retry: true,
            },
        }
    }
}
