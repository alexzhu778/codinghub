//! 1:1 port of `server/claude-store.test.ts` (Part 3: Windows stores, Windows shell Claude,
//! `claudeSessionTempDir`, `hintedClaudeConfigDir`, `claudeRestoredPaste`, `claudeForegroundWaiting`, `jobClaude`).

mod common;

use std::collections::HashMap;
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::os::unix::fs::{PermissionsExt, symlink};
use std::path::{Path, PathBuf};

use common::MockRuntime;
use ovis_claude_store::{
    ClaudeSource, ClaudeStore, ClaudeStoreError, FileId, HintedSourceOptions, JobProcess,
    PaneProcess, PathFlavor, ProcessCandidate, ProcessRow, claude_project_dir, claude_store_key,
    current_process_uid, is_claude_process,
};
use serde_json::{Value, json};
use tempfile::TempDir;

const SESSION: &str = "0b8e6f0e-8d3f-4c1a-9a53-6c2b7a1d9e42";
const WIN_PID: i64 = 4242;
const WIN_STARTED: i64 = 1_791_384_794_216;
const CLAUDE_EXE: &str = r"C:\Users\u\.local\bin\claude.exe";

fn proc_start_for(started: i64) -> String {
    let ticks = (i128::from(started) + 11_644_473_600_000) * 10_000 + 8714;
    ticks.to_string()
}

fn win_table() -> Vec<ProcessRow> {
    vec![ProcessRow {
        pid: WIN_PID,
        parent: 1,
        path: Some(CLAUDE_EXE.into()),
        command_line: Some(format!("\"{CLAUDE_EXE}\"")),
        started: Some(WIN_STARTED),
    }]
}

fn make_win_home() -> (TempDir, PathBuf) {
    let root = TempDir::new().unwrap();
    let home = root.path().join("User With Spaces");
    fs::create_dir(&home).unwrap();
    (root, home)
}

fn write_win_record(store: &Path, pid: i64, started: i64, patch: Value) {
    let dir = store.join("sessions");
    fs::create_dir_all(&dir).unwrap();
    let mut obj = json!({
        "pid": pid,
        "sessionId": SESSION,
        "procStart": proc_start_for(started),
        "kind": "interactive",
    });
    if let (Some(base), Some(extra)) = (obj.as_object_mut(), patch.as_object()) {
        for (k, v) in extra {
            base.insert(k.clone(), v.clone());
        }
    }
    fs::write(dir.join(format!("{pid}.json")), obj.to_string()).unwrap();
}

fn write_win_transcript(store: &Path, cwd: &str) -> String {
    let folder = store.join("projects").join(claude_project_dir(cwd));
    fs::create_dir_all(&folder).unwrap();
    let p = folder.join(format!("{SESSION}.jsonl"));
    fs::write(&p, "{}\n").unwrap();
    p.to_string_lossy().into_owned()
}

// --- a Windows Claude's store ---

/// Original: "knows Claude in herdr's Windows process info, and only Claude"
#[test]
fn win_is_claude_process_matches_windows_and_posix_rules() {
    assert!(is_claude_process(&ProcessCandidate {
        name: Some("claude.exe".into()),
        argv0: Some(CLAUDE_EXE.into()),
        argv: Some(vec![CLAUDE_EXE.into()])
    }));
    assert!(is_claude_process(&ProcessCandidate {
        name: Some("claude".into()),
        ..Default::default()
    }));
    assert!(is_claude_process(&ProcessCandidate {
        name: Some("node".into()),
        argv0: Some("claude".into()),
        argv: None
    }));
    assert!(is_claude_process(&ProcessCandidate {
        name: Some("node".into()),
        argv0: None,
        argv: Some(vec!["/usr/local/bin/claude".into(), "--resume".into()])
    }));
    assert!(!is_claude_process(&ProcessCandidate {
        name: Some("claude-helper.exe".into()),
        argv0: Some(r"C:\tools\claude-helper.exe".into()),
        argv: None
    }));
    assert!(!is_claude_process(&ProcessCandidate {
        name: Some("notclaude.exe".into()),
        argv0: None,
        argv: Some(vec![r"C:\tools\notclaude.exe".into()])
    }));
    assert!(!is_claude_process(&ProcessCandidate {
        name: Some("node".into()),
        argv0: None,
        argv: Some(vec!["/usr/bin/node".into(), "claude".into()])
    }));
    assert!(is_claude_process(&ProcessCandidate {
        name: Some("Claude.EXE".into()),
        argv0: Some(r"C:\Tools\Claude.EXE".into()),
        argv: None
    }));
    assert!(is_claude_process(&ProcessCandidate {
        name: Some("node".into()),
        argv0: None,
        argv: Some(vec![r"C:\Tools\CLAUDE".into()])
    }));
    assert!(!is_claude_process(&ProcessCandidate {
        name: Some("Claude".into()),
        argv0: None,
        argv: Some(vec!["/usr/local/bin/Claude".into()])
    }));
}

/// Original: "finds a store whose name differs from ~/.claude-* only in case"
#[test]
fn win_finds_case_variant_sibling_store() {
    let (_root, home) = make_win_home();
    let work = home.join(".Claude-Work");
    write_win_record(&work, WIN_PID, WIN_STARTED, json!({}));
    let store = ClaudeStore::new(MockRuntime::new("win32"));
    assert_eq!(
        store
            .process_claude_config_dir(
                WIN_PID,
                &[CLAUDE_EXE.into()],
                home.to_str(),
                Some("win32"),
                Some(&win_table())
            )
            .unwrap(),
        Some(work.to_string_lossy().into_owned())
    );
}

/// Original: "keeps the default store for a Claude that writes there"
#[test]
fn win_keeps_default_store_when_record_there() {
    let (_root, home) = make_win_home();
    let dot = home.join(".claude");
    write_win_record(&dot, WIN_PID, WIN_STARTED, json!({}));
    fs::create_dir_all(home.join(".claude-second").join("sessions")).unwrap();
    let store = ClaudeStore::new(MockRuntime::new("win32"));
    let tbl = win_table();
    assert_eq!(
        store
            .process_claude_config_dir(
                WIN_PID,
                &[CLAUDE_EXE.into()],
                home.to_str(),
                Some("win32"),
                Some(&tbl)
            )
            .unwrap(),
        Some(dot.to_string_lossy().into_owned())
    );
    assert_eq!(
        store
            .claude_process_session_full(
                home.to_str().unwrap(),
                WIN_PID,
                dot.to_str(),
                Some("win32"),
                Some(&tbl),
                ovis_claude_store::UnreadablePolicy::None
            )
            .unwrap()
            .as_deref(),
        Some(SESSION)
    );
}

/// Original: "finds a ~/.claude-* store by its live PID record, and the transcript in it before ~/.claude's"
#[test]
fn win_finds_sibling_store_and_transcript() {
    let (_root, home) = make_win_home();
    let second = home.join(".claude-second");
    let cwd = r"D:\work\my app";
    write_win_transcript(&home.join(".claude"), cwd);
    let own = write_win_transcript(&second, cwd);
    write_win_record(&second, WIN_PID, WIN_STARTED, json!({}));
    let store = ClaudeStore::new(MockRuntime::new("win32"));
    let tbl = win_table();
    let resolved = store
        .process_claude_config_dir(
            WIN_PID,
            &[CLAUDE_EXE.into()],
            home.to_str(),
            Some("win32"),
            Some(&tbl),
        )
        .unwrap()
        .unwrap();
    assert_eq!(resolved, second.to_string_lossy());
    assert_eq!(
        store
            .claude_process_session_full(
                home.to_str().unwrap(),
                WIN_PID,
                Some(&resolved),
                Some("win32"),
                Some(&tbl),
                ovis_claude_store::UnreadablePolicy::None
            )
            .unwrap()
            .as_deref(),
        Some(SESSION)
    );
    assert_eq!(
        store
            .claude_transcript_file(
                home.to_str().unwrap(),
                SESSION,
                &[Some(cwd)],
                Some(&resolved),
                None,
                None,
                None
            )
            .unwrap(),
        Some(own)
    );
}

