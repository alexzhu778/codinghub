use std::collections::{HashMap, HashSet, VecDeque};
use std::fs::{self, File};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex, Weak};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};

use crate::file_pool::CancelToken;

/// Maximum window size per read (1 MiB), matching `WINDOW_BYTES` in `transcript-reader.ts`.
pub const WINDOW_BYTES: usize = 1024 * 1024;
/// Threshold (ms) above which a fast-path call counts as slow (answered by disk, not page cache).
pub const SLOW_MS: f64 = 2.0;
/// Duration (ms) a path falls back to the async path after slow calls or errors.
pub const SLOW_FOR_MS: u64 = 1_000;
/// Cache TTL (ms) for directory filesystem locality lookups.
pub const FILESYSTEM_MS: u64 = 60_000;

/// Linux `statfs` `f_type` values for local block/memory filesystems:
/// ext2/3/4, btrfs, xfs, tmpfs, zfs, f2fs, bcachefs.
pub const LOCAL_FILESYSTEM_TYPES: &[u64] = &[
    0xef53,
    0x9123_683e,
    0x5846_5342,
    0x0102_1994,
    0x2fc1_2fc1,
    0xf2f5_2010,
    0xca45_1a4e,
];

/// Returns `true` if `fs_type` is one of the local Linux filesystem magic numbers.
pub fn is_local_filesystem_type(fs_type: u64) -> bool {
    LOCAL_FILESYSTEM_TYPES.contains(&fs_type)
}

/// File stat metadata mirroring Node's `fs.Stats` fields used by `TranscriptReader`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct FileStats {
    pub dev: u64,
    pub ino: u64,
    pub size: u64,
    pub mtime_ms: f64,
    pub ctime_ms: f64,
    pub is_file: bool,
}

/// Transcript identity, size, and modification time, mirroring `TranscriptVersion`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct TranscriptVersion {
    pub id: String,
    pub size: u64,
    pub mtime_ms: f64,
}

/// Extracts a [`TranscriptVersion`] from [`FileStats`], returning `None` if not a plain file.
pub fn transcript_version(stats: &FileStats) -> Option<TranscriptVersion> {
    if !stats.is_file {
        return None;
    }
    Some(TranscriptVersion {
        id: format!("{}:{}", stats.dev, stats.ino),
        size: stats.size,
        mtime_ms: stats.mtime_ms,
    })
}

/// Validates a `(position, length)` window against `0 <= position <= MAX_SAFE_INTEGER` and `0 <= length <= WINDOW_BYTES`.
pub fn validate_window(position: i64, length: i64) -> Result<(u64, usize), TranscriptError> {
    const MAX_SAFE_INT: i64 = (1i64 << 53) - 1;
    if !(0..=MAX_SAFE_INT).contains(&position)
        || length < 0
        || length > i64::try_from(WINDOW_BYTES).unwrap_or(i64::MAX)
    {
        return Err(TranscriptError::InvalidWindow);
    }
    let pos = u64::try_from(position).map_err(|_| TranscriptError::InvalidWindow)?;
    let len = usize::try_from(length).map_err(|_| TranscriptError::InvalidWindow)?;
    Ok((pos, len))
}

/// Errors returned by [`TranscriptReader`] and [`TranscriptFile`].
#[derive(Debug, Clone, thiserror::Error, PartialEq, Eq)]
pub enum TranscriptError {
    /// Equivalent to TypeScript `TranscriptBusyError`.
    #[error("{0}")]
    Busy(String),
    /// Invalid window position or length (`RangeError("invalid transcript window")`).
    #[error("invalid transcript window")]
    InvalidWindow,
    /// Target path is not a regular file.
    #[error("the transcript is not a plain file")]
    NotPlainFile,
    /// Path identity changed between `open` and admission `stat`.
    #[error("the transcript was replaced")]
    Replaced,
    /// Operation attempted after the lease closed.
    #[error("the transcript lease is closed")]
    LeaseClosed,
    /// Concurrent non-read-ahead operations on the same lease.
    #[error("transcript operations must be awaited in order")]
    UnorderedOperation,
    /// Underlying I/O or callback failure.
    #[error("{0}")]
    Other(String),
}

impl TranscriptError {
    /// Returns `true` if this is a `TranscriptBusyError`.
    pub fn is_busy(&self) -> bool {
        matches!(self, Self::Busy(_))
    }
}

/// Result of querying a directory's filesystem locality.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FilesystemInfo {
    pub local: bool,
    pub dev: u64,
}

/// Injectable clock for wall-clock (`Date.now()`) and monotonic (`performance.now()`) time.
pub trait TranscriptClock: Send + Sync {
    /// Current wall-clock timestamp in milliseconds since Unix epoch.
    fn now_ms(&self) -> u64;
    /// Current monotonic timestamp in milliseconds (for slow-call measurement).
    fn perf_now_ms(&self) -> f64;
    /// Whether this clock uses real wall-clock time for OS timer waits.
    fn is_real_time(&self) -> bool {
        false
    }
}

/// Default system clock backed by `SystemTime` and `Instant`.
pub struct SystemClock {
    origin: Instant,
}

impl Default for SystemClock {
    fn default() -> Self {
        Self::new()
    }
}

impl SystemClock {
    /// Creates a new [`SystemClock`].
    pub fn new() -> Self {
        Self {
            origin: Instant::now(),
        }
    }
}

impl TranscriptClock for SystemClock {
    fn now_ms(&self) -> u64 {
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX))
            .unwrap_or(0)
    }

    fn perf_now_ms(&self) -> f64 {
        self.origin.elapsed().as_secs_f64() * 1000.0
    }

    fn is_real_time(&self) -> bool {
        true
    }
}

/// Open transcript file handle abstraction mirroring `TranscriptHandle` / `TranscriptHandleNow`.
pub trait TranscriptHandle: Send + Sync {
    fn stat(&self) -> Result<FileStats, TranscriptError>;
    fn read(&self, buf: &mut [u8], position: u64) -> Result<usize, TranscriptError>;
    fn close(&self) -> Result<(), TranscriptError>;

    /// Returns `true` if this handle supports direct fast-path `stat_now` and `read_now`.
    fn has_now(&self) -> bool {
        false
    }

