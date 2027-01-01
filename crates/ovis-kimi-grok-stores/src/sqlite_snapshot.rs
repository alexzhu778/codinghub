//! Port of `ovis/server/sqlite-snapshot.ts`.
//!
//! Reads live SQLite databases safely without letting SQLite create side files
//! beside the live source: WAL-mode databases (or `CopyMode::Always`) are copied
//! into a private, mode-`0600` temporary directory (bounded by `max_bytes`),
//! verified before and after reading for concurrent modifications, and cleaned
//! up deterministically via RAII.
//!
//! The underlying SQLite driver is abstracted behind [`SqliteOpener`] so this
//! crate remains 100% pure Rust, offline, and free of C/FFI dependencies.

use std::collections::HashMap;
use std::ffi::OsString;
use std::fs::{self, File, Metadata, OpenOptions};
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

#[cfg(unix)]
use std::os::unix::fs::{FileExt, MetadataExt, OpenOptionsExt};
#[cfg(unix)]
use std::os::unix::io::AsRawFd;

use crate::error::StoreError;
use crate::proc_fs::now_ms;

/// Timestamps tick coarsely, so a same-size rewrite just after a read can keep
/// both of them. Only a read this long after the files' last change may be
/// reused (git's "racy" rule).
pub const SNAPSHOT_SETTLED_MS: i64 = 2000;

/// Controls when a database is copied to a private temporary snapshot.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum CopyMode {
    /// Copy only when the database header indicates WAL mode and both `-wal`
    /// and `-shm` side files exist; otherwise open immutable in place.
    #[default]
    Wal,
    /// Always copy the database (and `-wal` if present) into a private snapshot.
    Always,
}

/// Cache of values read from settled database file snapshots, keyed by
/// `dev:ino:size:mtime_ns:ctime_ns` tuples.
pub trait SnapshotCache<T> {
    /// Look up a cached value for `key`.
    fn get(&self, key: &str) -> Option<T>;
    /// Store `value` under `key`.
    fn set(&mut self, key: String, value: T);
}

/// Simple in-memory [`SnapshotCache`] backed by a [`HashMap`].
#[derive(Debug, Clone, Default)]
pub struct HashMapSnapshotCache<T> {
    entries: HashMap<String, T>,
}

impl<T> HashMapSnapshotCache<T> {
    /// Create an empty cache.
    #[must_use]
    pub fn new() -> Self {
        Self {
            entries: HashMap::new(),
        }
    }

    /// Number of cached entries.
    #[must_use]
    pub fn len(&self) -> usize {
        self.entries.len()
    }

    /// Whether the cache is empty.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }
}

impl<T: Clone> SnapshotCache<T> for HashMapSnapshotCache<T> {
    fn get(&self, key: &str) -> Option<T> {
        self.entries.get(key).cloned()
    }

    fn set(&mut self, key: String, value: T) {
        self.entries.insert(key, value);
    }
}

/// Parameters passed to [`SqliteOpener::open`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SqliteOpenOptions {
    /// The SQLite URI (with `?immutable=1` when `immutable` is `true`) or
    /// filesystem path passed to SQLite's open routine.
    pub target: String,
    /// Underlying filesystem path (`/dev/fd/<fd>`, `<db_path>`, or `<tmp>/snapshot.db`).
    pub path: PathBuf,
    /// Whether the database is opened with `?immutable=1`.
    pub immutable: bool,
    /// Whether `SQLITE_OPEN_NOFOLLOW` should be requested.
    pub nofollow: bool,
    /// Busy timeout in milliseconds (`PRAGMA busy_timeout = 100`).
    pub busy_timeout_ms: u32,
}

/// Injectable SQLite database opener/reader abstraction.
pub trait SqliteOpener {
    /// Handle type for an opened read-only database connection.
    type Connection;

    /// Open a read-only SQLite connection according to `options`.
    ///
    /// # Errors
    /// Returns [`StoreError::DatabaseRead`] or [`StoreError::SnapshotUnavailable`]
    /// if the database cannot be opened.
    fn open(&self, options: &SqliteOpenOptions) -> Result<Self::Connection, StoreError>;

    /// Execute a PRAGMA statement (e.g. `PRAGMA busy_timeout = 100`).
    ///
    /// # Errors
    /// Returns [`StoreError::DatabaseRead`] if executing the pragma fails.
    fn exec_pragma(&self, conn: &mut Self::Connection, pragma: &str) -> Result<(), StoreError> {
        let _ = (conn, pragma);
        Ok(())
    }