/// Original: "prefers the live record over a stale one of the same PID in another store"
#[test]
fn win_prefers_live_record_over_stale() {
    let (_root, home) = make_win_home();
    let stale_start = (i128::from(WIN_STARTED) + 11_644_473_600_000) * 10_000 + 8714 - 10_000_000;
    write_win_record(
        &home.join(".claude"),
        WIN_PID,
        WIN_STARTED,
        json!({ "procStart": stale_start.to_string() }),
    );
    let work = home.join(".claude-work");
    write_win_record(&work, WIN_PID, WIN_STARTED, json!({}));
    let store = ClaudeStore::new(MockRuntime::new("win32"));
    assert_eq!(
        store
            .process_claude_config_dir(
                WIN_PID,
                &[CLAUDE_EXE.into()],
                home.to_str(),
                Some("win32"),
                Some(&win_table())
            )
            .unwrap(),
        Some(work.to_string_lossy().into_owned())
    );
}

fn assert_win_ignores_patch(patch: Value) {
    let (_root, home) = make_win_home();
    let second = home.join(".claude-second");
    write_win_record(&second, WIN_PID, WIN_STARTED, patch);
    let store = ClaudeStore::new(MockRuntime::new("win32"));
    let tbl = win_table();
    assert_eq!(
        store
            .process_claude_config_dir(
                WIN_PID,
                &[CLAUDE_EXE.into()],
                home.to_str(),
                Some("win32"),
                Some(&tbl)
            )
            .unwrap(),
        None
    );
    assert_eq!(
        store
            .claude_process_session_full(
                home.to_str().unwrap(),
                WIN_PID,
                second.to_str(),
                Some("win32"),
                Some(&tbl),
                ovis_claude_store::UnreadablePolicy::None
            )
            .unwrap(),
        None
    );
}

/// Original: "ignores a record with another PID"
#[test]
fn win_ignores_another_pid() {
    assert_win_ignores_patch(json!({ "pid": WIN_PID + 4 }));
}

/// Original: "ignores a record with a reused PID"
#[test]
fn win_ignores_reused_pid() {
    let next = (i128::from(WIN_STARTED) + 11_644_473_600_000) * 10_000 + 8714 + 10_000;
    assert_win_ignores_patch(json!({ "procStart": next.to_string() }));
}

/// Original: "ignores a record with a start in another platform's form"
#[test]
fn win_ignores_other_platform_start() {
    assert_win_ignores_patch(json!({ "procStart": "Wed Oct  7 14:53:14 2026" }));
}

/// Original: "ignores a record with an older record without a start"
#[test]
fn win_ignores_missing_start() {
    assert_win_ignores_patch(json!({ "procStart": null }));
}

/// Original: "ignores a record with a noninteractive SDK session"
#[test]
fn win_ignores_sdk_session() {
    assert_win_ignores_patch(json!({ "kind": "sdk" }));
}

/// Original: "ignores a record with a path in place of a UUID"
#[test]
fn win_ignores_path_as_uuid() {
    assert_win_ignores_patch(json!({ "sessionId": r"..\..\other" }));
}

/// Original: "ignores a torn or oversized record, and a process the table cannot show"
#[test]
fn win_ignores_torn_oversized_and_missing_table_entry() {
    let (_root, home) = make_win_home();
    let second = home.join(".claude-second");
    write_win_record(&second, WIN_PID, WIN_STARTED, json!({}));
    let path = second.join("sessions").join(format!("{WIN_PID}.json"));
    let store = ClaudeStore::new(MockRuntime::new("win32"));
    let tbl = win_table();
    fs::write(&path, "{").unwrap();
    assert_eq!(
        store
            .process_claude_config_dir(
                WIN_PID,
                &[CLAUDE_EXE.into()],
                home.to_str(),
                Some("win32"),
                Some(&tbl)
            )
            .unwrap(),
        None
    );
    fs::write(
        &path,
        json!({ "padding": "x".repeat(16 * 1024) }).to_string(),
    )
    .unwrap();
    assert_eq!(
        store
            .process_claude_config_dir(
                WIN_PID,
                &[CLAUDE_EXE.into()],
                home.to_str(),
                Some("win32"),
                Some(&tbl)
            )
            .unwrap(),
        None
    );
    write_win_record(&second, WIN_PID, WIN_STARTED, json!({}));
    assert_eq!(
        store
            .process_claude_config_dir(
                WIN_PID,
                &[CLAUDE_EXE.into()],
                home.to_str(),
                Some("win32"),
                Some(&[])
            )
            .unwrap(),
        None
    );
}

/// Original: "is not misled by ~/.claude-* names that hold no store"
#[test]
fn win_not_misled_by_non_store_siblings() {
    let (_root, home) = make_win_home();
    fs::write(home.join(".claude-notes"), "a file, not a store").unwrap();
    fs::create_dir(home.join(".claude-empty")).unwrap();
    fs::create_dir_all(home.join(".claude-old").join("sessions")).unwrap();
    let store = ClaudeStore::new(MockRuntime::new("win32"));
    let tbl = win_table();
    assert_eq!(
        store
            .process_claude_config_dir(
                WIN_PID,
                &[CLAUDE_EXE.into()],
                home.to_str(),
                Some("win32"),
                Some(&tbl)
            )
            .unwrap(),
        None
    );
    assert_eq!(
        store
            .process_claude_config_dir(
                WIN_PID,
                &[CLAUDE_EXE.into()],
                home.join("missing").to_str(),
                Some("win32"),
                Some(&tbl)
            )
            .unwrap(),
        None
    );
    let second = home.join(".claude-second");
    write_win_record(&second, WIN_PID, WIN_STARTED, json!({}));
    assert_eq!(
        store
            .process_claude_config_dir(
                WIN_PID,
                &[CLAUDE_EXE.into()],
                home.to_str(),
                Some("win32"),
                Some(&tbl)
            )
            .unwrap(),
        Some(second.to_string_lossy().into_owned())
    );
}

/// Original: "refuses to pick a store when two stores both claim the process, rather than fall back to ~/.claude (#586)"
#[test]
fn win_refuses_ambiguous_two_stores_586() {
    let (_root, home) = make_win_home();
    write_win_record(&home.join(".claude"), WIN_PID, WIN_STARTED, json!({}));
    write_win_record(&home.join(".claude-copy"), WIN_PID, WIN_STARTED, json!({}));
    let store = ClaudeStore::new(MockRuntime::new("win32"));
    let tbl = win_table();
    let err = store
        .process_claude_config_dir(
            WIN_PID,
            &[CLAUDE_EXE.into()],
            home.to_str(),
            Some("win32"),
            Some(&tbl),
        )
        .unwrap_err();
    assert!(matches!(
        err,
        ClaudeStoreError::AmbiguousStore { pid: WIN_PID }
    ));
    fs::remove_dir_all(home.join(".claude-copy")).unwrap();
    assert_eq!(
        store
            .process_claude_config_dir(
                WIN_PID,
                &[CLAUDE_EXE.into()],
                home.to_str(),
                Some("win32"),
                Some(&tbl)
            )
            .unwrap(),
        Some(home.join(".claude").to_string_lossy().into_owned())
    );
}

/// Original: "counts one store reached by two names once, rather than as two that claim the process (#586)"
#[test]
fn win_deduplicates_same_store_via_symlink_586() {
    let (_root, home) = make_win_home();
    let dot = home.join(".claude");
    write_win_record(&dot, WIN_PID, WIN_STARTED, json!({}));
    let link = home.join("claude-link");
    symlink(&dot, &link).unwrap();
    let rt = MockRuntime::new("win32");
    rt.set_env("CLAUDE_CONFIG_DIR", link.to_str());
    let store = ClaudeStore::new(rt);
    assert_eq!(
        store
            .process_claude_config_dir(
                WIN_PID,
                &[CLAUDE_EXE.into()],
                home.to_str(),
                Some("win32"),
                Some(&win_table())
            )
            .unwrap(),
        Some(link.to_string_lossy().into_owned())
    );
}

