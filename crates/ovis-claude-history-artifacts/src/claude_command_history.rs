//! Port of `server/claude-command-history.ts`.
//!
//! Incremental, verifiable command-completion history scanner for Claude Code JSONL transcripts.
//! Supports injectable clocks, readers, and vouch I/O for deterministic testing with zero
//! network, zero child processes, and zero unsafe code.

use std::collections::{HashMap, HashSet, VecDeque};
use std::fs::File;
use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Instant, SystemTime, UNIX_EPOCH};

use indexmap::IndexMap;
use serde::{Deserialize, Serialize};
use thiserror::Error;

use crate::stubs::{
    CommandEnd, CommandStatus, command_terminals, digest64, plain, posix_basename_strip_ext,
};

pub const MAX_SESSIONS: usize = 16;
pub const MAX_ENDS: usize = 5000;
pub const CHUNK: usize = 1024 * 1024;
pub const SLICE_MS: f64 = 4.0;
pub const READ_MS: f64 = 10_000.0;
pub const CHECK_INTERVAL_MS: f64 = 5_000.0;
pub const RACY_MS: f64 = 3_000.0;
pub const RETRY_MAX_MS: f64 = 30_000.0;
pub const MAX_FAILURES: u32 = 5;
pub const VOUCH_BYTES: u64 = 4 * 1024 * 1024;
pub const VOUCH_GAP: u64 = 64 * 1024;
pub const STALL_MS: f64 = 50.0;

