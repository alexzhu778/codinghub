//! File browsing, path security boundaries, Unicode NFC/NFD lookup, range serving,
//! sandboxed HTML local-asset embedding, and page media grants (1:1 port of `file-view.ts`).

use std::collections::{HashMap, HashSet, VecDeque};
use std::fs::{self, File, OpenOptions};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicI32, AtomicU64, Ordering};
use std::sync::{Arc, LazyLock, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

#[cfg(unix)]
use std::os::unix::fs::{FileExt, MetadataExt, OpenOptionsExt};
#[cfg(unix)]
use std::os::unix::io::AsRawFd;

use base64::Engine as _;
use base64::engine::general_purpose::{STANDARD as BASE64_STANDARD, URL_SAFE_NO_PAD};
use indexmap::IndexMap;
use regex::Regex;
use serde::{Deserialize, Serialize};

use crate::error::FileViewError;
use crate::js_blank::{is_js_whitespace, js_trim};
use crate::unicode_norm::to_nfc;
use crate::windows_share::{
    other_hosts_share, posix_relative, posix_resolve, win32_is_absolute, win32_resolve,
};

/// Number of leading bytes sniffed to distinguish text from binary for untyped files.
pub const SNIFF_BYTES: usize = 8192;
/// Maximum number of Unicode form candidates returned by `paths_by_name`.
pub const MAX_NAME_MATCHES: usize = 10;
/// Maximum size of a single embedded asset in `page_with_local_files` (8 MiB).
pub const EMBED_FILE_BYTES: u64 = 8 * 1024 * 1024;
/// Maximum total embedded asset bytes per HTML page (32 MiB).
pub const EMBED_TOTAL_BYTES: u64 = 32 * 1024 * 1024;
/// Maximum HTML page size eligible for local-asset embedding (8 MiB).
pub const EMBED_PAGE_BYTES: u64 = 8 * 1024 * 1024;
/// Maximum distinct URLs resolved per rendered HTML page.
pub const EMBED_REFS: usize = 1_000;

/// URL prefix for temporary per-render page media addresses.
pub const PAGE_MEDIA_PATH: &str = "/api/fs/page-media/";
/// Lifetime of a page media address in milliseconds (30 minutes, never extended).
pub const PAGE_MEDIA_LIFETIME_MS: u64 = 30 * 60 * 1000;
/// Maximum concurrent page media addresses retained in memory.
pub const PAGE_MEDIA_ADDRESSES: usize = 4_096;
/// Maximum distinct media files streamed per rendered HTML page.
pub const PAGE_MEDIA_PER_RENDER: usize = 50;
/// Chunk size used when streaming files from a descriptor (256 KiB).
pub const STREAM_CHUNK_BYTES: usize = 256 * 1024;
/// Fast-disk probe threshold in milliseconds.
pub const FAST_DISK_MS: u64 = 50;
/// Probe size in bytes for fast-disk detection.
const PROBE_BYTES: usize = 64 * 1024;

/// Content-Security-Policy for non-HTML, non-PDF files served by `file_headers`.
pub const FILE_POLICY: &str = "sandbox; default-src 'none'; img-src 'self' data:; media-src 'self'; style-src 'unsafe-inline'";

const WALK_MAX_ENTRIES: usize = 5_000;
const WALK_MAX_FOLDER_ENTRIES: usize = 1_000;
const WALK_MAX_DEPTH: usize = 6;
const WALK_SKIP: [&str; 5] = [".git", "node_modules", "dist", "target", ".venv"];

static TEXT_TYPES_RE: LazyLock<Option<Regex>> = LazyLock::new(|| {
    Regex::new(
        r"^(?:text/|application/(?:json|javascript|typescript|xml|x-sh|toml|yaml|x-yaml|sql)|image/svg\+xml)",
    )
    .ok()
});

static PAGE_MEDIA_ROUTE_RE: LazyLock<Option<Regex>> =
    LazyLock::new(|| Regex::new(r"^/api/fs/page-media/[A-Za-z0-9_-]{32}$").ok());

static HOST_RE: LazyLock<Option<Regex>> =
    LazyLock::new(|| Regex::new(r"(?i)^(?:[a-z0-9.-]+|\[[0-9a-f:.]+\])(?::\d{1,5})?$").ok());

static BYTE_RANGE_RE: LazyLock<Option<Regex>> =
    LazyLock::new(|| Regex::new(r"(?i)^bytes=(\d*)-(\d*)$").ok());

static URL_SCHEME_RE: LazyLock<Option<Regex>> =
    LazyLock::new(|| Regex::new(r"(?i)^[a-z][a-z0-9+.-]*:").ok());

static DRIVE_PREFIX_RE: LazyLock<Option<Regex>> = LazyLock::new(|| Regex::new(r"(?i)^[a-z]:").ok());

static SCRIPT_RUNS_RE: LazyLock<Option<Regex>> = LazyLock::new(|| {
    Regex::new(r"(?i)^(?:module|(?:text|application)/(?:x-)?(?:java|ecma)script)?$").ok()
});

/// File classification and metadata shared with `ovis-file-reader`.
pub use ovis_file_reader::file_pool::{FileInfo, FileKind};

/// Result of locating a file by exact, Unicode-variant, or suffix lookup.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum LocatedFile {
    Info {
        info: FileInfo,
        #[serde(skip_serializing_if = "Option::is_none")]
        within: Option<String>,
    },
    Candidates {
        candidates: Vec<String>,
    },
}

/// Path resolution platform rules.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PathRules {
    Posix,
    Win32,
}

/// Parsed HTTP `Range` header result (RFC 9110 §14).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum ByteRange {
    /// Serve the entire file (no Range, If-Range present, empty file, or unsupported Range syntax).
    Whole,
    /// Inclusive `[start, end]` byte range.
    Range { start: u64, end: u64 },
    /// Range starts past EOF or suffix length is 0 (HTTP 416).
    Unsatisfiable,
}

/// Identity of the client/device that rendered an HTML page.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PageMediaOwner {
    pub client: Option<String>,
    pub device: Option<String>,
}

/// Media configuration passed to `page_with_local_files`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PageMedia {
    pub source: String,
    pub client: Option<String>,
    pub device: Option<String>,
}

impl PageMedia {
    #[must_use]
    pub fn owner(&self) -> PageMediaOwner {
        PageMediaOwner {
            client: self.client.clone(),
            device: self.device.clone(),
        }
    }
}

/// Stored metadata for a per-render page media token.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PageMediaEntry {
    pub requested: String,
    pub roots: Vec<String>,
    pub mime: String,
    pub expires: u64,
    pub dev: u64,
    pub ino: u64,
    pub size: u64,
    pub mtime_ns: i128,
    pub client: Option<String>,
    pub device: Option<String>,
}

/// A granted `(token, entry)` pair returned by `page_with_local_files`.
pub type PageMediaGrant = (String, PageMediaEntry);

/// Key used to revoke page media grants (`forget_page_media`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MediaOwnerKey {
    Device(String),
    Client(Option<String>),
}

/// Snapshot of file descriptor stat fields (mirrors `BigIntStats` in TS).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FileStatSnapshot {
    pub is_file: bool,
    pub dev: u64,
    pub ino: u64,
    pub size: u64,
    pub mtime_ns: i128,
    pub mtime_ms: i64,
}

/// An opened, boundary-verified regular file descriptor.
pub struct AuthorizedFile {
    file_handle: Option<File>,
    pub requested: String,
    pub file: String,
    pub roots: Vec<String>,
    pub mime: String,
    pub dev: u64,
    pub ino: u64,
    pub size: u64,
    pub mtime_ns: i128,
    pub mtime_ms: i64,
    closed_hook: Option<FdHook>,
    closed: bool,
}

impl AuthorizedFile {
    /// Returns a reference to the underlying open file handle if still owned.
    #[must_use]
    pub fn file(&self) -> Option<&File> {
        self.file_handle.as_ref()
    }

    /// Transfers ownership of the underlying `File` out without firing the close hook.
    pub(crate) fn take_file_without_close(mut self) -> Option<File> {
        self.closed = true;
        self.file_handle.take()
    }

    /// Returns the underlying raw file descriptor on Unix.
    #[cfg(unix)]
    #[must_use]
    pub fn raw_fd(&self) -> i32 {
        self.file_handle.as_ref().map_or(-1, AsRawFd::as_raw_fd)
    }

    /// Consumes the handle, explicitly triggering the close hook once.
    pub fn close(mut self) {
        self.mark_closed();
    }

    fn mark_closed(&mut self) {
        if !self.closed {
            self.closed = true;
            #[cfg(unix)]
            let fd = self.file_handle.as_ref().map_or(-1, AsRawFd::as_raw_fd);
            #[cfg(not(unix))]
            let fd = -1;
            let _ = self.file_handle.take();
            if let Some(hook) = &self.closed_hook {
                hook(fd);
            }
        }
    }
}

impl std::fmt::Debug for AuthorizedFile {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("AuthorizedFile")
            .field("requested", &self.requested)
            .field("file", &self.file)
            .field("mime", &self.mime)
            .field("dev", &self.dev)
            .field("ino", &self.ino)
            .field("size", &self.size)
            .finish()
    }
}

impl Drop for AuthorizedFile {
    fn drop(&mut self) {
        self.mark_closed();
    }
}

/// Hook callback receiving a path string.
pub type PathHook = Arc<dyn Fn(&str) + Send + Sync>;
/// Hook callback receiving a raw file descriptor.
pub type FdHook = Arc<dyn Fn(i32) + Send + Sync>;
/// Hook callback overriding `fstat` on an open file.
pub type FstatHook = Arc<dyn Fn(&File) -> std::io::Result<FileStatSnapshot> + Send + Sync>;
/// Hook callback overriding `readlink`.
pub type ReadlinkHook = Arc<dyn Fn(&str) -> std::io::Result<String> + Send + Sync>;
/// Hook callback overriding positioned `read_at`.
pub type ReadAtHook = Arc<dyn Fn(&File, &mut [u8], u64) -> std::io::Result<usize> + Send + Sync>;
type AssetLoader<'a> = &'a dyn Fn(&str, fn(&str) -> bool, u64) -> Option<PageAsset>;

/// Test/injection hooks mirroring `pageFileHooks` in `file-view.ts`.
#[derive(Default, Clone)]
pub struct PageFileHooks {
    pub platform: Option<String>,
    pub uid: Option<Option<u32>>,
    pub media_roots_env: Option<String>,
    pub page_folder: Option<PathHook>,
    pub page_opened: Option<FdHook>,
    pub after_resolve: Option<PathHook>,
    pub after_open: Option<PathHook>,
    pub before_identity: Option<PathHook>,
    pub after_authorize: Option<PathHook>,
    pub fstat: Option<FstatHook>,
    pub readlink: Option<ReadlinkHook>,
    pub read_at: Option<ReadAtHook>,
    pub fast_disk_ms: Option<i64>,
    pub open_files: Option<Option<usize>>,
    pub opened: Option<FdHook>,
    pub closed: Option<FdHook>,
}

/// HTTP-like request metadata passed to `file_response` / `page_media_response`.
#[derive(Debug, Clone, Default)]
pub struct FileRequest {
    pub method: String,
    pub range: Option<String>,
    pub if_range: bool,
}

impl FileRequest {
    #[must_use]
    pub fn get() -> Self {
        Self {
            method: "GET".to_owned(),
            range: None,
            if_range: false,
        }
    }

    #[must_use]
    pub fn head() -> Self {
        Self {
            method: "HEAD".to_owned(),
            range: None,
            if_range: false,
        }
    }

    #[must_use]
    pub fn with_range(mut self, range: impl Into<String>) -> Self {
        self.range = Some(range.into());
        self
    }

    #[must_use]
    pub fn with_if_range(mut self, if_range: bool) -> Self {
        self.if_range = if_range;
        self
    }
}

/// Headers and computed `content-type` produced by `file_headers`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FileHeaders {
    pub headers: IndexMap<String, String>,
    pub content_type: String,
}