/// Original: "knows a store without a file id by its spelling without the \\?\ prefix or the drive letter's case (#586)"
#[test]
fn claude_store_key_win32_normalization_586() {
    let store = r"C:\Users\u\.claude";
    for id in [None, Some(FileId { dev: 7, ino: 0 })] {
        assert_eq!(
            claude_store_key(&format!(r"\\?\{store}"), id, PathFlavor::Win32),
            claude_store_key(store, id, PathFlavor::Win32)
        );
        assert_eq!(
            claude_store_key(r"\\?\c:\Users\u\.claude", id, PathFlavor::Win32),
            claude_store_key(store, id, PathFlavor::Win32)
        );
        assert_ne!(
            claude_store_key(r"C:\Users\u\.Claude", id, PathFlavor::Win32),
            claude_store_key(store, id, PathFlavor::Win32)
        );
        assert_ne!(
            claude_store_key(r"C:\Users\u\.claude-Work", id, PathFlavor::Win32),
            claude_store_key(r"C:\Users\u\.claude-work", id, PathFlavor::Win32)
        );
        assert_eq!(
            claude_store_key(r"\\?\UNC\host\share\.claude", id, PathFlavor::Win32),
            claude_store_key(r"\\host\share\.claude", id, PathFlavor::Win32)
        );
        assert_ne!(
            claude_store_key(&format!("{store}-work"), id, PathFlavor::Win32),
            claude_store_key(store, id, PathFlavor::Win32)
        );
    }
    assert_eq!(
        claude_store_key(r"C:\a", Some(FileId { dev: 7, ino: 42 }), PathFlavor::Win32),
        claude_store_key(
            r"\\?\D:\b",
            Some(FileId { dev: 7, ino: 42 }),
            PathFlavor::Win32
        )
    );
}

/// Original: "tells a ~/.claude found by its PID record from an override, and resumes it with none exported"
#[test]
fn win_distinguishes_store_from_override_and_ambiguous() {
    let (_root, home) = make_win_home();
    let dot = home.join(".claude");
    write_win_record(&dot, WIN_PID, WIN_STARTED, json!({}));
    let store = ClaudeStore::new(MockRuntime::new("win32"));
    let tbl = win_table();
    let empty_env: HashMap<String, String> = HashMap::new();
    assert_eq!(
        store.process_claude_source(
            WIN_PID,
            &[CLAUDE_EXE.into()],
            home.to_str(),
            Some("win32"),
            Some(&tbl)
        ),
        ClaudeSource::Store {
            dir: dot.to_string_lossy().into_owned()
        }
    );
    let info = store
        .claude_store_of(
            Some(&ClaudeSource::Store {
                dir: dot.to_string_lossy().into_owned(),
            }),
            home.to_str(),
            &empty_env,
        )
        .unwrap();
    assert_eq!(info.env, None);
    assert_eq!(info.dir, dot.to_string_lossy());

    store.forget_claude_sessions();
    fs::remove_dir_all(&dot).unwrap();
    let second = home.join(".claude-second");
    write_win_record(&second, WIN_PID, WIN_STARTED, json!({}));
    assert_eq!(
        store.process_claude_source(
            WIN_PID,
            &[CLAUDE_EXE.into()],
            home.to_str(),
            Some("win32"),
            Some(&tbl)
        ),
        ClaudeSource::Override {
            dir: second.to_string_lossy().into_owned(),
            project: None
        }
    );
    write_win_record(&home.join(".claude-copy"), WIN_PID, WIN_STARTED, json!({}));
    store.forget_claude_sessions();
    assert_eq!(
        store.process_claude_source(
            WIN_PID,
            &[CLAUDE_EXE.into()],
            home.to_str(),
            Some("win32"),
            Some(&tbl)
        ),
        ClaudeSource::Ambiguous
    );
    assert_eq!(
        store.claude_store_of(Some(&ClaudeSource::Ambiguous), home.to_str(), &empty_env),
        None
    );
}

/// Original: "takes a store only as the one holder of the live record: a copy made while Claude ran proves neither"
#[test]
fn win_claude_record_only_in_checks_uniqueness() {
    let (_root, home) = make_win_home();
    let work = home.join(".claude-work");
    write_win_record(&work, WIN_PID, WIN_STARTED, json!({}));
    let store = ClaudeStore::new(MockRuntime::new("win32"));
    let tbl = win_table();
    assert!(store.claude_record_only_in(
        home.to_str().unwrap(),
        WIN_PID,
        work.to_str().unwrap(),
        Some("win32"),
        Some(&tbl)
    ));
    write_win_record(&home.join(".claude"), WIN_PID, WIN_STARTED, json!({}));
    assert!(!store.claude_record_only_in(
        home.to_str().unwrap(),
        WIN_PID,
        work.to_str().unwrap(),
        Some("win32"),
        Some(&tbl)
    ));
    assert!(!store.claude_record_only_in(
        home.to_str().unwrap(),
        WIN_PID,
        home.join(".claude").to_str().unwrap(),
        Some("win32"),
        Some(&tbl)
    ));
    assert_eq!(
        store.process_claude_source(
            WIN_PID,
            &[CLAUDE_EXE.into()],
            home.to_str(),
            Some("win32"),
            Some(&tbl)
        ),
        ClaudeSource::Ambiguous
    );
}

/// Original: "takes a record that is there but cannot be read for one that may be live, not for none"
#[test]
fn win_unreadable_record_counts_as_ambiguous() {
    if current_process_uid() == Some(0) {
        return;
    }
    let (_root, home) = make_win_home();
    let work = home.join(".claude-work");
    write_win_record(&work, WIN_PID, WIN_STARTED, json!({}));
    write_win_record(&home.join(".claude"), WIN_PID, WIN_STARTED, json!({}));
    let original = home
        .join(".claude")
        .join("sessions")
        .join(format!("{WIN_PID}.json"));
    fs::set_permissions(&original, fs::Permissions::from_mode(0o000)).unwrap();
    let store = ClaudeStore::new(MockRuntime::new("win32"));
    let tbl = win_table();
    let only_in = store.claude_record_only_in(
        home.to_str().unwrap(),
        WIN_PID,
        work.to_str().unwrap(),
        Some("win32"),
        Some(&tbl),
    );
    let src = store.process_claude_source(
        WIN_PID,
        &[CLAUDE_EXE.into()],
        home.to_str(),
        Some("win32"),
        Some(&tbl),
    );
    fs::set_permissions(&original, fs::Permissions::from_mode(0o600)).unwrap();
    assert!(!only_in);
    assert_eq!(src, ClaudeSource::Ambiguous);
}

/// Original: "takes a record that passes lstat and access but fails to read for one that may be live"
#[test]
fn win_symlink_record_counts_as_ambiguous() {
    let (_root, home) = make_win_home();
    let work = home.join(".claude-work");
    write_win_record(&work, WIN_PID, WIN_STARTED, json!({}));
    write_win_record(&home.join("elsewhere"), WIN_PID, WIN_STARTED, json!({}));
    fs::create_dir_all(home.join(".claude").join("sessions")).unwrap();
    symlink(
        home.join("elsewhere")
            .join("sessions")
            .join(format!("{WIN_PID}.json")),
        home.join(".claude")
            .join("sessions")
            .join(format!("{WIN_PID}.json")),
    )
    .unwrap();
    let store = ClaudeStore::new(MockRuntime::new("win32"));
    let tbl = win_table();
    assert!(!store.claude_record_only_in(
        home.to_str().unwrap(),
        WIN_PID,
        work.to_str().unwrap(),
        Some("win32"),
        Some(&tbl)
    ));
    assert_eq!(
        store.process_claude_source(
            WIN_PID,
            &[CLAUDE_EXE.into()],
            home.to_str(),
            Some("win32"),
            Some(&tbl)
        ),
        ClaudeSource::Ambiguous
    );
    assert_eq!(
        store
            .claude_process_session_full(
                home.to_str().unwrap(),
                WIN_PID,
                home.join(".claude").to_str(),
                Some("win32"),
                Some(&tbl),
                ovis_claude_store::UnreadablePolicy::None
            )
            .unwrap(),
        None
    );
}