const MARKERS: [&[u8]; 3] = [b"<task-notification>", b"\"task_id\"", b"\"shell_id\""];

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct HistoryVersion {
    pub id: String,
    pub size: u64,
    pub mtime_ms: f64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HistoryEnd {
    pub id: String,
    pub at: i64,
    pub status: CommandStatus,
    pub call: Option<String>,
    pub from: u64,
    pub to: u64,
    pub digest: u64,
}

impl HistoryEnd {
    #[must_use]
    pub fn from_command_end(end: CommandEnd, from: u64, to: u64, digest: u64) -> Self {
        Self {
            id: end.id,
            at: end.at,
            status: end.status,
            call: end.call,
            from,
            to,
            digest,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct HistoryEvidence {
    pub version: HistoryVersion,
    pub through: u64,
    pub complete: bool,
    pub ends: Vec<HistoryEnd>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct HistorySize {
    pub waiting: usize,
    pub sessions: usize,
    pub draining: bool,
    pub timers: usize,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReaderSize {
    pub active: usize,
    pub waiting: usize,
    pub paths: usize,
}

#[derive(Debug, Error, Clone, PartialEq, Eq)]
pub enum HistoryError {
    #[error("the transcript reader is busy")]
    TranscriptBusy,
    #[error("io error: {0}")]
    Io(String),
}

// ---------------------------------------------------------------------------
// Injectable Clock, VouchIo, and HistoryReader
// ---------------------------------------------------------------------------

pub trait Clock: Send + Sync {
    /// Wall clock in milliseconds (equivalent to `Date.now()`).
    fn now_ms(&self) -> f64;
    /// Monotonic clock in milliseconds (equivalent to `performance.now()`).
    fn perf_ms(&self) -> f64;
}

#[derive(Debug)]
pub struct SystemClock {
    origin: Instant,
}

impl Default for SystemClock {
    fn default() -> Self {
        Self::new()
    }
}

impl SystemClock {
    #[must_use]
    pub fn new() -> Self {
        Self {
            origin: Instant::now(),
        }
    }
}

impl Clock for SystemClock {
    fn now_ms(&self) -> f64 {
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0.0, |d| d.as_secs_f64() * 1000.0)
    }

    fn perf_ms(&self) -> f64 {
        self.origin.elapsed().as_secs_f64() * 1000.0
    }
}

/// Injectable filesystem read interface for `vouch_lines` (allows tests to count exact reads/bytes).
pub trait VouchIo: Send + Sync {
    fn open_and_vouch(
        &self,
        path: &Path,
        expected_id: &str,
        runs: &[(u64, u64)],
    ) -> Option<Vec<Vec<u8>>>;
}

#[derive(Debug, Default)]
pub struct FsVouchIo;

impl VouchIo for FsVouchIo {
    fn open_and_vouch(
        &self,
        path: &Path,
        expected_id: &str,
        runs: &[(u64, u64)],
    ) -> Option<Vec<Vec<u8>>> {
        let mut file = File::open(path).ok()?;
        let before = version_from_meta(&file.metadata().ok()?)?;
        if before.id != expected_id {
            return None;
        }
        let mut chunks = Vec::with_capacity(runs.len());
        for &(from, to) in runs {
            let len = usize::try_from(to.saturating_sub(from)).ok()?;
            file.seek(SeekFrom::Start(from)).ok()?;
            let mut buf = vec![0u8; len];
            let mut got = 0usize;
            while got < len {
                match file.read(&mut buf[got..]) {
                    Ok(0) => break,
                    Ok(n) => got += n,
                    Err(_) => return None,
                }
            }
            buf.truncate(got);
            chunks.push(buf);
        }
        let after = version_from_meta(&file.metadata().ok()?)?;
        let now = history_version(path)?;
        if after.size != before.size
            || after.mtime_ms != before.mtime_ms
            || now.id != expected_id
            || now.size != before.size
            || now.mtime_ms != before.mtime_ms
        {
            return None;
        }
        Some(chunks)
    }
}

/// Handle to an open transcript lease inside `HistoryReader`.
pub trait TranscriptFileHandle {
    fn initial(&self) -> HistoryVersion;
    fn deadline_ms(&self) -> f64;
    fn stat(&mut self) -> Result<HistoryVersion, HistoryError>;
    fn window(&mut self, position: u64, length: usize) -> Result<Vec<u8>, HistoryError>;
    fn ahead(&mut self, _position: u64, _length: usize) {}
    fn waited(&self) -> bool {
        false
    }
}

/// Injectable transcript reader abstraction (corresponds to `transcriptReader` in TS).
pub trait HistoryReader: Send + Sync {
    fn capacity(&self) -> usize {
        2
    }
    fn size(&self) -> ReaderSize {
        ReaderSize {
            active: 0,
            waiting: 0,
            paths: 0,
        }
    }
    fn open_lease(
        &self,
        path: &Path,
        budget_ms: f64,
        now_ms: f64,
    ) -> Result<Box<dyn TranscriptFileHandle>, HistoryError>;
}

pub struct FsTranscriptHandle {
    file: File,
    initial: HistoryVersion,
    deadline: f64,
}

impl TranscriptFileHandle for FsTranscriptHandle {
    fn initial(&self) -> HistoryVersion {
        self.initial.clone()
    }

    fn deadline_ms(&self) -> f64 {
        self.deadline
    }

    fn stat(&mut self) -> Result<HistoryVersion, HistoryError> {
        let meta = self
            .file
            .metadata()
            .map_err(|e| HistoryError::Io(e.to_string()))?;
        version_from_meta(&meta).ok_or_else(|| HistoryError::Io("not a regular file".to_owned()))
    }

    fn window(&mut self, position: u64, length: usize) -> Result<Vec<u8>, HistoryError> {
        self.file
            .seek(SeekFrom::Start(position))
            .map_err(|e| HistoryError::Io(e.to_string()))?;
        let mut buf = vec![0u8; length];
        let mut got = 0usize;
        while got < length {
            match self.file.read(&mut buf[got..]) {
                Ok(0) => break,
                Ok(n) => got += n,
                Err(e) => return Err(HistoryError::Io(e.to_string())),
            }
        }
        buf.truncate(got);
        Ok(buf)
    }
}

#[derive(Debug)]
pub struct FsTranscriptReader {
    capacity: usize,
    active: AtomicUsize,
}

impl Default for FsTranscriptReader {
    fn default() -> Self {
        Self::new(2)
    }
}

impl FsTranscriptReader {
    #[must_use]
    pub fn new(capacity: usize) -> Self {
        Self {
            capacity,
            active: AtomicUsize::new(0),
        }
    }
}

impl HistoryReader for FsTranscriptReader {
    fn capacity(&self) -> usize {
        self.capacity
    }

    fn size(&self) -> ReaderSize {
        ReaderSize {
            active: self.active.load(Ordering::Relaxed),
            waiting: 0,
            paths: 0,
        }
    }

    fn open_lease(
        &self,
        path: &Path,
        budget_ms: f64,
        now_ms: f64,
    ) -> Result<Box<dyn TranscriptFileHandle>, HistoryError> {
        let link_meta =
            std::fs::symlink_metadata(path).map_err(|e| HistoryError::Io(e.to_string()))?;
        if !link_meta.file_type().is_file() {
            return Err(HistoryError::Io("not a regular file".to_owned()));
        }
        let file = File::open(path).map_err(|e| HistoryError::Io(e.to_string()))?;
        let meta = file
            .metadata()
            .map_err(|e| HistoryError::Io(e.to_string()))?;
        let initial = version_from_meta(&meta)
            .ok_or_else(|| HistoryError::Io("not a regular file".to_owned()))?;
        Ok(Box::new(FsTranscriptHandle {
            file,
            initial,
            deadline: now_ms + budget_ms,
        }))
    }
}

// ---------------------------------------------------------------------------
// Version and Vouching Helpers
// ---------------------------------------------------------------------------

#[cfg(unix)]
fn version_from_meta(meta: &std::fs::Metadata) -> Option<HistoryVersion> {
    use std::os::unix::fs::MetadataExt;
    if !meta.file_type().is_file() {
        return None;
    }
    let mtime_ms = (meta.mtime() as f64) * 1000.0 + (meta.mtime_nsec() as f64) / 1_000_000.0;
    Some(HistoryVersion {
        id: format!("{}:{}", meta.dev(), meta.ino()),
        size: meta.len(),
        mtime_ms,
    })
}

#[cfg(not(unix))]
fn version_from_meta(meta: &std::fs::Metadata) -> Option<HistoryVersion> {
    if !meta.file_type().is_file() {
        return None;
    }
    let mtime_ms = meta
        .modified()
        .ok()
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map_or(0.0, |d| d.as_secs_f64() * 1000.0);
    Some(HistoryVersion {
        id: format!("0:{}", meta.len()),
        size: meta.len(),
        mtime_ms,
    })
}

/// Port of `claude-command-history.ts:historyVersion`.
#[must_use]
pub fn history_version(path: &Path) -> Option<HistoryVersion> {
    let p = plain(path, None)?;
    Some(HistoryVersion {
        id: p.id,
        size: p.size,
        mtime_ms: p.mtime_ms,
    })
}

/// Port of `claude-command-history.ts:sameHistory`.
#[must_use]
pub fn same_history(older: &HistoryVersion, newer: &HistoryVersion) -> bool {
    older.id == newer.id
        && newer.size >= older.size
        && (newer.size != older.size || newer.mtime_ms == older.mtime_ms)
}

fn same_version(a: &HistoryVersion, b: &HistoryVersion) -> bool {
    a.id == b.id && a.size == b.size && a.mtime_ms == b.mtime_ms
}

enum VouchOutcome {
    Ok(Vec<HistoryEnd>),
    Rewritten,
    Failed,
}

/// Port of `claude-command-history.ts:vouchedEnds`.
#[must_use]
pub fn vouched_ends(path: &Path, id: &str, ends: &[HistoryEnd]) -> Option<Vec<HistoryEnd>> {
    match vouch_lines(&FsVouchIo, path, id, ends) {
        VouchOutcome::Ok(told) if told.len() == ends.len() => Some(told),
        _ => None,
    }
}

fn vouch_lines(io: &dyn VouchIo, path: &Path, id: &str, ends: &[HistoryEnd]) -> VouchOutcome {
    if ends.is_empty() {
        return VouchOutcome::Ok(Vec::new());
    }
    let mut by_line: HashMap<u64, &HistoryEnd> = HashMap::new();
    for end in ends {
        by_line.insert(end.from, end);
    }
    let mut newest: Vec<&HistoryEnd> = by_line.into_values().collect();
    newest.sort_by(|a, b| b.from.cmp(&a.from));

    struct Run<'a> {
        from: u64,
        to: u64,
        lines: Vec<&'a HistoryEnd>,
    }

    let mut runs: Vec<Run<'_>> = Vec::new();
    let mut kept = 0usize;
    let mut bytes = 0u64;
    for line in &newest {
        let joins = runs.last().is_some_and(|run| {
            run.from.saturating_sub(line.to) <= VOUCH_GAP
                && run.to.saturating_sub(line.from) <= CHUNK as u64
        });
        let cost = if joins {
            runs.last().map_or(0, |run| run.from - line.from)
        } else {
            line.to.saturating_sub(line.from)
        };
        if bytes.saturating_add(cost) > VOUCH_BYTES {
            break;
        }
        bytes = bytes.saturating_add(cost);
        if joins {
            if let Some(run) = runs.last_mut() {
                run.from = line.from;
                run.lines.push(line);
            }
        } else {
            runs.push(Run {
                from: line.from,
                to: line.to,
                lines: vec![line],
            });
        }
        kept += 1;
    }
    if kept == 0 {
        return VouchOutcome::Ok(Vec::new());
    }

    let run_ranges: Vec<(u64, u64)> = runs.iter().map(|r| (r.from, r.to)).collect();
    let Some(buffers) = io.open_and_vouch(path, id, &run_ranges) else {
        return VouchOutcome::Failed;
    };
    if buffers.len() != runs.len() {
        return VouchOutcome::Failed;
    }

    let mut rewritten = false;
    for (run, buf) in runs.iter().zip(buffers.iter()) {
        for line in &run.lines {
            let start_rel = usize::try_from(line.from - run.from).unwrap_or(usize::MAX);
            let end_rel = usize::try_from(line.to - run.from).unwrap_or(usize::MAX);
            if end_rel > buf.len()
                || start_rel > end_rel
                || digest64(&buf[start_rel..end_rel]) != line.digest
            {
                rewritten = true;
                break;
            }
        }
        if rewritten {
            break;
        }
    }
    if rewritten {
        return VouchOutcome::Rewritten;
    }
    if kept == newest.len() {
        VouchOutcome::Ok(ends.to_vec())
    } else {
        let read_froms: HashSet<u64> = runs
            .iter()
            .flat_map(|r| r.lines.iter().map(|l| l.from))
            .collect();
        VouchOutcome::Ok(
            ends.iter()
                .filter(|e| read_froms.contains(&e.from))
                .cloned()
                .collect(),
        )
    }
}

// ---------------------------------------------------------------------------
// CommandHistory State Machine
// ---------------------------------------------------------------------------

#[derive(Debug, Clone)]
struct Span {
    end: u64,
    digest: u64,
}

#[derive(Debug, Clone)]
struct CheckPass {
    next: usize,
    version: HistoryVersion,
    at: f64,
    tick: f64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct WatchHandle {
    id: u64,
}

struct Entry {
    session: String,
    version: HistoryVersion,
    limit: u64,
    offset: u64,
    skipping: bool,
    cut_at: Option<u64>,
    spans: Vec<Span>,
    checked: Option<HistoryVersion>,
    checked_through: u64,
    checked_from: f64,
    checked_tick: f64,
    check: Option<CheckPass>,
    checked_at: f64,
    checks: u64,
    wanted: u64,
    waiters: usize,
    ends: Vec<HistoryEnd>,
    queued: bool,
    listeners: IndexMap<u64, Option<Arc<dyn Fn() + Send + Sync>>>,
    failures: u32,
    retry_at: f64,
    timer_at: Option<f64>,
    turns: u64,
    restarts: u64,
}

#[derive(Debug, Clone, Copy, PartialEq)]
enum Due {
    None,
    Scan,
    Check,
    At(f64),
}

fn checked_now(entry: &Entry, now_ms: f64) -> bool {
    entry.checked.as_ref().is_some_and(|checked| {
        same_version(checked, &entry.version)
            && (entry.checked_from - checked.mtime_ms) >= RACY_MS
            && now_ms >= entry.checked_from
    })
}

fn due(entry: &Entry, now_ms: f64) -> Due {
    if entry.failures >= MAX_FAILURES {
        return Due::None;
    }
    if now_ms < entry.retry_at {
        return Due::At(entry.retry_at);
    }
    if entry.check.is_some() {
        return Due::Check;
    }
    if entry.offset < entry.limit {
        return if entry.cut_at.is_some_and(|cut| entry.version.size <= cut) {
            Due::None
        } else {
            Due::Scan
        };
    }
    if let Some(ref checked) = entry.checked
        && entry.checked_through >= entry.offset
        && same_version(checked, &entry.version)
    {
        if checked_now(entry, now_ms) {
            return Due::None;
        }
        let waited = entry.waiters > 0 && entry.checks < entry.wanted;
        let tick_past = checked.mtime_ms + RACY_MS;
        let uncapped = if waited {
            tick_past
        } else {
            (entry.checked_at + CHECK_INTERVAL_MS).max(tick_past)
        };
        let cap = entry.checked_at.max(entry.checked_from) + CHECK_INTERVAL_MS;
        let at = uncapped.min(cap);
        return if now_ms >= at {
            Due::Check
        } else {
            Due::At(at)
        };
    }
    if entry.checked_through < entry.offset || (entry.waiters > 0 && entry.checks < entry.wanted) {
        return Due::Check;
    }
    let next_at = entry.checked_at + CHECK_INTERVAL_MS;
    if now_ms >= next_at {
        Due::Check
    } else {
        Due::At(next_at)
    }
}

fn restart_entry(entry: &mut Entry) {
    entry.offset = 0;
    entry.skipping = false;
    entry.cut_at = None;
    entry.spans.clear();
    entry.checked = None;
    entry.checked_through = 0;
    entry.checked_from = f64::NEG_INFINITY;
    entry.checked_tick = f64::NEG_INFINITY;
    entry.check = None;
    entry.ends.clear();
    entry.restarts += 1;
}

fn find_subslice(haystack: &[u8], needle: &[u8], from: usize) -> Option<usize> {
    if needle.is_empty() || from >= haystack.len() || needle.len() > haystack.len() - from {
        return None;
    }
    haystack[from..]
        .windows(needle.len())
        .position(|w| w == needle)
        .map(|pos| from + pos)
}

fn scan_chunk(entry: &mut Entry, bytes: &[u8], stop: f64, clock: &dyn Clock) {
    entry.cut_at = None;
    let mut from = 0usize;
    if entry.skipping {
        match bytes.iter().position(|&b| b == b'\n') {
            Some(nl) => {
                from = nl + 1;
                entry.skipping = false;
            }
            None => {
                from = bytes.len();
                entry.skipping = true;
            }
        }
    }
    let mut to = from;
    if !entry.skipping {
        match bytes.iter().rposition(|&b| b == b'\n') {
            Some(last) if last >= from => to = last + 1,
            _ if from == 0 && bytes.len() == CHUNK => {
                to = CHUNK;
                entry.skipping = true;
            }
            _ => {}
        }
    }
    let read = scan_terminals(entry, bytes, from, to, stop, clock);
    if entry.ends.len() > MAX_ENDS {
        let excess = entry.ends.len() - MAX_ENDS;
        entry.ends.drain(0..excess);
    }
    if read == to && entry.offset.saturating_add(bytes.len() as u64) >= entry.version.size {
        entry.cut_at = Some(entry.version.size);
    }
    to = read;
    if to == 0 {
        return;
    }
    entry.spans.push(Span {
        end: entry.offset.saturating_add(to as u64),
        digest: digest64(&bytes[..to]),
    });
    entry.offset = entry.offset.saturating_add(to as u64);
}

fn scan_terminals(
    entry: &mut Entry,
    bytes: &[u8],
    from: usize,
    to: usize,
    stop: f64,
    clock: &dyn Clock,
) -> usize {
    let mut next: [Option<usize>; 3] = [
        find_subslice(bytes, MARKERS[0], from),
        find_subslice(bytes, MARKERS[1], from),
        find_subslice(bytes, MARKERS[2], from),
    ];
    loop {
        let mut hit: Option<usize> = None;
        for &at in &next {
            if let Some(pos) = at
                && pos < to
                && hit.is_none_or(|h| pos < h)
            {
                hit = Some(pos);
            }
        }
        let Some(hit_pos) = hit else {
            return to;
        };
        let start = bytes[..=hit_pos]
            .iter()
            .rposition(|&b| b == b'\n')
            .map_or(0, |nl| nl + 1);
        let Some(end_rel) = bytes[hit_pos..].iter().position(|&b| b == b'\n') else {
            return to;
        };
        let end = hit_pos + end_rel;
        let lead: usize = usize::from(entry.offset.saturating_add(start as u64) > 0);
        let digest = if start >= lead {
            digest64(&bytes[start - lead..=end])
        } else {
            let mut line = Vec::with_capacity(1 + end + 1 - start);
            line.push(b'\n');
            line.extend_from_slice(&bytes[start..=end]);
            digest64(&line)
        };
        let line_str = String::from_utf8_lossy(&bytes[start..end]);
        for terminal in command_terminals(&line_str, &entry.session) {
            entry.ends.push(HistoryEnd::from_command_end(
                terminal,
                entry.offset + start as u64 - lead as u64,
                entry.offset + end as u64 + 1,
                digest,
            ));
        }
        for (index, slot) in next.iter_mut().enumerate() {
            if slot.is_some_and(|pos| pos <= end) {
                *slot = find_subslice(bytes, MARKERS[index], end + 1);
            }
        }
        if clock.perf_ms() >= stop {
            return end + 1;
        }
    }
}

pub struct CommandHistory {
    entries: IndexMap<PathBuf, Entry>,
    queue: VecDeque<PathBuf>,
    running: HashSet<PathBuf>,
    draining: bool,
    slices: usize,
    generation: u64,
    holders: usize,
    next_listener_id: u64,
    clock: Arc<dyn Clock>,
    reader: Arc<dyn HistoryReader>,
    vouch_io: Arc<dyn VouchIo>,
    pending_notifications: Vec<Arc<dyn Fn() + Send + Sync>>,
}

impl Default for CommandHistory {
    fn default() -> Self {
        Self::new()
    }
}

impl CommandHistory {
    #[must_use]
    pub fn new() -> Self {
        Self::with_deps(
            Arc::new(SystemClock::new()),
            Arc::new(FsTranscriptReader::default()),
            Arc::new(FsVouchIo),
        )
    }

    #[must_use]
    pub fn with_deps(
        clock: Arc<dyn Clock>,
        reader: Arc<dyn HistoryReader>,
        vouch_io: Arc<dyn VouchIo>,
    ) -> Self {
        Self {
            entries: IndexMap::new(),
            queue: VecDeque::new(),
            running: HashSet::new(),
            draining: false,
            slices: 0,
            generation: 0,
            holders: 0,
            next_listener_id: 1,
            clock,
            reader,
            vouch_io,
            pending_notifications: Vec::new(),
        }
    }

    /// Port of `claude-command-history.ts:commandHistory`.
    pub fn command_history(
        &mut self,
        path: &Path,
        limit: u64,
        schedule: bool,
        needed: Option<&HashSet<String>>,
        since: Option<f64>,
    ) -> Option<HistoryEvidence> {
        let version = history_version(path)?;
        let path_buf = path.to_path_buf();

        let existing_incompatible = self
            .entries
            .get(&path_buf)
            .is_some_and(|e| !same_history(&e.version, &version));
        if existing_incompatible {
            self.discard(&path_buf);
        }

        let entry = if let Some(existing) = self.entries.shift_remove(&path_buf) {
            existing
        } else {
            if self.entries.len() >= MAX_SESSIONS {
                let evict_path = self
                    .entries
                    .iter()
                    .find(|(_, v)| v.listeners.is_empty())
                    .map(|(k, _)| k.clone());
                let old_path = evict_path?;
                self.discard(&old_path);
            }
            let session = posix_basename_strip_ext(&path.to_string_lossy(), ".jsonl").to_owned();
            Entry {
                session,
                version: version.clone(),
                limit,
                offset: 0,
                skipping: false,
                cut_at: None,
                spans: Vec::new(),
                checked: None,
                checked_through: 0,
                checked_from: f64::NEG_INFINITY,
                checked_tick: f64::NEG_INFINITY,
                check: None,
                checked_at: f64::NEG_INFINITY,
                checks: 0,
                wanted: 0,
                waiters: 0,
                ends: Vec::new(),
                queued: false,
                listeners: IndexMap::new(),
                failures: 0,
                retry_at: 0.0,
                timer_at: None,
                turns: 0,
                restarts: 0,
            }
        };

        self.entries.insert(path_buf.clone(), entry);
        if let Some(e) = self.entries.get_mut(&path_buf) {
            e.version = version;
            e.limit = e.limit.max(limit);
        }

        let found = self.evidence(&path_buf, limit, needed, since.unwrap_or(f64::INFINITY));
        if schedule {
            self.enqueue(&path_buf);
        }
        self.flush_notifications();
        found
    }

    fn evidence(
        &mut self,
        path: &Path,
        limit: u64,
        needed: Option<&HashSet<String>>,
        since: f64,
    ) -> Option<HistoryEvidence> {
        let now_ms = self.clock.now_ms();
        let (wanted, checked, vouched, version, offset, failures) = {
            let entry = self.entries.get(path)?;
            let wanted: Vec<HistoryEnd> = match needed {
                None => entry.ends.clone(),
                Some(ids) => entry
                    .ends
                    .iter()
                    .filter(|end| ids.contains(&end.id))
                    .cloned()
                    .collect(),
            };
            let checked = entry.checked.is_some() && entry.checked_through >= entry.offset;
            let vouched = checked
                && entry
                    .checked
                    .as_ref()
                    .is_some_and(|c| same_version(c, &entry.version))
                && (checked_now(entry, now_ms) || entry.checked_tick > since);
            (
                wanted,
                checked,
                vouched,
                entry.version.clone(),
                entry.offset,
                entry.failures,
            )
        };

        let told = if vouched {
            VouchOutcome::Ok(wanted.clone())
        } else {
            vouch_lines(self.vouch_io.as_ref(), path, &version.id, &wanted)
        };

        match told {
            VouchOutcome::Rewritten => {
                if let Some(entry) = self.entries.get_mut(path) {
                    restart_entry(entry);
                }
                self.notify(path);
                Some(HistoryEvidence {
                    version,
                    through: 0,
                    complete: false,
                    ends: Vec::new(),
                })
            }
            VouchOutcome::Ok(ends) => {
                let complete = failures >= MAX_FAILURES
                    || (offset >= limit && checked && ends.len() == wanted.len());
                Some(HistoryEvidence {
                    version,
                    through: offset,
                    complete,
                    ends,
                })
            }
            VouchOutcome::Failed => {
                let complete = failures >= MAX_FAILURES;
                Some(HistoryEvidence {
                    version,
                    through: offset,
                    complete,
                    ends: Vec::new(),
                })
            }
        }
    }

    /// Port of `claude-command-history.ts:watchCommandHistory`.
    pub fn watch_command_history(
        &mut self,
        path: &Path,
        callback: Option<Arc<dyn Fn() + Send + Sync>>,
    ) -> Option<WatchHandle> {
        let path_buf = path.to_path_buf();
        if !self.entries.contains_key(&path_buf) {
            return None;
        }
        let id = self.next_listener_id;
        self.next_listener_id += 1;
        if let Some(entry) = self.entries.get_mut(&path_buf) {
            entry.listeners.insert(id, callback);
        }
        self.enqueue(&path_buf);
        Some(WatchHandle { id })
    }

    pub fn unwatch(&mut self, path: &Path, handle: WatchHandle) {
        let path_buf = path.to_path_buf();
        let should_clean = if let Some(entry) = self.entries.get_mut(&path_buf) {
            entry.listeners.shift_remove(&handle.id);
            entry.listeners.is_empty()
        } else {
            false
        };
        if should_clean && let Some(entry) = self.entries.get_mut(&path_buf) {
            if entry.queued {
                entry.queued = false;
                self.queue.retain(|p| p != &path_buf);
            }
            entry.timer_at = None;
        }
    }

    /// Port of `claude-command-history.ts:waitCommandHistory` (synchronous scheduler driver).
    pub fn wait_command_history(
        &mut self,
        path: &Path,
        mut limit: u64,
        timeout_ms: f64,
    ) -> Option<HistoryEvidence> {
        let deadline = self.clock.now_ms() + timeout_ms;
        let since = self.clock.perf_ms();
        let epoch = self.generation;
        let path_buf = path.to_path_buf();

        loop {
            if self.clock.now_ms() >= deadline {
                return self.command_history(path, limit, false, None, Some(since));
            }
            let found = self.command_history(path, limit, false, None, Some(since))?;
            if !self.entries.contains_key(&path_buf) {
                return Some(found);
            }
            let watch_id = self.next_listener_id;
            self.next_listener_id += 1;
            if let Some(entry) = self.entries.get_mut(&path_buf) {
                entry.wanted = entry.checks + 1;
                entry.waiters += 1;
                entry.listeners.insert(watch_id, None);
            }
            self.enqueue(&path_buf);

            let mut replaced = false;
            while self.entries.get(&path_buf).is_some_and(|e| e.queued) {
                if self.generation != epoch || self.clock.now_ms() >= deadline {
                    break;
                }
                if !self.pump_one() {
                    break;
                }
                if self.generation != epoch {
                    break;
                }
                if !self.entries.contains_key(&path_buf) {
                    replaced = true;
                    break;
                }
            }

            if let Some(entry) = self.entries.get_mut(&path_buf) {
                entry.waiters = entry.waiters.saturating_sub(1);
                entry.listeners.shift_remove(&watch_id);
                if entry.listeners.is_empty() {
                    if entry.queued {
                        entry.queued = false;
                        self.queue.retain(|p| p != &path_buf);
                    }
                    entry.timer_at = None;
                }
            }

            if self.generation != epoch {
                return None;
            }
            if !replaced {
                let before_id = self.entries.get(&path_buf).map(|e| e.version.id.clone());
                let res = self.command_history(path, limit, false, None, Some(since));
                let after_id = self.entries.get(&path_buf).map(|e| e.version.id.clone());
                if before_id.is_some() && before_id != after_id {
                    if let Some(ver) = history_version(path) {
                        limit = limit.min(ver.size);
                    }
                    continue;
                }
                return res;
            }
            if let Some(ver) = history_version(path) {
                limit = limit.min(ver.size);
            }
        }
    }

    fn discard(&mut self, path: &Path) {
        let path_buf = path.to_path_buf();
        if let Some(mut entry) = self.entries.shift_remove(&path_buf) {
            if entry.queued {
                entry.queued = false;
                self.queue.retain(|p| p != &path_buf);
            }
            entry.timer_at = None;
            for cb in entry.listeners.values().flatten() {
                self.pending_notifications.push(Arc::clone(cb));
            }
        }
    }

    fn enqueue(&mut self, path: &Path) {
        let now_ms = self.clock.now_ms();
        let path_buf = path.to_path_buf();
        let work = match self.entries.get(&path_buf) {
            Some(entry) if !entry.queued => due(entry, now_ms),
            _ => return,
        };
        match work {
            Due::At(at) => {
                if let Some(entry) = self.entries.get_mut(&path_buf)
                    && entry.timer_at.is_none()
                    && !entry.listeners.is_empty()
                {
                    entry.timer_at = Some(at);
                }
            }
            Due::Scan | Due::Check => {
                if let Some(entry) = self.entries.get_mut(&path_buf) {
                    entry.queued = true;
                }
                self.queue.push_back(path_buf);
            }
            Due::None => {}
        }
    }

    /// Fire any timers whose target timestamp has been reached by the clock.
    pub fn fire_due_timers(&mut self) {
        let now_ms = self.clock.now_ms();
        let due_paths: Vec<PathBuf> = self
            .entries
            .iter()
            .filter_map(|(p, e)| {
                if e.timer_at.is_some_and(|at| now_ms >= at) {
                    Some(p.clone())
                } else {
                    None
                }
            })
            .collect();
        for p in due_paths {
            if let Some(entry) = self.entries.get_mut(&p) {
                entry.timer_at = None;
            }
            self.enqueue(&p);
        }
    }

    /// Execute one slice from the front of the queue (respecting `reader.capacity()`).
    pub fn pump_one(&mut self) -> bool {
        self.fire_due_timers();
        if self.slices >= self.reader.capacity() {
            return false;
        }
        let next_idx = self.queue.iter().position(|p| !self.running.contains(p));
        let Some(idx) = next_idx else {
            return false;
        };
        let Some(path_buf) = self.queue.remove(idx) else {
            return false;
        };
        if let Some(entry) = self.entries.get_mut(&path_buf) {
            entry.queued = false;
        } else {
            return false;
        }

        self.draining = true;
        self.slices += 1;
        self.running.insert(path_buf.clone());

        self.step(&path_buf);

        self.running.remove(&path_buf);
        self.slices = self.slices.saturating_sub(1);
        if self.slices == 0 {
            self.draining = false;
        }
        self.flush_notifications();
        true
    }

    /// Drain all currently queued slices until the queue is empty.
    pub fn drain_all(&mut self) {
        while self.pump_one() {}
    }

    fn step(&mut self, path: &Path) {
        let Some((before_ends, mut known)) = self
            .entries
            .get(path)
            .map(|e| (e.ends.len(), e.version.clone()))
        else {
            return;
        };

        let mut restarted = false;
        let began = self.clock.perf_ms();
        let now_wall = self.clock.now_ms();

        let lease_result = self.reader.open_lease(path, READ_MS, now_wall);
        match lease_result {
            Ok(mut file) => {
                let held = file.deadline_ms() - READ_MS / 2.0;
                let mut stop = (if file.waited() {
                    self.clock.perf_ms()
                } else {
                    began
                }) + SLICE_MS;
                let mut rest: Option<(u64, u64, Vec<u8>, HistoryVersion)> = None;
                let mut now = file.initial();
                let mut lease_err: Option<HistoryError> = None;

                loop {
                    if !self.entries.contains_key(path) {
                        return;
                    }
                    if !self.seen(path, &known, &now) {
                        return;
                    }
                    let work = match self.entries.get(path) {
                        Some(entry) => due(entry, self.clock.now_ms()),
                        None => return,
                    };
                    let mut after: Option<HistoryVersion> = None;

                    match work {
                        Due::Scan => {
                            let (restarts, offset, limit, ver_size, listeners_len) =
                                match self.entries.get_mut(path) {
                                    Some(entry) => {
                                        if entry.offset == 0 && entry.spans.is_empty() {
                                            entry.checked = Some(now.clone());
                                            entry.checked_through = 0;
                                            entry.checked_from = self.clock.now_ms();
                                            entry.checked_tick = self.clock.perf_ms();
                                        }
                                        (
                                            entry.restarts,
                                            entry.offset,
                                            entry.limit,
                                            entry.version.size,
                                            entry.listeners.len(),
                                        )
                                    }
                                    None => return,
                                };
                            let extends = self.entries.get(path).is_some_and(|e| {
                                e.checked.as_ref().is_some_and(|c| same_version(c, &now))
                                    && e.checked_through == e.offset
                            });
                            let end = limit.max(ver_size);
                            let bytes = if let Some((r_from, r_to, ref r_bytes, ref r_ver)) = rest
                                && same_version(r_ver, &now)
                                && offset > r_from
                                && offset < r_to
                            {
                                let s = (offset - r_from) as usize;
                                let e = (r_to - r_from) as usize;
                                after = Some(now.clone());
                                r_bytes[s..e].to_vec()
                            } else {
                                let len = usize::try_from(end.saturating_sub(offset))
                                    .unwrap_or(CHUNK)
                                    .min(CHUNK);
                                let win = match file.window(offset, len) {
                                    Ok(b) => b,
                                    Err(err) => {
                                        lease_err = Some(err);
                                        break;
                                    }
                                };
                                if let Some(entry) = self.entries.get(path) {
                                    known = entry.version.clone();
                                }
                                let last_nl = win.iter().rposition(|&b| b == b'\n');
                                if let Some(last) = last_nl {
                                    let lines_end = offset + last as u64 + 1;
                                    if offset + (win.len() as u64) < end && listeners_len > 0 {
                                        let ahead_len =
                                            usize::try_from(end.saturating_sub(lines_end))
                                                .unwrap_or(CHUNK)
                                                .min(CHUNK);
                                        file.ahead(lines_end, ahead_len);
                                    }
                                }
                                let stat_after = match file.stat() {
                                    Ok(v) => v,
                                    Err(err) => {
                                        lease_err = Some(err);
                                        break;
                                    }
                                };
                                if !self.entries.contains_key(path) {
                                    return;
                                }
                                rest = last_nl.map(|last| {
                                    (
                                        offset,
                                        offset + last as u64 + 1,
                                        win.clone(),
                                        stat_after.clone(),
                                    )
                                });
                                after = Some(stat_after);
                                win
                            };

                            let arrived = self.clock.perf_ms();
                            let scan_stop = if arrived < stop || !file.waited() {
                                stop
                            } else {
                                arrived + SLICE_MS
                            };
                            if let Some(entry) = self.entries.get_mut(path) {
                                if entry.restarts != restarts {
                                    rest = None;
                                } else {
                                    scan_chunk(entry, &bytes, scan_stop, self.clock.as_ref());
                                    if extends
                                        && after.as_ref().is_some_and(|a| same_version(a, &now))
                                    {
                                        entry.checked_through = entry.offset;
                                    }
                                }
                            }
                        }
                        Due::Check => {
                            rest = None;
                            match self.run_check(path, file.as_mut(), &now, stop) {
                                Ok(true) => {}
                                Ok(false) => {
                                    if let Some(entry) = self.entries.get_mut(path) {
                                        restart_entry(entry);
                                    }
                                    restarted = true;
                                }
                                Err(err) => {
                                    lease_err = Some(err);
                                    break;
                                }
                            }
                        }
                        Due::None | Due::At(_) => break,
                    }

                    if self.clock.perf_ms() >= stop {
                        let other_waiting = self
                            .queue
                            .iter()
                            .any(|other| other != path && !self.running.contains(other));
                        let should_break = self.clock.now_ms() >= held
                            || self.entries.get(path).is_none_or(|e| {
                                e.listeners.is_empty()
                                    || other_waiting
                                    || self.reader.size().waiting > 0
                                    || restarted
                                    || (e.ends.len() != before_ends
                                        && e.listeners.len() > e.waiters)
                            });
                        if should_break {
                            break;
                        }
                        if let Some(entry) = self.entries.get_mut(path) {
                            entry.turns += 1;
                        }
                        stop = self.clock.perf_ms() + SLICE_MS;
                    }

                    let next_now = match after {
                        Some(v) => v,
                        None => {
                            if let Some(entry) = self.entries.get(path) {
                                known = entry.version.clone();
                            }
                            match file.stat() {
                                Ok(v) => v,
                                Err(err) => {
                                    lease_err = Some(err);
                                    break;
                                }
                            }
                        }
                    };
                    now = next_now;
                }

                if let Some(err) = lease_err {
                    self.handle_step_error(path, &err);
                } else if let Some(entry) = self.entries.get_mut(path) {
                    entry.failures = 0;
                    entry.retry_at = 0.0;
                }
            }
            Err(err) => {
                self.handle_step_error(path, &err);
            }
        }

        if !self.entries.contains_key(path) {
            return;
        }
        let now_ms = self.clock.now_ms();
        let (should_requeue, timer_at, ends_changed, is_queued) = match self.entries.get(path) {
            Some(entry) => {
                let w = due(entry, now_ms);
                let requeue = !entry.queued
                    && matches!(w, Due::Scan | Due::Check)
                    && !entry.listeners.is_empty();
                let timer = match w {
                    Due::At(at) if !entry.queued => Some(at),
                    _ => None,
                };
                (
                    requeue,
                    timer,
                    entry.ends.len() != before_ends,
                    entry.queued,
                )
            }
            None => return,
        };
        if should_requeue {
            if let Some(entry) = self.entries.get_mut(path) {
                entry.queued = true;
            }
            self.queue.push_back(path.to_path_buf());
        } else if let Some(at) = timer_at
            && let Some(entry) = self.entries.get_mut(path)
            && entry.timer_at.is_none()
            && !entry.listeners.is_empty()
        {
            entry.timer_at = Some(at);
        }
        if restarted || ends_changed || (!should_requeue && !is_queued) {
            self.notify(path);
        }
    }

    fn handle_step_error(&mut self, path: &Path, err: &HistoryError) {
        let entry_version = match self.entries.get(path) {
            Some(e) => e.version.clone(),
            None => return,
        };
        if let Some(named) = history_version(path)
            && !same_history(&entry_version, &named)
        {
            self.discard(path);
            return;
        }
        let now_ms = self.clock.now_ms();
        if let Some(entry) = self.entries.get_mut(path) {
            if !matches!(err, HistoryError::TranscriptBusy) {
                entry.failures = entry.failures.saturating_add(1);
            }
            let exp = entry.failures.max(1).saturating_sub(1).min(16);
            let backoff = (1000.0 * f64::from(1u32 << exp)).min(RETRY_MAX_MS);
            entry.retry_at = now_ms + backoff;
        }
    }

    fn run_check(
        &mut self,
        path: &Path,
        file: &mut dyn TranscriptFileHandle,
        now: &HistoryVersion,
        stop: f64,
    ) -> Result<bool, HistoryError> {
        let now_ms = self.clock.now_ms();
        let perf_ms = self.clock.perf_ms();
        if let Some(entry) = self.entries.get_mut(path)
            && entry.check.is_none()
        {
            entry.checked_at = now_ms;
            entry.check = Some(CheckPass {
                next: 0,
                version: now.clone(),
                at: now_ms,
                tick: perf_ms,
            });
            entry.checks += 1;
        }

        loop {
            let (next_idx, start, span_end, span_digest, following, has_listeners) = {
                let Some(entry) = self.entries.get(path) else {
                    return Ok(true);
                };
                let Some(ref pass) = entry.check else {
                    return Ok(true);
                };
                if pass.next >= entry.spans.len() {
                    break;
                }
                let start = if pass.next == 0 {
                    0
                } else {
                    entry.spans[pass.next - 1].end
                };
                let span = &entry.spans[pass.next];
                let following = entry.spans.get(pass.next + 1).map(|f| (span.end, f.end));
                (
                    pass.next,
                    start,
                    span.end,
                    span.digest,
                    following,
                    !entry.listeners.is_empty(),
                )
            };

            let expected_len = usize::try_from(span_end.saturating_sub(start)).unwrap_or(0);
            let bytes = file.window(start, expected_len)?;
            if let Some((f_start, f_end)) = following
                && has_listeners
            {
                file.ahead(
                    f_start,
                    usize::try_from(f_end.saturating_sub(f_start)).unwrap_or(0),
                );
            }
            if bytes.len() != expected_len || digest64(&bytes) != span_digest {
                return Ok(false);
            }
            if let Some(entry) = self.entries.get_mut(path)
                && let Some(ref mut pass) = entry.check
                && pass.next == next_idx
            {
                pass.next += 1;
            }
            if self.clock.perf_ms() >= stop {
                break;
            }
        }

        if let Some(entry) = self.entries.get_mut(path)
            && let Some(ref pass) = entry.check
            && pass.next >= entry.spans.len()
        {
            let pass_ver = pass.version.clone();
            let pass_at = pass.at;
            let pass_tick = pass.tick;
            entry.check = None;
            entry.checked = Some(pass_ver);
            entry.checked_through = entry.offset;
            entry.checked_from = pass_at;
            entry.checked_tick = pass_tick;
        }
        Ok(true)
    }

    fn seen(&mut self, path: &Path, known: &HistoryVersion, now: &HistoryVersion) -> bool {
        let compatible = self.entries.get(path).is_some_and(|entry| {
            same_history(known, now)
                && (same_history(&entry.version, now) || same_history(now, &entry.version))
        });
        if compatible {
            if let Some(entry) = self.entries.get_mut(path)
                && same_history(&entry.version, now)
            {
                entry.version = now.clone();
            }
            true
        } else {
            self.discard(path);
            false
        }
    }

    fn notify(&mut self, path: &Path) {
        if let Some(entry) = self.entries.get(path) {
            for cb in entry.listeners.values().flatten() {
                self.pending_notifications.push(Arc::clone(cb));
            }
        }
    }

    fn flush_notifications(&mut self) {
        let callbacks: Vec<Arc<dyn Fn() + Send + Sync>> =
            self.pending_notifications.drain(..).collect();
        for cb in callbacks {
            cb();
        }
    }

    /// Port of `claude-command-history.ts:resetCommandHistory`.
    pub fn reset(&mut self) {
        self.generation += 1;
        let paths: Vec<PathBuf> = self.entries.keys().cloned().collect();
        for p in paths {
            self.discard(&p);
        }
        self.queue.clear();
        self.flush_notifications();
    }

    /// Port of `claude-command-history.ts:holdCommandHistory`.
    pub fn hold(&mut self) -> HoldGuard {
        self.holders += 1;
        HoldGuard { released: false }
    }

    pub fn release_hold(&mut self, guard: &mut HoldGuard) {
        if !guard.released {
            guard.released = true;
            self.holders = self.holders.saturating_sub(1);
            if self.holders == 0 {
                self.reset();
            }
        }
    }

    /// Port of `claude-command-history.ts:commandHistorySize`.
    #[must_use]
    pub fn size(&self) -> HistorySize {
        HistorySize {
            waiting: self.queue.len(),
            sessions: self.entries.len(),
            draining: self.draining || self.slices > 0,
            timers: self
                .entries
                .values()
                .filter(|e| e.timer_at.is_some())
                .count(),
        }
    }

    /// Whether no drain or slice is currently active.
    #[must_use]
    pub fn is_settled(&self) -> bool {
        !self.draining && self.slices == 0
    }

    /// Remaining milliseconds until the scheduled timer for `path`, if any.
    #[must_use]
    pub fn next_timer_delay_ms(&self, path: &Path) -> Option<f64> {
        let at = self.entries.get(path)?.timer_at?;
        Some((at - self.clock.now_ms()).max(0.0))
    }

    /// Current reader size snapshot.
    #[must_use]
    pub fn reader_size(&self) -> ReaderSize {
        self.reader.size()
    }
}

#[derive(Debug)]
pub struct HoldGuard {
    released: bool,
}

/// Controllable deterministic clock for tests.
#[derive(Debug)]
pub struct ManualClock {
    state: Mutex<(f64, f64)>,
}

impl ManualClock {
    #[must_use]
    pub fn new(now_ms: f64, perf_ms: f64) -> Self {
        Self {
            state: Mutex::new((now_ms, perf_ms)),
        }
    }

    pub fn set_now_ms(&self, now_ms: f64) {
        if let Ok(mut guard) = self.state.lock() {
            guard.0 = now_ms;
        }
    }

    pub fn advance_now_ms(&self, delta_ms: f64) {
        if let Ok(mut guard) = self.state.lock() {
            guard.0 += delta_ms;
        }
    }

    pub fn advance_perf_ms(&self, delta_ms: f64) {
        if let Ok(mut guard) = self.state.lock() {
            guard.1 += delta_ms;
        }
    }
}

impl Clock for ManualClock {
    fn now_ms(&self) -> f64 {
        self.state.lock().map_or(0.0, |g| g.0)
    }

    fn perf_ms(&self) -> f64 {
        self.state.lock().map_or(0.0, |g| g.1)
    }
}
