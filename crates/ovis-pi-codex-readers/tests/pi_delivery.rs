//! 1:1 Rust port of Ovis `server/pi-delivery.test.ts`.

use std::collections::HashSet;
use std::fs::{self, File, OpenOptions};
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use ovis_pi_codex_readers::pi_delivery::{
    PiDeliveryAnchor, PiDeliveryCandidate, PiDeliveryCapture, PiDeliveryMatchResult,
    PiDeliveryMatcher, PiReceiptCapacity, ReadObserver, capture_pi_delivery_anchor,
    capture_pi_delivery_anchor_attempt, capture_pi_delivery_anchor_attempt_with,
    capture_pi_delivery_anchor_retrying, pi_record_text,
};
use ovis_pi_codex_readers::time_util::now_epoch_ms;

static COUNTER: AtomicU64 = AtomicU64::new(0);

struct TempDir {
    path: PathBuf,
}

impl TempDir {
    fn new(prefix: &str) -> Self {
        let id = COUNTER.fetch_add(1, Ordering::Relaxed);
        let path = std::env::temp_dir().join(format!("ovis-{prefix}-{}-{id}", std::process::id()));
        fs::create_dir_all(&path).unwrap();
        Self { path }
    }

    fn join(&self, name: &str) -> PathBuf {
        self.path.join(name)
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.path);
    }
}

fn header(id: &str) -> String {
    format!(
        "{}\n",
        serde_json::json!({
            "type": "session",
            "version": 3,
            "id": id,
            "timestamp": "2026-10-24T00:00:00.000Z",
            "cwd": "/tmp"
        })
    )
}

fn entry(id: &str, parent_id: Option<&str>, role: &str, text: &str, stamp: i64) -> String {
    format!(
        "{}\n",
        serde_json::json!({
            "type": "message",
            "id": id,
            "parentId": parent_id,
            "timestamp": "2026-10-24T00:00:00.000Z",
            "message": {
                "role": role,
                "content": [{ "type": "text", "text": text }],
                "timestamp": stamp
            }
        })
    )
}

fn append_str(path: &Path, data: &str) {
    let mut f = OpenOptions::new().append(true).open(path).unwrap();
    f.write_all(data.as_bytes()).unwrap();
}

fn candidate(id: &str, text: &str, anchor: &PiDeliveryAnchor) -> PiDeliveryCandidate {
    PiDeliveryCandidate {
        id: id.to_string(),
        text: text.to_string(),
        template: false,
        anchor: anchor.clone(),
    }
}

fn template_candidate(id: &str, text: &str, anchor: &PiDeliveryAnchor) -> PiDeliveryCandidate {
    PiDeliveryCandidate {
        id: id.to_string(),
        text: text.to_string(),
        template: true,
        anchor: anchor.clone(),
    }
}

// --- Pi receipt capacity ---

#[test]
fn pi_receipt_capacity_reserves_synchronously_across_panes_for_one_owner() {
    let mut capacity = PiReceiptCapacity::<&str>::new(1);
    let mut first_pane = capacity.reserve("owner-1");
    assert!(first_pane.is_some());
    assert!(capacity.reserve("owner-1").is_none());
    capacity.release(first_pane.as_mut());
}

#[test]
fn pi_receipt_capacity_releases_a_failed_sends_reservation() {
    let mut capacity = PiReceiptCapacity::<&str>::new(1);
    let mut failed = capacity.reserve("owner-1");
    capacity.release(failed.as_mut());
    assert!(capacity.reserve("owner-1").is_some());
}

#[test]
fn pi_receipt_capacity_guards_record_time_retention_even_without_a_reservation() {
    let mut capacity = PiReceiptCapacity::<&str>::new(1);
    assert!(capacity.retain("owner-1", None));
    assert!(!capacity.retain("owner-1", None));
    capacity.remove(&"owner-1", 1);
    let mut reserved = capacity.reserve("owner-1");
    assert!(capacity.retain("owner-1", reserved.as_mut()));
}

// --- Pi delivery transcript matching ---

fn run_budget_exhaustion_case(budget: &str) {
    let root = TempDir::new("pi-delivery-budget");
    let path = root.join("budget.jsonl");
    let now = now_epoch_ms();
    fs::write(
        &path,
        format!(
            "{}{}",
            header("sess-budget"),
            entry("base", None, "assistant", "working", now)
        ),
    )
    .unwrap();
    let anchor = capture_pi_delivery_anchor(&path, false, None).unwrap();
    let receipts = vec![
        candidate("one", "ours", &anchor),
        candidate("two", "next", &anchor),
    ];
    let mut consumed = HashSet::new();
    let mut matcher = PiDeliveryMatcher::new();

    match budget {
        "retention" => {
            append_str(
                &path,
                &entry(
                    "large",
                    Some("base"),
                    "user",
                    &"x".repeat(9 * 1024 * 1024),
                    now + 1,
                ),
            );
            let mut probe_consumed = HashSet::new();
            assert!(
                !matcher
                    .match_deliveries(&path, &receipts, &mut probe_consumed)
                    .retry
            );
            append_str(
                &path,
                &entry(
                    "larger",
                    Some("large"),
                    "user",
                    &"x".repeat(9 * 1024 * 1024),
                    now + 2,
                ),
            );
        }
        "entry count" => {
            let mut bulk = String::with_capacity(12 * 1024 * 1024);
            for idx in 0..100_001_usize {
                let parent = if idx == 0 {
                    "base".to_string()
                } else {
                    format!("e{}", idx - 1)
                };
                bulk.push_str(&format!(
                    "{{\"type\":\"message\",\"id\":\"e{idx}\",\"parentId\":\"{parent}\",\"message\":{{\"role\":\"assistant\",\"content\":[]}}}}\n"
                ));
            }
            append_str(&path, &bulk);
        }
        "append bytes" => {
            append_str(&path, &entry("ours", Some("base"), "user", "ours", now + 1));
            append_str(&path, &"x".repeat(32 * 1024 * 1024));
        }
        "complete record" => {
            append_str(&path, &entry("ours", Some("base"), "user", "ours", now + 1));
            append_str(
                &path,
                &entry(
                    "large",
                    Some("ours"),
                    "assistant",
                    &"x".repeat(16 * 1024 * 1024),
                    now + 2,
                ),
            );
        }
        "partial record" => {
            append_str(&path, &entry("ours", Some("base"), "user", "ours", now + 1));
            append_str(&path, &"x".repeat(16 * 1024 * 1024 + 1));
        }
        _ => unreachable!(),
    }

    for _ in 0..2 {
        let res = matcher.match_deliveries(&path, &receipts, &mut consumed);
        assert_eq!(
            res,
            PiDeliveryMatchResult {
                consumed: vec![],
                changed: vec![],
                ambiguous: vec![],
                unavailable: vec!["one".to_string(), "two".to_string()],
                retry: false,
            }
        );
        assert!(consumed.is_empty());
    }
}

#[test]
fn settles_permanent_append_bytes_budget_exhaustion() {
    run_budget_exhaustion_case("append bytes");
}

#[test]
fn settles_permanent_complete_record_budget_exhaustion() {
    run_budget_exhaustion_case("complete record");
}

#[test]
fn settles_permanent_partial_record_budget_exhaustion() {
    run_budget_exhaustion_case("partial record");
}

#[test]
fn settles_permanent_retention_budget_exhaustion() {
    run_budget_exhaustion_case("retention");
}

#[test]
fn settles_permanent_entry_count_budget_exhaustion() {
    run_budget_exhaustion_case("entry count");
}

#[test]
fn reads_a_skill_pi_recorded_as_its_whole_skill_md_back_as_typed() {
    let root = TempDir::new("pi-delivery-skill");
    let path = root.join("skill.jsonl");
    let now = now_epoch_ms();
    fs::write(
        &path,
        format!(
            "{}{}",
            header("s-skill"),
            entry("base", None, "assistant", "working", now)
        ),
    )
    .unwrap();
    let anchor = capture_pi_delivery_anchor(&path, false, None).unwrap();
    let skill = |req: &str| {
        if req.is_empty() {
            "<skill name=\"commit\" location=\"/home/me/.agents/skills/committing/SKILL.md\">\nReferences are relative to /home/me/.agents/skills/committing.\n\nCommit the changes.\n</skill>".to_string()
        } else {
            format!(
                "<skill name=\"commit\" location=\"/home/me/.agents/skills/committing/SKILL.md\">\nReferences are relative to /home/me/.agents/skills/committing.\n\nCommit the changes.\n</skill>\n\n{req}"
            )
        }
    };
    append_str(
        &path,
        &format!(
            "{}{}{}{}{}",
            entry("s1", Some("base"), "user", &skill("and push"), now + 1),
            entry("a1", Some("s1"), "assistant", "done", now + 2),
            entry("s2", Some("a1"), "user", &skill(""), now + 3),
            entry("a2", Some("s2"), "assistant", "done", now + 4),
            entry("u3", Some("a2"), "user", "plain", now + 5),
        ),
    );
    let receipts = vec![
        candidate("one", "/skill:commit and push", &anchor),
        candidate("two", "/skill:commit", &anchor),
        candidate("three", "plain", &anchor),
    ];
    let mut matcher = PiDeliveryMatcher::new();
    let mut consumed = HashSet::new();
    assert_eq!(
        matcher
            .match_deliveries(&path, &receipts, &mut consumed)
            .consumed,
        vec!["one", "two", "three"]
    );
}

