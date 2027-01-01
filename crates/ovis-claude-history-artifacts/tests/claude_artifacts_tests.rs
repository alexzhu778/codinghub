use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use ovis_claude_history_artifacts::claude_artifacts::{
    ClaudeArtifact, ClaudeArtifactsStore, MAX_ARTIFACTS, MAX_FILES,
};
use serde_json::{Value, json};

struct TempDir {
    path: PathBuf,
}

impl TempDir {
    fn new(prefix: &str) -> Self {
        static COUNTER: AtomicU64 = AtomicU64::new(1);
        let id = COUNTER.fetch_add(1, Ordering::Relaxed);
        let path = std::env::temp_dir().join(format!("{prefix}{}-{id}", std::process::id()));
        let _ = fs::remove_dir_all(&path);
        fs::create_dir_all(&path).unwrap();
        Self { path }
    }

    fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.path);
    }
}

fn line(v: Value) -> String {
    format!("{v}\n")
}

fn tool_use(id: &str, input: Value) -> String {
    line(json!({
        "type": "assistant",
        "message": {
            "content": [{
                "type": "tool_use",
                "id": id,
                "name": "Artifact",
                "input": input
            }]
        }
    }))
}

fn tool_result(
    id: &str,
    content: Value,
    tool_use_result: Option<Value>,
    timestamp: Option<&str>,
    is_error: bool,
) -> String {
    let mut block = json!({
        "type": "tool_result",
        "tool_use_id": id,
        "content": content
    });
    if is_error {
        block["is_error"] = json!(true);
    }
    let mut entry = json!({
        "type": "user",
        "message": { "content": [block] }
    });
    if let Some(res) = tool_use_result {
        entry["toolUseResult"] = res;
    }
    if let Some(ts) = timestamp {
        entry["timestamp"] = json!(ts);
    }
    line(entry)
}

fn append_str(path: &Path, s: &str) {
    let mut f = OpenOptions::new().append(true).open(path).unwrap();
    f.write_all(s.as_bytes()).unwrap();
}

#[test]
fn publishes_artifact_from_tool_use_result_and_orders_newest_first() {
    let dir = TempDir::new("claude-artifacts-");
    let p = dir.path().join("session.jsonl");
    let mut content = String::new();
    content.push_str(&tool_use("c1", json!({ "file_path": "/tmp/first.html" })));
    content.push_str(&tool_result(
        "c1",
        json!("ok"),
        Some(json!({ "url": "https://claude.ai/artifact/abc_123", "title": "  First Page  " })),
        Some("2026-10-01T12:00:00Z"),
        false,
    ));
    content.push_str(&tool_use(
        "c2",
        json!({ "action": "publish", "file_path": "/tmp/second.html" }),
    ));
    content.push_str(&tool_result(
        "c2",
        json!("ok"),
        Some(json!({ "url": "https://claude.ai/code/artifact/def-456", "title": "Second" })),
        Some("2026-10-01T12:05:00.5Z"),
        false,
    ));
    fs::write(&p, content).unwrap();

    let mut store = ClaudeArtifactsStore::new();
    let list = store.claude_artifacts(&p);
    assert_eq!(
        list,
        vec![
            ClaudeArtifact {
                url: "https://claude.ai/code/artifact/def-456".to_owned(),
                title: Some("Second".to_owned()),
                at: Some("2026-10-01T12:05:00.500Z".to_owned()),
            },
            ClaudeArtifact {
                url: "https://claude.ai/artifact/abc_123".to_owned(),
                title: Some("First Page".to_owned()),
                at: Some("2026-10-01T12:00:00.000Z".to_owned()),
            },
        ]
    );
}

#[test]
fn falls_back_to_content_text_url_and_file_basename_title() {
    let dir = TempDir::new("claude-artifacts-");
    let p = dir.path().join("session.jsonl");
    let mut content = String::new();
    content.push_str(&tool_use("c1", json!({ "file_path": "/a/b/report.html/" })));
    content.push_str(&tool_result(
        "c1",
        json!("Published at https://claude.ai/artifact/from-string!"),
        None,
        None,
        false,
    ));
    content.push_str(&tool_use("c2", json!({ "file_path": "chart.tsx" })));
    content.push_str(&tool_result(
        "c2",
        json!([{ "type": "text", "text": "See https://claude.ai/code/artifact/from-array here" }]),
        None,
        Some("not-a-timestamp"),
        false,
    ));
    fs::write(&p, content).unwrap();

    let mut store = ClaudeArtifactsStore::new();
    let list = store.claude_artifacts(&p);
    assert_eq!(
        list,
        vec![
            ClaudeArtifact {
                url: "https://claude.ai/code/artifact/from-array".to_owned(),
                title: Some("chart.tsx".to_owned()),
                at: None,
            },
            ClaudeArtifact {
                url: "https://claude.ai/artifact/from-string".to_owned(),
                title: Some("report.html".to_owned()),
                at: None,
            },
        ]
    );
}

