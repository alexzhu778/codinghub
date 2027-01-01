//! Transcript file revision tracking and identity generation, ported 1:1 from
//! `ovis/server/conversation.ts` (`transcriptGeneration`, `transcriptRevisionSteps`,
//! `authorizedFile`, `stillAuthorized`).
//!
//! Uses `libc::O_RDONLY | libc::O_NONBLOCK | libc::O_NOFOLLOW` for safe Unix opens.

use std::fs::{self, File, OpenOptions};
use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as BASE64_STANDARD;
use indexmap::IndexMap;
use ovis_conversation_and_ledgers::conversation_shared::TRANSCRIPT_WINDOW_BYTES;
use sha2::{Digest, Sha256};

use crate::engine::PREFIX_BYTES;

const REVISION_CACHE_LIMIT: usize = 64;
const HASH_CHUNK_BYTES: usize = 64 * 1024;

static GENERATION_COUNTER: AtomicU64 = AtomicU64::new(1);

fn next_generation_token() -> String {
    let seq = GENERATION_COUNTER.fetch_add(1, Ordering::Relaxed);
    let mut hasher = Sha256::new();
    hasher.update(format!("ovis-rev:{}:{seq}", std::process::id()));
    let digest = hasher.finalize();
    format!(
        "{:08x}-{:04x}-{:04x}-{:04x}-{:012x}",
        u32::from_be_bytes([digest[0], digest[1], digest[2], digest[3]]),
        u16::from_be_bytes([digest[4], digest[5]]),
        u16::from_be_bytes([digest[6], digest[7]]),
        u16::from_be_bytes([digest[8], digest[9]]),
        u64::from_be_bytes([
            0, 0, digest[10], digest[11], digest[12], digest[13], digest[14], digest[15]
        ]),
    )
}

/// File stat fields required for transcript revision tracking.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RevisionStat {
    pub dev: u64,
    pub ino: u64,
    pub size: u64,
    pub mtime_ns: i128,
    pub ctime_ns: i128,
}

impl RevisionStat {
    /// Captures [`RevisionStat`] from an existing filesystem path via `fs::metadata`.
    pub fn from_path(path: &Path) -> std::io::Result<Self> {
        let meta = fs::metadata(path)?;
        Ok(Self::from_metadata(&meta))
    }

    /// Captures [`RevisionStat`] from [`fs::Metadata`].
    #[cfg(unix)]
    #[must_use]
    pub fn from_metadata(meta: &fs::Metadata) -> Self {
        use std::os::unix::fs::MetadataExt;
        Self {
            dev: meta.dev(),
            ino: meta.ino(),
            size: meta.len(),
            mtime_ns: i128::from(meta.mtime()) * 1_000_000_000 + i128::from(meta.mtime_nsec()),
            ctime_ns: i128::from(meta.ctime()) * 1_000_000_000 + i128::from(meta.ctime_nsec()),
        }
    }

    #[cfg(not(unix))]
    #[must_use]
    pub fn from_metadata(meta: &fs::Metadata) -> Self {
        let mtime_ns = meta
            .modified()
            .ok()
            .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
            .map_or(0, |d| d.as_nanos() as i128);
        Self {
            dev: 0,
            ino: 0,
            size: meta.len(),
            mtime_ns,
            ctime_ns: mtime_ns,
        }
    }

    /// Encodes `dev` and `ino` in base-36 matching `conversation.ts:528` (`${dev.toString(36)}-${ino.toString(36)}`).
    #[must_use]
    pub fn base36_identity(&self) -> String {
        format!("{}-{}", to_base36(self.dev), to_base36(self.ino))
    }
}

/// Formats a `u64` in lowercase base-36 (matching JavaScript `Number.prototype.toString(36)`).
#[must_use]
pub fn to_base36(mut value: u64) -> String {
    const DIGITS: &[u8; 36] = b"0123456789abcdefghijklmnopqrstuvwxyz";
    if value == 0 {
        return "0".to_string();
    }
    let mut buf = Vec::with_capacity(13);
    while value > 0 {
        buf.push(DIGITS[(value % 36) as usize]);
        value /= 36;
    }
    buf.reverse();
    String::from_utf8(buf).unwrap_or_else(|_| "0".to_string())
}

/// Authorized file identity captured before opening a transcript.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AuthorizedFile {
    pub dev: u64,
    pub ino: u64,
    pub is_symlink: bool,
}