#[test]
fn matches_a_skill_sent_with_extra_white_space_as_pi_trims_its_request() {
    let root = TempDir::new("pi-delivery-skill-spaces");
    let path = root.join("skill-spaces.jsonl");
    let now = now_epoch_ms();
    fs::write(
        &path,
        format!(
            "{}{}",
            header("s-sp"),
            entry("base", None, "assistant", "working", now)
        ),
    )
    .unwrap();
    let anchor = capture_pi_delivery_anchor(&path, false, None).unwrap();
    let expanded = "<skill name=\"commit\" location=\"/s/SKILL.md\">\nReferences are relative to /s.\n\nCommit.\n</skill>\n\nand push";
    append_str(
        &path,
        &format!(
            "{}{}",
            entry("s1", Some("base"), "user", expanded, now + 1),
            entry("s2", Some("s1"), "user", expanded, now + 2),
        ),
    );
    let mut matcher = PiDeliveryMatcher::new();
    let mut consumed = HashSet::new();
    assert_eq!(
        matcher
            .match_deliveries(
                &path,
                &[
                    candidate("one", &pi_record_text("/skill:commit  and push "), &anchor),
                    candidate("two", &pi_record_text("/skill:commit\tand push"), &anchor),
                ],
                &mut consumed,
            )
            .consumed,
        vec!["one", "two"]
    );
}

#[test]
fn matches_a_skill_text_pi_sends_as_typed_where_unknown_or_multiline() {
    let root = TempDir::new("pi-delivery-skill-verbatim");
    let path = root.join("skill-verbatim.jsonl");
    let now = now_epoch_ms();
    fs::write(
        &path,
        format!(
            "{}{}",
            header("s-vb"),
            entry("base", None, "assistant", "working", now)
        ),
    )
    .unwrap();
    let anchor = capture_pi_delivery_anchor(&path, false, None).unwrap();
    append_str(
        &path,
        &format!(
            "{}{}",
            entry("u1", Some("base"), "user", "/skill:nope  x", now + 1),
            entry(
                "u2",
                Some("u1"),
                "user",
                "/skill:commit\nand  push",
                now + 2
            ),
        ),
    );
    let mut matcher = PiDeliveryMatcher::new();
    let mut consumed = HashSet::new();
    assert_eq!(
        matcher
            .match_deliveries(
                &path,
                &[
                    candidate("one", &pi_record_text("/skill:nope  x"), &anchor),
                    candidate("two", &pi_record_text("/skill:commit\nand  push"), &anchor),
                ],
                &mut consumed,
            )
            .consumed,
        vec!["one", "two"]
    );
}

#[test]
fn matches_a_send_with_crlf_or_cr_line_ends_as_pi_paste_handler_records_it() {
    let root = TempDir::new("pi-delivery-crlf");
    let path = root.join("crlf.jsonl");
    let now = now_epoch_ms();
    fs::write(
        &path,
        format!(
            "{}{}",
            header("s-crlf"),
            entry("base", None, "assistant", "working", now)
        ),
    )
    .unwrap();
    let anchor = capture_pi_delivery_anchor(&path, false, None).unwrap();
    append_str(
        &path,
        &format!(
            "{}{}",
            entry(
                "u1",
                Some("base"),
                "user",
                "line one\nline two\nline three",
                now + 1
            ),
            entry("u2", Some("u1"), "user", "after", now + 2),
        ),
    );
    let mut matcher = PiDeliveryMatcher::new();
    let mut consumed = HashSet::new();
    assert_eq!(
        matcher
            .match_deliveries(
                &path,
                &[
                    candidate(
                        "one",
                        &pi_record_text("line one\r\nline two\rline\u{0007} three\r\n"),
                        &anchor
                    ),
                    candidate("two", "after", &anchor),
                ],
                &mut consumed,
            )
            .consumed,
        vec!["one", "two"]
    );
}

#[test]
fn settles_a_slash_name_send_pi_ran_as_a_template_or_command() {
    let root = TempDir::new("pi-delivery-template");
    let path = root.join("template.jsonl");
    let now = now_epoch_ms();
    fs::write(
        &path,
        format!(
            "{}{}",
            header("s-tpl"),
            entry("base", None, "assistant", "working", now)
        ),
    )
    .unwrap();
    let anchor = capture_pi_delivery_anchor(&path, false, None).unwrap();
    append_str(
        &path,
        &format!(
            "{}{}{}{}{}{}",
            entry(
                "e1",
                Some("base"),
                "user",
                "Review this code: the parser",
                now + 1
            ),
            entry("a1", Some("e1"), "assistant", "done", now + 2),
            entry(
                "e2",
                Some("a1"),
                "user",
                "Review this code: the lexer",
                now + 3
            ),
            entry("a2", Some("e2"), "assistant", "done", now + 4),
            entry("u3", Some("a2"), "user", "after", now + 5),
            entry("u4", Some("u3"), "user", "/plain", now + 6),
        ),
    );
    let receipts = vec![
        template_candidate("one", "/review the parser", &anchor),
        template_candidate("two", "/review the lexer", &anchor),
        candidate("three", "/deploy", &anchor),
        candidate("four", "after", &anchor),
        candidate("five", "/plain", &anchor),
    ];
    let mut matcher = PiDeliveryMatcher::new();
    let mut consumed = HashSet::new();
    assert_eq!(
        matcher
            .match_deliveries(&path, &receipts, &mut consumed)
            .consumed,
        vec!["one", "two", "three", "four", "five"]
    );
}

#[test]
fn leaves_a_skills_record_to_its_own_receipt_behind_a_command_pi_recorded_as_nothing() {
    let root = TempDir::new("pi-delivery-cmd-skill");
    let path = root.join("command-skill.jsonl");
    let now = now_epoch_ms();
    fs::write(
        &path,
        format!(
            "{}{}",
            header("s-cs"),
            entry("base", None, "assistant", "working", now)
        ),
    )
    .unwrap();
    let anchor = capture_pi_delivery_anchor(&path, false, None).unwrap();
    let expanded = "<skill name=\"commit\" location=\"/s/SKILL.md\">\nReferences are relative to /s.\n\nCommit.\n</skill>\n\nand push";
    append_str(&path, &entry("s1", Some("base"), "user", expanded, now + 1));
    let mut matcher = PiDeliveryMatcher::new();
    let mut consumed = HashSet::new();
    assert_eq!(
        matcher
            .match_deliveries(
                &path,
                &[
                    candidate("one", "/deploy", &anchor),
                    candidate("two", "/skill:commit and push", &anchor),
                ],
                &mut consumed,
            )
            .consumed,
        vec!["one", "two"]
    );
}

#[test]
fn leaves_every_copy_of_a_record_to_the_later_receipts_that_claim_them_all() {
    let root = TempDir::new("pi-delivery-cmd-skills");
    let path = root.join("command-skills.jsonl");
    let now = now_epoch_ms();
    fs::write(
        &path,
        format!(
            "{}{}",
            header("s-css"),
            entry("base", None, "assistant", "working", now)
        ),
    )
    .unwrap();
    let anchor = capture_pi_delivery_anchor(&path, false, None).unwrap();
    let skill = "<skill name=\"commit\" location=\"/s/SKILL.md\">\nReferences are relative to /s.\n\nCommit.\n</skill>\n\nand push";
    append_str(
        &path,
        &format!(
            "{}{}",
            entry("s1", Some("base"), "user", skill, now + 1),
            entry("s2", Some("s1"), "user", skill, now + 2),
        ),
    );
    let mut matcher = PiDeliveryMatcher::new();
    let mut consumed = HashSet::new();
    assert_eq!(
        matcher
            .match_deliveries(
                &path,
                &[
                    candidate("one", "/deploy", &anchor),
                    candidate("two", "/skill:commit and push", &anchor),
                    candidate("three", "/skill:commit and push", &anchor),
                ],
                &mut consumed,
            )
            .consumed,
        vec!["one", "two", "three"]
    );
}

#[test]
fn gives_a_templates_expansion_to_it_where_a_later_message_of_the_same_text_has_its_own_record() {
    let root = TempDir::new("pi-delivery-tpl-same");
    let path = root.join("template-same-text.jsonl");
    let now = now_epoch_ms();
    fs::write(
        &path,
        format!(
            "{}{}",
            header("s-ts"),
            entry("base", None, "assistant", "working", now)
        ),
    )
    .unwrap();
    let anchor = capture_pi_delivery_anchor(&path, false, None).unwrap();
    append_str(
        &path,
        &format!(
            "{}{}{}",
            entry("e1", Some("base"), "user", "hello", now + 1),
            entry("u2", Some("e1"), "user", "hello", now + 2),
            entry("u3", Some("u2"), "user", "hello", now + 3),
        ),
    );
    let mut matcher = PiDeliveryMatcher::new();
    let mut consumed = HashSet::new();
    assert_eq!(
        matcher
            .match_deliveries(
                &path,
                &[
                    template_candidate("one", "/review", &anchor),
                    candidate("two", "hello", &anchor),
                ],
                &mut consumed,
            )
            .consumed,
        vec!["one", "two"]
    );
    assert_eq!(consumed.len(), 2);
}

