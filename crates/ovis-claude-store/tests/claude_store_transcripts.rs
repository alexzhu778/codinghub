//! 1:1 port of `server/claude-store.test.ts` (Part 2: `claudeTranscriptFile`, `/resume`,
//! `/branch (#2020)`, pane-started Claude `(#3260)`, `CLAUDE_CONFIG_DIR`, process/launch sources).

mod common;

use std::collections::{HashMap, HashSet};
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::os::unix::fs::{MetadataExt, PermissionsExt, symlink};
use std::path::{Path, PathBuf};

use common::MockRuntime;
use ovis_claude_store::{
    ClaudeLaunchEnv, ClaudeSource, ClaudeStore, PaneProcess, claude_project_dir,
    config_dir_in_ps_line, current_process_uid, proc_args_environment,
};
use serde_json::json;
use tempfile::TempDir;

const SESSION: &str = "0b8e6f0e-8d3f-4c1a-9a53-6c2b7a1d9e42";
const PARKED: &str = "e4159264-2222-4222-8222-222222222222";
const BG: &str = "8b80137e-f8fe-4aaa-8bbb-cccccccccccc";
const BRANCH: &str = "09512ed9-5df9-4105-954e-6597a3119b75";
const DEEPER: &str = "55555555-5555-4555-8555-555555555555";
const OTHER: &str = "66666666-6666-4666-8666-666666666666";
const OWN: &str = "0c4d2a6e-3b1f-4e8a-9d27-5f6a7b8c9d01";
const CHILD: &str = "1d5e3b7f-4c2a-4f9b-8e38-6a7b8c9d0e12";

fn make_home() -> (TempDir, PathBuf) {
    let tmp = TempDir::new().unwrap();
    let projects = tmp.path().join(".claude").join("projects");
    fs::create_dir_all(&projects).unwrap();
    (tmp, projects)
}

fn write_transcript(projects: &Path, project: &str, id: &str) -> String {
    let dir = projects.join(project);
    fs::create_dir_all(&dir).unwrap();
    let p = dir.join(format!("{id}.jsonl"));
    fs::write(&p, "{}\n").unwrap();
    p.to_string_lossy().into_owned()
}

fn write_resumed_bg(folder: &Path, job_id: &str) -> String {
    let original = folder.join(format!("{SESSION}.jsonl"));
    let lines = [
        json!({ "type": "user", "message": { "content": "/resume" } }).to_string(),
        json!({ "type": "user", "message": { "content": format!("<local-command-stdout>Opening \"title\", running in the background ({job_id})</local-command-stdout>") } }).to_string(),
        json!({ "type": "continued-in", "sessionId": SESSION, "continuedInSessionId": PARKED }).to_string(),
    ];
    fs::write(&original, lines.join("\n")).unwrap();
    original.to_string_lossy().into_owned()
}

fn write_branched(folder: &Path, id: &str, from: Option<&str>, prompt: &str) -> String {
    fs::create_dir_all(folder).unwrap();
    let path = folder.join(format!("{id}.jsonl"));
    let mut e1 = json!({
        "parentUuid": null,
        "type": "user",
        "message": { "role": "user", "content": prompt },
        "uuid": "e92def5e-231f-4b62-9766-8c9c44012d9b",
        "sessionId": id,
    });
    let mut e2 = json!({
        "type": "assistant",
        "message": { "content": [{ "type": "text", "text": "ALPHA" }] },
        "sessionId": id,
    });
    if let Some(parent) = from {
        let ff =
            json!({ "sessionId": parent, "messageUuid": "e92def5e-231f-4b62-9766-8c9c44012d9b" });
        e1.as_object_mut()
            .unwrap()
            .insert("forkedFrom".into(), ff.clone());
        e2.as_object_mut().unwrap().insert("forkedFrom".into(), ff);
    }
    let e3 = json!({ "type": "system", "subtype": "local_command", "content": "<local-command-stdout>Branched conversation.</local-command-stdout>", "sessionId": id });
    let e4 = json!({ "type": "user", "message": { "content": "Reply with exactly the word BRAVO" }, "sessionId": id });
    fs::write(&path, format!("{e1}\n{e2}\n{e3}\n{e4}\n")).unwrap();
    path.to_string_lossy().into_owned()
}

fn write_entrypoint_transcript(folder: &Path, id: &str, entrypoint: &str) -> String {
    fs::create_dir_all(folder).unwrap();
    let path = folder.join(format!("{id}.jsonl"));
    let e1 = json!({ "type": "user", "message": { "role": "user", "content": "Reply OK" }, "sessionId": id, "entrypoint": entrypoint });
    let e2 = json!({ "type": "assistant", "message": { "content": [{ "type": "text", "text": "OK" }] }, "sessionId": id, "entrypoint": entrypoint });
    fs::write(&path, format!("{e1}\n{e2}\n")).unwrap();
    path.to_string_lossy().into_owned()
}

// --- claudeTranscriptFile ---

/// Original: "finds a session under a cwd with a dot, an underscore, a space or Korean"
#[test]
fn transcript_finds_session_under_special_cwds() {
    for cwd in [
        "/w/example.com",
        "/w/my_project",
        "/w/My Project",
        "/w/문서/app",
        "/w/.dotfiles",
    ] {
        let (tmp, projects) = make_home();
        let path = write_transcript(&projects, &claude_project_dir(cwd), SESSION);
        let store = ClaudeStore::new(MockRuntime::new("linux"));
        assert_eq!(
            store
                .claude_transcript_file(
                    tmp.path().to_str().unwrap(),
                    SESSION,
                    &[Some(cwd)],
                    None,
                    None,
                    None,
                    None
                )
                .unwrap(),
            Some(path)
        );
    }
}

/// Original: "records the exact identity of the transcript whose tail it read, for the file it returns (#3402)"
#[test]
fn transcript_records_exact_proof_identity_3402() {
    let (tmp, projects) = make_home();
    let path = write_transcript(&projects, &claude_project_dir("/w/project"), SESSION);
    let store = ClaudeStore::new(MockRuntime::new("linux"));
    let mut proofs = HashMap::new();
    assert_eq!(
        store
            .claude_transcript_file(
                tmp.path().to_str().unwrap(),
                SESSION,
                &[Some("/w/project")],
                None,
                None,
                Some(&mut proofs),
                None
            )
            .unwrap(),
        Some(path.clone())
    );
    let meta = fs::metadata(&path).unwrap();
    assert_eq!(
        proofs.get(&path).map(String::as_str),
        Some(format!("{}:{}", meta.dev(), meta.ino()).as_str())
    );
}

/// Original: "tries each cwd in turn, then finds the session in whichever project holds it"
#[test]
fn transcript_tries_each_cwd_then_scans_projects() {
    let (tmp, projects) = make_home();
    let home = tmp.path().to_str().unwrap();
    let started = write_transcript(&projects, &claude_project_dir("/w/started-here"), SESSION);
    let store = ClaudeStore::new(MockRuntime::new("linux"));
    assert_eq!(
        store
            .claude_transcript_file(
                home,
                SESSION,
                &[Some("/w/moved-on"), None, Some("/w/started-here")],
                None,
                None,
                None,
                None
            )
            .unwrap(),
        Some(started)
    );
    fs::rename(
        projects.join(claude_project_dir("/w/started-here")),
        projects.join("-some-other-name"),
    )
    .unwrap();
    let moved = projects
        .join("-some-other-name")
        .join(format!("{SESSION}.jsonl"))
        .to_string_lossy()
        .into_owned();
    assert_eq!(
        store
            .claude_transcript_file(
                home,
                SESSION,
                &[Some("/w/moved-on")],
                None,
                None,
                None,
                None
            )
            .unwrap(),
        Some(moved)
    );
    fs::remove_dir_all(projects.join("-some-other-name")).unwrap();
    assert_eq!(
        store
            .claude_transcript_file(
                home,
                SESSION,
                &[Some("/w/moved-on")],
                None,
                None,
                None,
                None
            )
            .unwrap(),
        None
    );
}

/// Original: "keeps a session found by a scan to the store it was found in"
#[test]
fn transcript_scan_cache_is_scoped_to_store() {
    let (first, first_projects) = make_home();
    let (second, _) = make_home();
    let path = write_transcript(&first_projects, "-elsewhere", SESSION);
    let store = ClaudeStore::new(MockRuntime::new("linux"));
    assert_eq!(
        store
            .claude_transcript_file(
                first.path().to_str().unwrap(),
                SESSION,
                &[Some("/w/project")],
                None,
                None,
                None,
                None
            )
            .unwrap(),
        Some(path)
    );
    assert_eq!(
        store
            .claude_transcript_file(
                second.path().to_str().unwrap(),
                SESSION,
                &[Some("/w/project")],
                None,
                None,
                None,
                None
            )
            .unwrap(),
        None
    );
}

