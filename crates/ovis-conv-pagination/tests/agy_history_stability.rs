//! Regression tests for deterministic, stable Agy `revision` / `history_id`.
//!
//! Mirrors the stable revision scheme in `initializer/src/agy-proxy.mjs`
//! (`computeStableRevision`, I-102/I-103): in-progress tail appends must not
//! change the history identity, while real `step_index` rewinds bump `-rN`.

use std::fs;
use std::path::Path;

use ovis_conv_pagination::{ConversationPage, TranscriptState, build_agy_projection};
use serde_json::{Value, json};
use tempfile::TempDir;

fn write_lines(path: &Path, lines: &[Value]) {
    let body = format!(
        "{}\n",
        lines
            .iter()
            .map(|v| serde_json::to_string(v).expect("json"))
            .collect::<Vec<_>>()
            .join("\n")
    );
    fs::write(path, body).expect("write agy ledger");
}

fn append_lines(path: &Path, lines: &[Value]) {
    use std::io::Write as _;
    let mut file = fs::OpenOptions::new()
        .append(true)
        .open(path)
        .expect("open agy ledger");
    for line in lines {
        writeln!(file, "{}", serde_json::to_string(line).expect("json")).expect("append line");
    }
}

fn user_step(index: u64, content: &str) -> Value {
    json!({
        "step_index": index,
        "type": "USER_INPUT",
        "status": "DONE",
        "content": format!("<USER_REQUEST>\n{content}\n</USER_REQUEST>")
    })
}

fn planner_step(index: u64, status: &str, content: &str) -> Value {
    json!({
        "step_index": index,
        "type": "PLANNER_RESPONSE",
        "status": status,
        "content": content
    })
}

fn page_history_id(state: &mut TranscriptState, path: &Path) -> String {
    let proj = build_agy_projection(path, None, None).expect("build projection");
    state
        .agy_transcript_page(path, &proj, &ConversationPage::default(), None, None)
        .expect("agy page")
        .history_id
}

fn turns_text(turns: &[ovis_conv_pagination::ConversationTurn]) -> String {
    let mut out = String::new();
    for turn in turns {
        for part in &turn.parts {
            if let Some(text) = part.get("text").and_then(Value::as_str) {
                out.push_str(text);
                out.push('\n');
            }
        }
    }
    out
}

#[test]
fn in_progress_tail_appends_keep_revision_and_history_id_stable() {
    let dir = TempDir::new().expect("temp dir");
    let path = dir.path().join("transcript_full.jsonl");
    write_lines(
        &path,
        &[
            user_step(0, "fix bug"),
            planner_step(1, "DONE", "first answer"),
        ],
    );

    let mut state = TranscriptState::new();
    let rev0 = build_agy_projection(&path, None, None)
        .expect("proj0")
        .revision;
    let hist0 = page_history_id(&mut state, &path);
    assert!(hist0.contains(&format!("-agy-{rev0}")));
    assert!(!rev0.contains("-r"));

    // New tail step appears as RUNNING: identity must not change.
    append_lines(&path, &[planner_step(2, "RUNNING", "second answer")]);
    let rev1 = build_agy_projection(&path, None, None)
        .expect("proj1")
        .revision;
    let hist1 = page_history_id(&mut state, &path);
    assert_eq!(rev1, rev0);
    assert_eq!(hist1, hist0);

    // A new DONE tail step is appended: identity still stable, turns include it.
    append_lines(&path, &[planner_step(3, "DONE", "third answer")]);
    let proj2 = build_agy_projection(&path, None, None).expect("proj2");
    let hist2 = page_history_id(&mut state, &path);
    assert_eq!(proj2.revision, rev0);
    assert_eq!(hist2, hist0);
    assert!(!proj2.revision.contains("-r"));
    let page = state
        .agy_transcript_page(&path, &proj2, &ConversationPage::default(), None, None)
        .expect("page2");
    let text = turns_text(&page.turns);
    assert!(text.contains("first answer"));
    assert!(text.contains("third answer"));
}

#[test]
fn same_step_index_running_to_done_keeps_revision_without_rewind_suffix() {
    let dir = TempDir::new().expect("temp dir");
    let path = dir.path().join("transcript_full.jsonl");
    write_lines(
        &path,
        &[user_step(0, "question"), planner_step(1, "RUNNING", "draft")],
    );

    let mut state = TranscriptState::new();
    let proj_running = build_agy_projection(&path, None, None).expect("running proj");
    let hist_running = page_history_id(&mut state, &path);
    assert!(!proj_running.revision.contains("-r"));

    // Same step_index RUNNING -> DONE (appended): tail pop is not a visible rewind.
    append_lines(&path, &[planner_step(1, "DONE", "final")]);
    let proj_done = build_agy_projection(&path, None, None).expect("done proj");
    let hist_done = page_history_id(&mut state, &path);
    assert_eq!(proj_done.revision, proj_running.revision);
    assert_eq!(hist_done, hist_running);
    assert!(!proj_done.revision.contains("-r"));

    let page = state
        .agy_transcript_page(&path, &proj_done, &ConversationPage::default(), None, None)
        .expect("done page");
    assert!(turns_text(&page.turns).contains("final"));
}

