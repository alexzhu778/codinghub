//! Edge-case integration tests for `codex_delivery` (>= 6 cases).

use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use ovis_pi_codex_readers::Error;
use ovis_pi_codex_readers::codex_delivery::{
    CodexDeliveries, MAX_CODEX_DELIVERY_ATTEMPTS, capture_codex_delivery,
    normalize_codex_delivery_text,
};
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

fn session_meta(id: &str) -> String {
    format!(
        "{}\n",
        json!({ "type": "session_meta", "payload": { "id": id } })
    )
}

fn user_event(session: &str, item_id: &str, client_id: &str, text: &str, ts: &str) -> String {
    format!(
        "{}\n",
        json!({
            "type": "event_msg",
            "timestamp": ts,
            "payload": {
                "type": "item_completed",
                "thread_id": session,
                "item": {
                    "type": "UserMessage",
                    "id": item_id,
                    "client_id": client_id,
                    "content": [{ "type": "text", "text": text }]
                }
            }
        })
    )
}

fn append_str(path: &Path, data: &str) {
    let mut f = OpenOptions::new().append(true).open(path).unwrap();
    f.write_all(data.as_bytes()).unwrap();
}

#[test]
fn capture_codex_delivery_validates_file_trailing_newline_and_session_meta() {
    let dir = TempDir::new("codex-del-cap");

    assert!(matches!(
        capture_codex_delivery(Path::new("")).unwrap_err(),
        Error::InvalidArgument(_)
    ));

    let empty = dir.join("empty.jsonl");
    fs::write(&empty, "").unwrap();
    assert!(capture_codex_delivery(&empty).unwrap().is_none());

    let partial = dir.join("partial.jsonl");
    fs::write(&partial, r#"{"type":"session_meta","payload":{"id":"s1"}}"#).unwrap();
    assert!(capture_codex_delivery(&partial).unwrap().is_none());

    let wrong_type = dir.join("wrong.jsonl");
    fs::write(
        &wrong_type,
        "{\"type\":\"other\",\"payload\":{\"id\":\"s1\"}}\n",
    )
    .unwrap();
    assert!(capture_codex_delivery(&wrong_type).unwrap().is_none());

    let valid = dir.join("valid.jsonl");
    let meta = session_meta("thread-1");
    fs::write(&valid, &meta).unwrap();
    let anchor = capture_codex_delivery(&valid).unwrap().unwrap();
    assert_eq!(anchor.session, "thread-1");
    assert_eq!(anchor.size, meta.len() as u64);
    assert_eq!(anchor.tail.len(), 64);
}

#[test]
fn reconcile_matches_client_id_with_crlf_and_trailing_whitespace_normalization() {
    let dir = TempDir::new("codex-del-match");
    let path = dir.join("rollout.jsonl");
    fs::write(&path, session_meta("t1")).unwrap();
    let anchor = capture_codex_delivery(&path).unwrap().unwrap();

    assert_eq!(
        normalize_codex_delivery_text("a\r\nb\rc   \n\u{00A0}"),
        "a\nb\nc"
    );

    let mut deliveries = CodexDeliveries::<String>::new();
    assert!(deliveries.add(
        "p1",
        "line 1\r\nline 2  ",
        Some(anchor),
        1_792_800_000_000,
        "receipt-1".to_string(),
        "cid-1",
    ));
    assert_eq!(deliveries.values("p1"), vec![&"receipt-1".to_string()]);

    append_str(
        &path,
        &user_event(
            "t1",
            "item-1",
            "cid-1",
            "line 1\nline 2\t",
            "2026-10-24T00:00:01.000Z",
        ),
    );

    let confirmed = deliveries
        .reconcile::<fn() -> ovis_pi_codex_readers::Result<bool>>("p1", &path, None)
        .unwrap();
    assert_eq!(confirmed, vec!["receipt-1"]);
    assert!(deliveries.values("p1").is_empty());
}

#[test]
fn reconcile_rejects_earlier_timestamp_duplicate_client_id_and_wrong_text() {
    let dir = TempDir::new("codex-del-reject");
    let path = dir.join("rollout.jsonl");
    fs::write(&path, session_meta("t1")).unwrap();
    let anchor = capture_codex_delivery(&path).unwrap().unwrap();

    let mut deliveries = CodexDeliveries::<&str>::new();
    deliveries.add(
        "p1",
        "hello",
        Some(anchor.clone()),
        1_792_800_005_000,
        "early",
        "c-early",
    );
    deliveries.add(
        "p1",
        "hello",
        Some(anchor.clone()),
        1_792_800_000_000,
        "dup",
        "c-dup",
    );
    deliveries.add(
        "p1",
        "hello",
        Some(anchor),
        1_792_800_000_000,
        "mismatch",
        "c-mis",
    );

    append_str(
        &path,
        &format!(
            "{}{}{}{}",
            user_event("t1", "i1", "c-early", "hello", "2026-10-24T00:00:01.000Z"),
            user_event("t1", "i2", "c-dup", "hello", "2026-10-24T00:00:01.000Z"),
            user_event("t1", "i3", "c-dup", "hello", "2026-10-24T00:00:02.000Z"),
            user_event("t1", "i4", "c-mis", "different", "2026-10-24T00:00:01.000Z"),
        ),
    );

    let confirmed = deliveries
        .reconcile::<fn() -> ovis_pi_codex_readers::Result<bool>>("p1", &path, None)
        .unwrap();
    assert!(confirmed.is_empty());
    assert_eq!(deliveries.values("p1").len(), 3);
}

#[test]
fn verify_process_returning_false_keeps_pending_attempts() {
    let dir = TempDir::new("codex-del-verify");
    let path = dir.join("rollout.jsonl");
    fs::write(&path, session_meta("t1")).unwrap();
    let anchor = capture_codex_delivery(&path).unwrap().unwrap();

    let mut deliveries = CodexDeliveries::<&str>::new();
    deliveries.add("p1", "ping", Some(anchor), 1_792_800_000_000, "r1", "cid-1");
    append_str(
        &path,
        &user_event("t1", "i1", "cid-1", "ping", "2026-10-24T00:00:01.000Z"),
    );

    let blocked = deliveries
        .reconcile("p1", &path, Some(|| Ok(false)))
        .unwrap();
    assert!(blocked.is_empty());
    assert_eq!(deliveries.values("p1"), vec![&"r1"]);

    let confirmed = deliveries
        .reconcile("p1", &path, Some(|| Ok(true)))
        .unwrap();
    assert_eq!(confirmed, vec!["r1"]);
    assert!(deliveries.values("p1").is_empty());
}

#[test]
fn file_replacement_invalidates_pane_attempts() {
    let dir = TempDir::new("codex-del-replace");
    let path = dir.join("rollout.jsonl");
    let replacement = dir.join("replacement.jsonl");
    let meta = session_meta("t1");
    fs::write(&path, &meta).unwrap();
    let anchor = capture_codex_delivery(&path).unwrap().unwrap();

    let mut deliveries = CodexDeliveries::<&str>::new();
    deliveries.add("p1", "ping", Some(anchor), 1_792_800_000_000, "r1", "cid-1");

    fs::write(
        &replacement,
        format!(
            "{meta}{}",
            user_event("t1", "i1", "cid-1", "ping", "2026-10-24T00:00:01.000Z")
        ),
    )
    .unwrap();
    fs::rename(&replacement, &path).unwrap();

    let confirmed = deliveries
        .reconcile::<fn() -> ovis_pi_codex_readers::Result<bool>>("p1", &path, None)
        .unwrap();
    assert!(confirmed.is_empty());
    assert!(deliveries.values("p1").is_empty());
}

#[test]
fn malformed_appended_json_returns_empty_without_invalidating_and_respects_max_attempts() {
    let dir = TempDir::new("codex-del-cap-limit");
    let path = dir.join("rollout.jsonl");
    fs::write(&path, session_meta("t1")).unwrap();
    let anchor = capture_codex_delivery(&path).unwrap().unwrap();

    let mut deliveries = CodexDeliveries::<usize>::new();
    assert!(!deliveries.add("p1", "x", None, 0, 0, "c"));
    assert!(!deliveries.add("p1", "x", Some(anchor.clone()), 0, 0, ""));

    for i in 0..MAX_CODEX_DELIVERY_ATTEMPTS {
        assert!(deliveries.add("p1", "x", Some(anchor.clone()), 0, i, format!("c-{i}")));
    }
    assert!(!deliveries.add("p1", "x", Some(anchor), 0, 999, "c-overflow"));

    append_str(&path, "not valid json\n");
    let confirmed = deliveries
        .reconcile::<fn() -> ovis_pi_codex_readers::Result<bool>>("p1", &path, None)
        .unwrap();
    assert!(confirmed.is_empty());
    assert_eq!(deliveries.values("p1").len(), MAX_CODEX_DELIVERY_ATTEMPTS);
}