    fn stat_now(&self) -> Option<Result<FileStats, TranscriptError>> {
        None
    }

    fn read_now(&self, _buf: &mut [u8], _position: u64) -> Option<Result<usize, TranscriptError>> {
        None
    }
}

/// Filesystem backend abstraction mirroring `TranscriptIO`.
pub trait TranscriptIo: Send + Sync {
    fn open(&self, path: &Path) -> Result<Arc<dyn TranscriptHandle>, TranscriptError>;
    fn stat(&self, path: &Path, follow: bool) -> Result<FileStats, TranscriptError>;

    /// Returns `true` if `filesystem`, `open_now`, and `stat_now` are supported.
    fn supports_now(&self) -> bool {
        false
    }

    fn filesystem(&self, _directory: &Path) -> Option<Result<FilesystemInfo, TranscriptError>> {
        None
    }

    fn open_now(&self, _path: &Path) -> Option<Result<Arc<dyn TranscriptHandle>, TranscriptError>> {
        None
    }

    fn stat_now(&self, _path: &Path, _follow: bool) -> Option<Result<FileStats, TranscriptError>> {
        None
    }
}

/// Converts `std::fs::Metadata` into [`FileStats`].
pub fn metadata_to_file_stats(meta: &fs::Metadata) -> FileStats {
    #[cfg(unix)]
    let (dev, ino, ctime_ms) = {
        use std::os::unix::fs::MetadataExt;
        let ctime_s = meta.ctime();
        let ctime_ns = meta.ctime_nsec();
        let ctime = (ctime_s as f64) * 1000.0 + (ctime_ns as f64) / 1_000_000.0;
        (meta.dev(), meta.ino(), ctime)
    };
    #[cfg(not(unix))]
    let (dev, ino, ctime_ms) = (0u64, 0u64, 0.0f64);

    let mtime_ms = meta
        .modified()
        .ok()
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map(|d| d.as_secs_f64() * 1000.0)
        .unwrap_or(0.0);

    FileStats {
        dev,
        ino,
        size: meta.len(),
        mtime_ms,
        ctime_ms,
        is_file: meta.is_file(),
    }
}

struct NativeHandle {
    file: Mutex<Option<File>>,
}

impl NativeHandle {
    fn new(file: File) -> Self {
        Self {
            file: Mutex::new(Some(file)),
        }
    }

    fn read_inner(&self, buf: &mut [u8], position: u64) -> Result<usize, TranscriptError> {
        let guard = lock_unpoison(&self.file);
        let Some(file) = guard.as_ref() else {
            return Err(TranscriptError::Other("file handle is closed".to_string()));
        };
        #[cfg(unix)]
        {
            use std::os::unix::fs::FileExt;
            file.read_at(buf, position)
                .map_err(|e| TranscriptError::Other(e.to_string()))
        }
        #[cfg(not(unix))]
        {
            use std::io::{Read, Seek, SeekFrom};
            let mut cloned = file
                .try_clone()
                .map_err(|e| TranscriptError::Other(e.to_string()))?;
            cloned
                .seek(SeekFrom::Start(position))
                .map_err(|e| TranscriptError::Other(e.to_string()))?;
            cloned
                .read(buf)
                .map_err(|e| TranscriptError::Other(e.to_string()))
        }
    }

    fn stat_inner(&self) -> Result<FileStats, TranscriptError> {
        let guard = lock_unpoison(&self.file);
        let Some(file) = guard.as_ref() else {
            return Err(TranscriptError::Other("file handle is closed".to_string()));
        };
        let meta = file
            .metadata()
            .map_err(|e| TranscriptError::Other(e.to_string()))?;
        Ok(metadata_to_file_stats(&meta))
    }
}

impl TranscriptHandle for NativeHandle {
    fn stat(&self) -> Result<FileStats, TranscriptError> {
        self.stat_inner()
    }

    fn read(&self, buf: &mut [u8], position: u64) -> Result<usize, TranscriptError> {
        self.read_inner(buf, position)
    }

    fn close(&self) -> Result<(), TranscriptError> {
        let mut guard = lock_unpoison(&self.file);
        let _ = guard.take();
        Ok(())
    }

    fn has_now(&self) -> bool {
        true
    }

    fn stat_now(&self) -> Option<Result<FileStats, TranscriptError>> {
        Some(self.stat_inner())
    }

    fn read_now(&self, buf: &mut [u8], position: u64) -> Option<Result<usize, TranscriptError>> {
        Some(self.read_inner(buf, position))
    }
}

/// Default native filesystem implementation of [`TranscriptIo`].
#[derive(Debug, Default, Clone, Copy)]
pub struct NativeTranscriptIo;

impl TranscriptIo for NativeTranscriptIo {
    fn open(&self, path: &Path) -> Result<Arc<dyn TranscriptHandle>, TranscriptError> {
        let file = File::open(path).map_err(|e| TranscriptError::Other(e.to_string()))?;
        Ok(Arc::new(NativeHandle::new(file)))
    }

    fn stat(&self, path: &Path, follow: bool) -> Result<FileStats, TranscriptError> {
        let meta = if follow {
            fs::metadata(path)
        } else {
            fs::symlink_metadata(path)
        }
        .map_err(|e| TranscriptError::Other(e.to_string()))?;
        Ok(metadata_to_file_stats(&meta))
    }
}

/// Options for [`TranscriptReader::read`] / [`TranscriptReader::submit`].
#[derive(Clone, Default)]
pub struct ReadOptions {
    pub cancel: Option<CancelToken>,
    /// Absolute deadline in epoch milliseconds (`Date.now()` scale).
    pub deadline: Option<u64>,
    /// Relative budget in milliseconds counted from when the lease actually starts.
    pub budget: Option<u64>,
    /// Whether `path_version` / `path_stats` follow symlinks (`stat` vs `lstat`).
    pub follow: bool,
}

/// Snapshot of [`TranscriptReader`] occupancy, mirroring `reader.size()`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReaderSize {
    pub active: usize,
    pub waiting: usize,
    pub paths: usize,
}

type ReadAheadOutput = (Result<Vec<u8>, TranscriptError>, Vec<u8>);