#[test]
fn real_step_index_rewind_bumps_rewind_generation_and_prunes_old_tail() {
    let dir = TempDir::new().expect("temp dir");
    let path = dir.path().join("transcript_full.jsonl");
    write_lines(
        &path,
        &[
            user_step(0, "question"),
            planner_step(1, "DONE", "keep me"),
            planner_step(2, "DONE", "stale tail"),
        ],
    );

    let mut state = TranscriptState::new();
    let rev0 = build_agy_projection(&path, None, None)
        .expect("proj0")
        .revision;
    let hist0 = page_history_id(&mut state, &path);
    assert!(!rev0.contains("-r"));

    // Rewind to step 1: pops the DONE tail step (visible rewind => -r1).
    write_lines(
        &path,
        &[
            user_step(0, "question"),
            planner_step(1, "DONE", "keep me"),
            planner_step(2, "DONE", "stale tail"),
            planner_step(1, "DONE", "rewound once"),
        ],
    );
    let proj1 = build_agy_projection(&path, None, None).expect("proj1");
    let hist1 = page_history_id(&mut state, &path);
    assert_eq!(proj1.revision, format!("{rev0}-r1"));
    assert!(hist1.contains(&format!("-agy-{}", proj1.revision)));
    assert_eq!(
        proj1.indices
            .iter()
            .map(|i| i.to_string())
            .collect::<Vec<_>>(),
        vec!["0", "1"]
    );
    let page1 = state
        .agy_transcript_page(&path, &proj1, &ConversationPage::default(), None, None)
        .expect("page1");
    let text1 = turns_text(&page1.turns);
    assert!(text1.contains("rewound once"));
    assert!(!text1.contains("stale tail"));

    // A second rewind bumps to -r2.
    write_lines(
        &path,
        &[
            user_step(0, "question"),
            planner_step(1, "DONE", "keep me"),
            planner_step(2, "DONE", "stale tail"),
            planner_step(1, "DONE", "rewound once"),
            planner_step(1, "DONE", "rewound twice"),
        ],
    );
    let proj2 = build_agy_projection(&path, None, None).expect("proj2");
    let hist2 = page_history_id(&mut state, &path);
    assert_eq!(proj2.revision, format!("{rev0}-r2"));
    assert!(hist2.contains(&format!("-agy-{}", proj2.revision)));
    assert_ne!(hist2, hist0);
    let page2 = state
        .agy_transcript_page(&path, &proj2, &ConversationPage::default(), None, None)
        .expect("page2");
    let text2 = turns_text(&page2.turns);
    assert!(text2.contains("rewound twice"));
    assert!(!text2.contains("rewound once"));
}

#[test]
fn cold_scans_are_deterministic_for_same_file() {
    let dir = TempDir::new().expect("temp dir");
    let path = dir.path().join("transcript_full.jsonl");
    write_lines(
        &path,
        &[
            user_step(0, "cold"),
            planner_step(1, "DONE", "answer"),
        ],
    );

    let rev_a = build_agy_projection(&path, None, None)
        .expect("proj a")
        .revision;
    let rev_b = build_agy_projection(&path, None, None)
        .expect("proj b")
        .revision;
    assert_eq!(rev_a, rev_b);

    let mut state_a = TranscriptState::new();
    let mut state_b = TranscriptState::new();
    let hist_a = page_history_id(&mut state_a, &path);
    let hist_b = page_history_id(&mut state_b, &path);
    assert_eq!(hist_a, hist_b);
    assert!(hist_a.contains(&format!("-agy-{rev_a}")));
}

#[test]
fn running_only_is_v1_empty_and_head_change_changes_revision() {
    let dir = TempDir::new().expect("temp dir");
    let path = dir.path().join("running_only.jsonl");
    write_lines(&path, &[planner_step(0, "RUNNING", "working")]);
    let proj = build_agy_projection(&path, None, None).expect("running proj");
    assert_eq!(proj.revision, "v1-empty");
    assert!(proj.segments.is_empty());
    let mut state = TranscriptState::new();
    let hist = page_history_id(&mut state, &path);
    assert!(hist.contains("-agy-v1-empty"));

    // Changing the first visible step changes the head digest / revision.
    let path_a = dir.path().join("head_a.jsonl");
    write_lines(
        &path_a,
        &[
            user_step(0, "prompt alpha"),
            planner_step(1, "DONE", "same body"),
        ],
    );
    let path_b = dir.path().join("head_b.jsonl");
    write_lines(
        &path_b,
        &[
            user_step(0, "prompt beta"),
            planner_step(1, "DONE", "same body"),
        ],
    );
    let rev_a = build_agy_projection(&path_a, None, None)
        .expect("proj a")
        .revision;
    let rev_b = build_agy_projection(&path_b, None, None)
        .expect("proj b")
        .revision;
    assert!(rev_a.starts_with("v1-"));
    assert_eq!(rev_a.len(), "v1-".len() + 12);
    assert!(!rev_a.contains("-r"));
    assert_ne!(rev_a, rev_b);
}
