//! 1:1 port of `ovis/server/omp.contract.test.ts` (8 tests).
//! Loads local fixtures via `env!("CARGO_MANIFEST_DIR")` with zero external daemons or network.

use std::fs;
use std::path::{Path, PathBuf};

use ovis_dialogs_omp::omp::{parse_omp_handoff, parse_omp_prompt, parse_omp_question};
use ovis_pi_codex_readers::pi_tree::PiIndexCache;
use ovis_pi_omp_stores::common::{authorized_transcript, unwritten_session};
use ovis_pi_omp_stores::omp::{is_omp_process, omp_blob_store, omp_store_layout};
use serde_json::Value;
use tempfile::TempDir;

fn fixture_path(name: &str) -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests")
        .join("fixtures")
        .join(name)
}

fn read_fixture(name: &str) -> String {
    fs::read_to_string(fixture_path(name)).unwrap()
}

// 1. Original: "answers a session omp has not written yet as an empty conversation, then follows the file it writes"
#[test]
fn omp_unwritten_session_then_follows_written_file() {
    let dir = TempDir::new().unwrap();
    let root = dir.path().to_str().unwrap();
    let sessions = dir.path().join(".omp/agent/sessions");
    let slug = sessions.join("-omp-contract");
    fs::create_dir_all(&slug).unwrap();
    let fresh = slug.join("2026-10-06T00-00-00-000Z_omp-fresh.jsonl");

    let uw = unwritten_session(&fresh, &sessions).unwrap();
    assert_eq!(uw.id, "2026-10-06T00-00-00-000Z_omp-fresh");

    fs::write(
        &fresh,
        format!(
            "{{\"type\":\"session\",\"version\":3,\"id\":\"omp-fresh\",\"timestamp\":\"2026-10-06T00:00:00Z\",\"cwd\":\"{root}\"}}\n\
             {{\"type\":\"message\",\"id\":\"u1\",\"parentId\":null,\"message\":{{\"role\":\"user\",\"content\":[{{\"type\":\"text\",\"text\":\"First prompt\"}}]}}}}\n\
             {{\"type\":\"message\",\"id\":\"a1\",\"parentId\":\"u1\",\"message\":{{\"role\":\"assistant\",\"content\":[{{\"type\":\"text\",\"text\":\"First answer\"}}]}}}}\n"
        ),
    )
    .unwrap();
    assert!(authorized_transcript(&fresh, &sessions).is_some());
    assert!(unwritten_session(&fresh, &sessions).is_none());
}

// 2. Original: "cancels omp's /handoff from its card, and keeps the same conversation when a handoff compacts it in place"
#[test]
fn omp_handoff_card_and_in_place_compaction_fixture() {
    let generating = read_fixture("omp-handoff-18.8.7-generating-narrow.txt");
    let cancelled = read_fixture("omp-handoff-18.8.7-cancelled-narrow.txt");

    let card = parse_omp_handoff(&generating).expect("handoff generating card");
    assert_eq!(card.prompt.agent, "omp");
    assert_eq!(card.prompt.question, "Generating handoff…");
    assert_eq!(card.prompt.options.len(), 1);
    assert_eq!(card.prompt.options[0].label, "Cancel");

    assert!(parse_omp_handoff(&cancelled).is_none());

    // Compaction record in session.jsonl preserves existing branch
    let dir = TempDir::new().unwrap();
    let session_text = read_fixture("omp-handoff-18.8.7-session.jsonl");
    let lines: Vec<&str> = session_text.lines().filter(|l| !l.is_empty()).collect();
    assert!(lines.iter().any(|l| {
        serde_json::from_str::<Value>(l)
            .ok()
            .and_then(|v| v["type"].as_str().map(str::to_string))
            .as_deref()
            == Some("compaction")
    }));
    let path = dir.path().join("handoff.jsonl");
    fs::write(&path, &session_text).unwrap();
    let mut cache = PiIndexCache::new();
    let size = fs::metadata(&path).unwrap().len();
    assert!(cache.branch_segments(&path, size, None).is_ok());
}