#[test]
fn settles_a_slash_name_pi_recorded_as_typed_but_stamped_before_capture_as_ambiguous() {
    let root = TempDir::new("pi-delivery-tpl-early");
    let path = root.join("template-earlier.jsonl");
    let now = now_epoch_ms();
    fs::write(
        &path,
        format!(
            "{}{}",
            header("s-te"),
            entry("base", None, "assistant", "working", now)
        ),
    )
    .unwrap();
    let anchor = capture_pi_delivery_anchor(&path, false, None).unwrap();
    append_str(
        &path,
        &entry("u1", Some("base"), "user", "/plain", anchor.at - 60_000),
    );
    let mut matcher = PiDeliveryMatcher::new();
    let mut consumed = HashSet::new();
    let res =
        matcher.match_deliveries(&path, &[candidate("one", "/plain", &anchor)], &mut consumed);
    assert!(res.consumed.is_empty());
    assert_eq!(res.ambiguous, vec!["one"]);
}

#[test]
fn settles_an_unlisted_template_once_a_later_sends_record_follows_its_expansion() {
    let root = TempDir::new("pi-delivery-tpl-unlisted");
    let path = root.join("template-unlisted.jsonl");
    let now = now_epoch_ms();
    fs::write(
        &path,
        format!(
            "{}{}",
            header("s-tu"),
            entry("base", None, "assistant", "working", now)
        ),
    )
    .unwrap();
    let anchor = capture_pi_delivery_anchor(&path, false, None).unwrap();
    append_str(
        &path,
        &entry(
            "e1",
            Some("base"),
            "user",
            "Review this code: the parser",
            anchor.at + 10,
        ),
    );
    let receipts = vec![
        candidate("one", "/review the parser", &anchor),
        candidate("two", "after", &anchor),
    ];
    let mut matcher = PiDeliveryMatcher::new();
    let mut consumed = HashSet::new();
    assert!(
        matcher
            .match_deliveries(&path, &receipts, &mut consumed)
            .consumed
            .is_empty()
    );
    append_str(
        &path,
        &format!(
            "{}{}",
            entry("a1", Some("e1"), "assistant", "done", now + 2),
            entry("u2", Some("a1"), "user", "after", now + 3),
        ),
    );
    assert_eq!(
        matcher
            .match_deliveries(&path, &receipts, &mut consumed)
            .consumed,
        vec!["one", "two"]
    );
}

#[test]
fn skips_a_record_no_ovis_send_claims_for_a_slash_name_message() {
    let root = TempDir::new("pi-delivery-slash-msg");
    let path = root.join("slash-message.jsonl");
    let now = now_epoch_ms();
    fs::write(
        &path,
        format!(
            "{}{}",
            header("s-sm"),
            entry("base", None, "assistant", "working", now)
        ),
    )
    .unwrap();
    let anchor = capture_pi_delivery_anchor(&path, false, None).unwrap();
    append_str(
        &path,
        &entry("t1", Some("base"), "user", "from the terminal", now + 1),
    );
    let receipts = vec![candidate("one", "/home/me/file explain this", &anchor)];
    let mut matcher = PiDeliveryMatcher::new();
    let mut consumed = HashSet::new();
    assert!(
        matcher
            .match_deliveries(&path, &receipts, &mut consumed)
            .consumed
            .is_empty()
    );
    append_str(
        &path,
        &entry(
            "u2",
            Some("t1"),
            "user",
            "/home/me/file explain this",
            now + 2,
        ),
    );
    assert_eq!(
        matcher
            .match_deliveries(&path, &receipts, &mut consumed)
            .consumed,
        vec!["one"]
    );
}

#[test]
fn keeps_a_slash_name_receipt_waiting_until_pi_records_something_after_it() {
    let root = TempDir::new("pi-delivery-tpl-wait");
    let path = root.join("template-wait.jsonl");
    let now = now_epoch_ms();
    fs::write(
        &path,
        format!(
            "{}{}",
            header("s-tw"),
            entry("base", None, "assistant", "working", now)
        ),
    )
    .unwrap();
    let anchor = capture_pi_delivery_anchor(&path, false, None).unwrap();
    let mut matcher = PiDeliveryMatcher::new();
    let mut consumed = HashSet::new();
    assert!(
        matcher
            .match_deliveries(
                &path,
                &[
                    candidate("one", "/review", &anchor),
                    candidate("two", "after", &anchor)
                ],
                &mut consumed,
            )
            .consumed
            .is_empty()
    );
}

#[test]
fn never_lets_a_literal_record_confirm_a_different_skill_send() {
    let root = TempDir::new("pi-delivery-skill-lit");
    let path = root.join("skill-literal.jsonl");
    let now = now_epoch_ms();
    fs::write(
        &path,
        format!(
            "{}{}",
            header("s-sl"),
            entry("base", None, "assistant", "working", now)
        ),
    )
    .unwrap();
    let anchor = capture_pi_delivery_anchor(&path, false, None).unwrap();
    append_str(
        &path,
        &entry("u1", Some("base"), "user", "/skill:missing hello", now + 1),
    );
    let mut matcher = PiDeliveryMatcher::new();
    let mut consumed = HashSet::new();
    assert!(
        matcher
            .match_deliveries(
                &path,
                &[candidate(
                    "one",
                    &pi_record_text("/skill:missing  hello"),
                    &anchor
                )],
                &mut consumed,
            )
            .consumed
            .is_empty()
    );
}

#[test]
fn does_not_take_a_message_shaped_like_a_skill_block_as_pi_expansion() {
    let cases = [
        "<skill name=\"commit\" location=\"/s/commit/SKILL.md\">\nCommit.\n</skill>\n\nhello",
        "<skill name=\"commit\" location=\"/s/commit/SKILL.md\">\nReferences are relative to /elsewhere.\n\nCommit.\n</skill>\n\nhello",
        "<skill name=\"review\" location=\"/s/review/SKILL.md\">\nReferences are relative to /s/review.\n\nReview.\n</skill>\n\nhello",
    ];
    for text in cases {
        let root = TempDir::new("pi-delivery-skill-shaped");
        let path = root.join("skill-shaped.jsonl");
        let now = now_epoch_ms();
        fs::write(
            &path,
            format!(
                "{}{}",
                header("s-sh"),
                entry("base", None, "assistant", "working", now)
            ),
        )
        .unwrap();
        let anchor = capture_pi_delivery_anchor(&path, false, None).unwrap();
        append_str(&path, &entry("u1", Some("base"), "user", text, now + 1));
        let mut matcher = PiDeliveryMatcher::new();
        let mut consumed = HashSet::new();
        assert!(
            matcher
                .match_deliveries(
                    &path,
                    &[candidate("one", "/skill:commit hello", &anchor)],
                    &mut consumed
                )
                .consumed
                .is_empty()
        );
    }
}

#[test]
fn does_not_confirm_another_request_from_a_skill_whose_body_closes_its_tag_early() {
    let cases = [
        ("", "/skill:commit hello\n</skill>"),
        ("\n\nmore", "/skill:commit hello\n</skill>\n\nmore"),
    ];
    for (req, other) in cases {
        let root = TempDir::new("pi-delivery-skill-body-tag");
        let path = root.join("skill-body-tag.jsonl");
        let now = now_epoch_ms();
        fs::write(
            &path,
            format!(
                "{}{}",
                header("s-bt"),
                entry("base", None, "assistant", "working", now)
            ),
        )
        .unwrap();
        let anchor = capture_pi_delivery_anchor(&path, false, None).unwrap();
        let body = format!(
            "<skill name=\"commit\" location=\"/s/commit/SKILL.md\">\nReferences are relative to /s/commit.\n\nExample:\n</skill>\n\nhello\n</skill>{req}"
        );
        append_str(&path, &entry("s1", Some("base"), "user", &body, now + 1));
        let mut matcher = PiDeliveryMatcher::new();
        let mut consumed = HashSet::new();
        assert!(
            matcher
                .match_deliveries(&path, &[candidate("one", other, &anchor)], &mut consumed)
                .consumed
                .is_empty()
        );
        let cmd = if req.is_empty() {
            "/skill:commit"
        } else {
            "/skill:commit more"
        };
        assert!(
            matcher
                .match_deliveries(&path, &[candidate("two", cmd, &anchor)], &mut consumed)
                .consumed
                .is_empty()
        );
    }
}