/// Original: "reports a store it cannot read instead of calling the transcript missing"
#[test]
fn transcript_reports_unreadable_store_error() {
    if current_process_uid() == Some(0) {
        return;
    }
    let (tmp, projects) = make_home();
    let home = tmp.path().to_str().unwrap();
    let store = ClaudeStore::new(MockRuntime::new("linux"));
    fs::set_permissions(&projects, fs::Permissions::from_mode(0o000)).unwrap();
    let res = store.claude_transcript_file(home, SESSION, &[], None, None, None, None);
    fs::set_permissions(&projects, fs::Permissions::from_mode(0o700)).unwrap();
    assert!(res.is_err());

    let hit = write_transcript(&projects, "-readable", SESSION);
    let locked = projects.join("-locked");
    fs::create_dir(&locked).unwrap();
    fs::set_permissions(&locked, fs::Permissions::from_mode(0o000)).unwrap();
    let res2 = store.claude_transcript_file(home, SESSION, &[], None, None, None, None);
    fs::set_permissions(&locked, fs::Permissions::from_mode(0o700)).unwrap();
    assert_eq!(res2.unwrap(), Some(hit.clone()));

    store.forget_claude_sessions();
    fs::remove_file(&hit).unwrap();
    fs::set_permissions(&locked, fs::Permissions::from_mode(0o000)).unwrap();
    let res3 = store.claude_transcript_file(home, SESSION, &[], None, None, None, None);
    fs::set_permissions(&locked, fs::Permissions::from_mode(0o700)).unwrap();
    assert!(res3.is_err());
}

/// Original: "answers null without a projects store or a file for the session"
#[test]
fn transcript_returns_none_when_missing() {
    let (tmp, _) = make_home();
    let store = ClaudeStore::new(MockRuntime::new("linux"));
    assert_eq!(
        store
            .claude_transcript_file(
                tmp.path().to_str().unwrap(),
                SESSION,
                &[Some("/w/project")],
                None,
                None,
                None,
                None
            )
            .unwrap(),
        None
    );
    assert_eq!(
        store
            .claude_transcript_file(
                tmp.path().join("missing").to_str().unwrap(),
                SESSION,
                &[Some("/w/project")],
                None,
                None,
                None,
                None
            )
            .unwrap(),
        None
    );
}

/// Original: "follows Claude's continued-in chain to the active transcript"
#[test]
fn transcript_follows_continued_in_chain() {
    let (tmp, projects) = make_home();
    let folder = projects.join(claude_project_dir("/w/project"));
    fs::create_dir_all(&folder).unwrap();
    let continued = "11111111-1111-4111-8111-111111111111";
    let active_id = "22222222-2222-4222-8222-222222222222";
    fs::write(
        folder.join(format!("{SESSION}.jsonl")),
        format!(
            "{}\n{}",
            json!({ "type": "last-prompt", "sessionId": SESSION }),
            json!({ "type": "continued-in", "sessionId": SESSION, "continuedInSessionId": continued })
        ),
    ).unwrap();
    fs::write(
        folder.join(format!("{continued}.jsonl")),
        json!({ "type": "continued-in", "sessionId": continued, "continuedInSessionId": active_id }).to_string(),
    ).unwrap();
    let active = folder.join(format!("{active_id}.jsonl"));
    fs::write(
        &active,
        format!(
            "{}\n{}",
            json!({ "type": "user", "message": { "content": "Prompt after continue" } }),
            json!({ "type": "assistant", "message": { "content": [{ "type": "text", "text": "Answer after continue" }] } })
        ),
    ).unwrap();
    let store = ClaudeStore::new(MockRuntime::new("linux"));
    assert_eq!(
        store
            .claude_transcript_file(
                tmp.path().to_str().unwrap(),
                SESSION,
                &[Some("/w/project")],
                None,
                None,
                None,
                None
            )
            .unwrap(),
        Some(active.to_string_lossy().into_owned())
    );
}

/// Original: "keeps a transcript whose continued-in record is followed by newer turns, or names no file"
#[test]
fn transcript_keeps_original_when_newer_turn_or_missing_target() {
    let (tmp, projects) = make_home();
    let folder = projects.join(claude_project_dir("/w/project"));
    fs::create_dir_all(&folder).unwrap();
    let other = "33333333-3333-4333-8333-333333333333";
    let missing = "44444444-4444-4444-8444-444444444444";
    fs::write(
        folder.join(format!("{other}.jsonl")),
        json!({ "type": "user", "message": { "content": "old" } }).to_string(),
    )
    .unwrap();
    let original = folder.join(format!("{SESSION}.jsonl"));
    let orig_str = original.to_string_lossy().into_owned();
    let store = ClaudeStore::new(MockRuntime::new("linux"));
    let home = tmp.path().to_str().unwrap();

    fs::write(
        &original,
        format!(
            "{}\n{}",
            json!({ "type": "continued-in", "sessionId": SESSION, "continuedInSessionId": other }),
            json!({ "type": "user", "message": { "content": "Newer prompt" } })
        ),
    )
    .unwrap();
    assert_eq!(
        store
            .claude_transcript_file(home, SESSION, &[Some("/w/project")], None, None, None, None)
            .unwrap(),
        Some(orig_str.clone())
    );

    let escaped = json!({ "type": "user", "message": { "content": "Newer prompt" } })
        .to_string()
        .replace("\"type\"", "\"\\u0074ype\"");
    fs::write(
        &original,
        format!(
            "{}\n{escaped}",
            json!({ "type": "continued-in", "sessionId": SESSION, "continuedInSessionId": other })
        ),
    )
    .unwrap();
    assert_eq!(
        store
            .claude_transcript_file(home, SESSION, &[Some("/w/project")], None, None, None, None)
            .unwrap(),
        Some(orig_str.clone())
    );

    fs::write(
        &original,
        json!({ "type": "continued-in", "sessionId": SESSION, "continuedInSessionId": missing })
            .to_string(),
    )
    .unwrap();
    assert_eq!(
        store
            .claude_transcript_file(home, SESSION, &[Some("/w/project")], None, None, None, None)
            .unwrap(),
        Some(orig_str)
    );
}

// --- a /resume of a background session ---

/// Original: "follows the output's job id to that job's transcript (regression: fails on main)"
#[test]
fn transcript_resume_bg_follows_job_transcript() {
    let (tmp, projects) = make_home();
    let folder = projects.join(claude_project_dir("/w/project"));
    fs::create_dir_all(&folder).unwrap();
    let original = write_resumed_bg(&folder, "8b80137e");
    let job = folder.join(format!("{BG}.jsonl"));
    fs::write(
        &job,
        json!({ "type": "user", "message": { "content": "real conversation prompt" } }).to_string(),
    )
    .unwrap();
    let store = ClaudeStore::new(MockRuntime::new("linux"));
    let home = tmp.path().to_str().unwrap();
    assert_eq!(
        store
            .claude_transcript_file(home, SESSION, &[Some("/w/project")], None, None, None, None)
            .unwrap(),
        Some(job.to_string_lossy().into_owned())
    );
    let spaced = fs::read_to_string(&original)
        .unwrap()
        .replace("\":", "\": ");
    fs::write(&original, spaced).unwrap();
    assert_eq!(
        store
            .claude_transcript_file(home, SESSION, &[Some("/w/project")], None, None, None, None)
            .unwrap(),
        Some(job.to_string_lossy().into_owned())
    );
}

/// Original: "keeps the named transcript when no file, or more than one, matches the job id (control)"
#[test]
fn transcript_resume_bg_requires_unique_match() {
    let (tmp, projects) = make_home();
    let folder = projects.join(claude_project_dir("/w/project"));
    fs::create_dir_all(&folder).unwrap();
    let original = write_resumed_bg(&folder, "8b80137e");
    let store = ClaudeStore::new(MockRuntime::new("linux"));
    let home = tmp.path().to_str().unwrap();
    assert_eq!(
        store
            .claude_transcript_file(home, SESSION, &[Some("/w/project")], None, None, None, None)
            .unwrap(),
        Some(original.clone())
    );
    fs::write(folder.join(format!("{BG}.jsonl")), "{}").unwrap();
    fs::write(
        folder.join("8b80137e-0000-4000-8000-000000000000.jsonl"),
        "{}",
    )
    .unwrap();
    assert_eq!(
        store
            .claude_transcript_file(home, SESSION, &[Some("/w/project")], None, None, None, None)
            .unwrap(),
        Some(original)
    );
}

/// Original: "ignores an earlier /resume's job id when the active continuation has no job output (regression)"
#[test]
fn transcript_resume_bg_ignores_stale_job_output() {
    let (tmp, projects) = make_home();
    let folder = projects.join(claude_project_dir("/w/project"));
    fs::create_dir_all(&folder).unwrap();
    let original = folder.join(format!("{SESSION}.jsonl"));
    let lines = [
        json!({ "type": "user", "message": { "content": "<local-command-stdout>Opening, running in the background (8b80137e)</local-command-stdout>" } }).to_string(),
        json!({ "type": "continued-in", "sessionId": SESSION, "continuedInSessionId": PARKED }).to_string(),
        json!({ "type": "continued-in", "sessionId": SESSION, "continuedInSessionId": PARKED }).to_string(),
    ];
    fs::write(&original, lines.join("\n")).unwrap();
    fs::write(
        folder.join(format!("{BG}.jsonl")),
        json!({ "type": "user", "message": { "content": "earlier job" } }).to_string(),
    )
    .unwrap();
    let store = ClaudeStore::new(MockRuntime::new("linux"));
    assert_eq!(
        store
            .claude_transcript_file(
                tmp.path().to_str().unwrap(),
                SESSION,
                &[Some("/w/project")],
                None,
                None,
                None,
                None
            )
            .unwrap(),
        Some(original.to_string_lossy().into_owned())
    );
}