/// Authorizes `path` as a regular file, optionally rejecting symlinks or paths
/// whose canonical path differs from `path`.
///
/// Matches `authorizedFile` in `ovis/server/conversation.ts:284`.
#[cfg(unix)]
#[must_use]
pub fn authorized_file(path: &Path, no_links: bool) -> Option<AuthorizedFile> {
    use std::os::unix::fs::MetadataExt;
    let own = fs::symlink_metadata(path).ok()?;
    let is_symlink = own.file_type().is_symlink();
    if no_links {
        if is_symlink {
            return None;
        }
        let real = fs::canonicalize(path).ok()?;
        if real != path {
            return None;
        }
    }
    let stat = if is_symlink {
        fs::metadata(path).ok()?
    } else {
        own
    };
    if !stat.is_file() {
        return None;
    }
    Some(AuthorizedFile {
        dev: stat.dev(),
        ino: stat.ino(),
        is_symlink,
    })
}

/// Checks whether `path` still refers to the same `(dev, ino)` as `authorized`.
///
/// Matches `stillAuthorized` in `ovis/server/conversation.ts:293`.
#[cfg(unix)]
#[must_use]
pub fn still_authorized(path: &Path, authorized: Option<AuthorizedFile>) -> bool {
    use std::os::unix::fs::MetadataExt;
    let Some(auth) = authorized else {
        return false;
    };
    let Ok(now) = fs::metadata(path) else {
        return false;
    };
    now.dev() == auth.dev && now.ino() == auth.ino
}

/// Opens a transcript file safely for revision hashing using `libc::O_NONBLOCK | libc::O_NOFOLLOW`.
#[cfg(unix)]
fn open_revision_file(path: &Path) -> std::io::Result<File> {
    use std::os::unix::fs::OpenOptionsExt;
    OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NONBLOCK | libc::O_NOFOLLOW)
        .open(path)
}

#[cfg(not(unix))]
fn open_revision_file(path: &Path) -> std::io::Result<File> {
    OpenOptions::new().read(true).open(path)
}

fn hash_range(
    path: &Path,
    stat: RevisionStat,
    mut hasher: Sha256,
    from: u64,
    to: u64,
) -> Option<Sha256> {
    let mut file = open_revision_file(path).ok()?;
    let meta = file.metadata().ok()?;
    let before = RevisionStat::from_metadata(&meta);
    if !meta.is_file() || before.dev != stat.dev || before.ino != stat.ino || before.size < to {
        return None;
    }
    if from > 0 {
        file.seek(SeekFrom::Start(from)).ok()?;
    }
    let mut buf = vec![
        0u8;
        HASH_CHUNK_BYTES
            .min((to.saturating_sub(from)) as usize)
            .max(1)
    ];
    let mut at = from;
    while at < to {
        let want = (to - at).min(buf.len() as u64) as usize;
        let read = file.read(&mut buf[..want]).ok()?;
        if read == 0 {
            return None;
        }
        hasher.update(&buf[..read]);
        at += read as u64;
    }
    let after_meta = file.metadata().ok()?;
    let after = RevisionStat::from_metadata(&after_meta);
    if !after_meta.is_file() || after.dev != stat.dev || after.ino != stat.ino || after.size < to {
        return None;
    }
    Some(hasher)
}

fn digest_base64(hasher: &Sha256) -> String {
    let cloned = hasher.clone();
    BASE64_STANDARD.encode(cloned.finalize())
}

#[derive(Debug, Clone)]
struct PrefixDigest {
    digest: String,
    at: u64,
}

#[derive(Debug, Clone)]
struct TranscriptRevision {
    identity: String,
    size: u64,
    changed: String,
    generation: String,
    hash: Option<Sha256>,
    hashed: u64,
    prefix: Option<PrefixDigest>,
}

/// Tracks per-path transcript revisions to distinguish harmless `utimes`/touch
/// updates (same bytes, new mtime/ctime) from in-place rewrites or truncations
/// that keep the same inode.
///
/// Mirrors `transcriptRevisions` and `transcriptGeneration` in `ovis/server/conversation.ts`.
#[derive(Debug, Default)]
pub struct RevisionTracker {
    revisions: IndexMap<PathBuf, TranscriptRevision>,
}

impl RevisionTracker {
    /// Creates an empty revision tracker.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Clears all tracked revision state.
    pub fn clear(&mut self) {
        self.revisions.clear();
    }

    /// Removes revision state for a single path.
    pub fn forget(&mut self, path: &Path) {
        self.revisions.shift_remove(path);
    }