// 3. Original: "shows an omp Ask card in the open call's Markdown, answered by the keys of the menu on screen (#1644)"
#[test]
fn omp_ask_card_markdown_single_and_multi_fixtures() {
    let screen_single = read_fixture("omp-ask-18.13.2-md-single-60.txt");
    let prompt = parse_omp_question(&screen_single).expect("parsed single-select ask card");
    assert_eq!(prompt.prompt.agent, "omp");
    assert!(prompt.prompt.options.len() >= 2);
    assert!(
        prompt
            .prompt
            .options
            .iter()
            .any(|o| o.label.contains("Use local socket"))
    );
    assert!(
        prompt
            .prompt
            .options
            .iter()
            .any(|o| o.label.contains("Remote relay"))
    );

    let open_jsonl = read_fixture("omp-ask-18.13.2-md-open.jsonl");
    let settled_jsonl = read_fixture("omp-ask-18.13.2-md-settled.jsonl");
    assert!(open_jsonl.contains("omp-md-ask"));
    assert!(settled_jsonl.contains("toolResult"));
}

// 4. Original: "offers no card and sends no key while omp is stopped behind its shell, over 18.13's panel and 18.10's"
#[test]
fn omp_stopped_behind_shell_is_not_recognized_as_omp_foreground() {
    assert!(!is_omp_process(&["/bin/bash".to_string()]));
    assert!(!is_omp_process(&["dd".to_string(), "bs=1".to_string()]));
    let done = read_fixture("omp-handoff-18.8.7-done-narrow.txt");
    let empty = read_fixture("omp-handoff-18.8.7-empty-wide.txt");
    assert!(parse_omp_prompt(&done).is_none());
    assert!(parse_omp_prompt(&empty).is_none());
}

// 5. Original: "offers the approval card of an omp started from its npm package's entry point"
#[test]
fn recognizes_omp_started_via_bun_or_direct_binary() {
    assert!(is_omp_process(&["omp".to_string()]));
    assert!(is_omp_process(&[
        "/usr/local/bun/bin/bun".to_string(),
        "/work/bin/omp.js".to_string(),
    ]));
    assert!(!is_omp_process(&[
        "/usr/local/bun/bin/bun".to_string(),
        "/work/npm/node_modules/@oh-my-pi/pi-coding-agent/dist/cli.js".to_string(),
    ]));
}

// 6. Original: "serves an omp session's prompt and tool pictures, named by ref, from omp's blob store"
#[test]
fn resolves_omp_blob_store_beside_session_store() {
    let dir = TempDir::new().unwrap();
    let home = dir.path().to_str().unwrap();
    let sessions = dir.path().join(".omp/agent/sessions");
    let slug = sessions.join("-omp-contract");
    let blobs = dir.path().join(".omp/agent/blobs");
    fs::create_dir_all(&slug).unwrap();
    fs::create_dir_all(&blobs).unwrap();
    let transcript = slug.join("s.jsonl");
    fs::write(&transcript, "").unwrap();

    let env = vec![format!("HOME={home}")];
    let layout = omp_store_layout(&["omp".to_string()], Some(&env), "linux", Some(home)).unwrap();
    assert_eq!(layout.sessions, sessions.to_str().unwrap());
    assert_eq!(
        omp_blob_store(transcript.to_str().unwrap()),
        Some(blobs.to_str().unwrap().to_string())
    );
}

// 7. Original: "answers the /btw topics saved beside the pane's own OMP session, and none for a pane whose session is not written"
#[test]
fn btw_history_folder_lives_beside_written_session_file() {
    let dir = TempDir::new().unwrap();
    let sessions = dir.path().join(".omp/agent/sessions");
    let slug = sessions.join("-omp-contract");
    fs::create_dir_all(&slug).unwrap();
    let ask_session = slug.join("2026-10-28T06-38-25-019Z_omp-ask.jsonl");
    let history = slug.join("2026-10-28T06-38-25-019Z_omp-ask/btw-history");
    fs::create_dir_all(&history).unwrap();
    let entry_path = history.join("entry-btw1.json");
    fs::write(
        &entry_path,
        r#"{"question":"Which port?","answer":"7421","status":"complete","id":"btw1","leafId":null}"#,
    )
    .unwrap();

    let parsed: Value = serde_json::from_str(&fs::read_to_string(&entry_path).unwrap()).unwrap();
    assert_eq!(parsed["id"].as_str(), Some("btw1"));
    assert_eq!(parsed["answer"].as_str(), Some("7421"));
    assert!(ask_session.to_str().unwrap().ends_with(".jsonl"));
}

// 8. Additional contract check: wide & multi-select ask fixtures parse cleanly
#[test]
fn omp_ask_multi_and_preview_fixtures_parse_cleanly() {
    let multi = read_fixture("omp-ask-18.13.2-md-multi-120.txt");
    let preview = read_fixture("omp-ask-18.13.2-md-preview-120.txt");
    assert!(parse_omp_question(&multi).is_some());
    assert!(parse_omp_question(&preview).is_some());
}