struct ReadAheadTask {
    position: u64,
    length: usize,
    join: JoinHandle<ReadAheadOutput>,
}

struct LeaseInternal {
    path: PathBuf,
    follow: bool,
    io: Arc<dyn TranscriptIo>,
    clock: Arc<dyn TranscriptClock>,
    handle: Arc<dyn TranscriptHandle>,
    request: Arc<RequestControl>,
    reader_inner: Arc<ReaderInner>,
    device: Option<u64>,
    now: bool,
    slow_before: bool,
    waited: bool,
    accepting: bool,
    busy: bool,
    front: Option<Vec<u8>>,
    back: Option<Vec<u8>>,
    read_ahead: Option<ReadAheadTask>,
}

/// Active transcript lease passed to the caller's work closure, mirroring `TranscriptFile`.
pub struct TranscriptFile {
    initial: TranscriptVersion,
    deadline: Option<u64>,
    state: Arc<Mutex<LeaseInternal>>,
}

impl TranscriptFile {
    /// Metadata checked at admission without issuing another `stat`.
    pub fn initial(&self) -> &TranscriptVersion {
        &self.initial
    }

    /// Effective absolute deadline (`None` represents `Infinity`).
    pub fn deadline(&self) -> Option<u64> {
        self.deadline
    }

    /// Returns `true` if the lease waited on the queue or executed on the async path.
    pub fn waited(&self) -> bool {
        lock_unpoison(&self.state).waited
    }

    /// Stats the open file descriptor and returns its [`TranscriptVersion`].
    pub fn stat(&self) -> Result<TranscriptVersion, TranscriptError> {
        let mut st = lock_unpoison(&self.state);
        stat_version_locked(&mut st)
    }

    /// Stats the open file descriptor and returns raw [`FileStats`].
    pub fn stats(&self) -> Result<FileStats, TranscriptError> {
        let mut st = lock_unpoison(&self.state);
        if st.now {
            timed_locked(&mut st, false, |h| h.stat_now().unwrap_or_else(|| h.stat()))
        } else {
            operation_locked(&mut st, |h, _, _, _| h.stat())
        }
    }

    /// Stats the transcript's path (`lstat`, or `stat` when `follow: true`) and returns its version.
    pub fn path_version(&self) -> Result<Option<TranscriptVersion>, TranscriptError> {
        let mut st = lock_unpoison(&self.state);
        path_version_locked(&mut st)
    }

    /// Stats the transcript's path (`lstat`, or `stat` when `follow: true`) and returns raw [`FileStats`].
    pub fn path_stats(&self) -> Result<FileStats, TranscriptError> {
        let mut st = lock_unpoison(&self.state);
        if st.now {
            let path = st.path.clone();
            let follow = st.follow;
            let io = Arc::clone(&st.io);
            timed_locked(&mut st, false, move |_| {
                io.stat_now(&path, follow)
                    .unwrap_or_else(|| io.stat(&path, follow))
            })
        } else {
            operation_locked(&mut st, |_, io, path, follow| io.stat(path, follow))
        }
    }

    /// Reads up to `length` bytes starting at `position` into a newly allocated buffer.
    pub fn read(&self, position: u64, length: usize) -> Result<Vec<u8>, TranscriptError> {
        let mut buf = vec![0u8; length];
        let got = self.read_into(position, &mut buf)?;
        buf.truncate(got);
        Ok(buf)
    }

    /// Reads up to `into.len()` bytes starting at `position` directly into `into`, returning bytes read.
    pub fn read_into(&self, position: u64, into: &mut [u8]) -> Result<usize, TranscriptError> {
        let length = into.len();
        validate_window_u64(position, length)?;
        let mut st = lock_unpoison(&self.state);
        if st.now {
            timed_locked(&mut st, true, |h| fill_now(h, position, into))
        } else {
            let req = Arc::clone(&st.request);
            let clock = Arc::clone(&st.clock);
            operation_locked(&mut st, |h, _, _, _| {
                fill_async(h, &req, &clock, position, into)
            })
        }
    }

    /// Reads up to `length` bytes starting at `position` using the lease's pooled window buffers
    /// (and consuming any matching in-flight [`TranscriptFile::ahead`] read).
    pub fn window(&self, position: u64, length: usize) -> Result<Vec<u8>, TranscriptError> {
        validate_window_u64(position, length)?;
        let mut st = lock_unpoison(&self.state);
        if st.now {
            let mut front = take_or_alloc_front(&mut st);
            let res = timed_locked(&mut st, true, |h| {
                let got = fill_now(h, position, &mut front[..length])?;
                Ok(front[..got].to_vec())
            });
            st.front = Some(front);
            return res;
        }

        st.request.check_current(&st.clock)?;
        if !st.accepting {
            return Err(TranscriptError::LeaseClosed);
        }
        if st.busy {
            return Err(TranscriptError::UnorderedOperation);
        }
        st.busy = true;
        st.waited = true;

        let pending_ahead = st.read_ahead.take();
        if let Some(ra) = pending_ahead {
            // Release lock while waiting for background read-ahead to finish.
            drop(st);
            let joined = ra.join.join();
            st = lock_unpoison(&self.state);
            match joined {
                Ok((res, buf)) => {
                    if ra.position == position && ra.length == length {
                        // Swap front and back buffers just like `[front, back] = [back, front]`.
                        let old_front = st.front.take();
                        st.front = Some(buf);
                        st.back = old_front;
                        st.busy = false;
                        st.request.check_current(&st.clock)?;
                        return res;
                    }
                    // Mismatched read-ahead: reclaim back buffer and proceed with requested window.
                    st.back = Some(buf);
                }
                Err(_) => {
                    // Thread panicked; ignore and allocate fresh back buffer if needed.
                }
            }
        }

        let mut front = take_or_alloc_front(&mut st);
        let handle = Arc::clone(&st.handle);
        let req = Arc::clone(&st.request);
        let clock = Arc::clone(&st.clock);
        drop(st);

        let res = fill_async(&handle, &req, &clock, position, &mut front[..length])
            .map(|got| front[..got].to_vec());

        let mut st = lock_unpoison(&self.state);
        st.front = Some(front);
        st.busy = false;
        st.request.check_current(&st.clock)?;
        res
    }