/// Unchanged-file check parameters for `DescriptorStream`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct UnchangedGuard {
    pub size: u64,
    pub mtime_ns: i128,
}

/// Chunked reader backed by an open `File` descriptor (mirrors `descriptorBody`).
pub struct DescriptorStream {
    file: File,
    position: u64,
    left: u64,
    unchanged: Option<UnchangedGuard>,
    hooks: PageFileHooks,
    closed: bool,
}

impl DescriptorStream {
    fn new(
        file: File,
        start: u64,
        length: u64,
        unchanged: Option<UnchangedGuard>,
        hooks: PageFileHooks,
    ) -> Self {
        Self {
            file,
            position: start,
            left: length,
            unchanged,
            hooks,
            closed: false,
        }
    }

    fn finish(&mut self) {
        if !self.closed {
            self.closed = true;
            #[cfg(unix)]
            let fd = self.file.as_raw_fd();
            #[cfg(not(unix))]
            let fd = -1;
            if let Some(hook) = &self.hooks.closed {
                hook(fd);
            }
        }
    }

    /// Reads the next chunk (at most `STREAM_CHUNK_BYTES`). Returns `Ok(None)` at EOF.
    pub fn next_chunk(&mut self) -> Result<Option<Vec<u8>>, FileViewError> {
        if self.closed || self.left == 0 {
            self.finish();
            return Ok(None);
        }
        let want =
            usize::try_from(self.left.min(STREAM_CHUNK_BYTES as u64)).unwrap_or(STREAM_CHUNK_BYTES);
        let mut buf = vec![0u8; want];
        let read_res = if let Some(hook) = &self.hooks.read_at {
            hook(&self.file, &mut buf, self.position)
        } else {
            read_file_at(&self.file, &mut buf, self.position)
        };
        let n = match read_res {
            Ok(0) => {
                self.finish();
                return Err(FileViewError::UnexpectedEof);
            }
            Ok(n) => n,
            Err(err) => {
                self.finish();
                return Err(FileViewError::Io(err));
            }
        };
        if let Some(guard) = self.unchanged {
            let now = match fstat_file(&self.file, &self.hooks) {
                Ok(s) => s,
                Err(err) => {
                    self.finish();
                    return Err(FileViewError::Io(err));
                }
            };
            if now.size != guard.size || now.mtime_ns != guard.mtime_ns {
                self.finish();
                return Err(FileViewError::FileChanged {
                    path: "<descriptor>".to_owned(),
                });
            }
        }
        buf.truncate(n);
        self.position = self.position.saturating_add(n as u64);
        self.left = self.left.saturating_sub(n as u64);
        if self.left == 0 {
            self.finish();
        }
        Ok(Some(buf))
    }

    /// Reads all remaining chunks into a single byte vector.
    pub fn collect_all(mut self) -> Result<Vec<u8>, FileViewError> {
        let mut out = Vec::new();
        while let Some(chunk) = self.next_chunk()? {
            out.extend_from_slice(&chunk);
        }
        Ok(out)
    }

    /// Cancels the stream and closes its descriptor once.
    pub fn cancel(mut self) {
        self.finish();
    }
}

impl Drop for DescriptorStream {
    fn drop(&mut self) {
        self.finish();
    }
}

/// Body of a `FileResponse`.
pub enum ResponseBody {
    Empty,
    Bytes(Vec<u8>),
    Stream(Box<DescriptorStream>),
}

impl ResponseBody {
    /// Consumes the body and returns all bytes.
    pub fn into_bytes(self) -> Result<Vec<u8>, FileViewError> {
        match self {
            Self::Empty => Ok(Vec::new()),
            Self::Bytes(b) => Ok(b),
            Self::Stream(s) => s.collect_all(),
        }
    }

    /// Consumes the body and decodes it as UTF-8 text.
    pub fn into_text(self) -> Result<String, FileViewError> {
        let bytes = self.into_bytes()?;
        Ok(String::from_utf8_lossy(&bytes).into_owned())
    }

    /// Cancels and releases any underlying descriptor.
    pub fn cancel(self) {
        if let Self::Stream(s) = self {
            s.cancel();
        }
    }
}

/// Complete response returned by `file_response` and `page_media_response`.
pub struct FileResponse {
    pub status: u16,
    pub headers: IndexMap<String, String>,
    pub body: ResponseBody,
}

impl FileResponse {
    #[must_use]
    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .get(&name.to_ascii_lowercase())
            .map(String::as_str)
    }
}

// ---------------------------------------------------------------------------
// Platform / OS helpers (100% safe Rust)
// ---------------------------------------------------------------------------

#[cfg(target_os = "linux")]
const fn current_platform_name() -> &'static str {
    "linux"
}

#[cfg(target_os = "macos")]
const fn current_platform_name() -> &'static str {
    "darwin"
}

#[cfg(target_os = "windows")]
const fn current_platform_name() -> &'static str {
    "win32"
}

#[cfg(not(any(target_os = "linux", target_os = "macos", target_os = "windows")))]
const fn current_platform_name() -> &'static str {
    "other"
}

/// Returns the active platform name (honoring `hooks.platform`).
#[must_use]
pub fn effective_platform(hooks: &PageFileHooks) -> &str {
    hooks.platform.as_deref().unwrap_or(current_platform_name())
}

/// Returns the current process's effective/real UID without `unsafe` code.
#[must_use]
pub fn current_uid() -> Option<u32> {
    #[cfg(target_os = "linux")]
    {
        if let Ok(status) = fs::read_to_string("/proc/self/status") {
            for line in status.lines() {
                if let Some(rest) = line.strip_prefix("Uid:") {
                    let first = rest.split_ascii_whitespace().next()?;
                    if let Ok(uid) = first.parse::<u32>() {
                        return Some(uid);
                    }
                }
            }
        }
    }
    #[cfg(unix)]
    {
        if let Ok(out) = Command::new("id").arg("-u").output()
            && out.status.success()
            && let Ok(s) = String::from_utf8(out.stdout)
            && let Ok(uid) = js_trim(&s).parse::<u32>()
        {
            return Some(uid);
        }
    }
    None
}

/// Returns the current Unix epoch time in milliseconds.
#[must_use]
pub fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX))
}

/// Formats a Unix timestamp in milliseconds as an ISO-8601 UTC string (`YYYY-MM-DDTHH:MM:SS.sssZ`),
/// matching JavaScript `new Date(ms).toISOString()`.
#[must_use]
pub fn format_iso_utc_ms(ms: i64) -> String {
    let total_secs = ms.div_euclid(1000);
    let millis = ms.rem_euclid(1000);
    let days = total_secs.div_euclid(86_400);
    let secs_of_day = total_secs.rem_euclid(86_400);
    let hour = secs_of_day / 3600;
    let minute = (secs_of_day % 3600) / 60;
    let second = secs_of_day % 60;

    // Howard Hinnant civil-from-days algorithm
    let z = days + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = (z - era * 146_097) as u64;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = (yoe as i64) + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = if month <= 2 { y + 1 } else { y };

    format!("{year:04}-{month:02}-{day:02}T{hour:02}:{minute:02}:{second:02}.{millis:03}Z")
}

#[cfg(unix)]
fn metadata_to_snapshot(meta: &fs::Metadata) -> FileStatSnapshot {
    let mtime_sec = meta.mtime();
    let mtime_nsec = meta.mtime_nsec();
    let mtime_ns = i128::from(mtime_sec) * 1_000_000_000 + i128::from(mtime_nsec);
    let mtime_ms = mtime_sec
        .saturating_mul(1000)
        .saturating_add(mtime_nsec / 1_000_000);
    FileStatSnapshot {
        is_file: meta.is_file(),
        dev: meta.dev(),
        ino: meta.ino(),
        size: meta.size(),
        mtime_ns,
        mtime_ms,
    }
}

#[cfg(not(unix))]
fn metadata_to_snapshot(meta: &fs::Metadata) -> FileStatSnapshot {
    let mtime_ms = meta
        .modified()
        .ok()
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map_or(0, |d| i64::try_from(d.as_millis()).unwrap_or(0));
    FileStatSnapshot {
        is_file: meta.is_file(),
        dev: 0,
        ino: 1,
        size: meta.len(),
        mtime_ns: i128::from(mtime_ms) * 1_000_000,
        mtime_ms,
    }
}

fn fstat_file(file: &File, hooks: &PageFileHooks) -> std::io::Result<FileStatSnapshot> {
    if let Some(hook) = &hooks.fstat {
        return hook(file);
    }
    let meta = file.metadata()?;
    Ok(metadata_to_snapshot(&meta))
}

#[cfg(unix)]
fn read_file_at(file: &File, buf: &mut [u8], offset: u64) -> std::io::Result<usize> {
    file.read_at(buf, offset)
}

#[cfg(not(unix))]
fn read_file_at(file: &File, buf: &mut [u8], offset: u64) -> std::io::Result<usize> {
    use std::io::Seek;
    let mut f = file.try_clone()?;
    f.seek(std::io::SeekFrom::Start(offset))?;
    f.read(buf)
}

#[cfg(all(target_os = "linux", any(target_arch = "x86_64", target_arch = "x86")))]
pub(crate) const O_NONBLOCK_FLAG: i32 = 0o4000;
#[cfg(all(target_os = "linux", any(target_arch = "x86_64", target_arch = "x86")))]
pub(crate) const O_NOFOLLOW_FLAG: i32 = 0o400000;
#[cfg(all(target_os = "linux", any(target_arch = "x86_64", target_arch = "x86")))]
pub(crate) const O_DIRECTORY_FLAG: i32 = 0o200000;

#[cfg(all(target_os = "linux", target_arch = "aarch64"))]
pub(crate) const O_NONBLOCK_FLAG: i32 = 0o4000;
#[cfg(all(target_os = "linux", target_arch = "aarch64"))]
pub(crate) const O_NOFOLLOW_FLAG: i32 = 0o100000;
#[cfg(all(target_os = "linux", target_arch = "aarch64"))]
pub(crate) const O_DIRECTORY_FLAG: i32 = 0o40000;

#[cfg(target_os = "macos")]
pub(crate) const O_NONBLOCK_FLAG: i32 = 0x0004;
#[cfg(target_os = "macos")]
pub(crate) const O_NOFOLLOW_FLAG: i32 = 0x0100;
#[cfg(target_os = "macos")]
pub(crate) const O_DIRECTORY_FLAG: i32 = 0x100000;

#[cfg(all(unix, not(any(target_os = "linux", target_os = "macos"))))]
pub(crate) const O_NONBLOCK_FLAG: i32 = 0;
#[cfg(all(unix, not(any(target_os = "linux", target_os = "macos"))))]
pub(crate) const O_NOFOLLOW_FLAG: i32 = 0;
#[cfg(all(unix, not(any(target_os = "linux", target_os = "macos"))))]
pub(crate) const O_DIRECTORY_FLAG: i32 = 0;

fn open_readonly_nofollow_nonblock(path: &str) -> std::io::Result<File> {
    let mut opts = OpenOptions::new();
    opts.read(true);
    #[cfg(unix)]
    opts.custom_flags(O_NONBLOCK_FLAG | O_NOFOLLOW_FLAG);
    opts.open(path)
}

fn open_readonly_nonblock(path: &str) -> std::io::Result<File> {
    let mut opts = OpenOptions::new();
    opts.read(true);
    #[cfg(unix)]
    opts.custom_flags(O_NONBLOCK_FLAG);
    opts.open(path)
}

fn default_home_dir() -> String {
    std::env::var("HOME")
        .or_else(|_| std::env::var("USERPROFILE"))
        .unwrap_or_else(|_| "/".to_owned())
}

fn realpath_string(path: &str) -> std::io::Result<String> {
    let canon = fs::canonicalize(path)?;
    Ok(canon.to_string_lossy().into_owned())
}

