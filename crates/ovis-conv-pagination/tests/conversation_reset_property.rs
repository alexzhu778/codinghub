//! Port of `ovis/server/conversation.reset.property.test.ts` plus reset state machine tests.

use std::fs;
use std::io::Write as _;

use ovis_conv_pagination::{
    ConversationPage, StreamSource, TranscriptState, forget_transcript_state, transcript_page,
};
use serde_json::{Value, json};
use tempfile::TempDir;

struct Lcg(u64);

impl Lcg {
    fn next_u32(&mut self) -> u32 {
        self.0 = self
            .0
            .wrapping_mul(6_364_136_223_846_793_005)
            .wrapping_add(1_442_695_040_888_963_407);
        (self.0 >> 32) as u32
    }

    fn gen_vec(&mut self, min_len: usize, max_len: usize) -> Vec<u32> {
        let span = max_len - min_len + 1;
        let len = min_len + (self.next_u32() as usize % span);
        (0..len).map(|_| self.next_u32() % 100_000).collect()
    }
}

fn omp_user_messages(ids: &[u32], prefix: &str) -> Vec<Value> {
    ids.iter()
        .enumerate()
        .map(|(at, id)| {
            json!({
                "type": "message",
                "message": {
                    "role": "user",
                    "content": format!("{prefix}-{at}-{id}"),
                }
            })
        })
        .collect()
}

/// Exact property-based port of `conversation.reset.property.test.ts`:
/// "the visible transcript after context reset depends only on records after the last reset (commit 41417d7b57)"
#[test]
fn visible_transcript_after_context_reset_depends_only_on_records_after_last_reset() {
    let dir = TempDir::new().expect("temp dir");
    let path = dir.path().join("session.jsonl");
    let reset = json!({ "type": "custom", "customType": "context_clear" });
    let mut rng = Lcg(0x4141_7d7b_5700_0001);

    for _ in 0..100 {
        let first = rng.gen_vec(1, 10);
        let second = rng.gen_vec(1, 10);
        let last = rng.gen_vec(1, 10);

        let suffix = omp_user_messages(&last, "suffix");
        let mut lines = Vec::new();
        lines.extend(omp_user_messages(&first, "first"));
        lines.push(reset.clone());
        lines.extend(omp_user_messages(&second, "second"));
        lines.push(reset.clone());
        lines.extend(suffix.iter().cloned());

        let body = format!(
            "{}\n",
            lines
                .iter()
                .map(|v| serde_json::to_string(v).expect("json"))
                .collect::<Vec<_>>()
                .join("\n")
        );
        fs::write(&path, body).expect("write session.jsonl");

        forget_transcript_state();
        let page = transcript_page(
            StreamSource::OmpTranscript,
            &path,
            &ConversationPage::default(),
            None,
            None,
        )
        .expect("transcript_page");

        let parts: Vec<Value> = page.turns.into_iter().flat_map(|turn| turn.parts).collect();
        let expected: Vec<Value> = suffix
            .iter()
            .map(|entry| {
                json!({
                    "kind": "text",
                    "text": entry["message"]["content"].as_str().expect("content"),
                })
            })
            .collect();
        assert_eq!(parts, expected);
    }

    forget_transcript_state();
}

#[test]
fn incremental_append_then_truncation_rewrite_and_inode_swap_resets_cleanly() {
    let dir = TempDir::new().expect("temp dir");
    let path = dir.path().join("live.jsonl");
    let mut state = TranscriptState::new();

    let u1 = r#"{"type":"message","message":{"role":"user","content":"turn-one"}}"#;
    let a1 = r#"{"type":"message","message":{"role":"assistant","content":[{"type":"text","text":"reply-one"}]}}"#;
    let u2 = r#"{"type":"message","message":{"role":"user","content":"turn-two"}}"#;
    let a2 = r#"{"type":"message","message":{"role":"assistant","content":[{"type":"text","text":"reply-two"}]}}"#;

    fs::write(&path, format!("{u1}\n{a1}\n")).expect("write initial");
    let p1 = state
        .transcript_page(
            StreamSource::OmpTranscript,
            &path,
            &ConversationPage::default(),
            None,
            None,
        )
        .expect("p1");
    assert_eq!(p1.turns.len(), 2);

    // 1. Append incrementally -> same history_id prefix, 4 turns.
    {
        let mut f = fs::OpenOptions::new()
            .append(true)
            .open(&path)
            .expect("open append");
        writeln!(f, "{u2}").expect("append u2");
        writeln!(f, "{a2}").expect("append a2");
    }
    let p2 = state
        .transcript_page(
            StreamSource::OmpTranscript,
            &path,
            &ConversationPage::default(),
            None,
            None,
        )
        .expect("p2");
    assert_eq!(p2.turns.len(), 4);
    assert_eq!(p2.history_id, p1.history_id);

    // 2. Truncate file -> revision generation changes, state resets cleanly.
    let u_trunc = r#"{"type":"message","message":{"role":"user","content":"after-trunc"}}"#;
    fs::write(&path, format!("{u_trunc}\n")).expect("truncate");
    let p3 = state
        .transcript_page(
            StreamSource::OmpTranscript,
            &path,
            &ConversationPage::default(),
            None,
            None,
        )
        .expect("p3");
    assert_eq!(p3.turns.len(), 1);
    assert_ne!(p3.history_id, p2.history_id);

    // 3. In-place same-length prefix rewrite (same inode, same size, different bytes) -> reset.
    let u_same_len = r#"{"type":"message","message":{"role":"user","content":"after-rewrt"}}"#;
    assert_eq!(u_same_len.len(), u_trunc.len());
    {
        let mut f = fs::OpenOptions::new()
            .write(true)
            .open(&path)
            .expect("open rewrite");
        writeln!(f, "{u_same_len}").expect("rewrite");
        f.set_modified(std::time::SystemTime::now() + std::time::Duration::from_secs(2))
            .expect("bump mtime");
    }
    let p4 = state
        .transcript_page(
            StreamSource::OmpTranscript,
            &path,
            &ConversationPage::default(),
            None,
            None,
        )
        .expect("p4");
    assert_eq!(p4.turns.len(), 1);
    assert_eq!(p4.turns[0].parts[0]["text"], "after-rewrt");

    // 4. Atomic rename (inode change) -> new history_id, clean reset.
    let replacement = dir.path().join("replacement.jsonl");
    fs::write(
        &replacement,
        r#"{"type":"message","message":{"role":"user","content":"new-inode"}}"#.to_string() + "\n",
    )
    .expect("write replacement");
    fs::rename(&replacement, &path).expect("rename");
    let p5 = state
        .transcript_page(
            StreamSource::OmpTranscript,
            &path,
            &ConversationPage::default(),
            None,
            None,
        )
        .expect("p5");
    assert_eq!(p5.turns.len(), 1);
    assert_eq!(p5.turns[0].parts[0]["text"], "new-inode");
    assert_ne!(p5.history_id, p4.history_id);
}