/// Original: "checks the job's state.json when it names a transcript (regression: fails on main; mismatch is a control)"
#[test]
fn transcript_resume_bg_checks_state_link_scan_path() {
    let (tmp, projects) = make_home();
    let folder = projects.join(claude_project_dir("/w/project"));
    fs::create_dir_all(&folder).unwrap();
    let original = write_resumed_bg(&folder, "8b80137e");
    let job = folder.join(format!("{BG}.jsonl"));
    let job_str = job.to_string_lossy().into_owned();
    fs::write(&job, "{}").unwrap();
    let state_dir = tmp.path().join(".claude").join("jobs").join("8b80137e");
    fs::create_dir_all(&state_dir).unwrap();
    fs::write(
        state_dir.join("state.json"),
        json!({ "linkScanPath": folder.join("other.jsonl").to_str().unwrap() }).to_string(),
    )
    .unwrap();
    let store = ClaudeStore::new(MockRuntime::new("linux"));
    let home = tmp.path().to_str().unwrap();
    assert_eq!(
        store
            .claude_transcript_file(home, SESSION, &[Some("/w/project")], None, None, None, None)
            .unwrap(),
        Some(original)
    );
    fs::write(
        state_dir.join("state.json"),
        json!({ "linkScanPath": job_str }).to_string(),
    )
    .unwrap();
    assert_eq!(
        store
            .claude_transcript_file(home, SESSION, &[Some("/w/project")], None, None, None, None)
            .unwrap(),
        Some(job_str)
    );
}

/// Original: "reads the job's state bounded, and no FIFO in its place, without blocking (#1876)"
#[test]
fn transcript_resume_bg_bounded_state_no_fifo_1876() {
    let (tmp, projects) = make_home();
    let folder = projects.join(claude_project_dir("/w/project"));
    fs::create_dir_all(&folder).unwrap();
    let original = write_resumed_bg(&folder, "8b80137e");
    let job = folder.join(format!("{BG}.jsonl"));
    fs::write(&job, "{}").unwrap();
    let state_dir = tmp.path().join(".claude").join("jobs").join("8b80137e");
    fs::create_dir_all(&state_dir).unwrap();
    let state_file = state_dir.join("state.json");
    fs::write(
        &state_file,
        json!({ "linkScanPath": job.to_str().unwrap(), "output": "x".repeat(256 * 1024) })
            .to_string(),
    )
    .unwrap();
    let store = ClaudeStore::new(MockRuntime::new("linux"));
    let home = tmp.path().to_str().unwrap();
    assert_eq!(
        store
            .claude_transcript_file(home, SESSION, &[Some("/w/project")], None, None, None, None)
            .unwrap(),
        Some(original.clone())
    );
    store
        .runtime()
        .set_fifo_path(state_file.to_str().unwrap(), true);
    assert_eq!(
        store
            .claude_transcript_file(home, SESSION, &[Some("/w/project")], None, None, None, None)
            .unwrap(),
        Some(original)
    );
}

// --- a /branch (#2020) ---

/// Original: "takes the branch the process's PID record names over the session it was copied from (regression: fails on main)"
#[test]
fn transcript_branch_follows_live_branch_2020() {
    let (tmp, projects) = make_home();
    let folder = projects.join(claude_project_dir("/w/project"));
    write_branched(&folder, SESSION, None, "ALPHA");
    let branch = write_branched(&folder, BRANCH, Some(SESSION), "ALPHA");
    let store = ClaudeStore::new(MockRuntime::new("linux"));
    let home = tmp.path().to_str().unwrap();
    let cfg = tmp.path().join(".claude").to_string_lossy().into_owned();
    assert_eq!(
        store
            .claude_transcript_file(
                home,
                SESSION,
                &[Some("/w/project")],
                Some(&cfg),
                Some(BRANCH),
                None,
                None
            )
            .unwrap(),
        Some(branch)
    );
    let deeper = write_branched(&folder, DEEPER, Some(BRANCH), "ALPHA");
    assert_eq!(
        store
            .claude_transcript_file(
                home,
                SESSION,
                &[Some("/w/project")],
                Some(&cfg),
                Some(DEEPER),
                None,
                None
            )
            .unwrap(),
        Some(deeper)
    );
}

/// Original: "gives a branch it follows no proof, while the session it was copied from keeps its own (#3402)"
#[test]
fn transcript_branch_carries_no_proof_3402() {
    let (tmp, projects) = make_home();
    let folder = projects.join(claude_project_dir("/w/project"));
    let original = write_branched(&folder, SESSION, None, "ALPHA");
    let store = ClaudeStore::new(MockRuntime::new("linux"));
    let home = tmp.path().to_str().unwrap();
    let cfg = tmp.path().join(".claude").to_string_lossy().into_owned();
    let mut plain = HashMap::new();
    assert_eq!(
        store
            .claude_transcript_file(
                home,
                SESSION,
                &[Some("/w/project")],
                Some(&cfg),
                None,
                Some(&mut plain),
                None
            )
            .unwrap(),
        Some(original.clone())
    );
    assert!(plain.contains_key(&original));
    let branch = write_branched(&folder, BRANCH, Some(SESSION), "ALPHA");
    let mut proofs = HashMap::new();
    assert_eq!(
        store
            .claude_transcript_file(
                home,
                SESSION,
                &[Some("/w/project")],
                Some(&cfg),
                Some(BRANCH),
                Some(&mut proofs),
                None
            )
            .unwrap(),
        Some(branch.clone())
    );
    assert!(!proofs.contains_key(&branch));
}

/// Original: "keeps the reported session when the live one is no branch of it (control)"
#[test]
fn transcript_branch_keeps_reported_when_not_a_branch() {
    let (tmp, projects) = make_home();
    let folder = projects.join(claude_project_dir("/w/project"));
    let original = write_branched(&folder, SESSION, None, "ALPHA");
    let store = ClaudeStore::new(MockRuntime::new("linux"));
    let home = tmp.path().to_str().unwrap();
    let cfg = tmp.path().join(".claude").to_string_lossy().into_owned();
    assert_eq!(
        store
            .claude_transcript_file(
                home,
                SESSION,
                &[Some("/w/project")],
                Some(&cfg),
                Some(SESSION),
                None,
                None
            )
            .unwrap(),
        Some(original.clone())
    );
    assert_eq!(
        store
            .claude_transcript_file(
                home,
                SESSION,
                &[Some("/w/project")],
                Some(&cfg),
                None,
                None,
                None
            )
            .unwrap(),
        Some(original.clone())
    );
    write_branched(&folder, OTHER, None, "ALPHA");
    assert_eq!(
        store
            .claude_transcript_file(
                home,
                SESSION,
                &[Some("/w/project")],
                Some(&cfg),
                Some(OTHER),
                None,
                None
            )
            .unwrap(),
        Some(original.clone())
    );
    write_branched(&folder, BRANCH, Some(OTHER), "ALPHA");
    assert_eq!(
        store
            .claude_transcript_file(
                home,
                SESSION,
                &[Some("/w/project")],
                Some(&cfg),
                Some(BRANCH),
                None,
                None
            )
            .unwrap(),
        Some(original.clone())
    );
    write_branched(&projects.join("-elsewhere"), DEEPER, Some(SESSION), "ALPHA");
    assert_eq!(
        store
            .claude_transcript_file(
                home,
                SESSION,
                &[Some("/w/project")],
                Some(&cfg),
                Some(DEEPER),
                None,
                None
            )
            .unwrap(),
        Some(original.clone())
    );
    assert_eq!(
        store
            .claude_transcript_file(
                home,
                SESSION,
                &[Some("/w/project")],
                Some(&cfg),
                Some("77777777-7777-4777-8777-777777777777"),
                None,
                None
            )
            .unwrap(),
        Some(original)
    );
}

/// Original: "keeps the reported transcript when an unreadable project sits beside a live session with no file (regression)"
#[test]
fn transcript_branch_keeps_reported_beside_locked_project() {
    if current_process_uid() == Some(0) {
        return;
    }
    let (tmp, projects) = make_home();
    let folder = projects.join(claude_project_dir("/w/project"));
    let original = write_branched(&folder, SESSION, None, "ALPHA");
    let locked = projects.join("-locked");
    fs::create_dir(&locked).unwrap();
    fs::set_permissions(&locked, fs::Permissions::from_mode(0o000)).unwrap();
    let store = ClaudeStore::new(MockRuntime::new("linux"));
    let home = tmp.path().to_str().unwrap();
    let cfg = tmp.path().join(".claude").to_string_lossy().into_owned();
    let res = store.claude_transcript_file(
        home,
        SESSION,
        &[Some("/w/project")],
        Some(&cfg),
        Some("77777777-7777-4777-8777-777777777777"),
        None,
        None,
    );
    fs::set_permissions(&locked, fs::Permissions::from_mode(0o700)).unwrap();
    assert_eq!(res.unwrap(), Some(original));
}

/// Original: "follows the very branch file it checked, not the same id in a project a cwd names first (#2118)"
#[test]
fn transcript_branch_follows_exact_checked_file_2118() {
    let (tmp, projects) = make_home();
    let folder = projects.join(claude_project_dir("/w/project"));
    write_branched(&folder, SESSION, None, "ALPHA");
    let branch = write_branched(&folder, BRANCH, Some(SESSION), "ALPHA");
    write_branched(
        &projects.join(claude_project_dir("/w/first")),
        BRANCH,
        None,
        "ALPHA",
    );
    let store = ClaudeStore::new(MockRuntime::new("linux"));
    let home = tmp.path().to_str().unwrap();
    let cfg = tmp.path().join(".claude").to_string_lossy().into_owned();
    assert_eq!(
        store
            .claude_transcript_file(
                home,
                SESSION,
                &[Some("/w/first"), Some("/w/project")],
                Some(&cfg),
                Some(BRANCH),
                None,
                None
            )
            .unwrap(),
        Some(branch)
    );
}

