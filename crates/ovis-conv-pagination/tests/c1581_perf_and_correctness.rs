use ovis_conv_pagination::{
    ConversationPage, StreamSource, TranscriptState, transcript_page,
};
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::Path;
use std::time::Instant;
use tempfile::TempDir;

fn canonical_json(conv: &ovis_conv_pagination::RecognizedConversation) -> String {
    serde_json::to_string(conv).expect("serialize conversation")
}

#[test]
fn c1581_append_partial_truncate_swap_and_header_rewrite_parity() {
    let tmp = TempDir::new().expect("tempdir");
    let path = tmp.path().join("session.jsonl");
    let line1 = r#"{"type":"user","timestamp":"2026-01-01T00:00:00.000Z","uuid":"u1","message":{"role":"user","content":"hello world"}}"#;
    let line2 = r#"{"type":"assistant","timestamp":"2026-01-01T00:00:01.000Z","uuid":"a1","message":{"role":"assistant","content":[{"type":"text","text":"reply one"}]}}"#;
    let line3 = r#"{"type":"user","timestamp":"2026-01-01T00:00:02.000Z","uuid":"u2","message":{"role":"user","content":"follow up"}}"#;
    let line4 = r#"{"type":"assistant","timestamp":"2026-01-01T00:00:03.000Z","uuid":"a2","message":{"role":"assistant","content":[{"type":"text","text":"reply two"}]}}"#;
    fs::write(&path, format!("{line1}\n{line2}\n")).expect("write initial");

    let page = ConversationPage::default();

    // 1. Initial read via global transcript_page
    let r1 = transcript_page(StreamSource::ClaudeTranscript, &path, &page, None, None)
        .expect("initial read");
    let cold1 = TranscriptState::new()
        .transcript_page(StreamSource::ClaudeTranscript, &path, &page, None, None)
        .expect("cold1");
    assert_eq!(canonical_json(&r1), canonical_json(&cold1));

    // 2. Unchanged fast path
    let r1_warm = transcript_page(StreamSource::ClaudeTranscript, &path, &page, None, None)
        .expect("warm unchanged");
    assert_eq!(r1_warm.version, r1.version);
    assert_eq!(canonical_json(&r1_warm), canonical_json(&cold1));

    // 3. Append complete line
    {
        let mut f = OpenOptions::new().append(true).open(&path).expect("open append");
        writeln!(f, "{line3}").expect("write line3");
    }
    let r2 = transcript_page(StreamSource::ClaudeTranscript, &path, &page, None, None)
        .expect("after append");
    let cold2 = TranscriptState::new()
        .transcript_page(StreamSource::ClaudeTranscript, &path, &page, None, None)
        .expect("cold2");
    assert_eq!(canonical_json(&r2), canonical_json(&cold2));

    // 4. Append partial trailing line (must NOT be treated as a complete record)
    let partial = r#"{"type":"assistant","timestamp":"2026-01-01T00:00:03.000Z","uuid":"a2","message":{"role":"ass"#;
    {
        let mut f = OpenOptions::new().append(true).open(&path).expect("open partial");
        f.write_all(partial.as_bytes()).expect("write partial");
    }
    let r3 = transcript_page(StreamSource::ClaudeTranscript, &path, &page, None, None)
        .expect("after partial");
    let cold3 = TranscriptState::new()
        .transcript_page(StreamSource::ClaudeTranscript, &path, &page, None, None)
        .expect("cold3");
    assert_eq!(canonical_json(&r3), canonical_json(&cold3));

    // Complete line 4
    let rest = &line4[partial.len()..];
    {
        let mut f = OpenOptions::new().append(true).open(&path).expect("open rest");
        writeln!(f, "{rest}").expect("write rest");
    }
    let r4 = transcript_page(StreamSource::ClaudeTranscript, &path, &page, None, None)
        .expect("after complete line4");
    let cold4 = TranscriptState::new()
        .transcript_page(StreamSource::ClaudeTranscript, &path, &page, None, None)
        .expect("cold4");
    assert_eq!(canonical_json(&r4), canonical_json(&cold4));

    // 5. Truncation (shorter file)
    fs::write(&path, format!("{line1}\n")).expect("truncate");
    let r5 = transcript_page(StreamSource::ClaudeTranscript, &path, &page, None, None)
        .expect("after truncate");
    let cold5 = TranscriptState::new()
        .transcript_page(StreamSource::ClaudeTranscript, &path, &page, None, None)
        .expect("cold5");
    assert_eq!(r5.turns, cold5.turns);
    assert_eq!(r5.metadata, cold5.metadata);
    assert_eq!(r5.cursor, cold5.cursor);
    assert_eq!(r5.transcript_bytes, cold5.transcript_bytes);

    // 6. File swap (new inode via rename)
    let alt = tmp.path().join("session.new.jsonl");
    fs::write(&alt, format!("{line3}\n{line4}\n")).expect("write alt");
    fs::rename(&alt, &path).expect("rename");
    let r6 = transcript_page(StreamSource::ClaudeTranscript, &path, &page, None, None)
        .expect("after swap");
    let cold6 = TranscriptState::new()
        .transcript_page(StreamSource::ClaudeTranscript, &path, &page, None, None)
        .expect("cold6");
    assert_eq!(r6.turns, cold6.turns);
    assert_eq!(r6.metadata, cold6.metadata);
    assert_eq!(r6.cursor, cold6.cursor);
    assert_eq!(r6.transcript_bytes, cold6.transcript_bytes);

    // 7. In-place header rewrite (same length, different content in first 4 KiB)
    let rewritten = format!("{line3}\n{line4}\n").replace("follow up", "FOLLOW UP");
    assert_eq!(rewritten.len(), format!("{line3}\n{line4}\n").len());
    fs::write(&path, rewritten).expect("rewrite header");
    let r7 = transcript_page(StreamSource::ClaudeTranscript, &path, &page, None, None)
        .expect("after header rewrite");
    let cold7 = TranscriptState::new()
        .transcript_page(StreamSource::ClaudeTranscript, &path, &page, None, None)
        .expect("cold7");
    assert_eq!(r7.turns, cold7.turns);
    assert_eq!(r7.metadata, cold7.metadata);
    assert_eq!(r7.cursor, cold7.cursor);
    assert_eq!(r7.transcript_bytes, cold7.transcript_bytes);
}