    /// Close the connection. Defaults to dropping `conn`.
    fn close(&self, conn: Self::Connection) {
        drop(conn);
    }
}

/// Optional configuration overrides for [`read_sqlite_snapshot_with_config`].
#[derive(Debug, Clone, Default)]
pub struct SnapshotConfig {
    /// Copy mode (`Wal` or `Always`).
    pub copy_mode: CopyMode,
    /// Optional custom parent directory for temporary snapshot folders.
    /// Defaults to `std::env::temp_dir()`.
    pub temp_root: Option<PathBuf>,
    /// Optional deterministic timestamp override (milliseconds since epoch) for
    /// testing the `SNAPSHOT_SETTLED_MS` cache eligibility rule.
    pub now_ms: Option<i64>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct FileStatSnapshot {
    dev: u64,
    ino: u64,
    size: u64,
    mtime_ns: i128,
    ctime_ns: i128,
}

impl FileStatSnapshot {
    fn from_metadata(meta: &Metadata) -> Result<Self, StoreError> {
        if !meta.is_file() {
            return Err(StoreError::SnapshotUnavailable(
                "target is not a regular file".to_owned(),
            ));
        }
        #[cfg(unix)]
        {
            let mtime_ns = i128::from(meta.mtime()) * 1_000_000_000 + i128::from(meta.mtime_nsec());
            let ctime_ns = i128::from(meta.ctime()) * 1_000_000_000 + i128::from(meta.ctime_nsec());
            Ok(Self {
                dev: meta.dev(),
                ino: meta.ino(),
                size: meta.size(),
                mtime_ns,
                ctime_ns,
            })
        }
        #[cfg(not(unix))]
        {
            let mtime_ns = meta
                .modified()
                .ok()
                .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
                .map_or(0, |d| d.as_nanos() as i128);
            Ok(Self {
                dev: 0,
                ino: 0,
                size: meta.len(),
                mtime_ns,
                ctime_ns: mtime_ns,
            })
        }
    }

    fn key_part(self) -> String {
        format!(
            "{}:{}:{}:{}:{}",
            self.dev, self.ino, self.size, self.mtime_ns, self.ctime_ns
        )
    }

    fn settled_at(self, began_ms: i64) -> bool {
        let mtime_ms = (self.mtime_ns / 1_000_000) as i64;
        let ctime_ms = (self.ctime_ns / 1_000_000) as i64;
        began_ms.saturating_sub(mtime_ms) >= SNAPSHOT_SETTLED_MS
            && began_ms.saturating_sub(ctime_ms) >= SNAPSHOT_SETTLED_MS
    }
}

struct TrackedFile {
    path: PathBuf,
    file: File,
    stat: FileStatSnapshot,
}

struct SnapshotDirGuard {
    dir: PathBuf,
}

impl Drop for SnapshotDirGuard {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.dir);
    }
}

static SNAPSHOT_COUNTER: AtomicU64 = AtomicU64::new(0);

fn create_snapshot_dir(base: &Path) -> Result<SnapshotDirGuard, StoreError> {
    let pid = std::process::id();
    for _ in 0..64 {
        let seq = SNAPSHOT_COUNTER.fetch_add(1, Ordering::Relaxed);
        let candidate = base.join(format!("ovis-sqlite-snapshot-{pid}-{}-{seq}", now_ms()));
        match fs::create_dir(&candidate) {
            Ok(()) => {
                let canonical = fs::canonicalize(&candidate).map_err(|e| {
                    let _ = fs::remove_dir_all(&candidate);
                    StoreError::SnapshotUnavailable(format!(
                        "failed to canonicalize snapshot dir: {e}"
                    ))
                })?;
                return Ok(SnapshotDirGuard { dir: canonical });
            }
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(e) => {
                return Err(StoreError::SnapshotUnavailable(format!(
                    "failed to create snapshot dir: {e}"
                )));
            }
        }
    }
    Err(StoreError::SnapshotUnavailable(
        "exhausted snapshot directory name attempts".to_owned(),
    ))
}

fn append_suffix(path: &Path, suffix: &str) -> PathBuf {
    let mut os: OsString = path.as_os_str().to_os_string();
    os.push(suffix);
    PathBuf::from(os)
}

