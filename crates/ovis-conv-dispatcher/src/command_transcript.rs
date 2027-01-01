//! Windowed command-transcript reader with append overlap validation and Pi branch tracking.
//!
//! Mirrors `readCommandTranscript`, `windowStart`, `chunkDigests`, `sameOverlap`,
//! `resumedBranch`, and `runsOnFromCut` in `ovis/server/conversation.ts:2654-2801`.

use std::collections::{HashMap, HashSet};
use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};

use indexmap::IndexMap;
use ovis_claude_transcript::transcript_records::is_context_clear;
use ovis_conv_normalize::revision::remember_lru;
use ovis_conv_normalize::{RevisionStat, StreamSource, TRANSCRIPT_WINDOW_BYTES};
use ovis_conversation_and_ledgers::conversation_shared::{
    FileIdValue, FileIdentity, OpenBoundError, open_bound, read_bound,
};
use ovis_outcome::outcome::{CommandTranscriptRecord, command_transcript_records};
use serde_json::Value;
use sha2::{Digest, Sha256};

/// Chunk size (64 KiB) used for rolling overlap digests in command-transcript reads.
pub const WINDOW_CHUNK_BYTES: usize = 64 * 1024;

/// Maximum number of remembered Pi branches per cached command transcript.
pub const REMEMBERED_BRANCHES: usize = 8;

/// Maximum number of cached command transcript entries (LRU).
pub const COMMAND_TRANSCRIPT_CACHE_MAX: usize = 4;

/// Pi entry types considered evidence of branch activity when detecting branch resumption.
const PI_EVIDENCE_TYPES: &[&str] = &["message", "custom_message", "compaction", "branch_summary"];

/// Parsed command transcript with stable branch/session identity.
#[derive(Debug, Clone, PartialEq)]
pub struct CommandTranscript {
    pub identity: String,
    pub records: Vec<CommandTranscriptRecord>,
}

/// Computes the byte offset where the command-transcript reading window begins.
///
/// Mirrors `windowStart` in `ovis/server/conversation.ts:2659-2660`.
#[must_use]
pub fn window_start(size: usize) -> usize {
    if size <= TRANSCRIPT_WINDOW_BYTES {
        0
    } else {
        (size - TRANSCRIPT_WINDOW_BYTES).div_ceil(WINDOW_CHUNK_BYTES) * WINDOW_CHUNK_BYTES
    }
}

fn chunk_digest(slice: &[u8]) -> [u8; 32] {
    let mut hasher = Sha256::new();
    hasher.update(slice);
    hasher.finalize().into()
}

fn chunk_digests(bytes: &[u8]) -> Vec<[u8; 32]> {
    if bytes.is_empty() {
        return Vec::new();
    }
    let count = bytes.len().div_ceil(WINDOW_CHUNK_BYTES);
    let mut digests = Vec::with_capacity(count);
    for index in 0..count {
        let lo = index * WINDOW_CHUNK_BYTES;
        let hi = ((index + 1) * WINDOW_CHUNK_BYTES).min(bytes.len());
        digests.push(chunk_digest(&bytes[lo..hi]));
    }
    digests
}

fn same_overlap(
    before_start: usize,
    before_end: usize,
    before_digests: &[[u8; 32]],
    start: usize,
    bytes: &[u8],
    digests: &[[u8; 32]],
) -> bool {
    let mut at = start;
    while at < before_end {
        let end = (at + WINDOW_CHUNK_BYTES).min(before_end);
        let now = if end - at == WINDOW_CHUNK_BYTES {
            match digests.get((at - start) / WINDOW_CHUNK_BYTES) {
                Some(d) => *d,
                None => return false,
            }
        } else {
            let lo = at - start;
            let hi = end - start;
            if hi > bytes.len() {
                return false;
            }
            chunk_digest(&bytes[lo..hi])
        };
        let Some(prev) = before_digests.get((at - before_start) / WINDOW_CHUNK_BYTES) else {
            return false;
        };
        if *prev != now {
            return false;
        }
        at += WINDOW_CHUNK_BYTES;
    }
    true
}

#[derive(Debug, Clone)]
struct BranchLeaf {
    id: String,
    offset: usize,
}