#[test]
fn c1599_truncate_then_rewrite_longer_matches_fresh_state() {
    let tmp = TempDir::new().expect("tempdir");
    let path = tmp.path().join("truncate_longer.jsonl");
    let orig = concat!(
        r#"{"type":"user","timestamp":"2026-01-01T00:00:00Z","uuid":"u1","message":{"role":"user","content":"original prompt"}}"#, "\n",
        r#"{"type":"assistant","timestamp":"2026-01-01T00:00:01Z","uuid":"a1","message":{"role":"assistant","content":[{"type":"text","text":"original answer"}]}}"#, "\n",
    );
    fs::write(&path, orig).expect("write orig");
    let page = ConversationPage::default();
    let _ = transcript_page(StreamSource::ClaudeTranscript, &path, &page, None, None).unwrap();

    // Truncate then immediately write longer, completely different content (no intermediate read).
    let replaced = concat!(
        r#"{"type":"user","timestamp":"2026-01-01T00:00:00Z","uuid":"n1","message":{"role":"user","content":"brand new prompt number one"}}"#, "\n",
        r#"{"type":"assistant","timestamp":"2026-01-01T00:00:01Z","uuid":"na1","message":{"role":"assistant","content":[{"type":"text","text":"brand new answer number one with more text"}]}}"#, "\n",
        r#"{"type":"user","timestamp":"2026-01-01T00:00:02Z","uuid":"n2","message":{"role":"user","content":"second brand new prompt"}}"#, "\n",
    );
    assert!(replaced.len() > orig.len());
    fs::write(&path, replaced).expect("truncate and rewrite longer");

    let got = transcript_page(StreamSource::ClaudeTranscript, &path, &page, None, None).unwrap();
    let fresh = TranscriptState::new()
        .transcript_page(StreamSource::ClaudeTranscript, &path, &page, None, None)
        .unwrap();
    assert_eq!(got.turns, fresh.turns);
    assert_eq!(got.metadata, fresh.metadata);
    assert_eq!(got.cursor, fresh.cursor);
    assert_eq!(got.transcript_bytes, fresh.transcript_bytes);
}