/// Original: "looks again after a miss, since Claude writes its record as it starts"
#[test]
fn win_retries_immediately_after_miss() {
    let (_root, home) = make_win_home();
    let store = ClaudeStore::new(MockRuntime::new("win32"));
    let tbl = win_table();
    assert_eq!(
        store
            .process_claude_config_dir(
                WIN_PID,
                &[CLAUDE_EXE.into()],
                home.to_str(),
                Some("win32"),
                Some(&tbl)
            )
            .unwrap(),
        None
    );
    let second = home.join(".claude-second");
    write_win_record(&second, WIN_PID, WIN_STARTED, json!({}));
    assert_eq!(
        store
            .process_claude_config_dir(
                WIN_PID,
                &[CLAUDE_EXE.into()],
                home.to_str(),
                Some("win32"),
                Some(&tbl)
            )
            .unwrap(),
        Some(second.to_string_lossy().into_owned())
    );
}

// --- the Claude under a Windows pane's shell ---

const SHELL: i64 = 6100;
const LAUNCHER: i64 = 6200;
const INNER: i64 = 6300;
const BESIDE: i64 = 6500;

fn mk_row(pid: i64, parent: i64, path: &str, cmd: &str, started: i64) -> ProcessRow {
    ProcessRow {
        pid,
        parent,
        path: Some(path.into()),
        command_line: Some(cmd.into()),
        started: Some(started),
    }
}

fn win_chain() -> Vec<ProcessRow> {
    vec![
        mk_row(
            SHELL,
            1,
            r"C:\WINDOWS\System32\WindowsPowerShell\v1.0\powershell.exe",
            "powershell.exe",
            WIN_STARTED - 60_000,
        ),
        mk_row(
            6110,
            SHELL,
            r"C:\WINDOWS\System32\conhost.exe",
            "conhost.exe 0xffffffff",
            WIN_STARTED - 59_000,
        ),
        mk_row(
            LAUNCHER,
            SHELL,
            CLAUDE_EXE,
            &format!("\"{CLAUDE_EXE}\""),
            WIN_STARTED - 1_000,
        ),
        mk_row(
            INNER,
            LAUNCHER,
            CLAUDE_EXE,
            &format!("\"{CLAUDE_EXE}\" --permission-mode auto"),
            WIN_STARTED,
        ),
        mk_row(
            6400,
            INNER,
            r"C:\Program Files\nodejs\node.exe",
            "node.exe mcp-server.js",
            WIN_STARTED + 2_000,
        ),
    ]
}

fn beside_row() -> ProcessRow {
    mk_row(
        BESIDE,
        SHELL,
        CLAUDE_EXE,
        &format!("\"{CLAUDE_EXE}\""),
        WIN_STARTED,
    )
}

fn shell_pids(
    store: &ClaudeStore<MockRuntime>,
    dir: &Path,
    rows: &[ProcessRow],
    shell: i64,
) -> Option<Vec<i64>> {
    store
        .windows_shell_claude(shell, Some(rows), dir.to_str())
        .map(|v| v.into_iter().map(|e| e.pid).collect())
}

/// Original: "takes the child claude.exe holding the PID record, not the launcher its shell started"
#[test]
fn win_shell_takes_child_holding_record() {
    let dir = TempDir::new().unwrap();
    write_win_record(&dir.path().join(".claude"), INNER, WIN_STARTED, json!({}));
    let store = ClaudeStore::new(MockRuntime::new("win32"));
    let chain = win_chain();
    let res = store
        .windows_shell_claude(SHELL, Some(&chain), dir.path().to_str())
        .unwrap();
    assert_eq!(res.len(), 1);
    assert_eq!(res[0].pid, INNER);
    assert_eq!(res[0].argv, vec![CLAUDE_EXE, "--permission-mode", "auto"]);

    let other = TempDir::new().unwrap();
    write_win_record(
        &other.path().join(".claude-work"),
        INNER,
        WIN_STARTED,
        json!({}),
    );
    assert_eq!(
        shell_pids(&store, other.path(), &chain, SHELL),
        Some(vec![INNER])
    );
}

/// Original: "keeps a Claude beside the record's holder that has written none: a `claude attach` client in front writes no record either"
#[test]
fn win_shell_keeps_beside_without_record() {
    let dir = TempDir::new().unwrap();
    write_win_record(&dir.path().join(".claude"), INNER, WIN_STARTED, json!({}));
    let mut rows = win_chain();
    rows.push(beside_row());
    let store = ClaudeStore::new(MockRuntime::new("win32"));
    assert_eq!(
        shell_pids(&store, dir.path(), &rows, SHELL),
        Some(vec![INNER, BESIDE])
    );
    let found = store
        .windows_shell_claude(SHELL, Some(&rows), dir.path().to_str())
        .unwrap();
    let panes: Vec<PaneProcess> = found
        .into_iter()
        .map(|e| PaneProcess {
            pid: e.pid,
            argv: Some(e.argv),
            ..Default::default()
        })
        .collect();
    assert_eq!(
        store.pane_claude_source(&panes, dir.path().to_str(), Some("win32"), Some(&rows)),
        Some(ClaudeSource::Ambiguous)
    );
}

/// Original: "never hands over from a `claude attach` client, nor passes one over below a launcher: it names its session by its job"
#[test]
fn win_shell_respects_attach_clients() {
    let dir = TempDir::new().unwrap();
    let chain = win_chain();
    let attach = mk_row(
        LAUNCHER,
        SHELL,
        CLAUDE_EXE,
        &format!("\"{CLAUDE_EXE}\" attach dc5643bd"),
        WIN_STARTED - 1_000,
    );
    write_win_record(&dir.path().join(".claude"), INNER, WIN_STARTED, json!({}));
    let store = ClaudeStore::new(MockRuntime::new("win32"));
    assert_eq!(
        shell_pids(
            &store,
            dir.path(),
            &[chain[0].clone(), attach, chain[3].clone()],
            SHELL
        ),
        Some(vec![LAUNCHER])
    );
    let mut with_attached = chain;
    with_attached.push(mk_row(
        6700,
        LAUNCHER,
        CLAUDE_EXE,
        &format!("\"{CLAUDE_EXE}\" attach dc5643bd"),
        WIN_STARTED + 1_000,
    ));
    assert_eq!(
        shell_pids(&store, dir.path(), &with_attached, SHELL),
        Some(vec![INNER, 6700])
    );
}

/// Original: "hands over only from a Claude with no record file: one with a torn or leftover record stays, though a Claude below it holds one"
#[test]
fn win_shell_does_not_hand_over_from_torn_or_leftover_record() {
    let nested = mk_row(
        6600,
        6400,
        CLAUDE_EXE,
        &format!("\"{CLAUDE_EXE}\" -p hi"),
        WIN_STARTED + 3_000,
    );
    let mut rows = win_chain();
    rows.push(nested.clone());
    let store = ClaudeStore::new(MockRuntime::new("win32"));
    for left in [
        "{\"pid\":62".to_string(),
        json!({ "pid": INNER, "sessionId": SESSION, "procStart": "1", "kind": "interactive" })
            .to_string(),
    ] {
        let dir = TempDir::new().unwrap();
        write_win_record(
            &dir.path().join(".claude"),
            nested.pid,
            WIN_STARTED + 3_000,
            json!({}),
        );
        fs::write(
            dir.path()
                .join(".claude")
                .join("sessions")
                .join(format!("{INNER}.json")),
            left,
        )
        .unwrap();
        assert_eq!(
            shell_pids(&store, dir.path(), &rows, SHELL),
            Some(vec![INNER])
        );
    }
}

/// Original: "reads the table once, and no store for a lone Claude"
#[test]
fn win_shell_reads_table_once_and_skips_store_for_lone_claude() {
    let dir = TempDir::new().unwrap();
    write_win_record(&dir.path().join(".claude"), INNER, WIN_STARTED, json!({}));
    let store = ClaudeStore::new(MockRuntime::new("win32"));
    let chain = win_chain();
    assert_eq!(
        shell_pids(&store, dir.path(), &chain, SHELL),
        Some(vec![INNER])
    );
    let lone: Vec<ProcessRow> = chain.into_iter().filter(|e| e.pid != INNER).collect();
    assert_eq!(
        shell_pids(&store, dir.path(), &lone, SHELL),
        Some(vec![LAUNCHER])
    );
}