    /// Starts a background read-ahead into the lease's secondary pooled buffer when on the async path.
    pub fn ahead(&self, position: u64, length: usize) -> Result<(), TranscriptError> {
        let mut st = lock_unpoison(&self.state);
        if st.now || st.read_ahead.is_some() || !st.accepting {
            return Ok(());
        }
        validate_window_u64(position, length)?;
        let mut back = take_or_alloc_back(&mut st);
        let handle = Arc::clone(&st.handle);
        let req = Arc::clone(&st.request);
        let clock = Arc::clone(&st.clock);
        let join = thread::spawn(move || {
            let res = fill_async(&handle, &req, &clock, position, &mut back[..length])
                .map(|got| back[..got].to_vec());
            (res, back)
        });
        st.read_ahead = Some(ReadAheadTask {
            position,
            length,
            join,
        });
        Ok(())
    }
}

fn validate_window_u64(position: u64, length: usize) -> Result<(), TranscriptError> {
    const MAX_SAFE_U64: u64 = (1u64 << 53) - 1;
    if position > MAX_SAFE_U64 || length > WINDOW_BYTES {
        return Err(TranscriptError::InvalidWindow);
    }
    Ok(())
}

fn take_or_alloc_front(st: &mut LeaseInternal) -> Vec<u8> {
    if let Some(buf) = st.front.take() {
        return buf;
    }
    alloc_spare_window(&st.reader_inner)
}

fn take_or_alloc_back(st: &mut LeaseInternal) -> Vec<u8> {
    if let Some(buf) = st.back.take() {
        return buf;
    }
    alloc_spare_window(&st.reader_inner)
}

fn alloc_spare_window(inner: &Arc<ReaderInner>) -> Vec<u8> {
    let mut state = lock_unpoison(&inner.state);
    state.spare.pop().unwrap_or_else(|| vec![0u8; WINDOW_BYTES])
}

fn fill_now(
    handle: &Arc<dyn TranscriptHandle>,
    position: u64,
    bytes: &mut [u8],
) -> Result<usize, TranscriptError> {
    let length = bytes.len();
    let mut offset = 0usize;
    while offset < length {
        let pos = position
            .checked_add(offset as u64)
            .ok_or(TranscriptError::InvalidWindow)?;
        let n = handle
            .read_now(&mut bytes[offset..length], pos)
            .unwrap_or_else(|| handle.read(&mut bytes[offset..length], pos))?;
        if n == 0 {
            break;
        }
        offset += n;
    }
    Ok(offset)
}

fn fill_async(
    handle: &Arc<dyn TranscriptHandle>,
    request: &Arc<RequestControl>,
    clock: &Arc<dyn TranscriptClock>,
    position: u64,
    bytes: &mut [u8],
) -> Result<usize, TranscriptError> {
    request.check_current(clock)?;
    let length = bytes.len();
    let mut offset = 0usize;
    while offset < length {
        let pos = position
            .checked_add(offset as u64)
            .ok_or(TranscriptError::InvalidWindow)?;
        let n = handle.read(&mut bytes[offset..length], pos)?;
        request.check_current(clock)?;
        if n == 0 {
            break;
        }
        offset += n;
    }
    Ok(offset)
}

fn timed_locked<V, F>(st: &mut LeaseInternal, is_read: bool, call: F) -> Result<V, TranscriptError>
where
    F: FnOnce(&Arc<dyn TranscriptHandle>) -> Result<V, TranscriptError>,
{
    st.request.check_current(&st.clock)?;
    if !st.accepting {
        return Err(TranscriptError::LeaseClosed);
    }
    let started = st.clock.perf_now_ms();
    let value = match call(&st.handle) {
        Ok(v) => v,
        Err(err) => {
            st.now = false;
            mark_slowed(&st.reader_inner, &st.clock, &st.path, SLOW_FOR_MS);
            return Err(err);
        }
    };
    st.waited = false;
    let slow = st.clock.perf_now_ms() - started > SLOW_MS;
    if slow && st.slow_before {
        st.now = false;
        mark_slowed(&st.reader_inner, &st.clock, &st.path, SLOW_FOR_MS);
    }
    if slow || is_read {
        st.slow_before = slow;
    }
    st.request.check_current(&st.clock)?;
    Ok(value)
}

fn operation_locked<V, F>(st: &mut LeaseInternal, call: F) -> Result<V, TranscriptError>
where
    F: FnOnce(
        &Arc<dyn TranscriptHandle>,
        &Arc<dyn TranscriptIo>,
        &Path,
        bool,
    ) -> Result<V, TranscriptError>,
{
    st.request.check_current(&st.clock)?;
    if !st.accepting {
        return Err(TranscriptError::LeaseClosed);
    }
    if st.busy {
        return Err(TranscriptError::UnorderedOperation);
    }
    st.busy = true;
    st.waited = true;
    let handle = Arc::clone(&st.handle);
    let io = Arc::clone(&st.io);
    let path = st.path.clone();
    let follow = st.follow;
    let res = call(&handle, &io, &path, follow);
    st.busy = false;
    let val = res?;
    st.request.check_current(&st.clock)?;
    Ok(val)
}

fn stat_version_locked(st: &mut LeaseInternal) -> Result<TranscriptVersion, TranscriptError> {
    if st.now {
        let device = st.device;
        let path = st.path.clone();
        let reader_inner = Arc::clone(&st.reader_inner);
        let clock = Arc::clone(&st.clock);
        let stats = timed_locked(st, false, |h| h.stat_now().unwrap_or_else(|| h.stat()))?;
        if Some(stats.dev) != device {
            st.now = false;
            mark_slowed(&reader_inner, &clock, &path, FILESYSTEM_MS);
        }
        transcript_version(&stats).ok_or(TranscriptError::NotPlainFile)
    } else {
        let stats = operation_locked(st, |h, _, _, _| h.stat())?;
        transcript_version(&stats).ok_or(TranscriptError::NotPlainFile)
    }
}

