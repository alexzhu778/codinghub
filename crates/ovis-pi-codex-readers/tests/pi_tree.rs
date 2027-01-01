//! Edge-case integration tests for `pi_tree` (>= 6 cases).

use std::collections::HashMap;
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};

use ovis_pi_codex_readers::Error;
use ovis_pi_codex_readers::pi_tree::{
    PI_INDEX_CACHE_FILES, PiAbandonedTurns, PiIndexCache, TranscriptSegment,
};
use ovis_pi_codex_readers::time_util::FileIdentity;
use serde_json::json;

static COUNTER: AtomicU64 = AtomicU64::new(0);

struct TempDir(PathBuf);
impl TempDir {
    fn new(prefix: &str) -> Self {
        let id = COUNTER.fetch_add(1, Ordering::Relaxed);
        let p = std::env::temp_dir().join(format!("ovis-{prefix}-{}-{id}", std::process::id()));
        fs::create_dir_all(&p).unwrap();
        Self(p)
    }
    fn join(&self, name: &str) -> PathBuf {
        self.0.join(name)
    }
}
impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn msg(id: &str, parent: Option<&str>, role: &str, text: &str) -> String {
    format!(
        "{}\n",
        json!({
            "type": "message",
            "id": id,
            "parentId": parent,
            "message": { "role": role, "content": text }
        })
    )
}

#[test]
fn linear_and_branched_segments_coalesce_contiguous_ranges_and_skip_abandoned_side_branch() {
    let dir = TempDir::new("pi-tree-branch");
    let path = dir.join("session.jsonl");
    let header = format!("{}\n", json!({ "type": "session", "id": "hdr" }));
    let l1 = msg("u1", None, "user", "hello");
    let l2 = msg("a1", Some("u1"), "assistant", "hi");
    let abandoned = msg("u2_old", Some("a1"), "user", "abandoned");
    let l3 = msg("u2_new", Some("a1"), "user", "new branch");
    let content = format!("{header}{l1}{l2}{abandoned}{l3}");
    fs::write(&path, &content).unwrap();

    let mut cache = PiIndexCache::new();
    let segs = cache
        .branch_segments(&path, content.len() as u64, None)
        .unwrap()
        .unwrap();
    // u1+a1 coalesced, then u2_new after abandoned gap
    assert_eq!(segs.len(), 2);
    assert_eq!(
        segs[0],
        TranscriptSegment {
            start: header.len() as u64,
            end: (header.len() + l1.len() + l2.len()) as u64,
        }
    );
    assert_eq!(
        segs[1],
        TranscriptSegment {
            start: (header.len() + l1.len() + l2.len() + abandoned.len()) as u64,
            end: content.len() as u64,
        }
    );

    let records = cache
        .branch_records(&path, content.len() as u64, None)
        .unwrap();
    assert_eq!(records, vec![l1, l2, l3]);
}

#[test]
fn incremental_append_reuses_index_and_in_place_rewrite_invalidates_tail_check() {
    let dir = TempDir::new("pi-tree-inc");
    let path = dir.join("inc.jsonl");
    let first = msg("u1", None, "user", "one");
    fs::write(&path, &first).unwrap();

    let mut cache = PiIndexCache::new();
    {
        let idx = cache.entry_index(&path, None).unwrap();
        assert_eq!(idx.entries.len(), 1);
        assert_eq!(idx.scanned, first.len() as u64);
    }

    // Append a second line
    let second = msg("a1", Some("u1"), "assistant", "two");
    let mut f = OpenOptions::new().append(true).open(&path).unwrap();
    f.write_all(second.as_bytes()).unwrap();
    drop(f);
    {
        let idx = cache.entry_index(&path, None).unwrap();
        assert_eq!(idx.entries.len(), 2);
        assert_eq!(idx.scanned, (first.len() + second.len()) as u64);
    }

    // Rewrite same-length bytes in place -> tail mismatch triggers full rebuild
    let rewritten = format!(
        "{}{}",
        msg("x1", None, "user", "one"),
        msg("y1", Some("x1"), "assistant", "two")
    );
    assert_eq!(rewritten.len(), first.len() + second.len());
    fs::write(&path, &rewritten).unwrap();
    let idx = cache.entry_index(&path, None).unwrap();
    assert_eq!(idx.entries[0].id, "x1");
    assert_eq!(idx.entries[1].id, "y1");
}