#[test]
fn reads_back_a_skill_whose_file_is_in_unix_and_windows_roots_and_nested_dirs() {
    let cases = [
        ("/SKILL.md", "/"),
        ("C:\\SKILL.md", "C:\\"),
        ("C:\\skills\\commit\\SKILL.md", "C:\\skills\\commit"),
        ("/home/me/skills/commit/SKILL.md", "/home/me/skills/commit"),
    ];
    for (location, base_dir) in cases {
        let root = TempDir::new("pi-delivery-skill-root");
        let path = root.join("skill-root.jsonl");
        let now = now_epoch_ms();
        fs::write(
            &path,
            format!(
                "{}{}",
                header("s-rt"),
                entry("base", None, "assistant", "working", now)
            ),
        )
        .unwrap();
        let anchor = capture_pi_delivery_anchor(&path, false, None).unwrap();
        let body = format!(
            "<skill name=\"commit\" location=\"{location}\">\nReferences are relative to {base_dir}.\n\nCommit.\n</skill>\n\nhello"
        );
        append_str(&path, &entry("s1", Some("base"), "user", &body, now + 1));
        let mut matcher = PiDeliveryMatcher::new();
        let mut consumed = HashSet::new();
        assert_eq!(
            matcher
                .match_deliveries(
                    &path,
                    &[candidate("one", "/skill:commit hello", &anchor)],
                    &mut consumed
                )
                .consumed,
            vec!["one"]
        );
    }
}

#[test]
fn confirms_one_of_two_identical_skill_sends_against_one_expanded_record() {
    let root = TempDir::new("pi-delivery-skill-twice");
    let path = root.join("skill-twice.jsonl");
    let now = now_epoch_ms();
    fs::write(
        &path,
        format!(
            "{}{}",
            header("s-tw2"),
            entry("base", None, "assistant", "working", now)
        ),
    )
    .unwrap();
    let anchor = capture_pi_delivery_anchor(&path, false, None).unwrap();
    append_str(
        &path,
        &entry(
            "s1",
            Some("base"),
            "user",
            "<skill name=\"commit\" location=\"/s/commit/SKILL.md\">\nReferences are relative to /s/commit.\n\nCommit.\n</skill>\n\nhello",
            now + 1,
        ),
    );
    let mut matcher = PiDeliveryMatcher::new();
    let mut consumed = HashSet::new();
    let receipts = vec![
        candidate("one", "/skill:commit hello", &anchor),
        candidate("two", "/skill:commit hello", &anchor),
    ];
    assert_eq!(
        matcher
            .match_deliveries(&path, &receipts, &mut consumed)
            .consumed,
        vec!["one"]
    );
    assert!(
        matcher
            .match_deliveries(&path, &receipts[1..], &mut consumed)
            .consumed
            .is_empty()
    );
}

#[test]
fn confirms_a_message_that_only_looks_like_a_skills_record_by_its_own_text() {
    let root = TempDir::new("pi-delivery-skill-lookalike");
    let path = root.join("skill-lookalike.jsonl");
    let now = now_epoch_ms();
    fs::write(
        &path,
        format!(
            "{}{}",
            header("s-lk"),
            entry("base", None, "assistant", "working", now)
        ),
    )
    .unwrap();
    let anchor = capture_pi_delivery_anchor(&path, false, None).unwrap();
    let text = "<skill name=\"x\" location=\"/x.md\">\nwhat does this block do?\n</skill>";
    append_str(
        &path,
        &format!(
            "{}{}",
            entry("u1", Some("base"), "user", text, anchor.at + 10),
            entry("u2", Some("u1"), "user", "next", anchor.at + 20),
        ),
    );
    let mut matcher = PiDeliveryMatcher::new();
    let mut consumed = HashSet::new();
    assert_eq!(
        matcher
            .match_deliveries(
                &path,
                &[
                    candidate("one", &pi_record_text(text), &anchor),
                    candidate("two", "next", &anchor),
                ],
                &mut consumed,
            )
            .consumed,
        vec!["one", "two"]
    );
}

#[test]
fn retries_a_transient_read_failure_and_later_confirms_the_same_receipt() {
    struct FailObserver;
    impl ReadObserver for FailObserver {
        fn read_at(
            &mut self,
            _file: &mut File,
            _offset: u64,
            _buf: &mut [u8],
        ) -> std::io::Result<usize> {
            Err(std::io::Error::other("transient read"))
        }
    }

    let root = TempDir::new("pi-delivery-transient");
    let path = root.join("transient.jsonl");
    let now = now_epoch_ms();
    fs::write(
        &path,
        format!(
            "{}{}",
            header("s-tr"),
            entry("base", None, "assistant", "working", now)
        ),
    )
    .unwrap();
    let anchor = capture_pi_delivery_anchor(&path, false, None).unwrap();
    append_str(&path, &entry("ours", Some("base"), "user", "ours", now + 1));
    let receipts = vec![candidate("one", "ours", &anchor)];
    let mut matcher = PiDeliveryMatcher::new();
    let mut consumed = HashSet::new();
    let res = matcher.match_deliveries_with(&path, &receipts, &mut consumed, &mut FailObserver);
    assert_eq!(
        res,
        PiDeliveryMatchResult {
            consumed: vec![],
            changed: vec![],
            ambiguous: vec![],
            unavailable: vec![],
            retry: true,
        }
    );
    assert_eq!(
        matcher
            .match_deliveries(&path, &receipts, &mut consumed)
            .consumed,
        vec!["one"]
    );
}

#[test]
fn reads_bounded_tails_on_a_200_mib_history_and_parses_only_appended_records() {
    struct CountingObserver {
        bytes_read: usize,
    }
    impl ReadObserver for CountingObserver {
        fn read_at(
            &mut self,
            file: &mut File,
            offset: u64,
            buf: &mut [u8],
        ) -> std::io::Result<usize> {
            file.seek(SeekFrom::Start(offset))?;
            let got = file.read(buf)?;
            self.bytes_read += got;
            Ok(got)
        }
    }

    let root = TempDir::new("pi-delivery-large");
    let path = root.join("large.jsonl");
    let now = now_epoch_ms();
    fs::write(&path, header("s-large")).unwrap();
    let f = OpenOptions::new().write(true).open(&path).unwrap();
    f.set_len(200 * 1024 * 1024).unwrap();
    drop(f);
    append_str(
        &path,
        &format!(
            "\n{}",
            entry("baseline", Some("old-24"), "assistant", "done", now)
        ),
    );

    let mut observer = CountingObserver { bytes_read: 0 };
    let anchor = capture_pi_delivery_anchor_attempt_with(&path, false, None, now, &mut observer)
        .anchor
        .unwrap();
    assert_eq!(anchor.leaf.as_deref(), Some("baseline"));
    assert!(observer.bytes_read < 768 * 1024);

    observer.bytes_read = 0;
    append_str(
        &path,
        &entry("ours", Some("baseline"), "user", "same", now + 1),
    );
    let mut matcher = PiDeliveryMatcher::new();
    let mut consumed = HashSet::new();
    assert_eq!(
        matcher
            .match_deliveries_with(
                &path,
                &[candidate("one", "same", &anchor)],
                &mut consumed,
                &mut observer
            )
            .consumed,
        vec!["one"]
    );
    assert!(observer.bytes_read < 768 * 1024);

    observer.bytes_read = 0;
    assert!(
        matcher
            .match_deliveries_with(
                &path,
                &[candidate("two", "same", &anchor)],
                &mut consumed,
                &mut observer
            )
            .consumed
            .is_empty()
    );
    assert!(observer.bytes_read < 768 * 1024);
}

#[test]
fn accepts_append_growth_during_a_bounded_snapshot_without_starving_confirmation() {
    struct GrowOnceObserver {
        path: PathBuf,
        grew: bool,
        now: i64,
    }
    impl ReadObserver for GrowOnceObserver {
        fn read_at(
            &mut self,
            file: &mut File,
            offset: u64,
            buf: &mut [u8],
        ) -> std::io::Result<usize> {
            file.seek(SeekFrom::Start(offset))?;
            let got = file.read(buf)?;
            if !self.grew {
                self.grew = true;
                append_str(
                    &self.path,
                    &entry(
                        "work",
                        Some("ours"),
                        "assistant",
                        "still working",
                        self.now + 2,
                    ),
                );
            }
            Ok(got)
        }
    }

    let root = TempDir::new("pi-delivery-growing");
    let path = root.join("growing.jsonl");
    let now = now_epoch_ms();
    fs::write(
        &path,
        format!(
            "{}{}",
            header("s-grow"),
            entry("base", None, "assistant", "working", now)
        ),
    )
    .unwrap();
    let anchor = capture_pi_delivery_anchor(&path, false, None).unwrap();
    append_str(
        &path,
        &entry("ours", Some("base"), "user", "follow up", anchor.at + 10),
    );
    let mut observer = GrowOnceObserver {
        path: path.clone(),
        grew: false,
        now,
    };
    let mut matcher = PiDeliveryMatcher::new();
    let mut consumed = HashSet::new();
    let res = matcher.match_deliveries_with(
        &path,
        &[candidate("one", "follow up", &anchor)],
        &mut consumed,
        &mut observer,
    );
    assert_eq!(
        res,
        PiDeliveryMatchResult {
            consumed: vec!["one".to_string()],
            changed: vec![],
            ambiguous: vec![],
            unavailable: vec![],
            retry: false,
        }
    );
    assert!(observer.grew);
}