/// Original: "follows a branch's continuation beside it, not the same id in a project a cwd names first (#2130)"
#[test]
fn transcript_branch_follows_continuation_beside_it_2130() {
    let (tmp, projects) = make_home();
    let folder = projects.join(claude_project_dir("/w/project"));
    let continued = "88888888-8888-4888-8888-888888888888";
    write_branched(&folder, SESSION, None, "ALPHA");
    let branch = write_branched(&folder, BRANCH, Some(SESSION), "ALPHA");
    let mut f = OpenOptions::new().append(true).open(&branch).unwrap();
    writeln!(
        f,
        "{}",
        json!({ "type": "continued-in", "sessionId": BRANCH, "continuedInSessionId": continued })
    )
    .unwrap();
    let beside = write_branched(&folder, continued, None, "ALPHA");
    let first_folder = projects.join(claude_project_dir("/w/first"));
    write_branched(&first_folder, continued, None, "ALPHA");
    let store = ClaudeStore::new(MockRuntime::new("linux"));
    let home = tmp.path().to_str().unwrap();
    let cfg = tmp.path().join(".claude").to_string_lossy().into_owned();
    assert_eq!(
        store
            .claude_transcript_file(
                home,
                SESSION,
                &[Some("/w/first"), Some("/w/project")],
                Some(&cfg),
                Some(BRANCH),
                None,
                None
            )
            .unwrap(),
        Some(beside)
    );
    assert_eq!(
        store
            .claude_transcript_file(
                home,
                BRANCH,
                &[Some("/w/first"), Some("/w/project")],
                Some(&cfg),
                None,
                None,
                None
            )
            .unwrap(),
        Some(
            first_folder
                .join(format!("{continued}.jsonl"))
                .to_string_lossy()
                .into_owned()
        )
    );
}

/// Original: "reads a first record whose keys are escaped as the record it is (#2130)"
#[test]
fn transcript_branch_reads_escaped_json_keys_2130() {
    let (tmp, projects) = make_home();
    let folder = projects.join(claude_project_dir("/w/project"));
    let original = write_branched(&folder, SESSION, None, "ALPHA");
    let first = json!({ "type": "user", "message": { "content": "hi" }, "sessionId": BRANCH })
        .to_string()
        .replace("\"type\"", "\"\\u0074ype\"");
    let second = json!({ "type": "user", "message": { "content": "again" }, "sessionId": BRANCH, "forkedFrom": { "sessionId": SESSION } }).to_string();
    fs::write(
        folder.join(format!("{BRANCH}.jsonl")),
        format!("{first}\n{second}\n"),
    )
    .unwrap();
    let store = ClaudeStore::new(MockRuntime::new("linux"));
    let home = tmp.path().to_str().unwrap();
    let cfg = tmp.path().join(".claude").to_string_lossy().into_owned();
    assert_eq!(
        store
            .claude_transcript_file(
                home,
                SESSION,
                &[Some("/w/project")],
                Some(&cfg),
                Some(BRANCH),
                None,
                None
            )
            .unwrap(),
        Some(original)
    );
}

/// Original: "takes the branch's parent only from its own first conversation record (#2118)"
#[test]
fn transcript_branch_parent_only_from_own_first_record_2118() {
    let (tmp, projects) = make_home();
    let folder = projects.join(claude_project_dir("/w/project"));
    let original = write_branched(&folder, SESSION, None, "ALPHA");
    let path = folder.join(format!("{BRANCH}.jsonl"));
    let store = ClaudeStore::new(MockRuntime::new("linux"));
    let home = tmp.path().to_str().unwrap();
    let cfg = tmp.path().join(".claude").to_string_lossy().into_owned();
    fs::write(
        &path,
        format!(
            "{}\n{}\n",
            json!({ "type": "file-history-snapshot", "forkedFrom": { "sessionId": SESSION } }),
            json!({ "type": "user", "message": { "content": "hi" }, "sessionId": BRANCH })
        ),
    )
    .unwrap();
    assert_eq!(
        store
            .claude_transcript_file(
                home,
                SESSION,
                &[Some("/w/project")],
                Some(&cfg),
                Some(BRANCH),
                None,
                None
            )
            .unwrap(),
        Some(original.clone())
    );
    store.forget_claude_sessions();
    fs::write(
        &path,
        format!("{}\n", json!({ "type": "user", "message": { "content": "hi" }, "sessionId": OTHER, "forkedFrom": { "sessionId": SESSION } })),
    ).unwrap();
    assert_eq!(
        store
            .claude_transcript_file(
                home,
                SESSION,
                &[Some("/w/project")],
                Some(&cfg),
                Some(BRANCH),
                None,
                None
            )
            .unwrap(),
        Some(original)
    );
}

/// Original: "reads a branch's head again once it was written afresh in the same file (#2118)"
#[test]
fn transcript_branch_rechecks_head_when_overwritten_2118() {
    let (tmp, projects) = make_home();
    let folder = projects.join(claude_project_dir("/w/project"));
    let original = write_branched(&folder, SESSION, None, "ALPHA");
    let branch = write_branched(&folder, BRANCH, Some(OTHER), "ALPHA");
    let store = ClaudeStore::new(MockRuntime::new("linux"));
    let home = tmp.path().to_str().unwrap();
    let cfg = tmp.path().join(".claude").to_string_lossy().into_owned();
    assert_eq!(
        store
            .claude_transcript_file(
                home,
                SESSION,
                &[Some("/w/project")],
                Some(&cfg),
                Some(BRANCH),
                None,
                None
            )
            .unwrap(),
        Some(original)
    );
    write_branched(
        &folder,
        BRANCH,
        Some(SESSION),
        "Reply with exactly the word ALPHA, again",
    );
    assert_eq!(
        store
            .claude_transcript_file(
                home,
                SESSION,
                &[Some("/w/project")],
                Some(&cfg),
                Some(BRANCH),
                None,
                None
            )
            .unwrap(),
        Some(branch)
    );
}

/// Original: "follows no branch whose first record is not all written, or not within the bytes it reads (control)"
#[test]
fn transcript_branch_ignores_incomplete_or_oversized_first_record() {
    let (tmp, projects) = make_home();
    let folder = projects.join(claude_project_dir("/w/project"));
    let original = write_branched(&folder, SESSION, None, "ALPHA");
    let branch_path = folder.join(format!("{BRANCH}.jsonl"));
    let record = json!({ "type": "user", "message": { "content": "Prompt" }, "sessionId": BRANCH, "forkedFrom": { "sessionId": SESSION } }).to_string();
    fs::write(&branch_path, &record).unwrap();
    let store = ClaudeStore::new(MockRuntime::new("linux"));
    let home = tmp.path().to_str().unwrap();
    let cfg = tmp.path().join(".claude").to_string_lossy().into_owned();
    assert_eq!(
        store
            .claude_transcript_file(
                home,
                SESSION,
                &[Some("/w/project")],
                Some(&cfg),
                Some(BRANCH),
                None,
                None
            )
            .unwrap(),
        Some(original.clone())
    );
    write_branched(&folder, BRANCH, Some(SESSION), &"x".repeat(1024 * 1024 + 1));
    assert_eq!(
        store
            .claude_transcript_file(
                home,
                SESSION,
                &[Some("/w/project")],
                Some(&cfg),
                Some(BRANCH),
                None,
                None
            )
            .unwrap(),
        Some(original)
    );
    fs::write(&branch_path, format!("{record}\n")).unwrap();
    assert_eq!(
        store
            .claude_transcript_file(
                home,
                SESSION,
                &[Some("/w/project")],
                Some(&cfg),
                Some(BRANCH),
                None,
                None
            )
            .unwrap(),
        Some(branch_path.to_string_lossy().into_owned())
    );
}

// --- a session a Claude started inside the pane reported (#3260) ---

/// Original: "reads the pane's own Claude when the reported session has no transcript (regression: fails on main)"
#[test]
fn transcript_own_session_when_reported_missing_3260() {
    let (tmp, projects) = make_home();
    let own =
        write_entrypoint_transcript(&projects.join(claude_project_dir("/w/project")), OWN, "cli");
    let store = ClaudeStore::new(MockRuntime::new("linux"));
    let home = tmp.path().to_str().unwrap();
    let cfg = tmp.path().join(".claude").to_string_lossy().into_owned();
    assert_eq!(
        store
            .claude_transcript_file(
                home,
                CHILD,
                &[Some("/w/project")],
                Some(&cfg),
                Some(OWN),
                None,
                None
            )
            .unwrap(),
        Some(own)
    );
}

/// Original: "reads the pane's own Claude when print mode wrote the reported transcript (regression: fails on main)"
#[test]
fn transcript_own_session_when_reported_is_print_mode_3260() {
    let (tmp, projects) = make_home();
    let folder = projects.join(claude_project_dir("/w/project"));
    write_entrypoint_transcript(&folder, CHILD, "sdk-cli");
    let own = write_entrypoint_transcript(&folder, OWN, "cli");
    let store = ClaudeStore::new(MockRuntime::new("linux"));
    let home = tmp.path().to_str().unwrap();
    let cfg = tmp.path().join(".claude").to_string_lossy().into_owned();
    assert_eq!(
        store
            .claude_transcript_file(
                home,
                CHILD,
                &[Some("/w/project")],
                Some(&cfg),
                Some(OWN),
                None,
                None
            )
            .unwrap(),
        Some(own)
    );
    let child_path = folder.join(format!("{CHILD}.jsonl"));
    let mut f = OpenOptions::new().append(true).open(&child_path).unwrap();
    writeln!(f, "{}", json!({ "type": "user", "message": { "content": "again" }, "sessionId": CHILD, "entrypoint": "cli" })).unwrap();
    store.forget_claude_sessions();
    assert_eq!(
        store
            .claude_transcript_file(
                home,
                CHILD,
                &[Some("/w/project")],
                Some(&cfg),
                Some(OWN),
                None,
                None
            )
            .unwrap(),
        Some(child_path.to_string_lossy().into_owned())
    );
}