fn open_readonly_nofollow(path: &Path) -> Result<File, StoreError> {
    let lmeta = fs::symlink_metadata(path)
        .map_err(|e| StoreError::SnapshotUnavailable(format!("stat failed: {e}")))?;
    if !lmeta.file_type().is_file() {
        return Err(StoreError::SnapshotUnavailable(
            "path is a symlink or non-regular file".to_owned(),
        ));
    }
    let mut opts = OpenOptions::new();
    opts.read(true);
    #[cfg(unix)]
    {
        opts.custom_flags(libc::O_NONBLOCK | libc::O_NOFOLLOW);
    }
    opts.open(path)
        .map_err(|e| StoreError::SnapshotUnavailable(format!("open failed: {e}")))
}

/// Converts a filesystem path to a `file://` URL matching Node's `pathToFileURL`.
#[must_use]
pub fn path_to_file_url(path: &Path) -> String {
    let raw = path.to_string_lossy();
    let mut out = String::with_capacity(raw.len() + 16);
    out.push_str("file://");
    if !raw.starts_with('/') {
        out.push('/');
    }
    for byte in raw.as_bytes() {
        match *byte {
            b'%' => out.push_str("%25"),
            b'?' => out.push_str("%3F"),
            b'#' => out.push_str("%23"),
            b' ' => out.push_str("%20"),
            b'\n' => out.push_str("%0A"),
            b'\r' => out.push_str("%0D"),
            b'\t' => out.push_str("%09"),
            b'\\' => out.push('/'),
            c => out.push(char::from(c)),
        }
    }
    out
}

fn read_exact_at(file: &File, buf: &mut [u8], offset: u64) -> Result<usize, StoreError> {
    #[cfg(unix)]
    {
        file.read_at(buf, offset)
            .map_err(|e| StoreError::SnapshotUnavailable(format!("read failed: {e}")))
    }
    #[cfg(not(unix))]
    {
        use std::io::{Read as _, Seek as _, SeekFrom};
        let mut f = file
            .try_clone()
            .map_err(|e| StoreError::SnapshotUnavailable(format!("clone failed: {e}")))?;
        f.seek(SeekFrom::Start(offset))
            .map_err(|e| StoreError::SnapshotUnavailable(format!("seek failed: {e}")))?;
        f.read(buf)
            .map_err(|e| StoreError::SnapshotUnavailable(format!("read failed: {e}")))
    }
}

/// Reads an agent's live SQLite database at `db_path` using default configuration
/// (`CopyMode::Wal`, system temp directory, current wall clock).
///
/// # Errors
/// Returns [`StoreError::InvalidArgument`] if `db_path` is empty, or
/// [`StoreError::SnapshotUnavailable`] if the database cannot be safely snapshotted
/// or changes during the read.
pub fn read_sqlite_snapshot<T, O, C, R>(
    db_path: &Path,
    opener: &O,
    read: R,
    cache: Option<&mut C>,
    max_bytes: u64,
    before_open: Option<&mut dyn FnMut()>,
    copy_mode: CopyMode,
) -> Result<T, StoreError>
where
    T: Clone,
    O: SqliteOpener,
    C: SnapshotCache<T>,
    R: FnOnce(&mut O::Connection) -> Result<T, StoreError>,
{
    let config = SnapshotConfig {
        copy_mode,
        temp_root: None,
        now_ms: None,
    };
    read_sqlite_snapshot_with_config(
        db_path,
        opener,
        read,
        cache,
        max_bytes,
        before_open,
        &config,
    )
}