fn path_version_locked(
    st: &mut LeaseInternal,
) -> Result<Option<TranscriptVersion>, TranscriptError> {
    if st.now {
        let path = st.path.clone();
        let follow = st.follow;
        let io = Arc::clone(&st.io);
        let stats = timed_locked(st, false, move |_| {
            io.stat_now(&path, follow)
                .unwrap_or_else(|| io.stat(&path, follow))
        })?;
        Ok(transcript_version(&stats))
    } else {
        let stats = operation_locked(st, |_, io, path, follow| io.stat(path, follow))?;
        Ok(transcript_version(&stats))
    }
}

struct RequestOutcome<T> {
    value: Mutex<Option<Result<T, TranscriptError>>>,
    cv: Condvar,
}

impl<T> RequestOutcome<T> {
    fn new() -> Self {
        Self {
            value: Mutex::new(None),
            cv: Condvar::new(),
        }
    }

    fn resolve(&self, res: Result<T, TranscriptError>) {
        let mut guard = lock_unpoison(&self.value);
        if guard.is_none() {
            *guard = Some(res);
            self.cv.notify_all();
        }
    }
}

/// Handle returned by [`TranscriptReader::submit`], analogous to `Promise<T>`.
pub struct ReadHandle<T> {
    outcome: Arc<RequestOutcome<T>>,
}

impl<T> ReadHandle<T> {
    fn ready(res: Result<T, TranscriptError>) -> Self {
        let outcome = Arc::new(RequestOutcome::new());
        outcome.resolve(res);
        Self { outcome }
    }

    /// Blocks until the read completes, fails, is cancelled, or hits its deadline.
    pub fn join(self) -> Result<T, TranscriptError> {
        let mut guard = lock_unpoison(&self.outcome.value);
        loop {
            if let Some(res) = guard.take() {
                return res;
            }
            guard = wait_unpoison(&self.outcome.cv, guard);
        }
    }

    /// Returns `true` if the handle has already settled.
    pub fn is_settled(&self) -> bool {
        lock_unpoison(&self.outcome.value).is_some()
    }
}

type RunJob = Box<dyn FnOnce(Arc<RequestControl>, bool) + Send>;
type CancelResolver = Box<dyn FnOnce(TranscriptError) + Send>;

struct RequestControl {
    id: u64,
    path: PathBuf,
    live: AtomicBool,
    started: AtomicBool,
    deadline: Mutex<Option<u64>>,
    cancel_cleanup: Mutex<Option<(CancelToken, u64)>>,
    on_cancel_resolve: Mutex<Option<CancelResolver>>,
}

impl RequestControl {
    fn cancel(&self, inner: &Arc<ReaderInner>) {
        if !self.live.swap(false, Ordering::AcqRel) {
            return;
        }
        if let Some((tok, lid)) = lock_unpoison(&self.cancel_cleanup).take() {
            tok.remove_listener(lid);
        }
        if let Some(cb) = lock_unpoison(&self.on_cancel_resolve).take() {
            cb(TranscriptError::Busy(
                "the transcript read was cancelled".to_string(),
            ));
        }
        {
            let mut state = lock_unpoison(&inner.state);
            state.deadlines.remove(&self.id);
            if !self.started.load(Ordering::Acquire)
                && let Some(pos) = state.queue.iter().position(|q| q.control.id == self.id)
            {
                state.queue.remove(pos);
            }
        }
        pump(inner);
    }

    fn check_current(&self, clock: &Arc<dyn TranscriptClock>) -> Result<(), TranscriptError> {
        let deadline = *lock_unpoison(&self.deadline);
        if self.live.load(Ordering::Acquire)
            && let Some(d) = deadline
            && clock.now_ms() >= d
        {
            self.live.store(false, Ordering::Release);
            if let Some(cb) = lock_unpoison(&self.on_cancel_resolve).take() {
                cb(TranscriptError::Busy(
                    "the transcript read was cancelled".to_string(),
                ));
            }
        }
        if !self.live.load(Ordering::Acquire) {
            return Err(TranscriptError::Busy(
                "the transcript read was cancelled".to_string(),
            ));
        }
        Ok(())
    }

    fn set_deadline(&self, inner: &Arc<ReaderInner>, new_deadline: u64) {
        *lock_unpoison(&self.deadline) = Some(new_deadline);
        let mut state = lock_unpoison(&inner.state);
        state.deadlines.insert(self.id, new_deadline);
        inner.timer_cv.notify_one();
    }
}

struct QueuedRequest {
    control: Arc<RequestControl>,
    job: RunJob,
}

struct FsCacheEntry {
    dev: Option<u64>,
    until: u64,
}

struct ReaderState {
    next_id: u64,
    queue: VecDeque<QueuedRequest>,
    active: HashMap<u64, Arc<RequestControl>>,
    paths: HashSet<PathBuf>,
    resetting: bool,
    spare: Vec<Vec<u8>>,
    filesystems: HashMap<PathBuf, FsCacheEntry>,
    slow: HashMap<PathBuf, u64>,
    deadlines: HashMap<u64, u64>,
    admitting: Option<u64>,
    shutdown_timer: bool,
}

struct ReaderInner {
    io: Arc<dyn TranscriptIo>,
    clock: Arc<dyn TranscriptClock>,
    capacity: usize,
    waiting: usize,
    state: Mutex<ReaderState>,
    idle_cv: Condvar,
    timer_cv: Condvar,
}

/// Bounded concurrent transcript reader with per-path serialization, pooled window buffers,
/// read-ahead, cancellation/deadline/budget support, and local-filesystem fast-path.
///
/// Mirrors `TranscriptReader` from `work/ovis/server/transcript-reader.ts`.
pub struct TranscriptReader {
    inner: Arc<ReaderInner>,
    timer_handle: Mutex<Option<JoinHandle<()>>>,
}

impl Default for TranscriptReader {
    fn default() -> Self {
        Self::new(Arc::new(NativeTranscriptIo), 2, 32)
    }
}

impl TranscriptReader {
    /// Creates a new [`TranscriptReader`] using [`SystemClock`].
    pub fn new(io: Arc<dyn TranscriptIo>, capacity: usize, waiting: usize) -> Self {
        Self::with_clock(io, Arc::new(SystemClock::new()), capacity, waiting)
    }