/// Original: "reads the pane's own Claude from the folder CLAUDE_CODE_PROJECT_DIR_NAME named (regression: fails on main)"
#[test]
fn transcript_own_session_from_project_dir_name_3260() {
    let (tmp, projects) = make_home();
    let own = write_entrypoint_transcript(&projects.join("my-project"), OWN, "cli");
    let store = ClaudeStore::new(MockRuntime::new("linux"));
    let home = tmp.path().to_str().unwrap();
    let cfg = tmp.path().join(".claude").to_string_lossy().into_owned();
    assert_eq!(
        store
            .claude_transcript_file(
                home,
                CHILD,
                &[Some("/w/project")],
                Some(&cfg),
                Some(OWN),
                None,
                Some("my-project")
            )
            .unwrap(),
        Some(own)
    );
    assert_eq!(
        store
            .claude_transcript_file(
                home,
                CHILD,
                &[Some("/w/project")],
                Some(&cfg),
                Some(OWN),
                None,
                None
            )
            .unwrap(),
        None
    );
}

/// Original: "finds a reported session in a named folder by looking in every project, as before (control)"
#[test]
fn transcript_finds_reported_in_named_folder_by_scan() {
    let (tmp, projects) = make_home();
    let reported = write_entrypoint_transcript(&projects.join("my-project"), CHILD, "cli");
    let store = ClaudeStore::new(MockRuntime::new("linux"));
    let home = tmp.path().to_str().unwrap();
    let cfg = tmp.path().join(".claude").to_string_lossy().into_owned();
    assert_eq!(
        store
            .claude_transcript_file(
                home,
                CHILD,
                &[Some("/w/project")],
                Some(&cfg),
                None,
                None,
                None
            )
            .unwrap(),
        Some(reported)
    );
}

/// Original: "never takes the live session from another project"
#[test]
fn transcript_never_takes_live_session_from_other_project() {
    let (tmp, projects) = make_home();
    write_entrypoint_transcript(&projects.join(claude_project_dir("/w/other")), OWN, "cli");
    let store = ClaudeStore::new(MockRuntime::new("linux"));
    let home = tmp.path().to_str().unwrap();
    let cfg = tmp.path().join(".claude").to_string_lossy().into_owned();
    assert_eq!(
        store
            .claude_transcript_file(
                home,
                CHILD,
                &[Some("/w/project")],
                Some(&cfg),
                Some(OWN),
                None,
                None
            )
            .unwrap(),
        None
    );
    let reported = write_entrypoint_transcript(
        &projects.join(claude_project_dir("/w/project")),
        CHILD,
        "sdk-cli",
    );
    assert_eq!(
        store
            .claude_transcript_file(
                home,
                CHILD,
                &[Some("/w/project")],
                Some(&cfg),
                Some(OWN),
                None,
                None
            )
            .unwrap(),
        Some(reported)
    );
}

/// Original: "never follows a link in place of the live transcript"
#[test]
fn transcript_never_follows_symlink_for_live() {
    let (tmp, projects) = make_home();
    let folder = projects.join(claude_project_dir("/w/project"));
    let outside = write_entrypoint_transcript(&tmp.path().join("elsewhere"), OWN, "cli");
    fs::create_dir_all(&folder).unwrap();
    symlink(&outside, folder.join(format!("{OWN}.jsonl"))).unwrap();
    let store = ClaudeStore::new(MockRuntime::new("linux"));
    let home = tmp.path().to_str().unwrap();
    let cfg = tmp.path().join(".claude").to_string_lossy().into_owned();
    assert_eq!(
        store
            .claude_transcript_file(
                home,
                CHILD,
                &[Some("/w/project")],
                Some(&cfg),
                Some(OWN),
                None,
                None
            )
            .unwrap(),
        None
    );
}

/// Original: "keeps the answer it gave when the PID record tells nothing better (control)"
#[test]
fn transcript_keeps_answer_when_live_not_better() {
    let (tmp, projects) = make_home();
    let folder = projects.join(claude_project_dir("/w/project"));
    let store = ClaudeStore::new(MockRuntime::new("linux"));
    let home = tmp.path().to_str().unwrap();
    let cfg = tmp.path().join(".claude").to_string_lossy().into_owned();
    assert_eq!(
        store
            .claude_transcript_file(
                home,
                CHILD,
                &[Some("/w/project")],
                Some(&cfg),
                None,
                None,
                None
            )
            .unwrap(),
        None
    );
    assert_eq!(
        store
            .claude_transcript_file(
                home,
                CHILD,
                &[Some("/w/project")],
                Some(&cfg),
                Some(OWN),
                None,
                None
            )
            .unwrap(),
        None
    );
    let reported = write_entrypoint_transcript(&folder, CHILD, "cli");
    write_entrypoint_transcript(&folder, OWN, "cli");
    assert_eq!(
        store
            .claude_transcript_file(
                home,
                CHILD,
                &[Some("/w/project")],
                Some(&cfg),
                Some(OWN),
                None,
                None
            )
            .unwrap(),
        Some(reported)
    );

    let (other, other_projects) = make_home();
    let other_folder = other_projects.join(claude_project_dir("/w/project"));
    let printed = write_entrypoint_transcript(&other_folder, CHILD, "sdk-cli");
    write_entrypoint_transcript(&other_folder, OWN, "sdk-cli");
    let other_cfg = other.path().join(".claude").to_string_lossy().into_owned();
    assert_eq!(
        store
            .claude_transcript_file(
                other.path().to_str().unwrap(),
                CHILD,
                &[Some("/w/project")],
                Some(&other_cfg),
                Some(OWN),
                None,
                None
            )
            .unwrap(),
        Some(printed)
    );

    let (plain, plain_projects) = make_home();
    let plain_folder = plain_projects.join(claude_project_dir("/w/project"));
    fs::create_dir_all(&plain_folder).unwrap();
    let plain_child = plain_folder.join(format!("{CHILD}.jsonl"));
    fs::write(
        &plain_child,
        format!(
            "{}\n",
            json!({ "type": "user", "message": { "content": "hi" }, "sessionId": CHILD })
        ),
    )
    .unwrap();
    write_entrypoint_transcript(&plain_folder, OWN, "cli");
    let plain_cfg = plain.path().join(".claude").to_string_lossy().into_owned();
    assert_eq!(
        store
            .claude_transcript_file(
                plain.path().to_str().unwrap(),
                CHILD,
                &[Some("/w/project")],
                Some(&plain_cfg),
                Some(OWN),
                None,
                None
            )
            .unwrap(),
        Some(plain_child.to_string_lossy().into_owned())
    );
}

/// Original: "returns an unreadable transcript for its reader to report"
#[test]
fn transcript_returns_unreadable_file_for_reader_to_report() {
    if current_process_uid() == Some(0) {
        return;
    }
    let (tmp, projects) = make_home();
    let folder = projects.join(claude_project_dir("/w/project"));
    fs::create_dir_all(&folder).unwrap();
    let original = folder.join(format!("{SESSION}.jsonl"));
    fs::write(
        &original,
        json!({ "type": "user", "message": { "content": "hi" } }).to_string(),
    )
    .unwrap();
    fs::set_permissions(&original, fs::Permissions::from_mode(0o000)).unwrap();
    let store = ClaudeStore::new(MockRuntime::new("linux"));
    let res = store.claude_transcript_file(
        tmp.path().to_str().unwrap(),
        SESSION,
        &[Some("/w/project")],
        None,
        None,
        None,
        None,
    );
    fs::set_permissions(&original, fs::Permissions::from_mode(0o600)).unwrap();
    assert_eq!(res.unwrap(), Some(original.to_string_lossy().into_owned()));
}

// --- CLAUDE_CONFIG_DIR ---

/// Original: "reads the last assignment of a ps line, through a path with spaces"
#[test]
fn config_dir_in_ps_line_reads_last_assignment_with_spaces() {
    assert_eq!(
        config_dir_in_ps_line(
            "claude --resume HOME=/h CLAUDE_CONFIG_DIR=/Users/me/.cac/envs/work/.claude PATH=/bin"
        )
        .as_deref(),
        Some("/Users/me/.cac/envs/work/.claude")
    );
    assert_eq!(
        config_dir_in_ps_line("claude CLAUDE_CONFIG_DIR=/a b/.claude").as_deref(),
        Some("/a b/.claude")
    );
    assert_eq!(config_dir_in_ps_line("claude HOME=/h"), None);
}