/// Original: "keeps the nearest Claude and any other not started by it while none below it has a record file"
#[test]
fn win_shell_keeps_nearest_when_no_records() {
    let dir = TempDir::new().unwrap();
    let chain = win_chain();
    let mut with_beside = chain.clone();
    with_beside.push(beside_row());
    let store = ClaudeStore::new(MockRuntime::new("win32"));
    assert_eq!(
        shell_pids(&store, dir.path(), &chain, SHELL),
        Some(vec![LAUNCHER])
    );
    assert_eq!(
        shell_pids(&store, dir.path(), &with_beside, SHELL),
        Some(vec![LAUNCHER, BESIDE])
    );
    write_win_record(
        &dir.path().join(".claude"),
        INNER,
        WIN_STARTED - 10_000,
        json!({}),
    );
    assert_eq!(
        shell_pids(&store, dir.path(), &chain, SHELL),
        Some(vec![INNER])
    );
    let p = PaneProcess {
        pid: INNER,
        argv: Some(vec![CLAUDE_EXE.into()]),
        ..Default::default()
    };
    assert_eq!(
        store.pane_claude_source(&[p], dir.path().to_str(), Some("win32"), Some(&chain)),
        Some(ClaudeSource::Unreadable)
    );
}

/// Original: "takes a lone Claude with or without a record, finds none under another shell, and has no answer from an empty table"
#[test]
fn win_shell_lone_other_shell_and_empty_table() {
    let dir = TempDir::new().unwrap();
    let chain = win_chain();
    let lone = vec![
        chain[0].clone(),
        mk_row(
            INNER,
            SHELL,
            CLAUDE_EXE,
            &format!("\"{CLAUDE_EXE}\""),
            WIN_STARTED,
        ),
    ];
    let store = ClaudeStore::new(MockRuntime::new("win32"));
    assert_eq!(
        shell_pids(&store, dir.path(), &lone, SHELL),
        Some(vec![INNER])
    );
    write_win_record(&dir.path().join(".claude"), INNER, WIN_STARTED, json!({}));
    assert_eq!(
        shell_pids(&store, dir.path(), &lone, SHELL),
        Some(vec![INNER])
    );
    assert_eq!(shell_pids(&store, dir.path(), &chain, 99), Some(vec![]));
    assert_eq!(shell_pids(&store, dir.path(), &[], SHELL), None);
}

/// Original: "names both of two Claudes holding records when neither started the other: which session the pane shows cannot be told"
#[test]
fn win_shell_names_both_independent_record_holders() {
    let dir = TempDir::new().unwrap();
    write_win_record(&dir.path().join(".claude"), INNER, WIN_STARTED, json!({}));
    write_win_record(&dir.path().join(".claude"), BESIDE, WIN_STARTED, json!({}));
    let mut rows = win_chain();
    rows.push(beside_row());
    let store = ClaudeStore::new(MockRuntime::new("win32"));
    assert_eq!(
        shell_pids(&store, dir.path(), &rows, SHELL),
        Some(vec![INNER, BESIDE])
    );
    let found = store
        .windows_shell_claude(SHELL, Some(&rows), dir.path().to_str())
        .unwrap();
    let panes: Vec<PaneProcess> = found
        .into_iter()
        .map(|e| PaneProcess {
            pid: e.pid,
            argv: Some(e.argv),
            ..Default::default()
        })
        .collect();
    assert_eq!(
        store.pane_claude_source(&panes, dir.path().to_str(), Some("win32"), Some(&rows)),
        Some(ClaudeSource::Ambiguous)
    );
}

/// Original: "leaves out a Claude the record's holder started, as it leaves out one the nearest Claude started"
#[test]
fn win_shell_excludes_nested_below_record_holder() {
    let dir = TempDir::new().unwrap();
    let nested = mk_row(
        6600,
        6400,
        CLAUDE_EXE,
        &format!("\"{CLAUDE_EXE}\""),
        WIN_STARTED + 3_000,
    );
    write_win_record(&dir.path().join(".claude"), INNER, WIN_STARTED, json!({}));
    write_win_record(
        &dir.path().join(".claude"),
        nested.pid,
        WIN_STARTED + 3_000,
        json!({}),
    );
    let mut rows = win_chain();
    rows.push(nested);
    let store = ClaudeStore::new(MockRuntime::new("win32"));
    assert_eq!(
        shell_pids(&store, dir.path(), &rows, SHELL),
        Some(vec![INNER])
    );
}

/// Original: "asks only Claude processes: a record under another process's number counts for nothing"
#[test]
fn win_shell_ignores_non_claude_records() {
    let dir = TempDir::new().unwrap();
    write_win_record(
        &dir.path().join(".claude"),
        6400,
        WIN_STARTED + 2_000,
        json!({}),
    );
    write_win_record(
        &dir.path().join(".claude"),
        6110,
        WIN_STARTED - 59_000,
        json!({}),
    );
    let chain = win_chain();
    let store = ClaudeStore::new(MockRuntime::new("win32"));
    assert_eq!(
        shell_pids(&store, dir.path(), &chain, SHELL),
        Some(vec![LAUNCHER])
    );
    write_win_record(&dir.path().join(".claude"), INNER, WIN_STARTED, json!({}));
    assert_eq!(
        shell_pids(&store, dir.path(), &chain, SHELL),
        Some(vec![INNER])
    );
}

/// Original: "takes a record that cannot be read, or that two stores hold, for one its process may hold"
#[test]
fn win_shell_counts_unreadable_or_duplicate_record_as_holder() {
    let dir = TempDir::new().unwrap();
    write_win_record(&dir.path().join(".claude"), INNER, WIN_STARTED, json!({}));
    let unreadable = dir
        .path()
        .join(".claude")
        .join("sessions")
        .join(format!("{INNER}.json"));
    let rt = MockRuntime::new("win32");
    rt.set_fail_open(unreadable.to_str().unwrap(), Some(5)); // EIO
    let store = ClaudeStore::new(rt);
    let chain = win_chain();
    let found = store
        .windows_shell_claude(SHELL, Some(&chain), dir.path().to_str())
        .unwrap();
    assert_eq!(found.iter().map(|e| e.pid).collect::<Vec<_>>(), vec![INNER]);
    let panes: Vec<PaneProcess> = found
        .into_iter()
        .map(|e| PaneProcess {
            pid: e.pid,
            argv: Some(e.argv),
            ..Default::default()
        })
        .collect();
    assert_eq!(
        store.pane_claude_source(&panes, dir.path().to_str(), Some("win32"), Some(&chain)),
        Some(ClaudeSource::Ambiguous)
    );

    let copy = TempDir::new().unwrap();
    write_win_record(&copy.path().join(".claude"), INNER, WIN_STARTED, json!({}));
    write_win_record(
        &copy.path().join(".claude-copy"),
        INNER,
        WIN_STARTED,
        json!({}),
    );
    let store2 = ClaudeStore::new(MockRuntime::new("win32"));
    let found2 = store2
        .windows_shell_claude(SHELL, Some(&chain), copy.path().to_str())
        .unwrap();
    assert_eq!(
        found2.iter().map(|e| e.pid).collect::<Vec<_>>(),
        vec![INNER]
    );
    let panes2: Vec<PaneProcess> = found2
        .into_iter()
        .map(|e| PaneProcess {
            pid: e.pid,
            argv: Some(e.argv),
            ..Default::default()
        })
        .collect();
    assert_eq!(
        store2.pane_claude_source(&panes2, copy.path().to_str(), Some("win32"), Some(&chain)),
        Some(ClaudeSource::Ambiguous)
    );
}

// --- claudeSessionTempDir ---

