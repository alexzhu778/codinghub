//! Bounded, cached, deadline-aware Pi session metadata reader.
//!
//! 1:1 port of `ovis/server/pi-session-metadata.ts` with injectable I/O & clock
//! traits so all tests run deterministically without spawning threads or sleeping.

use std::collections::HashSet;
use std::fs::File;
use std::io::Read;
use std::os::unix::fs::{FileExt, MetadataExt};
use std::path::Path;

use indexmap::IndexMap;

use crate::error::{MetadataBusyReason, Result, StoreError};
use crate::pi_session_label::{PiLabel, PiLabelHeader, PiLabelParser};

pub const PI_CHUNK_BYTES: usize = 64 * 1024;
pub const PI_READ_DEADLINE_MS: f64 = 2000.0;
pub const PI_HEADER_DEADLINE_MS: f64 = 10_000.0;
pub const PI_READERS: usize = 2;
pub const PI_WAITING: usize = 32;
pub const PI_CACHE_ENTRIES: usize = 256;

/// Whether to read the full session labels or stop after the first header chunk.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReadMode {
    Labels,
    Header,
}

/// File descriptor metadata used to detect concurrent modification and cache hits.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FileIdentity {
    pub dev: u64,
    pub ino: u64,
    pub size: u64,
    pub mtime_ms: i64,
    pub ctime_ms: i64,
    pub mtime_ns: i128,
    pub ctime_ns: i128,
}

impl FileIdentity {
    pub fn from_metadata(meta: &std::fs::Metadata) -> Self {
        let mtime_ns = (meta.mtime() as i128) * 1_000_000_000 + (meta.mtime_nsec() as i128);
        let ctime_ns = (meta.ctime() as i128) * 1_000_000_000 + (meta.ctime_nsec() as i128);
        Self {
            dev: meta.dev(),
            ino: meta.ino(),
            size: meta.size(),
            mtime_ms: (mtime_ns / 1_000_000) as i64,
            ctime_ms: (ctime_ns / 1_000_000) as i64,
            mtime_ns,
            ctime_ns,
        }
    }

    pub fn cache_key(&self) -> String {
        format!(
            "{}:{}:{}:{}:{}:{}:{}",
            self.dev,
            self.ino,
            self.size,
            self.mtime_ms,
            self.ctime_ms,
            self.mtime_ns,
            self.ctime_ns
        )
    }

    pub fn unchanged(&self, other: &Self) -> bool {
        self.size == other.size
            && self.mtime_ns == other.mtime_ns
            && self.ctime_ns == other.ctime_ns
    }
}

/// Injectable descriptor I/O handle for `PiSessionReader`.
pub trait SessionDescriptor {
    fn stat(&mut self) -> std::io::Result<FileIdentity>;
    fn read_at(&mut self, buf: &mut [u8], offset: u64) -> std::io::Result<usize>;
}

/// Default `std::fs::File`-backed descriptor.
pub struct OsSessionDescriptor(pub File);

impl OsSessionDescriptor {
    pub fn open(path: &Path) -> std::io::Result<Self> {
        Ok(Self(File::open(path)?))
    }
}

impl SessionDescriptor for OsSessionDescriptor {
    fn stat(&mut self) -> std::io::Result<FileIdentity> {
        let meta = self.0.metadata()?;
        Ok(FileIdentity::from_metadata(&meta))
    }

    fn read_at(&mut self, buf: &mut [u8], offset: u64) -> std::io::Result<usize> {
        self.0.read_at(buf, offset)
    }
}

/// Optional caching parameters for a `PiSessionReader::read` call.
pub struct CacheSpec<'a> {
    pub path: String,
    pub scope: String,
    pub accept_header: Option<&'a dyn Fn(&PiLabelHeader) -> bool>,
    pub on_headerless: Option<&'a mut dyn FnMut()>,
}

/// Resource counts snapshot for regression instrumentation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ReaderSize {
    pub active: usize,
    pub waiting: usize,
}

#[derive(Debug, Clone)]
struct Progress {
    parser: PiLabelParser,
    position: u64,
}

#[derive(Debug, Clone)]
struct Cached {
    key: String,
    scope: String,
    label: Option<PiLabel>,
    progress: Option<Progress>,
}