#[test]
fn does_not_commit_receipts_or_cache_progress_through_concurrent_truncation() {
    struct TruncateOnceObserver {
        path: PathBuf,
        target_size: u64,
        truncated: bool,
    }
    impl ReadObserver for TruncateOnceObserver {
        fn read_at(
            &mut self,
            file: &mut File,
            offset: u64,
            buf: &mut [u8],
        ) -> std::io::Result<usize> {
            file.seek(SeekFrom::Start(offset))?;
            let got = file.read(buf)?;
            if !self.truncated {
                self.truncated = true;
                let f = OpenOptions::new().write(true).open(&self.path)?;
                f.set_len(self.target_size)?;
            }
            Ok(got)
        }
    }

    let root = TempDir::new("pi-delivery-trunc");
    let path = root.join("truncated.jsonl");
    let now = now_epoch_ms();
    fs::write(
        &path,
        format!(
            "{}{}",
            header("s-trunc"),
            entry("base", None, "assistant", "working", now)
        ),
    )
    .unwrap();
    let anchor = capture_pi_delivery_anchor(&path, false, None).unwrap();
    append_str(&path, &entry("ours", Some("base"), "user", "same", now + 1));
    let mut observer = TruncateOnceObserver {
        path: path.clone(),
        target_size: anchor.size,
        truncated: false,
    };
    let mut matcher = PiDeliveryMatcher::new();
    let mut consumed = HashSet::new();
    let res = matcher.match_deliveries_with(
        &path,
        &[candidate("one", "same", &anchor)],
        &mut consumed,
        &mut observer,
    );
    assert_eq!(
        res,
        PiDeliveryMatchResult {
            consumed: vec![],
            changed: vec![],
            ambiguous: vec![],
            unavailable: vec![],
            retry: true,
        }
    );
    assert!(consumed.is_empty());

    append_str(&path, &entry("ours", Some("base"), "user", "same", now + 2));
    assert_eq!(
        matcher
            .match_deliveries(&path, &[candidate("one", "same", &anchor)], &mut consumed)
            .consumed,
        vec!["one"]
    );
}

#[test]
fn rejects_an_inode_replacement_even_with_the_same_session_leaf_and_boundary_tail() {
    let root = TempDir::new("pi-delivery-inode");
    let path = root.join("session.jsonl");
    let replacement = root.join("replacement.jsonl");
    let now = now_epoch_ms();
    let before = format!(
        "{}{}",
        header("s-in"),
        entry("base", None, "assistant", "working", now)
    );
    fs::write(&path, &before).unwrap();
    let anchor = capture_pi_delivery_anchor(&path, false, None).unwrap();
    fs::write(
        &replacement,
        format!(
            "{before}{}",
            entry("ours", Some("base"), "user", "same", now + 1)
        ),
    )
    .unwrap();
    fs::rename(&replacement, &path).unwrap();
    let mut matcher = PiDeliveryMatcher::new();
    let mut consumed = HashSet::new();
    assert_eq!(
        matcher.match_deliveries(&path, &[candidate("one", "same", &anchor)], &mut consumed),
        PiDeliveryMatchResult {
            consumed: vec![],
            changed: vec!["one".to_string()],
            ambiguous: vec![],
            unavailable: vec![],
            retry: false,
        }
    );
}

#[test]
fn does_not_accept_a_partial_line_as_an_anchor_or_matching_turn() {
    let root = TempDir::new("pi-delivery-partial");
    let path = root.join("partial.jsonl");
    let now = now_epoch_ms();
    fs::write(
        &path,
        format!(
            "{}{}",
            header("s-pt"),
            entry("base", None, "assistant", "working", now)
        ),
    )
    .unwrap();
    let anchor = capture_pi_delivery_anchor(&path, false, None).unwrap();
    let line = entry("ours", Some("base"), "user", "same", now + 1);
    append_str(&path, &line[..line.len() - 1]);
    assert!(capture_pi_delivery_anchor(&path, false, None).is_none());
    let mut matcher = PiDeliveryMatcher::new();
    let mut consumed = HashSet::new();
    assert!(
        matcher
            .match_deliveries(&path, &[candidate("one", "same", &anchor)], &mut consumed)
            .consumed
            .is_empty()
    );
    append_str(&path, "\n");
    assert_eq!(
        matcher
            .match_deliveries(&path, &[candidate("one", "same", &anchor)], &mut consumed)
            .consumed,
        vec!["one"]
    );
}

#[test]
fn confirms_the_first_append_after_an_already_written_header_only_session() {
    let root = TempDir::new("pi-delivery-hdr");
    let path = root.join("header-only.jsonl");
    let now = now_epoch_ms();
    fs::write(&path, header("s-hdr")).unwrap();
    let anchor = capture_pi_delivery_anchor(&path, false, None).unwrap();
    assert!(anchor.leaf.is_none());
    append_str(&path, &entry("ours", None, "user", "first", now + 1));
    let mut matcher = PiDeliveryMatcher::new();
    let mut consumed = HashSet::new();
    assert_eq!(
        matcher
            .match_deliveries(&path, &[candidate("one", "first", &anchor)], &mut consumed)
            .consumed,
        vec!["one"]
    );
}

#[test]
fn retries_a_capture_invalidated_by_a_concurrent_append_then_uses_the_stable_anchor() {
    let anchor = PiDeliveryAnchor {
        path: "session.jsonl".to_string(),
        file: Some("1:2".to_string()),
        session: Some("s1".to_string()),
        leaf: Some("a0".to_string()),
        size: 12,
        prefix: "abc".to_string(),
        at: 1,
    };
    let mut captures = 0_usize;
    let mut waits = 0_usize;
    let result = capture_pi_delivery_anchor_retrying(
        Path::new("session.jsonl"),
        false,
        None,
        |_, _, _| {
            captures += 1;
            if captures < 3 {
                PiDeliveryCapture {
                    anchor: None,
                    retry: true,
                }
            } else {
                PiDeliveryCapture {
                    anchor: Some(anchor.clone()),
                    retry: false,
                }
            }
        },
        |_| waits += 1,
    );
    assert_eq!(result, Some(anchor));
    assert_eq!((captures, waits), (3, 2));
}

#[test]
fn retries_capture_with_empty_file_partial_header_and_partial_entry() {
    for kind in ["empty file", "partial header", "partial entry"] {
        let root = TempDir::new("pi-delivery-inflight");
        let path = root.join("in-flight.jsonl");
        let now = now_epoch_ms();
        let start = header("s-inf");
        let message = entry("base", None, "assistant", "working", now);
        let complete = format!("{start}{message}");
        let prefix = match kind {
            "empty file" => "",
            "partial header" => &start[..start.len() - 1],
            _ => &complete[..complete.len() - 1],
        };
        fs::write(&path, prefix).unwrap();
        assert_eq!(
            capture_pi_delivery_anchor_attempt(&path, false, None),
            PiDeliveryCapture {
                anchor: None,
                retry: true
            }
        );
        let mut waits = 0_usize;
        let anchor = capture_pi_delivery_anchor_retrying(
            &path,
            false,
            None,
            capture_pi_delivery_anchor_attempt,
            |_| {
                waits += 1;
                append_str(&path, &complete[prefix.len()..]);
            },
        )
        .unwrap();
        assert_eq!(waits, 1);
        assert_eq!(anchor.leaf.as_deref(), Some("base"));
        append_str(
            &path,
            &entry("ours", Some("base"), "user", "after the write", now + 1),
        );
        let mut matcher = PiDeliveryMatcher::new();
        let mut consumed = HashSet::new();
        assert_eq!(
            matcher.match_deliveries(
                &path,
                &[candidate("one", "after the write", &anchor)],
                &mut consumed
            ),
            PiDeliveryMatchResult {
                consumed: vec!["one".to_string()],
                changed: vec![],
                ambiguous: vec![],
                unavailable: vec![],
                retry: false,
            }
        );
    }
}

#[test]
fn bounds_retries_for_a_partial_record_that_never_completes() {
    let root = TempDir::new("pi-delivery-stalled");
    let path = root.join("stalled.jsonl");
    let now = now_epoch_ms();
    let msg = entry("base", None, "assistant", "working", now);
    fs::write(
        &path,
        format!("{}{}", header("s-st"), &msg[..msg.len() - 1]),
    )
    .unwrap();
    let mut captures = 0_usize;
    let mut waits = 0_usize;
    let anchor = capture_pi_delivery_anchor_retrying(
        &path,
        false,
        None,
        |p, a, e| {
            captures += 1;
            capture_pi_delivery_anchor_attempt(p, a, e)
        },
        |_| waits += 1,
    );
    assert!(anchor.is_none());
    assert_eq!((captures, waits), (3, 2));
}