fn generate_token_32() -> String {
    static COUNTER: AtomicU64 = AtomicU64::new(1);
    let mut bytes = [0u8; 24];
    if getrandom::fill(&mut bytes).is_err() {
        let t = now_ms();
        let c = COUNTER.fetch_add(1, Ordering::Relaxed);
        let pid = u64::from(std::process::id());
        bytes[0..8].copy_from_slice(&t.to_le_bytes());
        bytes[8..16].copy_from_slice(&c.to_le_bytes());
        bytes[16..24].copy_from_slice(&(t ^ c ^ pid.rotate_left(17)).to_le_bytes());
    }
    URL_SAFE_NO_PAD.encode(bytes)
}

// ---------------------------------------------------------------------------
// Policy & MIME helpers
// ---------------------------------------------------------------------------

/// Returns the Content-Security-Policy for a rendered HTML page (`shared/web-policy.ts`).
#[must_use]
pub fn page_policy(media_source: Option<&str>) -> String {
    let media_directive = match media_source {
        None => "media-src data: blob:".to_owned(),
        Some(src) => format!("media-src data: blob: {src}"),
    };
    [
        "sandbox allow-scripts",
        "default-src 'none'",
        "script-src 'unsafe-inline' 'unsafe-eval' data:",
        "style-src 'unsafe-inline' data:",
        "img-src data: blob:",
        media_directive.as_str(),
        "font-src data:",
        "base-uri 'none'",
        "form-action 'none'",
        "frame-ancestors 'self'",
    ]
    .join("; ")
}

/// Returns whether `path` matches `/api/fs/page-media/<32 base64url chars>`.
#[must_use]
pub fn is_page_media_route(path: &str) -> bool {
    PAGE_MEDIA_ROUTE_RE
        .as_ref()
        .is_some_and(|re| re.is_match(path))
}

/// Resolves a user- or agent-provided file path: absolute, `~/...`, or relative to `cwd`.
/// Uses the current OS's path rules and `$HOME`.
#[must_use]
pub fn resolve_file_path(input: &str, cwd: Option<&str>) -> Option<String> {
    let rules = if cfg!(windows) {
        PathRules::Win32
    } else {
        PathRules::Posix
    };
    let home = default_home_dir();
    resolve_file_path_with(input, cwd, rules, &home, None)
}

/// Resolves a file path with explicit `PathRules`, `home`, and optional `pane_shares`.
#[must_use]
pub fn resolve_file_path_with(
    input: &str,
    cwd: Option<&str>,
    rules: PathRules,
    home: &str,
    pane_shares: Option<&HashSet<String>>,
) -> Option<String> {
    let path = js_trim(input);
    if path.is_empty() {
        return None;
    }
    let resolved = match rules {
        PathRules::Posix => {
            if path == "~" {
                home.to_owned()
            } else if let Some(rest) = path.strip_prefix("~/") {
                posix_resolve(&[home, rest])
            } else if path.starts_with('/') {
                posix_resolve(&[path])
            } else {
                let base = cwd?;
                posix_resolve(&[base, path])
            }
        }
        PathRules::Win32 => {
            let res = if path == "~" {
                home.to_owned()
            } else if let Some(rest) = path.strip_prefix("~/") {
                win32_resolve(&[home, rest])
            } else if win32_is_absolute(path) {
                win32_resolve(&[path])
            } else {
                let base = cwd?;
                win32_resolve(&[base, path])
            };
            let cwd_resolved = cwd.map(|c| win32_resolve(&[c]));
            let home_resolved = win32_resolve(&[home]);
            let dot_resolved = win32_resolve(&["."]);
            let own = [
                cwd_resolved.as_deref(),
                Some(home_resolved.as_str()),
                Some(dot_resolved.as_str()),
            ];
            if other_hosts_share(&res, &own, pane_shares) {
                return None;
            }
            res
        }
    };
    Some(resolved)
}

/// Determines a file's MIME type by its extension alone (matching `Bun.file(file).type`).
#[must_use]
pub fn mime_of(file: &str) -> String {
    let name = Path::new(file)
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("");
    let ext = match name.rsplit_once('.') {
        Some((stem, ext)) if !stem.is_empty() && !ext.is_empty() => ext.to_ascii_lowercase(),
        _ => return "application/octet-stream".to_owned(),
    };
    let mime = match ext.as_str() {
        "html" | "htm" => "text/html",
        "css" => "text/css",
        "js" | "mjs" | "cjs" | "ts" | "tsx" | "jsx" => "text/javascript",
        "json" => "application/json",
        "md" | "markdown" => "text/markdown",
        "txt" | "log" | "conf" | "ini" => "text/plain",
        "csv" => "text/csv",
        "xml" => "application/xml",
        "svg" => "image/svg+xml",
        "png" => "image/png",
        "jpg" | "jpeg" => "image/jpeg",
        "gif" => "image/gif",
        "webp" => "image/webp",
        "ico" => "image/x-icon",
        "bmp" => "image/x-ms-bmp",
        "avif" => "image/avif",
        "mp4" => "video/mp4",
        "webm" => "video/webm",
        "mov" => "video/quicktime",
        "mkv" => "video/x-matroska",
        "avi" => "video/x-msvideo",
        "m4v" => "video/x-m4v",
        "mp3" => "audio/mpeg",
        "m4a" => "audio/x-m4a",
        "wav" => "audio/x-wav",
        "ogg" => "audio/ogg",
        "flac" => "audio/x-flac",
        "aac" => "audio/x-aac",
        "pdf" => "application/pdf",
        "zip" => "application/zip",
        "gz" => "application/gzip",
        "tar" => "application/x-tar",
        "wasm" => "application/wasm",
        "yaml" | "yml" => "text/yaml",
        "toml" => "application/toml",
        "sql" => "application/x-sql",
        "sh" => "application/x-sh",
        "rs" => "application/rls-services+xml",
        "c" | "h" => "text/x-c",
        _ => "application/octet-stream",
    };
    mime.to_owned()
}

/// Classifies a file into `FileKind` from its MIME type and optional leading bytes sniff.
#[must_use]
pub fn kind_from<F>(mime: &str, head: F) -> FileKind
where
    F: FnOnce() -> Option<Vec<u8>>,
{
    if mime.starts_with("image/") {
        return FileKind::Image;
    }
    if mime.starts_with("video/") {
        return FileKind::Video;
    }
    if mime.starts_with("audio/") {
        return FileKind::Audio;
    }
    if mime == "application/pdf" {
        return FileKind::Pdf;
    }
    if TEXT_TYPES_RE.as_ref().is_some_and(|re| re.is_match(mime)) {
        return FileKind::Text;
    }
    match head() {
        None => FileKind::Binary,
        Some(bytes) if bytes.contains(&0) => FileKind::Binary,
        Some(_) => FileKind::Text,
    }
}

fn kind_of(mime: &str, path: &str, opened: Option<&File>) -> FileKind {
    kind_from(mime, || {
        let mut buf = vec![0u8; SNIFF_BYTES];
        let n = if let Some(file) = opened {
            read_file_at(file, &mut buf, 0).ok()?
        } else {
            let file = File::open(path).ok()?;
            read_file_at(&file, &mut buf, 0).ok()?
        };
        buf.truncate(n);
        Some(buf)
    })
}

/// Returns `FileInfo` for a regular file at `path`, or `None` for directories/missing files.
#[must_use]
pub fn file_info(path: &str) -> Option<FileInfo> {
    file_info_checked(path).ok()
}

/// Strongly-typed variant of `file_info` that distinguishes `NotFound`, `NotAFile`, and `Io`.
pub fn file_info_checked(path: &str) -> Result<FileInfo, FileViewError> {
    let meta = match fs::metadata(path) {
        Ok(m) => m,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            return Err(FileViewError::NotFound {
                path: path.to_owned(),
            });
        }
        Err(e) => return Err(FileViewError::Io(e)),
    };
    if !meta.is_file() {
        return Err(FileViewError::NotAFile {
            path: path.to_owned(),
        });
    }
    let snap = metadata_to_snapshot(&meta);
    let mime = mime_of(path);
    let name = Path::new(path)
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("")
        .to_owned();
    let kind = kind_of(&mime, path, None);
    Ok(FileInfo {
        path: path.to_owned(),
        name,
        size: snap.size,
        modified: format_iso_utc_ms(snap.mtime_ms),
        mime,
        kind,
    })
}

// ---------------------------------------------------------------------------
// Unicode NFC/NFD path lookup & bounded folder walk
// ---------------------------------------------------------------------------

fn has_non_ascii(s: &str) -> bool {
    !s.is_ascii()
}

/// Finds filesystem paths matching `path` across Unicode NFC/NFD normalization forms,
/// one folder component at a time (at most `MAX_NAME_MATCHES` sorted results).
#[must_use]
pub fn paths_by_name(path: &str) -> Vec<String> {
    if !has_non_ascii(path) {
        return Vec::new();
    }
    let root = if path.starts_with('/') { "/" } else { "" };
    let rest = path.strip_prefix(root).unwrap_or(path);
    let mut paths: Vec<String> = vec![root.to_owned()];

    for part in rest.split('/').filter(|s| !s.is_empty()) {
        let mut next: Vec<String> = Vec::new();
        let part_nfc = if has_non_ascii(part) {
            Some(to_nfc(part))
        } else {
            None
        };
        for dir in &paths {
            let exact = join_posix(dir, part);
            if Path::new(&exact).exists() {
                next.push(exact);
                continue;
            }
            let Some(ref target_nfc) = part_nfc else {
                continue;
            };
            if let Ok(entries) = fs::read_dir(dir) {
                for entry in entries.flatten() {
                    if let Some(name) = entry.file_name().to_str()
                        && to_nfc(name) == *target_nfc
                    {
                        next.push(join_posix(dir, name));
                    }
                }
            }
        }
        next.sort();
        next.truncate(MAX_NAME_MATCHES);
        paths = next;
        if paths.is_empty() {
            return Vec::new();
        }
    }
    paths
}

fn join_posix(dir: &str, name: &str) -> String {
    if dir.is_empty() {
        name.to_owned()
    } else if dir == "/" {
        format!("/{name}")
    } else if dir.ends_with('/') {
        format!("{dir}{name}")
    } else {
        format!("{dir}/{name}")
    }
}

/// Breadth-first bounded folder walk matching `walkFiles` in `server/files.ts`.
#[must_use]
pub fn walk_files(cwd: &str) -> Vec<String> {
    let mut files = Vec::new();
    let mut visited = 0usize;
    let mut level: Vec<PathBuf> = vec![PathBuf::from(cwd)];

    for _depth in 0..=WALK_MAX_DEPTH {
        if level.is_empty() || visited >= WALK_MAX_ENTRIES {
            break;
        }
        let mut next = Vec::new();
        for directory in &level {
            if visited >= WALK_MAX_ENTRIES {
                break;
            }
            let Ok(read_dir) = fs::read_dir(directory) else {
                continue;
            };
            let mut entries: Vec<(bool, bool, String, PathBuf)> = Vec::new();
            for entry in read_dir.flatten() {
                let Ok(ft) = entry.file_type() else {
                    continue;
                };
                let name = entry.file_name().to_string_lossy().into_owned();
                entries.push((ft.is_dir(), ft.is_file(), name, entry.path()));
            }
            // Files before directories, then lexicographical name order
            entries.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| a.2.cmp(&b.2)));

            let mut taken = 0usize;
            for (is_dir, is_file, name, path) in entries {
                if visited >= WALK_MAX_ENTRIES {
                    break;
                }
                if WALK_SKIP.contains(&name.as_str()) {
                    continue;
                }
                if is_dir {
                    visited += 1;
                    next.push(path);
                } else if is_file {
                    if taken >= WALK_MAX_FOLDER_ENTRIES {
                        continue;
                    }
                    visited += 1;
                    taken += 1;
                    if let Ok(rel) = path.strip_prefix(cwd) {
                        let rel_str = rel.to_string_lossy().replace('\\', "/");
                        files.push(rel_str);
                    }
                }
            }
        }
        level = next;
    }
    files
}