/// Original: "finds the session's folder under the transcript's project"
#[test]
fn claude_session_temp_dir_finds_owned_folder() {
    let uid = current_process_uid().unwrap_or(1000);
    let root = TempDir::new().unwrap();
    let session = "6b93e6b7-7279-449a-b4ab-66e91f7a21d9";
    let transcript = format!("/home/u/.claude/projects/-home-u-project/{session}.jsonl");
    let dir = root
        .path()
        .join(format!("claude-{uid}"))
        .join("-home-u-project")
        .join(session);
    fs::create_dir_all(dir.join("scratchpad")).unwrap();
    let store = ClaudeStore::new(MockRuntime::new("linux"));
    let roots = vec![
        root.path().join("missing").to_string_lossy().into_owned(),
        root.path().to_string_lossy().into_owned(),
    ];
    assert_eq!(
        store.claude_session_temp_dir(&transcript, Some(&roots), Some(uid)),
        Some(dir.to_string_lossy().into_owned())
    );
}

/// Original: "is null without the folder, for another user's base, or for a name that is not a session"
#[test]
fn claude_session_temp_dir_returns_none_when_missing_or_foreign() {
    let uid = current_process_uid().unwrap_or(1000);
    let root = TempDir::new().unwrap();
    let session = "6b93e6b7-7279-449a-b4ab-66e91f7a21d9";
    let transcript = format!("/home/u/.claude/projects/-home-u-project/{session}.jsonl");
    let roots = vec![root.path().to_string_lossy().into_owned()];
    let store = ClaudeStore::new(MockRuntime::new("linux"));
    assert_eq!(
        store.claude_session_temp_dir(&transcript, Some(&roots), Some(uid)),
        None
    );
    fs::create_dir_all(
        root.path()
            .join(format!("claude-{}", uid + 1))
            .join("-home-u-project")
            .join(session),
    )
    .unwrap();
    assert_eq!(
        store.claude_session_temp_dir(&transcript, Some(&roots), Some(uid + 1)),
        None
    );
    assert_eq!(
        store.claude_session_temp_dir(
            "/home/u/.claude/projects/-home-u-project/notes.jsonl",
            Some(&roots),
            Some(uid)
        ),
        None
    );
    assert_eq!(
        store.claude_session_temp_dir(&transcript, Some(&roots), None),
        None
    );
}

// --- hintedClaudeConfigDir ---

/// Original: "takes the store the hinted processes name, and none while a live process's environment cannot be read"
#[test]
fn hinted_claude_config_dir_reads_hint_and_rejects_unreadable_live() {
    let root = TempDir::new().unwrap();
    let store_dir = root.path().join("store");
    fs::create_dir(&store_dir).unwrap();
    let proc_dir = root.path().join("proc");
    let hinted = 4_000_000i64;
    let gone = 4_000_001i64;
    let alive_unread = 4_000_002i64;
    fs::create_dir_all(proc_dir.join(hinted.to_string())).unwrap();
    fs::write(
        proc_dir.join(hinted.to_string()).join("environ"),
        format!(
            "PATH=/usr/bin\0HERDR_AGENT=claude\0CLAUDE_CONFIG_DIR={}\0",
            store_dir.to_str().unwrap()
        ),
    )
    .unwrap();
    let rt = MockRuntime::new("linux");
    rt.set_alive(alive_unread, true);
    let store = ClaudeStore::new(rt);
    let p = proc_dir.to_str();
    assert_eq!(
        store
            .hinted_claude_config_dir(&[Some(hinted), Some(gone)], p)
            .unwrap(),
        Some(store_dir.to_string_lossy().into_owned())
    );
    assert!(matches!(
        store.hinted_claude_config_dir(&[Some(hinted), Some(alive_unread)], p),
        Err(ClaudeStoreError::AmbiguousStore { .. })
    ));
    assert!(matches!(
        store.hinted_claude_config_dir(&[Some(alive_unread)], p),
        Err(ClaudeStoreError::AmbiguousStore { .. })
    ));
    assert_eq!(
        store.hinted_claude_config_dir(&[Some(gone)], p).unwrap(),
        None
    );
}

/// Original: "passes over a same-UID unreadable child of a hinted process, regardless of process order (#5103)"
#[test]
fn hinted_claude_config_dir_skips_same_uid_nondumpable_child_5103() {
    let uid = current_process_uid().unwrap_or(1000);
    let root = TempDir::new().unwrap();
    let store_dir = root.path().join("store");
    fs::create_dir(&store_dir).unwrap();
    let proc_dir = root.path().join("proc");
    let wrapper = 4_000_001i64;
    let bwrap = 4_000_002i64;
    let nono = 4_000_003i64;
    for pid in [wrapper, bwrap] {
        fs::create_dir_all(proc_dir.join(pid.to_string())).unwrap();
        fs::write(
            proc_dir.join(pid.to_string()).join("environ"),
            format!(
                "PATH=/usr/bin\0HERDR_AGENT=claude\0CLAUDE_CONFIG_DIR={}\0",
                store_dir.to_str().unwrap()
            ),
        )
        .unwrap();
    }
    fs::create_dir_all(proc_dir.join(nono.to_string())).unwrap();
    fs::write(
        proc_dir.join(nono.to_string()).join("status"),
        format!("Name:\tnono\nPid:\t{nono}\nPPid:\t{bwrap}\nUid:\t{uid}\t{uid}\t{uid}\t{uid}\n"),
    )
    .unwrap();
    let rt = MockRuntime::new("linux");
    rt.set_alive(nono, true);
    let store = ClaudeStore::new(rt);
    let p = proc_dir.to_str();
    let expected = Some(store_dir.to_string_lossy().into_owned());
    assert_eq!(
        store
            .hinted_claude_config_dir(&[Some(wrapper), Some(bwrap), Some(nono)], p)
            .unwrap(),
        expected
    );
    assert_eq!(
        store
            .hinted_claude_config_dir(&[Some(nono), Some(bwrap), Some(wrapper)], p)
            .unwrap(),
        expected
    );
    assert_eq!(
        store
            .hinted_claude_config_dir(&[Some(nono), Some(bwrap)], p)
            .unwrap(),
        expected
    );

    fs::write(
        proc_dir.join(bwrap.to_string()).join("environ"),
        "PATH=/usr/bin\0HERDR_AGENT=claude\0",
    )
    .unwrap();
    assert_eq!(
        store
            .hinted_claude_config_dir(&[Some(nono), Some(bwrap)], p)
            .unwrap(),
        None
    );
    let hs = store
        .hinted_claude_source(
            &[Some(nono), Some(bwrap)],
            &HintedSourceOptions {
                proc_dir: proc_dir.to_string_lossy().into_owned(),
                require_readable: true,
            },
        )
        .unwrap()
        .unwrap();
    assert_eq!(hs.source, ClaudeSource::Absent);
    assert_eq!(hs.legacy, None);
    assert_eq!(hs.pids, vec![bwrap]);
}