#[test]
fn does_not_retry_a_complete_malformed_record_or_a_mismatching_session() {
    let root = TempDir::new("pi-delivery-invalid");
    let path = root.join("invalid.jsonl");
    let now = now_epoch_ms();
    fs::write(&path, format!("{}not JSON\n", header("s-inv"))).unwrap();
    assert_eq!(
        capture_pi_delivery_anchor_attempt(&path, false, None),
        PiDeliveryCapture {
            anchor: None,
            retry: false
        }
    );
    fs::write(
        &path,
        format!(
            "{}{}",
            header("s-inv"),
            entry("base", None, "assistant", "working", now)
        ),
    )
    .unwrap();
    assert_eq!(
        capture_pi_delivery_anchor_attempt(&path, false, Some("other-session")),
        PiDeliveryCapture {
            anchor: None,
            retry: false
        }
    );
}

#[test]
fn does_not_retry_a_genuinely_unreadable_transcript_capture() {
    let mut captures = 0_usize;
    let mut waits = 0_usize;
    let result = capture_pi_delivery_anchor_retrying(
        Path::new("missing.jsonl"),
        false,
        None,
        |_, _, _| {
            captures += 1;
            PiDeliveryCapture {
                anchor: None,
                retry: false,
            }
        },
        |_| waits += 1,
    );
    assert!(result.is_none());
    assert_eq!((captures, waits), (1, 0));
}

#[test]
fn waits_through_assistant_work_and_consumes_only_the_durable_matching_user_append() {
    let root = TempDir::new("pi-delivery-wait");
    let path = root.join("session.jsonl");
    let now = now_epoch_ms();
    fs::write(
        &path,
        format!(
            "{}{}{}",
            header("s-w"),
            entry("u0", None, "user", "before", now),
            entry("a0", Some("u0"), "assistant", "working", now),
        ),
    )
    .unwrap();
    let anchor = capture_pi_delivery_anchor(&path, false, None).unwrap();
    assert_eq!(anchor.leaf.as_deref(), Some("a0"));
    let mut matcher = PiDeliveryMatcher::new();
    let mut consumed = HashSet::new();
    assert_eq!(
        matcher.match_deliveries(&path, &[candidate("r1", "later", &anchor)], &mut consumed),
        PiDeliveryMatchResult {
            consumed: vec![],
            changed: vec![],
            ambiguous: vec![],
            unavailable: vec![],
            retry: false,
        }
    );
    append_str(&path, &entry("u1", Some("a0"), "user", "later", now + 1));
    assert_eq!(
        matcher.match_deliveries(&path, &[candidate("r1", "later", &anchor)], &mut consumed),
        PiDeliveryMatchResult {
            consumed: vec!["r1".to_string()],
            changed: vec![],
            ambiguous: vec![],
            unavailable: vec![],
            retry: false,
        }
    );
}

#[test]
fn matches_duplicate_ovis_text_by_fifo_occurrence_and_consumes_one_receipt_per_entry() {
    let root = TempDir::new("pi-delivery-dup");
    let path = root.join("session.jsonl");
    let now = now_epoch_ms();
    fs::write(
        &path,
        format!(
            "{}{}",
            header("s-dup"),
            entry("a0", None, "assistant", "working", now)
        ),
    )
    .unwrap();
    let anchor = capture_pi_delivery_anchor(&path, false, None).unwrap();
    let receipts = vec![
        candidate("r1", "same", &anchor),
        candidate("r2", "same", &anchor),
    ];
    let mut matcher = PiDeliveryMatcher::new();
    append_str(&path, &entry("u1", Some("a0"), "user", "same", now + 1));
    assert_eq!(
        matcher
            .match_deliveries(&path, &receipts, &mut HashSet::new())
            .consumed,
        vec!["r1"]
    );
    append_str(&path, &entry("u2", Some("u1"), "user", "same", now + 2));
    assert_eq!(
        matcher
            .match_deliveries(&path, &receipts, &mut HashSet::new())
            .consumed,
        vec!["r1", "r2"]
    );
}

#[test]
fn ignores_unrelated_external_user_entries_without_advancing_an_ovis_receipt() {
    let root = TempDir::new("pi-delivery-ext");
    let path = root.join("session.jsonl");
    let now = now_epoch_ms();
    fs::write(
        &path,
        format!(
            "{}{}",
            header("s-ext"),
            entry("a0", None, "assistant", "working", now)
        ),
    )
    .unwrap();
    let anchor = capture_pi_delivery_anchor(&path, false, None).unwrap();
    append_str(
        &path,
        &format!(
            "{}{}",
            entry("external", Some("a0"), "user", "from the terminal", now + 1),
            entry("ours", Some("external"), "user", "from Ovis", now + 2),
        ),
    );
    let mut matcher = PiDeliveryMatcher::new();
    assert_eq!(
        matcher
            .match_deliveries(
                &path,
                &[candidate("r1", "from Ovis", &anchor)],
                &mut HashSet::new()
            )
            .consumed,
        vec!["r1"]
    );
}

#[test]
fn does_not_let_a_same_text_record_pi_stamped_before_capture_confirm_the_receipt() {
    let root = TempDir::new("pi-delivery-stamped");
    let path = root.join("stamped.jsonl");
    let now = now_epoch_ms();
    fs::write(
        &path,
        format!(
            "{}{}",
            header("s-st2"),
            entry("a0", None, "assistant", "working", now)
        ),
    )
    .unwrap();
    let typed_earlier = now - 1000;
    let anchor = capture_pi_delivery_anchor(&path, false, None).unwrap();
    append_str(
        &path,
        &entry("external", Some("a0"), "user", "same", typed_earlier),
    );
    let mut matcher = PiDeliveryMatcher::new();
    assert_eq!(
        matcher.match_deliveries(
            &path,
            &[candidate("r1", "same", &anchor)],
            &mut HashSet::new()
        ),
        PiDeliveryMatchResult {
            consumed: vec![],
            changed: vec![],
            ambiguous: vec!["r1".to_string()],
            unavailable: vec![],
            retry: false,
        }
    );
}

#[test]
fn prefers_the_record_stamped_after_capture_when_an_earlier_one_has_the_same_text() {
    let root = TempDir::new("pi-delivery-both");
    let path = root.join("both.jsonl");
    let now = now_epoch_ms();
    fs::write(
        &path,
        format!(
            "{}{}",
            header("s-both"),
            entry("a0", None, "assistant", "working", now)
        ),
    )
    .unwrap();
    let typed_earlier = now - 1000;
    let anchor = capture_pi_delivery_anchor(&path, false, None).unwrap();
    let mut consumed = HashSet::new();
    append_str(
        &path,
        &format!(
            "{}{}",
            entry("external", Some("a0"), "user", "same", typed_earlier),
            entry("ours", Some("external"), "user", "same", now + 1),
        ),
    );
    let receipts = vec![
        candidate("r1", "same", &anchor),
        candidate("r2", "same", &anchor),
    ];
    let mut matcher = PiDeliveryMatcher::new();
    assert_eq!(
        matcher
            .match_deliveries(&path, &receipts, &mut consumed)
            .consumed,
        vec!["r1"]
    );
    assert!(
        matcher
            .match_deliveries(&path, &receipts[1..], &mut consumed)
            .consumed
            .is_empty()
    );
    append_str(
        &path,
        &entry("ours-2", Some("ours"), "user", "same", now + 2),
    );
    assert_eq!(
        matcher
            .match_deliveries(&path, &receipts[1..], &mut consumed)
            .consumed,
        vec!["r2"]
    );
}

#[test]
fn keeps_a_later_receipts_own_record_when_clock_set_back_between_captures() {
    let root = TempDir::new("pi-delivery-captures");
    let path = root.join("captures.jsonl");
    let now = now_epoch_ms();
    fs::write(
        &path,
        format!(
            "{}{}",
            header("s-cap"),
            entry("a0", None, "assistant", "working", now)
        ),
    )
    .unwrap();
    let first = capture_pi_delivery_anchor(&path, false, None).unwrap();
    append_str(
        &path,
        &entry("own-1", Some("a0"), "user", "same", first.at - 60_000),
    );
    let mut second = capture_pi_delivery_anchor(&path, false, None).unwrap();
    second.at = first.at - 59_000;
    append_str(
        &path,
        &format!(
            "{}{}",
            entry("own-2", Some("own-1"), "user", "same", first.at - 58_000),
            entry("external", Some("own-2"), "user", "same", first.at + 1000),
        ),
    );
    let receipts = vec![
        candidate("r1", "same", &first),
        candidate("r2", "same", &second),
    ];
    let mut matcher = PiDeliveryMatcher::new();
    let mut consumed = HashSet::new();
    assert_eq!(
        matcher
            .match_deliveries(&path, &receipts, &mut consumed)
            .consumed,
        vec!["r1"]
    );
    assert_eq!(
        matcher
            .match_deliveries(&path, &receipts[1..], &mut consumed)
            .consumed,
        vec!["r2"]
    );
}

