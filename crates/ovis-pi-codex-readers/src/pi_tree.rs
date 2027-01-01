//! 1:1 Rust port of Ovis `server/pi-tree.ts`.
//!
//! Pi's session file is an append-only entry tree linked by `id`/`parentId`.
//! The active conversation is the path from the last entry written back to its root;
//! entries on abandoned side branches remain in the file unread.

use std::collections::{HashMap, HashSet};
use std::fs::File;
use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};

use indexmap::IndexMap;
use serde::{Deserialize, Serialize};

use crate::error::{Error, Result};
use crate::js_blank::js_trim;
use crate::time_util::{FileIdentity, file_identity, open_nonblock, utf16_len};

/// Maximum number of indexed entries per Pi transcript file.
pub const MAX_PI_INDEX_ENTRIES: usize = 100_000;
/// Maximum byte length of a single Pi JSONL record (excluding the trailing LF).
pub const MAX_PI_ENTRY_BYTES: usize = 16 * 1024 * 1024;
/// Maximum estimated metadata bytes retained across cached Pi indexes.
pub const MAX_PI_INDEX_METADATA_BYTES: usize = 32 * 1024 * 1024;
/// Public alias matching `PI_INDEX_CACHE_BYTES`.
pub const PI_INDEX_CACHE_BYTES: usize = MAX_PI_INDEX_METADATA_BYTES;
/// Maximum number of Pi index files kept in cache.
pub const PI_INDEX_CACHE_FILES: usize = 4;

const INDEX_CHUNK_BYTES: usize = 4 * 1024 * 1024;
const TAIL_CHECK_BYTES: u64 = 64;

/// Contiguous byte range `[start, end)` in a Pi transcript belonging to the active branch.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct TranscriptSegment {
    /// Inclusive byte offset where the segment begins.
    pub start: u64,
    /// Exclusive byte offset where the segment ends.
    pub end: u64,
}

/// Indexed metadata for a single Pi JSONL entry.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PiEntry {
    /// Unique entry identifier.
    pub id: String,
    /// Parent entry identifier, if any.
    pub parent: Option<String>,
    /// Inclusive byte offset in the file.
    pub start: u64,
    /// Exclusive byte offset in the file (after `\n`).
    pub end: u64,
    /// Entry `type` field (`"message"`, `"session"`, `"branch_summary"`, etc.).
    pub entry_type: String,
    /// `message.role` if `message` is an object with a string `role`, else empty.
    pub role: String,
    /// Summary text when `entry_type == "branch_summary"` and `summary` is a string.
    pub summary: Option<String>,
}

/// Incremental in-memory index of a Pi session JSONL tree.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PiIndex {
    /// File identity (`"{dev}:{ino}"`).
    pub file: String,
    /// Estimated retained metadata bytes for cache budgeting.
    pub retained_bytes: usize,
    /// All indexed entries in file order.
    pub entries: Vec<PiEntry>,
    /// Mapping from parent entry id to indices of child entries in `entries`.
    pub children: IndexMap<String, Vec<usize>>,
    /// Byte offset up to which the file has been scanned.
    pub scanned: u64,
    /// Up to 64 raw bytes immediately preceding `scanned`.
    pub tail: Vec<u8>,
}

/// A single raw JSONL record read from the active Pi branch along with its byte range.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PiBranchRecordRange {
    /// Raw record string (including trailing newline).
    pub line: String,
    /// Inclusive byte offset.
    pub start: u64,
    /// Exclusive byte offset.
    pub end: u64,
}

/// Diagnostic cache usage summary.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct PiIndexCacheUsage {
    /// Number of cached files.
    pub files: usize,
    /// Total estimated metadata bytes across all cached files.
    pub estimated_bytes: usize,
}

/// Summary of abandoned turns and branches off the active Pi path.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PiAbandonedTurns {
    /// Number of abandoned user/assistant message turns inside abandoned branches.
    pub count: usize,
    /// Number of abandoned branch heads.
    pub branches: usize,
    /// Newest non-blank `branch_summary` on the live path, if any.
    pub summary: Option<String>,
}

/// Optional map of authorized `(path -> FileIdentity)` bindings, mirroring `readBound`/`openBound`.
pub type BoundFiles = HashMap<PathBuf, FileIdentity>;

fn open_bound(path: &Path, bound: Option<&BoundFiles>) -> Result<File> {
    let file = open_nonblock(path).map_err(|e| Error::io(path, e))?;
    if let Some(bound_map) = bound
        && let Some(&expected) = bound_map.get(path)
    {
        let meta = file.metadata().map_err(|e| Error::io(path, e))?;
        let actual = FileIdentity::from_metadata(&meta);
        if actual != expected {
            return Err(Error::ReadPending(
                "The conversation could not be read; try again shortly.".to_string(),
            ));
        }
    }
    Ok(file)
}