/// Original: "finds a transcript in the given store instead of ~/.claude"
#[test]
fn transcript_in_explicit_config_dir() {
    let tmp = TempDir::new().unwrap();
    let store_dir = tmp.path().join("env").join(".claude");
    let folder = store_dir
        .join("projects")
        .join(claude_project_dir("/work/app"));
    fs::create_dir_all(&folder).unwrap();
    let path = folder.join(format!("{SESSION}.jsonl"));
    fs::write(&path, "{}\n").unwrap();
    let store = ClaudeStore::new(MockRuntime::new("linux"));
    let home = tmp.path().to_str().unwrap();
    assert_eq!(
        store
            .claude_transcript_file(home, SESSION, &[Some("/work/app")], None, None, None, None)
            .unwrap(),
        None
    );
    assert_eq!(
        store
            .claude_transcript_file(
                home,
                SESSION,
                &[Some("/work/app")],
                Some(store_dir.to_str().unwrap()),
                None,
                None,
                None
            )
            .unwrap(),
        Some(path.to_string_lossy().into_owned())
    );
}

/// Original: "reads a running process's own store"
#[test]
fn process_claude_config_dir_reads_own_store_and_pane_home() {
    let tmp = TempDir::new().unwrap();
    let dir = tmp.path().to_str().unwrap();
    let pane_home = tmp.path().join("pane-home");
    fs::create_dir_all(pane_home.join(".claude")).unwrap();
    let rt = MockRuntime::new("linux");
    rt.set_proc_environ(10, &format!("CLAUDE_CONFIG_DIR={dir}\0"));
    rt.set_proc_environ(
        11,
        &format!("PATH=/bin\0HOME={}\0", pane_home.to_str().unwrap()),
    );
    let store = ClaudeStore::new(rt);
    assert_eq!(
        store
            .process_claude_config_dir(10, &[], None, None, None)
            .unwrap()
            .as_deref(),
        Some(dir)
    );
    assert_eq!(
        store
            .process_claude_config_dir(11, &[], Some(dir), None, None)
            .unwrap(),
        Some(pane_home.join(".claude").to_string_lossy().into_owned())
    );
}

/// Original: "rejects foreign ownership in a pane HOME store (#4618)"
#[test]
fn rejects_foreign_ownership_in_pane_home_store_4618() {
    let tmp = TempDir::new().unwrap();
    let home = tmp.path().to_str().unwrap();
    let pane_home = tmp.path().join("pane-home");
    let store_dir = pane_home.join(".claude");
    let cwd = tmp.path().join("project");
    let folder = store_dir
        .join("projects")
        .join(claude_project_dir(cwd.to_str().unwrap()));
    let transcript = folder.join(format!("{SESSION}.jsonl"));
    fs::create_dir_all(&folder).unwrap();
    fs::write(&transcript, "{\"type\":\"user\"}\n").unwrap();

    let rt = MockRuntime::new("linux");
    rt.set_proc_environ(
        20,
        &format!("PATH=/bin\0HOME={}\0", pane_home.to_str().unwrap()),
    );
    rt.set_foreign_path(store_dir.to_str().unwrap(), true);
    let store = ClaudeStore::new(rt);

    assert_eq!(
        store
            .process_claude_config_dir(20, &[], Some(home), None, None)
            .unwrap(),
        Some(tmp.path().join(".claude").to_string_lossy().into_owned())
    );
    store
        .runtime()
        .set_foreign_path(store_dir.to_str().unwrap(), false);
    store
        .runtime()
        .set_foreign_path(transcript.to_str().unwrap(), true);
    assert_eq!(
        store
            .process_claude_config_dir(20, &[], Some(home), None, None)
            .unwrap(),
        Some(store_dir.to_string_lossy().into_owned())
    );
    assert_eq!(
        store
            .claude_transcript_file(
                home,
                SESSION,
                &[cwd.to_str()],
                store_dir.to_str(),
                None,
                None,
                None
            )
            .unwrap(),
        None
    );
    store
        .runtime()
        .set_foreign_path(transcript.to_str().unwrap(), false);
    assert_eq!(
        store
            .claude_transcript_file(
                home,
                SESSION,
                &[cwd.to_str()],
                store_dir.to_str(),
                None,
                None,
                None
            )
            .unwrap(),
        Some(transcript.to_string_lossy().into_owned())
    );
    let outside = tmp.path().join("outside-project");
    fs::rename(&folder, &outside).unwrap();
    symlink(&outside, &folder).unwrap();
    assert_eq!(
        store
            .claude_transcript_file(
                home,
                SESSION,
                &[cwd.to_str()],
                store_dir.to_str(),
                None,
                None,
                None
            )
            .unwrap(),
        None
    );
}

/// Original: "reads a store whose root is the user's own link to their own directory (#4866)"
#[test]
fn reads_store_whose_root_is_own_symlink_4866() {
    let tmp = TempDir::new().unwrap();
    let home_path = fs::canonicalize(tmp.path()).unwrap();
    let home = home_path.to_str().unwrap();
    let pane_home = home_path.join("pane-home");
    let target = home_path.join("dotfiles").join("claude");
    let store_dir = pane_home.join(".claude");
    let cwd = home_path.join("project");
    let transcript = store_dir
        .join("projects")
        .join(claude_project_dir(cwd.to_str().unwrap()))
        .join(format!("{SESSION}.jsonl"));
    fs::create_dir_all(
        target
            .join("projects")
            .join(claude_project_dir(cwd.to_str().unwrap())),
    )
    .unwrap();
    fs::create_dir(&pane_home).unwrap();
    symlink(&target, &store_dir).unwrap();
    fs::write(&transcript, "{\"type\":\"user\"}\n").unwrap();

    let rt = MockRuntime::new("linux");
    rt.set_proc_environ(
        30,
        &format!("PATH=/bin\0HOME={}\0", pane_home.to_str().unwrap()),
    );
    let store = ClaudeStore::new(rt);

    assert_eq!(
        store
            .claude_transcript_file(
                pane_home.to_str().unwrap(),
                SESSION,
                &[cwd.to_str()],
                store_dir.to_str(),
                None,
                None,
                None
            )
            .unwrap(),
        Some(transcript.to_string_lossy().into_owned())
    );
    assert_eq!(
        store
            .process_claude_config_dir(30, &[], Some(home), None, None)
            .unwrap(),
        Some(store_dir.to_string_lossy().into_owned())
    );
    for untrusted in [store_dir.to_str().unwrap(), target.to_str().unwrap()] {
        store.runtime().set_foreign_path(untrusted, true);
        store.forget_claude_sessions();
        assert_eq!(
            store
                .claude_transcript_file(
                    pane_home.to_str().unwrap(),
                    SESSION,
                    &[cwd.to_str()],
                    store_dir.to_str(),
                    None,
                    None,
                    None
                )
                .unwrap(),
            None
        );
        assert_eq!(
            store
                .process_claude_config_dir(30, &[], Some(home), None, None)
                .unwrap(),
            Some(home_path.join(".claude").to_string_lossy().into_owned())
        );
        store.runtime().set_foreign_path(untrusted, false);
    }
}

// --- a Claude process's store source ---

/// Original: "rejects an untrusted symlink above the pane HOME"
#[test]
fn rejects_untrusted_symlink_above_pane_home() {
    let tmp = TempDir::new().unwrap();
    let home = tmp.path().to_str().unwrap();
    let target = tmp.path().join("target");
    let ancestor = tmp.path().join("ancestor");
    let pane_home = ancestor.join("pane");
    fs::create_dir_all(target.join("pane").join(".claude")).unwrap();
    symlink(&target, &ancestor).unwrap();
    let rt = MockRuntime::new("linux");
    rt.set_proc_environ(40, &format!("HOME={}\0", pane_home.to_str().unwrap()));
    let store = ClaudeStore::new(rt);
    assert_eq!(
        store
            .process_claude_config_dir(40, &[], Some(home), None, None)
            .unwrap(),
        Some(pane_home.join(".claude").to_string_lossy().into_owned())
    );
    store
        .runtime()
        .set_foreign_path(ancestor.to_str().unwrap(), true);
    assert_ne!(
        store
            .process_claude_config_dir(40, &[], Some(home), None, None)
            .unwrap(),
        Some(pane_home.join(".claude").to_string_lossy().into_owned())
    );
}

/// Original: "uses the server's override when the pane HOME store cannot be used"
#[test]
fn uses_server_override_when_pane_home_store_unusable() {
    let tmp = TempDir::new().unwrap();
    let override_dir = TempDir::new().unwrap();
    let rt = MockRuntime::new("linux");
    rt.set_env("CLAUDE_CONFIG_DIR", override_dir.path().to_str());
    rt.set_proc_environ(
        41,
        &format!(
            "HOME={}\0",
            tmp.path().join("missing-pane-home").to_str().unwrap()
        ),
    );
    let store = ClaudeStore::new(rt);
    assert_eq!(
        store
            .process_claude_config_dir(41, &[], tmp.path().to_str(), None, None)
            .unwrap(),
        Some(override_dir.path().to_string_lossy().into_owned())
    );
}