#[test]
fn c1599_scroll_up_then_inplace_rewrite_then_scroll_up_no_stale() {
    let tmp = TempDir::new().expect("tempdir");
    let path = tmp.path().join("scroll_rewrite.jsonl");
    let make = |tag: &str| {
        let mut s = String::new();
        for i in 0..6 {
            s.push_str(&format!(
                r#"{{"type":"user","timestamp":"2026-01-01T00:00:{i:02}Z","uuid":"u{i}","message":{{"role":"user","content":"{tag} prompt {i}"}}}}"#
            ));
            s.push('\n');
            s.push_str(&format!(
                r#"{{"type":"assistant","timestamp":"2026-01-01T00:00:{i:02}Z","uuid":"a{i}","message":{{"role":"assistant","content":[{{"type":"text","text":"{tag} reply {i}"}}]}}}}"#
            ));
            s.push('\n');
        }
        s
    };
    fs::write(&path, make("OLD")).unwrap();
    let p_latest = ConversationPage { prompts: Some(2.0), ..Default::default() };
    let r1 = transcript_page(StreamSource::ClaudeTranscript, &path, &p_latest, None, None).unwrap();
    let cur1 = r1.cursor.expect("expected cursor");
    let p_old = ConversationPage { before: Some(cur1), prompts: Some(2.0), ..Default::default() };
    let _old_page = transcript_page(StreamSource::ClaudeTranscript, &path, &p_old, None, None).unwrap();

    // Rewrite file in place (same byte length, different content).
    let old_text = make("OLD");
    let new_text = make("NEW");
    assert_eq!(old_text.len(), new_text.len());
    fs::write(&path, &new_text).unwrap();

    let r2 = transcript_page(StreamSource::ClaudeTranscript, &path, &p_latest, None, None).unwrap();
    let cur2 = r2.cursor.expect("expected cursor after rewrite");
    let p_new = ConversationPage { before: Some(cur2), prompts: Some(2.0), ..Default::default() };
    let got_older = transcript_page(StreamSource::ClaudeTranscript, &path, &p_new, None, None).unwrap();
    let serialized = canonical_json(&got_older);
    assert!(serialized.contains("NEW"), "expected NEW after rewrite, got stale: {serialized}");
    assert!(!serialized.contains("OLD"), "stale OLD leaked after rewrite: {serialized}");
}

#[test]
fn c1599_pi_branch_switch_via_global_matches_fresh() {
    let tmp = TempDir::new().expect("tempdir");
    let path = tmp.path().join("pi-session.jsonl");
    let header = r#"{"type":"session","version":3,"id":"s1","timestamp":"2026-01-01T00:00:00.000Z","cwd":"/tmp"}"#;
    let u1 = r#"{"type":"message","id":"m1","parentId":null,"timestamp":"2026-01-01T00:00:01.000Z","message":{"role":"user","content":[{"type":"text","text":"root prompt"}]}}"#;
    let a1 = r#"{"type":"message","id":"m2","parentId":"m1","timestamp":"2026-01-01T00:00:02.000Z","message":{"role":"assistant","content":[{"type":"text","text":"branch A reply"}]}}"#;
    fs::write(&path, format!("{header}\n{u1}\n{a1}\n")).unwrap();

    let page = ConversationPage::default();
    let _ = transcript_page(StreamSource::PiTranscript, &path, &page, None, None).unwrap();

    // Switch branch by appending a new leaf parented at m1 instead of m2.
    let a2 = r#"{"type":"message","id":"m3","parentId":"m1","timestamp":"2026-01-01T00:00:03.000Z","message":{"role":"assistant","content":[{"type":"text","text":"branch B reply"}]}}"#;
    {
        let mut f = OpenOptions::new().append(true).open(&path).unwrap();
        writeln!(f, "{a2}").unwrap();
    }
    let got = transcript_page(StreamSource::PiTranscript, &path, &page, None, None).unwrap();
    let fresh = TranscriptState::new()
        .transcript_page(StreamSource::PiTranscript, &path, &page, None, None)
        .unwrap();
    assert_eq!(got.turns, fresh.turns);
    assert_eq!(got.metadata, fresh.metadata);
    assert_eq!(got.abandoned, fresh.abandoned);
    let got_json = canonical_json(&got);
    assert!(got_json.contains("branch B reply"), "expected branch B: {got_json}");
}

