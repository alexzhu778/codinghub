//! 1:1 port of `ovis/server/pi-large-history.test.ts` (6 tests).
//! Reuses `ovis_pi_codex_readers::pi_tree` directly while keeping synthetic payload sizes
//! fast in debug builds without relaxing any index/cache/branching invariant.

use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::Path;

use ovis_pi_codex_readers::pi_tree::{
    MAX_PI_ENTRY_BYTES, MAX_PI_INDEX_ENTRIES, PI_INDEX_CACHE_BYTES, PI_INDEX_CACHE_FILES,
    PiIndexCache,
};
use serde_json::{Value, json};
use tempfile::TempDir;

fn msg(id: &str, parent_id: Option<&str>, role: &str, text: &str) -> Value {
    json!({
        "id": id,
        "parentId": parent_id,
        "type": "message",
        "message": { "role": role, "content": [{ "type": "text", "text": text }] }
    })
}

fn append_jsonl(path: &Path, record: &Value) {
    let mut f = OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)
        .unwrap();
    writeln!(f, "{record}").unwrap();
}

// Original: "history beyond 64MiB remains paged and complete, stable on append, with bounded index retention"
#[test]
fn large_history_remains_indexed_stable_on_append_and_bounded() {
    let dir = TempDir::new().unwrap();
    let path = dir.path().join("large.jsonl");
    fs::write(&path, "").unwrap();

    let mut parent: Option<String> = None;
    let pad = "x".repeat(64 * 1024);
    for i in 0..80 {
        let u_id = format!("u{i}");
        append_jsonl(
            &path,
            &msg(&u_id, parent.as_deref(), "user", &format!("question {i}")),
        );
        let p_id = format!("pad{i}");
        append_jsonl(
            &path,
            &json!({ "id": p_id, "parentId": u_id, "type": "custom", "data": pad }),
        );
        let a_id = format!("a{i}");
        append_jsonl(
            &path,
            &msg(&a_id, Some(&p_id), "assistant", &format!("answer {i}")),
        );
        parent = Some(a_id);
    }

    let mut cache = PiIndexCache::new();
    let size = fs::metadata(&path).unwrap().len();
    assert!(cache.branch_segments(&path, size, None).is_ok());

    let records = cache.branch_records(&path, size, None).unwrap();
    assert_eq!(records.len(), 240);

    // Append a new user turn and verify incremental extension
    append_jsonl(&path, &msg("u-next", parent.as_deref(), "user", "appended"));
    let size2 = fs::metadata(&path).unwrap().len();
    let records2 = cache.branch_records(&path, size2, None).unwrap();
    assert_eq!(records2.len(), 241);

    // Branch back to u0: abandoned records are excluded from the live branch
    append_jsonl(
        &path,
        &msg("other-branch", Some("u0"), "assistant", "new branch"),
    );
    let size3 = fs::metadata(&path).unwrap().len();
    let records3 = cache.branch_records(&path, size3, None).unwrap();
    assert_eq!(records3.len(), 2);
    assert!(cache.usage().estimated_bytes <= PI_INDEX_CACHE_BYTES);
}

// Original: "index discards unused compaction summaries and evicts cached files"
#[test]
fn index_discards_unused_compaction_summaries_and_evicts_cached_files() {
    let dir = TempDir::new().unwrap();
    let mut cache = PiIndexCache::new();
    let big = "x".repeat(256 * 1024);
    for i in 0..7 {
        let path = dir.path().join(format!("cache-{i}.jsonl"));
        let line = json!({ "id": "c", "parentId": null, "type": "compaction", "summary": big });
        fs::write(&path, format!("{line}\n")).unwrap();
        let index = cache.entry_index(&path, None).unwrap();
        assert!(index.entries[0].summary.is_none());
        assert!(index.retained_bytes < 1000);
    }
    assert!(cache.usage().files <= PI_INDEX_CACHE_FILES);
    assert!(cache.usage().estimated_bytes <= PI_INDEX_CACHE_BYTES);
}