    /// Creates a new [`TranscriptReader`] with an injectable [`TranscriptClock`] (for deterministic tests).
    pub fn with_clock(
        io: Arc<dyn TranscriptIo>,
        clock: Arc<dyn TranscriptClock>,
        capacity: usize,
        waiting: usize,
    ) -> Self {
        let inner = Arc::new(ReaderInner {
            io,
            clock,
            capacity,
            waiting,
            state: Mutex::new(ReaderState {
                next_id: 1,
                queue: VecDeque::new(),
                active: HashMap::new(),
                paths: HashSet::new(),
                resetting: false,
                spare: Vec::new(),
                filesystems: HashMap::new(),
                slow: HashMap::new(),
                deadlines: HashMap::new(),
                admitting: None,
                shutdown_timer: false,
            }),
            idle_cv: Condvar::new(),
            timer_cv: Condvar::new(),
        });

        let weak = Arc::downgrade(&inner);
        let timer_handle = thread::spawn(move || deadline_loop(weak));
        Self {
            inner,
            timer_handle: Mutex::new(Some(timer_handle)),
        }
    }

    /// Submits a transcript read without blocking and returns a [`ReadHandle`].
    pub fn submit<T, F>(
        &self,
        path: impl AsRef<Path>,
        options: ReadOptions,
        work: F,
    ) -> ReadHandle<T>
    where
        T: Send + 'static,
        F: FnOnce(&TranscriptFile) -> Result<T, TranscriptError> + Send + 'static,
    {
        let path_buf = path.as_ref().to_path_buf();
        let now_ms = self.inner.clock.now_ms();
        if options
            .cancel
            .as_ref()
            .is_some_and(CancelToken::is_cancelled)
            || options.deadline.is_some_and(|d| d <= now_ms)
        {
            return ReadHandle::ready(Err(TranscriptError::Busy(
                "the transcript read was cancelled".to_string(),
            )));
        }

        let outcome = Arc::new(RequestOutcome::<T>::new());
        let outcome_for_cancel = Arc::clone(&outcome);
        let outcome_for_run = Arc::clone(&outcome);

        let control = {
            let mut state = lock_unpoison(&self.inner.state);
            if state.queue.len() >= self.inner.waiting
                && (state.active.len() >= self.inner.capacity || state.paths.contains(&path_buf))
            {
                return ReadHandle::ready(Err(TranscriptError::Busy(
                    "the transcript reader is busy".to_string(),
                )));
            }
            let id = state.next_id;
            state.next_id += 1;
            Arc::new(RequestControl {
                id,
                path: path_buf.clone(),
                live: AtomicBool::new(true),
                started: AtomicBool::new(false),
                deadline: Mutex::new(options.deadline),
                cancel_cleanup: Mutex::new(None),
                on_cancel_resolve: Mutex::new(Some(Box::new(move |err| {
                    outcome_for_cancel.resolve(Err(err));
                }))),
            })
        };

        if let Some(tok) = &options.cancel {
            let inner_clone = Arc::clone(&self.inner);
            let ctrl_clone = Arc::clone(&control);
            if let Some(lid) = tok.on_cancel(move || ctrl_clone.cancel(&inner_clone)) {
                *lock_unpoison(&control.cancel_cleanup) = Some((tok.clone(), lid));
                if !control.live.load(Ordering::Acquire)
                    && let Some((t, id)) = lock_unpoison(&control.cancel_cleanup).take()
                {
                    t.remove_listener(id);
                }
            }
        }

        let inner_for_run = Arc::clone(&self.inner);
        let budget = options.budget;
        let follow = options.follow;
        let job: RunJob = Box::new(move |ctrl, immediate| {
            run_request(
                inner_for_run,
                ctrl,
                immediate,
                budget,
                follow,
                work,
                outcome_for_run,
            );
        });

        {
            let mut state = lock_unpoison(&self.inner.state);
            if let Some(d) = options.deadline {
                state.deadlines.insert(control.id, d);
                self.inner.timer_cv.notify_one();
            }
            state.queue.push_back(QueuedRequest {
                control: Arc::clone(&control),
                job,
            });
            state.admitting = Some(control.id);
        }

        pump(&self.inner);

        {
            let mut state = lock_unpoison(&self.inner.state);
            state.admitting = None;
        }

        ReadHandle { outcome }
    }

    /// Submits a transcript read and blocks until it finishes.
    pub fn read<T, F>(
        &self,
        path: impl AsRef<Path>,
        options: ReadOptions,
        work: F,
    ) -> Result<T, TranscriptError>
    where
        T: Send + 'static,
        F: FnOnce(&TranscriptFile) -> Result<T, TranscriptError> + Send + 'static,
    {
        self.submit(path, options, work).join()
    }

    /// Manually triggers deadline checks (useful in tests with a fake/manual [`TranscriptClock`]).
    pub fn tick_deadlines(&self) {
        check_expired_deadlines(&self.inner);
    }

    /// Clears buffer pool and caches, and cancels all queued and active requests.
    pub fn reset(&self) {
        let to_cancel: Vec<Arc<RequestControl>> = {
            let mut state = lock_unpoison(&self.inner.state);
            state.spare.clear();
            state.filesystems.clear();
            state.slow.clear();
            state.resetting = true;
            let mut list: Vec<Arc<RequestControl>> =
                state.queue.iter().map(|q| Arc::clone(&q.control)).collect();
            list.extend(state.active.values().cloned());
            list
        };
        for ctrl in to_cancel {
            ctrl.cancel(&self.inner);
        }
        {
            let mut state = lock_unpoison(&self.inner.state);
            state.resetting = false;
        }
        pump(&self.inner);
    }

    /// Blocks until no reads are active or waiting (`settled()`).
    pub fn settled(&self) {
        let mut state = lock_unpoison(&self.inner.state);
        while !state.active.is_empty() || !state.queue.is_empty() {
            state = wait_unpoison(&self.inner.idle_cv, state);
        }
    }

    /// Returns the number of pooled spare window buffers currently retained.
    pub fn spare_count(&self) -> usize {
        lock_unpoison(&self.inner.state).spare.len()
    }

    /// Returns `{ active, waiting, paths }` (`size()`).
    pub fn size(&self) -> ReaderSize {
        let state = lock_unpoison(&self.inner.state);
        ReaderSize {
            active: state.active.len(),
            waiting: state.queue.len(),
            paths: state.paths.len(),
        }
    }
}