fn git_ls_files(cwd: &str) -> Option<Vec<String>> {
    let output = Command::new("git")
        .args([
            "--no-pager",
            "--no-optional-locks",
            "--literal-pathspecs",
            "-c",
            "core.fsmonitor=",
            "-C",
            cwd,
            "ls-files",
            "-z",
            "-co",
            "--exclude-standard",
        ])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    let bytes = output.stdout;
    if !bytes.is_empty() && *bytes.last()? != 0 {
        return None;
    }
    let text = String::from_utf8(bytes).ok()?;
    let mut seen = HashSet::new();
    let mut out = Vec::new();
    for item in text.split('\0') {
        if !item.is_empty() && seen.insert(item) {
            out.push(item.to_owned());
        }
    }
    Some(out)
}

/// Lists files under `cwd` whose relative path equals or ends with `/<name>` (`filesNamed`).
#[must_use]
pub fn files_named(cwd: &str, name: &str, limit: usize, any_form: bool) -> Vec<String> {
    let stripped = name.strip_prefix("./").unwrap_or(name);
    let suffix = if any_form {
        to_nfc(stripped)
    } else {
        stripped.to_owned()
    };
    let mut combined: Vec<String> = Vec::new();
    let mut seen = HashSet::new();
    if let Some(git_list) = git_ls_files(cwd) {
        for f in git_list {
            if seen.insert(f.clone()) {
                combined.push(f);
            }
        }
    }
    for f in walk_files(cwd) {
        if seen.insert(f.clone()) {
            combined.push(f);
        }
    }
    let slash_suffix = format!("/{suffix}");
    let mut matches: Vec<String> = combined
        .into_iter()
        .filter(|path| {
            let compared = if any_form { to_nfc(path) } else { path.clone() };
            compared == suffix || compared.ends_with(&slash_suffix)
        })
        .collect();
    matches.sort();
    matches.truncate(limit);
    matches
}

/// Locates a file by exact path, Unicode form variant (`any_form`), or suffix search under `cwd`.
#[must_use]
pub fn locate_file(input: &str, cwd: Option<&str>, any_form: bool) -> Option<LocatedFile> {
    let path = resolve_file_path(input, cwd);
    if !any_form
        && let Some(ref p) = path
        && let Some(info) = file_info(p)
    {
        return Some(LocatedFile::Info { info, within: None });
    }
    if any_form && let Some(ref p) = path {
        let matches: Vec<FileInfo> = paths_by_name(p)
            .into_iter()
            .filter_map(|candidate| file_info(&candidate))
            .collect();
        if matches.len() == 1 {
            if let Some(only) = matches.into_iter().next() {
                return Some(LocatedFile::Info {
                    info: only,
                    within: None,
                });
            }
        } else if matches.len() > 1 {
            return Some(LocatedFile::Candidates {
                candidates: matches.into_iter().map(|m| m.path).collect(),
            });
        }
    }
    let relative = js_trim(input);
    let base = cwd?;
    if relative.is_empty()
        || relative.starts_with('/')
        || relative.starts_with('~')
        || relative.starts_with("../")
    {
        return None;
    }
    if any_form && !has_non_ascii(relative) {
        return None;
    }
    let found: Vec<String> = files_named(base, relative, 10, any_form)
        .into_iter()
        .map(|m| posix_resolve(&[base, &m]))
        .collect();
    if found.len() == 1 {
        let only = file_info(&found[0])?;
        return Some(LocatedFile::Info {
            info: only,
            within: None,
        });
    }
    if found.len() > 1 {
        return Some(LocatedFile::Candidates { candidates: found });
    }
    None
}

fn all_within_folder(paths: &[String], folder: &str) -> bool {
    let Ok(root_real) = realpath_string(folder) else {
        return false;
    };
    let prefix = if root_real.ends_with('/') {
        root_real
    } else {
        format!("{root_real}/")
    };
    paths
        .iter()
        .all(|p| realpath_string(p).is_ok_and(|real| real.starts_with(&prefix)))
}

/// Locates a relative file strictly inside `folder` (no `..`, no absolute/`~`, no symlink escape).
#[must_use]
pub fn locate_file_in_folder(
    input: &str,
    folder: &str,
    any_form: bool,
    walk: bool,
) -> Option<LocatedFile> {
    locate_file_in_folder_with_hooks(input, folder, any_form, walk, &PageFileHooks::default())
}

/// Same as `locate_file_in_folder` with injectable `PageFileHooks`.
#[must_use]
pub fn locate_file_in_folder_with_hooks(
    input: &str,
    folder: &str,
    any_form: bool,
    walk: bool,
    hooks: &PageFileHooks,
) -> Option<LocatedFile> {
    let relative = js_trim(input);
    if relative.starts_with('/') || relative.starts_with('~') {
        return None;
    }
    let folder_resolved = posix_resolve(&[folder]);
    let target = posix_resolve(&[folder, relative]);
    let prefix = if folder_resolved.ends_with('/') {
        folder_resolved
    } else {
        format!("{folder_resolved}/")
    };
    if !target.starts_with(&prefix) {
        return None;
    }
    let found = if walk {
        locate_file(relative, Some(folder), any_form)
    } else {
        locate_file(&target, None, any_form)
    }?;
    match found {
        LocatedFile::Candidates { candidates } => {
            if all_within_folder(&candidates, folder) {
                Some(LocatedFile::Candidates { candidates })
            } else {
                None
            }
        }
        LocatedFile::Info { info, .. } => {
            let (described, within) = describe_within_with_hooks(&info.path, folder, None, hooks)?;
            Some(LocatedFile::Info {
                info: described,
                within: Some(within),
            })
        }
    }
}

/// Describes `path` from an authorized descriptor proven to lie inside `folder`.
#[must_use]
pub fn describe_within(path: &str, folder: &str) -> Option<(FileInfo, String)> {
    describe_within_with_hooks(path, folder, None, &PageFileHooks::default())
}

/// Same as `describe_within`, with optional descriptor tracking `cell` and `PageFileHooks`.
#[must_use]
pub fn describe_within_with_hooks(
    path: &str,
    folder: &str,
    cell: Option<&AtomicI32>,
    hooks: &PageFileHooks,
) -> Option<(FileInfo, String)> {
    let within = realpath_string(folder).ok()?;
    let auth =
        open_authorized_with_hooks(path, std::slice::from_ref(&within), true, cell, hooks).ok()?;
    let mime = mime_of(path);
    let fh = auth.file()?;
    let snap = fstat_file(fh, hooks).ok()?;
    let kind = kind_of(&mime, path, Some(fh));
    let name = Path::new(path)
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("")
        .to_owned();
    let info = FileInfo {
        path: path.to_owned(),
        name,
        size: auth.size,
        modified: format_iso_utc_ms(snap.mtime_ms),
        mime,
        kind,
    };
    #[cfg(unix)]
    let fd = auth.raw_fd();
    #[cfg(not(unix))]
    let fd = -1;
    if let Some(c) = cell {
        let _ = c.compare_exchange(fd, -1, Ordering::SeqCst, Ordering::SeqCst);
    }
    auth.close();
    Some((info, within))
}

/// High-level file lookup trying exact pane paths, scratch folder fallback, and Unicode form variants.
#[must_use]
pub fn find_file<F, G>(
    input: &str,
    cwd: Option<&str>,
    mut scratch_folder: F,
    may_be_scratch: G,
) -> Option<LocatedFile>
where
    F: FnMut() -> Option<String>,
    G: Fn(&str) -> bool,
{
    let mut cached_scratch: Option<Option<String>> = None;
    let mut scratch_once = || -> Option<String> {
        if let Some(ref val) = cached_scratch {
            return val.clone();
        }
        let val = scratch_folder();
        cached_scratch = Some(val.clone());
        val
    };

    let check_in_scratch = |path: Option<&str>,
                            scratch_once: &mut dyn FnMut() -> Option<String>|
     -> Option<(String, String)> {
        let p = path?;
        if !may_be_scratch(p) {
            return None;
        }
        let folder = scratch_once()?;
        let folder_resolved = posix_resolve(&[&folder]);
        let prefix = if folder_resolved.ends_with('/') {
            folder_resolved.clone()
        } else {
            format!("{folder_resolved}/")
        };
        if p.starts_with(&prefix) {
            Some((folder, posix_relative(&folder_resolved, p)))
        } else {
            None
        }
    };

    let resolved_input = resolve_file_path(input, cwd);
    if let Some((folder, relative)) = check_in_scratch(resolved_input.as_deref(), &mut scratch_once)
    {
        let trimmed = js_trim(input);
        let walk = !trimmed.starts_with('/') && !trimmed.starts_with('~');
        return locate_file_in_folder(&relative, &folder, false, walk)
            .or_else(|| locate_file_in_folder(&relative, &folder, true, walk));
    }

    let exact = locate_file(input, cwd, false);
    if let Some(LocatedFile::Info { ref info, .. }) = exact
        && let Some((folder, relative)) = check_in_scratch(Some(&info.path), &mut scratch_once)
    {
        return locate_file_in_folder(&relative, &folder, false, true);
    }
    if exact.is_some() {
        return exact;
    }

    let trimmed = js_trim(input);
    let mut folder: Option<String> = None;
    if cwd.is_some() && !trimmed.starts_with('/') && !trimmed.starts_with('~') {
        folder = scratch_once();
        if let Some(ref f) = folder
            && let Some(scratch) = locate_file_in_folder(input, f, false, true)
        {
            return Some(scratch);
        }
    }

    if let Some(found) = locate_file(input, cwd, true) {
        return Some(found);
    }
    folder.and_then(|f| locate_file_in_folder(input, &f, true, true))
}

// ---------------------------------------------------------------------------
// Boundary authorization (openAuthorized, ownedFolders, openedWithin)
// ---------------------------------------------------------------------------

fn hidden_below(folder: &str, path: &str) -> bool {
    let base = folder.strip_suffix('/').unwrap_or(folder);
    let rest = path
        .strip_prefix(base)
        .unwrap_or("")
        .strip_prefix('/')
        .unwrap_or("");
    rest.split('/').any(|part| part.starts_with('.'))
}

fn root_of<'a>(file: &str, roots: &'a [String], hidden: bool) -> Option<&'a str> {
    let root = roots.iter().find(|candidate| {
        if candidate.ends_with('/') {
            file.starts_with(candidate.as_str())
        } else {
            file.starts_with(candidate.as_str())
                && file.as_bytes().get(candidate.len()) == Some(&b'/')
        }
    })?;
    let trimmed = root.strip_suffix('/').unwrap_or(root.as_str());
    if !hidden && hidden_below(trimmed, file) {
        return None;
    }
    Some(root.as_str())
}

/// Checks that every folder from `root` down to `file`'s parent is a real directory
/// (not a symlink), owned by `uid`, and not writable by group or others (`mode & 0o022 == 0`).
#[must_use]
pub fn owned_folders(root: &str, file: &str, uid: Option<u32>) -> bool {
    let Some(expected_uid) = uid else {
        return false;
    };
    let base = root.strip_suffix('/').unwrap_or(root);
    let parent = Path::new(file)
        .parent()
        .and_then(|p| p.to_str())
        .unwrap_or("");
    let below: Vec<&str> = parent
        .get(base.len()..)
        .unwrap_or("")
        .split('/')
        .filter(|s| !s.is_empty())
        .collect();
    let mut folder = if base.is_empty() {
        "/".to_owned()
    } else {
        base.to_owned()
    };

    for index in 0..=below.len() {
        let Ok(meta) = fs::symlink_metadata(&folder) else {
            return false;
        };
        #[cfg(unix)]
        {
            if !meta.is_dir() || meta.uid() != expected_uid || (meta.mode() & 0o022) != 0 {
                return false;
            }
        }
        #[cfg(not(unix))]
        {
            let _ = expected_uid;
            if !meta.is_dir() {
                return false;
            }
        }
        if index == below.len() {
            return true;
        }
        folder = join_posix(&folder, below[index]);
    }
    true
}

