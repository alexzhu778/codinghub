//! 1:1 Rust port of Ovis `server/pi-delivery.parser.property.test.ts`.

use std::collections::HashSet;
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use ovis_pi_codex_readers::pi_delivery::{
    PiDeliveryAnchor, PiDeliveryCandidate, PiDeliveryMatcher, capture_pi_delivery_anchor,
    pi_record_text,
};

const STAMP: i64 = 1_792_800_000_000; // 2026-10-24T00:00:00.000Z
const SESSION: &str = "0b8e6f0e-8d3f-4c1a-9a53-6c2b7a1d9e42";
static COUNTER: AtomicU64 = AtomicU64::new(0);

fn entry(id: &str, parent_id: Option<&str>, role: &str, text: &str, timestamp: i64) -> String {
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
                "timestamp": timestamp
            }
        })
    )
}

fn append_str(path: &Path, data: &str) {
    let mut f = OpenOptions::new().append(true).open(path).unwrap();
    f.write_all(data.as_bytes()).unwrap();
}

fn with_branch(run: impl FnOnce(&Path, PiDeliveryAnchor)) {
    let id = COUNTER.fetch_add(1, Ordering::Relaxed);
    let root: PathBuf = std::env::temp_dir().join(format!(
        "ovis-pi-parser-property-{}-{id}",
        std::process::id()
    ));
    fs::create_dir_all(&root).unwrap();
    let path = root.join("session.jsonl");
    let header = format!(
        "{}\n",
        serde_json::json!({
            "type": "session",
            "version": 3,
            "id": SESSION,
            "timestamp": "2026-10-24T00:00:00.000Z",
            "cwd": root.to_string_lossy()
        })
    );
    fs::write(
        &path,
        format!(
            "{header}{}",
            entry("base", None, "assistant", "Working", STAMP + 1)
        ),
    )
    .unwrap();
    let mut captured = capture_pi_delivery_anchor(&path, false, None).unwrap();
    captured.at = STAMP;
    run(&path, captured);
    let _ = fs::remove_dir_all(&root);
}

#[test]
fn a_pi_receipt_ignores_identical_text_stamped_before_capture_even_if_appended_after_2323() {
    let deltas = [1_i64, 2, 17, 250, 1_000, 12_345, 30_000, 58_999, 59_000];
    for delta in deltas {
        with_branch(|path, anchor| {
            let candidate = PiDeliveryCandidate {
                id: "receipt".to_string(),
                text: "repeat".to_string(),
                template: false,
                anchor,
            };
            let mut matcher = PiDeliveryMatcher::new();
            append_str(
                path,
                &entry("earlier", Some("base"), "user", "repeat", STAMP - delta),
            );
            assert!(
                matcher
                    .match_deliveries(path, std::slice::from_ref(&candidate), &mut HashSet::new())
                    .consumed
                    .is_empty()
            );
            append_str(
                path,
                &entry("own", Some("earlier"), "user", "repeat", STAMP + delta),
            );
            assert_eq!(
                matcher
                    .match_deliveries(path, std::slice::from_ref(&candidate), &mut HashSet::new())
                    .consumed,
                vec!["receipt"]
            );
        });
    }
}

#[test]
fn pi_confirms_expanded_skill_requests_without_blocking_the_later_receipt_2659() {
    let values = [-1_000_000_i64, -42, -1, 0, 1, 7, 42, 999_999];
    for value in values {
        with_branch(|path, anchor| {
            let request = format!("check file {value}");
            let skill = format!(
                "<skill name=\"review\" location=\"/s/review/SKILL.md\">\nReferences are relative to /s/review.\n\nReview.\n</skill>\n\n{request}"
            );
            append_str(
                path,
                &format!(
                    "{}{}",
                    entry("skill", Some("base"), "user", &skill, STAMP + 1),
                    entry("own", Some("skill"), "user", "continue", STAMP + 2),
                ),
            );
            let mut matcher = PiDeliveryMatcher::new();
            assert_eq!(
                matcher
                    .match_deliveries(
                        path,
                        &[
                            PiDeliveryCandidate {
                                id: "first".to_string(),
                                text: format!("/skill:review {request}"),
                                template: false,
                                anchor: anchor.clone(),
                            },
                            PiDeliveryCandidate {
                                id: "second".to_string(),
                                text: "continue".to_string(),
                                template: false,
                                anchor,
                            },
                        ],
                        &mut HashSet::new(),
                    )
                    .consumed,
                vec!["first", "second"]
            );
        });
    }
}

#[test]
fn pi_confirms_multiline_pastes_independent_of_terminal_line_endings_2686() {
    let value_sets: [&[i64]; 4] = [
        &[1, 2],
        &[-5, 0, 99],
        &[10, 20, 30, 40],
        &[-9, -8, 0, 7, 8, 9],
    ];
    for values in value_sets {
        for end in ["\r", "\r\n"] {
            with_branch(|path, anchor| {
                let lines: Vec<String> = values.iter().map(|v| format!("file {v}")).collect();
                append_str(
                    path,
                    &entry("own", Some("base"), "user", &lines.join("\n"), STAMP + 1),
                );
                let mut matcher = PiDeliveryMatcher::new();
                assert_eq!(
                    matcher
                        .match_deliveries(
                            path,
                            &[PiDeliveryCandidate {
                                id: "own".to_string(),
                                text: pi_record_text(&lines.join(end)),
                                template: false,
                                anchor,
                            }],
                            &mut HashSet::new(),
                        )
                        .consumed,
                    vec!["own"]
                );
            });
        }
    }
}