#[derive(Debug, Clone)]
struct CachedCommandTranscript {
    signature: String,
    file: String,
    start: usize,
    end: usize,
    digests: Vec<[u8; 32]>,
    partial_start: usize,
    records: Vec<CommandTranscriptRecord>,
    identity: String,
    branch: String,
    leaf: Option<String>,
    answer: Option<CommandTranscript>,
    branches: IndexMap<String, BranchLeaf>,
}

/// Stateful LRU cache for incremental windowed command-transcript reads.
#[derive(Debug, Default)]
pub struct CommandTranscriptCache {
    entries: IndexMap<PathBuf, CachedCommandTranscript>,
}

impl CommandTranscriptCache {
    /// Creates an empty command transcript cache.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Clears cached entry for `path`, or all entries when `path` is `None`.
    pub fn forget(&mut self, path: Option<&Path>) {
        match path {
            Some(p) => {
                self.entries.shift_remove(p);
            }
            None => {
                self.entries.clear();
            }
        }
    }

    /// Reads the command transcript for a supported file-based [`StreamSource`].
    ///
    /// Supports `claude-transcript`, `codex-transcript`, `pi-transcript`, and `omp-transcript`
    /// (other sources return `None`). When `authorized_identity` (`"dev:ino"`) is provided
    /// (or always for `omp-transcript`), the file must match that exact identity or `None`
    /// is returned.
    ///
    /// Mirrors `readCommandTranscript` in `ovis/server/conversation.ts:2685-2776`.
    pub fn read(
        &mut self,
        source: StreamSource,
        path: &Path,
        authorized_identity: Option<&str>,
    ) -> Option<CommandTranscript> {
        if !matches!(
            source,
            StreamSource::ClaudeTranscript
                | StreamSource::CodexTranscript
                | StreamSource::PiTranscript
                | StreamSource::OmpTranscript
        ) {
            return None;
        }

        let stat = RevisionStat::from_path(path).ok()?;
        let exact_id = format!("{}:{}", stat.dev, stat.ino);
        if (authorized_identity.is_some() || source == StreamSource::OmpTranscript)
            && authorized_identity != Some(exact_id.as_str())
        {
            return None;
        }

        let size_usize = usize::try_from(stat.size).ok()?;
        let mtime_ms = stat.mtime_ns / 1_000_000;
        let source_str = source.as_str();
        let file = format!("{source_str}:{}:{}", stat.dev, stat.ino);
        let signature = format!(
            "{source_str}\0{}:{}:{}:{mtime_ms}",
            stat.dev, stat.ino, stat.size
        );

        if let Some(cached) = self.entries.get(path)
            && cached.signature == signature
        {
            return cached.answer.clone();
        }

        let start = window_start(size_usize);
        let len = size_usize.saturating_sub(start);
        let mut bytes = vec![0u8; len];

        let identity_bound = FileIdentity {
            dev: FileIdValue::Unsigned(stat.dev),
            ino: FileIdValue::Unsigned(stat.ino),
        };
        let read_result: std::result::Result<usize, OpenBoundError> =
            read_bound(&[(path.to_path_buf(), identity_bound)], || {
                let mut f = open_bound(path)?;
                if start > 0 {
                    f.seek(SeekFrom::Start(start as u64))
                        .map_err(OpenBoundError::Io)?;
                }
                let mut total = 0usize;
                while total < bytes.len() {
                    match f.read(&mut bytes[total..]) {
                        Ok(0) => break,
                        Ok(n) => total += n,
                        Err(e) => return Err(OpenBoundError::Io(e)),
                    }
                }
                Ok(total)
            });

        let read_len = match read_result {
            Ok(n) => n,
            Err(_) => return None,
        };
        if read_len != bytes.len() {
            return None;
        }

        let mut from = start;
        if start > 0 {
            if let Some(nl) = bytes.iter().position(|&b| b == 0x0a) {
                from += nl + 1;
            } else {
                from += bytes.len();
            }
        }

        let digests = chunk_digests(&bytes);
        let cached = self.entries.get(path).cloned();
        let append = cached.as_ref().is_some_and(|c| {
            c.file == file
                && size_usize > c.end
                && start < c.end
                && c.partial_start >= from
                && same_overlap(c.start, c.end, &c.digests, start, &bytes, &digests)
        });

        let read_from = if append {
            cached.as_ref().map_or(from, |c| c.partial_start)
        } else {
            from
        };
        let last_nl = bytes.iter().rposition(|&b| b == 0x0a);
        let partial_start = match last_nl {
            Some(pos) => from.max(start + pos + 1),
            None => from,
        };

        let mut records: Vec<CommandTranscriptRecord> = if append {
            cached
                .as_ref()
                .map(|c| {
                    c.records
                        .iter()
                        .filter(|r| r.offset >= from)
                        .cloned()
                        .collect()
                })
                .unwrap_or_default()
        } else {
            Vec::new()
        };

        if partial_start > read_from {
            let complete_slice = &bytes[read_from - start..partial_start - start];
            let complete_text = String::from_utf8_lossy(complete_slice);
            records.extend(command_transcript_records(&complete_text, read_from));
        }

        let mut current = records.clone();
        if partial_start <= start + bytes.len() {
            let tail_slice = &bytes[partial_start - start..];
            let tail_text = String::from_utf8_lossy(tail_slice);
            current.extend(command_transcript_records(&tail_text, partial_start));
        }

        let identity = if append {
            cached
                .as_ref()
                .map(|c| c.identity.clone())
                .unwrap_or_else(|| {
                    format!(
                        "{source_str}\0{}\0{file}:{}:{mtime_ms}",
                        path.display(),
                        stat.size
                    )
                })
        } else {
            format!(
                "{source_str}\0{}\0{file}:{}:{mtime_ms}",
                path.display(),
                stat.size
            )
        };

        let mut branch = String::new();
        let mut leaf: Option<String> = None;
        let mut branches: IndexMap<String, BranchLeaf> = IndexMap::new();

        if source == StreamSource::PiTranscript {
            let nodes: Vec<CommandTranscriptRecord> = current
                .iter()
                .filter(|r| r.entry.get("id").and_then(Value::as_str).is_some())
                .cloned()
                .collect();
            let mut by_id: HashMap<String, usize> = HashMap::with_capacity(nodes.len());
            for (idx, rec) in nodes.iter().enumerate() {
                if let Some(id) = rec.entry.get("id").and_then(Value::as_str) {
                    by_id.insert(id.to_string(), idx);
                }
            }

            let mut active: Vec<CommandTranscriptRecord> = Vec::new();
            let mut forks: Vec<CommandTranscriptRecord> = Vec::new();
            let mut rooted = false;

            if by_id.len() == nodes.len()
                && let Some(last_node) = nodes.last()
                && let Some(last_id) = last_node.entry.get("id").and_then(Value::as_str)
            {
                let mut cursor = by_id.get(last_id).copied();
                while let Some(idx) = cursor {
                    let rec = &nodes[idx];
                    active.push(rec.clone());
                    let parent_val = rec.entry.get("parentId");
                    if matches!(parent_val, Some(Value::Null)) {
                        forks.push(rec.clone());
                        rooted = true;
                        break;
                    }
                    let parent_id = parent_val.and_then(Value::as_str);
                    let prev_id = idx
                        .checked_sub(1)
                        .and_then(|p| nodes[p].entry.get("id").and_then(Value::as_str));
                    if prev_id != parent_id {
                        forks.push(rec.clone());
                    }
                    let parent_idx = parent_id.and_then(|pid| by_id.get(pid).copied());
                    if parent_idx.is_none() && parent_id.is_some() && start > 0 {
                        rooted = true;
                        break;
                    }
                    let Some(p_idx) = parent_idx else {
                        break;
                    };
                    if nodes[p_idx].offset >= rec.offset {
                        break;
                    }
                    cursor = Some(p_idx);
                }
            }

            if rooted {
                active.reverse();
                current = active;
            } else {
                current = Vec::new();
            }

            leaf = if rooted {
                current
                    .last()
                    .and_then(|r| r.entry.get("id").and_then(Value::as_str))
                    .map(String::from)
            } else {
                None
            };

            if append && let Some(c) = cached.as_ref() {
                branches = c.branches.clone();
            }

            let resumed = if rooted {
                resumed_branch(&branches, &nodes, &current)
            } else {
                None
            };

            let continued = resumed.is_none()
                && append
                && rooted
                && cached.as_ref().is_some_and(|c| {
                    c.branch != "unresolved"
                        && c.leaf
                            .as_deref()
                            .is_some_and(|l| runs_on_from_cut(l, &current, &forks, nodes.first()))
                });

            branch = if !rooted {
                "unresolved".to_string()
            } else if let Some(name) = resumed {
                name
            } else if continued {
                cached
                    .as_ref()
                    .map(|c| c.branch.clone())
                    .unwrap_or_else(|| "unresolved".to_string())
            } else {
                let fork_key = forks
                    .iter()
                    .filter_map(|r| r.entry.get("id").and_then(Value::as_str))
                    .collect::<Vec<_>>()
                    .join("\0");
                let digest = Sha256::digest(fork_key.as_bytes());
                let mut hex = String::with_capacity(64);
                for byte in digest {
                    use std::fmt::Write;
                    let _ = write!(&mut hex, "{byte:02x}");
                }
                hex
            };

            if branch != "unresolved"
                && let (Some(leaf_id), Some(last_rec)) = (leaf.as_ref(), current.last())
            {
                branches.shift_remove(&branch);
                branches.insert(
                    branch.clone(),
                    BranchLeaf {
                        id: leaf_id.clone(),
                        offset: last_rec.offset,
                    },
                );
                while branches.len() > REMEMBERED_BRANCHES {
                    branches.shift_remove_index(0);
                }
            }
        }

        let cleared = current.iter().enumerate().fold(0usize, |last, (idx, rec)| {
            let val = Value::Object(rec.entry.clone());
            if is_context_clear(&val, source_str) {
                idx
            } else {
                last
            }
        });

        let answer = if branch == "unresolved" {
            None
        } else {
            let slice = if cleared > 0 {
                current[cleared..].to_vec()
            } else {
                current
            };
            Some(CommandTranscript {
                identity: format!("{identity}\0{branch}"),
                records: slice,
            })
        };

        let entry = CachedCommandTranscript {
            signature,
            file,
            start,
            end: size_usize,
            digests,
            partial_start,
            records,
            identity,
            branch,
            leaf,
            answer: answer.clone(),
            branches,
        };
        remember_lru(
            &mut self.entries,
            path.to_path_buf(),
            entry,
            COMMAND_TRANSCRIPT_CACHE_MAX,
        );

        answer
    }
}