fn index_entry(line: &str, start: u64, end: u64) -> Result<Option<PiEntry>> {
    if !line.contains("\"id\"") {
        return Ok(None);
    }
    let Ok(val) = serde_json::from_str::<serde_json::Value>(line) else {
        return Ok(None);
    };
    let Some(obj) = val.as_object() else {
        return Ok(None);
    };
    let Some(id) = obj.get("id").and_then(serde_json::Value::as_str) else {
        return Ok(None);
    };
    if id.is_empty() {
        return Ok(None);
    }
    let parent_raw = obj.get("parentId").and_then(serde_json::Value::as_str);
    if utf16_len(id) > 256 || parent_raw.is_some_and(|p| utf16_len(p) > 256) {
        return Err(Error::InvalidFormat(
            "Pi entry identity exceeds limit".to_string(),
        ));
    }
    let entry_type = obj
        .get("type")
        .and_then(serde_json::Value::as_str)
        .unwrap_or("");
    let role = obj
        .get("message")
        .and_then(serde_json::Value::as_object)
        .and_then(|m| m.get("role"))
        .and_then(serde_json::Value::as_str)
        .unwrap_or("");
    if utf16_len(entry_type) > 64 || utf16_len(role) > 64 {
        return Err(Error::InvalidFormat(
            "Pi entry metadata exceeds limit".to_string(),
        ));
    }
    let parent = parent_raw.filter(|p| !p.is_empty()).map(str::to_string);
    let summary = if entry_type == "branch_summary" {
        obj.get("summary")
            .and_then(serde_json::Value::as_str)
            .map(str::to_string)
    } else {
        None
    };
    Ok(Some(PiEntry {
        id: id.to_string(),
        parent,
        start,
        end,
        entry_type: entry_type.to_string(),
        role: role.to_string(),
        summary,
    }))
}

fn read_before(
    path: &Path,
    offset: u64,
    bytes: u64,
    bound: Option<&BoundFiles>,
) -> Result<Vec<u8>> {
    let from = offset.saturating_sub(bytes);
    if from >= offset {
        return Ok(Vec::new());
    }
    let want = usize::try_from(offset - from)
        .map_err(|_| Error::InvalidArgument("tail read length overflow".to_string()))?;
    let mut file = open_bound(path, bound)?;
    file.seek(SeekFrom::Start(from))
        .map_err(|e| Error::io(path, e))?;
    let mut buf = vec![0_u8; want];
    let got = read_some(&mut file, &mut buf).map_err(|e| Error::io(path, e))?;
    buf.truncate(got);
    Ok(buf)
}

fn read_some(file: &mut File, buf: &mut [u8]) -> std::io::Result<usize> {
    let mut total = 0;
    while total < buf.len() {
        let n = file.read(&mut buf[total..])?;
        if n == 0 {
            break;
        }
        total += n;
    }
    Ok(total)
}

fn add_entry(index: &mut PiIndex, entry: PiEntry) -> Result<()> {
    if index.entries.len() >= MAX_PI_INDEX_ENTRIES {
        return Err(Error::BudgetExceeded(
            "Pi index entry limit reached".to_string(),
        ));
    }
    let meta_bytes = 192
        + 2 * (utf16_len(&entry.id)
            + entry.parent.as_deref().map_or(0, utf16_len)
            + utf16_len(&entry.entry_type)
            + utf16_len(&entry.role)
            + entry.summary.as_deref().map_or(0, utf16_len));
    index.retained_bytes = index.retained_bytes.saturating_add(meta_bytes);
    if index.retained_bytes > MAX_PI_INDEX_METADATA_BYTES {
        return Err(Error::BudgetExceeded(
            "Pi index metadata budget reached".to_string(),
        ));
    }
    let idx = index.entries.len();
    let parent = entry.parent.clone();
    index.entries.push(entry);
    if let Some(parent_id) = parent {
        index.children.entry(parent_id).or_default().push(idx);
    }
    Ok(())
}

