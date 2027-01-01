//! Port of `ovis/server/conversation.parser.property.test.ts` for the 9 supported engines.
//!
//! Note: Test #3 in the upstream TypeScript file (`copilot-transcript` output reference)
//! is intentionally excluded under the Engine Pruning Red Line (Copilot is not among the
//! 9 supported engines). Equivalent rewrite-invalidation coverage is provided for supported
//! engines below.

use std::fs::{self, File};
use std::io::Write;
use std::path::Path;
use std::time::{Duration, UNIX_EPOCH};

use ovis_conv_normalize::{
    ConversationMetadata, ConversationSource, METADATA_HEAD_BYTES, ParseTurnsOptions, RevisionStat,
    RevisionTracker, StreamSource, format_cursor, metadata_head_text, parse_conversation_metadata,
    parse_cursor, parse_turns, scan_history_boundary,
};
use serde_json::json;
use tempfile::tempdir;

/// Simple deterministic xorshift64 PRNG so property tests are 100% reproducible
/// without external dependencies.
struct Rng(u64);

impl Rng {
    fn new(seed: u64) -> Self {
        Self(seed.max(1))
    }

    fn next_u64(&mut self) -> u64 {
        let mut x = self.0;
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        self.0 = x;
        x
    }

    fn range_usize(&mut self, min: usize, max_inclusive: usize) -> usize {
        min + (self.next_u64() as usize % (max_inclusive - min + 1))
    }

    fn range_i64(&mut self, min: i64, max_inclusive: i64) -> i64 {
        let span = (max_inclusive - min) as u64 + 1;
        min + (self.next_u64() % span) as i64
    }
}

fn write_jsonl(path: &Path, rows: &[serde_json::Value]) {
    let mut f = File::create(path).expect("create jsonl");
    for row in rows {
        writeln!(f, "{row}").expect("write row");
    }
    f.flush().expect("flush");
}

fn set_mtime(path: &Path, secs: u64) {
    let f = File::options()
        .write(true)
        .open(path)
        .expect("open for mtime");
    let ts = UNIX_EPOCH + Duration::from_secs(secs);
    f.set_modified(ts).expect("set mtime");
}

#[test]
fn touching_claude_transcript_preserves_history_identity_but_rewriting_bytes_invalidates_it() {
    let dir = tempdir().expect("tempdir");
    let path = dir.path().join("session.jsonl");
    let stamp: u64 = 1_790_000_000;
    let mut rng = Rng::new(0x3227_cafe);

    for _ in 0..40 {
        let offset = rng.range_usize(1, 300_000) as u64;
        let value = rng.range_i64(-100_000, 100_000);
        let mut tracker = RevisionTracker::new();

        let row = |text: String| {
            json!({
                "type": "user",
                "uuid": "u1",
                "parentUuid": null,
                "timestamp": "2026-11-06T00:00:00Z",
                "message": { "role": "user", "content": text }
            })
        };

        write_jsonl(&path, &[row(format!("alpha {value}"))]);
        set_mtime(&path, stamp);
        let stat1 = RevisionStat::from_path(&path).expect("stat1");
        let before = tracker.history_identity(&path, stat1);
        assert!(!before.is_empty());

        // Touching the file (same bytes, new mtime) must keep history_id identical.
        set_mtime(&path, stamp + offset);
        let stat2 = RevisionStat::from_path(&path).expect("stat2");
        assert_ne!(stat2.mtime_ns, stat1.mtime_ns);
        assert_eq!(tracker.history_identity(&path, stat2), before);

        // Rewriting bytes (even at identical byte length) must mint a new history_id.
        write_jsonl(&path, &[row(format!("bravo {value}"))]);
        set_mtime(&path, stamp + offset + 1);
        let stat3 = RevisionStat::from_path(&path).expect("stat3");
        let after = tracker.history_identity(&path, stat3);
        assert_ne!(after, before);
    }
}