    /// Computes the generation suffix (`""` or `"-<uuid>"`) for `path` at `stat`.
    ///
    /// - Touching a file (same size, changed mtime/ctime, identical bytes) keeps the
    ///   previous generation so history identity is preserved (#3227).
    /// - Truncating, rewriting bytes at the same size, or modifying prefix bytes while
    ///   growing mints a new generation suffix.
    pub fn transcript_generation(&mut self, path: &Path, stat: RevisionStat, read: bool) -> String {
        let identity = format!("{}:{}", stat.dev, stat.ino);
        let changed = format!("{}:{}", stat.mtime_ns, stat.ctime_ns);
        let previous = self.revisions.get(path).cloned();
        let same = previous.as_ref().is_some_and(|p| p.identity == identity);

        let mut rewritten = same && previous.as_ref().is_some_and(|p| stat.size < p.size);
        let mut hash = if same && !rewritten {
            previous.as_ref().and_then(|p| p.hash.clone())
        } else {
            None
        };
        let mut hashed = if hash.is_some() {
            previous.as_ref().map_or(0, |p| p.hashed)
        } else {
            0
        };

        // Same size, new timestamps: check full digest to distinguish touch vs rewrite.
        if same
            && let Some(prev) = previous.as_ref()
            && stat.size == prev.size
            && changed != prev.changed
        {
            let now = if read && hash.is_some() {
                hash_range(path, stat, Sha256::new(), 0, hashed)
            } else {
                None
            };
            let matches_prev = match (now.as_ref(), hash.as_ref()) {
                (Some(n), Some(h)) => digest_base64(n) == digest_base64(h),
                _ => false,
            };
            if !matches_prev {
                rewritten = true;
            }
        }

        // Prefix check when file grew: first 64 KiB must match previously hashed prefix.
        let mut prefix = if same && !rewritten {
            previous.as_ref().and_then(|p| p.prefix.clone())
        } else {
            None
        };
        let mut head: Option<Sha256> = None;
        if read
            && let Some(pref) = prefix.as_ref()
            && stat.size > pref.at
        {
            let check_to = (PREFIX_BYTES as u64).min(pref.at);
            head = hash_range(path, stat, Sha256::new(), 0, check_to);
            let ok = head
                .as_ref()
                .is_some_and(|h| digest_base64(h) == pref.digest);
            if !ok {
                rewritten = true;
                head = None;
            }
        }
        if read
            && same
            && !rewritten
            && prefix.is_none()
            && previous
                .as_ref()
                .is_some_and(|p| p.size > 0 && stat.size > p.size)
        {
            rewritten = true;
        }

        if rewritten || stat.size > TRANSCRIPT_WINDOW_BYTES as u64 {
            hash = None;
            hashed = 0;
        }
        if read
            && stat.size <= TRANSCRIPT_WINDOW_BYTES as u64
            && (hash.is_none() || hashed < stat.size)
        {
            let start_from = if hash.is_none() { 0 } else { hashed };
            let seed = hash.clone().unwrap_or_default();
            hash = hash_range(path, stat, seed, start_from, stat.size);
            hashed = if hash.is_some() { stat.size } else { 0 };
        }

        if rewritten {
            prefix = None;
            head = None;
        }
        if read && prefix.as_ref().map(|p| p.at) != Some(stat.size) {
            let checked = if head.is_some() {
                prefix
                    .as_ref()
                    .map_or(0, |p| (PREFIX_BYTES as u64).min(p.at))
            } else {
                0
            };
            let to = (PREFIX_BYTES as u64).min(stat.size);
            if checked != to {
                head = hash_range(path, stat, head.unwrap_or_default(), checked, to);
            }
            prefix = head.map(|h| PrefixDigest {
                digest: digest_base64(&h),
                at: stat.size,
            });
        }

        let generation = if rewritten {
            next_generation_token()
        } else if same {
            previous.map_or_else(String::new, |p| p.generation)
        } else {
            String::new()
        };

        let next = TranscriptRevision {
            identity,
            size: stat.size,
            changed,
            generation: generation.clone(),
            hash,
            hashed,
            prefix,
        };
        remember_lru(
            &mut self.revisions,
            path.to_path_buf(),
            next,
            REVISION_CACHE_LIMIT,
        );
        if generation.is_empty() {
            String::new()
        } else {
            format!("-{generation}")
        }
    }

    /// Computes the base history identity string `<dev_b36>-<ino_b36><generation>` for a single-file stream.
    pub fn history_identity(&mut self, path: &Path, stat: RevisionStat) -> String {
        let generation = self.transcript_generation(path, stat, true);
        format!("{}{generation}", stat.base36_identity())
    }
}

/// Inserts `(key, value)` as most-recently-used in an [`IndexMap`], evicting the
/// oldest entry when `map.len() > limit`.
///
/// Matches `remember` in `ovis/server/conversation.ts:983`.
pub fn remember_lru<K, V>(map: &mut IndexMap<K, V>, key: K, value: V, limit: usize)
where
    K: Eq + std::hash::Hash,
{
    map.shift_remove(&key);
    map.insert(key, value);
    if map.len() > limit {
        map.shift_remove_index(0);
    }
}