/// Original: "still refuses an unreadable process whose UIDs do not all match or whose PPid is not a read hinted process (#5103)"
#[test]
fn hinted_claude_config_dir_refuses_mismatched_uid_or_ppid_5103() {
    let uid = current_process_uid().unwrap_or(1000);
    let other_uid = if uid == 0 { 1 } else { 0 };
    let root = TempDir::new().unwrap();
    let store_dir = root.path().join("store");
    fs::create_dir(&store_dir).unwrap();
    let proc_dir = root.path().join("proc");
    let hinted = 4_000_010i64;
    let unhinted = 4_000_011i64;
    let nono = 4_000_012i64;
    let other = 4_000_013i64;
    fs::create_dir_all(proc_dir.join(hinted.to_string())).unwrap();
    fs::write(
        proc_dir.join(hinted.to_string()).join("environ"),
        format!(
            "PATH=/usr/bin\0HERDR_AGENT=claude\0CLAUDE_CONFIG_DIR={}\0",
            store_dir.to_str().unwrap()
        ),
    )
    .unwrap();
    fs::create_dir_all(proc_dir.join(unhinted.to_string())).unwrap();
    fs::write(
        proc_dir.join(unhinted.to_string()).join("environ"),
        "PATH=/usr/bin\0",
    )
    .unwrap();
    fs::create_dir_all(proc_dir.join(nono.to_string())).unwrap();
    fs::create_dir_all(proc_dir.join(other.to_string())).unwrap();

    let rt = MockRuntime::new("linux");
    rt.set_alive(nono, true);
    rt.set_alive(other, true);
    let store = ClaudeStore::new(rt);
    let p = proc_dir.to_str();
    let status_path = |pid: i64| proc_dir.join(pid.to_string()).join("status");

    for uids in [
        [other_uid, other_uid, other_uid, other_uid],
        [other_uid, uid, uid, uid],
        [uid, other_uid, uid, uid],
        [uid, uid, other_uid, uid],
        [uid, uid, uid, other_uid],
    ] {
        fs::write(
            status_path(nono),
            format!(
                "Name:\tother\nPPid:\t{hinted}\nUid:\t{}\t{}\t{}\t{}\n",
                uids[0], uids[1], uids[2], uids[3]
            ),
        )
        .unwrap();
        assert!(matches!(
            store.hinted_claude_config_dir(&[Some(hinted), Some(nono)], p),
            Err(ClaudeStoreError::AmbiguousStore { .. })
        ));
    }
    fs::write(
        status_path(nono),
        format!("Name:\tbad\nPPid:\t{hinted}\nUid:\t{uid}\t{uid}\t{uid}\n"),
    )
    .unwrap();
    assert!(matches!(
        store.hinted_claude_config_dir(&[Some(hinted), Some(nono)], p),
        Err(ClaudeStoreError::AmbiguousStore { .. })
    ));
    fs::write(
        status_path(nono),
        format!("Name:\tbad\nUid:\t{uid}\t{uid}\t{uid}\t{uid}\n"),
    )
    .unwrap();
    assert!(matches!(
        store.hinted_claude_config_dir(&[Some(hinted), Some(nono)], p),
        Err(ClaudeStoreError::AmbiguousStore { .. })
    ));

    for ppid in [1i64, unhinted] {
        fs::write(
            status_path(nono),
            format!("Name:\tchild\nPPid:\t{ppid}\nUid:\t{uid}\t{uid}\t{uid}\t{uid}\n"),
        )
        .unwrap();
        assert!(matches!(
            store.hinted_claude_config_dir(&[Some(hinted), Some(unhinted), Some(nono)], p),
            Err(ClaudeStoreError::AmbiguousStore { .. })
        ));
    }

    fs::write(
        status_path(nono),
        format!("Name:\tnono\nPPid:\t{hinted}\nUid:\t{uid}\t{uid}\t{uid}\t{uid}\n"),
    )
    .unwrap();
    fs::write(
        status_path(other),
        format!("Name:\tgrandchild\nPPid:\t{nono}\nUid:\t{uid}\t{uid}\t{uid}\t{uid}\n"),
    )
    .unwrap();
    assert!(matches!(
        store.hinted_claude_config_dir(&[Some(hinted), Some(nono), Some(other)], p),
        Err(ClaudeStoreError::AmbiguousStore { .. })
    ));
    fs::write(status_path(other), format!("Name:\tforeign\nPPid:\t{hinted}\nUid:\t{other_uid}\t{other_uid}\t{other_uid}\t{other_uid}\n")).unwrap();
    assert!(matches!(
        store.hinted_claude_config_dir(&[Some(nono), Some(other), Some(hinted)], p),
        Err(ClaudeStoreError::AmbiguousStore { .. })
    ));
}

// --- claudeRestoredPaste (#3563) ---

const SENT: &str = "first line\nsecond line\nthird line";
const OTHER_SESSION: &str = "0b8e6f0e-8d3f-4c1a-9a53-6c2b7a1d9e43";

fn prompt_line(display: &str, pastes: Vec<Value>, session_id: &str) -> String {
    let mut map = serde_json::Map::new();
    for p in pastes {
        let id = p.get("id").unwrap().to_string();
        map.insert(id, p);
    }
    json!({
        "display": display,
        "pastedContents": Value::Object(map),
        "timestamp": 1_700_000_000_000i64,
        "project": "/p",
        "sessionId": session_id,
    })
    .to_string()
}

fn default_dropped_transcript() -> Vec<Value> {
    vec![
        json!({ "type": "user", "origin": { "kind": "human" }, "message": { "role": "user", "content": "older" } }),
        json!({ "type": "assistant", "message": { "role": "assistant", "content": [] } }),
        json!({ "type": "user", "origin": { "kind": "human" }, "message": { "role": "user", "content": "\n\n<pasted_content id=\"1\">..." }, "sessionId": SESSION }),
        json!({ "type": "attachment" }),
        json!({ "type": "last-prompt", "sessionId": SESSION }),
    ]
}

fn setup_paste_store(
    lines: &[String],
    transcript: &[Value],
) -> (TempDir, ClaudeStore<MockRuntime>, Vec<PaneProcess>) {
    let tmp = TempDir::new().unwrap();
    let dir = tmp.path().join(".claude");
    fs::create_dir_all(dir.join("sessions")).unwrap();
    let pid = 8888i64;
    let rt = MockRuntime::new("linux");
    rt.set_proc_environ(
        pid,
        &format!("CLAUDE_CONFIG_DIR={}\0", dir.to_str().unwrap()),
    );
    rt.set_proc_stat(pid, "55555");
    fs::write(
        dir.join("sessions").join(format!("{pid}.json")),
        json!({ "pid": pid, "sessionId": SESSION, "procStart": "55555", "kind": "interactive" })
            .to_string(),
    )
    .unwrap();
    fs::write(
        dir.join("history.jsonl"),
        lines.iter().map(|l| format!("{l}\n")).collect::<String>(),
    )
    .unwrap();
    fs::create_dir_all(dir.join("projects").join("-p")).unwrap();
    fs::write(
        dir.join("projects")
            .join("-p")
            .join(format!("{SESSION}.jsonl")),
        transcript
            .iter()
            .map(|v| format!("{v}\n"))
            .collect::<String>(),
    )
    .unwrap();
    let procs = vec![PaneProcess {
        pid,
        name: Some("claude".into()),
        ..Default::default()
    }];
    (tmp, ClaudeStore::new(rt), procs)
}

/// Original: "takes the box for the chat's message when the session's last prompt is that paste and Claude put it back under the next number"
#[test]
fn claude_restored_paste_matches_stopped_prompt_3563() {
    let sent_prompt = prompt_line(
        "[Pasted text #1 +2 lines]",
        vec![json!({ "id": 1, "type": "text", "content": SENT })],
        SESSION,
    );
    let lines = vec![
        prompt_line("older", vec![], SESSION),
        sent_prompt,
        prompt_line("another session's prompt", vec![], OTHER_SESSION),
    ];
    let (tmp, store, claude) = setup_paste_store(&lines, &default_dropped_transcript());
    assert!(store.claude_restored_paste(
        &claude,
        "❯ [Pasted text #2 +2 lines]",
        SENT,
        tmp.path().to_str()
    ));
    assert!(store.claude_restored_paste(
        &claude,
        "❯ [Pasted te\n  xt #2 +2 lines]",
        SENT,
        tmp.path().to_str()
    ));
}

/// Original: "reads a long paste Claude keeps in its paste cache by hash"
#[test]
fn claude_restored_paste_reads_paste_cache_by_hash() {
    let lines = vec![prompt_line(
        "[Pasted text #4 +2 lines]",
        vec![json!({ "id": 4, "type": "text", "contentHash": "d1fbcad1748085e5" })],
        SESSION,
    )];
    let (tmp, store, claude) = setup_paste_store(&lines, &default_dropped_transcript());
    let cache = tmp.path().join(".claude").join("paste-cache");
    fs::create_dir(&cache).unwrap();
    fs::write(cache.join("d1fbcad1748085e5.txt"), SENT).unwrap();
    assert!(store.claude_restored_paste(
        &claude,
        "❯ [Pasted text #5 +2 lines]",
        SENT,
        tmp.path().to_str()
    ));
    assert!(!store.claude_restored_paste(
        &claude,
        "❯ [Pasted text #5 +2 lines]",
        &format!("{SENT}!"),
        tmp.path().to_str()
    ));
}