#[test]
fn latest_thinking_level_before_visible_omp_page_applies_beyond_metadata_head() {
    let dir = tempdir().expect("tempdir");
    let path = dir.path().join("session.jsonl");
    let mut rng = Rng::new(0x0279_beef);
    let levels = ["low", "medium", "xhigh"];

    for _ in 0..25 {
        let pad_bytes = rng.range_usize(70_000, 95_000);
        let turn_count = rng.range_usize(125, 155);
        let thinking_level = levels[rng.range_usize(0, levels.len() - 1)];

        let user = |value: String| {
            json!({
                "type": "message",
                "message": {
                    "role": "user",
                    "content": [{ "type": "text", "text": value }]
                }
            })
        };

        let mut rows = Vec::with_capacity(turn_count + 6);
        rows.push(json!({ "type": "model_change", "modelId": "before" }));
        rows.push(json!({ "type": "thinking_level_change", "thinkingLevel": "high" }));
        rows.push(user("Start".to_string()));
        rows.push(json!({ "type": "padding", "text": "x".repeat(pad_bytes) }));
        rows.push(json!({ "type": "model_change", "modelId": "after" }));
        rows.push(json!({ "type": "thinking_level_change", "thinkingLevel": thinking_level }));
        for i in 0..turn_count {
            rows.push(user(format!("turn {i}")));
        }

        write_jsonl(&path, &rows);
        let raw = fs::read(&path).expect("read omp transcript");
        assert!(raw.len() > METADATA_HEAD_BYTES);

        let scan = scan_history_boundary(StreamSource::OmpTranscript, &raw);
        // Simulate a visible page starting well past the 64 KiB head and past the
        // second model_change / thinking_level_change records.
        let visible_start = raw.len().saturating_sub(4096);
        let head = metadata_head_text(StreamSource::OmpTranscript, &raw, &scan, visible_start);
        let visible_text = String::from_utf8_lossy(&raw[visible_start..]);
        let mut combined = head;
        combined.push('\n');
        combined.push_str(&visible_text);

        let metadata = parse_conversation_metadata(
            &combined,
            ConversationSource::OmpTranscript,
            None,
            None,
            None,
        );
        assert_eq!(
            metadata,
            ConversationMetadata {
                model: Some("after".to_string()),
                reasoning_effort: Some(thinking_level.to_string()),
                context: None,
                provider: None,
                permission_mode: None,
            }
        );

        let mut opts = ParseTurnsOptions::unbounded();
        let turns = parse_turns(
            StreamSource::OmpTranscript,
            Some(&path),
            &visible_text,
            &mut opts,
        )
        .expect("parse visible turns");
        assert!(!turns.is_empty());
    }
}

#[test]
fn rewriting_supported_transcript_invalidates_prior_cursors() {
    let dir = tempdir().expect("tempdir");
    let path = dir.path().join("rollout.jsonl");
    let mut tracker = RevisionTracker::new();
    let stamp: u64 = 1_790_100_000;

    let initial = json!({
        "type": "event_msg",
        "payload": { "type": "user_message", "message": "first prompt" }
    });
    write_jsonl(&path, &[initial]);
    set_mtime(&path, stamp);
    let stat1 = RevisionStat::from_path(&path).expect("stat1");
    let id1 = tracker.history_identity(&path, stat1);
    let cursor1 = format_cursor(&id1, 0, stat1.size as usize).expect("cursor1");
    assert_eq!(
        parse_cursor(&id1, 0, stat1.size as usize, &cursor1).expect("valid cursor1"),
        stat1.size as usize
    );

    // Rewrite prefix bytes while growing the file: generation must change and cursor1 must fail.
    let rewritten_a = json!({
        "type": "event_msg",
        "payload": { "type": "user_message", "message": "rewritten prompt" }
    });
    let rewritten_b = json!({
        "type": "event_msg",
        "payload": { "type": "user_message", "message": "second prompt" }
    });
    write_jsonl(&path, &[rewritten_a, rewritten_b]);
    set_mtime(&path, stamp + 10);
    let stat2 = RevisionStat::from_path(&path).expect("stat2");
    let id2 = tracker.history_identity(&path, stat2);
    assert_ne!(id1, id2);
    assert!(parse_cursor(&id2, 0, stat2.size as usize, &cursor1).is_err());
}