impl Drop for TranscriptReader {
    fn drop(&mut self) {
        {
            let mut state = lock_unpoison(&self.inner.state);
            state.shutdown_timer = true;
            self.inner.timer_cv.notify_all();
        }
        if let Some(handle) = lock_unpoison(&self.timer_handle).take() {
            let _ = handle.join();
        }
    }
}

enum NearLookup {
    Remote,
    Cached(Option<u64>),
    NeedLookup(PathBuf),
}

fn near_check(inner: &Arc<ReaderInner>, path: &Path) -> NearLookup {
    if !inner.io.supports_now() {
        return NearLookup::Remote;
    }
    let now_ms = inner.clock.now_ms();
    let mut state = lock_unpoison(&inner.state);
    if let Some(&until) = state.slow.get(path) {
        if now_ms < until {
            return NearLookup::Remote;
        }
        state.slow.remove(path);
    }
    let dir = path.parent().unwrap_or_else(|| Path::new("")).to_path_buf();
    if let Some(known) = state.filesystems.get(&dir)
        && now_ms < known.until
    {
        return NearLookup::Cached(known.dev);
    }
    NearLookup::NeedLookup(dir)
}

fn cache_filesystem(inner: &Arc<ReaderInner>, dir: PathBuf, dev: Option<u64>) {
    let now_ms = inner.clock.now_ms();
    let mut state = lock_unpoison(&inner.state);
    if state.filesystems.len() >= 256 {
        state.filesystems.clear();
    }
    state.filesystems.insert(
        dir,
        FsCacheEntry {
            dev,
            until: now_ms.saturating_add(FILESYSTEM_MS),
        },
    );
}

fn mark_slowed(inner: &Arc<ReaderInner>, clock: &Arc<dyn TranscriptClock>, path: &Path, ms: u64) {
    let now_ms = clock.now_ms();
    let mut state = lock_unpoison(&inner.state);
    if state.slow.len() >= 256 {
        state.slow.clear();
    }
    state
        .slow
        .insert(path.to_path_buf(), now_ms.saturating_add(ms));
}

fn run_request<T, F>(
    inner: Arc<ReaderInner>,
    control: Arc<RequestControl>,
    immediate: bool,
    budget: Option<u64>,
    follow: bool,
    work: F,
    outcome: Arc<RequestOutcome<T>>,
) where
    T: Send + 'static,
    F: FnOnce(&TranscriptFile) -> Result<T, TranscriptError> + Send + 'static,
{
    if let Some(b) = budget {
        let now = inner.clock.now_ms();
        let current_deadline = *lock_unpoison(&control.deadline);
        let next = match current_deadline {
            Some(d) => d.min(now.saturating_add(b)),
            None => now.saturating_add(b),
        };
        control.set_deadline(&inner, next);
    }

    let effective_deadline = *lock_unpoison(&control.deadline);
    let path = control.path.clone();

    let mut opened_handle: Option<Arc<dyn TranscriptHandle>> = None;
    let mut close_now = false;
    let mut lease_state: Option<Arc<Mutex<LeaseInternal>>> = None;

    let result: Result<T, TranscriptError> = (|| {
        let near = near_check(&inner, &path);
        let (handle, device, direct, slow_open) = match near {
            NearLookup::Remote => {
                let h = inner.io.open(&path)?;
                (h, None, false, false)
            }
            NearLookup::Cached(dev) => {
                if dev.is_some() {
                    let started = inner.clock.perf_now_ms();
                    let h = match inner.io.open_now(&path) {
                        Some(Ok(h)) => h,
                        Some(Err(err)) => {
                            mark_slowed(&inner, &inner.clock, &path, SLOW_FOR_MS);
                            return Err(err);
                        }
                        None => inner.io.open(&path)?,
                    };
                    close_now = true;
                    let slow = inner.clock.perf_now_ms() - started > SLOW_MS;
                    if slow {
                        mark_slowed(&inner, &inner.clock, &path, SLOW_FOR_MS);
                    }
                    let is_direct = h.has_now();
                    (h, dev, is_direct, slow)
                } else {
                    let h = inner.io.open(&path)?;
                    (h, None, false, false)
                }
            }
            NearLookup::NeedLookup(dir) => {
                // Run filesystem lookup concurrently with open(), just like Promise.all([near, open])
                let io_fs = Arc::clone(&inner.io);
                let dir_clone = dir.clone();
                let fs_thread = thread::spawn(move || match io_fs.filesystem(&dir_clone) {
                    Some(Ok(info)) if info.local => Some(info.dev),
                    _ => None,
                });
                let open_res = inner.io.open(&path);
                let found_dev = fs_thread.join().ok().flatten();
                cache_filesystem(&inner, dir, found_dev);
                let h = open_res?;
                let is_direct = found_dev.is_some() && h.has_now();
                (h, found_dev, is_direct, false)
            }
        };

        opened_handle = Some(Arc::clone(&handle));
        control.check_current(&inner.clock)?;

        let now = direct && !slow_open;
        let internal = Arc::new(Mutex::new(LeaseInternal {
            path: path.clone(),
            follow,
            io: Arc::clone(&inner.io),
            clock: Arc::clone(&inner.clock),
            handle: Arc::clone(&handle),
            request: Arc::clone(&control),
            reader_inner: Arc::clone(&inner),
            device,
            now,
            slow_before: false,
            waited: true,
            accepting: true,
            busy: false,
            front: None,
            back: None,
            read_ahead: None,
        }));
        lease_state = Some(Arc::clone(&internal));

        let before = {
            let mut st = lock_unpoison(&internal);
            stat_version_locked(&mut st)?
        };
        let named = {
            let mut st = lock_unpoison(&internal);
            path_version_locked(&mut st)?
        };
        if named.as_ref().is_none_or(|v| v.id != before.id) {
            return Err(TranscriptError::Replaced);
        }
        {
            let mut st = lock_unpoison(&internal);
            st.waited = !immediate || !st.now;
        }

        let file = TranscriptFile {
            initial: before,
            deadline: effective_deadline,
            state: Arc::clone(&internal),
        };
        let value = work(&file)?;
        control.check_current(&inner.clock)?;
        Ok(value)
    })();

    // Finally phase: stop accepting, await any read-ahead, close handle, return buffers, release lease.
    let mut front_buf = None;
    let mut back_buf = None;
    if let Some(internal) = lease_state {
        let pending_ahead = {
            let mut st = lock_unpoison(&internal);
            st.accepting = false;
            st.read_ahead.take()
        };
        if let Some(ra) = pending_ahead
            && let Ok((_, buf)) = ra.join.join()
        {
            back_buf = Some(buf);
        }
        let mut st = lock_unpoison(&internal);
        front_buf = st.front.take();
        if back_buf.is_none() {
            back_buf = st.back.take();
        }
    }

    let mut final_result = result;
    if let Some(handle) = opened_handle {
        let started = inner.clock.perf_now_ms();
        let close_res = handle.close();
        if close_now && inner.clock.perf_now_ms() - started > SLOW_MS {
            mark_slowed(&inner, &inner.clock, &path, SLOW_FOR_MS);
        }
        if let Err(err) = close_res {
            if close_now {
                mark_slowed(&inner, &inner.clock, &path, SLOW_FOR_MS);
            }
            if final_result.is_ok() {
                final_result = Err(err);
            }
        }
    }

    // Re-check deadline after close settles, before releasing lease / publishing result.
    let deadline_after_close = *lock_unpoison(&control.deadline);
    if control.live.load(Ordering::Acquire)
        && let Some(d) = deadline_after_close
        && inner.clock.now_ms() >= d
    {
        control.live.store(false, Ordering::Release);
        if let Some(cb) = lock_unpoison(&control.on_cancel_resolve).take() {
            cb(TranscriptError::Busy(
                "the transcript read was cancelled".to_string(),
            ));
        }
    }

    {
        let mut state = lock_unpoison(&inner.state);
        if let Some(b) = front_buf {
            state.spare.push(b);
        }
        if let Some(b) = back_buf {
            state.spare.push(b);
        }
        state.active.remove(&control.id);
        state.paths.remove(&path);
        state.deadlines.remove(&control.id);
    }

    if control.live.swap(false, Ordering::AcqRel) {
        if let Some((tok, lid)) = lock_unpoison(&control.cancel_cleanup).take() {
            tok.remove_listener(lid);
        }
        let _ = lock_unpoison(&control.on_cancel_resolve).take();
        outcome.resolve(final_result);
    }

    pump(&inner);
}