/// Original: "reads the project folder CLAUDE_CODE_PROJECT_DIR_NAME names beside an exported store"
#[test]
fn process_claude_source_reads_project_dir_name() {
    let tmp = TempDir::new().unwrap();
    let store_dir = tmp.path().to_str().unwrap();
    let rt = MockRuntime::new("linux");
    rt.set_proc_environ(
        50,
        &format!("CLAUDE_CONFIG_DIR={store_dir}\0CLAUDE_CODE_PROJECT_DIR_NAME=my-project\0"),
    );
    let store = ClaudeStore::new(rt);
    assert_eq!(
        store.process_claude_source(50, &[], None, None, None),
        ClaudeSource::Override {
            dir: store_dir.into(),
            project: Some("my-project".into())
        }
    );
    let long_bad = "x".repeat(65);
    for (idx, name) in ["../x", "a b", long_bad.as_str(), "con", "LPT1"]
        .into_iter()
        .enumerate()
    {
        let pid = 51 + idx as i64;
        store.runtime().set_proc_environ(
            pid,
            &format!("CLAUDE_CONFIG_DIR={store_dir}\0CLAUDE_CODE_PROJECT_DIR_NAME={name}\0"),
        );
        assert_eq!(
            store.process_claude_source(pid, &[], None, None, None),
            ClaudeSource::Override {
                dir: store_dir.into(),
                project: None
            }
        );
    }
    store
        .runtime()
        .set_proc_environ(60, "CLAUDE_CODE_PROJECT_DIR_NAME=my-project\0");
    assert_eq!(
        store.process_claude_source(60, &[], None, None, None),
        ClaudeSource::Absent
    );
    store.runtime().set_proc_environ(
        61,
        "CLAUDE_CONFIG_DIR=\0CLAUDE_CODE_PROJECT_DIR_NAME=my-project\0",
    );
    assert_eq!(
        store.process_claude_source(61, &[], None, None, None),
        ClaudeSource::Override {
            dir: String::new(),
            project: None
        }
    );
}

/// Original: "reads an exported store, an empty export and none exported as three sources"
#[test]
fn process_claude_source_three_states() {
    let tmp = TempDir::new().unwrap();
    let store_dir = tmp.path().to_str().unwrap();
    let rt = MockRuntime::new("linux");
    rt.set_proc_environ(70, &format!("CLAUDE_CONFIG_DIR={store_dir}\0"));
    rt.set_proc_environ(71, "CLAUDE_CONFIG_DIR=\0");
    rt.set_proc_environ(72, "PATH=/usr/bin\0");
    rt.set_proc_environ(73, &format!("NOTE=example CLAUDE_CONFIG_DIR={store_dir}\0"));
    let store = ClaudeStore::new(rt);
    assert_eq!(
        store.process_claude_source(70, &[], None, None, None),
        ClaudeSource::Override {
            dir: store_dir.into(),
            project: None
        }
    );
    assert_eq!(
        store.process_claude_source(71, &[], None, None, None),
        ClaudeSource::Override {
            dir: String::new(),
            project: None
        }
    );
    assert_eq!(
        store.process_claude_source(72, &[], None, None, None),
        ClaudeSource::Absent
    );
    assert_eq!(
        store.process_claude_source(73, &[], None, None, None),
        ClaudeSource::Absent
    );
}

/// Original: "reads the environment in a KERN_PROCARGS2 answer whole"
#[test]
fn proc_args_environment_parses_kern_procargs2() {
    let make_answer = |argc: i32, words: &[&str]| -> Vec<u8> {
        let mut buf = Vec::new();
        buf.extend_from_slice(&argc.to_le_bytes());
        buf.extend_from_slice(b"/usr/local/bin/claude\0\0\0\0");
        for w in words {
            buf.extend_from_slice(w.as_bytes());
            buf.push(0);
        }
        buf
    };
    let lookalike = "NOTE=example CLAUDE_CONFIG_DIR=/Users/u/.claude-work";
    assert_eq!(
        proc_args_environment(&make_answer(
            2,
            &["claude", "--resume", "PATH=/usr/bin", lookalike, "", "junk"]
        )),
        Some(vec!["PATH=/usr/bin".to_string(), lookalike.to_string()])
    );
    assert_eq!(
        proc_args_environment(&make_answer(
            2,
            &["claude", "CLAUDE_CONFIG_DIR=/x", "HOME=/Users/u"]
        )),
        Some(vec!["HOME=/Users/u".to_string()])
    );
    assert_eq!(proc_args_environment(&make_answer(3, &["claude"])), None);
    assert_eq!(proc_args_environment(&[1, 0, 0, 0, 0x2f, 0x62]), None);
}

/// Original: "macOS reads the environment as the kernel keeps it: another value's text is no export"
#[test]
fn darwin_process_claude_source_uses_kernel_environment() {
    let store_dir = TempDir::new().unwrap();
    let home = TempDir::new().unwrap();
    let s = store_dir.path().to_str().unwrap();
    let h = home.path().to_str().unwrap();
    let rt = MockRuntime::new("darwin");
    let store = ClaudeStore::new(rt);
    let read = |env: Option<String>| {
        store.forget_claude_sessions();
        store
            .runtime()
            .darwin_environs
            .lock()
            .unwrap()
            .insert(4242, env);
        store.process_claude_source(4242, &["claude".into()], Some(h), Some("darwin"), None)
    };
    assert_eq!(
        read(Some(format!(
            "PATH=/usr/bin\0CLAUDE_CONFIG_DIR={s}\0HOME={h}"
        ))),
        ClaudeSource::Override {
            dir: s.into(),
            project: None
        }
    );
    assert_eq!(
        read(Some(format!("PATH=/usr/bin\0CLAUDE_CONFIG_DIR=\0HOME={h}"))),
        ClaudeSource::Override {
            dir: String::new(),
            project: None
        }
    );
    assert_eq!(
        read(Some(format!(
            "PATH=/usr/bin\0NOTE=example CLAUDE_CONFIG_DIR={s}\0HOME={h}"
        ))),
        ClaudeSource::Absent
    );
    assert_eq!(read(None), ClaudeSource::Unreadable);
}

/// Original: "herdr's launch source is the environment of the server on its socket"
#[test]
fn herdr_launch_source_reads_socket_owner_environment() {
    let proc = TempDir::new().unwrap();
    let store_dir = TempDir::new().unwrap();
    let s = store_dir.path().to_str().unwrap();
    let sock_exported = "/tmp/exported.sock";
    let sock_none = "/tmp/none.sock";
    fs::create_dir(proc.path().join("net")).unwrap();
    fs::write(
        proc.path().join("net").join("unix"),
        format!(
            "Num RefCount Protocol Flags Type St Inode Path\n\
             0000: 00000002 00000000 00010000 0001 01 1001 {sock_exported}\n\
             0001: 00000002 00000000 00010000 0001 01 1002 {sock_none}\n"
        ),
    )
    .unwrap();
    fs::create_dir_all(proc.path().join("10").join("fd")).unwrap();
    symlink("socket:[1001]", proc.path().join("10").join("fd").join("3")).unwrap();
    fs::write(
        proc.path().join("10").join("environ"),
        format!("PATH=/bin\0CLAUDE_CONFIG_DIR={s}\0"),
    )
    .unwrap();
    fs::create_dir_all(proc.path().join("11").join("fd")).unwrap();
    symlink("socket:[1002]", proc.path().join("11").join("fd").join("3")).unwrap();
    fs::write(proc.path().join("11").join("environ"), "PATH=/bin\0").unwrap();

    let store = ClaudeStore::new(MockRuntime::new("linux"));
    let empty_env: HashMap<String, String> = HashMap::new();
    let proc_str = proc.path().to_str();
    assert_eq!(
        store.herdr_launch_source(sock_exported, Some("linux"), proc_str, &empty_env),
        ClaudeSource::Override {
            dir: s.into(),
            project: None
        }
    );
    assert_eq!(
        store.herdr_launch_source(sock_none, Some("linux"), proc_str, &empty_env),
        ClaudeSource::Absent
    );
    assert_eq!(
        store.herdr_launch_source("/tmp/nobody.sock", Some("linux"), proc_str, &empty_env),
        ClaudeSource::Unreadable
    );
}

/// Original: "herdr-core's launch source is its core process's environment, not this server's"
#[test]
fn process_launch_source_reads_core_process_env() {
    let proc = TempDir::new().unwrap();
    let store_dir = TempDir::new().unwrap();
    let s = store_dir.path().to_str().unwrap();
    fs::create_dir(proc.path().join("41")).unwrap();
    fs::write(
        proc.path().join("41").join("environ"),
        format!("PATH=/usr/bin\0CLAUDE_CONFIG_DIR={s}\0"),
    )
    .unwrap();
    fs::create_dir(proc.path().join("42")).unwrap();
    fs::write(proc.path().join("42").join("environ"), "PATH=/usr/bin\0").unwrap();

    let rt = MockRuntime::new("linux");
    rt.darwin_environs
        .lock()
        .unwrap()
        .insert(41, Some(format!("CLAUDE_CONFIG_DIR={s}\0")));
    let store = ClaudeStore::new(rt);
    let empty: HashMap<String, String> = HashMap::new();
    let mut with_override: HashMap<String, String> = HashMap::new();
    with_override.insert("CLAUDE_CONFIG_DIR".into(), s.into());
    let proc_str = proc.path().to_str();

    assert_eq!(
        store.process_launch_source(41, Some("linux"), proc_str, &empty),
        ClaudeSource::Override {
            dir: s.into(),
            project: None
        }
    );
    assert_eq!(
        store.process_launch_source(42, Some("linux"), proc_str, &with_override),
        ClaudeSource::Absent
    );
    assert_eq!(
        store.process_launch_source(43, Some("linux"), proc_str, &empty),
        ClaudeSource::Unreadable
    );
    assert_eq!(
        store.process_launch_source(41, Some("darwin"), proc_str, &empty),
        ClaudeSource::Override {
            dir: s.into(),
            project: None
        }
    );
    assert_eq!(
        store.process_launch_source(43, Some("darwin"), proc_str, &with_override),
        ClaudeSource::Unreadable
    );
}