#[test]
fn republish_preserves_prior_title_when_new_title_missing_and_moves_to_front() {
    let dir = TempDir::new("claude-artifacts-");
    let p = dir.path().join("session.jsonl");
    let mut content = String::new();
    content.push_str(&tool_use("c1", json!({ "file_path": "a.html" })));
    content.push_str(&tool_result(
        "c1",
        json!("ok"),
        Some(json!({ "url": "https://claude.ai/artifact/page1", "title": "Original Title" })),
        Some("2026-10-01T10:00:00Z"),
        false,
    ));
    content.push_str(&tool_use("c2", json!({ "file_path": "b.html" })));
    content.push_str(&tool_result(
        "c2",
        json!("ok"),
        Some(json!({ "url": "https://claude.ai/artifact/page2", "title": "Page Two" })),
        Some("2026-10-01T10:01:00Z"),
        false,
    ));
    // Republish page1 without a title in toolUseResult -> keeps "Original Title", moves ahead of page2
    content.push_str(&tool_use("c3", json!({ "file_path": "fallback.html" })));
    content.push_str(&tool_result(
        "c3",
        json!("https://claude.ai/artifact/page1"),
        None,
        Some("2026-10-01T10:05:00Z"),
        false,
    ));
    fs::write(&p, content).unwrap();

    let mut store = ClaudeArtifactsStore::new();
    let list = store.claude_artifacts(&p);
    assert_eq!(list.len(), 2);
    assert_eq!(list[0].url, "https://claude.ai/artifact/page1");
    assert_eq!(list[0].title.as_deref(), Some("Original Title"));
    assert_eq!(list[0].at.as_deref(), Some("2026-10-01T10:05:00.000Z"));
    assert_eq!(list[1].url, "https://claude.ai/artifact/page2");
}

#[test]
fn ignores_non_publish_actions_assets_errors_and_non_claude_urls() {
    let dir = TempDir::new("claude-artifacts-");
    let p = dir.path().join("session.jsonl");
    let mut content = String::new();
    // Non-publish actions
    for (i, action) in ["read", "list", "open", "quickstart"].iter().enumerate() {
        let id = format!("act{i}");
        content.push_str(&tool_use(&id, json!({ "action": action })));
        content.push_str(&tool_result(
            &id,
            json!("ok"),
            Some(json!({ "url": format!("https://claude.ai/artifact/skip-{i}") })),
            None,
            false,
        ));
    }
    // Asset upload
    content.push_str(&tool_use(
        "asset1",
        json!({ "action": "publish", "asset": true }),
    ));
    content.push_str(&tool_result(
        "asset1",
        json!("ok"),
        Some(json!({ "url": "https://claude.ai/artifact/skip-asset" })),
        None,
        false,
    ));
    // Error result
    content.push_str(&tool_use("err1", json!({ "action": "publish" })));
    content.push_str(&tool_result(
        "err1",
        json!("https://claude.ai/artifact/skip-err"),
        Some(json!({ "url": "https://claude.ai/artifact/skip-err" })),
        None,
        true,
    ));
    // Foreign URL
    content.push_str(&tool_use("ext1", json!({ "action": "publish" })));
    content.push_str(&tool_result(
        "ext1",
        json!("https://evil.example/artifact/bad"),
        Some(json!({ "url": "https://evil.example/artifact/bad" })),
        None,
        false,
    ));
    // Unmatched tool_result
    content.push_str(&tool_result(
        "unmatched",
        json!("https://claude.ai/artifact/orphan"),
        None,
        None,
        false,
    ));
    fs::write(&p, content).unwrap();

    let mut store = ClaudeArtifactsStore::new();
    assert!(store.claude_artifacts(&p).is_empty());
}