fn extend_index(
    index: &mut PiIndex,
    path: &Path,
    size: u64,
    bound: Option<&BoundFiles>,
) -> Result<()> {
    if index.scanned >= size {
        return Ok(());
    }
    let mut file = open_bound(path, bound)?;
    let mut end = index.scanned;
    let mut carry: Vec<u8> = Vec::new();
    let mut open: Vec<Vec<u8>> = Vec::new();
    let mut open_len: usize = 0;

    while end < size {
        let remaining = usize::try_from(size - end).unwrap_or(INDEX_CHUNK_BYTES);
        let want = remaining.min(INDEX_CHUNK_BYTES);
        let mut chunk = vec![0_u8; want];
        file.seek(SeekFrom::Start(end))
            .map_err(|e| Error::io(path, e))?;
        let got = file.read(&mut chunk).map_err(|e| Error::io(path, e))?;
        if got == 0 {
            break;
        }
        chunk.truncate(got);

        if !chunk.contains(&b'\n') {
            open_len = open_len.saturating_add(chunk.len());
            open.push(chunk);
            if carry.len().saturating_add(open_len) > MAX_PI_ENTRY_BYTES {
                return Err(Error::BudgetExceeded(
                    "Pi record exceeds read limit".to_string(),
                ));
            }
            end += u64::try_from(got).unwrap_or(0);
            continue;
        }

        let held = open_len;
        let carry_len = carry.len();
        let mut bytes = Vec::with_capacity(carry_len + held + chunk.len());
        bytes.extend_from_slice(&carry);
        for part in open.drain(..) {
            bytes.extend_from_slice(&part);
        }
        open_len = 0;
        bytes.extend_from_slice(&chunk);

        let base = end.saturating_sub(u64::try_from(held + carry_len).unwrap_or(0));
        let mut offset = 0_usize;
        while let Some(rel) = bytes[offset..].iter().position(|&b| b == b'\n') {
            let newline = offset + rel;
            if newline - offset > MAX_PI_ENTRY_BYTES {
                return Err(Error::BudgetExceeded(
                    "Pi record exceeds read limit".to_string(),
                ));
            }
            let line = String::from_utf8_lossy(&bytes[offset..newline]);
            let entry_start = base + u64::try_from(offset).unwrap_or(0);
            let entry_end = base + u64::try_from(newline + 1).unwrap_or(0);
            if let Some(entry) = index_entry(&line, entry_start, entry_end)? {
                add_entry(index, entry)?;
            }
            offset = newline + 1;
        }
        carry = bytes[offset..].to_vec();
        if carry.len() > MAX_PI_ENTRY_BYTES {
            return Err(Error::BudgetExceeded(
                "Pi record exceeds read limit".to_string(),
            ));
        }
        end += u64::try_from(got).unwrap_or(0);
    }

    let trailing = u64::try_from(carry.len().saturating_add(open_len)).unwrap_or(0);
    index.scanned = end.saturating_sub(trailing);
    drop(file);
    index.tail = read_before(path, index.scanned, TAIL_CHECK_BYTES, bound)?;
    Ok(())
}

/// Stateful cache of Pi session tree indexes, preserving LRU eviction order
/// (`PI_INDEX_CACHE_FILES` / `PI_INDEX_CACHE_BYTES`).
#[derive(Debug, Default)]
pub struct PiIndexCache {
    indexes: IndexMap<PathBuf, PiIndex>,
}

impl PiIndexCache {
    /// Creates an empty Pi index cache.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Indexes or incrementally extends the cached index for `path`.
    ///
    /// Returns strongly typed errors on I/O failure, invalid format, budget exhaustion,
    /// or bound-file mismatch ([`Error::ReadPending`]).
    pub fn entry_index(&mut self, path: &Path, bound: Option<&BoundFiles>) -> Result<&PiIndex> {
        if path.as_os_str().is_empty() {
            return Err(Error::InvalidArgument(
                "Pi transcript path must not be empty".to_string(),
            ));
        }
        let stat = std::fs::metadata(path).map_err(|e| Error::io(path, e))?;
        let size = stat.len();
        let file = file_identity(&stat);

        // Remove before updating so a failed extension never leaves a partially indexed graph cached.
        let cached = self.indexes.shift_remove(path);

        let reusable = match &cached {
            Some(c) if c.file == file && c.scanned <= size => {
                let tail = read_before(path, c.scanned, TAIL_CHECK_BYTES, bound)?;
                tail == c.tail
            }
            _ => false,
        };

        let mut fresh = if reusable {
            match cached {
                Some(c) => c,
                None => PiIndex {
                    file,
                    retained_bytes: 0,
                    entries: Vec::new(),
                    children: IndexMap::new(),
                    scanned: 0,
                    tail: Vec::new(),
                },
            }
        } else {
            PiIndex {
                file,
                retained_bytes: 0,
                entries: Vec::new(),
                children: IndexMap::new(),
                scanned: 0,
                tail: Vec::new(),
            }
        };

        extend_index(&mut fresh, path, size, bound)?;

        let path_buf = path.to_path_buf();
        self.indexes.insert(path_buf.clone(), fresh);

        let mut total: usize = self.indexes.values().map(|item| item.retained_bytes).sum();
        let keys: Vec<PathBuf> = self.indexes.keys().cloned().collect();
        for other in keys {
            if self.indexes.len() <= PI_INDEX_CACHE_FILES && total <= PI_INDEX_CACHE_BYTES {
                break;
            }
            if other == path_buf {
                break;
            }
            if let Some(removed) = self.indexes.shift_remove(&other) {
                total = total.saturating_sub(removed.retained_bytes);
            }
        }

        self.indexes.get(&path_buf).ok_or_else(|| {
            Error::InvalidFormat("Pi index unexpectedly absent after insertion".to_string())
        })
    }