/// Bounded LRU-cached Pi session metadata reader.
pub struct PiSessionReader {
    listing_deadline_ms: f64,
    stopped: bool,
    active: usize,
    waiting: usize,
    labels: IndexMap<String, Cached>,
}

impl Default for PiSessionReader {
    fn default() -> Self {
        Self::new(PI_READ_DEADLINE_MS)
    }
}

impl PiSessionReader {
    pub fn new(listing_deadline_ms: f64) -> Self {
        Self {
            listing_deadline_ms,
            stopped: false,
            active: 0,
            waiting: 0,
            labels: IndexMap::new(),
        }
    }

    pub fn listing_deadline_ms(&self) -> f64 {
        self.listing_deadline_ms
    }

    /// Read session metadata from an opened descriptor with deadline and caching.
    pub fn read_with_clock<D, FOpen, FNow>(
        &mut self,
        open: FOpen,
        deadline_ms: f64,
        mut cache: Option<CacheSpec<'_>>,
        mode: ReadMode,
        now_ms: FNow,
    ) -> Result<Option<PiLabel>>
    where
        D: SessionDescriptor,
        FOpen: FnOnce(&mut dyn FnMut() -> Result<()>) -> Result<Option<D>>,
        FNow: Fn() -> f64,
    {
        if self.stopped {
            return Err(StoreError::MetadataBusy(MetadataBusyReason::Stopped));
        }
        if self.active >= PI_READERS && self.waiting >= PI_WAITING {
            return Err(StoreError::MetadataBusy(MetadataBusyReason::Queue));
        }
        if now_ms() >= deadline_ms {
            return Err(StoreError::MetadataDeadline { partial: None });
        }

        self.active += 1;
        let result = self.scan(open, deadline_ms, &mut cache, mode, &now_ms);
        self.active = self.active.saturating_sub(1);
        result
    }

    /// Convenience helper for reading a local path using `std::fs::File` and wall-clock time.
    pub fn read_path(
        &mut self,
        path: &Path,
        deadline_ms: f64,
        cache: Option<CacheSpec<'_>>,
        mode: ReadMode,
    ) -> Result<Option<PiLabel>> {
        let start = std::time::Instant::now();
        self.read_with_clock(
            |check_active| {
                check_active()?;
                match OsSessionDescriptor::open(path) {
                    Ok(desc) => Ok(Some(desc)),
                    Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(None),
                    Err(err) => Err(StoreError::Io {
                        path: path.display().to_string(),
                        source: err,
                    }),
                }
            },
            deadline_ms,
            cache,
            mode,
            || start.elapsed().as_secs_f64() * 1000.0,
        )
    }