fn pump(inner: &Arc<ReaderInner>) {
    let mut to_spawn: Vec<(Arc<RequestControl>, RunJob, bool)> = Vec::new();
    {
        let mut state = lock_unpoison(&inner.state);
        if state.resetting {
            return;
        }
        if state.active.is_empty() && state.queue.is_empty() {
            inner.idle_cv.notify_all();
        }
        while state.active.len() < inner.capacity {
            let Some(pos) = state
                .queue
                .iter()
                .position(|q| !state.paths.contains(&q.control.path))
            else {
                break;
            };
            let Some(item) = state.queue.remove(pos) else {
                break;
            };
            let immediate = state.admitting == Some(item.control.id);
            item.control.started.store(true, Ordering::Release);
            state
                .active
                .insert(item.control.id, Arc::clone(&item.control));
            state.paths.insert(item.control.path.clone());
            to_spawn.push((item.control, item.job, immediate));
        }
    }

    for (ctrl, job, immediate) in to_spawn {
        thread::spawn(move || {
            job(ctrl, immediate);
        });
    }
}

fn check_expired_deadlines(inner: &Arc<ReaderInner>) {
    let now_ms = inner.clock.now_ms();
    let expired: Vec<Arc<RequestControl>> = {
        let state = lock_unpoison(&inner.state);
        let mut due = Vec::new();
        for (&id, &deadline) in &state.deadlines {
            if deadline <= now_ms {
                if let Some(ctrl) = state.active.get(&id) {
                    due.push(Arc::clone(ctrl));
                } else if let Some(q) = state.queue.iter().find(|q| q.control.id == id) {
                    due.push(Arc::clone(&q.control));
                }
            }
        }
        due
    };
    for ctrl in expired {
        ctrl.cancel(inner);
    }
}

fn deadline_loop(weak: Weak<ReaderInner>) {
    loop {
        let Some(inner) = weak.upgrade() else {
            return;
        };
        let wait_dur = {
            let mut state = lock_unpoison(&inner.state);
            loop {
                if state.shutdown_timer {
                    return;
                }
                if !inner.clock.is_real_time() {
                    // For fake/manual clocks, wait until notified (tick_deadlines handles expiry).
                    state = wait_unpoison(&inner.timer_cv, state);
                    continue;
                }
                let now_ms = inner.clock.now_ms();
                let mut earliest: Option<u64> = None;
                let mut has_due = false;
                for &d in state.deadlines.values() {
                    if d <= now_ms {
                        has_due = true;
                        break;
                    }
                    earliest = Some(match earliest {
                        Some(cur) => cur.min(d),
                        None => d,
                    });
                }
                if has_due {
                    break None;
                }
                if let Some(next_at) = earliest {
                    let ms = next_at.saturating_sub(now_ms).max(1);
                    break Some(Duration::from_millis(ms));
                }
                state = wait_unpoison(&inner.timer_cv, state);
            }
        };

        if let Some(dur) = wait_dur {
            let state = lock_unpoison(&inner.state);
            if !state.shutdown_timer {
                let _ = wait_timeout_unpoison(&inner.timer_cv, state, dur);
            }
        }
        check_expired_deadlines(&inner);
    }
}

fn lock_unpoison<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

fn wait_unpoison<'a, T>(
    cv: &Condvar,
    guard: std::sync::MutexGuard<'a, T>,
) -> std::sync::MutexGuard<'a, T> {
    cv.wait(guard)
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

fn wait_timeout_unpoison<'a, T>(
    cv: &Condvar,
    guard: std::sync::MutexGuard<'a, T>,
    dur: Duration,
) -> (std::sync::MutexGuard<'a, T>, std::sync::WaitTimeoutResult) {
    cv.wait_timeout(guard, dur)
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}