#[test]
fn bound_file_mismatch_returns_read_pending_error() {
    let dir = TempDir::new("pi-tree-bound");
    let path = dir.join("bound.jsonl");
    fs::write(&path, msg("u1", None, "user", "hi")).unwrap();

    let mut bound = HashMap::new();
    bound.insert(
        path.clone(),
        FileIdentity {
            dev: 0,
            ino: u64::MAX,
        },
    );

    let mut cache = PiIndexCache::new();
    let err = cache.entry_index(&path, Some(&bound)).unwrap_err();
    assert!(matches!(err, Error::ReadPending(_)));
}

#[test]
fn abandoned_turns_counts_subtrees_root_heads_and_picks_newest_non_blank_branch_summary() {
    let dir = TempDir::new("pi-tree-abandoned");
    let path = dir.join("abandoned.jsonl");
    let hdr = format!("{}\n", json!({ "type": "session", "id": "sess" }));
    let bs1 = format!(
        "{}\n",
        json!({ "type": "branch_summary", "id": "bs1", "parentId": "a1", "summary": "First summary" })
    );
    let bs2 = format!(
        "{}\n",
        json!({ "type": "branch_summary", "id": "bs2", "parentId": "bs1", "summary": "   \t  " })
    );
    let content = format!(
        "{hdr}{}{}{}{}{bs1}{bs2}{}{}",
        msg("u1", None, "user", "root"),
        msg("a1", Some("u1"), "assistant", "reply 1"),
        msg("u2_ab", Some("a1"), "user", "abandoned q"),
        msg("a2_ab", Some("u2_ab"), "assistant", "abandoned a"),
        msg("u2_live", Some("bs2"), "user", "live q"),
        msg("a2_live", Some("u2_live"), "assistant", "live a"),
    );
    fs::write(&path, &content).unwrap();

    let mut cache = PiIndexCache::new();
    let abandoned = cache
        .abandoned_turns(&path, content.len() as u64, None)
        .unwrap()
        .unwrap();
    assert_eq!(
        abandoned,
        PiAbandonedTurns {
            count: 2,
            branches: 1,
            summary: Some("First summary".to_string()),
        }
    );
}

#[test]
fn lru_cache_evicts_oldest_beyond_four_files_and_supports_forget() {
    let dir = TempDir::new("pi-tree-lru");
    let mut cache = PiIndexCache::new();
    let mut paths = Vec::new();
    for i in 0..=PI_INDEX_CACHE_FILES {
        let p = dir.join(&format!("s{i}.jsonl"));
        fs::write(&p, msg(&format!("u{i}"), None, "user", "hello")).unwrap();
        cache.entry_index(&p, None).unwrap();
        paths.push(p);
    }
    assert_eq!(cache.usage().files, PI_INDEX_CACHE_FILES);
    assert!(cache.usage().estimated_bytes > 0);

    cache.forget(&paths[1]);
    assert_eq!(cache.usage().files, PI_INDEX_CACHE_FILES - 1);
    cache.forget_all();
    assert_eq!(cache.usage().files, 0);
    assert_eq!(cache.usage().estimated_bytes, 0);
}

#[test]
fn rejects_oversized_identity_and_metadata_with_invalid_format_error() {
    let dir = TempDir::new("pi-tree-limits");
    let path_id = dir.join("long-id.jsonl");
    let long_id = "a".repeat(257);
    fs::write(&path_id, msg(&long_id, None, "user", "x")).unwrap();

    let mut cache = PiIndexCache::new();
    assert!(matches!(
        cache.entry_index(&path_id, None).unwrap_err(),
        Error::InvalidFormat(_)
    ));

    let path_role = dir.join("long-role.jsonl");
    let long_role = "r".repeat(65);
    fs::write(&path_role, msg("ok", None, &long_role, "x")).unwrap();
    assert!(matches!(
        cache.entry_index(&path_role, None).unwrap_err(),
        Error::InvalidFormat(_)
    ));
}

#[test]
fn empty_path_returns_invalid_argument_and_missing_file_returns_io_error() {
    let mut cache = PiIndexCache::new();
    assert!(matches!(
        cache
            .entry_index(PathBuf::new().as_path(), None)
            .unwrap_err(),
        Error::InvalidArgument(_)
    ));
    assert!(matches!(
        cache
            .entry_index(
                PathBuf::from("/nonexistent/ovis-pi-tree-missing.jsonl").as_path(),
                None
            )
            .unwrap_err(),
        Error::Io { .. }
    ));
}