/// Original: "macOS and Windows take the bridge server's own environment for the one a new tab inherits"
#[test]
fn herdr_launch_source_darwin_win32_uses_server_env() {
    let store_dir = TempDir::new().unwrap();
    let s = store_dir.path().to_str().unwrap();
    let missing = store_dir
        .path()
        .join("missing")
        .to_string_lossy()
        .into_owned();
    let store = ClaudeStore::new(MockRuntime::new("linux"));
    let empty: HashMap<String, String> = HashMap::new();
    let mut valid_env: HashMap<String, String> = HashMap::new();
    valid_env.insert("CLAUDE_CONFIG_DIR".into(), s.into());
    let mut missing_env: HashMap<String, String> = HashMap::new();
    missing_env.insert("CLAUDE_CONFIG_DIR".into(), missing);

    for plat in ["darwin", "win32"] {
        assert_eq!(
            store.herdr_launch_source("/nowhere.sock", Some(plat), Some("/proc"), &empty),
            ClaudeSource::Absent
        );
        assert_eq!(
            store.herdr_launch_source("/nowhere.sock", Some(plat), Some("/proc"), &valid_env),
            ClaudeSource::Override {
                dir: s.into(),
                project: None
            }
        );
        assert_eq!(
            store.herdr_launch_source("/nowhere.sock", Some(plat), Some("/proc"), &missing_env),
            ClaudeSource::Unreadable
        );
    }
}

/// Original: "reads herdr's environment once per listening socket"
#[test]
fn herdr_launch_source_caches_per_socket_inode() {
    let proc = TempDir::new().unwrap();
    let socket = "/run/herdr.sock";
    let table = |inode: u32| {
        format!(
            "Num RefCount Protocol Flags Type St Inode Path\n0000: 00000002 00000000 00010000 0001 01 {inode} {socket}\n"
        )
    };
    fs::create_dir(proc.path().join("net")).unwrap();
    fs::write(proc.path().join("net").join("unix"), table(4100)).unwrap();
    fs::create_dir_all(proc.path().join("77").join("fd")).unwrap();
    symlink("socket:[4100]", proc.path().join("77").join("fd").join("3")).unwrap();
    fs::write(
        proc.path().join("77").join("environ"),
        "HOME=/home/u\0PATH=/usr/bin\0",
    )
    .unwrap();

    let store = ClaudeStore::new(MockRuntime::new("linux"));
    let empty: HashMap<String, String> = HashMap::new();
    let proc_str = proc.path().to_str();
    assert_eq!(
        store.herdr_launch_source(socket, Some("linux"), proc_str, &empty),
        ClaudeSource::Absent
    );
    fs::remove_dir_all(proc.path().join("77")).unwrap();
    assert_eq!(
        store.herdr_launch_source(socket, Some("linux"), proc_str, &empty),
        ClaudeSource::Absent
    );
    fs::write(proc.path().join("net").join("unix"), table(4200)).unwrap();
    assert_eq!(
        store.herdr_launch_source(socket, Some("linux"), proc_str, &empty),
        ClaudeSource::Unreadable
    );
}

/// Original: "unreadable Claude environment is not a proven absent override"
#[test]
fn unreadable_environment_is_not_absent() {
    let tmp = TempDir::new().unwrap();
    let rt = MockRuntime::new("linux");
    rt.set_proc_environ(
        80,
        &format!(
            "CLAUDE_CONFIG_DIR={}\0",
            tmp.path().join("missing").to_str().unwrap()
        ),
    );
    rt.set_proc_environ(81, "CLAUDE_CONFIG_DIR=relative/store\0");
    let store = ClaudeStore::new(rt);
    let empty: HashMap<String, String> = HashMap::new();
    assert_eq!(
        store.process_claude_source(99999, &["gone".into()], None, None, None),
        ClaudeSource::Unreadable
    );
    assert_eq!(
        store.process_claude_source(80, &[], None, None, None),
        ClaudeSource::Unreadable
    );
    assert_eq!(
        store.process_claude_source(81, &[], None, None, None),
        ClaudeSource::Unreadable
    );
    assert_eq!(
        store.claude_store_of(Some(&ClaudeSource::Unreadable), tmp.path().to_str(), &empty),
        None
    );
    assert_eq!(
        store
            .process_claude_config_dir(99999, &["gone".into()], None, None, None)
            .unwrap(),
        None
    );
}

/// Original: "reads a pane with no Claude as the server's default store, and two Claudes as no answer"
#[test]
fn pane_claude_source_none_and_ambiguous() {
    let tmp = TempDir::new().unwrap();
    let home = tmp.path().to_str().unwrap();
    let store = ClaudeStore::new(MockRuntime::new("linux"));
    let shell = PaneProcess {
        pid: 1,
        name: Some("bash".into()),
        argv: Some(vec!["bash".into()]),
        ..Default::default()
    };
    assert_eq!(store.pane_claude_source(&[shell], None, None, None), None);
    let c1 = PaneProcess {
        pid: 2,
        name: Some("claude".into()),
        ..Default::default()
    };
    let c2 = PaneProcess {
        pid: 3,
        name: Some("claude".into()),
        ..Default::default()
    };
    assert_eq!(
        store.pane_claude_source(&[c1, c2], None, None, None),
        Some(ClaudeSource::Ambiguous)
    );

    let empty: HashMap<String, String> = HashMap::new();
    assert_eq!(
        store.claude_store_of(None, Some(home), &empty).unwrap().env,
        None
    );
    let server_store = tmp
        .path()
        .join("server-store")
        .to_string_lossy()
        .into_owned();
    let mut env = HashMap::new();
    env.insert("CLAUDE_CONFIG_DIR".into(), server_store.clone());
    assert_eq!(
        store.claude_store_of(None, Some(home), &env).unwrap().env,
        Some(ClaudeLaunchEnv {
            claude_config_dir: server_store
        })
    );
}

/// Original: "finds the server's default store under USERPROFILE when HOME is unset, as native Windows starts it"
#[test]
fn claude_store_of_uses_userprofile_on_win32() {
    let profile = TempDir::new().unwrap();
    let prof_str = profile.path().to_str().unwrap();
    let empty: HashMap<String, String> = HashMap::new();

    let rt_linux = MockRuntime::new("linux");
    rt_linux.set_env("USERPROFILE", Some(prof_str));
    let store_linux = ClaudeStore::new(rt_linux);
    assert_eq!(
        store_linux.claude_store_of(None, None, &empty).unwrap().dir,
        ".claude"
    );

    let rt_win = MockRuntime::new("win32");
    rt_win.set_env("USERPROFILE", Some(prof_str));
    let store_win = ClaudeStore::new(rt_win);
    assert_eq!(
        store_win.claude_store_of(None, None, &empty).unwrap().dir,
        profile
            .path()
            .join(".claude")
            .to_string_lossy()
            .into_owned()
    );
}

/// Original: "implicit and explicit default store routes remain distinct"
#[test]
fn claude_store_of_implicit_explicit_empty_distinct_keys_same_place() {
    let tmp = TempDir::new().unwrap();
    let home = tmp.path().to_str().unwrap();
    let dot_claude = tmp.path().join(".claude");
    fs::create_dir(&dot_claude).unwrap();
    let dot_str = dot_claude.to_string_lossy().into_owned();
    let store = ClaudeStore::new(MockRuntime::new("linux"));
    let empty_env: HashMap<String, String> = HashMap::new();

    let implicit = store
        .claude_store_of(Some(&ClaudeSource::Absent), Some(home), &empty_env)
        .unwrap();
    let explicit = store
        .claude_store_of(
            Some(&ClaudeSource::Override {
                dir: dot_str.clone(),
                project: None,
            }),
            Some(home),
            &empty_env,
        )
        .unwrap();
    let empty = store
        .claude_store_of(
            Some(&ClaudeSource::Override {
                dir: String::new(),
                project: None,
            }),
            Some(home),
            &empty_env,
        )
        .unwrap();

    assert_eq!(
        [&implicit.dir, &explicit.dir, &empty.dir],
        [&dot_str, &dot_str, &dot_str]
    );
    assert_eq!(implicit.env, None);
    assert_eq!(
        explicit.env,
        Some(ClaudeLaunchEnv {
            claude_config_dir: dot_str.clone()
        })
    );
    assert_eq!(
        empty.env,
        Some(ClaudeLaunchEnv {
            claude_config_dir: String::new()
        })
    );

    let keys: HashSet<&str> = [
        implicit.key.as_str(),
        explicit.key.as_str(),
        empty.key.as_str(),
    ]
    .into_iter()
    .collect();
    assert_eq!(keys.len(), 3);
    let places: HashSet<&str> = [
        implicit.place.as_str(),
        explicit.place.as_str(),
        empty.place.as_str(),
    ]
    .into_iter()
    .collect();
    assert_eq!(places.len(), 1);
    assert_ne!(implicit.place, implicit.key);
    for key in [&implicit.key, &explicit.key, &empty.key] {
        assert_eq!(key.len(), 24);
        assert!(key.bytes().all(|b| b.is_ascii_hexdigit()));
    }
    let link = tmp.path().join("link");
    symlink(&dot_claude, &link).unwrap();
    let linked = store
        .claude_store_of(
            Some(&ClaudeSource::Override {
                dir: link.to_string_lossy().into_owned(),
                project: None,
            }),
            Some(home),
            &empty_env,
        )
        .unwrap();
    assert_eq!(linked.key, explicit.key);
    assert!(!explicit.key.contains(home));
}