#[test]
fn reads_appends_incrementally_and_resets_on_truncation_or_forget() {
    let dir = TempDir::new("claude-artifacts-");
    let p = dir.path().join("session.jsonl");
    fs::write(&p, tool_use("c1", json!({ "file_path": "one.html" }))).unwrap();

    let mut store = ClaudeArtifactsStore::new();
    assert!(store.claude_artifacts(&p).is_empty());

    // Append matching tool_result later -> picks up pending call across reads
    append_str(
        &p,
        &tool_result(
            "c1",
            json!("https://claude.ai/artifact/inc1"),
            None,
            Some("2026-10-01T11:00:00Z"),
            false,
        ),
    );
    let list = store.claude_artifacts(&p);
    assert_eq!(list.len(), 1);
    assert_eq!(list[0].url, "https://claude.ai/artifact/inc1");

    // Truncate file -> resets cache
    fs::write(&p, "").unwrap();
    assert!(store.claude_artifacts(&p).is_empty());

    // Forget clears cache
    store.forget_artifacts();
    assert_eq!(store.cached_files(), 0);
}

#[test]
fn enforces_max_artifacts_lru_cap_and_title_length_cap() {
    let dir = TempDir::new("claude-artifacts-");
    let p = dir.path().join("session.jsonl");
    let mut content = String::new();
    let long_title = "a".repeat(350);
    for i in 0..(MAX_ARTIFACTS + 5) {
        let id = format!("c{i}");
        content.push_str(&tool_use(&id, json!({ "file_path": "x.html" })));
        let title = if i == MAX_ARTIFACTS + 4 {
            long_title.as_str()
        } else {
            "ok"
        };
        content.push_str(&tool_result(
            &id,
            json!("ok"),
            Some(json!({ "url": format!("https://claude.ai/artifact/p{i}"), "title": title })),
            None,
            false,
        ));
    }
    fs::write(&p, content).unwrap();

    let mut store = ClaudeArtifactsStore::new();
    let list = store.claude_artifacts(&p);
    assert_eq!(list.len(), MAX_ARTIFACTS);
    assert_eq!(
        list[0].url,
        format!("https://claude.ai/artifact/p{}", MAX_ARTIFACTS + 4)
    );
    assert_eq!(list[0].title.as_deref().map(str::len), Some(300));
    assert_eq!(list[MAX_ARTIFACTS - 1].url, "https://claude.ai/artifact/p5");
}

#[test]
fn clears_pending_calls_when_exceeding_max_artifacts_and_caps_cached_files() {
    let dir = TempDir::new("claude-artifacts-");
    let p = dir.path().join("overflow_calls.jsonl");
    let mut content = String::new();
    for i in 0..=(MAX_ARTIFACTS + 1) {
        content.push_str(&tool_use(&format!("pending{i}"), json!({})));
    }
    // Result for pending0 arrives after calls were cleared -> ignored
    content.push_str(&tool_result(
        "pending0",
        json!("https://claude.ai/artifact/dropped"),
        None,
        None,
        false,
    ));
    fs::write(&p, content).unwrap();

    let mut store = ClaudeArtifactsStore::new();
    assert!(store.claude_artifacts(&p).is_empty());

    // Opening more than MAX_FILES transcripts caps cached_files at MAX_FILES
    for i in 0..(MAX_FILES + 4) {
        let fp = dir.path().join(format!("s{i}.jsonl"));
        fs::write(&fp, "").unwrap();
        let _ = store.claude_artifacts(&fp);
    }
    assert_eq!(store.cached_files(), MAX_FILES);
}

#[test]
fn handles_missing_file_malformed_json_and_js_whitespace_in_titles() {
    let dir = TempDir::new("claude-artifacts-");
    let missing = dir.path().join("nope.jsonl");
    let mut store = ClaudeArtifactsStore::new();
    assert!(store.claude_artifacts(&missing).is_empty());

    let p = dir.path().join("weird.jsonl");
    let mut content = String::new();
    content.push_str("not valid json \"name\":\"Artifact\"\n");
    content.push_str(&line(
        json!({ "type": "assistant", "message": "not-an-object" }),
    ));
    // U+0085 NEL is NOT JS whitespace, so title "\u{0085}" is kept
    content.push_str(&tool_use("c1", json!({ "file_path": "   " })));
    content.push_str(&tool_result(
        "c1",
        json!("ok"),
        Some(json!({ "url": "https://claude.ai/artifact/nel", "title": "\u{0085}" })),
        Some("2026-10-01T12:00:00+02:00"),
        false,
    ));
    fs::write(&p, content).unwrap();

    let list = store.claude_artifacts(&p);
    assert_eq!(
        list,
        vec![ClaudeArtifact {
            url: "https://claude.ai/artifact/nel".to_owned(),
            title: Some("\u{0085}".to_owned()),
            at: Some("2026-10-01T10:00:00.000Z".to_owned()),
        }]
    );
}