fn readlink_with_hooks(path: &str, hooks: &PageFileHooks) -> std::io::Result<String> {
    if let Some(hook) = &hooks.readlink {
        return hook(path);
    }
    let target = fs::read_link(path)?;
    Ok(target.to_string_lossy().into_owned())
}

fn opened_within(
    fd: i32,
    file: &str,
    root: &str,
    roots: &[String],
    hidden: bool,
    hooks: &PageFileHooks,
) -> bool {
    let platform = effective_platform(hooks);
    if platform == "linux" {
        let proc_path = format!("/proc/self/fd/{fd}");
        let Ok(opened) = readlink_with_hooks(&proc_path, hooks) else {
            return false;
        };
        return !opened.ends_with(" (deleted)") && root_of(&opened, roots, hidden).is_some();
    }
    if platform == "darwin" {
        let uid = match hooks.uid {
            Some(override_uid) => override_uid,
            None => current_uid(),
        };
        return owned_folders(root, file, uid);
    }
    platform == "win32"
}

fn page_opened_as(fd: i32, file: &str, opened: FileStatSnapshot, hooks: &PageFileHooks) -> bool {
    if effective_platform(hooks) == "linux" {
        let proc_path = format!("/proc/self/fd/{fd}");
        return readlink_with_hooks(&proc_path, hooks).is_ok_and(|path| path == file);
    }
    let Ok(meta) = fs::symlink_metadata(file) else {
        return false;
    };
    let named = metadata_to_snapshot(&meta);
    named.is_file
        && named.dev == opened.dev
        && named.ino == opened.ino
        && realpath_string(file).is_ok_and(|r| r == file)
}

/// Opens `requested` and proves the opened descriptor lies inside one of `roots`
/// (with no hidden path components below that root unless `hidden` is true).
pub fn open_authorized(
    requested: &str,
    roots: &[String],
    hidden: bool,
) -> Result<AuthorizedFile, FileViewError> {
    open_authorized_with_hooks(requested, roots, hidden, None, &PageFileHooks::default())
}

/// Same as `open_authorized` with optional descriptor tracking `cell` and `PageFileHooks`.
pub fn open_authorized_with_hooks(
    requested: &str,
    roots: &[String],
    hidden: bool,
    cell: Option<&AtomicI32>,
    hooks: &PageFileHooks,
) -> Result<AuthorizedFile, FileViewError> {
    let file = match realpath_string(requested) {
        Ok(p) => p,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            return Err(FileViewError::NotFound {
                path: requested.to_owned(),
            });
        }
        Err(e) => return Err(FileViewError::Io(e)),
    };
    if root_of(&file, roots, hidden).is_none() {
        return Err(FileViewError::SymlinkEscape {
            path: requested.to_owned(),
        });
    }
    match fs::metadata(&file) {
        Ok(m) if m.is_file() => {}
        Ok(_) => {
            return Err(FileViewError::NotAFile {
                path: requested.to_owned(),
            });
        }
        Err(e) => return Err(FileViewError::Io(e)),
    }

    if let Some(hook) = &hooks.after_resolve {
        hook(&file);
    }

    let handle = open_readonly_nofollow_nonblock(&file).map_err(|e| {
        if e.kind() == std::io::ErrorKind::NotFound {
            FileViewError::NotFound {
                path: requested.to_owned(),
            }
        } else {
            FileViewError::SymlinkEscape {
                path: requested.to_owned(),
            }
        }
    })?;
    #[cfg(unix)]
    let fd = handle.as_raw_fd();
    #[cfg(not(unix))]
    let fd = -1;

    if let Some(c) = cell {
        c.store(fd, Ordering::SeqCst);
    }
    if let Some(hook) = &hooks.opened {
        hook(fd);
    }

    let cleanup_on_err = |err: FileViewError| -> FileViewError {
        if let Some(c) = cell {
            let _ = c.compare_exchange(fd, -1, Ordering::SeqCst, Ordering::SeqCst);
        }
        if let Some(hook) = &hooks.closed {
            hook(fd);
        }
        err
    };

    let opened = match fstat_file(&handle, hooks) {
        Ok(s) => s,
        Err(e) => return Err(cleanup_on_err(FileViewError::Io(e))),
    };
    if !opened.is_file || opened.ino == 0 {
        return Err(cleanup_on_err(FileViewError::NotAFile {
            path: requested.to_owned(),
        }));
    }

    if let Some(hook) = &hooks.after_open {
        hook(&file);
    }

    let again = match realpath_string(requested) {
        Ok(p) => p,
        Err(e) => return Err(cleanup_on_err(FileViewError::Io(e))),
    };
    let Some(root) = root_of(&again, roots, hidden) else {
        return Err(cleanup_on_err(FileViewError::SymlinkEscape {
            path: requested.to_owned(),
        }));
    };

    if let Some(hook) = &hooks.before_identity {
        hook(&again);
    }

    let named_meta = match fs::metadata(&again) {
        Ok(m) => m,
        Err(e) => return Err(cleanup_on_err(FileViewError::Io(e))),
    };
    let named = metadata_to_snapshot(&named_meta);
    if named.dev != opened.dev || named.ino != opened.ino {
        return Err(cleanup_on_err(FileViewError::FileChanged { path: again }));
    }

    if !opened_within(fd, &again, root, roots, hidden, hooks) {
        return Err(cleanup_on_err(FileViewError::SymlinkEscape { path: again }));
    }

    if let Some(hook) = &hooks.after_authorize {
        hook(requested);
    }

    let settled = match fstat_file(&handle, hooks) {
        Ok(s) => s,
        Err(e) => return Err(cleanup_on_err(FileViewError::Io(e))),
    };
    if settled.dev != opened.dev
        || settled.ino != opened.ino
        || settled.size != opened.size
        || settled.mtime_ns != opened.mtime_ns
    {
        return Err(cleanup_on_err(FileViewError::FileChanged { path: again }));
    }

    let mime = mime_of(&again);
    Ok(AuthorizedFile {
        file_handle: Some(handle),
        requested: requested.to_owned(),
        file: again,
        roots: roots.to_vec(),
        mime,
        dev: opened.dev,
        ino: opened.ino,
        size: opened.size,
        mtime_ns: opened.mtime_ns,
        mtime_ms: opened.mtime_ms,
        closed_hook: hooks.closed.clone(),
        closed: false,
    })
}

// ---------------------------------------------------------------------------
// HTTP Range, headers, CORS/Fetch Metadata, Page Media Store
// ---------------------------------------------------------------------------

fn parse_u64_saturating(digits: &str) -> u64 {
    let mut acc: u64 = 0;
    for b in digits.bytes() {
        let d = u64::from(b.saturating_sub(b'0'));
        acc = acc.saturating_mul(10).saturating_add(d);
    }
    acc
}

fn decimal_lt(a: &str, b: &str) -> bool {
    let a_trim = a.trim_start_matches('0');
    let b_trim = b.trim_start_matches('0');
    if a_trim.len() != b_trim.len() {
        return a_trim.len() < b_trim.len();
    }
    a_trim < b_trim
}

/// Parses a single HTTP `Range` header (RFC 9110 §14) within `size` bytes.
#[must_use]
pub fn byte_range(header: Option<&str>, if_range: bool, size: u64) -> ByteRange {
    let Some(raw) = header else {
        return ByteRange::Whole;
    };
    if if_range || size == 0 {
        return ByteRange::Whole;
    }
    let Some(caps) = BYTE_RANGE_RE
        .as_ref()
        .and_then(|re| re.captures(js_trim(raw)))
    else {
        return ByteRange::Whole;
    };
    let first = caps.get(1).map_or("", |m| m.as_str());
    let last = caps.get(2).map_or("", |m| m.as_str());
    if first.is_empty() && last.is_empty() {
        return ByteRange::Whole;
    }
    if first.is_empty() {
        let suffix = parse_u64_saturating(last);
        if suffix == 0 {
            return ByteRange::Unsatisfiable;
        }
        return ByteRange::Range {
            start: size.saturating_sub(suffix),
            end: size - 1,
        };
    }
    if !last.is_empty() && decimal_lt(last, first) {
        return ByteRange::Whole;
    }
    let start = parse_u64_saturating(first);
    if start >= size {
        return ByteRange::Unsatisfiable;
    }
    let end = if last.is_empty() {
        size - 1
    } else {
        parse_u64_saturating(last).min(size - 1)
    };
    ByteRange::Range { start, end }
}

/// Computes the allowed page media CSP source prefix for a given `Host` / `X-Forwarded-Host`.
#[must_use]
pub fn page_media_source(
    host: Option<&str>,
    secure: bool,
    forwarded_host: Option<&str>,
) -> Option<String> {
    let forwarded_first = forwarded_host
        .and_then(|f| f.split(',').next())
        .map(js_trim)
        .filter(|s| !s.is_empty());
    let asked = forwarded_first.or(host)?;
    if !HOST_RE.as_ref().is_some_and(|re| re.is_match(asked)) {
        return None;
    }
    let scheme = if secure { "https" } else { "http" };
    Some(format!("{scheme}://{asked}{PAGE_MEDIA_PATH}"))
}

/// Returns `true` when Fetch Metadata indicates a cross-site subresource read (not a navigation).
#[must_use]
pub fn cross_site_file_read(sec_fetch_site: Option<&str>, sec_fetch_mode: Option<&str>) -> bool {
    let Some(site) = sec_fetch_site else {
        return false;
    };
    if site == "same-origin" || site == "none" {
        return false;
    }
    sec_fetch_mode != Some("navigate")
}

/// Returns `true` when `info` represents a renderable HTML page.
#[must_use]
pub fn is_html_page(info: &FileInfo) -> bool {
    info.kind == FileKind::Text && info.mime == "text/html"
}

/// ECMAScript `encodeURIComponent` implementation.
#[must_use]
pub fn encode_uri_component(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    for &b in input.as_bytes() {
        let unescaped = b.is_ascii_alphanumeric()
            || matches!(
                b,
                b'-' | b'_' | b'.' | b'!' | b'~' | b'*' | b'\'' | b'(' | b')'
            );
        if unescaped {
            out.push(char::from(b));
        } else {
            out.push('%');
            let hi = b >> 4;
            let lo = b & 0x0f;
            out.push(hex_upper(hi));
            out.push(hex_upper(lo));
        }
    }
    out
}

const fn hex_upper(nibble: u8) -> char {
    match nibble {
        0..=9 => (b'0' + nibble) as char,
        10..=15 => (b'A' + (nibble - 10)) as char,
        _ => '0',
    }
}

/// Builds response headers and content-type for serving a file (`fileHeaders`).
#[must_use]
pub fn file_headers(info: &FileInfo, download: bool, page_csp: Option<&str>) -> FileHeaders {
    let encoded_name = encode_uri_component(&info.name);
    let disposition = if download { "attachment" } else { "inline" };
    let mut headers = IndexMap::new();
    headers.insert(
        "content-disposition".to_owned(),
        format!("{disposition}; filename*=UTF-8''{encoded_name}"),
    );
    headers.insert("x-content-type-options".to_owned(), "nosniff".to_owned());
    headers.insert("cache-control".to_owned(), "private, no-store".to_owned());
    if let Some(csp) = page_csp {
        headers.insert("content-security-policy".to_owned(), csp.to_owned());
    } else if info.kind != FileKind::Pdf {
        headers.insert("content-security-policy".to_owned(), FILE_POLICY.to_owned());
    }
    let content_type = if page_csp.is_some() {
        "text/html; charset=utf-8".to_owned()
    } else if info.kind == FileKind::Text && info.mime != "image/svg+xml" {
        "text/plain; charset=utf-8".to_owned()
    } else {
        info.mime.clone()
    };
    FileHeaders {
        headers,
        content_type,
    }
}

// ---------------------------------------------------------------------------
// Page Media Store (watchPageMedia, keepPageMedia, forgetPageMedia, pageMediaResponse)
// ---------------------------------------------------------------------------