/// Original: "refuses whatever does not tie the box to the chat's own prompt"
#[test]
fn claude_restored_paste_refuses_mismatches() {
    let sent_prompt = prompt_line(
        "[Pasted text #1 +2 lines]",
        vec![json!({ "id": 1, "type": "text", "content": SENT })],
        SESSION,
    );
    let cases = vec![
        (
            vec![sent_prompt.clone()],
            "❯ [Pasted text #3 +2 lines]",
            SENT,
        ),
        (
            vec![sent_prompt.clone()],
            "❯ [Pasted text #1 +2 lines]",
            SENT,
        ),
        (
            vec![sent_prompt.clone()],
            "❯ [Pasted text #2 +5 lines]",
            SENT,
        ),
        (
            vec![sent_prompt.clone()],
            "❯ [Pasted text #2 +2 lines]",
            "something else\nwith\nlines",
        ),
        (
            vec![sent_prompt.clone()],
            "❯ look [Pasted text #2 +2 lines]",
            SENT,
        ),
        (
            vec![
                sent_prompt,
                prompt_line("[Pasted text #2 +2 lines]", vec![], SESSION),
            ],
            "❯ [Pasted text #3 +2 lines]",
            SENT,
        ),
        (
            vec![prompt_line(
                "[Pasted text #1 +2 lines][Pasted text #2 +2 lines]",
                vec![
                    json!({ "id": 1, "type": "text", "content": SENT }),
                    json!({ "id": 2, "type": "text", "content": SENT }),
                ],
                SESSION,
            )],
            "❯ [Pasted text #3 +2 lines]",
            SENT,
        ),
        (
            vec![prompt_line(
                "[Pasted text #1 +2 lines]",
                vec![json!({ "id": 1, "type": "text", "content": SENT })],
                OTHER_SESSION,
            )],
            "❯ [Pasted text #2 +2 lines]",
            SENT,
        ),
        (
            vec![prompt_line(
                "[Pasted text #1 +2 lines]",
                vec![json!({ "id": 1, "type": "text", "contentHash": "../sessions/x" })],
                SESSION,
            )],
            "❯ [Pasted text #2 +2 lines]",
            SENT,
        ),
    ];
    for (lines, box_text, sent) in cases {
        let (tmp, store, claude) = setup_paste_store(&lines, &default_dropped_transcript());
        assert!(!store.claude_restored_paste(&claude, box_text, sent, tmp.path().to_str()));
    }
}

/// Original: "refuses a paste made after the chat's turn was answered, which takes the same next number"
#[test]
fn claude_restored_paste_refuses_answered_or_incomplete_turn() {
    let sent_prompt = prompt_line(
        "[Pasted text #1 +2 lines]",
        vec![json!({ "id": 1, "type": "text", "content": SENT })],
        SESSION,
    );
    let human = json!({ "type": "user", "origin": { "kind": "human" }, "message": { "role": "user", "content": "..." }, "sessionId": SESSION });
    let answered_tx = vec![
        human.clone(),
        json!({ "type": "assistant", "message": { "role": "assistant", "content": [{ "type": "text", "text": "done" }] } }),
        json!({ "type": "last-prompt", "sessionId": SESSION }),
    ];
    let (tmp1, store1, claude1) =
        setup_paste_store(std::slice::from_ref(&sent_prompt), &answered_tx);
    assert!(!store1.claude_restored_paste(
        &claude1,
        "❯ [Pasted text #2 +2 lines]",
        SENT,
        tmp1.path().to_str()
    ));

    let (tmp2, store2, claude2) = setup_paste_store(
        std::slice::from_ref(&sent_prompt),
        std::slice::from_ref(&human),
    );
    let mut f = OpenOptions::new()
        .append(true)
        .open(
            tmp2.path()
                .join(".claude")
                .join("projects")
                .join("-p")
                .join(format!("{SESSION}.jsonl")),
        )
        .unwrap();
    write!(f, "{{\"type\":\"assistant\",\"message\":{{\"role\":\"assi").unwrap();
    assert!(!store2.claude_restored_paste(
        &claude2,
        "❯ [Pasted text #2 +2 lines]",
        SENT,
        tmp2.path().to_str()
    ));

    let (tmp3, store3, claude3) = setup_paste_store(
        std::slice::from_ref(&sent_prompt),
        &default_dropped_transcript(),
    );
    fs::remove_dir_all(tmp3.path().join(".claude").join("projects")).unwrap();
    assert!(!store3.claude_restored_paste(
        &claude3,
        "❯ [Pasted text #2 +2 lines]",
        SENT,
        tmp3.path().to_str()
    ));
}

/// Original: "matches a message with tabs, which Claude keeps as four spaces"
#[test]
fn claude_restored_paste_expands_tabs_to_four_spaces() {
    let lines = vec![prompt_line(
        "[Pasted text #1 +2 lines]",
        vec![json!({ "id": 1, "type": "text", "content": "if x:\n    y\nz" })],
        SESSION,
    )];
    let (tmp, store, claude) = setup_paste_store(&lines, &default_dropped_transcript());
    assert!(store.claude_restored_paste(
        &claude,
        "❯ [Pasted text #2 +2 lines]",
        "if x:\n\ty\nz",
        tmp.path().to_str()
    ));
}

/// Original: "refuses without the one Claude process whose record names the session"
#[test]
fn claude_restored_paste_requires_single_claude_with_record() {
    let sent_prompt = prompt_line(
        "[Pasted text #1 +2 lines]",
        vec![json!({ "id": 1, "type": "text", "content": SENT })],
        SESSION,
    );
    let (tmp, store, claude) = setup_paste_store(&[sent_prompt], &default_dropped_transcript());
    let mut bash = claude[0].clone();
    bash.name = Some("bash".into());
    assert!(!store.claude_restored_paste(
        &[bash],
        "❯ [Pasted text #2 +2 lines]",
        SENT,
        tmp.path().to_str()
    ));
    assert!(!store.claude_restored_paste(
        &[claude[0].clone(), claude[0].clone()],
        "❯ [Pasted text #2 +2 lines]",
        SENT,
        tmp.path().to_str()
    ));
    fs::remove_dir_all(tmp.path().join(".claude").join("sessions")).unwrap();
    assert!(!store.claude_restored_paste(
        &claude,
        "❯ [Pasted text #2 +2 lines]",
        SENT,
        tmp.path().to_str()
    ));
}

// --- claudeForegroundWaiting & jobClaude ---

#[test]
fn claude_foreground_waiting_and_job_claude() {
    let tmp = TempDir::new().unwrap();
    let dir = tmp.path().join(".claude");
    fs::create_dir_all(dir.join("sessions")).unwrap();
    let rt = MockRuntime::new("linux");
    rt.set_proc_environ(
        900,
        &format!("CLAUDE_CONFIG_DIR={}\0", dir.to_str().unwrap()),
    );
    rt.set_proc_stat(900, "777");
    fs::write(
        dir.join("sessions").join("900.json"),
        json!({ "pid": 900, "sessionId": SESSION, "procStart": "777", "kind": "interactive", "status": "waiting", "waitingFor": "permission prompt" }).to_string(),
    ).unwrap();
    rt.job_processes.lock().unwrap().insert(
        50,
        vec![
            JobProcess {
                pid: 51,
                name: "sh".into(),
                argv: vec!["sh".into()],
            },
            JobProcess {
                pid: 52,
                name: "claude".into(),
                argv: vec!["claude".into()],
            },
        ],
    );
    let store = ClaudeStore::new(rt);
    let p = PaneProcess {
        pid: 900,
        name: Some("claude".into()),
        ..Default::default()
    };
    assert_eq!(
        store
            .claude_foreground_waiting(&[p], tmp.path().to_str())
            .as_deref(),
        Some("permission prompt")
    );
    assert_eq!(store.job_claude(50).unwrap().len(), 1);
    assert_eq!(store.job_claude(50).unwrap()[0].pid, 52);
    assert_eq!(store.job_claude(99), None);
}