fn resumed_branch(
    branches: &IndexMap<String, BranchLeaf>,
    nodes: &[CommandTranscriptRecord],
    path: &[CommandTranscriptRecord],
) -> Option<String> {
    let mut on_path: HashMap<&str, &CommandTranscriptRecord> = HashMap::with_capacity(path.len());
    for rec in path {
        if let Some(id) = rec.entry.get("id").and_then(Value::as_str) {
            on_path.insert(id, rec);
        }
    }

    for (name, leaf) in branches {
        let Some(at) = on_path.get(leaf.id.as_str()) else {
            continue;
        };
        if at.offset != leaf.offset {
            continue;
        }
        let mut under: HashSet<String> = HashSet::new();
        under.insert(leaf.id.clone());
        let alone = nodes.iter().all(|rec| {
            if rec.offset <= at.offset {
                return true;
            }
            let Some(id) = rec.entry.get("id").and_then(Value::as_str) else {
                return true;
            };
            if let Some(parent_id) = rec.entry.get("parentId").and_then(Value::as_str)
                && under.contains(parent_id)
            {
                under.insert(id.to_string());
                return on_path.contains_key(id);
            }
            let rec_type = rec.entry.get("type").and_then(Value::as_str).unwrap_or("");
            on_path.contains_key(id) || !PI_EVIDENCE_TYPES.contains(&rec_type)
        });
        if alone {
            return Some(name.clone());
        }
    }
    None
}

fn runs_on_from_cut(
    leaf: &str,
    path: &[CommandTranscriptRecord],
    forks: &[CommandTranscriptRecord],
    first: Option<&CommandTranscriptRecord>,
) -> bool {
    let Some(head) = path.first() else {
        return false;
    };
    let Some(first_node) = first else {
        return false;
    };
    if head.offset != first_node.offset || head.entry != first_node.entry {
        return false;
    }
    if head.entry.get("parentId").and_then(Value::as_str) != Some(leaf) {
        return false;
    }
    forks
        .iter()
        .all(|fork| fork.offset == head.offset && fork.entry == head.entry)
}