fn owned_by(entry: &PageMediaEntry, owner: &MediaOwnerKey) -> bool {
    match owner {
        MediaOwnerKey::Device(d) => entry.device.as_deref() == Some(d.as_str()),
        MediaOwnerKey::Client(c) => entry.client == *c,
    }
}

#[derive(Default)]
struct PageMediaState {
    files: IndexMap<String, PageMediaEntry>,
    forgets: u64,
    forgotten: VecDeque<(u64, MediaOwnerKey)>,
    watching: HashMap<u64, usize>,
}

impl PageMediaState {
    fn prune_forgotten(&mut self) {
        let oldest = self.watching.keys().copied().min().unwrap_or(self.forgets);
        while let Some(&(at, _)) = self.forgotten.front() {
            if at <= oldest {
                self.forgotten.pop_front();
            } else {
                break;
            }
        }
    }
}

/// Thread-safe store managing per-render page media tokens and revocation watches.
#[derive(Clone, Default)]
pub struct PageMediaStore {
    inner: Arc<Mutex<PageMediaState>>,
}

/// RAII guard for an in-flight render watch (`watchPageMedia`).
pub struct PageMediaWatch {
    since: u64,
    ended: bool,
    store: PageMediaStore,
}

impl PageMediaWatch {
    #[must_use]
    pub const fn since(&self) -> u64 {
        self.since
    }

    pub fn done(mut self) {
        self.finish();
    }

    fn finish(&mut self) {
        if self.ended {
            return;
        }
        self.ended = true;
        if let Ok(mut state) = self.store.inner.lock() {
            if let Some(count) = state.watching.get_mut(&self.since) {
                *count = count.saturating_sub(1);
                if *count == 0 {
                    state.watching.remove(&self.since);
                }
            }
            state.prune_forgotten();
        }
    }
}

impl Drop for PageMediaWatch {
    fn drop(&mut self) {
        self.finish();
    }
}

impl PageMediaStore {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Starts watching revocations before an async lookup/render begins.
    #[must_use]
    pub fn watch(&self) -> PageMediaWatch {
        let since = self
            .inner
            .lock()
            .map(|mut s| {
                let since = s.forgets;
                *s.watching.entry(since).or_insert(0) += 1;
                since
            })
            .unwrap_or(0);
        PageMediaWatch {
            since,
            ended: false,
            store: self.clone(),
        }
    }

    /// Keeps grants minted during a render unless their owner was forgotten since `since`.
    pub fn keep(&self, grants: &[PageMediaGrant], now: u64, since: Option<u64>) {
        let Ok(mut state) = self.inner.lock() else {
            return;
        };
        let since_val = since.unwrap_or(state.forgets);
        for (token, entry) in grants {
            let was_forgotten = state
                .forgotten
                .iter()
                .any(|(at, owner)| *at > since_val && owned_by(entry, owner));
            if was_forgotten {
                continue;
            }
            while let Some((old_key, kept)) = state.files.get_index(0) {
                if kept.expires > now && state.files.len() < PAGE_MEDIA_ADDRESSES {
                    break;
                }
                let old_key = old_key.clone();
                state.files.shift_remove(&old_key);
            }
            state.files.insert(token.clone(), entry.clone());
        }
    }

    /// Revokes all media tokens owned by `owner` and records the revocation for active watches.
    pub fn forget(&self, owner: MediaOwnerKey) {
        let Ok(mut state) = self.inner.lock() else {
            return;
        };
        state.forgets += 1;
        let at = state.forgets;
        state.forgotten.push_back((at, owner.clone()));
        state.prune_forgotten();
        state.files.retain(|_, entry| !owned_by(entry, &owner));
    }

    /// Resolves a page media token and returns the file response (or `None` if unauthorized/stale).
    #[must_use]
    pub fn response(
        &self,
        token: &str,
        client: Option<&str>,
        request: Option<&FileRequest>,
        now: u64,
        hooks: &PageFileHooks,
    ) -> Option<FileResponse> {
        let entry = {
            let mut state = self.inner.lock().ok()?;
            let entry = state.files.get(token)?.clone();
            if entry.expires <= now {
                state.files.shift_remove(token);
                return None;
            }
            entry
        };
        if entry.client.as_deref() != client {
            return None;
        }
        let auth =
            open_authorized_with_hooks(&entry.requested, &entry.roots, false, None, hooks).ok()?;
        if auth.dev != entry.dev
            || auth.ino != entry.ino
            || auth.size != entry.size
            || auth.mtime_ns != entry.mtime_ns
        {
            auth.close();
            return None;
        }

        let mut headers = IndexMap::new();
        headers.insert("content-type".to_owned(), entry.mime);
        headers.insert("accept-ranges".to_owned(), "bytes".to_owned());
        headers.insert("content-disposition".to_owned(), "inline".to_owned());
        headers.insert("x-content-type-options".to_owned(), "nosniff".to_owned());
        headers.insert("cache-control".to_owned(), "private, no-store".to_owned());
        headers.insert(
            "content-security-policy".to_owned(),
            "sandbox; default-src 'none'".to_owned(),
        );

        let method = request.map_or("GET", |r| r.method.as_str());
        let range = if method == "GET" {
            if let Some(req) = request {
                byte_range(req.range.as_deref(), req.if_range, auth.size)
            } else {
                ByteRange::Whole
            }
        } else {
            ByteRange::Whole
        };

        if range == ByteRange::Unsatisfiable {
            headers.insert("content-range".to_owned(), format!("bytes */{}", auth.size));
            auth.close();
            return Some(FileResponse {
                status: 416,
                headers,
                body: ResponseBody::Empty,
            });
        }

        let (start, end, status) = match range {
            ByteRange::Range { start, end } => {
                headers.insert(
                    "content-range".to_owned(),
                    format!("bytes {start}-{end}/{}", auth.size),
                );
                (start, end, 206)
            }
            ByteRange::Whole => (0, auth.size.saturating_sub(1), 200),
            ByteRange::Unsatisfiable => unreachable!(),
        };
        let length = if auth.size == 0 { 0 } else { end - start + 1 };
        headers.insert("content-length".to_owned(), length.to_string());

        if method == "HEAD" {
            auth.close();
            return Some(FileResponse {
                status,
                headers,
                body: ResponseBody::Empty,
            });
        }

        // Transfer ownership of the File handle into DescriptorStream without firing close early
        let guard = UnchangedGuard {
            size: auth.size,
            mtime_ns: auth.mtime_ns,
        };
        let file = auth.take_file_without_close()?;
        let stream = DescriptorStream::new(file, start, length, Some(guard), hooks.clone());
        Some(FileResponse {
            status,
            headers,
            body: ResponseBody::Stream(Box::new(stream)),
        })
    }
}

static GLOBAL_MEDIA_STORE: LazyLock<PageMediaStore> = LazyLock::new(PageMediaStore::new);

/// Global `watchPageMedia` convenience wrapper.
#[must_use]
pub fn watch_page_media() -> PageMediaWatch {
    GLOBAL_MEDIA_STORE.watch()
}

/// Global `keepPageMedia` convenience wrapper.
pub fn keep_page_media(grants: &[PageMediaGrant], now: u64, since: Option<u64>) {
    GLOBAL_MEDIA_STORE.keep(grants, now, since);
}

/// Global `forgetPageMedia` convenience wrapper.
pub fn forget_page_media(owner: MediaOwnerKey) {
    GLOBAL_MEDIA_STORE.forget(owner);
}

/// Global `pageMediaResponse` convenience wrapper.
#[must_use]
pub fn page_media_response(
    token: &str,
    client: Option<&str>,
    request: Option<&FileRequest>,
    now: Option<u64>,
) -> Option<FileResponse> {
    GLOBAL_MEDIA_STORE.response(
        token,
        client,
        request,
        now.unwrap_or_else(now_ms),
        &PageFileHooks::default(),
    )
}

/// Global `pageMediaResponse` with custom `PageFileHooks`.
#[must_use]
pub fn page_media_response_with_hooks(
    token: &str,
    client: Option<&str>,
    request: Option<&FileRequest>,
    now: Option<u64>,
    hooks: &PageFileHooks,
) -> Option<FileResponse> {
    GLOBAL_MEDIA_STORE.response(token, client, request, now.unwrap_or_else(now_ms), hooks)
}

// ---------------------------------------------------------------------------
// Sandboxed HTML local-asset embedding (pageWithLocalFiles)
// ---------------------------------------------------------------------------

fn percent_decode_uri_component(input: &str) -> Option<String> {
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' {
            if i + 2 >= bytes.len() {
                return None;
            }
            let hi = hex_val(bytes[i + 1])?;
            let lo = hex_val(bytes[i + 2])?;
            out.push((hi << 4) | lo);
            i += 3;
        } else {
            out.push(bytes[i]);
            i += 1;
        }
    }
    String::from_utf8(out).ok()
}

