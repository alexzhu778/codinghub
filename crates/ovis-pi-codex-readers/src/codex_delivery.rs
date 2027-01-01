//! 1:1 Rust port of Ovis `server/codex-delivery.ts`.
//!
//! Captures bound native Codex rollout anchors and reconciles client-ID-tagged
//! `UserMessage` items against appended `event_msg` records.

use std::fs::File;
use std::io::{Read, Seek, SeekFrom};
use std::path::Path;

use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest, Sha256};

use crate::error::{Error, Result};
use crate::js_blank::js_trim_end;
use crate::time_util::{ctime_nanos, file_identity, mtime_nanos, parse_iso_timestamp_ms};

/// Maximum appended byte span scanned during a single reconciliation (1 MiB).
pub const MAX_CODEX_DELIVERY_BYTES: u64 = 1024 * 1024;
/// Maximum tracked pending delivery attempts across all panes.
pub const MAX_CODEX_DELIVERY_ATTEMPTS: usize = 256;
/// Maximum JSONL records parsed in one reconciliation pass.
pub const MAX_CODEX_DELIVERY_RECORDS: usize = 4096;

const HEADER_PEEK_BYTES: u64 = 32 * 1024;
const TAIL_BYTES: u64 = 512;

/// Bound snapshot of a Codex rollout file captured before submission.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct CodexDeliveryAnchor {
    /// Rollout filesystem path.
    pub path: String,
    /// File identity (`"{dev}:{ino}"`).
    pub file: String,
    /// Session ID from the leading `session_meta` line.
    pub session: String,
    /// Byte size of the file at capture time.
    pub size: u64,
    /// SHA-256 hex digest of up to the last 512 bytes at `size`.
    pub tail: String,
}

fn sha256_hex(bytes: &[u8]) -> String {
    let digest = Sha256::digest(bytes);
    let mut out = String::with_capacity(64);
    for b in digest {
        use std::fmt::Write as _;
        let _ = write!(&mut out, "{b:02x}");
    }
    out
}

/// Normalizes CRLF / lone CR to LF and trims trailing ECMAScript whitespace.
#[must_use]
pub fn normalize_codex_delivery_text(text: &str) -> String {
    let mut normalized = String::with_capacity(text.len());
    let mut chars = text.chars().peekable();
    while let Some(ch) = chars.next() {
        if ch == '\r' {
            if chars.peek() == Some(&'\n') {
                chars.next();
            }
            normalized.push('\n');
        } else {
            normalized.push(ch);
        }
    }
    js_trim_end(&normalized).to_string()
}

fn bytes_at(file: &mut File, start: u64, length: usize) -> Result<Vec<u8>> {
    let mut buf = vec![0_u8; length];
    let mut read = 0_usize;
    while read < length {
        file.seek(SeekFrom::Start(start + u64::try_from(read).unwrap_or(0)))
            .map_err(Error::io_plain)?;
        let n = file.read(&mut buf[read..]).map_err(Error::io_plain)?;
        if n == 0 {
            return Err(Error::ReadPending(
                "Codex transcript changed during read".to_string(),
            ));
        }
        read += n;
    }
    Ok(buf)
}

fn session_of(file: &mut File, size: u64) -> Result<Option<String>> {
    let peek = usize::try_from(size.min(HEADER_PEEK_BYTES))
        .map_err(|_| Error::BudgetExceeded("header size overflow".to_string()))?;
    let head = bytes_at(file, 0, peek)?;
    let Some(end) = head.iter().position(|&b| b == b'\n') else {
        return Ok(None);
    };
    let line = String::from_utf8_lossy(&head[..end]);
    let entry: Value = serde_json::from_str(&line)
        .map_err(|e| Error::InvalidFormat(format!("Malformed Codex session_meta JSON: {e}")))?;
    let Some(obj) = entry.as_object() else {
        return Ok(None);
    };
    if obj.get("type").and_then(Value::as_str) != Some("session_meta") {
        return Ok(None);
    }
    let Some(id) = obj
        .get("payload")
        .and_then(Value::as_object)
        .and_then(|p| p.get("id"))
        .and_then(Value::as_str)
    else {
        return Ok(None);
    };
    if id.is_empty() {
        Ok(None)
    } else {
        Ok(Some(id.to_string()))
    }
}

fn tail_of(file: &mut File, size: u64) -> Result<String> {
    let start = size.saturating_sub(TAIL_BYTES);
    let len = usize::try_from(size - start)
        .map_err(|_| Error::BudgetExceeded("tail length overflow".to_string()))?;
    let bytes = bytes_at(file, start, len)?;
    Ok(sha256_hex(&bytes))
}