    /// Removes a single path from the cache.
    pub fn forget(&mut self, path: &Path) {
        self.indexes.shift_remove(path);
    }

    /// Clears all cached indexes.
    pub fn forget_all(&mut self) {
        self.indexes.clear();
    }

    /// Returns diagnostic metadata cache usage.
    #[must_use]
    pub fn usage(&self) -> PiIndexCacheUsage {
        PiIndexCacheUsage {
            files: self.indexes.len(),
            estimated_bytes: self.indexes.values().map(|item| item.retained_bytes).sum(),
        }
    }

    /// Computes coalesced byte segments of the active branch ending at the last entry.
    ///
    /// Returns `Ok(None)` when the file has no indexed entries or the last entry extends past `size`.
    pub fn branch_segments(
        &mut self,
        path: &Path,
        size: u64,
        bound: Option<&BoundFiles>,
    ) -> Result<Option<Vec<TranscriptSegment>>> {
        let index = self.entry_index(path, bound)?;
        if index.entries.is_empty() {
            return Ok(None);
        }
        let Some(leaf) = index.entries.last() else {
            return Ok(None);
        };
        if leaf.end > size {
            return Ok(None);
        }

        let mut by_id: HashMap<&str, usize> = HashMap::with_capacity(index.entries.len());
        for (idx, entry) in index.entries.iter().enumerate() {
            by_id.insert(entry.id.as_str(), idx);
        }

        let mut chain: Vec<usize> = Vec::new();
        let mut seen: HashSet<&str> = HashSet::new();
        let mut next: Option<usize> = Some(index.entries.len() - 1);
        while let Some(idx) = next {
            let entry = &index.entries[idx];
            if !seen.insert(entry.id.as_str()) {
                break;
            }
            chain.push(idx);
            next = entry
                .parent
                .as_deref()
                .and_then(|parent_id| by_id.get(parent_id).copied());
        }

        chain.reverse();
        let mut segments: Vec<TranscriptSegment> = Vec::new();
        for idx in chain {
            let entry = &index.entries[idx];
            if let Some(last) = segments.last_mut()
                && last.end == entry.start
            {
                last.end = entry.end;
            } else {
                segments.push(TranscriptSegment {
                    start: entry.start,
                    end: entry.end,
                });
            }
        }
        Ok(Some(segments))
    }

    /// Reads every record on the active branch along with its `[start, end)` byte range.
    pub fn branch_record_ranges(
        &mut self,
        path: &Path,
        size: u64,
        bound: Option<&BoundFiles>,
    ) -> Result<Vec<PiBranchRecordRange>> {
        let Some(segments) = self.branch_segments(path, size, bound)? else {
            return Ok(Vec::new());
        };
        let index = self.entry_index(path, bound)?;
        if index.entries.last().map_or(0, |e| e.end) > size {
            return Ok(Vec::new());
        }
        let entries_snapshot: Vec<(u64, u64)> =
            index.entries.iter().map(|e| (e.start, e.end)).collect();

        let mut file = open_bound(path, bound)?;
        let mut out = Vec::new();
        for segment in segments {
            let mut low = 0_usize;
            let mut high = entries_snapshot.len();
            while low < high {
                let mid = (low + high) >> 1;
                if entries_snapshot[mid].0 < segment.start {
                    low = mid + 1;
                } else {
                    high = mid;
                }
            }
            for &(entry_start, entry_end) in &entries_snapshot[low..] {
                if entry_end > segment.end {
                    break;
                }
                let length = usize::try_from(entry_end.saturating_sub(entry_start))
                    .map_err(|_| Error::BudgetExceeded("Pi record length overflow".to_string()))?;
                if length > MAX_PI_ENTRY_BYTES + 1 {
                    return Ok(out);
                }
                let mut buf = vec![0_u8; length];
                file.seek(SeekFrom::Start(entry_start))
                    .map_err(|e| Error::io(path, e))?;
                let got = read_some(&mut file, &mut buf).map_err(|e| Error::io(path, e))?;
                if got != length {
                    return Ok(out);
                }
                out.push(PiBranchRecordRange {
                    line: String::from_utf8_lossy(&buf).into_owned(),
                    start: entry_start,
                    end: entry_end,
                });
            }
        }
        Ok(out)
    }