const fn hex_val(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

fn page_relative(ref_str: &str) -> Option<String> {
    let value = js_trim(ref_str);
    if value.is_empty()
        || URL_SCHEME_RE.as_ref().is_some_and(|re| re.is_match(value))
        || value.starts_with('/')
        || value.starts_with('\\')
        || value.starts_with('#')
    {
        return None;
    }
    let before_query = value.split(['?', '#']).next().unwrap_or("");
    let relative = percent_decode_uri_component(before_query)?;
    if relative.is_empty()
        || relative.starts_with('/')
        || relative.starts_with('\\')
        || DRIVE_PREFIX_RE
            .as_ref()
            .is_some_and(|re| re.is_match(&relative))
    {
        return None;
    }
    Some(relative)
}

fn page_target(ref_str: &str, folder: &str) -> Option<String> {
    let relative = page_relative(ref_str)?;
    let target = posix_resolve(&[folder, &relative]);
    let prefix = if folder.ends_with('/') {
        folder.to_owned()
    } else {
        format!("{folder}/")
    };
    if target.starts_with(&prefix) {
        Some(target)
    } else {
        None
    }
}

fn page_stream_target(ref_str: &str, folder: &str, roots: &[String]) -> Option<String> {
    let relative = page_relative(ref_str)?;
    if relative
        .split(['/', '\\'])
        .any(|part| part.starts_with('.') && part != "." && part != "..")
    {
        return None;
    }
    let target = posix_resolve(&[folder, &relative]);
    let prefix = if folder.ends_with('/') {
        folder.to_owned()
    } else {
        format!("{folder}/")
    };
    if target.starts_with(&prefix) || !roots.is_empty() {
        Some(target)
    } else {
        None
    }
}

fn media_roots(hooks: &PageFileHooks) -> Vec<String> {
    let raw = hooks
        .media_roots_env
        .clone()
        .or_else(|| std::env::var("OVIS_MEDIA_ROOTS").ok())
        .unwrap_or_default();
    let sep = if cfg!(windows) { ';' } else { ':' };
    let mut roots = Vec::new();
    for entry in raw.split(sep) {
        let p = js_trim(entry);
        if p.is_empty() || !p.starts_with('/') {
            continue;
        }
        if let Ok(real) = realpath_string(p) {
            roots.push(real);
        }
    }
    roots
}

fn is_media_mime(mime: &str) -> bool {
    mime.starts_with("image/") || mime.starts_with("video/") || mime.starts_with("audio/")
}

fn is_playable_mime(mime: &str) -> bool {
    mime.starts_with("video/") || mime.starts_with("audio/")
}

fn is_script_mime(mime: &str) -> bool {
    mime == "text/javascript" || mime == "application/javascript"
}

fn is_style_mime(mime: &str) -> bool {
    mime == "text/css"
}

fn script_runs(type_attr: Option<&str>) -> bool {
    let Some(t) = type_attr else {
        return true;
    };
    let trimmed = js_trim(t);
    SCRIPT_RUNS_RE
        .as_ref()
        .is_some_and(|re| re.is_match(trimmed))
}

fn read_whole(file: &File, size: u64, mtime_ns: i128, hooks: &PageFileHooks) -> Option<Vec<u8>> {
    let size_usize = usize::try_from(size).ok()?;
    let mut buf = vec![0u8; size_usize];
    let mut at = 0usize;
    while at < size_usize {
        let n = read_file_at(file, &mut buf[at..], at as u64).ok()?;
        if n == 0 {
            return None;
        }
        at += n;
    }
    let after = fstat_file(file, hooks).ok()?;
    if after.size == size && after.mtime_ns == mtime_ns {
        Some(buf)
    } else {
        None
    }
}

#[derive(Clone)]
struct PageAsset {
    target: String,
    mime: String,
    size: u64,
    data: Option<String>,
}

/// Reads an HTML page from a single proven descriptor and embeds its local images, media,
/// stylesheets, and runnable scripts as `data:` URLs (or streams large video/audio via `media`).
pub fn page_with_local_files(
    path: &str,
    media: Option<&PageMedia>,
    grant: &mut dyn FnMut(PageMediaGrant),
    within: Option<&str>,
) -> Result<String, FileViewError> {
    page_with_local_files_with_hooks(path, media, grant, within, &PageFileHooks::default())
}

/// Same as `page_with_local_files` with injectable `PageFileHooks`.
pub fn page_with_local_files_with_hooks(
    path: &str,
    media: Option<&PageMedia>,
    grant: &mut dyn FnMut(PageMediaGrant),
    within: Option<&str>,
    hooks: &PageFileHooks,
) -> Result<String, FileViewError> {
    let file = realpath_string(path).map_err(|_| FileViewError::NotFound {
        path: path.to_owned(),
    })?;
    if let Some(w) = within {
        let w_vec = vec![w.to_owned()];
        if root_of(&file, &w_vec, true).is_none() {
            return Err(FileViewError::SymlinkEscape {
                path: path.to_owned(),
            });
        }
    }
    let folder = Path::new(&file)
        .parent()
        .and_then(|p| p.to_str())
        .unwrap_or("/")
        .to_owned();
    if let Some(hook) = &hooks.page_folder {
        hook(&folder);
    }

    let handle = open_readonly_nofollow_nonblock(&file).map_err(|_| FileViewError::NotFound {
        path: path.to_owned(),
    })?;
    #[cfg(unix)]
    let fd = handle.as_raw_fd();
    #[cfg(not(unix))]
    let fd = -1;
    if let Some(hook) = &hooks.page_opened {
        hook(fd);
    }

    let html = {
        let page = fstat_file(&handle, hooks)?;
        if !page.is_file {
            return Err(FileViewError::NotAFile { path: file });
        }
        if page.size > EMBED_PAGE_BYTES {
            return Err(FileViewError::TooLarge {
                size: page.size,
                limit: EMBED_PAGE_BYTES,
            });
        }
        if !page_opened_as(fd, &file, page, hooks) {
            return Err(FileViewError::SymlinkEscape { path: file });
        }
        if let Some(w) = within {
            let w_vec = vec![w.to_owned()];
            if !opened_within(fd, &file, w, &w_vec, true, hooks) {
                return Err(FileViewError::SymlinkEscape { path: file });
            }
        }
        if realpath_string(path).ok().as_deref() != Some(file.as_str()) {
            return Err(FileViewError::SymlinkEscape {
                path: path.to_owned(),
            });
        }
        let Some(bytes) = read_whole(&handle, page.size, page.mtime_ns, hooks) else {
            return Err(FileViewError::FileChanged { path: file });
        };
        String::from_utf8_lossy(&bytes).into_owned()
    };
    drop(handle);

    let mut left: u64 = EMBED_TOTAL_BYTES;
    let mut resolved: HashMap<String, Option<PageAsset>> = HashMap::new();
    let mut streamed: HashMap<String, Option<String>> = HashMap::new();
    let roots = if media.is_some() {
        media_roots(hooks)
    } else {
        Vec::new()
    };
    let mut addresses: HashMap<String, Option<String>> = HashMap::new();
    let mut granted: usize = 0;

    let folder_roots = vec![folder.clone()];
    let mut stream_roots = Vec::with_capacity(1 + roots.len());
    stream_roots.push(folder.clone());
    stream_roots.extend(roots.iter().cloned());

    let asset_fn =
        |target: &str, accepts: fn(&str) -> bool, left_bytes: u64| -> Option<PageAsset> {
            let auth =
                open_authorized_with_hooks(target, &folder_roots, false, None, hooks).ok()?;
            let mut found = PageAsset {
                target: target.to_owned(),
                mime: auth.mime.clone(),
                size: auth.size,
                data: None,
            };
            if !accepts(&auth.mime) || auth.size > EMBED_FILE_BYTES || auth.size > left_bytes {
                auth.close();
                return Some(found);
            }
            let bytes = auth
                .file()
                .and_then(|fh| read_whole(fh, auth.size, auth.mtime_ns, hooks));
            auth.close();
            let bytes = bytes?;
            found.data = Some(BASE64_STANDARD.encode(&bytes));
            Some(found)
        };

    let rewritten =
        rewrite_html_local_assets(&html, &mut |tag: &str, attrs: &IndexMap<String, String>| {
            let (attr_name, accepts, streams): (&str, fn(&str) -> bool, bool) = match tag {
                "img" => ("src", is_media_mime, false),
                "source" | "audio" => ("src", is_media_mime, true),
                "video" => {
                    // Handle both `src` (streams=true) and `poster` (streams=false)
                    let mut replacements: Vec<(&'static str, String)> = Vec::new();
                    if let Some(src_val) = attrs.get("src")
                        && let Some(new_val) = resolve_attr_value(
                            src_val,
                            is_media_mime,
                            true,
                            media,
                            &folder,
                            &roots,
                            &stream_roots,
                            &mut left,
                            &mut resolved,
                            &mut streamed,
                            &mut addresses,
                            &mut granted,
                            &asset_fn,
                            grant,
                            hooks,
                        )
                    {
                        replacements.push(("src", new_val));
                    }
                    if let Some(poster_val) = attrs.get("poster")
                        && let Some(new_val) = resolve_attr_value(
                            poster_val,
                            is_media_mime,
                            false,
                            media,
                            &folder,
                            &roots,
                            &stream_roots,
                            &mut left,
                            &mut resolved,
                            &mut streamed,
                            &mut addresses,
                            &mut granted,
                            &asset_fn,
                            grant,
                            hooks,
                        )
                    {
                        replacements.push(("poster", new_val));
                    }
                    return replacements;
                }
                "script" => {
                    if !script_runs(attrs.get("type").map(String::as_str)) {
                        return Vec::new();
                    }
                    ("src", is_script_mime, false)
                }
                "link" => {
                    let is_stylesheet = attrs.get("rel").is_some_and(|rel| {
                        rel.split(is_js_whitespace)
                            .any(|tok| tok.eq_ignore_ascii_case("stylesheet"))
                    });
                    if !is_stylesheet {
                        return Vec::new();
                    }
                    ("href", is_style_mime, false)
                }
                _ => return Vec::new(),
            };

            let Some(ref_val) = attrs.get(attr_name) else {
                return Vec::new();
            };
            if let Some(new_val) = resolve_attr_value(
                ref_val,
                accepts,
                streams,
                media,
                &folder,
                &roots,
                &stream_roots,
                &mut left,
                &mut resolved,
                &mut streamed,
                &mut addresses,
                &mut granted,
                &asset_fn,
                grant,
                hooks,
            ) {
                vec![(attr_name, new_val)]
            } else {
                Vec::new()
            }
        });

    Ok(rewritten)
}

#[allow(clippy::too_many_arguments)]
fn resolve_attr_value(
    ref_val: &str,
    accepts: fn(&str) -> bool,
    streams: bool,
    media: Option<&PageMedia>,
    folder: &str,
    roots: &[String],
    stream_roots: &[String],
    left: &mut u64,
    resolved: &mut HashMap<String, Option<PageAsset>>,
    streamed: &mut HashMap<String, Option<String>>,
    addresses: &mut HashMap<String, Option<String>>,
    granted: &mut usize,
    asset_fn: AssetLoader<'_>,
    grant: &mut dyn FnMut(PageMediaGrant),
    hooks: &PageFileHooks,
) -> Option<String> {
    if !resolved.contains_key(ref_val) {
        let lookups = resolved.len() + streamed.len();
        let target = if lookups < EMBED_REFS {
            page_target(ref_val, folder)
        } else {
            None
        };
        let entry = target.and_then(|t| asset_fn(&t, accepts, *left));
        resolved.insert(ref_val.to_owned(), entry);
    }

    let mut took: Option<PageAsset> = None;
    if let Some(Some(found)) = resolved.get(ref_val).cloned()
        && accepts(&found.mime)
        && found.size <= EMBED_FILE_BYTES
        && found.size <= *left
    {
        if found.data.is_some() {
            *left = left.saturating_sub(found.size);
            took = Some(found);
        } else {
            let reloaded = asset_fn(&found.target, accepts, *left);
            let data_ok = reloaded.as_ref().and_then(|a| a.data.as_ref()).is_some();
            resolved.insert(ref_val.to_owned(), reloaded.clone());
            if data_ok && let Some(a) = reloaded {
                *left = left.saturating_sub(a.size);
                took = Some(a);
            }
        }
    }

    if let Some(asset) = took
        && let Some(data) = asset.data
    {
        return Some(format!("data:{};base64,{data}", asset.mime));
    }

    if streams && let Some(owner) = media {
        if !streamed.contains_key(ref_val) {
            let lookups = resolved.len() + streamed.len();
            let target = if lookups < EMBED_REFS {
                page_stream_target(ref_val, folder, roots)
            } else {
                None
            };
            let mut address: Option<String> = None;
            if let Some(t) = target
                && let Ok(auth) = open_authorized_with_hooks(&t, stream_roots, false, None, hooks)
            {
                if is_playable_mime(&auth.mime) {
                    let key = format!("{}:{}", auth.dev, auth.ino);
                    if !addresses.contains_key(&key) {
                        let token = if *granted < PAGE_MEDIA_PER_RENDER {
                            let tok = generate_token_32();
                            let entry = PageMediaEntry {
                                requested: auth.requested.clone(),
                                roots: auth.roots.clone(),
                                mime: auth.mime.clone(),
                                expires: now_ms().saturating_add(PAGE_MEDIA_LIFETIME_MS),
                                dev: auth.dev,
                                ino: auth.ino,
                                size: auth.size,
                                mtime_ns: auth.mtime_ns,
                                client: owner.client.clone(),
                                device: owner.device.clone(),
                            };
                            grant((tok.clone(), entry));
                            *granted += 1;
                            Some(tok)
                        } else {
                            None
                        };
                        addresses.insert(
                            key.clone(),
                            token.map(|tok| format!("{}{tok}", owner.source)),
                        );
                    }
                    address = addresses.get(&key).cloned().flatten();
                }
                auth.close();
            }
            streamed.insert(ref_val.to_owned(), address);
        }
        return streamed.get(ref_val).cloned().flatten();
    }
    None
}

/// Lightweight, faithful HTML start-tag attribute rewriter for `page_with_local_files`.
fn rewrite_html_local_assets<F>(html: &str, mut rewrite_tag: F) -> String
where
    F: FnMut(&str, &IndexMap<String, String>) -> Vec<(&'static str, String)>,
{
    let bytes = html.as_bytes();
    let len = bytes.len();
    let mut out = String::with_capacity(len);
    let mut i = 0;

    while i < len {
        if bytes[i] != b'<' {
            let next_lt = bytes[i..]
                .iter()
                .position(|&b| b == b'<')
                .map_or(len, |p| i + p);
            out.push_str(&html[i..next_lt]);
            i = next_lt;
            continue;
        }
        // HTML comment
        if html[i..].starts_with("<!--") {
            let end = html[i + 4..].find("-->").map_or(len, |p| i + 4 + p + 3);
            out.push_str(&html[i..end]);
            i = end;
            continue;
        }
        // Closing tag or declaration/processing instruction
        if i + 1 >= len || !bytes[i + 1].is_ascii_alphabetic() {
            out.push('<');
            i += 1;
            continue;
        }
        // Parse tag name
        let name_start = i + 1;
        let mut j = name_start;
        while j < len && (bytes[j].is_ascii_alphanumeric() || bytes[j] == b'-') {
            j += 1;
        }
        let tag_lower = html[name_start..j].to_ascii_lowercase();

        // Find end of start tag, respecting quoted attribute values
        let mut attrs: IndexMap<String, String> = IndexMap::new();
        let mut attr_spans: Vec<(String, usize, usize, Option<u8>)> = Vec::new();
        let mut k = j;
        let tag_end = loop {
            while k < len && bytes[k].is_ascii_whitespace() {
                k += 1;
            }
            if k >= len {
                break len;
            }
            if bytes[k] == b'>' {
                break k + 1;
            }
            if bytes[k] == b'/' && k + 1 < len && bytes[k + 1] == b'>' {
                break k + 2;
            }
            let a_start = k;
            while k < len
                && !bytes[k].is_ascii_whitespace()
                && bytes[k] != b'='
                && bytes[k] != b'>'
                && bytes[k] != b'/'
            {
                k += 1;
            }
            if k == a_start {
                k += 1;
                continue;
            }
            let a_name = html[a_start..k].to_ascii_lowercase();
            while k < len && bytes[k].is_ascii_whitespace() {
                k += 1;
            }
            if k < len && bytes[k] == b'=' {
                k += 1;
                while k < len && bytes[k].is_ascii_whitespace() {
                    k += 1;
                }
                if k < len && (bytes[k] == b'"' || bytes[k] == b'\'') {
                    let quote = bytes[k];
                    let val_start = k + 1;
                    k += 1;
                    while k < len && bytes[k] != quote {
                        k += 1;
                    }
                    let val_end = k;
                    if k < len {
                        k += 1;
                    }
                    let val = html[val_start..val_end].to_owned();
                    attrs.entry(a_name.clone()).or_insert(val);
                    attr_spans.push((a_name, val_start, val_end, Some(quote)));
                } else {
                    let val_start = k;
                    while k < len && !bytes[k].is_ascii_whitespace() && bytes[k] != b'>' {
                        k += 1;
                    }
                    let val_end = k;
                    let val = html[val_start..val_end].to_owned();
                    attrs.entry(a_name.clone()).or_insert(val);
                    attr_spans.push((a_name, val_start, val_end, None));
                }
            } else {
                attrs.entry(a_name).or_default();
            }
        };

        let is_target_tag = matches!(
            tag_lower.as_str(),
            "img" | "source" | "video" | "audio" | "script" | "link"
        );
        if is_target_tag {
            let replacements = rewrite_tag(&tag_lower, &attrs);
            if replacements.is_empty() {
                out.push_str(&html[i..tag_end]);
            } else {
                let mut cursor = i;
                for (a_name, v_start, v_end, quote) in &attr_spans {
                    if let Some((_, new_val)) = replacements.iter().find(|(k, _)| k == a_name) {
                        out.push_str(&html[cursor..*v_start]);
                        if quote.is_none() {
                            out.push('"');
                            out.push_str(new_val);
                            out.push('"');
                        } else {
                            out.push_str(new_val);
                        }
                        cursor = *v_end;
                    }
                }
                out.push_str(&html[cursor..tag_end]);
            }
        } else {
            out.push_str(&html[i..tag_end]);
        }

        i = tag_end;

        // Skip raw text inside <script>...</script> or <style>...</style>
        if tag_lower == "script" || tag_lower == "style" {
            let close_pat = if tag_lower == "script" {
                "</script"
            } else {
                "</style"
            };
            let rest_lower = html[i..].to_ascii_lowercase();
            if let Some(pos) = rest_lower.find(close_pat) {
                out.push_str(&html[i..i + pos]);
                i += pos;
            }
        }
    }
    out
}

// ---------------------------------------------------------------------------
// File serving (fileResponse / openFileTask)
// ---------------------------------------------------------------------------

/// Serves a file (plain, downloaded, range-sliced, or rendered HTML page),
/// mirroring `fileResponse` in `file-view.ts`.
#[allow(clippy::too_many_arguments)]
#[must_use]
pub fn file_response(
    info: &FileInfo,
    download: bool,
    render: bool,
    media: Option<&PageMedia>,
    request: Option<&FileRequest>,
    watched: Option<&PageMediaWatch>,
    within: Option<&str>,
    stream: bool,
) -> FileResponse {
    file_response_with_hooks(
        info,
        download,
        render,
        media,
        request,
        watched,
        within,
        stream,
        &GLOBAL_MEDIA_STORE,
        &PageFileHooks::default(),
    )
}

/// Same as `file_response` with injectable `PageMediaStore` and `PageFileHooks`.
#[allow(clippy::too_many_arguments)]
#[must_use]
pub fn file_response_with_hooks(
    info: &FileInfo,
    download: bool,
    render: bool,
    media: Option<&PageMedia>,
    request: Option<&FileRequest>,
    watched: Option<&PageMediaWatch>,
    within: Option<&str>,
    stream: bool,
    store: &PageMediaStore,
    hooks: &PageFileHooks,
) -> FileResponse {
    let page = render && !download && is_html_page(info);
    let page_csp = if page {
        Some(page_policy(media.map(|m| m.source.as_str())))
    } else {
        None
    };
    let FileHeaders {
        mut headers,
        content_type,
    } = file_headers(info, download, page_csp.as_deref());

    let gone = || {
        let mut h = IndexMap::new();
        h.insert(
            "content-type".to_owned(),
            "application/json; charset=utf-8".to_owned(),
        );
        let body = serde_json::json!({
            "error": {
                "code": "not_found",
                "message": "no readable file at that path"
            }
        })
        .to_string()
        .into_bytes();
        FileResponse {
            status: 404,
            headers: h,
            body: ResponseBody::Bytes(body),
        }
    };

    if page && info.size <= EMBED_PAGE_BYTES {
        let local_watch = if media.is_some() && watched.is_none() {
            Some(store.watch())
        } else {
            None
        };
        let active_since = watched
            .map(PageMediaWatch::since)
            .or_else(|| local_watch.as_ref().map(PageMediaWatch::since));

        let mut grants = Vec::new();
        let rendered = page_with_local_files_with_hooks(
            &info.path,
            media,
            &mut |g| grants.push(g),
            within,
            hooks,
        );
        let Ok(html) = rendered else {
            drop(local_watch);
            return gone();
        };
        if let Some(since) = active_since {
            store.keep(&grants, now_ms(), Some(since));
        }
        drop(local_watch);
        headers.insert("content-type".to_owned(), content_type);
        return FileResponse {
            status: 200,
            headers,
            body: ResponseBody::Bytes(html.into_bytes()),
        };
    }

    let method = request.map_or("GET", |r| r.method.as_str());
    let is_head = method == "HEAD";
    let get_range = if is_head {
        None
    } else if method == "GET" {
        Some((
            request.and_then(|r| r.range.as_deref()),
            request.is_some_and(|r| r.if_range),
        ))
    } else {
        Some((None, false))
    };

    let began = Instant::now();
    let fast_disk_ms = if stream {
        0
    } else {
        hooks.fast_disk_ms.unwrap_or(FAST_DISK_MS as i64)
    };

    let (file_handle, owns_hook) = if let Some(w) = within {
        let w_vec = vec![w.to_owned()];
        let Ok(auth) = open_authorized_with_hooks(&info.path, &w_vec, true, None, hooks) else {
            return gone();
        };
        let Some(file) = auth.take_file_without_close() else {
            return gone();
        };
        (file, true)
    } else {
        let Ok(f) = open_readonly_nonblock(&info.path) else {
            return gone();
        };
        #[cfg(unix)]
        if let Some(hook) = &hooks.opened {
            hook(f.as_raw_fd());
        }
        (f, true)
    };

    let close_now = |f: File| {
        #[cfg(unix)]
        let fd = f.as_raw_fd();
        #[cfg(not(unix))]
        let fd = -1;
        drop(f);
        if owns_hook && let Some(hook) = &hooks.closed {
            hook(fd);
        }
    };

    let Ok(stat) = fstat_file(&file_handle, hooks) else {
        close_now(file_handle);
        return gone();
    };
    if !stat.is_file {
        close_now(file_handle);
        return gone();
    }
    let size = stat.size;
    let range = match get_range {
        None => ByteRange::Whole,
        Some((r, if_r)) => byte_range(r, if_r, size),
    };

    headers.insert("content-type".to_owned(), content_type);
    headers.insert("accept-ranges".to_owned(), "bytes".to_owned());

    if range == ByteRange::Unsatisfiable {
        close_now(file_handle);
        headers.insert("content-range".to_owned(), format!("bytes */{size}"));
        return FileResponse {
            status: 416,
            headers,
            body: ResponseBody::Empty,
        };
    }

    let (start, end, status) = match range {
        ByteRange::Range { start, end } => {
            headers.insert(
                "content-range".to_owned(),
                format!("bytes {start}-{end}/{size}"),
            );
            (start, end, 206)
        }
        ByteRange::Whole => (0, size.saturating_sub(1), 200),
        ByteRange::Unsatisfiable => unreachable!(),
    };
    let length = if size == 0 { 0 } else { end - start + 1 };
    headers.insert("content-length".to_owned(), length.to_string());

    if is_head {
        close_now(file_handle);
        return FileResponse {
            status,
            headers,
            body: ResponseBody::Empty,
        };
    }

    if length <= STREAM_CHUNK_BYTES as u64 {
        let len_usize = usize::try_from(length).unwrap_or(0);
        let mut buf = vec![0u8; len_usize];
        let mut got = 0usize;
        while got < len_usize {
            let res = if let Some(hook) = &hooks.read_at {
                hook(&file_handle, &mut buf[got..], start + got as u64)
            } else {
                read_file_at(&file_handle, &mut buf[got..], start + got as u64)
            };
            match res {
                Ok(0) => break,
                Ok(n) => got += n,
                Err(_) => {
                    close_now(file_handle);
                    return gone();
                }
            }
        }
        close_now(file_handle);
        if got != len_usize {
            return gone();
        }
        return FileResponse {
            status,
            headers,
            body: ResponseBody::Bytes(buf),
        };
    }

    // Large file (> STREAM_CHUNK_BYTES): probe read, then stream from descriptor
    let mut probe = vec![0u8; PROBE_BYTES.min(usize::try_from(length).unwrap_or(PROBE_BYTES))];
    let probe_res = if let Some(hook) = &hooks.read_at {
        hook(&file_handle, &mut probe, start)
    } else {
        read_file_at(&file_handle, &mut probe, start)
    };
    if probe_res.is_err() {
        close_now(file_handle);
        return gone();
    }
    let _elapsed_fast =
        fast_disk_ms >= 0 && began.elapsed() < Duration::from_millis(fast_disk_ms as u64);

    let desc_stream = DescriptorStream::new(file_handle, start, length, None, hooks.clone());
    FileResponse {
        status,
        headers,
        body: ResponseBody::Stream(Box::new(desc_stream)),
    }
}

/// Computes open-file body holding limits (`bodyLimits` in `file-view.ts`).
#[must_use]
pub fn body_limits(open_files_override: Option<Option<usize>>) -> (usize, usize) {
    let open = match open_files_override {
        Some(v) => v,
        None => read_open_file_limit(),
    };
    let most = match open {
        None => 256,
        Some(n) => (n / 4).min(32_768),
    };
    let collect_past = (most / 4).min(256);
    (most, collect_past)
}

fn read_open_file_limit() -> Option<usize> {
    let text = fs::read_to_string("/proc/self/limits").ok()?;
    let line = text.lines().find(|l| l.starts_with("Max open files"))?;
    let soft = line.split_ascii_whitespace().nth(3)?;
    if soft == "unlimited" {
        return Some(usize::MAX);
    }
    let limit = soft.parse::<usize>().ok()?;
    (limit > 0).then_some(limit)
}