/// Captures a bound native Codex rollout anchor before submission.
///
/// Returns `Ok(None)` if the file is empty, non-regular, lacks a trailing newline,
/// has no valid `session_meta` header, or changed concurrently during capture.
/// Returns `Err(...)` on I/O failure or malformed `session_meta` JSON.
pub fn capture_codex_delivery(path: &Path) -> Result<Option<CodexDeliveryAnchor>> {
    if path.as_os_str().is_empty() {
        return Err(Error::InvalidArgument(
            "Codex rollout path must not be empty".to_string(),
        ));
    }
    let mut file = File::open(path).map_err(|e| Error::io(path, e))?;
    let before = file.metadata().map_err(|e| Error::io(path, e))?;
    if !before.is_file() || before.len() == 0 {
        return Ok(None);
    }
    if bytes_at(&mut file, before.len() - 1, 1)?[0] != b'\n' {
        return Ok(None);
    }
    let Some(session) = session_of(&mut file, before.len())? else {
        return Ok(None);
    };
    let tail = tail_of(&mut file, before.len())?;
    let after = file.metadata().map_err(|e| Error::io(path, e))?;
    let named = std::fs::metadata(path).map_err(|e| Error::io(path, e))?;
    if file_identity(&before) != file_identity(&named)
        || before.len() != after.len()
        || mtime_nanos(&before) != mtime_nanos(&after)
        || ctime_nanos(&before) != ctime_nanos(&after)
    {
        return Ok(None);
    }
    Ok(Some(CodexDeliveryAnchor {
        path: path.to_string_lossy().into_owned(),
        file: file_identity(&before),
        session,
        size: before.len(),
        tail,
    }))
}

#[derive(Debug, Clone)]
struct Attempt<T> {
    pane: String,
    text: String,
    anchor: CodexDeliveryAnchor,
    at: i64,
    value: T,
    client_id: String,
}

#[derive(Debug, Clone)]
struct NativeMessage {
    client_id: String,
    start: u64,
    at: i64,
    text: String,
}

fn native_user_message(payload: Option<&Value>, session: &str) -> Option<(String, String)> {
    let obj = payload?.as_object()?;
    if obj.get("type").and_then(Value::as_str) != Some("item_completed") {
        return None;
    }
    if obj.get("thread_id").and_then(Value::as_str) != Some(session) {
        return None;
    }
    let item = obj.get("item")?.as_object()?;
    if item.get("type").and_then(Value::as_str) != Some("UserMessage") {
        return None;
    }
    let id = item.get("id").and_then(Value::as_str)?;
    let client_id = item.get("client_id").and_then(Value::as_str)?;
    if id.is_empty() || client_id.is_empty() {
        return None;
    }
    let content = item.get("content")?.as_array()?;
    if content.is_empty() {
        return None;
    }
    let mut joined = String::new();
    for part in content {
        let part_obj = part.as_object()?;
        if part_obj.get("type").and_then(Value::as_str) != Some("text") {
            return None;
        }
        let text = part_obj.get("text").and_then(Value::as_str)?;
        joined.push_str(text);
    }
    Some((joined, client_id.to_string()))
}

/// Tracks pending Codex sends per pane until reconciled against native `UserMessage`
/// `item_completed` records carrying the matching `client_id`.
#[derive(Debug)]
pub struct CodexDeliveries<T> {
    attempts: Vec<Attempt<T>>,
}

impl<T> Default for CodexDeliveries<T> {
    fn default() -> Self {
        Self::new()
    }
}

impl<T> CodexDeliveries<T> {
    /// Creates an empty delivery tracker.
    #[must_use]
    pub fn new() -> Self {
        Self {
            attempts: Vec::new(),
        }
    }

    /// Drops all pending attempts for `pane`.
    pub fn invalidate(&mut self, pane: &str) {
        self.attempts.retain(|item| item.pane != pane);
    }

    /// Registers a pending delivery attempt if `anchor` is present, `client_id` is non-empty,
    /// and total attempts are below [`MAX_CODEX_DELIVERY_ATTEMPTS`].
    pub fn add(
        &mut self,
        pane: impl Into<String>,
        text: &str,
        anchor: Option<CodexDeliveryAnchor>,
        at: i64,
        value: T,
        client_id: impl Into<String>,
    ) -> bool {
        let Some(anchor) = anchor else {
            return false;
        };
        let client_id = client_id.into();
        if client_id.is_empty() || self.attempts.len() >= MAX_CODEX_DELIVERY_ATTEMPTS {
            return false;
        }
        self.attempts.push(Attempt {
            pane: pane.into(),
            text: normalize_codex_delivery_text(text),
            anchor,
            at,
            value,
            client_id,
        });
        true
    }

    /// Returns references to all pending values for `pane` in insertion order.
    #[must_use]
    pub fn values(&self, pane: &str) -> Vec<&T> {
        self.attempts
            .iter()
            .filter(|item| item.pane == pane)
            .map(|item| &item.value)
            .collect()
    }

