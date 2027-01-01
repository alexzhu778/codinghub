//! 1:1 Rust port of Ovis `server/pi-questionnaire.test.ts`.

use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use ovis_pi_codex_readers::pi_questionnaire::PiQuestionnaireCache;
use ovis_pi_codex_readers::pi_tree::PiIndexCache;
use serde_json::{Value, json};

static COUNTER: AtomicU64 = AtomicU64::new(0);

fn entry(id: &str, parent_id: Option<&str>, message: Value) -> Value {
    json!({ "type": "message", "id": id, "parentId": parent_id, "message": message })
}

fn call(id: &str, parent_id: Option<&str>, tool_id: &str) -> Value {
    entry(
        id,
        parent_id,
        json!({
            "role": "assistant",
            "content": [{
                "type": "toolCall",
                "id": tool_id,
                "name": "questionnaire",
                "arguments": { "questions": [] }
            }]
        }),
    )
}

fn result(id: &str, parent_id: &str, tool_id: &str) -> Value {
    entry(
        id,
        Some(parent_id),
        json!({ "role": "toolResult", "toolCallId": tool_id }),
    )
}

fn user_root() -> Value {
    entry(
        "root",
        None,
        json!({ "role": "user", "content": "Synthetic branch fixture" }),
    )
}

fn with_transcript(run: impl FnOnce(&Path, &dyn Fn(&[Value]), &dyn Fn(&Value))) {
    let id = COUNTER.fetch_add(1, Ordering::Relaxed);
    let root: PathBuf = std::env::temp_dir().join(format!(
        "ovis-questionnaire-branch-{}-{id}",
        std::process::id()
    ));
    fs::create_dir_all(&root).unwrap();
    let path = root.join("session.jsonl");
    let root_str = root.to_string_lossy().into_owned();
    let write_fn = |entries: &[Value]| {
        let mut lines = Vec::with_capacity(entries.len() + 1);
        lines.push(
            json!({ "type": "session", "id": "session", "version": 3, "cwd": root_str })
                .to_string(),
        );
        for item in entries {
            lines.push(item.to_string());
        }
        fs::write(&path, format!("{}\n", lines.join("\n"))).unwrap();
    };
    let append_fn = |item: &Value| {
        let mut f = OpenOptions::new().append(true).open(&path).unwrap();
        writeln!(f, "{item}").unwrap();
    };
    run(&path, &write_fn, &append_fn);
    let _ = fs::remove_dir_all(&root);
}

#[test]
fn pending_questionnaires_follow_the_indexed_pi_branch_including_branch_summaries_and_results() {
    with_transcript(|path, write, append| {
        let mut index_cache = PiIndexCache::new();
        let mut q_cache = PiQuestionnaireCache::new();

        write(&[user_root(), call("old", Some("root"), "abandoned")]);
        let ids: Vec<String> = q_cache
            .pending(path, &mut index_cache, None)
            .unwrap()
            .unwrap()
            .into_iter()
            .map(|c| c.id)
            .collect();
        assert_eq!(ids, vec!["abandoned"]);

        append(&json!({
            "type": "branch_summary",
            "id": "summary",
            "parentId": "root",
            "fromId": "old",
            "summary": "Interrupted"
        }));
        append(&call("new", Some("summary"), "current"));
        let ids1: Vec<String> = q_cache
            .pending(path, &mut index_cache, None)
            .unwrap()
            .unwrap()
            .into_iter()
            .map(|c| c.id)
            .collect();
        assert_eq!(ids1, vec!["current"]);
        // Cached second read
        let ids2: Vec<String> = q_cache
            .pending(path, &mut index_cache, None)
            .unwrap()
            .unwrap()
            .into_iter()
            .map(|c| c.id)
            .collect();
        assert_eq!(ids2, vec!["current"]);

        append(&result("settled", "new", "current"));
        assert!(
            q_cache
                .pending(path, &mut index_cache, None)
                .unwrap()
                .unwrap()
                .is_empty()
        );

        append(&entry(
            "returned",
            Some("new"),
            json!({ "role": "user", "content": "Continue" }),
        ));
        let ids3: Vec<String> = q_cache
            .pending(path, &mut index_cache, None)
            .unwrap()
            .unwrap()
            .into_iter()
            .map(|c| c.id)
            .collect();
        assert_eq!(ids3, vec!["current"]);

        write(&[user_root(), call("replaced", Some("root"), "replacement")]);
        let ids4: Vec<String> = q_cache
            .pending(path, &mut index_cache, None)
            .unwrap()
            .unwrap()
            .into_iter()
            .map(|c| c.id)
            .collect();
        assert_eq!(ids4, vec!["replacement"]);
    });
}

#[test]
fn native_dialogs_on_a_new_branch_do_not_inherit_abandoned_pending_calls() {
    with_transcript(|path, write, _append| {
        let mut index_cache = PiIndexCache::new();
        let mut q_cache = PiQuestionnaireCache::new();

        write(&[
            user_root(),
            call("old", Some("root"), "abandoned"),
            entry(
                "new",
                Some("root"),
                json!({ "role": "user", "content": "Choose a model" }),
            ),
        ]);
        assert!(
            q_cache
                .pending(path, &mut index_cache, None)
                .unwrap()
                .unwrap()
                .is_empty()
        );
    });
}

#[test]
fn questionnaire_authorization_refuses_broken_cyclic_duplicate_and_missing_entry_ancestry() {
    with_transcript(|path, write, _append| {
        let mut index_cache = PiIndexCache::new();
        let mut q_cache = PiQuestionnaireCache::new();

        let missing_parent = json!({
            "type": "message",
            "id": "missing-parent",
            "message": {
                "role": "assistant",
                "content": [{
                    "type": "toolCall",
                    "id": "unverified",
                    "name": "questionnaire",
                    "arguments": { "questions": [] }
                }]
            }
        });

        let cases = vec![
            vec![user_root(), call("orphan", Some("unknown"), "unverified")],
            vec![user_root(), call("cycle", Some("cycle"), "unverified")],
            vec![
                user_root(),
                call("repeat", Some("root"), "first"),
                call("repeat", Some("repeat"), "second"),
            ],
            vec![json!({
                "type": "message",
                "message": {
                    "role": "assistant",
                    "content": [{
                        "type": "toolCall",
                        "id": "no-entry",
                        "name": "questionnaire",
                        "arguments": {}
                    }]
                }
            })],
            vec![user_root(), missing_parent],
        ];

        for entries in cases {
            write(&entries);
            assert!(
                q_cache
                    .pending(path, &mut index_cache, None)
                    .unwrap()
                    .is_none()
            );
        }
    });
}