/// Full-featured entry point for reading a live SQLite database with injectable
/// temporary directory and clock.
///
/// # Errors
/// Returns [`StoreError::InvalidArgument`] if `db_path` is empty, or
/// [`StoreError::SnapshotUnavailable`] if any pre-read, copy, open, or post-read
/// consistency check fails.
pub fn read_sqlite_snapshot_with_config<T, O, C, R>(
    db_path: &Path,
    opener: &O,
    read: R,
    cache: Option<&mut C>,
    max_bytes: u64,
    before_open: Option<&mut dyn FnMut()>,
    config: &SnapshotConfig,
) -> Result<T, StoreError>
where
    T: Clone,
    O: SqliteOpener,
    C: SnapshotCache<T>,
    R: FnOnce(&mut O::Connection) -> Result<T, StoreError>,
{
    if db_path.as_os_str().is_empty() {
        return Err(StoreError::InvalidArgument(
            "db_path must not be empty".to_owned(),
        ));
    }

    let began = config.now_ms.unwrap_or_else(now_ms);

    let canonical_db = fs::canonicalize(db_path)
        .map_err(|e| StoreError::SnapshotUnavailable(format!("canonicalize failed: {e}")))?;
    if canonical_db != db_path {
        return Err(StoreError::SnapshotUnavailable(
            "db_path is not canonical (symlink or relative component)".to_owned(),
        ));
    }

    let main_file = open_readonly_nofollow(db_path)?;
    let main_meta = main_file
        .metadata()
        .map_err(|e| StoreError::SnapshotUnavailable(format!("fstat failed: {e}")))?;
    let before = FileStatSnapshot::from_metadata(&main_meta)?;

    let wal_path = append_suffix(db_path, "-wal");
    let shm_path = append_suffix(db_path, "-shm");
    let journal_path = append_suffix(db_path, "-journal");

    let wal_before = wal_path.exists();
    let shm_before = shm_path.exists();

    let mut header = [0u8; 20];
    let header_read = read_exact_at(&main_file, &mut header, 0)?;
    let wal = header_read == 20 && header[18] == 2 && header[19] == 2;

    let mut files = vec![TrackedFile {
        path: db_path.to_path_buf(),
        file: main_file,
        stat: before,
    }];

    if let Some(hook) = before_open {
        hook();
    }

    let mut immutable = true;
    #[cfg(target_os = "linux")]
    let descriptor: Option<PathBuf> = Some(PathBuf::from(format!(
        "/dev/fd/{}",
        files[0].file.as_raw_fd()
    )));
    #[cfg(target_os = "macos")]
    let descriptor: Option<PathBuf> = if immutable {
        Some(PathBuf::from(format!(
            "/dev/fd/{}",
            files[0].file.as_raw_fd()
        )))
    } else {
        None
    };
    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    let descriptor: Option<PathBuf> = None;

    let mut name = descriptor.clone().unwrap_or_else(|| db_path.to_path_buf());
    let mut snapshot_guard: Option<SnapshotDirGuard> = None;
    let mut catalog_key: Option<String> = None;
    let mut reused: Option<T> = None;

    let paired = wal && wal_before && shm_before;
    if paired || config.copy_mode == CopyMode::Always {
        let suffixes: &[&str] = if paired {
            &["-wal", "-shm"]
        } else if wal_before {
            &["-wal"]
        } else {
            &[]
        };
        for suffix in suffixes {
            let side_path = append_suffix(db_path, suffix);
            let side_file = open_readonly_nofollow(&side_path)?;
            let side_meta = side_file
                .metadata()
                .map_err(|e| StoreError::SnapshotUnavailable(format!("side fstat failed: {e}")))?;
            let side_stat = FileStatSnapshot::from_metadata(&side_meta)?;
            files.push(TrackedFile {
                path: side_path,
                file: side_file,
                stat: side_stat,
            });
        }

        let snapshot_indices: Vec<usize> = files
            .iter()
            .enumerate()
            .filter(|(_, f)| !f.path.to_string_lossy().ends_with("-shm"))
            .map(|(i, _)| i)
            .collect();

        let total_bytes: u128 = snapshot_indices
            .iter()
            .map(|&i| u128::from(files[i].stat.size))
            .sum();
        if total_bytes > u128::from(max_bytes) {
            return Err(StoreError::SnapshotUnavailable(format!(
                "snapshot size {total_bytes} exceeds max_bytes {max_bytes}"
            )));
        }

        let key = snapshot_indices
            .iter()
            .map(|&i| files[i].stat.key_part())
            .collect::<Vec<_>>()
            .join("|");

        if let Some(c) = cache.as_deref() {
            reused = c.get(&key);
        }
        if reused.is_some()
            || snapshot_indices
                .iter()
                .all(|&i| files[i].stat.settled_at(began))
        {
            catalog_key = Some(key);
        }

        if reused.is_none() {
            let tmp_base = config.temp_root.clone().unwrap_or_else(std::env::temp_dir);
            let guard = create_snapshot_dir(&tmp_base)?;
            let snap_db = guard.dir.join("snapshot.db");
            let mut buf = vec![0u8; 64 * 1024];

            for (idx, &file_idx) in snapshot_indices.iter().enumerate() {
                let target_path = if idx == 0 {
                    snap_db.clone()
                } else {
                    append_suffix(&snap_db, "-wal")
                };
                let mut open_opts = OpenOptions::new();
                open_opts.write(true).create_new(true);
                #[cfg(unix)]
                {
                    open_opts.mode(0o600);
                }
                let mut target = open_opts.open(&target_path).map_err(|e| {
                    StoreError::SnapshotUnavailable(format!("create snapshot file failed: {e}"))
                })?;

                let size = files[file_idx].stat.size;
                let mut offset: u64 = 0;
                while offset < size {
                    let to_read =
                        usize::try_from((size - offset).min(buf.len() as u64)).unwrap_or(buf.len());
                    let got = read_exact_at(&files[file_idx].file, &mut buf[..to_read], offset)?;
                    if got == 0 {
                        return Err(StoreError::SnapshotUnavailable(
                            "unexpected EOF while copying snapshot".to_owned(),
                        ));
                    }
                    target.write_all(&buf[..got]).map_err(|e| {
                        StoreError::SnapshotUnavailable(format!("write snapshot failed: {e}"))
                    })?;
                    offset += got as u64;
                }
            }

            name = snap_db;
            snapshot_guard = Some(guard);
        }
        immutable = false;
    }

    let value = if let Some(val) = reused {
        val
    } else {
        let target = if immutable {
            format!("{}?immutable=1", path_to_file_url(&name))
        } else {
            name.to_string_lossy().into_owned()
        };
        let open_options = SqliteOpenOptions {
            target,
            path: name.clone(),
            immutable,
            nofollow: descriptor.is_none() || snapshot_guard.is_some(),
            busy_timeout_ms: 100,
        };
        let mut conn = opener
            .open(&open_options)
            .map_err(|e| StoreError::SnapshotUnavailable(format!("sqlite opener failed: {e}")))?;

        let opened_meta = fs::metadata(db_path)
            .map_err(|e| StoreError::SnapshotUnavailable(format!("post-open stat failed: {e}")))?;
        let opened = FileStatSnapshot::from_metadata(&opened_meta)?;
        let opened_canonical = fs::canonicalize(db_path).map_err(|e| {
            StoreError::SnapshotUnavailable(format!("post-open canonicalize failed: {e}"))
        })?;
        if opened.dev != before.dev || opened.ino != before.ino || opened_canonical != db_path {
            opener.close(conn);
            return Err(StoreError::SnapshotUnavailable(
                "db_path changed between open and read".to_owned(),
            ));
        }

        if let Err(e) = opener.exec_pragma(&mut conn, "PRAGMA busy_timeout = 100") {
            opener.close(conn);
            return Err(StoreError::SnapshotUnavailable(format!(
                "pragma failed: {e}"
            )));
        }

        let read_result = read(&mut conn);
        opener.close(conn);
        read_result.map_err(|e| {
            StoreError::SnapshotUnavailable(format!("database read callback failed: {e}"))
        })?
    };

    for tracked in &files {
        let after_meta = fs::metadata(&tracked.path)
            .map_err(|e| StoreError::SnapshotUnavailable(format!("post-read stat failed: {e}")))?;
        let pinned_meta = tracked
            .file
            .metadata()
            .map_err(|e| StoreError::SnapshotUnavailable(format!("post-read fstat failed: {e}")))?;
        let after = FileStatSnapshot::from_metadata(&after_meta)?;
        let pinned = FileStatSnapshot::from_metadata(&pinned_meta)?;
        let after_canonical = fs::canonicalize(&tracked.path).map_err(|e| {
            StoreError::SnapshotUnavailable(format!("post-read canonicalize failed: {e}"))
        })?;
        if after.dev != tracked.stat.dev
            || after.ino != tracked.stat.ino
            || after_canonical != tracked.path
            || pinned.size != tracked.stat.size
            || pinned.mtime_ns != tracked.stat.mtime_ns
            || pinned.ctime_ns != tracked.stat.ctime_ns
        {
            return Err(StoreError::SnapshotUnavailable(
                "database file mutated during read".to_owned(),
            ));
        }
    }

    if wal_path.exists() != wal_before
        || shm_path.exists() != shm_before
        || (!wal && journal_path.exists())
    {
        return Err(StoreError::SnapshotUnavailable(
            "SQLite side files changed during read".to_owned(),
        ));
    }

    if let (Some(key), Some(c)) = (catalog_key, cache) {
        c.set(key, value.clone());
    }

    drop(snapshot_guard);
    Ok(value)
}