    /// Reconciles pending attempts for `pane` against `path`, optionally running `verify_process`
    /// before removing and returning confirmed values.
    pub fn reconcile<F>(
        &mut self,
        pane: &str,
        path: &Path,
        verify_process: Option<F>,
    ) -> Result<Vec<T>>
    where
        F: FnOnce() -> Result<bool>,
    {
        let pane_indices: Vec<usize> = self
            .attempts
            .iter()
            .enumerate()
            .filter_map(|(idx, item)| (item.pane == pane).then_some(idx))
            .collect();
        if pane_indices.is_empty() {
            return Ok(Vec::new());
        }
        if path.as_os_str().is_empty() {
            return Err(Error::InvalidArgument(
                "Codex rollout path must not be empty".to_string(),
            ));
        }

        let path_str = path.to_string_lossy().into_owned();
        let mut file = File::open(path).map_err(|e| Error::io(path, e))?;
        let before = file.metadata().map_err(|e| Error::io(path, e))?;
        let session = match session_of(&mut file, before.len()) {
            Ok(s) => s,
            Err(Error::InvalidFormat(_)) => return Ok(Vec::new()),
            Err(e) => return Err(e),
        };
        let first = pane_indices
            .iter()
            .map(|&idx| self.attempts[idx].anchor.size)
            .min()
            .unwrap_or(0);

        let Some(session_val) = session else {
            self.invalidate(pane);
            return Ok(Vec::new());
        };
        if before.len() < first || before.len() - first > MAX_CODEX_DELIVERY_BYTES {
            self.invalidate(pane);
            return Ok(Vec::new());
        }

        let before_file_id = file_identity(&before);
        for &idx in &pane_indices {
            let anchor = &self.attempts[idx].anchor;
            if anchor.path != path_str
                || anchor.file != before_file_id
                || anchor.session != session_val
                || before.len() < anchor.size
                || anchor.tail != tail_of(&mut file, anchor.size)?
            {
                self.invalidate(pane);
                return Ok(Vec::new());
            }
        }

        let span = usize::try_from(before.len() - first)
            .map_err(|_| Error::BudgetExceeded("Codex delivery span overflow".to_string()))?;
        let bytes = bytes_at(&mut file, first, span)?;
        let mut records: Vec<NativeMessage> = Vec::new();
        let mut offset = 0_usize;
        let mut lines = 0_usize;

        while let Some(rel) = bytes[offset..].iter().position(|&b| b == b'\n') {
            lines += 1;
            if lines > MAX_CODEX_DELIVERY_RECORDS {
                self.invalidate(pane);
                return Ok(Vec::new());
            }
            let end = offset + rel;
            let start = first + u64::try_from(offset).unwrap_or(0);
            let line = String::from_utf8_lossy(&bytes[offset..end]);
            let entry: Value = match serde_json::from_str(&line) {
                Ok(v) => v,
                Err(_) => return Ok(Vec::new()),
            };
            offset = end + 1;

            let Some(obj) = entry.as_object() else {
                continue;
            };
            if obj.get("type").and_then(Value::as_str) != Some("event_msg") {
                continue;
            }
            let Some((text, client_id)) = native_user_message(obj.get("payload"), &session_val)
            else {
                continue;
            };
            let Some(ts_str) = obj.get("timestamp").and_then(Value::as_str) else {
                continue;
            };
            if let Some(at) = parse_iso_timestamp_ms(ts_str) {
                records.push(NativeMessage {
                    client_id,
                    start,
                    at,
                    text: normalize_codex_delivery_text(&text),
                });
            }
        }

        let after = file.metadata().map_err(|e| Error::io(path, e))?;
        let named = std::fs::metadata(path).map_err(|e| Error::io(path, e))?;
        if file_identity(&before) != file_identity(&named)
            || before.len() != after.len()
            || mtime_nanos(&before) != mtime_nanos(&after)
            || ctime_nanos(&before) != ctime_nanos(&after)
        {
            return Ok(Vec::new());
        }

        for &idx in &pane_indices {
            let anchor = &self.attempts[idx].anchor;
            if anchor.tail != tail_of(&mut file, anchor.size)? {
                self.invalidate(pane);
                return Ok(Vec::new());
            }
        }

        let matching_indices: Vec<usize> = pane_indices
            .into_iter()
            .filter(|&idx| {
                let item = &self.attempts[idx];
                let same: Vec<&NativeMessage> = records
                    .iter()
                    .filter(|rec| {
                        rec.client_id == item.client_id
                            && rec.start >= item.anchor.size
                            && rec.at >= item.at
                    })
                    .collect();
                same.len() == 1 && same[0].text == item.text
            })
            .collect();

        if matching_indices.is_empty() {
            return Ok(Vec::new());
        }
        if let Some(verify) = verify_process
            && !verify()?
        {
            return Ok(Vec::new());
        }

        let mut confirmed = Vec::with_capacity(matching_indices.len());
        // Remove in reverse index order so earlier indices remain valid, then reverse back to FIFO.
        for &idx in matching_indices.iter().rev() {
            confirmed.push(self.attempts.remove(idx).value);
        }
        confirmed.reverse();
        Ok(confirmed)
    }
}