#[test]
fn does_not_keep_a_skipped_record_for_a_later_receipt_with_other_text() {
    let root = TempDir::new("pi-delivery-other-text");
    let path = root.join("other-text.jsonl");
    let now = now_epoch_ms();
    fs::write(
        &path,
        format!(
            "{}{}",
            header("s-ot"),
            entry("a0", None, "assistant", "working", now)
        ),
    )
    .unwrap();
    let first = capture_pi_delivery_anchor(&path, false, None).unwrap();
    append_str(
        &path,
        &entry("own-1", Some("a0"), "user", "same", first.at - 60_000),
    );
    let mut second = capture_pi_delivery_anchor(&path, false, None).unwrap();
    second.at = first.at - 59_000;
    append_str(
        &path,
        &entry("own-2", Some("own-1"), "user", "other", first.at - 58_500),
    );
    let mut third = capture_pi_delivery_anchor(&path, false, None).unwrap();
    third.at = first.at - 57_000;
    append_str(
        &path,
        &format!(
            "{}{}",
            entry(
                "external-early",
                Some("own-2"),
                "user",
                "same",
                first.at - 58_000
            ),
            entry(
                "external-late",
                Some("external-early"),
                "user",
                "same",
                first.at + 1000
            ),
        ),
    );
    let receipts = vec![
        candidate("r1", "same", &first),
        candidate("r2", "other", &second),
        candidate("r3", "same", &third),
    ];
    let mut matcher = PiDeliveryMatcher::new();
    let mut consumed = HashSet::new();
    assert_eq!(
        matcher
            .match_deliveries(&path, &receipts, &mut consumed)
            .consumed,
        vec!["r1"]
    );
    assert_eq!(
        matcher
            .match_deliveries(&path, &receipts[1..], &mut consumed)
            .consumed,
        vec!["r2"]
    );
    append_str(
        &path,
        &entry(
            "own-3",
            Some("external-late"),
            "user",
            "same",
            first.at - 56_000 + 60_000,
        ),
    );
    assert_eq!(
        matcher
            .match_deliveries(&path, &receipts[2..], &mut consumed)
            .consumed,
        vec!["r3"]
    );
}

#[test]
fn settles_rather_than_strands_ovis_own_record_stamped_while_wall_clock_set_back() {
    let root = TempDir::new("pi-delivery-clock");
    let path = root.join("clock.jsonl");
    let now = now_epoch_ms();
    fs::write(
        &path,
        format!(
            "{}{}",
            header("s-clk"),
            entry("a0", None, "assistant", "working", now)
        ),
    )
    .unwrap();
    let first = capture_pi_delivery_anchor(&path, false, None).unwrap();
    append_str(
        &path,
        &entry("u1", Some("a0"), "user", "first", first.at - 60_000),
    );
    let second = capture_pi_delivery_anchor(&path, false, None).unwrap();
    append_str(&path, &entry("u2", Some("u1"), "user", "second", now + 10));
    let mut matcher = PiDeliveryMatcher::new();
    assert_eq!(
        matcher.match_deliveries(
            &path,
            &[
                candidate("r1", "first", &first),
                candidate("r2", "second", &second)
            ],
            &mut HashSet::new(),
        ),
        PiDeliveryMatchResult {
            consumed: vec!["r2".to_string()],
            changed: vec![],
            ambiguous: vec!["r1".to_string()],
            unavailable: vec![],
            retry: false,
        }
    );
}

#[test]
fn does_not_reuse_a_consumed_transcript_entry_across_reconciliation_calls() {
    let root = TempDir::new("pi-delivery-reconcile");
    let path = root.join("reconcile.jsonl");
    let now = now_epoch_ms();
    fs::write(
        &path,
        format!(
            "{}{}",
            header("s-rec"),
            entry("a0", None, "assistant", "working", now)
        ),
    )
    .unwrap();
    let anchor = capture_pi_delivery_anchor(&path, false, None).unwrap();
    let mut matcher = PiDeliveryMatcher::new();
    let mut consumed = HashSet::new();
    append_str(&path, &entry("u1", Some("a0"), "user", "same", now + 1));
    assert_eq!(
        matcher
            .match_deliveries(
                &path,
                &[
                    candidate("r1", "same", &anchor),
                    candidate("r2", "same", &anchor)
                ],
                &mut consumed
            )
            .consumed,
        vec!["r1"]
    );
    assert!(
        matcher
            .match_deliveries(&path, &[candidate("r2", "same", &anchor)], &mut consumed)
            .consumed
            .is_empty()
    );
    append_str(&path, &entry("u2", Some("u1"), "user", "same", now + 2));
    assert_eq!(
        matcher
            .match_deliveries(&path, &[candidate("r2", "same", &anchor)], &mut consumed)
            .consumed,
        vec!["r2"]
    );
}

#[test]
fn does_not_cross_ordered_ovis_receipts_when_a_later_text_appears_first() {
    let root = TempDir::new("pi-delivery-order");
    let path = root.join("session.jsonl");
    let now = now_epoch_ms();
    fs::write(
        &path,
        format!(
            "{}{}",
            header("s-ord"),
            entry("a0", None, "assistant", "working", now)
        ),
    )
    .unwrap();
    let anchor = capture_pi_delivery_anchor(&path, false, None).unwrap();
    append_str(&path, &entry("u1", Some("a0"), "user", "second", now + 1));
    let mut matcher = PiDeliveryMatcher::new();
    let receipts = vec![
        candidate("r1", "first", &anchor),
        candidate("r2", "second", &anchor),
    ];
    assert!(
        matcher
            .match_deliveries(&path, &receipts, &mut HashSet::new())
            .consumed
            .is_empty()
    );
    append_str(
        &path,
        &format!(
            "{}{}",
            entry("u2", Some("u1"), "user", "first", now + 2),
            entry("u3", Some("u2"), "user", "second", now + 3),
        ),
    );
    assert_eq!(
        matcher
            .match_deliveries(&path, &receipts, &mut HashSet::new())
            .consumed,
        vec!["r1", "r2"]
    );
}

#[test]
fn confirms_a_send_pi_recorded_joined_with_text_typed_into_its_box_before_enter() {
    let root = TempDir::new("pi-delivery-joined");
    let path = root.join("session.jsonl");
    let now = now_epoch_ms();
    fs::write(
        &path,
        format!(
            "{}{}",
            header("s-jn"),
            entry("a0", None, "assistant", "working", now)
        ),
    )
    .unwrap();
    let anchor = capture_pi_delivery_anchor(&path, false, None).unwrap();
    append_str(
        &path,
        &format!(
            "{}{}{}",
            entry(
                "u1",
                Some("a0"),
                "user",
                "I have access now... <hc>t236 build exited (exit 0). Read: hc read t236</hc>",
                now + 1
            ),
            entry("a1", Some("u1"), "assistant", "ok", now + 2),
            entry("u2", Some("a1"), "user", "next", now + 3),
        ),
    );
    let mut matcher = PiDeliveryMatcher::new();
    assert_eq!(
        matcher
            .match_deliveries(
                &path,
                &[
                    candidate("r1", "I have access now...", &anchor),
                    candidate("r2", "next", &anchor)
                ],
                &mut HashSet::new(),
            )
            .consumed,
        vec!["r1", "r2"]
    );
}

#[test]
fn takes_the_next_record_for_a_plain_send_whose_text_pi_changed() {
    let root = TempDir::new("pi-delivery-changed-plain");
    let path = root.join("session.jsonl");
    let now = now_epoch_ms();
    fs::write(
        &path,
        format!(
            "{}{}",
            header("s-cp"),
            entry("a0", None, "assistant", "working", now)
        ),
    )
    .unwrap();
    let anchor = capture_pi_delivery_anchor(&path, false, None).unwrap();
    append_str(
        &path,
        &format!(
            "{}{}",
            entry("u1", Some("a0"), "user", "first, changed", now + 1),
            entry("a1", Some("u1"), "assistant", "ok", now + 2),
        ),
    );
    let mut matcher = PiDeliveryMatcher::new();
    let mut consumed = HashSet::new();
    assert_eq!(
        matcher
            .match_deliveries(
                &path,
                &[
                    candidate("r1", "first", &anchor),
                    candidate("r2", "second", &anchor)
                ],
                &mut consumed
            )
            .consumed,
        vec!["r1"]
    );
    assert!(
        matcher
            .match_deliveries(&path, &[candidate("r2", "second", &anchor)], &mut consumed)
            .consumed
            .is_empty()
    );
    append_str(&path, &entry("u2", Some("a1"), "user", "second", now + 3));
    assert_eq!(
        matcher
            .match_deliveries(&path, &[candidate("r2", "second", &anchor)], &mut consumed)
            .consumed,
        vec!["r2"]
    );
}

#[test]
fn lets_a_changed_send_take_a_copy_of_a_later_sends_text_when_extra_copies_exist() {
    let root = TempDir::new("pi-delivery-extra-copy");
    let path = root.join("session.jsonl");
    let now = now_epoch_ms();
    fs::write(
        &path,
        format!(
            "{}{}",
            header("s-ec"),
            entry("a0", None, "assistant", "working", now)
        ),
    )
    .unwrap();
    let anchor = capture_pi_delivery_anchor(&path, false, None).unwrap();
    append_str(
        &path,
        &format!(
            "{}{}",
            entry("u1", Some("a0"), "user", "hello", now + 1),
            entry("u2", Some("u1"), "user", "hello", now + 2),
        ),
    );
    let mut matcher = PiDeliveryMatcher::new();
    assert_eq!(
        matcher
            .match_deliveries(
                &path,
                &[
                    candidate("r1", "hello\\", &anchor),
                    candidate("r2", "hello", &anchor)
                ],
                &mut HashSet::new()
            )
            .consumed,
        vec!["r1", "r2"]
    );
}