    /// Reads raw JSONL record strings on the active branch.
    pub fn branch_records(
        &mut self,
        path: &Path,
        size: u64,
        bound: Option<&BoundFiles>,
    ) -> Result<Vec<String>> {
        Ok(self
            .branch_record_ranges(path, size, bound)?
            .into_iter()
            .map(|r| r.line)
            .collect())
    }

    /// Counts abandoned turns and branches off the active Pi path, and extracts the newest
    /// non-blank `branch_summary` on the live path.
    pub fn abandoned_turns(
        &mut self,
        path: &Path,
        size: u64,
        bound: Option<&BoundFiles>,
    ) -> Result<Option<PiAbandonedTurns>> {
        let index = self.entry_index(path, bound)?;
        if index.entries.is_empty() {
            return Ok(None);
        }
        let Some(leaf) = index.entries.last() else {
            return Ok(None);
        };
        if leaf.end > size {
            return Ok(None);
        }

        let mut by_id: HashMap<&str, usize> = HashMap::with_capacity(index.entries.len());
        for (idx, entry) in index.entries.iter().enumerate() {
            by_id.insert(entry.id.as_str(), idx);
        }

        let mut live: IndexMap<&str, ()> = IndexMap::new();
        let mut next: Option<usize> = Some(index.entries.len() - 1);
        while let Some(idx) = next {
            let entry = &index.entries[idx];
            if live.contains_key(entry.id.as_str()) {
                break;
            }
            live.insert(entry.id.as_str(), ());
            next = entry
                .parent
                .as_deref()
                .and_then(|parent_id| by_id.get(parent_id).copied());
        }

        let mut heads: Vec<usize> = Vec::new();
        let mut head_ids: HashSet<&str> = HashSet::new();

        for &id in live.keys() {
            let mut left: IndexMap<&str, usize> = IndexMap::new();
            if let Some(child_indices) = index.children.get(id) {
                for &child_idx in child_indices {
                    let child = &index.entries[child_idx];
                    if !live.contains_key(child.id.as_str())
                        && !left.contains_key(child.id.as_str())
                    {
                        left.insert(child.id.as_str(), child_idx);
                    }
                }
            }
            for (child_id, child_idx) in left {
                heads.push(child_idx);
                head_ids.insert(child_id);
            }
        }

        for (idx, entry) in index.entries.iter().enumerate() {
            let is_root_head = entry.parent.is_none()
                && entry.entry_type != "session"
                && !live.contains_key(entry.id.as_str())
                && index
                    .children
                    .get(entry.id.as_str())
                    .is_some_and(|children| {
                        children
                            .iter()
                            .any(|&c_idx| !live.contains_key(index.entries[c_idx].id.as_str()))
                    });
            if is_root_head && head_ids.insert(entry.id.as_str()) {
                heads.push(idx);
            }
        }

        let branches = heads.len();
        let mut count = 0_usize;
        if branches > 0 {
            let mut owned: HashSet<&str> = HashSet::new();
            let mut counted: HashSet<&str> = HashSet::new();
            for entry in &index.entries {
                let is_owned = head_ids.contains(entry.id.as_str())
                    || entry.parent.as_deref().is_some_and(|p| owned.contains(p));
                if !is_owned {
                    continue;
                }
                owned.insert(entry.id.as_str());
                if entry.entry_type != "message" || counted.contains(entry.id.as_str()) {
                    continue;
                }
                if entry.role != "user" && entry.role != "assistant" {
                    continue;
                }
                counted.insert(entry.id.as_str());
                count += 1;
            }
        }

        let mut summary: Option<String> = None;
        for entry in &index.entries {
            if entry.entry_type != "branch_summary" || !live.contains_key(entry.id.as_str()) {
                continue;
            }
            if let Some(text) = entry.summary.as_deref()
                && !js_trim(text).is_empty()
            {
                summary = Some(text.to_string());
            }
        }

        Ok(Some(PiAbandonedTurns {
            count,
            branches,
            summary,
        }))
    }
}