    fn scan<D, FOpen, FNow>(
        &mut self,
        open: FOpen,
        deadline_ms: f64,
        cache: &mut Option<CacheSpec<'_>>,
        mode: ReadMode,
        now_ms: &FNow,
    ) -> Result<Option<PiLabel>>
    where
        D: SessionDescriptor,
        FOpen: FnOnce(&mut dyn FnMut() -> Result<()>) -> Result<Option<D>>,
        FNow: Fn() -> f64,
    {
        let stopped = self.stopped;
        let mut partial: Option<PiLabel> = None;

        let check_active = |partial_ref: &Option<PiLabel>| -> Result<()> {
            if stopped {
                return Err(StoreError::MetadataBusy(MetadataBusyReason::Stopped));
            }
            if now_ms() >= deadline_ms {
                return Err(StoreError::MetadataDeadline {
                    partial: partial_ref.clone().map(Box::new),
                });
            }
            Ok(())
        };

        check_active(&partial)?;
        let mut open_check = || -> Result<()> {
            if stopped {
                return Err(StoreError::MetadataBusy(MetadataBusyReason::Stopped));
            }
            if now_ms() >= deadline_ms {
                return Err(StoreError::MetadataDeadline { partial: None });
            }
            Ok(())
        };
        let mut desc = match open(&mut open_check) {
            Ok(Some(d)) => d,
            Ok(None) => {
                check_active(&partial)?;
                return Ok(None);
            }
            Err(err) => {
                if matches!(
                    err,
                    StoreError::MetadataDeadline { .. } | StoreError::MetadataBusy(_)
                ) {
                    return Err(err);
                }
                check_active(&partial)?;
                if mode == ReadMode::Header {
                    return Err(StoreError::MetadataBusy(MetadataBusyReason::Read));
                }
                return Ok(None);
            }
        };
        check_active(&partial)?;

        let before = desc
            .stat()
            .map_err(|_| StoreError::MetadataBusy(MetadataBusyReason::Read))?;
        check_active(&partial)?;
        let key = before.cache_key();

        let mut parser = PiLabelParser::new();
        let mut position = 0u64;

        let cached = if let Some(spec) = cache.as_ref() {
            self.labels.shift_remove(&spec.path)
        } else {
            None
        };

        if let (Some(spec), Some(entry)) = (cache.as_mut(), cached)
            && entry.key == key
        {
            let candidate = entry
                .progress
                .as_ref()
                .map(|p| p.parser.partial())
                .or_else(|| entry.label.clone());
            if !header_accepted(candidate.as_ref(), spec.accept_header) {
                return Ok(None);
            }
            if entry.progress.is_none() {
                let label = entry.label.clone();
                self.labels.insert(
                    spec.path.clone(),
                    Cached {
                        key: entry.key,
                        scope: spec.scope.clone(),
                        label: entry.label,
                        progress: None,
                    },
                );
                if label.is_none()
                    && let Some(cb) = spec.on_headerless.as_mut()
                {
                    cb();
                }
                return Ok(label);
            }
            if let Some(progress) = entry.progress {
                parser = progress.parser;
                position = progress.position;
                partial = Some(parser.partial());
                if mode == ReadMode::Header
                    && partial.as_ref().and_then(|l| l.header.as_ref()).is_some()
                {
                    self.labels.insert(
                        spec.path.clone(),
                        Cached {
                            key: entry.key,
                            scope: spec.scope.clone(),
                            label: partial.clone(),
                            progress: Some(Progress { parser, position }),
                        },
                    );
                    return Ok(partial);
                }
            }
        }

        let mut buffer = vec![0u8; PI_CHUNK_BYTES];
        let end = before.size;
        while position < end {
            if let Err(err) = check_active(&partial) {
                self.save_deadline_progress(cache.as_ref(), &key, &partial, parser, position);
                return Err(err);
            }
            let length = (PI_CHUNK_BYTES as u64).min(end - position) as usize;
            let count = desc
                .read_at(&mut buffer[..length], position)
                .map_err(|_| StoreError::MetadataBusy(MetadataBusyReason::Read))?;
            if count == 0 || count > length {
                return Err(StoreError::MetadataBusy(MetadataBusyReason::Read));
            }
            parser.feed(&buffer[..count]);
            position += count as u64;
            if let Err(err) = check_active(&partial) {
                self.save_deadline_progress(cache.as_ref(), &key, &partial, parser, position);
                return Err(err);
            }
            if mode == ReadMode::Header {
                break;
            }
            if partial.is_none() && parser.partial().header.is_some() {
                let mid = desc
                    .stat()
                    .map_err(|_| StoreError::MetadataBusy(MetadataBusyReason::Read))?;
                if !before.unchanged(&mid) {
                    return Err(StoreError::MetadataBusy(MetadataBusyReason::Read));
                }
                partial = Some(parser.partial());
                if let Err(err) = check_active(&partial) {
                    self.save_deadline_progress(cache.as_ref(), &key, &partial, parser, position);
                    return Err(err);
                }
            }
        }

        if let Err(err) = check_active(&partial) {
            self.save_deadline_progress(cache.as_ref(), &key, &partial, parser, position);
            return Err(err);
        }
        let after = desc
            .stat()
            .map_err(|_| StoreError::MetadataBusy(MetadataBusyReason::Read))?;
        if let Err(err) = check_active(&partial) {
            self.save_deadline_progress(cache.as_ref(), &key, &partial, parser, position);
            return Err(err);
        }
        if !before.unchanged(&after) {
            return Err(StoreError::MetadataBusy(MetadataBusyReason::Read));
        }

        if mode == ReadMode::Header && position < end {
            let label = parser.partial();
            let accepted = cache
                .as_ref()
                .map(|s| header_accepted(Some(&label), s.accept_header))
                .unwrap_or(true);
            if !accepted {
                return Ok(None);
            }
            if let Some(spec) = cache.as_ref() {
                self.remember(
                    &spec.path,
                    Cached {
                        key,
                        scope: spec.scope.clone(),
                        label: Some(label.clone()),
                        progress: Some(Progress { parser, position }),
                    },
                );
            }
            return Ok(Some(label));
        }

        let finished = parser.finish();
        let label = if finished.header.is_none() {
            None
        } else {
            Some(finished)
        };
        let accepted = cache
            .as_ref()
            .map(|s| header_accepted(label.as_ref(), s.accept_header))
            .unwrap_or(true);
        if !accepted {
            return Ok(None);
        }
        // One-chunk headerless files stay uncached; longer headerless files are cached
        // so they don't restart their scan on every open.
        if label.is_none() && end <= PI_CHUNK_BYTES as u64 {
            return Ok(None);
        }
        if let Some(spec) = cache.as_mut() {
            self.remember(
                &spec.path,
                Cached {
                    key,
                    scope: spec.scope.clone(),
                    label: label.clone(),
                    progress: None,
                },
            );
            if label.is_none()
                && let Some(cb) = spec.on_headerless.as_mut()
            {
                cb();
            }
        }
        Ok(label)
    }