#[test]
fn leaves_a_later_sends_only_record_to_it() {
    let root = TempDir::new("pi-delivery-only-rec");
    let path = root.join("session.jsonl");
    let now = now_epoch_ms();
    fs::write(
        &path,
        format!(
            "{}{}",
            header("s-or"),
            entry("a0", None, "assistant", "working", now)
        ),
    )
    .unwrap();
    let anchor = capture_pi_delivery_anchor(&path, false, None).unwrap();
    append_str(&path, &entry("u1", Some("a0"), "user", "hello", now + 1));
    let mut matcher = PiDeliveryMatcher::new();
    assert!(
        matcher
            .match_deliveries(
                &path,
                &[
                    candidate("r1", "first", &anchor),
                    candidate("r2", "hello", &anchor)
                ],
                &mut HashSet::new()
            )
            .consumed
            .is_empty()
    );
}

#[test]
fn never_gives_a_send_pi_has_not_recorded_a_record_behind_a_later_sends_own() {
    let root = TempDir::new("pi-delivery-behind");
    let path = root.join("session.jsonl");
    let now = now_epoch_ms();
    fs::write(
        &path,
        format!(
            "{}{}",
            header("s-bh"),
            entry("a0", None, "assistant", "working", now)
        ),
    )
    .unwrap();
    let anchor = capture_pi_delivery_anchor(&path, false, None).unwrap();
    append_str(
        &path,
        &format!(
            "{}{}",
            entry("u2", Some("a0"), "user", "second", now + 1),
            entry(
                "u3",
                Some("u2"),
                "user",
                "third <hc>t1 exited</hc>",
                now + 2
            ),
        ),
    );
    let sends = vec![
        candidate("r1", "first", &anchor),
        candidate("r2", "second", &anchor),
        candidate("r3", "third", &anchor),
    ];
    let mut matcher = PiDeliveryMatcher::new();
    let mut consumed = HashSet::new();
    assert!(
        matcher
            .match_deliveries(&path, &sends, &mut consumed)
            .consumed
            .is_empty()
    );
    append_str(
        &path,
        &entry("u4", Some("u3"), "user", "typed in the terminal", now + 3),
    );
    assert!(
        matcher
            .match_deliveries(&path, &sends, &mut consumed)
            .consumed
            .is_empty()
    );
}

#[test]
fn leaves_a_record_to_a_later_send_only_where_that_send_can_take_it() {
    let root = TempDir::new("pi-delivery-reaches");
    let path = root.join("session.jsonl");
    let now = now_epoch_ms();
    fs::write(
        &path,
        format!(
            "{}{}",
            header("s-rc"),
            entry("a0", None, "assistant", "working", now)
        ),
    )
    .unwrap();
    let first = capture_pi_delivery_anchor(&path, false, None).unwrap();
    append_str(
        &path,
        &format!(
            "{}{}",
            entry("u1", Some("a0"), "user", "hello", now + 1),
            entry("a1", Some("u1"), "assistant", "ok", now + 2),
        ),
    );
    let second = capture_pi_delivery_anchor(&path, false, None).unwrap();
    append_str(
        &path,
        &entry(
            "u2",
            Some("a1"),
            "user",
            "hello <hc>t1 exited</hc>",
            now + 3,
        ),
    );
    let mut matcher = PiDeliveryMatcher::new();
    assert_eq!(
        matcher
            .match_deliveries(
                &path,
                &[
                    candidate("r1", "hi", &first),
                    candidate("r2", "hello", &second)
                ],
                &mut HashSet::new()
            )
            .consumed,
        vec!["r1", "r2"]
    );
}

#[test]
fn accepts_an_unwritten_session_only_when_that_exact_path_becomes_its_first_file() {
    let root = TempDir::new("pi-delivery-unwritten");
    let path = root.join("session.jsonl");
    let session = "unwritten-session-id";
    let anchor = capture_pi_delivery_anchor(&path, true, Some(session)).unwrap();
    assert!(anchor.leaf.is_none());
    assert!(anchor.file.is_none());
    assert_eq!(anchor.session.as_deref(), Some(session));
    let now = now_epoch_ms();
    fs::write(
        &path,
        format!(
            "{}{}",
            header(session),
            entry("u1", None, "user", "first", now + 1)
        ),
    )
    .unwrap();
    let mut matcher = PiDeliveryMatcher::new();
    assert_eq!(
        matcher
            .match_deliveries(
                &path,
                &[candidate("r1", "first", &anchor)],
                &mut HashSet::new()
            )
            .consumed,
        vec!["r1"]
    );
}

#[test]
fn does_not_consume_a_pre_anchor_identical_turn_that_a_later_branch_switch_makes_active() {
    let root = TempDir::new("pi-delivery-branches");
    let path = root.join("branches.jsonl");
    let now = now_epoch_ms();
    fs::write(
        &path,
        format!(
            "{}{}{}{}{}",
            header("s-br"),
            entry("root", None, "assistant", "root", now),
            entry("captured", Some("root"), "assistant", "captured", now),
            entry("old-same", Some("root"), "user", "ours", now),
            entry("current", Some("captured"), "assistant", "current", now),
        ),
    )
    .unwrap();
    let anchor = capture_pi_delivery_anchor(&path, false, None).unwrap();
    append_str(
        &path,
        &entry("switch", Some("old-same"), "assistant", "switch", now + 1),
    );
    let mut matcher = PiDeliveryMatcher::new();
    assert_eq!(
        matcher.match_deliveries(
            &path,
            &[candidate("r1", "ours", &anchor)],
            &mut HashSet::new()
        ),
        PiDeliveryMatchResult {
            consumed: vec![],
            changed: vec!["r1".to_string()],
            ambiguous: vec![],
            unavailable: vec![],
            retry: false,
        }
    );
}

#[test]
fn fails_closed_when_the_same_inode_is_rewritten_before_the_captured_append_boundary() {
    let root = TempDir::new("pi-delivery-rewrite");
    let path = root.join("rewrite.jsonl");
    let now = now_epoch_ms();
    let original = format!(
        "{}{}",
        header("s-rw"),
        entry("a0", None, "assistant", "old", now)
    );
    fs::write(&path, &original).unwrap();
    let anchor = capture_pi_delivery_anchor(&path, false, None).unwrap();
    let rewritten = format!(
        "{}{}",
        header("s-rw"),
        entry("b0", None, "assistant", "new", now)
    );
    assert_eq!(rewritten.len(), original.len());
    fs::write(&path, &rewritten).unwrap();
    append_str(&path, &entry("u1", Some("b0"), "user", "ours", now + 1));
    let mut matcher = PiDeliveryMatcher::new();
    assert_eq!(
        matcher.match_deliveries(
            &path,
            &[candidate("r1", "ours", &anchor)],
            &mut HashSet::new()
        ),
        PiDeliveryMatchResult {
            consumed: vec![],
            changed: vec!["r1".to_string()],
            ambiguous: vec![],
            unavailable: vec![],
            retry: false,
        }
    );
}

#[test]
fn fails_closed_when_the_file_or_active_branch_no_longer_contains_the_captured_leaf() {
    let root = TempDir::new("pi-delivery-lost-leaf");
    let path = root.join("session.jsonl");
    let now = now_epoch_ms();
    fs::write(
        &path,
        format!(
            "{}{}",
            header("s-ll1"),
            entry("a0", None, "assistant", "working", now)
        ),
    )
    .unwrap();
    let replaced = capture_pi_delivery_anchor(&path, false, None).unwrap();
    fs::write(
        &path,
        format!(
            "{}{}",
            header("s-ll2"),
            entry("u1", None, "user", "ours", now + 1)
        ),
    )
    .unwrap();
    let mut matcher = PiDeliveryMatcher::new();
    assert_eq!(
        matcher.match_deliveries(
            &path,
            &[candidate("replace", "ours", &replaced)],
            &mut HashSet::new()
        ),
        PiDeliveryMatchResult {
            consumed: vec![],
            changed: vec!["replace".to_string()],
            ambiguous: vec![],
            unavailable: vec![],
            retry: false,
        }
    );

    let branch_path = root.join("branch.jsonl");
    fs::write(
        &branch_path,
        format!(
            "{}{}{}",
            header("s-ll3"),
            entry("root", None, "assistant", "root", now),
            entry("old", Some("root"), "assistant", "old", now),
        ),
    )
    .unwrap();
    let branched = capture_pi_delivery_anchor(&branch_path, false, None).unwrap();
    append_str(
        &branch_path,
        &entry("new", Some("root"), "user", "ours", now + 1),
    );
    assert_eq!(
        matcher.match_deliveries(
            &branch_path,
            &[candidate("branch", "ours", &branched)],
            &mut HashSet::new()
        ),
        PiDeliveryMatchResult {
            consumed: vec![],
            changed: vec!["branch".to_string()],
            ambiguous: vec![],
            unavailable: vec![],
            retry: false,
        }
    );
}