#[test]
fn c1581_bench_27mb_transcript() {
    let sample = Path::new("/tmp/c1581-bench/sample.jsonl");
    if !sample.is_file() {
        eprintln!("SKIP c1581_bench_27mb_transcript: /tmp/c1581-bench/sample.jsonl missing");
        return;
    }
    let tmp = TempDir::new().expect("tempdir");
    let copy = tmp.path().join("bench.jsonl");
    fs::copy(sample, &copy).expect("copy sample");
    let size = fs::metadata(&copy).expect("stat").len();
    let page = ConversationPage::default();

    // Cold first open (fresh TranscriptState)
    let t0 = Instant::now();
    let mut state = TranscriptState::new();
    let cold = state
        .transcript_page(StreamSource::ClaudeTranscript, &copy, &page, None, None)
        .expect("cold 27MB");
    let cold_ms = t0.elapsed().as_secs_f64() * 1000.0;
    let t_ser = Instant::now();
    let cold_json = canonical_json(&cold);
    let ser_ms = t_ser.elapsed().as_secs_f64() * 1000.0;

    // Warm unchanged (stat-based fast path)
    let t1 = Instant::now();
    let warm = state
        .transcript_page(StreamSource::ClaudeTranscript, &copy, &page, None, None)
        .expect("warm 27MB");
    let warm_ms = t1.elapsed().as_secs_f64() * 1000.0;
    assert_eq!(warm.version, cold.version);
    assert_eq!(canonical_json(&warm), cold_json);

    // Append one complete assistant line
    let extra = r#"{"type":"user","timestamp":"2026-12-25T03:00:00.000Z","uuid":"bench-u-final","message":{"role":"user","content":"bench append"}}"#;
    {
        let mut f = OpenOptions::new().append(true).open(&copy).expect("append");
        writeln!(f, "{extra}").expect("write extra");
    }
    let t2 = Instant::now();
    let appended = state
        .transcript_page(StreamSource::ClaudeTranscript, &copy, &page, None, None)
        .expect("append 27MB");
    let append_ms = t2.elapsed().as_secs_f64() * 1000.0;

    // Parity against fresh cold parse after append
    let fresh_after = TranscriptState::new()
        .transcript_page(StreamSource::ClaudeTranscript, &copy, &page, None, None)
        .expect("fresh after append");
    assert_eq!(canonical_json(&appended), canonical_json(&fresh_after));

    // Also measure global singleton path (what ConversationDispatcher uses after fix)
    let tg0 = Instant::now();
    let g1 = transcript_page(StreamSource::ClaudeTranscript, &copy, &page, None, None)
        .expect("global cold");
    let g1_ms = tg0.elapsed().as_secs_f64() * 1000.0;
    let tg1 = Instant::now();
    let g2 = transcript_page(StreamSource::ClaudeTranscript, &copy, &page, None, None)
        .expect("global warm");
    let g2_ms = tg1.elapsed().as_secs_f64() * 1000.0;
    assert_eq!(g1.version, g2.version);

    eprintln!(
        "BENCH size={}B turns={} body={}B | cold={:.2}ms ser={:.2}ms warm={:.2}ms append={:.2}ms | global_cold={:.2}ms global_warm={:.2}ms",
        size,
        cold.turns.len(),
        cold_json.len(),
        cold_ms,
        ser_ms,
        warm_ms,
        append_ms,
        g1_ms,
        g2_ms,
    );
}