    fn save_deadline_progress(
        &mut self,
        cache: Option<&CacheSpec<'_>>,
        key: &str,
        partial: &Option<PiLabel>,
        parser: PiLabelParser,
        position: u64,
    ) {
        if key.is_empty() || position == 0 {
            return;
        }
        if let Some(spec) = cache {
            self.remember(
                &spec.path,
                Cached {
                    key: key.to_string(),
                    scope: spec.scope.clone(),
                    label: partial.clone(),
                    progress: Some(Progress { parser, position }),
                },
            );
        }
    }

    fn remember(&mut self, path: &str, entry: Cached) {
        if self.stopped {
            return;
        }
        if let Some(existing) = self.labels.get(path)
            && existing.key == entry.key
        {
            if existing.progress.is_none() {
                return;
            }
            if let (Some(ep), Some(np)) = (&existing.progress, &entry.progress)
                && ep.position > np.position
            {
                return;
            }
        }
        self.labels.shift_remove(path);
        self.labels.insert(path.to_string(), entry);
        while self.labels.len() > PI_CACHE_ENTRIES {
            let _ = self.labels.shift_remove_index(0);
        }
    }

    /// Stop the reader and clear all cached entries.
    pub fn close(&mut self) {
        self.stopped = true;
        self.labels.clear();
    }

    /// Retain only cached entries in `scope` whose paths appear in `paths`.
    pub fn retain(&mut self, scope: &str, paths: &[String]) {
        let listed: HashSet<&str> = paths.iter().map(String::as_str).collect();
        self.labels
            .retain(|path, entry| entry.scope != scope || listed.contains(path.as_str()));
    }

    /// Cache count only (regression instrumentation).
    pub fn cache_size(&self) -> usize {
        self.labels.len()
    }

    /// Active and waiting task counts (regression instrumentation).
    pub fn size(&self) -> ReaderSize {
        ReaderSize {
            active: self.active,
            waiting: self.waiting,
        }
    }
}

fn header_accepted(
    label: Option<&PiLabel>,
    accept_header: Option<&dyn Fn(&PiLabelHeader) -> bool>,
) -> bool {
    let Some(header) = label.and_then(|l| l.header.as_ref()) else {
        return true;
    };
    let Some(accept) = accept_header else {
        return true;
    };
    accept(header)
}

/// Helper to read all bytes of a file into a `PiLabelParser` (useful for quick in-memory parsing).
pub fn parse_pi_label_from_reader<R: Read>(mut reader: R) -> std::io::Result<PiLabel> {
    let mut parser = PiLabelParser::new();
    let mut buf = [0u8; PI_CHUNK_BYTES];
    loop {
        let n = reader.read(&mut buf)?;
        if n == 0 {
            break;
        }
        parser.feed(&buf[..n]);
    }
    Ok(parser.finish())
}