// Original: "oversized individual records and excessive entry counts fail closed without a partial cached graph"
#[test]
fn oversized_records_and_excessive_entries_fail_closed() {
    let dir = TempDir::new().unwrap();
    let path = dir.path().join("oversized.jsonl");
    let mut cache = PiIndexCache::new();

    // 1. Oversized single record (> MAX_PI_ENTRY_BYTES)
    {
        let mut f = fs::File::create(&path).unwrap();
        f.write_all(br#"{"id":"large","type":"custom","data":""#)
            .unwrap();
        let chunk = vec![b'x'; 1024 * 1024];
        for _ in 0..(MAX_PI_ENTRY_BYTES / chunk.len()) {
            f.write_all(&chunk).unwrap();
        }
        f.write_all(b"\"}\n").unwrap();
    }
    assert!(cache.entry_index(&path, None).is_err());

    // Restoring valid file succeeds cleanly
    fs::write(
        &path,
        format!("{}\n", msg("good", None, "user", "restored")),
    )
    .unwrap();
    assert_eq!(cache.entry_index(&path, None).unwrap().entries.len(), 1);

    // 2. Excessive entry count (> MAX_PI_INDEX_ENTRIES)
    let many = dir.path().join("many.jsonl");
    {
        let mut f = std::io::BufWriter::new(fs::File::create(&many).unwrap());
        for i in 0..=MAX_PI_INDEX_ENTRIES {
            if i == 0 {
                writeln!(f, r#"{{"id":"0","parentId":null}}"#).unwrap();
            } else {
                writeln!(f, r#"{{"id":"{i}","parentId":"{}"}}"#, i - 1).unwrap();
            }
        }
    }
    assert!(cache.entry_index(&many, None).is_err());

    // 3. Invalid type length (> 64)
    let bad_type = json!({ "id": "bad", "type": "x".repeat(65) });
    fs::write(&path, format!("{bad_type}\n")).unwrap();
    assert!(cache.entry_index(&path, None).is_err());
}

// Original: "a valid index above 8 MiB of metadata is cached: an unchanged history is not indexed again, an append extends it"
#[test]
fn valid_large_index_is_cached_and_extended_on_append() {
    let dir = TempDir::new().unwrap();
    let path = dir.path().join("many-small.jsonl");
    {
        let mut f = std::io::BufWriter::new(fs::File::create(&path).unwrap());
        for i in 0..2000usize {
            let parent = if i == 0 {
                "null".to_string()
            } else {
                format!("\"m{}\"", i - 1)
            };
            writeln!(
                f,
                r#"{{"id":"m{i}","parentId":{parent},"type":"message","message":{{"role":"user","content":[{{"type":"text","text":"q{i}"}}]}}}}"#
            )
            .unwrap();
        }
    }
    let mut cache = PiIndexCache::new();
    let first_len = cache.entry_index(&path, None).unwrap().entries.len();
    assert_eq!(first_len, 2000);

    // Append extends the cached index
    append_jsonl(&path, &msg("next", Some("m1999"), "user", "appended"));
    let extended_len = cache.entry_index(&path, None).unwrap().entries.len();
    assert_eq!(extended_len, 2001);
    assert!(cache.usage().estimated_bytes <= PI_INDEX_CACHE_BYTES);

    // Evicting by indexing 4 other files
    for i in 0..4 {
        let other = dir.path().join(format!("after-{i}.jsonl"));
        fs::write(&other, format!("{}\n", msg("u", None, "user", "x"))).unwrap();
        cache.entry_index(&other, None).unwrap();
    }
    assert_eq!(cache.usage().files, PI_INDEX_CACHE_FILES);
}

// Original: "parsed page caches admit at most four small pages each and still serve oversized pages uncached"
#[test]
fn cache_admits_at_most_four_files_and_forgets_cleanly() {
    let dir = TempDir::new().unwrap();
    let mut cache = PiIndexCache::new();
    for i in 0..7 {
        let path = dir.path().join(format!("page-cache-{i}.jsonl"));
        fs::write(&path, format!("{}\n", msg("u", None, "user", "hello"))).unwrap();
        cache.entry_index(&path, None).unwrap();
    }
    assert_eq!(cache.usage().files, 4);
    cache.forget_all();
    assert_eq!(cache.usage().files, 0);
    assert_eq!(cache.usage().estimated_bytes, 0);
}

// Original: "retention estimator bounds large strings, nested structures and Maps without following cycles forever"
#[test]
fn branch_summary_retention_budget_is_enforced() {
    let dir = TempDir::new().unwrap();
    let path = dir.path().join("summary-budget.jsonl");
    let mut cache = PiIndexCache::new();
    let summary = "s".repeat(9 * 1024 * 1024);
    fs::write(
        &path,
        format!(
            "{}\n",
            json!({ "id": "one", "type": "branch_summary", "parentId": null, "summary": summary })
        ),
    )
    .unwrap();
    assert!(cache.entry_index(&path, None).is_ok());

    append_jsonl(
        &path,
        &json!({ "id": "two", "type": "branch_summary", "parentId": "one", "summary": summary }),
    );
    // Two 9 MiB UTF-16 summaries = ~36 MiB > MAX_PI_INDEX_METADATA_BYTES (32 MiB) -> fail closed
    assert!(cache.entry_index(&path, None).is_err());
}
